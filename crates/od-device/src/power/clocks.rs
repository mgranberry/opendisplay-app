//! Board low-frequency clock discovery, sleep-clock policy, and tagged-state RC calibration
//! (`OD-195`).
//!
//! Single source of truth for deciding whether a board uses an external 32.768 kHz crystal
//! (`XTAL32K` / `LFXO`) or an internal RC oscillator (`RC_SLOW` / `LFRC`), whether periodic
//! RC calibration is required, and what BLE sleep clock source / accuracy (SCA) to configure.
//!
//! Calibration parameters (`CalibratedGuardState`) live strictly inside [`InternalRcClock`],
//! making illegal states (RC calibration state existing on a crystal-clocked board)
//! unrepresentable without `unsafe` or raw `union`s.

use crate::config::{PinReservationSet, PIN_UNUSED};
use crate::power::retention::{BootRetentionStatus, RtcBlockTag, RtcRetentionSlot, RtcWordStorage};
use crate::rtc_margin::{
    CalibratedGuardState, Policy as RtcMarginPolicy, RtcMarginRetention, RTC_MARGIN_RETENTION_WORDS,
};
use crate::wake_hooks::{HookList, HookOutcome, HookSpec, WakePhase, WakeScheduler};

/// Maximum Bluetooth Core Specification sleep clock accuracy (SCA) in ppm.
pub const MAX_BLE_SCA_PPM: u16 = 500;

/// Minimum non-zero sleep clock accuracy (SCA) in ppm.
pub const MIN_BLE_SCA_PPM: u16 = 1;

/// Default internal RC sleep clock accuracy when a board does not specify a tighter bound.
pub const DEFAULT_RC_ACCURACY_PPM: u16 = MAX_BLE_SCA_PPM;

/// Number of payload words inside [`RtcClockRetention`].
pub const RTC_CLOCK_PAYLOAD_WORDS: usize = 2;

/// Total `u32` words stored in RTC RAM for [`RtcClockRetention`] (`header + 2 payload + checksum = 4` words / 16 B).
pub const RTC_CLOCK_RETENTION_WORDS: usize =
    RtcRetentionSlot::<RTC_CLOCK_PAYLOAD_WORDS>::TOTAL_WORDS;

const CLOCK_RETENTION_VERSION: u8 = 1;
const CLOCK_BIT_EXT_XTAL: u32 = 1 << 19;
const CLOCK_BIT_HF_FALLBACK: u32 = 1 << 18;
const CLOCK_BIT_HAS_RC_PERIOD: u32 = 1 << 17;
const CLOCK_SCA_MASK: u32 = 0x03FF;
const CLOCK_VALID_MASK: u32 =
    CLOCK_BIT_EXT_XTAL | CLOCK_BIT_HF_FALLBACK | CLOCK_BIT_HAS_RC_PERIOD | CLOCK_SCA_MASK;

/// Clamp a raw clock accuracy value into the legal BLE SCA range (`1..=500` ppm).
/// A zero input is treated as unspecified and fails safe to [`MAX_BLE_SCA_PPM`].
#[inline]
pub const fn clamp_ble_sca_ppm(accuracy_ppm: u16) -> u16 {
    if accuracy_ppm == 0 || accuracy_ppm > MAX_BLE_SCA_PPM {
        MAX_BLE_SCA_PPM
    } else {
        accuracy_ppm
    }
}

/// How a board discovers its low-frequency (32.768 kHz / RTC slow) clock source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LowFreqClockDiscovery {
    /// Board is known to have no external 32.768 kHz crystal; skip probing (0 ms boot cost).
    InternalRcOnly {
        /// Worst-case calibrated/uncalibrated internal RC accuracy in ppm.
        accuracy_ppm: u16,
    },
    /// Board has (or may have) an external 32.768 kHz crystal. Platform init probes the
    /// clock tree / oscillator when `reserved_pins` are not claimed by FlexTLV, falling
    /// back to internal RC if absent or unoscillating.
    ProbeExternalXtal32k {
        /// External 32.768 kHz crystal accuracy in ppm (e.g. `20` or `50`).
        xtal_accuracy_ppm: u16,
        /// Fallback internal RC accuracy in ppm (e.g. `500`).
        rc_accuracy_ppm: u16,
        /// Optional GPIO pair consumed by the crystal (e.g. `Some((0, 1))` on ESP32-C3 or
        /// `P0.00`/`P0.01` on nRF52). Probing is refused if FlexTLV already claimed either pin.
        reserved_pins: Option<(u8, u8)>,
        /// Maximum time in milliseconds to wait for crystal startup before falling back.
        probe_timeout_ms: u16,
    },
}

/// Static board-level clock capabilities (`const`-defined by each board crate).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoardClocks {
    /// Low-frequency clock discovery strategy for this board.
    pub lfclk: LowFreqClockDiscovery,
    /// True if the SoC can divide its main HF crystal as the BLE low-power clock when no
    /// external 32.768 kHz crystal is active (e.g. ESP32-C3 `BleLpClkConfig::Xtal`).
    pub hf_xtal_ble_lp_fallback: bool,
}

impl BoardClocks {
    /// Returns the crystal pin pair if this board may use an external 32.768 kHz crystal.
    #[inline]
    pub const fn xtal_reserved_pins(self) -> Option<(u8, u8)> {
        match self.lfclk {
            LowFreqClockDiscovery::InternalRcOnly { .. } => None,
            LowFreqClockDiscovery::ProbeExternalXtal32k { reserved_pins, .. } => reserved_pins,
        }
    }

    /// Returns the fallback internal RC accuracy in ppm.
    #[inline]
    pub const fn rc_accuracy_ppm(self) -> u16 {
        match self.lfclk {
            LowFreqClockDiscovery::InternalRcOnly { accuracy_ppm } => {
                clamp_ble_sca_ppm(accuracy_ppm)
            }
            LowFreqClockDiscovery::ProbeExternalXtal32k {
                rc_accuracy_ppm, ..
            } => clamp_ble_sca_ppm(rc_accuracy_ppm),
        }
    }
}

/// Result of the platform clock-tree / oscillator probe for an external 32.768 kHz crystal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XtalProbeOutcome {
    /// Probe was skipped (`InternalRcOnly`, or crystal pins were already claimed by FlexTLV).
    Skipped,
    /// Clock tree / oscillator confirmed an active, in-band external 32.768 kHz crystal.
    Oscillating,
    /// Crystal failed to start or read out-of-band within `probe_timeout_ms`.
    TimedOut,
}

