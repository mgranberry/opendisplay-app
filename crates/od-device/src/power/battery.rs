//! Battery write-safety thresholds, telemetry cadence, and idle-OCV sampler policy (`OD-185`, `OD-194`).

use od_proto::battery::min_safe_write_mv;
use od_proto::generated::wire_constants::{CapacityEstimator, PowerMode};

/// Minimum battery voltage (mV) allowed for risky flash writes or panel refreshes on default 1S Li-Ion.
pub const LOW_BATTERY_GUARD_MV: u16 =
    min_safe_write_mv(CapacityEstimator::LiIon, PowerMode::Battery);

/// Default post-load settling holdoff (ms) after an EPD refresh or heavy radio TX
/// before accepting a fresh idle-OCV battery measurement into MSD telemetry.
pub const DEFAULT_BATTERY_SETTLE_HOLDOFF_MS: u64 = 5_000;

/// Telemetry sampling interval (ms) while USB-powered.
pub const TELEMETRY_ACTIVE_INTERVAL_MS: u32 = 5_000;
/// Telemetry sampling interval (ms) on battery (connected or not) to minimize ADC/HFXO wakeups.
pub const TELEMETRY_IDLE_BATTERY_INTERVAL_MS: u32 = 300_000;

/// Sample die temperature on existing monitor wakes, at most once per minute.
pub const TEMPERATURE_INTERVAL_SECS: u64 = 60;

/// Portable telemetry polling cadence: fast while USB-powered, relaxed on battery to avoid
/// waking HFXO/ADC every few seconds. Platforms also sample immediately on a VBUS change.
pub const fn telemetry_sample_interval_ms(usb_powered: bool) -> u32 {
    if usb_powered {
        TELEMETRY_ACTIVE_INTERVAL_MS
    } else {
        TELEMETRY_IDLE_BATTERY_INTERVAL_MS
    }
}

/// Returns `true` if flash writes / EPD refreshes are safe under current power conditions
/// for the given chemistry and `PowerOption.power_mode`.
///
/// Always allows when USB VBUS is active, `mode == PowerMode::Usb`, or battery voltage
/// has not been measured yet (`0`).
pub const fn is_battery_safe_for_write_for(
    battery_mv: u16,
    usb_powered: bool,
    estimator: CapacityEstimator,
    mode: PowerMode,
) -> bool {
    if usb_powered || battery_mv == 0 {
        return true;
    }
    battery_mv >= min_safe_write_mv(estimator, mode)
}

/// Returns `true` if flash writes / EPD refreshes are safe under default 1S Li-Ion battery
/// thresholds (or when USB VBUS is active / battery voltage is unmeasured).
pub const fn is_battery_safe_for_write(battery_mv: u16, usb_powered: bool) -> bool {
    is_battery_safe_for_write_for(
        battery_mv,
        usb_powered,
        CapacityEstimator::LiIon,
        PowerMode::Battery,
    )
}

/// Median of 3 `u16` values without sorting allocations.
const fn median3_u16(a: u16, b: u16, c: u16) -> u16 {
    if a <= b {
        if b <= c {
            b
        } else if a <= c {
            c
        } else {
            a
        }
    } else if a <= c {
        a
    } else if b <= c {
        c
    } else {
        b
    }
}

/// Shared idle-OCV battery sampling policy (`no_std`, integer-only).
///
/// Enforces a post-load settling holdoff after EPD refreshes or heavy radio transfers
/// before accepting fresh ADC samples into MSD telemetry (reusing the last settled
/// idle-OCV voltage while busy or recovering), and smooths accepted samples with a
/// 3-sample median filter followed by a 1/4 integer EMA so single-sample ADC spikes
/// do not jitter MSD `battery_mv` or falsely trip low-battery write guards.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BatterySamplerPolicy {
    settle_holdoff_ms: u64,
    load_busy: bool,
    last_load_seq: u16,
    holdoff_until_ms: Option<u64>,
    window: [u16; 3],
    window_len: u8,
    window_idx: u8,
    settled_mv: Option<u16>,
}

