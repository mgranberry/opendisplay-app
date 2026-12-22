//! Bounded 1-DOF battery voltage-divider auto-calibration (`OD-187`).
//!
//! Sans-I/O, `#![no_std]`, integer-only, zero-float estimator that takes explicit passed-in
//! [`CalibrationState`] and settled idle-OCV / charge-transition [`CalibrationObservation`]s,
//! returning explicit [`CalibrationOutcome`] effects while keeping flash/config persistence
//! strictly outside this module.
//!
//! # Algorithm
//! 1. **1-DOF scaling**: Relies on MCU factory ADC calibration to produce pin voltage `V_adc`
//!    (mV), solving only the external resistor-divider ratio `k = voltage_scaling_factor / 1000`
//!    bounded strictly to `1000..=6000` (`k in [1.0, 6.0]`).
//! 2. **Zero-touch charge-end anchor**: Watches `charging -> not-charging` transitions after a
//!    sustained charge plateau, waits through a post-charge resting settling delay, takes a
//!    3-sample median (rejecting single-sample spikes), and anchors `k = V_rest / V_adc`
//!    (`V_rest = 4150 mV` for `LiIon` / `SeeedLiIon`). Non-rechargeable chemistries
//!    (`LithiumPrimary`, `Supercap`) and flat-plateau `Lifepo4` never auto-recalibrate.
//! 3. **ADC ceiling clipping detection**: Detects flat-top ADC saturation near the linear input
//!    ceiling during charging (or still railed after unplug) and emits
//!    [`CalibrationOutcome::CeilingClipWarning`] instead of corrupting `k`.
//! 4. **Opportunistic low-knee sanity check**: Watches for sharp `dV/dt` acceleration (2
//!    consecutive steep drops relative to the established discharge slope). Never required for
//!    initial calibration; when observed, confirms [`CalibrationConfidence::ChargeEndAndKneeConfirmed`]
//!    if the predicted knee lies in the expected LiPo band (`3100..=3650 mV`), or emits
//!    [`CalibrationOutcome::CeilingClipWarning`] if upper-bound `k` predicts the knee at
//!    `>= 3800 mV` (top clipping signature).

use crate::generated::wire_constants::CapacityEstimator;

/// Scaling unit corresponding to `k = 1.0` (`PowerOption.voltage_scaling_factor`).
pub const SCALE_UNIT: u32 = 1000;

/// Minimum permitted `voltage_scaling_factor` (`k = 1.0`).
pub const MIN_VOLTAGE_SCALING_FACTOR: u16 = 1000;

/// Maximum permitted `voltage_scaling_factor` (`k = 6.0`).
pub const MAX_VOLTAGE_SCALING_FACTOR: u16 = 6000;

/// Post-charge resting OCV anchor (mV) for 1S Li-Ion / LiPo cells (`LiIon`, `SeeedLiIon`).
///
/// Anchors to post-charge resting OCV (~4.15 V) rather than the active 4.20 V charge rail
/// to avoid a ~1.5-2 % scale bias that translates into 10-15 % mid-curve SoC error.
pub const LI_ION_RESTING_FULL_MV: u16 = 4150;

/// Raw-scale acceptance floor before clamping to [`MIN_VOLTAGE_SCALING_FACTOR`].
/// Allows slight resting-voltage overshoot on a 1:1 divider while rejecting bogus inputs.
const RAW_SCALE_ACCEPT_MIN: u32 = 900;

/// Raw-scale acceptance ceiling before clamping to [`MAX_VOLTAGE_SCALING_FACTOR`].
/// Allows slight tolerance on a 6:1 divider while rejecting disconnected/shorted ADC pins.
const RAW_SCALE_ACCEPT_MAX: u32 = 6500;

/// Default ADC linear ceiling threshold (mV) above which a flat charging plateau indicates
/// ADC saturation / ceiling clipping (common on ESP32-C3/S3 at ~3.1 V).
pub const DEFAULT_ADC_CEILING_MV: u16 = 3050;

/// Default flat-top tolerance (mV) for consecutive railed charging samples.
pub const DEFAULT_CEILING_FLAT_TOLERANCE_MV: u16 = 10;

/// Default number of consecutive flat samples at/above `adc_ceiling_mv` during charging
/// required to declare ADC ceiling clipping.
pub const DEFAULT_CEILING_FLAT_SAMPLES: u8 = 3;

/// Default minimum charging observations before an unplug transition arms post-charge settling.
pub const DEFAULT_MIN_CHARGE_SAMPLES: u8 = 2;

/// Default post-charge resting settling delay (seconds) after `charging -> not-charging`
/// before collecting resting OCV samples (5 minutes).
pub const DEFAULT_SETTLING_DELAY_SECS: u32 = 300;