/// Selected RTC slow / low-frequency system clock source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtcSlowClockChoice {
    /// External 32.768 kHz crystal (`XTAL32K` / `LFXO`).
    ExternalXtal32k,
    /// Internal RC oscillator (`RC_SLOW` / `LFRC`).
    InternalRc,
}

/// Selected BLE modem-sleep / low-power clock source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BleSleepClockChoice {
    /// External 32.768 kHz crystal (lowest sleep current, tightest RX window, no RC cal).
    ExternalXtal32k { accuracy_ppm: u16 },
    /// Main HF crystal divided down for BLE LP clock (e.g. ESP32-C3 without 32 kHz XTAL).
    MainXtalDivided,
    /// Internal RC oscillator with periodic calibration (e.g. nRF52 without 32 kHz XTAL).
    InternalRc { accuracy_ppm: u16 },
}

/// Authoritative derived sleep-clock plan computed by [`plan_sleep_clocks`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SleepClockPlan {
    pub rtc_slow_clock: RtcSlowClockChoice,
    pub ble_sleep_clock: BleSleepClockChoice,
    /// True when the active low-frequency clock is an internal RC oscillator requiring
    /// periodic calibration (`HOOK_RC_CAL` / `rtc_margin` on ESP32, `rc_ctiv` on nRF52).
    pub needs_rc_calibration: bool,
    /// Effective BLE sleep clock accuracy in ppm (`1..=500`).
    pub ble_sca_ppm: u16,
}

impl SleepClockPlan {
    /// Returns `true` when the external 32.768 kHz crystal is the active low-frequency clock.
    #[inline]
    pub const fn is_external_xtal(self) -> bool {
        matches!(self.rtc_slow_clock, RtcSlowClockChoice::ExternalXtal32k)
    }

    /// Computes the deterministic fallback plan when an external 32.768 kHz crystal is
    /// unavailable or fails at runtime.
    #[inline]
    pub const fn fallback_to_internal_rc(
        self,
        rc_accuracy_ppm: u16,
        hf_xtal_ble_lp_fallback: bool,
    ) -> Self {
        let sca = clamp_ble_sca_ppm(rc_accuracy_ppm);
        let ble_sleep_clock = if hf_xtal_ble_lp_fallback {
            BleSleepClockChoice::MainXtalDivided
        } else {
            BleSleepClockChoice::InternalRc { accuracy_ppm: sca }
        };
        Self {
            rtc_slow_clock: RtcSlowClockChoice::InternalRc,
            ble_sleep_clock,
            needs_rc_calibration: true,
            ble_sca_ppm: sca,
        }
    }
}

/// Returns `true` if platform init is permitted to probe the external 32.768 kHz crystal.
///
/// Refuses to probe when the board is [`LowFreqClockDiscovery::InternalRcOnly`] or when any
/// crystal pin in `reserved_pins` has already been claimed by FlexTLV in `claimed_pins`.
pub const fn should_probe_xtal32k<const N: usize>(
    hw: BoardClocks,
    claimed_pins: &PinReservationSet<N>,
) -> bool {
    match hw.lfclk {
        LowFreqClockDiscovery::InternalRcOnly { .. } => false,
        LowFreqClockDiscovery::ProbeExternalXtal32k { reserved_pins, .. } => match reserved_pins {
            None => true,
            Some((p0, p1)) => {
                let p0_claimed = p0 != PIN_UNUSED && claimed_pins.contains(p0);
                let p1_claimed = p1 != PIN_UNUSED && claimed_pins.contains(p1);
                !(p0_claimed || p1_claimed)
            }
        },
    }
}

/// Atomically reserves the board's crystal pins in `claimed_pins` when `plan` uses
/// `ExternalXtal32k`.
///
/// Returns `true` if no pins needed reservation or all crystal pins were newly reserved.
/// Returns `false` without mutating `claimed_pins` if either pin was already claimed or if
/// `claimed_pins` lacks capacity for both pins.
pub fn reserve_active_clock_pins<const N: usize>(
    hw: BoardClocks,
    plan: SleepClockPlan,
    claimed_pins: &mut PinReservationSet<N>,
) -> bool {
    if !plan.is_external_xtal() {
        return true;
    }
    let Some((p0, p1)) = hw.xtal_reserved_pins() else {
        return true;
    };
    let need_p0 = p0 != PIN_UNUSED;
    let need_p1 = p1 != PIN_UNUSED && p1 != p0;
    if (need_p0 && claimed_pins.contains(p0)) || (need_p1 && claimed_pins.contains(p1)) {
        return false;
    }
    let needed = usize::from(need_p0) + usize::from(need_p1);
    if claimed_pins.len() + needed > N {
        return false;
    }
    if need_p0 {
        let _ = claimed_pins.reserve(p0);
    }
    if need_p1 {
        let _ = claimed_pins.reserve(p1);
    }
    true
}

/// Computes the authoritative [`SleepClockPlan`] from static [`BoardClocks`] and the
/// platform's [`XtalProbeOutcome`].
pub const fn plan_sleep_clocks(hw: BoardClocks, probe: XtalProbeOutcome) -> SleepClockPlan {
    match (hw.lfclk, probe) {
        (
            LowFreqClockDiscovery::ProbeExternalXtal32k {
                xtal_accuracy_ppm, ..
            },
            XtalProbeOutcome::Oscillating,
        ) => {
            let sca = clamp_ble_sca_ppm(xtal_accuracy_ppm);
            SleepClockPlan {
                rtc_slow_clock: RtcSlowClockChoice::ExternalXtal32k,
                ble_sleep_clock: BleSleepClockChoice::ExternalXtal32k { accuracy_ppm: sca },
                needs_rc_calibration: false,
                ble_sca_ppm: sca,
            }
        }
        (lfclk, _) => {
            let rc_ppm = match lfclk {
                LowFreqClockDiscovery::InternalRcOnly { accuracy_ppm } => accuracy_ppm,
                LowFreqClockDiscovery::ProbeExternalXtal32k {
                    rc_accuracy_ppm, ..
                } => rc_accuracy_ppm,
            };
            let sca = clamp_ble_sca_ppm(rc_ppm);
            let ble_sleep_clock = if hw.hf_xtal_ble_lp_fallback {
                BleSleepClockChoice::MainXtalDivided
            } else {
                BleSleepClockChoice::InternalRc { accuracy_ppm: sca }
            };
            SleepClockPlan {
                rtc_slow_clock: RtcSlowClockChoice::InternalRc,
                ble_sleep_clock,
                needs_rc_calibration: true,
                ble_sca_ppm: sca,
            }
        }
    }
}

