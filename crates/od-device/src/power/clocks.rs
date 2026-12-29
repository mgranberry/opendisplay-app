//! Board low-frequency clock discovery, sleep-clock policy, and tagged-state RC calibration
//! (`OD-195`, unified on [`miser::clocks`] and [`miser::retention`] in `HYP-05`).
//!
//! Single source of truth for deciding whether a board uses an external 32.768 kHz crystal
//! (`XTAL32K` / `LFXO`) or an internal RC oscillator (`RC_SLOW` / `LFRC`), whether periodic
//! RC calibration is required, and what BLE sleep clock source / accuracy (SCA) to configure.
//!
//! Core sleep-clock plan, BLE clock fallback (`> 500 ppm` RC -> `MainXtalDivided`),
//! [`RtcClockRetention`] (`RtcStorable`), and [`BleIdlePolicy`] originate in [`miser::clocks`].
//! Calibration parameters (`CalibratedGuardState`) live strictly inside [`InternalRcClock`],
//! making illegal states (RC calibration state existing on a crystal-clocked board)
//! unrepresentable without `unsafe` or raw `union`s.

use crate::config::{PinReservationSet, PIN_UNUSED};
use crate::power::retention::{
    BootRetentionStatus, RtcSlotHandle, RtcWordBank, RTC_RETENTION_MAGIC,
};
use crate::rtc_margin::{CalibratedGuardState, Estimator, Policy as RtcMarginPolicy};
use crate::wake_hooks::{HookList, HookSpec, WakePhase, WakeScheduler};

pub use miser::clocks::{
    clamp_sleep_clock_ppm as clamp_ble_sca_ppm, BleCompanionController, BleIdleAction,
    BleIdlePolicy, BleSleepClockChoice, RtcClockRetention, RtcSlowClockChoice, SleepClockPlan,
    XtalProbeOutcome, MAX_SLEEP_CLOCK_PPM as MAX_BLE_SCA_PPM,
    MIN_SLEEP_CLOCK_PPM as MIN_BLE_SCA_PPM, RTC_CLOCK_PAYLOAD_WORDS, RTC_CLOCK_RETENTION_WORDS,
};

/// Default internal RC sleep clock accuracy when a board does not specify a tighter bound.
pub const DEFAULT_RC_ACCURACY_PPM: u16 = MAX_BLE_SCA_PPM;

/// Decoded contents of [`RtcClockRetention`] (type alias preserved for caller clarity).
pub type RestoredClockState = RtcClockRetention;

