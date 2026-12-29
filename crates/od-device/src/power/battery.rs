//! Battery write-safety thresholds, telemetry cadence, and idle-OCV sampler policy (`OD-185`, `OD-194`).
//!
//! [`BatterySamplerPolicy`] is re-exported directly from [`miser::battery`].

pub use miser::battery::{
    is_battery_safe_for_flash_write, median3_u16, BatteryChemistry, BatterySamplerPolicy,
    DEFAULT_BATTERY_MIN_INTERVAL_MS, DEFAULT_POST_LOAD_HOLDOFF_MS,
};

use od_proto::battery::min_safe_write_mv;
use od_proto::generated::wire_constants::{CapacityEstimator, PowerMode};

/// Minimum battery voltage (mV) allowed for risky flash writes or panel refreshes on default 1S Li-Ion.
pub const LOW_BATTERY_GUARD_MV: u16 =
    min_safe_write_mv(CapacityEstimator::LiIon, PowerMode::Battery);

/// Default post-load settling holdoff (ms) after an EPD refresh or heavy radio TX
/// before accepting a fresh idle-OCV battery measurement into MSD telemetry.
pub const DEFAULT_BATTERY_SETTLE_HOLDOFF_MS: u32 = DEFAULT_POST_LOAD_HOLDOFF_MS;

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

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Prove that `BatterySamplerPolicy` holds off during active heavy loads and across
    /// `post_tx_holdoff_ms` after load completion, including when `load_seq` wraps
    /// `u16::MAX -> 0`, and never mutates `ema_mv` while holding off.
    #[kani::proof]
    fn proof_battery_sampler_holdoff_and_seq_wraparound() {
        let holdoff: u32 = kani::any();
        kani::assume(holdoff > 0 && holdoff <= 60_000);
        let init_mv: u16 = kani::any();
        let seq0: u16 = kani::any();
        let t0: u64 = kani::any();
        kani::assume(t0 <= u64::MAX - 120_000);

        let mut policy = BatterySamplerPolicy::new(holdoff, 0, 2);
        policy.seed_idle_sample(init_mv, seq0);

        // Active load blocks sampling and preserves ema_mv.
        let sag_mv: u16 = kani::any();
        policy.sync_load_state(true, seq0, t0);
        assert!(policy.record_sample(t0, sag_mv).is_none());
        assert!(!policy.droop_settled(t0));
        assert!(policy.ema_mv() == Some(init_mv));

        // Load ends with wrapping load_seq (including u16::MAX -> 0).
        let seq1 = seq0.wrapping_add(1);
        let t_end = t0 + 100;
        policy.sync_load_state(false, seq1, t_end);
        assert!(policy.record_sample(t_end, sag_mv).is_none());
        assert!(!policy.droop_settled(t_end));
        assert!(policy.ema_mv() == Some(init_mv));

        // Strictly before t_end + holdoff: still holding off.
        let dt_before: u32 = kani::any();
        kani::assume(dt_before < holdoff);
        assert!(!policy.can_sample_now(t_end + u64::from(dt_before), false, seq1));
        assert!(policy.ema_mv() == Some(init_mv));

        // At exact boundary t_end + holdoff: holdoff expires and sampling resumes.
        assert!(policy.can_sample_now(t_end + u64::from(holdoff), false, seq1));

        // A completed brief load observed only via seq wraparound (without seeing load_active=true)
        // also arms holdoff.
        let seq2 = seq1.wrapping_add(1);
        let t_brief = t_end + u64::from(holdoff) + 10;
        assert!(!policy.can_sample_now(t_brief, false, seq2));
        assert!(!policy.droop_settled(t_brief));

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

        let mut policy = BatterySamplerPolicy::new(5_000, 0, 2);
        let Some(r0) = policy.record_sample(10, s0) else {
            panic!("settled sample 0 must be accepted");
        };
        let Some(r1) = policy.record_sample(20, s1) else {
            panic!("settled sample 1 must be accepted");
        };
        let Some(r2) = policy.record_sample(30, s2) else {
            panic!("settled sample 2 must be accepted");
        };
        let Some(r3) = policy.record_sample(40, s3) else {
            panic!("settled sample 3 must be accepted");
        };

        assert!(r0 == s0);
        assert!(r1 >= min_v && r1 <= max_v);
        assert!(r2 >= min_v && r2 <= max_v);
        assert!(r3 >= min_v && r3 <= max_v);
        assert!(policy.ema_mv() == Some(r3));

        kani::cover!(s0 == u16::MAX && s1 == u16::MAX, "u16::MAX overflow-free");
        kani::cover!(s0 < s1 && s1 > s2, "spike rejected by median3");
    }
}