/// Strategy contract for sleep-clock-dependent wake/calibration work.
///
/// Implemented by:
/// - [`Xtal32kClock`] (2-byte fixed-crystal policy; LLVM dead-code-strips RC calibration)
/// - [`InternalRcClock`] (owns [`CalibratedGuardState`] calibration parameters directly)
/// - [`SleepClockState`] (safe `enum` tagged union for runtime clock-tree detection and fallback)
pub trait SleepClockPolicy {
    /// Returns the active sleep-clock plan.
    fn plan(&self) -> SleepClockPlan;

    /// Returns `true` when periodic RC calibration is required.
    #[inline]
    fn needs_rc_calibration(&self) -> bool {
        self.plan().needs_rc_calibration
    }

    /// Returns `true` when the external 32.768 kHz crystal is active.
    #[inline]
    fn is_external_xtal(&self) -> bool {
        self.plan().is_external_xtal()
    }

    /// Returns the active BLE sleep clock accuracy in ppm.
    #[inline]
    fn ble_sca_ppm(&self) -> u16 {
        self.plan().ble_sca_ppm
    }

    /// Borrows the internal-RC calibration guard state, or `None` on a crystal-clocked path.
    fn calibration_guard(&self) -> Option<&CalibratedGuardState>;

    /// Mutably borrows the internal-RC calibration guard state, or `None` on a crystal-clocked path.
    fn calibration_guard_mut(&mut self) -> Option<&mut CalibratedGuardState>;

    /// Registers the overlap RC-calibration hook in `scheduler` **only** when this clock
    /// requires periodic RC calibration (`needs_rc_calibration() == true`).
    ///
    /// On an external 32.768 kHz crystal (`Xtal32kClock`), this is a guaranteed no-op so
    /// crystal-clocked boards never register or schedule `hook_id`.
    fn register_rc_cal_hook<const N: usize>(
        &self,
        scheduler: &mut WakeScheduler<N>,
        hook_id: u8,
        priority: u8,
        budget_us: u32,
        min_ble_headroom_us: u32,
    ) -> bool {
        if !self.needs_rc_calibration() {
            return false;
        }
        scheduler.register(HookSpec {
            id: hook_id,
            priority,
            phase: WakePhase::Overlap,
            interval_ms: 0,
            budget_us,
            min_ble_headroom_us,
            max_overruns: 0,
        })
    }

    /// Single authoritative decision owner for enqueuing or cancelling the RC-calibration
    /// wake hook on a wake tick (`OD-195`).
    ///
    /// Enqueues `hook_id` iff this clock owns an internal-RC [`CalibratedGuardState`],
    /// `!opportunistic`, `!busy`, `hw_ready`, and `guard.is_measurement_due(now_us)`.
    /// Otherwise cancels `hook_id` (a no-op on unregistered XTAL clocks).
    fn sync_rc_cal_hook<const N: usize>(
        &self,
        scheduler: &mut WakeScheduler<N>,
        hook_id: u8,
        now_us: u64,
        opportunistic: bool,
        busy: bool,
        hw_ready: bool,
    ) -> bool {
        let should_run = !opportunistic
            && !busy
            && hw_ready
            && self
                .calibration_guard()
                .is_some_and(|guard| guard.is_measurement_due(now_us));
        if should_run {
            scheduler.enqueue(hook_id)
        } else {
            let _ = scheduler.cancel(hook_id);
            false
        }
    }

    /// Records the completion (`Some(elapsed_us)`) or deferral (`None` when planned) of
    /// the overlap RC-calibration hook in `scheduler`.
    fn finish_rc_cal_hook<const N: usize>(
        &self,
        scheduler: &mut WakeScheduler<N>,
        planned_overlap: &HookList<N>,
        hook_id: u8,
        now_ms: u32,
        completed_elapsed_us: Option<u32>,
    ) {
        if let Some(elapsed_us) = completed_elapsed_us {
            let _ =
                scheduler.record_completion(hook_id, now_ms, elapsed_us, HookOutcome::Completed);
        } else if planned_overlap.contains(hook_id) {
            let _ = scheduler.record_completion(hook_id, now_ms, 0, HookOutcome::Deferred);
        }
    }
}

/// Fixed external 32.768 kHz crystal strategy (zero RC calibration state).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Xtal32kClock {
    accuracy_ppm: u16,
}

impl Xtal32kClock {
    /// Creates a new external 32.768 kHz crystal clock policy.
    #[inline]
    pub const fn new(accuracy_ppm: u16) -> Self {
        Self {
            accuracy_ppm: clamp_ble_sca_ppm(accuracy_ppm),
        }
    }

    /// Returns the clamped crystal accuracy in ppm.
    #[inline]
    pub const fn accuracy_ppm(self) -> u16 {
        self.accuracy_ppm
    }
}

impl SleepClockPolicy for Xtal32kClock {
    #[inline]
    fn plan(&self) -> SleepClockPlan {
        SleepClockPlan {
            rtc_slow_clock: RtcSlowClockChoice::ExternalXtal32k,
            ble_sleep_clock: BleSleepClockChoice::ExternalXtal32k {
                accuracy_ppm: self.accuracy_ppm,
            },
            needs_rc_calibration: false,
            ble_sca_ppm: self.accuracy_ppm,
        }
    }

    #[inline]
    fn calibration_guard(&self) -> Option<&CalibratedGuardState> {
        None
    }

    #[inline]
    fn calibration_guard_mut(&mut self) -> Option<&mut CalibratedGuardState> {
        None
    }
}

/// Internal RC low-frequency clock strategy owning its [`CalibratedGuardState`] calibration
/// parameters directly.
#[derive(Debug, Clone, Copy)]
pub struct InternalRcClock {
    accuracy_ppm: u16,
    ble_uses_main_xtal: bool,
    guard: CalibratedGuardState,
}

impl InternalRcClock {
    /// Creates an internal RC clock policy with fresh calibration guard parameters.
    #[inline]
    pub const fn new(accuracy_ppm: u16, ble_uses_main_xtal: bool) -> Self {
        Self {
            accuracy_ppm: clamp_ble_sca_ppm(accuracy_ppm),
            ble_uses_main_xtal,
            guard: CalibratedGuardState::new(),
        }
    }