/// Default maximum time (seconds) after unplug during which post-charge resting samples
/// are accepted before the settling window expires (6 hours).
pub const DEFAULT_MAX_SETTLING_WINDOW_SECS: u32 = 21_600;

/// Default minimum elapsed seconds between idle discharge samples used for `dV/dt` slope tracking.
pub const DEFAULT_MIN_KNEE_DT_SECS: u32 = 60;

/// Default minimum normal discharge steps required to establish a baseline `dV/dt` slope.
pub const DEFAULT_MIN_DISCHARGE_STEPS: u8 = 3;

/// Default slope acceleration multiplier (`slope >= baseline * factor`) to classify a steep drop.
pub const DEFAULT_KNEE_ACCEL_FACTOR: u8 = 2;

/// Default minimum raw ADC drop (mV) per interval to qualify as a steep knee drop
/// (filters out 1-2 mV ADC quantization jitter).
pub const DEFAULT_MIN_KNEE_STEP_ADC_MV: u16 = 15;

/// Lower bound (mV) of the expected 1S LiPo bottom-knee voltage band.
pub const KNEE_EXPECTED_MIN_MV: u16 = 3100;

/// Upper bound (mV) of the expected 1S LiPo bottom-knee voltage band.
pub const KNEE_EXPECTED_MAX_MV: u16 = 3650;

/// Predicted bottom-knee voltage threshold (mV) at or above which upper-bound `k` is
/// flagged as a calibration fault (typical ADC ceiling clipping signature).
pub const KNEE_CLIP_MISMATCH_MV: u16 = 3800;

/// Number of settled resting samples collected for the spike-rejecting median.
const SETTLE_SAMPLE_COUNT: usize = 3;

/// Consecutive steep `dV/dt` drops required to confirm a genuine bottom knee.
const KNEE_STEEP_STREAK_REQUIRED: u8 = 2;

/// Slope scaling factor (`60_000` -> `uV/min` when `dv` is `mV` and `dt` is `secs`).
/// `u16::MAX as u32 * 60_000 = 3_932_100_000 <= u32::MAX`, guaranteeing overflow-free `u32` math.
const SLOPE_SCALE: u32 = 60_000;

/// Confidence level associated with a committed voltage-divider scaling factor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalibrationConfidence {
    /// Anchored from a post-charge resting plateau after a `charging -> not-charging` transition.
    ChargeEndAnchor,
    /// Anchored from a post-charge resting plateau and corroborated by an opportunistic
    /// bottom-knee (`dV/dt` cliff) consistent with the chemistry's expected knee voltage.
    ChargeEndAndKneeConfirmed,
}

/// Explicit effect returned by [`step`].
///
/// Flash/config persistence stays strictly outside this module so every transition is pure
/// and deterministic.
#[must_use = "CalibrationOutcome must be inspected to persist CommitScale or surface CeilingClipWarning"]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalibrationOutcome {
    /// No calibration update or fault to act on.
    None,
    /// High-confidence divider scaling factor ready for the caller to persist.
    ///
    /// `voltage_scaling_factor` is guaranteed to lie in
    /// `MIN_VOLTAGE_SCALING_FACTOR..=MAX_VOLTAGE_SCALING_FACTOR` (`1000..=6000`).
    CommitScale {
        voltage_scaling_factor: u16,
        confidence: CalibrationConfidence,
    },
    /// Detected ADC saturation / ceiling clipping during charging, or a bottom-knee voltage
    /// mismatch indicating top clipping. Caller must not overwrite `voltage_scaling_factor`.
    CeilingClipWarning,
}

/// Internal phase of the zero-touch auto-calibration state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalibrationPhase {
    /// Discharging / idle monitoring (watches for charging start or opportunistic bottom knee).
    Monitoring,
    /// Active charging observed; watching for sustained charge or flat-top ADC ceiling clipping.
    Charging,
    /// Charger unplugged after sustained charge; waiting through resting settling window and
    /// collecting 3 idle-OCV samples for the spike-rejecting median.
    PostChargeSettling,
}

/// Tunable policy parameters for [`CalibrationState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CalibrationConfig {
    /// ADC pin voltage (mV) at or above which a flat charging plateau indicates ADC saturation.
    pub adc_ceiling_mv: u16,
    /// Maximum millivolt variation between consecutive railed charging samples.
    pub ceiling_flat_tolerance_mv: u16,
    /// Consecutive flat samples at/above `adc_ceiling_mv` required to flag clipping.
    pub ceiling_flat_samples: u8,
    /// Minimum charging samples required before unplug arms post-charge settling.
    pub min_charge_samples: u8,
    /// Settling delay (seconds) after unplug before collecting resting OCV samples.
    pub settling_delay_secs: u32,
    /// Maximum elapsed seconds after unplug before post-charge settling expires.
    pub max_settling_window_secs: u32,
    /// Minimum elapsed seconds between discharge samples for slope estimation.
    pub min_knee_dt_secs: u32,
    /// Minimum normal discharge steps required before checking for knee acceleration.
    pub min_discharge_steps: u8,
    /// Multiplier over baseline `dV/dt` slope required to classify a steep knee drop.
    pub knee_accel_factor: u8,
    /// Minimum raw ADC drop (mV) per interval to qualify as a steep knee drop.
    pub min_knee_step_adc_mv: u16,
}