impl Default for BatterySamplerPolicy {
    fn default() -> Self {
        Self::new(DEFAULT_BATTERY_SETTLE_HOLDOFF_MS)
    }
}

impl BatterySamplerPolicy {
    /// Create a new sampler policy with the given post-load settling holdoff in milliseconds.
    pub const fn new(settle_holdoff_ms: u64) -> Self {
        Self {
            settle_holdoff_ms,
            load_busy: false,
            last_load_seq: 0,
            holdoff_until_ms: None,
            window: [0; 3],
            window_len: 0,
            window_idx: 0,
            settled_mv: None,
        }
    }

    /// Seed the policy with a boot-time idle open-circuit voltage sample (before any load).
    pub fn seed_idle_sample(&mut self, mv: u16, initial_load_seq: u16) -> u16 {
        self.last_load_seq = initial_load_seq;
        self.window = [mv; 3];
        self.window_len = 1;
        self.window_idx = 1;
        self.settled_mv = Some(mv);
        mv
    }

    /// Return the last settled idle-OCV battery voltage, if any.
    pub const fn last_settled_mv(&self) -> Option<u16> {
        self.settled_mv
    }

    /// Synchronize load state (`load_active` and monotonic `load_seq`) at `now_ms`,
    /// arming or extending the post-load settling holdoff whenever a load finishes.
    pub fn sync_load_state(&mut self, load_active: bool, load_seq: u16, now_ms: u64) {
        let seq_advanced = load_seq != self.last_load_seq;
        self.last_load_seq = load_seq;
        let ended_now = (self.load_busy && !load_active) || (!load_active && seq_advanced);
        self.load_busy = load_active;
        if ended_now {
            let until = now_ms.saturating_add(self.settle_holdoff_ms);
            self.holdoff_until_ms = match self.holdoff_until_ms {
                Some(prev) if prev > until => Some(prev),
                _ => Some(until),
            };
        } else if !load_active {
            if let Some(until) = self.holdoff_until_ms {
                if now_ms >= until {
                    self.holdoff_until_ms = None;
                }
            }
        }
    }

    /// Returns `true` if a heavy load is active or the post-load settling holdoff has not expired.
    pub const fn is_holding_off(&self, now_ms: u64) -> bool {
        if self.load_busy {
            return true;
        }
        match self.holdoff_until_ms {
            Some(until) => now_ms < until,
            None => false,
        }
    }

    /// Check whether a fresh idle-OCV ADC sample may be taken at `now_ms`.
    pub fn can_sample_now(&mut self, now_ms: u64, load_active: bool, load_seq: u16) -> bool {
        self.sync_load_state(load_active, load_seq, now_ms);
        !self.is_holding_off(now_ms)
    }

