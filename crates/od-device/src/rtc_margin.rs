//! Shadow policy for RTC calibration drift. Period changes are a proxy, not
//! independent observations of alarm error or radio readiness.

const EPOCH: u16 = 8192;
const WIDTH: u32 = 2000;
const LAST: usize = 31; // overflow
const FLOOR: u32 = 5_000;
const STOCK: u32 = 70_000;
const QUIET: u8 = 32;

#[derive(Clone, Copy)]
pub enum Coverage {
    P99,
    P999,
}
#[derive(Clone, Copy)]
pub enum Confidence {
    C95,
    C99,
}

#[derive(Clone, Copy)]
pub struct Policy {
    pub coverage: Coverage,
    pub confidence: Confidence,
}

impl Policy {
    // Minimum n for P(Binomial(n, 1-coverage) <= k) <= 1-confidence
    // with k = 0 (maximum) or 1 (second largest). Fixed-sample IID only.
    fn thresholds(self) -> [u16; 2] {
        match (self.coverage, self.confidence) {
            (Coverage::P99, Confidence::C95) => [299, 473],
            (Coverage::P99, Confidence::C99) => [459, 662],
            (Coverage::P999, Confidence::C95) => [2995, 4742],
            (Coverage::P999, Confidence::C99) => [4603, 6636],
        }
    }
}

#[derive(Default)]
struct Epoch {
    bins: [u16; 32],
    count: u16,
    sum: i32,
    squares: u64,
}

/// An empirical envelope anchored to the calibrated experiment. This is not
/// a tolerance bound. Clamped between the 5,000 ppm (0.5%) floor and stock.
#[derive(Default)]
struct FastEnvelope {
    recent: [u16; 8],
    next: usize,
    ppm: u32,
}

impl FastEnvelope {
    fn push(&mut self, magnitude: u16) {
        self.recent[self.next] = magnitude;
        self.next = (self.next + 1) % self.recent.len();
        let peak = u32::from(self.recent.iter().copied().max().unwrap_or_default());
        // Allow a second step of equal size plus 2,000 ppm for noise.
        let target = (2 * peak + WIDTH).clamp(FLOOR, STOCK);
        self.ppm = target.max(self.ppm.saturating_sub(5_000));
    }
}

pub struct Estimate {
    /// Fast experimental alternative. None means use stock.
    pub fast_ppm: Option<u32>,
    pub samples: u16,
    pub signed_sum_ppm: i64,
    pub sum_squares_ppm2: u64,
    /// None means clear the override, including during warmup.
    pub margin_ppm: Option<u32>,
}

pub struct Estimator {
    policy: Policy,
    fast: FastEnvelope,
    current: Epoch,
    previous: Epoch,
    margin: u32,
    quiet: u8,
    previous_period: u32,
    previous_ms: u32,
}

impl Estimator {
    pub fn new(policy: Policy) -> Self {
        Self {
            policy,
            fast: FastEnvelope::default(),
            current: Epoch::default(),
            previous: Epoch::default(),
            margin: STOCK,
            quiet: 0,
            previous_period: 0,
            previous_ms: 0,
        }
    }

    /// Reset on clock changes, invalid calibration, gaps or independent late alarms.
    pub fn reset(&mut self) {
        *self = Self::new(self.policy);
    }

    /// Feed exactly once per completed calibration, before replacing the old
    /// period. Both periods must have the same scale. Positive means late.
    pub fn observe_at(&mut self, now_ms: u32, old: u32, new: u32, max_gap_ms: u32) -> Estimate {
        if self.previous_period != 0
            && (self.previous_period != old
                || !(1..=max_gap_ms).contains(&now_ms.wrapping_sub(self.previous_ms)))
        {
            self.reset();
        }
        self.previous_ms = now_ms;
        self.previous_period = new;
        self.observe(old, new)
    }