impl Default for CalibrationConfig {
    fn default() -> Self {
        Self {
            adc_ceiling_mv: DEFAULT_ADC_CEILING_MV,
            ceiling_flat_tolerance_mv: DEFAULT_CEILING_FLAT_TOLERANCE_MV,
            ceiling_flat_samples: DEFAULT_CEILING_FLAT_SAMPLES,
            min_charge_samples: DEFAULT_MIN_CHARGE_SAMPLES,
            settling_delay_secs: DEFAULT_SETTLING_DELAY_SECS,
            max_settling_window_secs: DEFAULT_MAX_SETTLING_WINDOW_SECS,
            min_knee_dt_secs: DEFAULT_MIN_KNEE_DT_SECS,
            min_discharge_steps: DEFAULT_MIN_DISCHARGE_STEPS,
            knee_accel_factor: DEFAULT_KNEE_ACCEL_FACTOR,
            min_knee_step_adc_mv: DEFAULT_MIN_KNEE_STEP_ADC_MV,
        }
    }
}

/// Single observation fed into [`step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CalibrationObservation {
    /// Monotonic timestamp in seconds.
    pub now_secs: u32,
    /// Factory-calibrated raw ADC pin voltage (`V_adc`) in millivolts (before divider scaling).
    pub adc_mv: u16,
    /// Battery chemistry from `PowerOption.capacity_estimator`.
    pub chemistry: CapacityEstimator,
    /// True while charger / USB charging rail is active.
    pub charging: bool,
    /// True when `adc_mv` is a settled idle-OCV sample (e.g. from `BatterySamplerPolicy`),
    /// not taken under active EPD boost or radio TX load sag.
    pub idle_ocv: bool,
}

/// Passed-in state for the sans-I/O 1-DOF voltage-divider auto-calibrator.
///
/// Internal fields are private so callers cannot forge out-of-range scales or inconsistent
/// settling buffers; inspect read-only state via accessor methods.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CalibrationState {
    config: CalibrationConfig,
    phase: CalibrationPhase,
    active_scale: u16,
    anchored_scale: Option<u16>,
    charge_samples: u8,
    ceiling_flat_count: u8,
    ceiling_ref_mv: u16,
    charge_ceiling_clipped: bool,
    ceiling_warned: bool,
    unplug_secs: u32,
    settle_buf: [u16; SETTLE_SAMPLE_COUNT],
    settle_count: u8,
    has_last_idle: bool,
    last_idle_secs: u32,
    last_idle_adc_mv: u16,
    baseline_slope: u32,
    discharge_steps: u8,
    steep_drop_streak: u8,
    knee_start_adc_mv: u16,
    knee_checked: bool,
}

impl CalibrationState {
    /// Create a new calibrator state seeded with the board's current/nominal
    /// `voltage_scaling_factor` (clamped into `1000..=6000`).
    pub const fn new(initial_scale: u16) -> Self {
        Self::with_config(
            initial_scale,
            CalibrationConfig {
                adc_ceiling_mv: DEFAULT_ADC_CEILING_MV,
                ceiling_flat_tolerance_mv: DEFAULT_CEILING_FLAT_TOLERANCE_MV,
                ceiling_flat_samples: DEFAULT_CEILING_FLAT_SAMPLES,
                min_charge_samples: DEFAULT_MIN_CHARGE_SAMPLES,
                settling_delay_secs: DEFAULT_SETTLING_DELAY_SECS,
                max_settling_window_secs: DEFAULT_MAX_SETTLING_WINDOW_SECS,
                min_knee_dt_secs: DEFAULT_MIN_KNEE_DT_SECS,
                min_discharge_steps: DEFAULT_MIN_DISCHARGE_STEPS,
                knee_accel_factor: DEFAULT_KNEE_ACCEL_FACTOR,
                min_knee_step_adc_mv: DEFAULT_MIN_KNEE_STEP_ADC_MV,
            },
        )
    }

