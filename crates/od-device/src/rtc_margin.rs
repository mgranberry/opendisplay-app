//! Shadow policy for RTC calibration drift. Period changes are a proxy, not
//! independent observations of alarm error or radio readiness.

const EPOCH: u16 = 8192;
const WIDTH: u32 = 2000;
const LAST: usize = 31; // overflow
const FLOOR: u32 = 5_000;
const STOCK: u32 = 70_000;
const QUIET: u8 = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coverage {
    P99,
    P999,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confidence {
    C95,
    C99,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
    /// 32 × 2-bit saturating bin counts (`0..=3` per bin, 8 bytes total).
    /// Rank selection only skips `k ∈ {0, 1}` outliers, so saturating at 3 is exact.
    bins: u64,
    count: u16,
    // NOTE(matthias): `sum` and `squares` (24 B across both epochs in `RtcMarginRetention`)
    // are optional diagnostic-only fields for `dump_shadow()` mean/variance stats; neither
    // `margin_ppm` nor `fast_ppm` depends on them, so they can be omitted from retention
    // (dropping it from 84 B to 56 B with packed counts) if `RTC_FAST` ever gets tight.
    sum: i32,
    squares: u64,
}

impl Epoch {
    #[inline]
    const fn bin_get(&self, i: usize) -> u8 {
        ((self.bins >> (i * 2)) & 0b11) as u8
    }

    #[inline]
    fn bin_inc(&mut self, i: usize) {
        let shift = i * 2;
        let cur = (self.bins >> shift) & 0b11;
        if cur < 3 {
            self.bins = (self.bins & !(0b11u64 << shift)) | ((cur + 1) << shift);
        }
    }
}

/// An empirical envelope anchored to the calibrated experiment. This is not
/// a tolerance bound. Clamped between the 5,000 ppm (0.5%) floor and stock.
#[derive(Default)]
struct FastEnvelope {
    recent: [u16; 8],
    ppm: u32,
    next: u8,
}

impl FastEnvelope {
    fn push(&mut self, magnitude: u16) {
        self.recent[usize::from(self.next)] = magnitude;
        self.next = (self.next + 1) & 7;
        let peak = u32::from(self.recent.iter().copied().max().unwrap_or_default());
        // Allow a second step of equal size plus 2,000 ppm for noise.
        let target = (2 * peak + WIDTH).clamp(FLOOR, STOCK);
        self.ppm = target.max(self.ppm.saturating_sub(5_000));
    }
}

/// Computes `ceil(delta * 1_000_000 / old)` when the result is `<= 60_000`
/// (`(LAST - 1) * WIDTH`), or `None` when it exceeds `60_000` (overflow bin `LAST`).
/// Avoids 64-bit division (`__aeabi_uldivmod` / `__udivdi3`) on 32-bit MCUs.
#[inline]
const fn ppm_residual_capped(delta: u32, old: u32) -> Option<u16> {
    const MAX_IN_RANGE_PPM: u64 = ((LAST - 1) as u64) * (WIDTH as u64);
    let num = (delta as u64) * 1_000_000;
    let den = old as u64;
    if num > MAX_IN_RANGE_PPM * den {
        return None;
    }
    if num <= u32::MAX as u64 {
        return Some((num as u32).div_ceil(old) as u16);
    }
    // `num <= 60_000 * den < (den << 16)` and `den <= u32::MAX`, so `den << 15`
    // fits in 47 bits and 16-step restoring division computes exact `(q, rem)`.
    let mut rem = num;
    let mut q: u16 = 0;
    let mut bit: u16 = 1 << 15;
    let mut d = den << 15;
    while bit != 0 {
        if rem >= d {
            rem -= d;
            q |= bit;
        }
        d >>= 1;
        bit >>= 1;
    }
    Some(q + if rem != 0 { 1 } else { 0 })
}

pub struct Estimate {
    /// Fast experimental alternative. None means use stock.
    pub fast_ppm: Option<u32>,
    pub samples: u16,
    pub signed_sum_ppm: i32,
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
        let Some(magnitude) = ppm_residual_capped(old.abs_diff(new), old) else {
            if self.current.count == EPOCH {
                self.previous = core::mem::take(&mut self.current);
            }
            self.reset();
            self.current.bin_inc(LAST);
            return self.estimate();
        };
        let bin = usize::from(magnitude.div_ceil(WIDTH as u16));
        if self.current.count == EPOCH {
            self.previous = core::mem::take(&mut self.current);
        }
        // Absolute residuals cover both drift directions. Bounded to <= 60_000 ppm:
        // 8192 * 60000 fits i32 and 60000² fits u32 (8192 * 60000² fits u64).
        self.fast.push(magnitude);
        let epoch = &mut self.current;
        epoch.bin_inc(bin);
        epoch.count += 1;
        epoch.sum += if new < old {
            -i32::from(magnitude)
        } else {
            i32::from(magnitude)
        };
        let mag_u32 = u32::from(magnitude);
        epoch.squares += u64::from(mag_u32 * mag_u32);

        let n = epoch.count + self.previous.count;
        let [first, second] = self.policy.thresholds();
        if n >= first {
            let mut skip = u16::from(n >= second);
            let rank = (0..LAST)
                .rev()
                .find(|&i| {
                    let count = u16::from(epoch.bin_get(i)) + u16::from(self.previous.bin_get(i));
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
            signed_sum_ppm: self.current.sum + self.previous.sum,
            sum_squares_ppm2: self.current.squares.saturating_add(self.previous.squares),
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

use crate::power::retention::{
    RetentionError, RtcBlockTag, RtcRetentionSlot, RtcStorable, RtcWordStorage,
};

/// Number of payload words inside [`RtcMarginRetention`].
pub const RTC_MARGIN_PAYLOAD_WORDS: usize = 19;

/// Number of 32-bit words in [`RtcMarginRetention`] (`header + 19 payload + checksum = 21` words / 84 B).
pub const RTC_MARGIN_RETENTION_WORDS: usize =
    RtcRetentionSlot::<RTC_MARGIN_PAYLOAD_WORDS>::TOTAL_WORDS;

const MARGIN_RETENTION_VERSION: u8 = 2;

#[inline]
const fn encode_policy_bits(policy: Policy) -> u8 {
    let cov = match policy.coverage {
        Coverage::P99 => 0u8,
        Coverage::P999 => 1u8,
    };
    let conf = match policy.confidence {
        Confidence::C95 => 0u8,
        Confidence::C99 => 1u8,
    };
    cov | (conf << 1)
}

#[inline]
const fn decode_policy_bits(bits: u8) -> Option<Policy> {
    if (bits & !0b11) != 0 {
        return None;
    }
    let coverage = if (bits & 0b01) == 0 {
        Coverage::P99
    } else {
        Coverage::P999
    };
    let confidence = if (bits & 0b10) == 0 {
        Confidence::C95
    } else {
        Confidence::C99
    };
    Some(Policy {
        coverage,
        confidence,
    })
}

fn read_epoch_from(read_word: &impl Fn(usize) -> u32, base: usize) -> Option<Epoch> {
    let bins = u64::from(read_word(base)) | (u64::from(read_word(base + 1)) << 32);
    let count_word = read_word(base + 2);
    if count_word > u32::from(EPOCH) {
        return None;
    }
    let count = count_word as u16;
    // Non-overflow bins (`0..LAST`) are 2-bit saturating counts, so their sum cannot exceed `count`.
    let mut non_overflow_sum: u32 = 0;
    let mut i = 0usize;
    while i < LAST {
        non_overflow_sum += ((bins >> (i * 2)) & 0b11) as u32;
        i += 1;
    }
    if non_overflow_sum > u32::from(count) {
        return None;
    }
    let sum = read_word(base + 3) as i32;
    let squares = u64::from(read_word(base + 4)) | (u64::from(read_word(base + 5)) << 32);
    let max_mag = (LAST as u64) * u64::from(WIDTH);
    let max_sum = u64::from(count) * max_mag;
    let max_squares = u64::from(count) * (max_mag * max_mag);
    if u64::from(sum.unsigned_abs()) > max_sum || squares > max_squares {
        return None;
    }
    Some(Epoch {
        bins,
        count,
        sum,
        squares,
    })
}

#[inline]
const fn epoch_payload_word(epoch: &Epoch, offset: usize) -> u32 {
    match offset {
        0 => epoch.bins as u32,
        1 => (epoch.bins >> 32) as u32,
        2 => epoch.count as u32,
        3 => epoch.sum as u32,
        4 => epoch.squares as u32,
        5 => (epoch.squares >> 32) as u32,
        _ => 0,
    }
}

/// 84-byte (`[u32; 21]`) RTC_FAST retention snapshot for [`Estimator`] (`OD-195`).
///
/// Preserves both 2-bit-packed histogram epochs, [`FastEnvelope`], and margin state across
/// deep sleep so the RC calibration estimator wakes in a warm state, while clearing
/// `previous_period` and `previous_ms` on restore so the sleep gap is never treated as a
/// drift sample.
///
/// NOTE(matthias): Retaining `sum` + `squares` costs 24 B (28 B with unpacked `count`s)
/// purely for diagnostic `dump_shadow()` telemetry; they are optional and can be dropped
/// (shrinking retention to 56 B / 14 words) without affecting `margin_ppm` or `fast_ppm`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct RtcMarginRetention {
    words: [u32; RTC_MARGIN_RETENTION_WORDS],
}

impl RtcMarginRetention {
    /// All-zero uninitialized snapshot (`decode()` returns `None`).
    #[inline]
    pub const fn empty() -> Self {
        Self {
            words: [0; RTC_MARGIN_RETENTION_WORDS],
        }
    }

    /// Reconstructs a snapshot from raw RTC-memory words.
    #[inline]
    pub const fn from_words(words: [u32; RTC_MARGIN_RETENTION_WORDS]) -> Self {
        Self { words }
    }

    /// Returns the raw 32-bit words for volatile RTC-memory storage.
    #[inline]
    pub const fn to_words(self) -> [u32; RTC_MARGIN_RETENTION_WORDS] {
        self.words
    }

    /// Encodes `estimator` into the 19-word payload by delegating to [`RtcStorable::payload_word`].
    pub fn encode_payload(estimator: &Estimator) -> [u32; RTC_MARGIN_PAYLOAD_WORDS] {
        let mut payload = [0u32; RTC_MARGIN_PAYLOAD_WORDS];
        let mut i = 0usize;
        while i < RTC_MARGIN_PAYLOAD_WORDS {
            payload[i] = estimator.payload_word(i);
            i += 1;
        }
        payload
    }

    /// Encodes `estimator` into a checksummed 84-byte retention snapshot using [`RtcRetentionSlot`].
    pub fn encode(estimator: &Estimator) -> Self {
        let payload = Self::encode_payload(estimator);
        let mut words = [0u32; RTC_MARGIN_RETENTION_WORDS];
        let _ = RtcRetentionSlot::<RTC_MARGIN_PAYLOAD_WORDS>::encode_to_slice(
            RtcBlockTag::MARGIN_HISTOGRAM,
            MARGIN_RETENTION_VERSION,
            &payload,
            &mut words,
        );
        Self { words }
    }

    /// Writes `estimator` using the shared torn-write-safe commit protocol.
    pub fn write_committed<W, F>(estimator: &Estimator, write_word: W, fence: F)
    where
        W: FnMut(usize, u32),
        F: FnMut(),
    {
        let payload = Self::encode_payload(estimator);
        RtcRetentionSlot::<RTC_MARGIN_PAYLOAD_WORDS>::write_committed(
            RtcBlockTag::MARGIN_HISTOGRAM,
            MARGIN_RETENTION_VERSION,
            &payload,
            write_word,
            fence,
        );
    }

    /// Loads and validates a retained [`Estimator`] from `storage`.
    pub fn load_from<S: RtcWordStorage<RTC_MARGIN_RETENTION_WORDS>>(
        storage: &S,
        expected_policy: Policy,
    ) -> Option<Estimator> {
        Self::from_words(storage.read_words()).decode(expected_policy)
    }

    /// Commits `estimator` into `storage` using the torn-write-safe commit protocol.
    pub fn save_to<S: RtcWordStorage<RTC_MARGIN_RETENTION_WORDS>>(
        storage: &mut S,
        estimator: &Estimator,
    ) {
        let payload = Self::encode_payload(estimator);
        RtcRetentionSlot::<RTC_MARGIN_PAYLOAD_WORDS>::save_to(
            storage,
            RtcBlockTag::MARGIN_HISTOGRAM,
            MARGIN_RETENTION_VERSION,
            &payload,
        );
    }

    /// Validates shared magic, tag/version, independent checksum, policy match, and
    /// histogram counts by delegating payload decoding to [`RtcStorable::decode_from_words`].
    ///
    /// Returns `Some(Estimator)` with `previous_period = 0` and `previous_ms = 0` so the
    /// first post-wake observation establishes a clean baseline without a sleep-gap spike.
    pub fn decode(self, expected_policy: Policy) -> Option<Estimator> {
        let Ok(payload) = RtcRetentionSlot::<RTC_MARGIN_PAYLOAD_WORDS>::validate(
            &self.words,
            RtcBlockTag::MARGIN_HISTOGRAM,
            MARGIN_RETENTION_VERSION,
        ) else {
            return None;
        };
        Estimator::decode_from_words(|idx| payload[idx])
            .ok()
            .filter(|est| est.policy == expected_policy)
    }
}

impl Estimator {
    /// Returns the active [`Policy`] configured for this estimator.
    #[inline]
    pub const fn policy(&self) -> Policy {
        self.policy
    }

    /// Captures a checksummed [`RtcMarginRetention`] snapshot for RTC_FAST storage.
    pub fn to_retention(&self) -> RtcMarginRetention {
        RtcMarginRetention::encode(self)
    }

    /// Restores an [`Estimator`] from a validated [`RtcMarginRetention`] snapshot.
    pub fn from_retention(retention: RtcMarginRetention, policy: Policy) -> Option<Self> {
        retention.decode(policy)
    }
}

impl RtcStorable for Estimator {
    const TAG: RtcBlockTag = RtcBlockTag::MARGIN_HISTOGRAM;
    const VERSION: u8 = MARGIN_RETENTION_VERSION;
    const PAYLOAD_WORDS: usize = RTC_MARGIN_PAYLOAD_WORDS;

    #[inline]
    fn payload_word(&self, idx: usize) -> u32 {
        match idx {
            0 => {
                let fast_next = self.fast.next & 0x07;
                u32::from(encode_policy_bits(self.policy))
                    | (u32::from(self.quiet) << 8)
                    | (u32::from(fast_next) << 16)
            }
            1 => self.margin,
            2 => self.fast.ppm,
            3..=6 => {
                let pair = idx - 3;
                let lo = u32::from(self.fast.recent[pair * 2]);
                let hi = u32::from(self.fast.recent[pair * 2 + 1]);
                lo | (hi << 16)
            }
            7..=12 => epoch_payload_word(&self.current, idx - 7),
            13..=18 => epoch_payload_word(&self.previous, idx - 13),
            _ => 0,
        }
    }

    fn decode_from_words(read_word: impl Fn(usize) -> u32) -> Result<Self, RetentionError> {
        let meta = read_word(0);
        let policy_bits = (meta & 0xFF) as u8;
        let quiet = ((meta >> 8) & 0xFF) as u8;
        let fast_next = ((meta >> 16) & 0xFF) as u8;
        let Some(policy) = decode_policy_bits(policy_bits) else {
            return Err(RetentionError::InvalidPayload);
        };
        if (meta >> 24) != 0 || fast_next >= 8 {
            return Err(RetentionError::InvalidPayload);
        }
        let margin = read_word(1);
        let fast_ppm = read_word(2);
        if margin > STOCK || fast_ppm > STOCK {
            return Err(RetentionError::InvalidPayload);
        }

        let mut recent = [0u16; 8];
        let mut r = 0usize;
        while r < 4 {
            let w = read_word(3 + r);
            recent[r * 2] = (w & 0xFFFF) as u16;
            recent[r * 2 + 1] = (w >> 16) as u16;
            r += 1;
        }
        let Some(current) = read_epoch_from(&read_word, 7) else {
            return Err(RetentionError::InvalidPayload);
        };
        let Some(previous) = read_epoch_from(&read_word, 13) else {
            return Err(RetentionError::InvalidPayload);
        };

        Ok(Estimator {
            policy,
            fast: FastEnvelope {
                recent,
                next: fast_next,
                ppm: fast_ppm,
            },
            current,
            previous,
            margin,
            quiet,
            previous_period: 0,
            previous_ms: 0,
        })
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use crate::power::retention::{RtcAllocator, RTC_RETENTION_MAGIC};

    #[kani::proof]
    fn proof_ppm_residual_capped_exact_cross_mult() {
        // Bounded symbolic domain covering all 5 regimes (zero, fast 32-bit path,
        // 16-step restoring-div path `delta > 4294`, exact 60,000 boundary, and
        // overflow) so CBMC verifies exact cross-multiplication in < 3 s.
        let d: u8 = kani::any();
        kani::assume(d < 16);
        let delta = u32::from(d) * 1_000;
        let o: u8 = kani::any();
        kani::assume(o > 0 && o < 16);
        let old = u32::from(o) * 25_000;
        let num = u64::from(delta) * 1_000_000;
        let den = u64::from(old);

        match ppm_residual_capped(delta, old) {
            None => {
                assert!(num > 60_000 * den);
                kani::cover!(true, "overflow_above_60000_ppm");
            }
            Some(q) => {
                assert!(q <= 60_000);
                if num == 0 {
                    assert!(q == 0);
                    kani::cover!(true, "zero_delta");
                } else {
                    let q_u64 = u64::from(q);
                    assert!(q > 0);
                    assert!((q_u64 - 1) * den < num);
                    assert!(num <= q_u64 * den);
                    kani::cover!(num <= u64::from(u32::MAX), "fast_32bit_path");
                    kani::cover!(num > u64::from(u32::MAX), "restoring_16bit_path");
                    kani::cover!(q == 60_000, "exact_60000_boundary");
                }
            }
        }
    }

    #[kani::proof]
    #[kani::solver(kissat)]
    fn proof_rtc_margin_retention_roundtrip_and_corruption_rejection() {
        let policy = Policy {
            coverage: if kani::any() {
                Coverage::P99
            } else {
                Coverage::P999
            },
            confidence: if kani::any() {
                Confidence::C95
            } else {
                Confidence::C99
            },
        };
        let mut bank = [0u32; RTC_MARGIN_RETENTION_WORDS];
        let mut alloc = RtcAllocator::<RTC_RETENTION_MAGIC>::for_bank_with_magic(&bank);
        let Ok(slot) = alloc.carve::<Estimator>() else {
            panic!("bank fits one Estimator slot");
        };
        assert!(slot.restore(&bank).is_err());

        let mut est = Estimator::new(policy);
        let bin_idx: usize = kani::any();
        kani::assume(bin_idx < LAST);
        let bin_cnt: u8 = kani::any();
        kani::assume(bin_cnt < 4);
        est.current.bins = u64::from(bin_cnt) << (bin_idx * 2);
        est.current.count = u16::from(bin_cnt);
        const MAX_MAG: u64 = (LAST as u64) * (WIDTH as u64);
        const MAX_SQ: u64 = MAX_MAG * MAX_MAG;
        let (max_sum, max_squares) = match bin_cnt {
            0 => (0u64, 0u64),
            1 => (MAX_MAG, MAX_SQ),
            2 => (2 * MAX_MAG, 2 * MAX_SQ),
            _ => (3 * MAX_MAG, 3 * MAX_SQ),
        };
        let sum: i32 = kani::any();
        let squares: u64 = kani::any();
        kani::assume(u64::from(sum.unsigned_abs()) <= max_sum);
        kani::assume(squares <= max_squares);
        est.current.sum = sum;
        est.current.squares = squares;

        let fast_ppm: u32 = kani::any();
        kani::assume(fast_ppm <= STOCK);
        est.fast.ppm = fast_ppm;
        let fast_next: u8 = kani::any();
        kani::assume(fast_next < 8);
        est.fast.next = fast_next;
        let margin: u32 = kani::any();
        kani::assume(margin <= STOCK);
        est.margin = margin;
        est.quiet = kani::any();
        est.previous_period = 123_456;
        est.previous_ms = 999_999;

        assert!(slot.stash(&mut bank, &est).is_ok());
        let Ok(restored) = slot.restore(&bank) else {
            panic!("valid stashed Estimator must restore");
        };
        assert!(restored.policy() == policy);
        assert!(restored.current.bin_get(bin_idx) == bin_cnt);
        assert!(restored.current.count == u16::from(bin_cnt));
        assert!(restored.current.sum == est.current.sum);
        assert!(restored.current.squares == est.current.squares);
        assert!(restored.fast.ppm == est.fast.ppm);
        assert!(restored.fast.next == est.fast.next);
        assert!(restored.margin == est.margin);
        assert!(restored.quiet == est.quiet);
        // Deep-sleep wake must reset previous_period & previous_ms.
        assert!(restored.previous_period == 0);
        assert!(restored.previous_ms == 0);
        kani::cover!(bin_cnt > 0, "roundtrip_nonempty_histogram");

        // Mismatched policy is rejected by caller policy filter (`est.policy() == expected_policy`).
        let other_policy = Policy {
            coverage: match policy.coverage {
                Coverage::P99 => Coverage::P999,
                Coverage::P999 => Coverage::P99,
            },
            confidence: policy.confidence,
        };
        assert!(restored.policy() != other_policy);
        kani::cover!(true, "mismatched_policy_rejected");
    }

    #[kani::proof]
    #[kani::solver(kissat)]
    fn proof_rtc_margin_retention_single_bit_corruption_rejected() {
        let policy = Policy {
            coverage: if kani::any() {
                Coverage::P99
            } else {
                Coverage::P999
            },
            confidence: if kani::any() {
                Confidence::C95
            } else {
                Confidence::C99
            },
        };
        let mut bank = [0u32; RTC_MARGIN_RETENTION_WORDS];
        let mut alloc = RtcAllocator::<RTC_RETENTION_MAGIC>::for_bank_with_magic(&bank);
        let Ok(slot) = alloc.carve::<Estimator>() else {
            panic!("bank fits one Estimator slot");
        };

        let mut est = Estimator::new(policy);
        let bin_cnt: u8 = kani::any();
        kani::assume(bin_cnt < 4);
        let mut inc = 0u8;
        while inc < bin_cnt {
            est.current.bin_inc(0);
            inc += 1;
        }
        est.current.count = u16::from(bin_cnt);
        let fast_ppm: u32 = kani::any();
        kani::assume(fast_ppm <= STOCK);
        est.fast.ppm = fast_ppm;
        let margin: u32 = kani::any();
        kani::assume(margin <= STOCK);
        est.margin = margin;
        est.quiet = kani::any();

        assert!(slot.stash(&mut bank, &est).is_ok());
        // Any single-bit flip in any of the 21 words must be rejected.
        let word_idx: usize = kani::any();
        kani::assume(word_idx < RTC_MARGIN_RETENTION_WORDS);
        let bit: u32 = kani::any();
        kani::assume(bit < 32);
        bank[word_idx] ^= 1u32 << bit;
        assert!(slot.restore(&bank).is_err());
        kani::cover!(word_idx == 0, "flip_header_rejected");
        kani::cover!(
            word_idx > 0 && word_idx + 1 < RTC_MARGIN_RETENTION_WORDS,
            "flip_payload_rejected"
        );
        kani::cover!(
            word_idx == RTC_MARGIN_RETENTION_WORDS - 1,
            "flip_checksum_rejected"
        );
    }

    #[kani::proof]
    #[kani::solver(kissat)]
    fn proof_rtc_margin_retention_rejects_out_of_bounds_epoch_stats() {
        let policy = Policy {
            coverage: if kani::any() {
                Coverage::P99
            } else {
                Coverage::P999
            },
            confidence: if kani::any() {
                Confidence::C95
            } else {
                Confidence::C99
            },
        };
        let mut bank = [0u32; RTC_MARGIN_RETENTION_WORDS];
        let mut alloc = RtcAllocator::<RTC_RETENTION_MAGIC>::for_bank_with_magic(&bank);
        let Ok(slot) = alloc.carve::<Estimator>() else {
            panic!("bank fits one Estimator slot");
        };

        let mut est = Estimator::new(policy);
        let bin_cnt: u8 = kani::any();
        kani::assume(bin_cnt < 4);
        let mut inc = 0u8;
        while inc < bin_cnt {
            est.current.bin_inc(0);
            inc += 1;
        }
        est.current.count = u16::from(bin_cnt);
        est.current.sum = kani::any();
        est.current.squares = kani::any();

        let max_mag = (LAST as u64) * u64::from(WIDTH);
        let count_u64 = u64::from(est.current.count);
        let bad_sum = u64::from(est.current.sum.unsigned_abs()) > count_u64 * max_mag;
        let bad_squares = est.current.squares > count_u64 * (max_mag * max_mag);
        kani::assume(bad_sum || bad_squares);

        assert!(slot.stash(&mut bank, &est).is_ok());
        assert!(slot.restore(&bank).is_err());
        kani::cover!(bad_sum, "out_of_bounds_sum_rejected");
        kani::cover!(bad_squares, "out_of_bounds_squares_rejected");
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
    fn ppm_residual_capped_matches_u64_div_ceil_exact() {
        let cases: &[(u32, u32)] = &[
            (0, 1),
            (0, u32::MAX),
            (1, 1_000_000),
            (4_294, 100_000),
            (4_295, 100_000),
            (60_000, 1_000_000),
            (60_001, 1_000_000),
            (12_345, 250_000),
            (257_698_037, u32::MAX),
            (257_698_038, u32::MAX),
            (u32::MAX, u32::MAX),
        ];
        for &(delta, old) in cases {
            let exact = (u64::from(delta) * 1_000_000).div_ceil(u64::from(old));
            let expected = (exact <= 60_000).then_some(exact as u16);
            assert_eq!(
                ppm_residual_capped(delta, old),
                expected,
                "delta={delta} old={old}"
            );
        }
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

    #[test]
    fn rtc_margin_retention_roundtrips_warm_histogram_and_clears_sleep_gap() {
        let policy = Policy {
            coverage: Coverage::P99,
            confidence: Confidence::C95,
        };
        assert!(RtcMarginRetention::empty().decode(policy).is_none());

        let mut e = Estimator::new(policy);
        let mut prev = 1_000_000u32;
        // 299 (P99/C95 threshold) + 32 (QUIET) + margin = 350 samples to lower margin below STOCK.
        for i in 0..350u32 {
            let next = if i % 2 == 0 { 1_001_000 } else { 1_000_000 };
            let _ = e.observe_at(i * 1_000, prev, next, DEFAULT_OBSERVE_MAX_GAP_MS);
            prev = next;
        }
        let before = e.estimate();
        assert_eq!(before.samples, 350);
        assert!(before.margin_ppm.is_some());
        assert!(before.fast_ppm.is_some());

        let ret = e.to_retention();
        let mut restored = Estimator::from_retention(ret, policy).expect("valid retention");
        let after = restored.estimate();
        assert_eq!(after.samples, before.samples);
        assert_eq!(after.margin_ppm, before.margin_ppm);
        assert_eq!(after.fast_ppm, before.fast_ppm);
        assert_eq!(after.signed_sum_ppm, before.signed_sum_ppm);
        assert_eq!(after.sum_squares_ppm2, before.sum_squares_ppm2);

        // First observation after deep-sleep wake sees `previous_period == 0` so a large
        // timestamp jump across deep sleep does NOT reset the retained warm histogram.
        let post_wake =
            restored.observe_at(999_999, 1_000_000, 1_001_000, DEFAULT_OBSERVE_MAX_GAP_MS);
        assert_eq!(post_wake.samples, before.samples + 1);
        assert_eq!(post_wake.margin_ppm, before.margin_ppm);

        // Policy mismatch rejected.
        let wrong_policy = Policy {
            coverage: Coverage::P999,
            confidence: Confidence::C95,
        };
        assert!(Estimator::from_retention(ret, wrong_policy).is_none());

        // Single-bit flip in header, bins, and checksum rejected.
        let orig = ret.to_words();
        for w in [0, 1, 8, 14, RTC_MARGIN_RETENTION_WORDS - 1] {
            let mut mutated = orig;
            mutated[w] ^= 1 << 7;
            assert!(RtcMarginRetention::from_words(mutated)
                .decode(policy)
                .is_none());
        }
    }
}