    fn observe(&mut self, old: u32, new: u32) -> Estimate {
        if old == 0 || new == 0 {
            self.reset();
            return self.estimate();
        }
        let magnitude = (u64::from(old.abs_diff(new)) * 1_000_000).div_ceil(u64::from(old));
        let bin = magnitude.div_ceil(u64::from(WIDTH)).min(LAST as u64) as usize;
        if self.current.count == EPOCH {
            self.previous = core::mem::take(&mut self.current);
        }
        // Absolute residuals cover both drift directions. Clamp before summing:
        // 8192 * 60000 fits i32 and 8192 * 60000² fits u64.
        if bin == LAST {
            self.reset();
            self.current.bins[LAST] = 1;
            return self.estimate();
        }
        self.fast.push(magnitude as u16);
        let epoch = &mut self.current;
        epoch.bins[bin] += 1;
        epoch.count += 1;
        epoch.sum += if new < old {
            -(magnitude as i32)
        } else {
            magnitude as i32
        };
        epoch.squares += magnitude * magnitude;

        let n = epoch.count + self.previous.count;
        let [first, second] = self.policy.thresholds();
        if n >= first {
            let mut skip = u16::from(n >= second);
            let rank = (0..LAST)
                .rev()
                .find(|&i| {
                    let count = epoch.bins[i] + self.previous.bins[i];
                    if count > skip {
                        return true;
                    }
                    skip -= count;
                    false
                })
                .unwrap_or(LAST);
            // One extra bin for headroom. Never let rank selection hide a
            // sudden excursion, even when it is the only outlier.
            let target = ((rank.max(bin) as u32 + 1) * WIDTH).max(FLOOR);
            if target >= self.margin {
                self.margin = target;
                self.quiet = 0;
            } else {
                self.quiet += 1;
                if self.quiet == QUIET {
                    self.margin = target.max(self.margin - WIDTH);
                    self.quiet = 0;
                }
            }
        }
        self.estimate()
    }

    pub fn estimate(&self) -> Estimate {
        let samples = self.current.count + self.previous.count;
        Estimate {
            fast_ppm: (samples >= 4 && self.fast.ppm < STOCK).then_some(self.fast.ppm),
            samples,
            signed_sum_ppm: i64::from(self.current.sum) + i64::from(self.previous.sum),
            sum_squares_ppm2: self.current.squares + self.previous.squares,
            margin_ppm: (self.margin < STOCK).then_some(self.margin),
        }
    }
}

/// Default continuity gap threshold for [`Estimator::observe_at`] (65 s).
/// Covers the 25 s steady-state refresh cadence plus normal BLE connections,
/// image updates, and trace drains (~3–35 s) without resetting learned drift
/// statistics back to a 75 s warmup at 70 ms guard. Shared by firmware and
/// offline replay tools (`examples/rtc_replay.rs`).
pub const DEFAULT_OBSERVE_MAX_GAP_MS: u32 = 65_000;

/// Default refresh cadence for an installed RC calibration (25 s, well inside
/// [`DEFAULT_OBSERVE_MAX_GAP_MS`]).
pub const CALIBRATED_GUARD_REFRESH_US: u64 = 25_000_000;
/// Hard safety expiry for an installed RC calibration (35 s), providing 10 s of
/// overlap across refresh + sleep installation so normal refreshes never drop to
/// the 7% (70 ms) stock fallback while a genuinely stalled refresh still fails safe.
pub const CALIBRATED_GUARD_HARD_EXPIRY_US: u64 = 35_000_000;
/// Retry interval when a staged calibration has not yet been installed by a sleep entry.
pub const CALIBRATED_GUARD_RETRY_US: u64 = 2_000_000;

/// Tracks installed vs. staged RC_SLOW calibrations so overlapping refreshes
/// keep the short calibrated BLE wake guard active without a 70 ms fallback gap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CalibratedGuardState {
    installed_at_us: Option<u64>,
    pending_requested_us: Option<u64>,
    pending_generation: Option<u32>,
    idle_enabled: bool,
}

impl CalibratedGuardState {
    pub const fn new() -> Self {
        Self {
            installed_at_us: None,
            pending_requested_us: None,
            pending_generation: None,
            idle_enabled: false,
        }
    }

    /// Record that a new RC calibration has been measured and staged for installation
    /// on the next light sleep. Preserves any currently valid `installed_at_us` so the
    /// short guard stays active while the new period waits to be installed.
    pub fn record_staged(&mut self, now_us: u64, current_generation: u32) {
        self.pending_requested_us = Some(now_us);
        self.pending_generation = Some(current_generation);
    }

    /// Synchronize against the current installed generation and idle state.
    /// Returns `Some(remaining_us)` while an installed calibration is within
    /// [`CALIBRATED_GUARD_HARD_EXPIRY_US`], or `None` when the caller must fall
    /// back to the stock 7% guard.
    pub fn sync(&mut self, now_us: u64, current_generation: u32, idle_guard: bool) -> Option<u64> {
        if !idle_guard {
            *self = Self::new();
            return None;
        }
        self.idle_enabled = true;
        if self
            .pending_generation
            .is_some_and(|pending_gen| pending_gen != current_generation)
        {
            self.installed_at_us = self.pending_requested_us;
            self.pending_generation = None;
            self.pending_requested_us = None;
        }
        let installed_at = self.installed_at_us?;
        let elapsed = now_us.saturating_sub(installed_at);
        if elapsed >= CALIBRATED_GUARD_HARD_EXPIRY_US {
            self.installed_at_us = None;
            return None;
        }
        Some(CALIBRATED_GUARD_HARD_EXPIRY_US - elapsed)
    }