    /// Create a new calibrator state with an explicit [`CalibrationConfig`].
    pub const fn with_config(initial_scale: u16, config: CalibrationConfig) -> Self {
        let clamped_scale = clamp_scale(initial_scale);
        Self {
            config,
            phase: CalibrationPhase::Monitoring,
            active_scale: clamped_scale,
            anchored_scale: None,
            charge_samples: 0,
            ceiling_flat_count: 0,
            ceiling_ref_mv: 0,
            charge_ceiling_clipped: false,
            ceiling_warned: false,
            unplug_secs: 0,
            settle_buf: [0; SETTLE_SAMPLE_COUNT],
            settle_count: 0,
            has_last_idle: false,
            last_idle_secs: 0,
            last_idle_adc_mv: 0,
            baseline_slope: 0,
            discharge_steps: 0,
            steep_drop_streak: 0,
            knee_start_adc_mv: 0,
            knee_checked: false,
        }
    }

    /// Current state-machine phase.
    pub const fn phase(&self) -> CalibrationPhase {
        self.phase
    }

    /// Active voltage scaling factor (always in `1000..=6000`).
    pub const fn active_scale(&self) -> u16 {
        self.active_scale
    }

    /// Most recent charge-end anchored scaling factor, if any (always in `1000..=6000`).
    pub const fn anchored_scale(&self) -> Option<u16> {
        self.anchored_scale
    }

    /// True if ADC ceiling clipping was detected during the most recent charge/settling cycle.
    pub const fn is_ceiling_clipped(&self) -> bool {
        self.charge_ceiling_clipped
    }

    /// Active configuration parameters.
    pub const fn config(&self) -> CalibrationConfig {
        self.config
    }

    fn reset_discharge_trackers(&mut self) {
        self.has_last_idle = false;
        self.last_idle_secs = 0;
        self.last_idle_adc_mv = 0;
        self.baseline_slope = 0;
        self.discharge_steps = 0;
        self.steep_drop_streak = 0;
        self.knee_start_adc_mv = 0;
        self.knee_checked = false;
    }
}

/// Return the post-charge resting OCV anchor (mV) for chemistries that support automatic
/// 1-DOF full-charge anchoring, or `None` for non-rechargeable / flat-plateau chemistries.
pub const fn resting_full_mv_for(chemistry: CapacityEstimator) -> Option<u16> {
    match chemistry {
        CapacityEstimator::LiIon | CapacityEstimator::SeeedLiIon => Some(LI_ION_RESTING_FULL_MV),
        CapacityEstimator::LithiumPrimary
        | CapacityEstimator::Supercap
        | CapacityEstimator::Lifepo4 => None,
    }
}

/// Clamp a `voltage_scaling_factor` strictly into `1000..=6000`.
#[inline]
pub const fn clamp_scale(scale: u16) -> u16 {
    if scale < MIN_VOLTAGE_SCALING_FACTOR {
        MIN_VOLTAGE_SCALING_FACTOR
    } else if scale > MAX_VOLTAGE_SCALING_FACTOR {
        MAX_VOLTAGE_SCALING_FACTOR
    } else {
        scale
    }
}

/// Scale a raw ADC pin reading (mV) by `voltage_scaling_factor` (`1000` = 1.0x),
/// saturating at `u16::MAX`.
#[inline]
pub const fn scale_adc_mv(adc_mv: u16, voltage_scaling_factor: u16) -> u16 {
    let scaled = (adc_mv as u32) * (voltage_scaling_factor as u32) / SCALE_UNIT;
    if scaled > (u16::MAX as u32) {
        u16::MAX
    } else {
        scaled as u16
    }
}

/// Compute bounded 1-DOF `voltage_scaling_factor = round(v_rest_mv * 1000 / v_adc_mv)`.
///
/// Returns `None` if `v_adc_mv == 0` or the implied ratio is outside the physical sanity
/// acceptance window (`900..=6500`). Accepted values are clamped strictly to `1000..=6000`.
pub const fn compute_bounded_scale(v_rest_mv: u16, v_adc_mv: u16) -> Option<u16> {
    if v_adc_mv == 0 || v_rest_mv == 0 {
        return None;
    }
    let num = (v_rest_mv as u32) * SCALE_UNIT + ((v_adc_mv as u32) / 2);
    let raw = num / (v_adc_mv as u32);
    if raw < RAW_SCALE_ACCEPT_MIN || raw > RAW_SCALE_ACCEPT_MAX {
        return None;
    }
    Some(clamp_scale(raw as u16))
}

/// Pure 3-sample median (branch-light, allocation-free, spike-rejecting).
#[inline]
pub const fn median3(a: u16, b: u16, c: u16) -> u16 {
    if (a <= b && b <= c) || (c <= b && b <= a) {
        b
    } else if (b <= a && a <= c) || (c <= a && a <= b) {
        a
    } else {
        c
    }
}