    /// Observe a calibrated battery voltage sample (`raw_mv`) at `now_ms`.
    ///
    /// While a heavy load is active or within `settle_holdoff_ms` after load end,
    /// `raw_mv` is discarded and the previous settled idle-OCV voltage is returned
    /// unchanged. Otherwise, `raw_mv` is passed through a 3-sample median filter and
    /// a 1/4 integer EMA (`(prev * 3 + median + 2) / 4`).
    pub fn observe(
        &mut self,
        raw_mv: u16,
        now_ms: u64,
        load_active: bool,
        load_seq: u16,
    ) -> Option<u16> {
        self.sync_load_state(load_active, load_seq, now_ms);
        if self.is_holding_off(now_ms) {
            return self.settled_mv;
        }

        let idx = self.window_idx as usize;
        self.window[idx] = raw_mv;
        self.window_idx = ((idx + 1) % 3) as u8;
        if self.window_len < 3 {
            self.window_len += 1;
        }

        let med = match self.window_len {
            1 => self.window[0],
            2 => (u32::from(self.window[0]) + u32::from(self.window[1])).div_ceil(2) as u16,
            _ => median3_u16(self.window[0], self.window[1], self.window[2]),
        };

        let smoothed = match self.settled_mv {
            None => med,
            Some(prev) => ((u32::from(prev) * 3 + u32::from(med) + 2) / 4) as u16,
        };
        self.settled_mv = Some(smoothed);
        Some(smoothed)
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Prove that `BatterySamplerPolicy` holds off during active heavy loads and across
    /// `settle_holdoff_ms` after load completion, including when `load_seq` wraps
    /// `u16::MAX -> 0`, and never mutates `settled_mv` while holding off.
    #[kani::proof]
    fn proof_battery_sampler_holdoff_and_seq_wraparound() {
        let holdoff: u64 = kani::any();
        kani::assume(holdoff > 0 && holdoff <= 60_000);
        let init_mv: u16 = kani::any();
        let seq0: u16 = kani::any();
        let t0: u64 = kani::any();
        kani::assume(t0 <= u64::MAX - 120_000);

        let mut policy = BatterySamplerPolicy::new(holdoff);
        policy.seed_idle_sample(init_mv, seq0);

        // Active load blocks sampling and preserves settled_mv.
        let sag_mv: u16 = kani::any();
        assert!(policy.observe(sag_mv, t0, true, seq0) == Some(init_mv));
        assert!(policy.is_holding_off(t0));

        // Load ends with wrapping load_seq (including u16::MAX -> 0).
        let seq1 = seq0.wrapping_add(1);
        let t_end = t0 + 100;
        assert!(policy.observe(sag_mv, t_end, false, seq1) == Some(init_mv));
        assert!(policy.is_holding_off(t_end));

        // Strictly before t_end + holdoff: still holding off.
        let dt_before: u64 = kani::any();
        kani::assume(dt_before < holdoff);
        assert!(!policy.can_sample_now(t_end + dt_before, false, seq1));
        assert!(policy.last_settled_mv() == Some(init_mv));

        // At exact boundary t_end + holdoff: holdoff expires and sampling resumes.
        assert!(policy.can_sample_now(t_end + holdoff, false, seq1));

        // A completed brief load observed only via seq wraparound (without seeing load_active=true)
        // also arms holdoff.
        let seq2 = seq1.wrapping_add(1);
        let t_brief = t_end + holdoff + 10;
        assert!(!policy.can_sample_now(t_brief, false, seq2));
        assert!(policy.is_holding_off(t_brief));

        kani::cover!(
            seq0 == u16::MAX && seq1 == 0,
            "load_seq wraps u16::MAX -> 0"
        );
        kani::cover!(dt_before + 1 == holdoff, "1ms before holdoff expiry");
    }

    /// Prove that median-of-3 and rounded 1/4 integer EMA are overflow-free across full
    /// `u16` range and always stay bounded within `[min_sample, max_sample]`.
    #[kani::proof]
    fn proof_battery_sampler_median_and_ema_bounds() {
        let s0: u16 = kani::any();
        let s1: u16 = kani::any();
        let s2: u16 = kani::any();
        let s3: u16 = kani::any();

        let min_v = s0.min(s1).min(s2).min(s3);
        let max_v = s0.max(s1).max(s2).max(s3);

        let mut policy = BatterySamplerPolicy::new(5_000);
        let r0 = policy.observe(s0, 10, false, 0).unwrap();
        let r1 = policy.observe(s1, 20, false, 0).unwrap();
        let r2 = policy.observe(s2, 30, false, 0).unwrap();
        let r3 = policy.observe(s3, 40, false, 0).unwrap();

        assert!(r0 == s0);
        assert!(r1 >= min_v && r1 <= max_v);
        assert!(r2 >= min_v && r2 <= max_v);
        assert!(r3 >= min_v && r3 <= max_v);
        assert!(policy.last_settled_mv() == Some(r3));

        kani::cover!(s0 == u16::MAX && s1 == u16::MAX, "u16::MAX overflow-free");
        kani::cover!(s0 < s1 && s1 > s2, "spike rejected by median3");
    }
}