    /// Direct reference to the owned calibration guard state.
    #[inline]
    pub const fn guard(&self) -> &CalibratedGuardState {
        &self.guard
    }

    /// Direct mutable reference to the owned calibration guard state.
    #[inline]
    pub fn guard_mut(&mut self) -> &mut CalibratedGuardState {
        &mut self.guard
    }
}

impl SleepClockPolicy for InternalRcClock {
    #[inline]
    fn plan(&self) -> SleepClockPlan {
        let ble_sleep_clock = if self.ble_uses_main_xtal {
            BleSleepClockChoice::MainXtalDivided
        } else {
            BleSleepClockChoice::InternalRc {
                accuracy_ppm: self.accuracy_ppm,
            }
        };
        SleepClockPlan {
            rtc_slow_clock: RtcSlowClockChoice::InternalRc,
            ble_sleep_clock,
            needs_rc_calibration: true,
            ble_sca_ppm: self.accuracy_ppm,
        }
    }

    #[inline]
    fn calibration_guard(&self) -> Option<&CalibratedGuardState> {
        Some(&self.guard)
    }

    #[inline]
    fn calibration_guard_mut(&mut self) -> Option<&mut CalibratedGuardState> {
        Some(&mut self.guard)
    }
}

/// Runtime tagged-union sleep clock state (`enum`, zero `unsafe`) for boards using
/// clock-tree auto-detection or runtime XTAL-fault fallback.
#[derive(Debug, Clone, Copy)]
pub enum SleepClockState {
    ExternalXtal32k(Xtal32kClock),
    InternalRc(InternalRcClock),
}

impl SleepClockState {
    /// Constructs the runtime clock state from an authoritative [`SleepClockPlan`].
    #[inline]
    pub const fn from_plan(plan: SleepClockPlan) -> Self {
        match plan.rtc_slow_clock {
            RtcSlowClockChoice::ExternalXtal32k => {
                Self::ExternalXtal32k(Xtal32kClock::new(plan.ble_sca_ppm))
            }
            RtcSlowClockChoice::InternalRc => Self::InternalRc(InternalRcClock::new(
                plan.ble_sca_ppm,
                matches!(plan.ble_sleep_clock, BleSleepClockChoice::MainXtalDivided),
            )),
        }
    }

    /// Transitions an active external crystal state to internal RC fallback in place.
    /// If already running on internal RC, preserves existing calibration state.
    #[inline]
    pub fn fallback_to_internal_rc(&mut self, rc_accuracy_ppm: u16, hf_xtal_ble_lp_fallback: bool) {
        if matches!(self, Self::ExternalXtal32k(_)) {
            *self = Self::InternalRc(InternalRcClock::new(
                rc_accuracy_ppm,
                hf_xtal_ble_lp_fallback,
            ));
        }
    }
}

impl SleepClockPolicy for SleepClockState {
    #[inline]
    fn plan(&self) -> SleepClockPlan {
        match self {
            Self::ExternalXtal32k(xtal) => xtal.plan(),
            Self::InternalRc(rc) => rc.plan(),
        }
    }

    #[inline]
    fn calibration_guard(&self) -> Option<&CalibratedGuardState> {
        match self {
            Self::ExternalXtal32k(xtal) => xtal.calibration_guard(),
            Self::InternalRc(rc) => rc.calibration_guard(),
        }
    }

    #[inline]
    fn calibration_guard_mut(&mut self) -> Option<&mut CalibratedGuardState> {
        match self {
            Self::ExternalXtal32k(xtal) => xtal.calibration_guard_mut(),
            Self::InternalRc(rc) => rc.calibration_guard_mut(),
        }
    }
}

/// Decoded contents of [`RtcClockRetention`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoredClockState {
    pub plan: SleepClockPlan,
    /// Last calibrated Q19 RC slow-clock period (`Some` only when `plan` uses `InternalRc`).
    pub last_rc_period_q19: Option<u32>,
}

/// 16-byte (`[u32; 4]`) RTC retention snapshot backed by [`RtcRetentionSlot`] (`OD-195`).
///
/// Shares [`crate::power::RTC_RETENTION_MAGIC`] with all other RTC retention blocks while
/// carrying its own tag (`RtcBlockTag::ClockPlan`), independent 32-bit checksum, and
/// torn-write-safe commit protocol (`invalidate -> payload -> checksum -> commit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct RtcClockRetention {
    words: [u32; RTC_CLOCK_RETENTION_WORDS],
}

impl RtcClockRetention {
    /// All-zero uninitialized retention snapshot (`decode()` returns `None`).
    #[inline]
    pub const fn empty() -> Self {
        Self {
            words: [0; RTC_CLOCK_RETENTION_WORDS],
        }
    }

    /// Reconstructs a retention snapshot from raw RTC-memory words.
    #[inline]
    pub const fn from_words(words: [u32; RTC_CLOCK_RETENTION_WORDS]) -> Self {
        Self { words }
    }

    /// Returns the raw 32-bit words for volatile RTC-memory storage.
    #[inline]
    pub const fn to_words(self) -> [u32; RTC_CLOCK_RETENTION_WORDS] {
        self.words
    }

    /// Encodes `plan` and an optional calibrated RC period into the 2-word payload.
    pub const fn encode_payload(
        plan: SleepClockPlan,
        last_rc_period_q19: Option<u32>,
    ) -> [u32; RTC_CLOCK_PAYLOAD_WORDS] {
        let ext_xtal = plan.is_external_xtal();
        let hf_fallback = matches!(plan.ble_sleep_clock, BleSleepClockChoice::MainXtalDivided);
        let (has_period, period_word) = match (ext_xtal, last_rc_period_q19) {
            (false, Some(p)) if p != 0 => (true, p),
            _ => (false, 0),
        };
        let sca = clamp_ble_sca_ppm(plan.ble_sca_ppm) as u32;
        let plan_word = if ext_xtal { CLOCK_BIT_EXT_XTAL } else { 0 }
            | if hf_fallback {
                CLOCK_BIT_HF_FALLBACK
            } else {
                0
            }
            | if has_period {
                CLOCK_BIT_HAS_RC_PERIOD
            } else {
                0
            }
            | (sca & CLOCK_SCA_MASK);
        [plan_word, period_word]
    }