/// Pure sans-I/O step function for bounded 1-DOF battery voltage-divider auto-calibration.
///
/// Advances `state` with `obs` and returns an explicit [`CalibrationOutcome`] without
/// performing any I/O, clock reads, or flash persistence.
pub fn step(state: &mut CalibrationState, obs: CalibrationObservation) -> CalibrationOutcome {
    let Some(resting_full_mv) = resting_full_mv_for(obs.chemistry) else {
        return CalibrationOutcome::None;
    };

    if obs.charging {
        return step_charging(state, obs);
    }

    // Handle charging -> not-charging cliff transition.
    if state.phase == CalibrationPhase::Charging {
        if state.charge_ceiling_clipped {
            state.phase = CalibrationPhase::Monitoring;
            return CalibrationOutcome::None;
        }
        let min_charge = if state.config.min_charge_samples == 0 {
            1
        } else {
            state.config.min_charge_samples
        };
        if state.charge_samples >= min_charge {
            state.phase = CalibrationPhase::PostChargeSettling;
            state.unplug_secs = obs.now_secs;
            state.settle_count = 0;
            state.settle_buf = [0; SETTLE_SAMPLE_COUNT];
            if state.config.settling_delay_secs == 0 && obs.idle_ocv {
                return step_settling(state, obs, resting_full_mv);
            }
            return CalibrationOutcome::None;
        }
        state.phase = CalibrationPhase::Monitoring;
        return CalibrationOutcome::None;
    }

    match state.phase {
        CalibrationPhase::PostChargeSettling => step_settling(state, obs, resting_full_mv),
        CalibrationPhase::Monitoring => step_monitoring(state, obs),
        CalibrationPhase::Charging => CalibrationOutcome::None,
    }
}

fn step_charging(state: &mut CalibrationState, obs: CalibrationObservation) -> CalibrationOutcome {
    if state.phase != CalibrationPhase::Charging {
        state.phase = CalibrationPhase::Charging;
        state.charge_samples = 0;
        state.ceiling_flat_count = 0;
        state.ceiling_ref_mv = 0;
        state.charge_ceiling_clipped = false;
        state.ceiling_warned = false;
        state.settle_count = 0;
        state.reset_discharge_trackers();
    }

    state.charge_samples = state.charge_samples.saturating_add(1);

    let flat_threshold = if state.config.ceiling_flat_samples == 0 {
        1
    } else {
        state.config.ceiling_flat_samples
    };

    if obs.adc_mv >= state.config.adc_ceiling_mv {
        if state.ceiling_flat_count == 0 {
            state.ceiling_flat_count = 1;
            state.ceiling_ref_mv = obs.adc_mv;
        } else if obs.adc_mv.abs_diff(state.ceiling_ref_mv)
            <= state.config.ceiling_flat_tolerance_mv
        {
            state.ceiling_flat_count = state.ceiling_flat_count.saturating_add(1);
        } else {
            state.ceiling_flat_count = 1;
            state.ceiling_ref_mv = obs.adc_mv;
        }

        if state.ceiling_flat_count >= flat_threshold {
            state.charge_ceiling_clipped = true;
            if !state.ceiling_warned {
                state.ceiling_warned = true;
                return CalibrationOutcome::CeilingClipWarning;
            }
        }
    } else {
        state.ceiling_flat_count = 0;
    }

    CalibrationOutcome::None
}

fn step_settling(
    state: &mut CalibrationState,
    obs: CalibrationObservation,
    resting_full_mv: u16,
) -> CalibrationOutcome {
    if !obs.idle_ocv {
        return CalibrationOutcome::None;
    }

    let Some(elapsed) = obs.now_secs.checked_sub(state.unplug_secs) else {
        state.phase = CalibrationPhase::Monitoring;
        state.settle_count = 0;
        return CalibrationOutcome::None;
    };

    if elapsed > state.config.max_settling_window_secs {
        state.phase = CalibrationPhase::Monitoring;
        state.settle_count = 0;
        return CalibrationOutcome::None;
    }

    if elapsed < state.config.settling_delay_secs {
        return CalibrationOutcome::None;
    }

    if obs.adc_mv >= state.config.adc_ceiling_mv {
        state.charge_ceiling_clipped = true;
        state.phase = CalibrationPhase::Monitoring;
        state.settle_count = 0;
        return CalibrationOutcome::CeilingClipWarning;
    }

    let idx = usize::from(state.settle_count);
    if idx < SETTLE_SAMPLE_COUNT {
        state.settle_buf[idx] = obs.adc_mv;
        state.settle_count = state.settle_count.saturating_add(1);
    }

    if usize::from(state.settle_count) < SETTLE_SAMPLE_COUNT {
        return CalibrationOutcome::None;
    }

    let v_adc_rest = median3(
        state.settle_buf[0],
        state.settle_buf[1],
        state.settle_buf[2],
    );
    state.phase = CalibrationPhase::Monitoring;
    state.settle_count = 0;

    // Seed discharge slope tracker from the settled resting plateau.
    state.has_last_idle = true;
    state.last_idle_secs = obs.now_secs;
    state.last_idle_adc_mv = v_adc_rest;

    let Some(k) = compute_bounded_scale(resting_full_mv, v_adc_rest) else {
        return CalibrationOutcome::None;
    };

    state.anchored_scale = Some(k);
    state.active_scale = k;
    CalibrationOutcome::CommitScale {
        voltage_scaling_factor: k,
        confidence: CalibrationConfidence::ChargeEndAnchor,
    }
}