/// How a board discovers its low-frequency (32.768 kHz / RTC slow) clock source,
/// extended with FlexTLV pin-reservation conflict guards (`reserved_pins`, `probe_timeout_ms`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LowFreqClockDiscovery {
    /// Board is known to have no external 32.768 kHz crystal; skip probing (0 ms boot cost).
    InternalRcOnly {
        /// Raw worst-case internal RC accuracy in ppm (not clamped to 500 ppm;
        /// values `> 500` force BLE onto [`BleSleepClockChoice::MainXtalDivided`]).
        accuracy_ppm: u16,
    },
    /// Board has (or may have) an external 32.768 kHz crystal. Platform init probes the
    /// clock tree / oscillator when `reserved_pins` are not claimed by FlexTLV, falling
    /// back to internal RC if absent or unoscillating.
    ProbeExternalXtal32k {
        /// External 32.768 kHz crystal accuracy in ppm (e.g. `20` or `50`).
        xtal_accuracy_ppm: u16,
        /// Raw fallback internal RC accuracy in ppm (not clamped to 500 ppm).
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
    /// Convert into [`miser::clocks::BoardClocks`] for the shared sleep-clock planner.
    #[inline]
    pub const fn to_miser(self) -> miser::clocks::BoardClocks {
        let lfclk = match self.lfclk {
            LowFreqClockDiscovery::InternalRcOnly { accuracy_ppm } => {
                miser::clocks::LowFreqClockDiscovery::InternalRcOnly { accuracy_ppm }
            }
            LowFreqClockDiscovery::ProbeExternalXtal32k {
                xtal_accuracy_ppm,
                rc_accuracy_ppm,
                ..
            } => miser::clocks::LowFreqClockDiscovery::ProbeExternalXtal32k {
                xtal_accuracy_ppm,
                rc_accuracy_ppm,
            },
        };
        miser::clocks::BoardClocks {
            lfclk,
            hf_xtal_ble_lp_fallback: self.hf_xtal_ble_lp_fallback,
        }
    }

    /// Returns the crystal pin pair if this board may use an external 32.768 kHz crystal.
    #[inline]
    pub const fn xtal_reserved_pins(self) -> Option<(u8, u8)> {
        match self.lfclk {
            LowFreqClockDiscovery::InternalRcOnly { .. } => None,
            LowFreqClockDiscovery::ProbeExternalXtal32k { reserved_pins, .. } => reserved_pins,
        }
    }

    /// Returns the unclamped fallback internal RC accuracy in ppm (defaulting `0` to `500`).
    #[inline]
    pub const fn rc_accuracy_ppm(self) -> u16 {
        self.to_miser().rc_accuracy_ppm()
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
/// platform's [`XtalProbeOutcome`] via [`miser::clocks::plan_sleep_clocks`].
#[inline]
pub const fn plan_sleep_clocks(hw: BoardClocks, probe: XtalProbeOutcome) -> SleepClockPlan {
    miser::clocks::plan_sleep_clocks(hw.to_miser(), probe)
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
            min_radio_headroom_us: min_ble_headroom_us,
            max_overruns: 0,
        })
    }

    /// Single authoritative decision owner for computing the transient wake-mask bit
    /// for the RC-calibration wake hook on a wake tick (`OD-195`).
    ///
    /// Returns `1u32 << hook_id` (when `hook_id < 32`) iff this clock owns an internal-RC
    /// [`CalibratedGuardState`], `!opportunistic`, `!busy`, `hw_ready`, and
    /// `guard.is_measurement_due(now_us)`. Otherwise returns `0`, avoiding stale
    /// `slot.queued` state if a prior wake skipped the hook for tight radio headroom.
    fn rc_cal_wake_mask(
        &self,
        hook_id: u8,
        now_us: u64,
        opportunistic: bool,
        busy: bool,
        hw_ready: bool,
    ) -> u32 {
        if hook_id >= 32 || opportunistic || busy || !hw_ready {
            return 0;
        }
        if self
            .calibration_guard()
            .is_some_and(|guard| guard.is_measurement_due(now_us))
        {
            1u32 << hook_id
        } else {
            0
        }
    }

    /// Records the completion (`Some(elapsed_us)`) or deferral (`None` when planned) of
    /// the overlap RC-calibration hook in `scheduler`.
    fn finish_rc_cal_hook<const N: usize>(
        &self,
        scheduler: &mut WakeScheduler<N>,
        planned_overlap: &HookList<N>,
        hook_id: u8,
        now_ms: u64,
        completed_elapsed_us: Option<u32>,
    ) {
        if let Some(elapsed_us) = completed_elapsed_us {
            let _ = scheduler.record_completion_with_status(hook_id, now_ms, elapsed_us, true);
        } else if planned_overlap.contains(hook_id) {
            let _ = scheduler.record_completion_with_status(hook_id, now_ms, 0, false);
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
            uses_ext_xtal32k: true,
            rtc_slow_clock: RtcSlowClockChoice::ExternalXtal32k,
            ble_sleep_clock: BleSleepClockChoice::ExternalXtal32k {
                accuracy_ppm: self.accuracy_ppm,
            },
            accuracy_ppm: self.accuracy_ppm,
            ble_sca_ppm: self.accuracy_ppm,
            needs_rc_calibration: false,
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
    ///
    /// Preserves unclamped `accuracy_ppm` (`> 500 ppm` forces BLE onto
    /// [`BleSleepClockChoice::MainXtalDivided`]; `0` defaults to `500 ppm`).
    #[inline]
    pub const fn new(accuracy_ppm: u16, ble_uses_main_xtal: bool) -> Self {
        let raw_rc = if accuracy_ppm == 0 {
            MAX_BLE_SCA_PPM
        } else {
            accuracy_ppm
        };
        Self {
            accuracy_ppm: raw_rc,
            ble_uses_main_xtal: ble_uses_main_xtal || raw_rc > MAX_BLE_SCA_PPM,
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
        let sca = clamp_ble_sca_ppm(self.accuracy_ppm);
        let ble_sleep_clock = if self.ble_uses_main_xtal || self.accuracy_ppm > MAX_BLE_SCA_PPM {
            BleSleepClockChoice::MainXtalDivided
        } else {
            BleSleepClockChoice::InternalRc { accuracy_ppm: sca }
        };
        SleepClockPlan {
            uses_ext_xtal32k: false,
            rtc_slow_clock: RtcSlowClockChoice::InternalRc,
            ble_sleep_clock,
            accuracy_ppm: self.accuracy_ppm,
            ble_sca_ppm: sca,
            needs_rc_calibration: true,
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
                plan.accuracy_ppm,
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

/// Validates both clock and RC-margin retention slots on boot through a shared
/// [`RtcWordBank`] and move-only [`RtcSlotHandle`]s (`OD-195` / `HYP-05`).
pub fn validate_boot_retention<B: RtcWordBank + ?Sized>(
    bank: &B,
    clock_slot: &RtcSlotHandle<RtcClockRetention, RTC_RETENTION_MAGIC>,
    margin_slot: &RtcSlotHandle<Estimator, RTC_RETENTION_MAGIC>,
    margin_policy: RtcMarginPolicy,
) -> BootRetentionStatus {
    BootRetentionStatus {
        clock_valid: clock_slot.restore(bank).is_ok(),
        margin_valid: margin_slot
            .restore(bank)
            .is_ok_and(|est| est.policy() == margin_policy),
    }
}

/// Platform-agnostic two-phase boot clock resolution state machine (`OD-195` / `HYP-05`).
///
/// 1. Loads any valid [`RtcClockRetention`] from `bank` via `slot` to seed `pre_init_plan`
///    (or computes a cold-boot `pre_init_plan`, requesting `ExternalXtal32k` pre-init
///    only when `prefer_xtal_before_probe` is true on a `ProbeExternalXtal32k` board).
/// 2. Invokes the platform's thin `init_and_probe(pre_init_plan)` closure to initialize
///    the HAL clock tree and return `(hal_output, probe_outcome)`.
/// 3. Computes the authoritative [`SleepClockPlan`], scrubs any retained RC period when
///    running on an external 32.768 kHz crystal, persists the authoritative snapshot back
///    to `bank` via `slot.stash(...)`, and returns
///    `(hal_output, SleepClockState, retained_rc_period_q19)`.
pub fn resolve_boot_clocks<B, T, F>(
    hw: BoardClocks,
    bank: &mut B,
    slot: &RtcSlotHandle<RtcClockRetention, RTC_RETENTION_MAGIC>,
    prefer_xtal_before_probe: bool,
    init_and_probe: F,
) -> (T, SleepClockState, Option<u32>)
where
    B: RtcWordBank + ?Sized,
    F: FnOnce(SleepClockPlan) -> (T, XtalProbeOutcome),
{
    let retained = slot.restore(bank).ok();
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
    let snapshot = RtcClockRetention::new(final_plan, retained_period);
    let _ = slot.stash(bank, &snapshot);
    (
        hal_out,
        SleepClockState::from_plan(final_plan),
        retained_period,
    )
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use crate::power::retention::RtcAllocator;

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
            if hw.hf_xtal_ble_lp_fallback || hw.rc_accuracy_ppm() > MAX_BLE_SCA_PPM {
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
        let mut bank = [0u32; RTC_CLOCK_RETENTION_WORDS];
        let mut alloc = RtcAllocator::<RTC_RETENTION_MAGIC>::for_bank_with_magic(&bank);
        let Ok(slot) = alloc.carve::<RtcClockRetention>() else {
            panic!("bank fits one RtcClockRetention slot");
        };

        // Empty (cold-boot zeroed) retention always fails restore.
        assert!(slot.restore(&bank).is_err());

        let hw = BoardClocks {
            lfclk: any_discovery(),
            hf_xtal_ble_lp_fallback: kani::any(),
        };
        let plan = plan_sleep_clocks(hw, any_probe());
        let period: Option<u32> = if kani::any() { Some(kani::any()) } else { None };

        let ret = RtcClockRetention::new(plan, period);
        assert!(slot.stash(&mut bank, &ret).is_ok());
        let Ok(restored) = slot.restore(&bank) else {
            panic!("valid stashed RtcClockRetention must restore");
        };
        assert!(restored.plan.rtc_slow_clock == plan.rtc_slow_clock);
        assert!(restored.plan.ble_sleep_clock == plan.ble_sleep_clock);
        assert!(restored.plan.ble_sca_ppm == plan.ble_sca_ppm);
        assert!(restored.plan.needs_rc_calibration == plan.needs_rc_calibration);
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
        let word_idx: usize = kani::any::<usize>() % RTC_CLOCK_RETENTION_WORDS;
        let bit: u32 = kani::any::<u32>() % 32;
        bank[word_idx] ^= 1u32 << bit;
        assert!(slot.restore(&bank).is_err());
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
        let mut alloc = RtcAllocator::<RTC_RETENTION_MAGIC>::for_bank_with_magic(&clock_ram);
        let Ok(slot) = alloc.carve::<RtcClockRetention>() else {
            panic!("bank fits one RtcClockRetention slot");
        };

        let seed_valid_rc: bool = kani::any();
        if seed_valid_rc {
            let prior_rc = SleepClockPlan {
                uses_ext_xtal32k: false,
                rtc_slow_clock: RtcSlowClockChoice::InternalRc,
                ble_sleep_clock: BleSleepClockChoice::MainXtalDivided,
                accuracy_ppm: 500,
                ble_sca_ppm: 500,
                needs_rc_calibration: true,
            };
            let _ = slot.stash(
                &mut clock_ram,
                &RtcClockRetention::new(prior_rc, Some(0x0007_5300)),
            );
        }

        let prefer_xtal: bool = kani::any();
        let hw_probe = if matches!(hw.lfclk, LowFreqClockDiscovery::InternalRcOnly { .. }) {
            XtalProbeOutcome::Skipped
        } else {
            any_probe()
        };

        let ((), state, retained_period) =
            resolve_boot_clocks(hw, &mut clock_ram, &slot, prefer_xtal, |_pre_plan| {
                ((), hw_probe)
            });

        // Post-resolution RTC RAM must always be valid and match `state.plan()`.
        let Ok(persisted) = slot.restore(&clock_ram) else {
            panic!("resolve_boot_clocks must persist a valid RtcClockRetention");
        };
        assert!(persisted.plan.rtc_slow_clock == state.plan().rtc_slow_clock);
        assert!(persisted.plan.ble_sleep_clock == state.plan().ble_sleep_clock);
        assert!(persisted.plan.ble_sca_ppm == state.plan().ble_sca_ppm);
        assert!(persisted.plan.needs_rc_calibration == state.plan().needs_rc_calibration);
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

        // 1. ExternalXtal32k NEVER registers or schedules HOOK_RC_CAL.
        let xtal = SleepClockState::ExternalXtal32k(Xtal32kClock::new(kani::any()));
        let mut xtal_sched = WakeScheduler::<1>::new(1_000, 100);
        assert!(!xtal.register_rc_cal_hook(&mut xtal_sched, HOOK_RC_CAL, 200, 200, 500));
        let xtal_mask = xtal.rc_cal_wake_mask(
            HOOK_RC_CAL,
            1_000_000,
            kani::any(),
            kani::any(),
            kani::any(),
        );
        assert!(xtal_mask == 0);
        let xtal_plan = xtal_sched.plan_wake(1_000, xtal_mask, Some(5_000));
        assert!(!xtal_plan.overlap.contains(HOOK_RC_CAL));
        kani::cover!(true, "xtal_never_schedules_rc_cal");

        // 2. InternalRc: Tick 1 headroom-skip ages priority without sticking `slot.queued`;
        //    Tick 2 busy/opportunistic/unready suppresses scheduling even with ample headroom;
        //    Tick 3 idle/ready/due schedules with aged priority.
        let mut rc = SleepClockState::InternalRc(InternalRcClock::new(500, kani::any()));
        let mut rc_sched = WakeScheduler::<1>::new(1_000, 100);
        assert!(rc.register_rc_cal_hook(&mut rc_sched, HOOK_RC_CAL, 200, 200, 500));
        if let Some(g) = rc.calibration_guard_mut() {
            let _ = g.sync(1_000_000, 1, true);
        }

        // Tick 1: eligible, but tight BLE headroom (100 us < 500 us) skips & ages.
        let m1 = rc.rc_cal_wake_mask(HOOK_RC_CAL, 1_000_000, false, false, true);
        assert!(m1 == (1u32 << HOOK_RC_CAL));
        let p1 = rc_sched.plan_wake(1_000, m1, Some(100));
        assert!(!p1.overlap.contains(HOOK_RC_CAL));
        assert!(p1.skipped_headroom == 1);
        assert!(rc_sched.effective_priority(HOOK_RC_CAL) == Some(201));

        // Tick 2: busy / opportunistic / unready suppresses HOOK_RC_CAL even with 5000 us headroom.
        let opportunistic: bool = kani::any();
        let busy: bool = kani::any();
        let hw_ready: bool = kani::any();
        kani::assume(opportunistic || busy || !hw_ready);
        let m2 = rc.rc_cal_wake_mask(HOOK_RC_CAL, 1_050_000, opportunistic, busy, hw_ready);
        assert!(m2 == 0);
        let p2 = rc_sched.plan_wake(1_050, m2, Some(5_000));
        assert!(!p2.overlap.contains(HOOK_RC_CAL));
        kani::cover!(true, "rc_tick2_busy_or_unready_suppresses_after_skip");

        // Tick 3: idle, ready, due -> schedules in `overlap` with aged priority 201.
        let m3 = rc.rc_cal_wake_mask(HOOK_RC_CAL, 1_100_000, false, false, true);
        assert!(m3 == (1u32 << HOOK_RC_CAL));
        assert!(rc_sched.effective_priority(HOOK_RC_CAL) == Some(201));
        let p3 = rc_sched.plan_wake(1_100, m3, Some(5_000));
        assert!(p3.overlap.contains(HOOK_RC_CAL));
        kani::cover!(true, "rc_tick3_idle_ready_schedules_aged");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::power::retention::RtcAllocator;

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

        // Unclamped RC drift (> 500 ppm) forces BLE onto MainXtalDivided.
        let high_drift = BoardClocks {
            lfclk: LowFreqClockDiscovery::InternalRcOnly { accuracy_ppm: 631 },
            hf_xtal_ble_lp_fallback: false,
        };
        let high_plan = plan_sleep_clocks(high_drift, XtalProbeOutcome::Skipped);
        assert_eq!(high_plan.accuracy_ppm, 631);
        assert_eq!(high_plan.ble_sca_ppm, 500);
        assert_eq!(
            high_plan.ble_sleep_clock,
            BleSleepClockChoice::MainXtalDivided
        );
        assert_eq!(SleepClockState::from_plan(high_plan).plan(), high_plan);
    }

    #[test]
    fn rtc_clock_retention_roundtrips_via_slot_handle_and_rejects_corruption() {
        let mut bank = [0u32; RTC_CLOCK_RETENTION_WORDS];
        let mut alloc = RtcAllocator::<RTC_RETENTION_MAGIC>::for_bank_with_magic(&bank);
        let slot = alloc.carve::<RtcClockRetention>().unwrap();

        assert!(slot.restore(&bank).is_err());

        let xtal_plan = plan_sleep_clocks(XIAO_ESP32C3_CLOCKS, XtalProbeOutcome::Oscillating);
        // Any period passed alongside XTAL is scrubbed to None.
        let xtal_ret = RtcClockRetention::new(xtal_plan, Some(12345));
        slot.stash(&mut bank, &xtal_ret).unwrap();
        let decoded_xtal = slot.restore(&bank).expect("valid XTAL retention");
        assert_eq!(decoded_xtal.plan, xtal_plan);
        assert_eq!(decoded_xtal.last_rc_period_q19, None);

        let rc_plan = plan_sleep_clocks(XTEINK_X4_CLOCKS, XtalProbeOutcome::Skipped);
        let rc_ret = RtcClockRetention::new(rc_plan, Some(0x0007_5300));
        slot.stash(&mut bank, &rc_ret).unwrap();
        let decoded_rc = slot.restore(&bank).expect("valid RC retention");
        assert_eq!(decoded_rc.plan, rc_plan);
        assert_eq!(decoded_rc.last_rc_period_q19, Some(0x0007_5300));

        // Flip every bit in every word and confirm rejection.
        let orig = bank;
        for w in 0..RTC_CLOCK_RETENTION_WORDS {
            for b in 0..32 {
                let mut mutated = orig;
                mutated[w] ^= 1u32 << b;
                assert!(
                    slot.restore(&mutated).is_err(),
                    "bit flip word={w} bit={b} must be rejected"
                );
            }
        }
    }
}