    /// Encodes `plan` and an optional calibrated RC period into a framed [`RtcClockRetention`].
    pub const fn encode(plan: SleepClockPlan, last_rc_period_q19: Option<u32>) -> Self {
        let payload = Self::encode_payload(plan, last_rc_period_q19);
        let mut words = [0u32; RTC_CLOCK_RETENTION_WORDS];
        let _ = RtcRetentionSlot::<RTC_CLOCK_PAYLOAD_WORDS>::encode_to_slice(
            RtcBlockTag::ClockPlan,
            CLOCK_RETENTION_VERSION,
            &payload,
            &mut words,
        );
        Self { words }
    }

    /// Writes `plan` and `last_rc_period_q19` using the shared torn-write-safe commit protocol.
    pub fn write_committed<W, F>(
        plan: SleepClockPlan,
        last_rc_period_q19: Option<u32>,
        write_word: W,
        fence: F,
    ) where
        W: FnMut(usize, u32),
        F: FnMut(),
    {
        let payload = Self::encode_payload(plan, last_rc_period_q19);
        RtcRetentionSlot::<RTC_CLOCK_PAYLOAD_WORDS>::write_committed(
            RtcBlockTag::ClockPlan,
            CLOCK_RETENTION_VERSION,
            &payload,
            write_word,
            fence,
        );
    }

    /// Loads and validates a retained sleep-clock snapshot from `storage`.
    pub fn load_from<S: RtcWordStorage<RTC_CLOCK_RETENTION_WORDS>>(
        storage: &S,
    ) -> Option<RestoredClockState> {
        Self::from_words(storage.read_words()).decode()
    }

    /// Commits `plan` and `last_rc_period_q19` into `storage` using the torn-write-safe
    /// commit protocol.
    pub fn save_to<S: RtcWordStorage<RTC_CLOCK_RETENTION_WORDS>>(
        storage: &mut S,
        plan: SleepClockPlan,
        last_rc_period_q19: Option<u32>,
    ) {
        let payload = Self::encode_payload(plan, last_rc_period_q19);
        RtcRetentionSlot::<RTC_CLOCK_PAYLOAD_WORDS>::save_to(
            storage,
            RtcBlockTag::ClockPlan,
            CLOCK_RETENTION_VERSION,
            &payload,
        );
    }

    /// Validates shared magic, tag/version, independent checksum, SCA bounds, and
    /// clock/period invariants, returning `Some(RestoredClockState)` only on an intact slot.
    pub const fn decode(self) -> Option<RestoredClockState> {
        let Ok(payload) = RtcRetentionSlot::<RTC_CLOCK_PAYLOAD_WORDS>::validate(
            &self.words,
            RtcBlockTag::ClockPlan,
            CLOCK_RETENTION_VERSION,
        ) else {
            return None;
        };
        let w0 = payload[0];
        let period_word = payload[1];
        if (w0 & !CLOCK_VALID_MASK) != 0 {
            return None;
        }
        let sca_raw = (w0 & CLOCK_SCA_MASK) as u16;
        if sca_raw < MIN_BLE_SCA_PPM || sca_raw > MAX_BLE_SCA_PPM {
            return None;
        }

        let ext_xtal = (w0 & CLOCK_BIT_EXT_XTAL) != 0;
        let hf_fallback = (w0 & CLOCK_BIT_HF_FALLBACK) != 0;
        let has_period = (w0 & CLOCK_BIT_HAS_RC_PERIOD) != 0;

        if ext_xtal {
            if hf_fallback || has_period || period_word != 0 {
                return None;
            }
            Some(RestoredClockState {
                plan: SleepClockPlan {
                    rtc_slow_clock: RtcSlowClockChoice::ExternalXtal32k,
                    ble_sleep_clock: BleSleepClockChoice::ExternalXtal32k {
                        accuracy_ppm: sca_raw,
                    },
                    needs_rc_calibration: false,
                    ble_sca_ppm: sca_raw,
                },
                last_rc_period_q19: None,
            })
        } else {
            if has_period && period_word == 0 {
                return None;
            }
            if !has_period && period_word != 0 {
                return None;
            }
            let ble_sleep_clock = if hf_fallback {
                BleSleepClockChoice::MainXtalDivided
            } else {
                BleSleepClockChoice::InternalRc {
                    accuracy_ppm: sca_raw,
                }
            };
            Some(RestoredClockState {
                plan: SleepClockPlan {
                    rtc_slow_clock: RtcSlowClockChoice::InternalRc,
                    ble_sleep_clock,
                    needs_rc_calibration: true,
                    ble_sca_ppm: sca_raw,
                },
                last_rc_period_q19: if has_period { Some(period_word) } else { None },
            })
        }
    }
}

/// Validates both clock and RC-margin retention slots on boot through the shared
/// [`RtcRetentionSlot`] state machine (`OD-195`).
pub fn validate_boot_retention<Cs, Ms>(
    clock_storage: &Cs,
    margin_storage: &Ms,
    margin_policy: RtcMarginPolicy,
) -> BootRetentionStatus
where
    Cs: RtcWordStorage<RTC_CLOCK_RETENTION_WORDS>,
    Ms: RtcWordStorage<RTC_MARGIN_RETENTION_WORDS>,
{
    BootRetentionStatus {
        clock_valid: RtcClockRetention::load_from(clock_storage).is_some(),
        margin_valid: RtcMarginRetention::load_from(margin_storage, margin_policy).is_some(),
    }
}