fn step_monitoring(
    state: &mut CalibrationState,
    obs: CalibrationObservation,
) -> CalibrationOutcome {
    if !obs.idle_ocv || state.knee_checked {
        return CalibrationOutcome::None;
    }

    if !state.has_last_idle {
        state.has_last_idle = true;
        state.last_idle_secs = obs.now_secs;
        state.last_idle_adc_mv = obs.adc_mv;
        return CalibrationOutcome::None;
    }

    let Some(dt) = obs.now_secs.checked_sub(state.last_idle_secs) else {
        // Non-monotonic timestamp: re-seed without computing a bogus slope.
        state.last_idle_secs = obs.now_secs;
        state.last_idle_adc_mv = obs.adc_mv;
        state.steep_drop_streak = 0;
        return CalibrationOutcome::None;
    };

    let min_dt = if state.config.min_knee_dt_secs == 0 {
        1
    } else {
        state.config.min_knee_dt_secs
    };
    if dt < min_dt {
        return CalibrationOutcome::None;
    }

    if obs.adc_mv >= state.last_idle_adc_mv {
        state.steep_drop_streak = 0;
        state.last_idle_secs = obs.now_secs;
        state.last_idle_adc_mv = obs.adc_mv;
        return CalibrationOutcome::None;
    }

    let dv_adc_mv = state.last_idle_adc_mv - obs.adc_mv;
    let slope = (u32::from(dv_adc_mv) * SLOPE_SCALE) / dt;

    let accel_factor = if state.config.knee_accel_factor == 0 {
        1
    } else {
        state.config.knee_accel_factor
    };

    let baseline_ready =
        state.discharge_steps >= state.config.min_discharge_steps && state.baseline_slope > 0;
    let is_steep = baseline_ready
        && dv_adc_mv >= state.config.min_knee_step_adc_mv
        && slope >= state.baseline_slope.saturating_mul(u32::from(accel_factor));

    if is_steep {
        if state.steep_drop_streak == 0 {
            state.knee_start_adc_mv = state.last_idle_adc_mv;
        }
        state.steep_drop_streak = state.steep_drop_streak.saturating_add(1);
        state.last_idle_secs = obs.now_secs;
        state.last_idle_adc_mv = obs.adc_mv;

        if state.steep_drop_streak >= KNEE_STEEP_STREAK_REQUIRED {
            state.knee_checked = true;
            let predicted_knee_mv = scale_adc_mv(state.knee_start_adc_mv, state.active_scale);
            if predicted_knee_mv >= KNEE_CLIP_MISMATCH_MV {
                return CalibrationOutcome::CeilingClipWarning;
            }
            if (KNEE_EXPECTED_MIN_MV..=KNEE_EXPECTED_MAX_MV).contains(&predicted_knee_mv) {
                if let Some(k) = state.anchored_scale {
                    return CalibrationOutcome::CommitScale {
                        voltage_scaling_factor: k,
                        confidence: CalibrationConfidence::ChargeEndAndKneeConfirmed,
                    };
                }
            }
        }
        return CalibrationOutcome::None;
    }

    state.steep_drop_streak = 0;
    if state.baseline_slope == 0 {
        state.baseline_slope = slope;
    } else {
        state.baseline_slope = (state.baseline_slope.saturating_mul(3).saturating_add(slope)) / 4;
    }
    state.discharge_steps = state.discharge_steps.saturating_add(1);
    state.last_idle_secs = obs.now_secs;
    state.last_idle_adc_mv = obs.adc_mv;

    CalibrationOutcome::None
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Proves `compute_bounded_scale` is panic/overflow-free for all `u16` inputs and any
    /// `Some(k)` strictly satisfies `1000 <= k <= 6000` (checked against independent literals).
    #[kani::proof]
    fn proof_compute_bounded_scale_in_range_and_safe() {
        let v_rest_mv: u16 = kani::any();
        let v_adc_mv: u16 = kani::any();

        let res = compute_bounded_scale(v_rest_mv, v_adc_mv);
        if let Some(k) = res {
            assert!(k >= 1000 && k <= 6000);
        } else if v_adc_mv == 0 || v_rest_mv == 0 {
            assert!(res.is_none());
        }

        kani::cover!(res.is_none() && v_adc_mv == 0);
        kani::cover!(res.is_none() && v_adc_mv > 0 && v_rest_mv > 0);
        kani::cover!(res == Some(1000));
        kani::cover!(res == Some(6000));
        kani::cover!(matches!(res, Some(k) if k > 1000 && k < 6000));
    }

    /// Proves non-rechargeable / unsupported chemistries (`LithiumPrimary`, `Supercap`,
    /// `Lifepo4`) NEVER emit `CommitScale` or `CeilingClipWarning` for any inputs.
    #[kani::proof]
    fn proof_non_rechargeable_never_commits() {
        let chem_idx: u8 = kani::any();
        kani::assume(chem_idx < 3);
        let chemistry = match chem_idx {
            0 => CapacityEstimator::LithiumPrimary,
            1 => CapacityEstimator::Supercap,
            _ => CapacityEstimator::Lifepo4,
        };

        let initial_scale: u16 = kani::any();
        let mut state = CalibrationState::new(initial_scale);

        let obs = CalibrationObservation {
            now_secs: kani::any(),
            adc_mv: kani::any(),
            chemistry,
            charging: kani::any(),
            idle_ocv: kani::any(),
        };

        let out = step(&mut state, obs);
        assert!(out == CalibrationOutcome::None);

        kani::cover!(chemistry == CapacityEstimator::LithiumPrimary);
        kani::cover!(chemistry == CapacityEstimator::Supercap);
        kani::cover!(chemistry == CapacityEstimator::Lifepo4);
    }

    /// Proves a full charge -> unplug -> resting plateau sequence always commits a scale
    /// strictly within `1000..=6000`, and a single-sample spike in the 3-sample resting window
    /// cannot corrupt the median anchor.
    #[kani::proof]
    fn proof_charge_end_anchor_bounded_and_spike_resistant() {
        let chem_sel: bool = kani::any();
        let chemistry = if chem_sel {
            CapacityEstimator::LiIon
        } else {
            CapacityEstimator::SeeedLiIon
        };

        let initial_scale: u16 = kani::any();
        let mut state = CalibrationState::new(initial_scale);

        // Two clean charging samples well below ceiling.
        let charge_adc: u16 = kani::any();
        kani::assume(charge_adc > 0 && charge_adc < 3050);

        let o1 = step(
            &mut state,
            CalibrationObservation {
                now_secs: 100,
                adc_mv: charge_adc,
                chemistry,
                charging: true,
                idle_ocv: false,
            },
        );
        let o2 = step(
            &mut state,
            CalibrationObservation {
                now_secs: 200,
                adc_mv: charge_adc,
                chemistry,
                charging: true,
                idle_ocv: false,
            },
        );
        assert!(o1 == CalibrationOutcome::None);
        assert!(o2 == CalibrationOutcome::None);

        // Unplug at t = 300.
        let o3 = step(
            &mut state,
            CalibrationObservation {
                now_secs: 300,
                adc_mv: charge_adc,
                chemistry,
                charging: false,
                idle_ocv: true,
            },
        );
        assert!(o3 == CalibrationOutcome::None);
        assert!(state.phase() == CalibrationPhase::PostChargeSettling);

        // 3 resting samples after settling delay (t >= 600): two equal to `v_true`, one
        // arbitrary spike (also below ceiling so it enters the median window).
        let v_true: u16 = kani::any();
        let spike: u16 = kani::any();
        kani::assume(v_true < 3050);
        kani::assume(spike < 3050);

        let r1 = step(
            &mut state,
            CalibrationObservation {
                now_secs: 700,
                adc_mv: v_true,
                chemistry,
                charging: false,
                idle_ocv: true,
            },
        );
        let r2 = step(
            &mut state,
            CalibrationObservation {
                now_secs: 800,
                adc_mv: spike,
                chemistry,
                charging: false,
                idle_ocv: true,
            },
        );
        let r3 = step(
            &mut state,
            CalibrationObservation {
                now_secs: 900,
                adc_mv: v_true,
                chemistry,
                charging: false,
                idle_ocv: true,
            },
        );

        assert!(r1 == CalibrationOutcome::None);
        assert!(r2 == CalibrationOutcome::None);

        let expected = compute_bounded_scale(4150, v_true);
        match r3 {
            CalibrationOutcome::CommitScale {
                voltage_scaling_factor,
                confidence,
            } => {
                assert!(voltage_scaling_factor >= 1000 && voltage_scaling_factor <= 6000);
                assert!(confidence == CalibrationConfidence::ChargeEndAnchor);
                assert!(Some(voltage_scaling_factor) == expected);
            }
            CalibrationOutcome::None => {
                assert!(expected.is_none());
            }
            CalibrationOutcome::CeilingClipWarning => {
                panic!("sub-ceiling resting samples must not emit CeilingClipWarning");
            }
        }

        kani::cover!(matches!(r3, CalibrationOutcome::CommitScale { .. }));
        kani::cover!(r3 == CalibrationOutcome::None);
        kani::cover!(spike != v_true && matches!(r3, CalibrationOutcome::CommitScale { .. }));
    }

    /// Proves that flat-top ADC saturation during charging emits `CeilingClipWarning` and
    /// prevents any subsequent `CommitScale` after unplug.
    #[kani::proof]
    fn proof_ceiling_clip_warns_and_never_commits() {
        let chem_sel: bool = kani::any();
        let chemistry = if chem_sel {
            CapacityEstimator::LiIon
        } else {
            CapacityEstimator::SeeedLiIon
        };

        let mut state = CalibrationState::new(kani::any());
        let railed_mv: u16 = kani::any();
        kani::assume(railed_mv >= 3050);

        // 3 consecutive flat railed samples during charging.
        let c1 = step(
            &mut state,
            CalibrationObservation {
                now_secs: 100,
                adc_mv: railed_mv,
                chemistry,
                charging: true,
                idle_ocv: false,
            },
        );
        let c2 = step(
            &mut state,
            CalibrationObservation {
                now_secs: 200,
                adc_mv: railed_mv,
                chemistry,
                charging: true,
                idle_ocv: false,
            },
        );
        let c3 = step(
            &mut state,
            CalibrationObservation {
                now_secs: 300,
                adc_mv: railed_mv,
                chemistry,
                charging: true,
                idle_ocv: false,
            },
        );

        assert!(c1 == CalibrationOutcome::None);
        assert!(c2 == CalibrationOutcome::None);
        assert!(c3 == CalibrationOutcome::CeilingClipWarning);
        assert!(state.is_ceiling_clipped());

        // Unplug and feed arbitrary resting samples: must NEVER commit a corrupted scale.
        let mut t: u32 = 400;
        let mut i: u8 = 0;
        while i < 4 {
            let out = step(
                &mut state,
                CalibrationObservation {
                    now_secs: t,
                    adc_mv: kani::any(),
                    chemistry,
                    charging: false,
                    idle_ocv: true,
                },
            );
            assert!(!matches!(out, CalibrationOutcome::CommitScale { .. }));
            t += 400;
            i += 1;
        }

        kani::cover!(c3 == CalibrationOutcome::CeilingClipWarning);
        kani::cover!(state.phase() == CalibrationPhase::Monitoring);
    }

    /// Proves `step` is panic- and overflow-free across arbitrary `u16` voltages, `u32`
    /// timestamps, flags, and all 5 chemistries, and never emits an out-of-range `CommitScale`.
    #[kani::proof]
    fn proof_step_panic_and_overflow_free_all_u16_inputs() {
        let est_wire: u8 = kani::any();
        kani::assume((1..=5).contains(&est_wire));
        let Some(chemistry) = CapacityEstimator::from_wire(u32::from(est_wire)) else {
            panic!("unreachable estimator");
        };

        let mut state = CalibrationState::new(kani::any());
        assert!(state.active_scale() >= 1000 && state.active_scale() <= 6000);

        let mut i: u8 = 0;
        let mut saw_none = false;
        let mut saw_clip = false;
        while i < 3 {
            let out = step(
                &mut state,
                CalibrationObservation {
                    now_secs: kani::any(),
                    adc_mv: kani::any(),
                    chemistry,
                    charging: kani::any(),
                    idle_ocv: kani::any(),
                },
            );
            match out {
                CalibrationOutcome::None => saw_none = true,
                CalibrationOutcome::CommitScale {
                    voltage_scaling_factor,
                    ..
                } => {
                    assert!(voltage_scaling_factor >= 1000 && voltage_scaling_factor <= 6000);
                    assert!(
                        chemistry == CapacityEstimator::LiIon
                            || chemistry == CapacityEstimator::SeeedLiIon
                    );
                }
                CalibrationOutcome::CeilingClipWarning => saw_clip = true,
            }
            assert!(state.active_scale() >= 1000 && state.active_scale() <= 6000);
            i += 1;
        }

        kani::cover!(saw_none);
        kani::cover!(saw_clip);
        kani::cover!(chemistry == CapacityEstimator::LiIon);
        kani::cover!(chemistry == CapacityEstimator::LithiumPrimary);
    }
}