    /// Whether a fresh RC calibration should be measured on this wake.
    pub fn is_measurement_due(&self, now_us: u64) -> bool {
        if !self.idle_enabled {
            return false;
        }
        if let Some(req) = self.pending_requested_us {
            return now_us.saturating_sub(req) >= CALIBRATED_GUARD_RETRY_US;
        }
        match self.installed_at_us {
            Some(inst) => now_us.saturating_sub(inst) >= CALIBRATED_GUARD_REFRESH_US,
            None => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn estimator() -> Estimator {
        Estimator::new(Policy {
            coverage: Coverage::P99,
            confidence: Confidence::C95,
        })
    }

    #[test]
    fn fast_guard_holds_shocks_and_recovers_gradually() {
        let mut e = estimator();
        for _ in 0..3 {
            assert_eq!(e.observe(1_000_000, 1_000_000).fast_ppm, None);
        }
        assert_eq!(e.observe(1_000_000, 1_000_000).fast_ppm, Some(5_000));
        assert_eq!(e.observe(1_000_000, 981_000).fast_ppm, Some(40_000));
        for _ in 0..7 {
            assert_eq!(e.observe(1_000_000, 1_000_000).fast_ppm, Some(40_000));
        }
        for expected in [35_000, 30_000, 25_000, 20_000, 15_000, 10_000, 5_000] {
            assert_eq!(e.observe(1_000_000, 1_000_000).fast_ppm, Some(expected));
        }
        assert_eq!(e.observe(1_000_000, 1_034_000).fast_ppm, None);
        assert_eq!(e.observe(0, 0).fast_ppm, None);
        assert_eq!(e.observe(1, 1).fast_ppm, None);
    }

    #[test]
    fn warmup_outlier_recovery_and_failure() {
        let mut e = estimator();
        assert!(core::mem::size_of::<Estimator>() <= 256);
        for _ in 0..329 {
            assert_eq!(e.observe(1_000_000, 1_000_000).margin_ppm, None);
        }
        assert_eq!(e.observe(1_000_000, 1_000_000).margin_ppm, Some(68_000));
        for _ in 0..1100 {
            e.observe(1_000_000, 1_000_000);
        }
        assert_eq!(e.estimate().margin_ppm, Some(5_000));
        assert_eq!(e.observe(1_000_000, 1_012_001).margin_ppm, Some(16_000));
        for _ in 0..31 {
            e.observe(1_000_000, 1_000_000);
        }
        assert_eq!(e.observe(1_000_000, 1_000_000).margin_ppm, Some(14_000));
        assert_eq!(e.observe(1_000_000, 980_000).margin_ppm, Some(22_000));
        for _ in 0..96 {
            e.observe(1_000_000, 1_000_000);
        }
        assert_eq!(e.estimate().margin_ppm, Some(16_000));
        assert_eq!(e.observe(1, u32::MAX).margin_ppm, None);
        assert_eq!(e.observe(1, 1).samples, 1);
        assert_eq!(e.observe(0, 1).samples, 0);
        assert_eq!(e.observe(1, 0).samples, 0);
    }

    #[test]
    fn timestamps_wrap_but_gaps_and_uninstalled_periods_restart_learning() {
        let mut e = estimator();
        assert_eq!(e.observe_at(u32::MAX - 100, 1000, 1001, 32000).samples, 1);
        assert_eq!(e.observe_at(30000, 1001, 1002, 32000).samples, 2);
        assert_eq!(e.observe_at(62001, 1002, 1003, 32000).samples, 1);
        assert_eq!(e.observe_at(92001, 1001, 1002, 32000).samples, 1);
    }

    #[test]
    fn default_65s_gap_policy_boundaries() {
        // 32,001 ms and 65,000 ms gaps retain continuity under DEFAULT_OBSERVE_MAX_GAP_MS;
        // 65,001 ms resets learning while preserving period continuity checks.
        let mut e = estimator();
        assert_eq!(
            e.observe_at(25_000, 3_000_000, 3_000_000, DEFAULT_OBSERVE_MAX_GAP_MS)
                .samples,
            1
        );
        assert_eq!(
            e.observe_at(57_001, 3_000_000, 3_000_000, DEFAULT_OBSERVE_MAX_GAP_MS)
                .samples,
            2
        );
        assert_eq!(
            e.observe_at(122_001, 3_000_000, 3_000_000, DEFAULT_OBSERVE_MAX_GAP_MS)
                .samples,
            3
        );
        // 65,001 ms gap (122_001 -> 187_002) resets to 1 sample.
        assert_eq!(
            e.observe_at(187_002, 3_000_000, 3_000_000, DEFAULT_OBSERVE_MAX_GAP_MS)
                .samples,
            1
        );
        // Uninstalled period (old != prev_new) still resets even within 65,000 ms.
        assert_eq!(
            e.observe_at(212_002, 2_999_000, 3_000_000, DEFAULT_OBSERVE_MAX_GAP_MS)
                .samples,
            1
        );
    }

    #[test]
    fn whole_epoch_rotation_bounds_statistics() {
        let mut e = estimator();
        for _ in 0..8192 {
            e.observe(1_000_000, 940_000);
        }
        for _ in 0..8192 {
            e.observe(1_000_000, 1_060_000);
        }
        assert_eq!(e.estimate().signed_sum_ppm, 0);
        assert_eq!(e.estimate().sum_squares_ppm2, 16384 * 60_000u64.pow(2));
        let result = e.observe(1_000_000, 1_000_000);
        assert_eq!(result.samples, 8193);
        assert_eq!(result.signed_sum_ppm, 8192 * 60000);
    }

    #[test]
    fn stricter_policy_never_recommends_less_on_same_stream() {
        let mut estimators = [Coverage::P99, Coverage::P999].map(|coverage| {
            [Confidence::C95, Confidence::C99].map(|confidence| {
                Estimator::new(Policy {
                    coverage,
                    confidence,
                })
            })
        });
        for i in 0..18000 {
            let period = 1_000_000 + if i % 2411 == 0 { 31_000 } else { i % 13000 };
            let values = estimators.each_mut().map(|pair| {
                pair.each_mut()
                    .map(|e| e.observe(1_000_000, period).margin_ppm.unwrap_or(70_000))
            });
            assert!(values[0][0] <= values[0][1] && values[1][0] <= values[1][1]);
            assert!(values[0][0] <= values[1][0] && values[0][1] <= values[1][1]);
        }
    }

    #[test]
    fn calibrated_guard_refresh_overlaps_without_fallback_and_expires_on_stall() {
        let mut g = CalibratedGuardState::new();
        // Not idle: never due, no short guard.
        assert_eq!(g.sync(0, 10, false), None);
        assert!(!g.is_measurement_due(0));

        // First idle sync: no installed calibration yet, immediately due.
        assert_eq!(g.sync(1_000_000, 10, true), None);
        assert!(g.is_measurement_due(1_000_000));

        // Stage first calibration: still None until generation advances on next sleep.
        g.record_staged(1_000_000, 10);
        assert_eq!(g.sync(1_000_000, 10, true), None);
        assert!(!g.is_measurement_due(1_500_000));

        // Sleep installs generation 11 -> short guard activates with full 35 s window.
        let rem = g.sync(2_000_000, 11, true).expect("guard active");
        assert_eq!(rem, CALIBRATED_GUARD_HARD_EXPIRY_US - 1_000_000);
        assert!(!g.is_measurement_due(25_999_999));

        // At 25 s since installed_at (26 s): measurement is due, stage new period while
        // generation is still 11 -> short guard MUST stay active (10 s overlap, no 70 ms spike!).
        assert!(g.is_measurement_due(26_000_000));
        g.record_staged(26_000_000, 11);
        let overlap_rem = g
            .sync(26_000_000, 11, true)
            .expect("guard must remain active during staged refresh");
        assert_eq!(overlap_rem, 10_000_000);

        // Next sleep installs generation 12 -> promotes installed_at to 26 s.
        let promoted_rem = g.sync(27_000_000, 12, true).expect("promoted guard");
        assert_eq!(promoted_rem, CALIBRATED_GUARD_HARD_EXPIRY_US - 1_000_000);

        // If refreshes stall past 35 s since installed_at (26 + 35 = 61 s), fail safe to None.
        assert_eq!(g.sync(61_000_000, 12, true), None);
        assert!(g.is_measurement_due(61_000_000));
    }
}