/// Platform-agnostic two-phase boot clock resolution state machine (`OD-195`).
///
/// 1. Loads any valid [`RestoredClockState`] from `storage` to seed `pre_init_plan`
///    (or computes a cold-boot `pre_init_plan`, requesting `ExternalXtal32k` pre-init
///    only when `prefer_xtal_before_probe` is true on a `ProbeExternalXtal32k` board).
/// 2. Invokes the platform's thin `init_and_probe(pre_init_plan)` closure to initialize
///    the HAL clock tree and return `(hal_output, probe_outcome)`.
/// 3. Computes the authoritative [`SleepClockPlan`], scrubs any retained RC period when
///    running on an external 32.768 kHz crystal, persists the authoritative plan back to
///    `storage` atomically, and returns `(hal_output, SleepClockState, retained_rc_period_q19)`.
pub fn resolve_boot_clocks<S, T, F>(
    hw: BoardClocks,
    storage: &mut S,
    prefer_xtal_before_probe: bool,
    init_and_probe: F,
) -> (T, SleepClockState, Option<u32>)
where
    S: RtcWordStorage<RTC_CLOCK_RETENTION_WORDS>,
    F: FnOnce(SleepClockPlan) -> (T, XtalProbeOutcome),
{
    let retained = RtcClockRetention::load_from(storage);
    let pre_init_plan = match retained {
        Some(r) => r.plan,
        None => {
            let initial_probe = match hw.lfclk {
                LowFreqClockDiscovery::InternalRcOnly { .. } => XtalProbeOutcome::Skipped,
                LowFreqClockDiscovery::ProbeExternalXtal32k { .. } => {
                    if prefer_xtal_before_probe {
                        XtalProbeOutcome::Oscillating
                    } else {
                        XtalProbeOutcome::TimedOut
                    }
                }
            };
            plan_sleep_clocks(hw, initial_probe)
        }
    };

    let (hal_out, probe_outcome) = init_and_probe(pre_init_plan);
    let final_plan = plan_sleep_clocks(hw, probe_outcome);
    let retained_period = if final_plan.needs_rc_calibration {
        retained.and_then(|r| r.last_rc_period_q19)
    } else {
        None
    };
    RtcClockRetention::save_to(storage, final_plan, retained_period);
    (
        hal_out,
        SleepClockState::from_plan(final_plan),
        retained_period,
    )
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn any_discovery() -> LowFreqClockDiscovery {
        if kani::any() {
            LowFreqClockDiscovery::InternalRcOnly {
                accuracy_ppm: kani::any(),
            }
        } else {
            let reserved_pins = if kani::any() {
                Some((kani::any::<u8>() % 8, kani::any::<u8>() % 8))
            } else {
                None
            };
            LowFreqClockDiscovery::ProbeExternalXtal32k {
                xtal_accuracy_ppm: kani::any(),
                rc_accuracy_ppm: kani::any(),
                reserved_pins,
                probe_timeout_ms: kani::any(),
            }
        }
    }

    fn any_probe() -> XtalProbeOutcome {
        match kani::any::<u8>() % 3 {
            0 => XtalProbeOutcome::Skipped,
            1 => XtalProbeOutcome::Oscillating,
            _ => XtalProbeOutcome::TimedOut,
        }
    }

    #[kani::proof]
    fn proof_clock_probe_gate_plan_and_tagged_state_invariants() {
        let hw = BoardClocks {
            lfclk: any_discovery(),
            hf_xtal_ble_lp_fallback: kani::any(),
        };
        let mut pins = PinReservationSet::<4>::new();
        let initial_pin: u8 = kani::any::<u8>() % 8;
        if kani::any() {
            let _ = pins.reserve(initial_pin);
        }

        let can_probe = should_probe_xtal32k(hw, &pins);
        match hw.lfclk {
            LowFreqClockDiscovery::InternalRcOnly { .. } => {
                assert!(!can_probe);
                kani::cover!(true, "internal_rc_only_skips_probe");
            }
            LowFreqClockDiscovery::ProbeExternalXtal32k { reserved_pins, .. } => {
                if let Some((p0, p1)) = reserved_pins {
                    if pins.contains(p0) || pins.contains(p1) {
                        assert!(!can_probe);
                        kani::cover!(true, "pin_conflict_blocks_probe");
                    } else {
                        assert!(can_probe);
                        kani::cover!(true, "unclaimed_pins_allow_probe");
                    }
                } else {
                    assert!(can_probe);
                    kani::cover!(true, "no_reserved_pins_allows_probe");
                }
            }
        }

        // A platform only probes when `can_probe` is true; otherwise probe outcome is Skipped.
        let probe = if can_probe {
            any_probe()
        } else {
            XtalProbeOutcome::Skipped
        };
        let plan = plan_sleep_clocks(hw, probe);

        // Fundamental invariants on SleepClockPlan.
        assert!(plan.ble_sca_ppm >= 1 && plan.ble_sca_ppm <= 500);
        assert!(plan.is_external_xtal() == !plan.needs_rc_calibration);
        if matches!(
            (hw.lfclk, probe),
            (
                LowFreqClockDiscovery::ProbeExternalXtal32k { .. },
                XtalProbeOutcome::Oscillating
            )
        ) {
            assert!(plan.is_external_xtal());
            assert!(matches!(
                plan.ble_sleep_clock,
                BleSleepClockChoice::ExternalXtal32k { .. }
            ));
            kani::cover!(true, "xtal32k_selected");
        } else {
            assert!(!plan.is_external_xtal());
            assert!(plan.needs_rc_calibration);
            if hw.hf_xtal_ble_lp_fallback {
                assert!(matches!(
                    plan.ble_sleep_clock,
                    BleSleepClockChoice::MainXtalDivided
                ));
                kani::cover!(true, "rc_with_main_xtal_ble_lp");
            } else {
                assert!(matches!(
                    plan.ble_sleep_clock,
                    BleSleepClockChoice::InternalRc { .. }
                ));
                kani::cover!(true, "rc_with_internal_rc_ble_lp");
            }
        }

        // Tagged-union SleepClockState invariant: calibration params exist iff InternalRc.
        let mut state = SleepClockState::from_plan(plan);
        assert!(state.plan() == plan);
        assert!(state.calibration_guard().is_some() == plan.needs_rc_calibration);
        assert!(state.calibration_guard_mut().is_some() == plan.needs_rc_calibration);

        // Runtime XTAL -> InternalRc fallback always drops XTAL and enables calibration guard.
        let fb_rc_ppm: u16 = kani::any();
        let fb_hf: bool = kani::any();
        let was_xtal = state.is_external_xtal();
        state.fallback_to_internal_rc(fb_rc_ppm, fb_hf);
        assert!(!state.is_external_xtal());
        assert!(state.needs_rc_calibration());
        assert!(state.calibration_guard().is_some());
        assert!(state.ble_sca_ppm() >= 1 && state.ble_sca_ppm() <= 500);
        if was_xtal {
            let expected_fb = plan.fallback_to_internal_rc(fb_rc_ppm, fb_hf);
            assert!(state.plan() == expected_fb);
            kani::cover!(true, "xtal_fallback_to_rc");
        }
    }

    #[kani::proof]
    fn proof_reserve_active_clock_pins_is_atomic() {
        let p0: u8 = kani::any::<u8>() % 6;
        let p1: u8 = kani::any::<u8>() % 6;
        let hw = BoardClocks {
            lfclk: LowFreqClockDiscovery::ProbeExternalXtal32k {
                xtal_accuracy_ppm: 50,
                rc_accuracy_ppm: 500,
                reserved_pins: Some((p0, p1)),
                probe_timeout_ms: 200,
            },
            hf_xtal_ble_lp_fallback: true,
        };
        let plan = plan_sleep_clocks(hw, XtalProbeOutcome::Oscillating);

        // Capacity 2: pre-filling 1 pin forces capacity exhaustion when p0 != p1 and neither collides.
        let mut pins = PinReservationSet::<2>::new();
        let pre: u8 = kani::any::<u8>() % 6;
        if kani::any() {
            let _ = pins.reserve(pre);
        }
        let snapshot = pins;

        let ok = reserve_active_clock_pins(hw, plan, &mut pins);
        if ok {
            assert!(pins.contains(p0));
            assert!(pins.contains(p1));
            kani::cover!(true, "reserve_pins_ok");
        } else {
            // Atomicity: failed reservation leaves PinReservationSet untouched.
            assert!(pins == snapshot);
            kani::cover!(true, "reserve_pins_atomic_reject");
        }
    }

    #[kani::proof]
    fn proof_rtc_clock_retention_roundtrip_and_corruption_rejection() {
        // Empty (cold-boot zeroed) retention always decodes to None.
        assert!(RtcClockRetention::empty().decode().is_none());

        let hw = BoardClocks {
            lfclk: any_discovery(),
            hf_xtal_ble_lp_fallback: kani::any(),
        };
        let plan = plan_sleep_clocks(hw, any_probe());
        let period: Option<u32> = if kani::any() { Some(kani::any()) } else { None };

        let ret = RtcClockRetention::encode(plan, period);
        let Some(restored) = ret.decode() else {
            panic!("valid encoded RtcClockRetention must decode");
        };
        assert!(restored.plan == plan);
        if plan.is_external_xtal() {
            assert!(restored.last_rc_period_q19.is_none());
            kani::cover!(true, "retention_roundtrip_xtal");
        } else {
            let expected_period = match period {
                Some(p) if p != 0 => Some(p),
                _ => None,
            };
            assert!(restored.last_rc_period_q19 == expected_period);
            kani::cover!(true, "retention_roundtrip_rc");
        }

        // Any single-bit flip in any of the 4 RTC retention words must be rejected.
        let mut words = ret.to_words();
        let word_idx: usize = kani::any::<usize>() % RTC_CLOCK_RETENTION_WORDS;
        let bit: u32 = kani::any::<u32>() % 32;
        words[word_idx] ^= 1u32 << bit;
        assert!(RtcClockRetention::from_words(words).decode().is_none());
        kani::cover!(word_idx == 0, "single_bit_flip_header_rejected");
        kani::cover!(
            word_idx == RTC_CLOCK_RETENTION_WORDS - 1,
            "single_bit_flip_checksum_rejected"
        );
    }

    #[kani::proof]
    fn proof_resolve_boot_clocks_scrubs_and_persists() {
        let hw = BoardClocks {
            lfclk: any_discovery(),
            hf_xtal_ble_lp_fallback: kani::any(),
        };

        // Start from either cold-boot/arbitrary RTC words or a valid prior RC retention snapshot.
        let mut clock_ram: [u32; RTC_CLOCK_RETENTION_WORDS] =
            [kani::any(), kani::any(), kani::any(), kani::any()];
        let seed_valid_rc: bool = kani::any();
        if seed_valid_rc {
            let prior_rc = SleepClockPlan {
                rtc_slow_clock: RtcSlowClockChoice::InternalRc,
                ble_sleep_clock: BleSleepClockChoice::MainXtalDivided,
                needs_rc_calibration: true,
                ble_sca_ppm: 500,
            };
            RtcClockRetention::save_to(&mut clock_ram, prior_rc, Some(0x0007_5300));
        }

        let prefer_xtal: bool = kani::any();
        let hw_probe = if matches!(hw.lfclk, LowFreqClockDiscovery::InternalRcOnly { .. }) {
            XtalProbeOutcome::Skipped
        } else {
            any_probe()
        };

        let ((), state, retained_period) =
            resolve_boot_clocks(hw, &mut clock_ram, prefer_xtal, |_pre_plan| ((), hw_probe));

        // Post-resolution RTC RAM must always be valid and match `state.plan()`.
        let Some(persisted) = RtcClockRetention::load_from(&clock_ram) else {
            panic!("resolve_boot_clocks must persist a valid RtcClockRetention");
        };
        assert!(persisted.plan == state.plan());
        assert!(persisted.last_rc_period_q19 == retained_period);
        if state.is_external_xtal() {
            // Any prior retained RC period must be scrubbed when XTAL32K wins.
            assert!(retained_period.is_none());
            kani::cover!(seed_valid_rc, "xtal_boot_scrubs_prior_rc_period");
        } else if seed_valid_rc {
            assert!(retained_period == Some(0x0007_5300));
            kani::cover!(true, "rc_boot_preserves_retained_period");
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_sleep_clock_wake_scheduler_rc_cal_gating() {
        const HOOK_RC_CAL: u8 = 3;

        // 1. ExternalXtal32k NEVER registers, enqueues, or schedules HOOK_RC_CAL.
        let xtal = SleepClockState::ExternalXtal32k(Xtal32kClock::new(kani::any()));
        let mut xtal_sched = WakeScheduler::<1>::new(1_000, 100);
        assert!(!xtal.register_rc_cal_hook(&mut xtal_sched, HOOK_RC_CAL, 200, 200, 500));
        assert!(!xtal.sync_rc_cal_hook(
            &mut xtal_sched,
            HOOK_RC_CAL,
            1_000_000,
            kani::any(),
            kani::any(),
            kani::any(),
        ));
        let xtal_plan = xtal_sched.plan_wake(1_000, Some(5_000));
        assert!(!xtal_plan.overlap.contains(HOOK_RC_CAL));
        kani::cover!(true, "xtal_never_schedules_rc_cal");

        // 2. InternalRc registers HOOK_RC_CAL, skips when opportunistic/busy/unready,
        //    and schedules in `overlap` iff idle, ready, and due.
        let mut rc = SleepClockState::InternalRc(InternalRcClock::new(500, kani::any()));
        let mut rc_sched = WakeScheduler::<1>::new(1_000, 100);
        assert!(rc.register_rc_cal_hook(&mut rc_sched, HOOK_RC_CAL, 200, 200, 500));
        if let Some(g) = rc.calibration_guard_mut() {
            let _ = g.sync(1_000_000, 1, true);
        }
        let opportunistic: bool = kani::any();
        let busy: bool = kani::any();
        let hw_ready: bool = kani::any();
        let enqueued = rc.sync_rc_cal_hook(
            &mut rc_sched,
            HOOK_RC_CAL,
            1_000_000,
            opportunistic,
            busy,
            hw_ready,
        );
        let rc_plan = rc_sched.plan_wake(1_000, Some(5_000));
        if opportunistic || busy || !hw_ready {
            assert!(!enqueued);
            assert!(!rc_plan.overlap.contains(HOOK_RC_CAL));
            kani::cover!(true, "rc_busy_or_unready_skips_rc_cal");
        } else {
            assert!(enqueued);
            assert!(rc_plan.overlap.contains(HOOK_RC_CAL));
            kani::cover!(true, "rc_idle_ready_schedules_rc_cal");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const XIAO_ESP32C3_CLOCKS: BoardClocks = BoardClocks {
        lfclk: LowFreqClockDiscovery::ProbeExternalXtal32k {
            xtal_accuracy_ppm: 50,
            rc_accuracy_ppm: 500,
            reserved_pins: Some((0, 1)),
            probe_timeout_ms: 250,
        },
        hf_xtal_ble_lp_fallback: true,
    };

    const XTEINK_X4_CLOCKS: BoardClocks = BoardClocks {
        lfclk: LowFreqClockDiscovery::InternalRcOnly { accuracy_ppm: 500 },
        hf_xtal_ble_lp_fallback: true,
    };

    const NRF52_CLOCKS: BoardClocks = BoardClocks {
        lfclk: LowFreqClockDiscovery::ProbeExternalXtal32k {
            xtal_accuracy_ppm: 20,
            rc_accuracy_ppm: 500,
            reserved_pins: Some((0, 1)),
            probe_timeout_ms: 500,
        },
        hf_xtal_ble_lp_fallback: false,
    };

    #[test]
    fn xiao_esp32c3_probing_respects_pin_reservations_and_xtal_fallback() {
        let mut pins = PinReservationSet::<8>::new();
        assert!(should_probe_xtal32k(XIAO_ESP32C3_CLOCKS, &pins));

        let plan = plan_sleep_clocks(XIAO_ESP32C3_CLOCKS, XtalProbeOutcome::Oscillating);
        assert!(plan.is_external_xtal());
        assert!(!plan.needs_rc_calibration);
        assert_eq!(plan.ble_sca_ppm, 50);
        assert_eq!(
            plan.ble_sleep_clock,
            BleSleepClockChoice::ExternalXtal32k { accuracy_ppm: 50 }
        );
        assert!(reserve_active_clock_pins(
            XIAO_ESP32C3_CLOCKS,
            plan,
            &mut pins
        ));
        assert!(pins.contains(0));
        assert!(pins.contains(1));

        // If FlexTLV already claimed GPIO0, probing is blocked and we fall back to RC + main XTAL.
        let mut busy_pins = PinReservationSet::<8>::new();
        assert!(busy_pins.reserve(0));
        assert!(!should_probe_xtal32k(XIAO_ESP32C3_CLOCKS, &busy_pins));
        let fallback = plan_sleep_clocks(XIAO_ESP32C3_CLOCKS, XtalProbeOutcome::Skipped);
        assert!(!fallback.is_external_xtal());
        assert!(fallback.needs_rc_calibration);
        assert_eq!(
            fallback.ble_sleep_clock,
            BleSleepClockChoice::MainXtalDivided
        );
        assert_eq!(fallback.ble_sca_ppm, 500);
    }

    #[test]
    fn xteink_x4_and_nrf52_plans_and_tagged_state_calibration_ownership() {
        let pins = PinReservationSet::<4>::new();
        assert!(!should_probe_xtal32k(XTEINK_X4_CLOCKS, &pins));
        let x4_plan = plan_sleep_clocks(XTEINK_X4_CLOCKS, XtalProbeOutcome::Skipped);
        let mut x4_state = SleepClockState::from_plan(x4_plan);
        assert!(x4_state.needs_rc_calibration());
        assert!(x4_state.calibration_guard().is_some());
        assert!(x4_state.calibration_guard_mut().is_some());

        let nrf_plan = plan_sleep_clocks(NRF52_CLOCKS, XtalProbeOutcome::Oscillating);
        let mut nrf_state = SleepClockState::from_plan(nrf_plan);
        assert!(nrf_state.is_external_xtal());
        assert!(!nrf_state.needs_rc_calibration());
        assert!(nrf_state.calibration_guard().is_none());

        // Runtime XTAL fault falls back cleanly to LFRC on nRF52.
        nrf_state.fallback_to_internal_rc(500, false);
        assert!(!nrf_state.is_external_xtal());
        assert!(nrf_state.needs_rc_calibration());
        assert_eq!(
            nrf_state.plan().ble_sleep_clock,
            BleSleepClockChoice::InternalRc { accuracy_ppm: 500 }
        );
        assert!(nrf_state.calibration_guard().is_some());
    }

    #[test]
    fn rtc_clock_retention_roundtrips_and_rejects_corruption() {
        assert_eq!(RtcClockRetention::empty().decode(), None);

        let xtal_plan = plan_sleep_clocks(XIAO_ESP32C3_CLOCKS, XtalProbeOutcome::Oscillating);
        // Any period passed alongside XTAL is scrubbed to None.
        let xtal_ret = RtcClockRetention::encode(xtal_plan, Some(12345));
        let decoded_xtal = xtal_ret.decode().expect("valid XTAL retention");
        assert_eq!(decoded_xtal.plan, xtal_plan);
        assert_eq!(decoded_xtal.last_rc_period_q19, None);

        let rc_plan = plan_sleep_clocks(XTEINK_X4_CLOCKS, XtalProbeOutcome::Skipped);
        let rc_ret = RtcClockRetention::encode(rc_plan, Some(0x0007_5300));
        let decoded_rc = rc_ret.decode().expect("valid RC retention");
        assert_eq!(decoded_rc.plan, rc_plan);
        assert_eq!(decoded_rc.last_rc_period_q19, Some(0x0007_5300));

        // Flip every bit in every word and confirm rejection.
        let orig = rc_ret.to_words();
        for w in 0..RTC_CLOCK_RETENTION_WORDS {
            for b in 0..32 {
                let mut mutated = orig;
                mutated[w] ^= 1u32 << b;
                assert_eq!(
                    RtcClockRetention::from_words(mutated).decode(),
                    None,
                    "bit flip word={w} bit={b} must be rejected"
                );
            }
        }
    }
}
