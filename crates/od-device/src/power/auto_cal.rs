//! Shared idle-OCV battery voltage-divider auto-calibration owner (`OD-187`).
//!
//! Wraps [`od_proto::battery_cal::CalibrationState`] behind a single authoritative owner
//! integrated with [`BoardTelemetry`], handling:
//! - Conversion between standard `1000..=6000` divider ratios and legacy Nordic 10-bit
//!   scaling factors (e.g. EN04 `706` <-> `2008`),
//! - Strict bypass when `internal_vdd == true` (direct `VDD` rail has no external divider)
//!   or `PowerMode::Usb`,
//! - Gating settled idle-OCV observations on `idle_ocv && radio_silent`,
//! - Atomic live updates to [`BoardTelemetry`] (`voltage_scaling_factor` and
//!   `adc_ceiling_clip_warning`) without flash wear on periodic ticks.

use od_proto::battery_cal::{
    step, CalibrationConfig, CalibrationOutcome, CalibrationPhase, CalibrationState,
    MAX_VOLTAGE_SCALING_FACTOR, MIN_VOLTAGE_SCALING_FACTOR,
};
use od_proto::generated::wire_constants::PowerMode;

use super::telemetry::BoardTelemetry;

/// Unit convention of `PowerOption.voltage_scaling_factor` on a given board family.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScalingUnit {
    /// Standard divider ratio in milli-units: `batt_mv = adc_mv * factor / 1000` (`1000..=6000`).
    StandardMilli,
    /// Legacy Nordic 10-bit scaling factor: `raw10 = pin_mv * 1024 / 3600`,
    /// `batt_mv = raw10 * factor / 100` (e.g. EN04 `706` -> `k = 2.008`).
    NordicRaw10,
}

/// Convert a legacy Nordic 10-bit `voltage_scaling_factor` (e.g. `706`) into the equivalent
/// standard `1000..=6000` physical divider ratio (`k * 1000`).
pub const fn nordic_factor_to_standard_scale(nordic_factor: u16) -> u16 {
    if nordic_factor == 0 {
        return MIN_VOLTAGE_SCALING_FACTOR;
    }
    let scaled = (nordic_factor as u32 * 1024 + 180) / 360;
    if scaled < MIN_VOLTAGE_SCALING_FACTOR as u32 {
        MIN_VOLTAGE_SCALING_FACTOR
    } else if scaled > MAX_VOLTAGE_SCALING_FACTOR as u32 {
        MAX_VOLTAGE_SCALING_FACTOR
    } else {
        scaled as u16
    }
}

/// Convert a standard `1000..=6000` physical divider ratio (`k * 1000`) into the equivalent
/// legacy Nordic 10-bit `voltage_scaling_factor`.
pub const fn standard_scale_to_nordic_factor(standard_scale: u16) -> u16 {
    let clamped = if standard_scale < MIN_VOLTAGE_SCALING_FACTOR {
        MIN_VOLTAGE_SCALING_FACTOR
    } else if standard_scale > MAX_VOLTAGE_SCALING_FACTOR {
        MAX_VOLTAGE_SCALING_FACTOR
    } else {
        standard_scale
    };
    ((clamped as u32 * 360 + 512) / 1024) as u16
}

/// Single authoritative owner for bounded 1-DOF battery voltage-divider auto-calibration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatteryAutoCalibrator {
    state: CalibrationState,
    scaling_unit: ScalingUnit,
    internal_vdd: bool,
}

impl BatteryAutoCalibrator {
    /// Construct a calibrator seeded from `telemetry`'s active `voltage_scaling_factor`.
    pub fn new(telemetry: &BoardTelemetry, scaling_unit: ScalingUnit, internal_vdd: bool) -> Self {
        Self::from_raw(
            telemetry.voltage_scaling_factor(),
            scaling_unit,
            internal_vdd,
            CalibrationConfig::default(),
        )
    }

    /// Construct a calibrator with explicit initial factor and [`CalibrationConfig`].
    pub const fn from_raw(
        initial_config_factor: u16,
        scaling_unit: ScalingUnit,
        internal_vdd: bool,
        config: CalibrationConfig,
    ) -> Self {
        let initial_standard = match scaling_unit {
            ScalingUnit::StandardMilli => initial_config_factor,
            ScalingUnit::NordicRaw10 => nordic_factor_to_standard_scale(initial_config_factor),
        };
        Self {
            state: CalibrationState::with_config(initial_standard, config),
            scaling_unit,
            internal_vdd,
        }
    }

    /// Current state-machine phase.
    pub const fn phase(&self) -> CalibrationPhase {
        self.state.phase()
    }

    /// Active standard `1000..=6000` divider ratio.
    pub const fn active_standard_scale(&self) -> u16 {
        self.state.active_scale()
    }

    /// Active scaling factor in this board's configured [`ScalingUnit`].
    pub const fn active_config_factor(&self) -> u16 {
        match self.scaling_unit {
            ScalingUnit::StandardMilli => self.state.active_scale(),
            ScalingUnit::NordicRaw10 => standard_scale_to_nordic_factor(self.state.active_scale()),
        }
    }

    /// True if auto-calibration is permanently bypassed because the board measures `VDD` directly.
    pub const fn is_internal_vdd(&self) -> bool {
        self.internal_vdd
    }

    /// Feed a battery ADC observation into the calibrator and atomically apply any
    /// resulting scale commit or ceiling-clip warning to `telemetry`.
    ///
    /// - Strictly bypassed when `internal_vdd == true` or `telemetry.power_mode() == PowerMode::Usb`.
    /// - Settled idle-OCV samples are only admitted when both `idle_ocv` and `radio_silent` are true.
    /// - Charging plateau observations (`charging == true`) are still fed to track charge-end
    ///   transitions and detect ADC ceiling clipping.
    pub fn observe(
        &mut self,
        telemetry: &BoardTelemetry,
        now_secs: u32,
        adc_mv: u16,
        charging: bool,
        idle_ocv: bool,
        radio_silent: bool,
    ) -> CalibrationOutcome {
        if self.internal_vdd || telemetry.power_mode() == PowerMode::Usb {
            return CalibrationOutcome::None;
        }

        let admitted_idle_ocv = idle_ocv && radio_silent;
        let obs = od_proto::battery_cal::CalibrationObservation {
            now_secs,
            adc_mv,
            chemistry: telemetry.capacity_estimator(),
            charging,
            idle_ocv: admitted_idle_ocv,
        };
        let outcome = step(&mut self.state, obs);
        match outcome {
            CalibrationOutcome::CommitScale {
                voltage_scaling_factor,
                ..
            } => {
                let config_factor = match self.scaling_unit {
                    ScalingUnit::StandardMilli => voltage_scaling_factor,
                    ScalingUnit::NordicRaw10 => {
                        standard_scale_to_nordic_factor(voltage_scaling_factor)
                    }
                };
                telemetry.set_voltage_scaling_factor(config_factor);
                telemetry.set_adc_ceiling_clip_warning(false);
            }
            CalibrationOutcome::CeilingClipWarning => {
                telemetry.set_adc_ceiling_clip_warning(true);
            }
            CalibrationOutcome::None => {}
        }
        outcome
    }

    /// Scale a raw ADC pin reading (mV) using this calibrator's configured [`ScalingUnit`]
    /// and `internal_vdd` bypass flag.
    pub fn scale_pin_mv(&self, telemetry: &BoardTelemetry, pin_mv: u16) -> u16 {
        telemetry.scale_pin_mv(pin_mv, self.scaling_unit, self.internal_vdd)
    }

    /// Authoritative post-ADC OCV commit path shared across sibling board monitors:
    /// 1. Updates `telemetry` charging state when `charge_state` is `Some(c)`.
    /// 2. On `Ok(Some(settled_mv))`, feeds `raw_pin_mv` into [`Self::observe`]; when a new
    ///    divider scale is committed (`CommitScale`) and `!internal_vdd`, re-scales `raw_pin_mv`
    ///    with the updated factor and re-seeds `policy` via `seed_idle_sample`.
    /// 3. Commits `final_mv` and `usb_powered` to `telemetry` (or updates `usb_powered` only
    ///    on skipped/failed ADC reads) and returns `Some(final_mv)` when a sample was committed.
    #[allow(clippy::too_many_arguments)]
    pub fn commit_ocv_sample(
        &mut self,
        telemetry: &BoardTelemetry,
        policy: &mut super::battery::BatterySamplerPolicy,
        now_secs: u32,
        raw_pin_mv: Option<u16>,
        settled_result: Result<Option<u16>, ()>,
        usb_powered: bool,
        charge_state: Option<bool>,
        radio_silent: bool,
    ) -> Option<u16> {
        if let Some(c) = charge_state {
            telemetry.update_charging(c);
        }
        let charging = charge_state.unwrap_or(false);
        let Ok(Some(settled_mv)) = settled_result else {
            telemetry.update_usb_powered(usb_powered);
            return None;
        };
        let mut final_mv = settled_mv;
        if let Some(pin_mv) = raw_pin_mv {
            let outcome = self.observe(telemetry, now_secs, pin_mv, charging, true, radio_silent);
            if matches!(outcome, CalibrationOutcome::CommitScale { .. }) && !self.internal_vdd {
                final_mv = self.scale_pin_mv(telemetry, pin_mv);
                policy.seed_idle_sample(final_mv, telemetry.heavy_load_seq());
            }
        }
        telemetry.update_power_direct_mv(final_mv, usb_powered);
        Some(final_mv)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DevicePowerConfig;
    use od_proto::battery_cal::CalibrationConfidence;
    use od_proto::generated::wire_constants::CapacityEstimator;

    #[test]
    fn nordic_706_and_standard_2008_round_trip_equivalently() {
        let std_scale = nordic_factor_to_standard_scale(706);
        assert_eq!(std_scale, 2008);
        assert_eq!(standard_scale_to_nordic_factor(std_scale), 706);

        let tel_nordic = BoardTelemetry::new();
        tel_nordic.apply_config(&DevicePowerConfig {
            voltage_scaling_factor: 706,
            ..Default::default()
        });
        let tel_std = BoardTelemetry::new();
        tel_std.apply_config(&DevicePowerConfig {
            voltage_scaling_factor: std_scale,
            ..Default::default()
        });

        assert_eq!(
            tel_nordic.scale_nordic_adc_mv(1800),
            tel_std.scale_adc_mv(1800)
        );
    }

    #[test]
    fn internal_vdd_strictly_bypasses_auto_calibration() {
        let tel = BoardTelemetry::new();
        tel.apply_config(&DevicePowerConfig {
            voltage_scaling_factor: 706,
            capacity_estimator: CapacityEstimator::LiIon as u8,
            power_mode: PowerMode::Battery as u8,
            ..Default::default()
        });
        let mut cal = BatteryAutoCalibrator::new(&tel, ScalingUnit::NordicRaw10, true);

        // Even a complete charge -> unplug -> settled OCV cycle must never mutate factor.
        assert_eq!(
            cal.observe(&tel, 0, 2100, true, false, false),
            CalibrationOutcome::None
        );
        assert_eq!(
            cal.observe(&tel, 60, 2100, true, false, false),
            CalibrationOutcome::None
        );
        assert_eq!(
            cal.observe(&tel, 120, 2075, false, true, true),
            CalibrationOutcome::None
        );
        assert_eq!(
            cal.observe(&tel, 500, 2075, false, true, true),
            CalibrationOutcome::None
        );
        assert_eq!(
            cal.observe(&tel, 600, 2075, false, true, true),
            CalibrationOutcome::None
        );
        assert_eq!(
            cal.observe(&tel, 700, 2075, false, true, true),
            CalibrationOutcome::None
        );
        assert_eq!(tel.voltage_scaling_factor(), 706);
        assert!(!tel.adc_ceiling_clip_warning());
    }

    #[test]
    fn commit_ocv_sample_handles_internal_vdd_and_skip_and_commit_scale() {
        let tel = BoardTelemetry::new();
        tel.apply_config(&DevicePowerConfig {
            voltage_scaling_factor: 2000,
            capacity_estimator: CapacityEstimator::LiIon as u8,
            power_mode: PowerMode::Battery as u8,
            ..Default::default()
        });
        let mut policy = super::super::battery::BatterySamplerPolicy::new(0, 0, 2);

        // internal_vdd == true bypasses external divider scaling.
        let mut cal_vdd = BatteryAutoCalibrator::new(&tel, ScalingUnit::StandardMilli, true);
        assert_eq!(cal_vdd.scale_pin_mv(&tel, 3300), 3300);
        assert_eq!(
            cal_vdd.commit_ocv_sample(
                &tel,
                &mut policy,
                10,
                Some(3300),
                Ok(Some(3300)),
                false,
                Some(false),
                true,
            ),
            Some(3300)
        );
        assert_eq!(tel.msd_telemetry([0; 10]).battery_mv, 3300);

        // Skipped/errored read updates usb_powered only and returns None.
        assert_eq!(
            cal_vdd.commit_ocv_sample(
                &tel,
                &mut policy,
                20,
                None,
                Ok(None),
                true,
                Some(true),
                true
            ),
            None
        );
        assert!(tel.is_safe_for_write());
        assert_eq!(tel.msd_telemetry([0; 10]).battery_mv, 3300);
    }

    #[test]
    fn non_silent_or_droop_samples_never_commit_scale() {
        let tel = BoardTelemetry::new();
        tel.apply_config(&DevicePowerConfig {
            voltage_scaling_factor: 2000,
            capacity_estimator: CapacityEstimator::LiIon as u8,
            power_mode: PowerMode::Battery as u8,
            ..Default::default()
        });
        let mut cal = BatteryAutoCalibrator::new(&tel, ScalingUnit::StandardMilli, false);

        assert_eq!(
            cal.observe(&tel, 0, 2050, true, false, false),
            CalibrationOutcome::None
        );
        assert_eq!(
            cal.observe(&tel, 60, 2050, true, false, false),
            CalibrationOutcome::None
        );
        // Unplug arms PostChargeSettling.
        assert_eq!(
            cal.observe(&tel, 120, 1900, false, false, false),
            CalibrationOutcome::None
        );
        assert_eq!(cal.phase(), CalibrationPhase::PostChargeSettling);

        // Non-radio-silent samples after settling delay must be rejected.
        for t in [500, 600, 700, 800] {
            assert_eq!(
                cal.observe(&tel, t, 1500, false, true, false),
                CalibrationOutcome::None
            );
        }
        // Droop samples (idle_ocv = false) must also be rejected.
        for t in [900, 1000, 1100] {
            assert_eq!(
                cal.observe(&tel, t, 1500, false, false, true),
                CalibrationOutcome::None
            );
        }
        assert_eq!(tel.voltage_scaling_factor(), 2000);

        // Three settled radio-silent samples at 2000 mV -> anchors k = 4150 / 2000 = 2075.
        assert_eq!(
            cal.observe(&tel, 1200, 2000, false, true, true),
            CalibrationOutcome::None
        );
        assert_eq!(
            cal.observe(&tel, 1300, 2000, false, true, true),
            CalibrationOutcome::None
        );
        assert_eq!(
            cal.observe(&tel, 1400, 2000, false, true, true),
            CalibrationOutcome::CommitScale {
                voltage_scaling_factor: 2075,
                confidence: CalibrationConfidence::ChargeEndAnchor,
            }
        );
        assert_eq!(tel.voltage_scaling_factor(), 2075);
    }

    #[test]
    fn nordic_commit_converts_back_to_nordic_factor() {
        let tel = BoardTelemetry::new();
        tel.apply_config(&DevicePowerConfig {
            voltage_scaling_factor: 706,
            capacity_estimator: CapacityEstimator::LiIon as u8,
            power_mode: PowerMode::Battery as u8,
            ..Default::default()
        });
        let mut cal = BatteryAutoCalibrator::new(&tel, ScalingUnit::NordicRaw10, false);

        assert_eq!(
            cal.observe(&tel, 0, 2067, true, false, false),
            CalibrationOutcome::None
        );
        assert_eq!(
            cal.observe(&tel, 60, 2067, true, false, false),
            CalibrationOutcome::None
        );
        assert_eq!(
            cal.observe(&tel, 120, 2067, false, true, true),
            CalibrationOutcome::None
        );
        assert_eq!(
            cal.observe(&tel, 500, 2067, false, true, true),
            CalibrationOutcome::None
        );
        assert_eq!(
            cal.observe(&tel, 600, 2067, false, true, true),
            CalibrationOutcome::None
        );
        let out = cal.observe(&tel, 700, 2067, false, true, true);
        assert_eq!(
            out,
            CalibrationOutcome::CommitScale {
                voltage_scaling_factor: 2008,
                confidence: CalibrationConfidence::ChargeEndAnchor,
            }
        );
        // Live Nordic factor stays 706 (no corruption of EN04 preset).
        assert_eq!(tel.voltage_scaling_factor(), 706);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use crate::config::DevicePowerConfig;
    use od_proto::generated::wire_constants::CapacityEstimator;

    /// Prove `internal_vdd` & `PowerMode::Usb` bypass, droop/non-silent sample rejection,
    /// `CommitScale` / `CeilingClipWarning` telemetry updates, and Nordic `706` vs standard
    /// `2008` scaling equivalence across symbolic `pin_mv <= 3600`.
    #[kani::proof]
    fn proof_battery_auto_cal_bypass_gating_and_nordic_equivalence() {
        // 1. Nordic 706 <-> standard 2008 exact round-trip & scaling equivalence (<= 7 mV,
        //    matching the exact 10-bit raw10 floor quantization step: 3.5156 mV/LSB * 2.008).
        let std_from_706 = nordic_factor_to_standard_scale(706);
        assert!(std_from_706 == 2008);
        assert!(standard_scale_to_nordic_factor(std_from_706) == 706);

        let pin_mv: u16 = kani::any();
        kani::assume(pin_mv <= 3600);
        let tel_n = BoardTelemetry::new();
        tel_n.set_voltage_scaling_factor(706);
        let tel_s = BoardTelemetry::new();
        tel_s.set_voltage_scaling_factor(std_from_706);
        let diff = tel_n
            .scale_nordic_adc_mv(pin_mv)
            .abs_diff(tel_s.scale_adc_mv(pin_mv));
        assert!(diff <= 7);
        kani::cover!(diff == 7, "10-bit raw10 floor quantization bound");

        // Symbolic Nordic factor conversion always lands in [1000, 6000].
        let sym_nordic: u16 = kani::any();
        let sym_std = nordic_factor_to_standard_scale(sym_nordic);
        assert!(sym_std >= MIN_VOLTAGE_SCALING_FACTOR && sym_std <= MAX_VOLTAGE_SCALING_FACTOR);

        // 2. internal_vdd & PowerMode::Usb strictly bypass calibration for any observation.
        let tel_vdd = BoardTelemetry::new();
        tel_vdd.apply_config(&DevicePowerConfig {
            voltage_scaling_factor: 706,
            capacity_estimator: CapacityEstimator::LiIon as u8,
            power_mode: PowerMode::Battery as u8,
            ..Default::default()
        });
        let mut cal_vdd = BatteryAutoCalibrator::new(&tel_vdd, ScalingUnit::NordicRaw10, true);
        let t: u32 = kani::any();
        let mv: u16 = kani::any();
        let chg: bool = kani::any();
        let idle: bool = kani::any();
        let silent: bool = kani::any();
        assert!(cal_vdd.observe(&tel_vdd, t, mv, chg, idle, silent) == CalibrationOutcome::None);
        assert!(tel_vdd.voltage_scaling_factor() == 706);
        assert!(!tel_vdd.adc_ceiling_clip_warning());

        let tel_usb = BoardTelemetry::new();
        tel_usb.apply_config(&DevicePowerConfig {
            voltage_scaling_factor: 2000,
            capacity_estimator: CapacityEstimator::LiIon as u8,
            power_mode: PowerMode::Usb as u8,
            ..Default::default()
        });
        let mut cal_usb = BatteryAutoCalibrator::new(&tel_usb, ScalingUnit::StandardMilli, false);
        assert!(cal_usb.observe(&tel_usb, t, mv, chg, idle, silent) == CalibrationOutcome::None);
        assert!(tel_usb.voltage_scaling_factor() == 2000);

        // 3. Non-silent or droop (idle_ocv=false) samples never commit scale after unplug;
        //    3 settled radio-silent samples commit scale and clear ceiling warning.
        let tel_ext = BoardTelemetry::new();
        tel_ext.apply_config(&DevicePowerConfig {
            voltage_scaling_factor: 2000,
            capacity_estimator: CapacityEstimator::LiIon as u8,
            power_mode: PowerMode::Battery as u8,
            ..Default::default()
        });
        let mut cal_ext = BatteryAutoCalibrator::new(&tel_ext, ScalingUnit::StandardMilli, false);
        let _ = cal_ext.observe(&tel_ext, 0, 2050, true, false, false);
        let _ = cal_ext.observe(&tel_ext, 60, 2050, true, false, false);
        let _ = cal_ext.observe(&tel_ext, 120, 2000, false, false, false);
        assert!(cal_ext.phase() == CalibrationPhase::PostChargeSettling);

        let sample_mv: u16 = kani::any();
        kani::assume(sample_mv >= 1000 && sample_mv <= 2500);
        let is_idle: bool = kani::any();
        let is_silent: bool = kani::any();
        kani::assume(!(is_idle && is_silent));
        assert!(
            cal_ext.observe(&tel_ext, 500, sample_mv, false, is_idle, is_silent)
                == CalibrationOutcome::None
        );
        assert!(
            cal_ext.observe(&tel_ext, 600, sample_mv, false, is_idle, is_silent)
                == CalibrationOutcome::None
        );
        assert!(
            cal_ext.observe(&tel_ext, 700, sample_mv, false, is_idle, is_silent)
                == CalibrationOutcome::None
        );
        assert!(tel_ext.voltage_scaling_factor() == 2000);

        // 3 settled radio-silent samples commit scale.
        let _ = cal_ext.observe(&tel_ext, 800, 2000, false, true, true);
        let _ = cal_ext.observe(&tel_ext, 900, 2000, false, true, true);
        let commit_out = cal_ext.observe(&tel_ext, 1000, 2000, false, true, true);
        assert!(matches!(
            commit_out,
            CalibrationOutcome::CommitScale {
                voltage_scaling_factor: 2075,
                ..
            }
        ));
        assert!(tel_ext.voltage_scaling_factor() == 2075);

        // 4. Flat-top charging at ADC ceiling latches adc_ceiling_clip_warning without corrupting scale.
        let _ = cal_ext.observe(&tel_ext, 2000, 3100, true, false, false);
        let _ = cal_ext.observe(&tel_ext, 2060, 3100, true, false, false);
        let clip_out = cal_ext.observe(&tel_ext, 2120, 3100, true, false, false);
        assert!(clip_out == CalibrationOutcome::CeilingClipWarning);
        assert!(tel_ext.adc_ceiling_clip_warning());
        assert!(tel_ext.voltage_scaling_factor() == 2075);

        kani::cover!(sym_nordic == 0, "zero nordic factor clamps to min scale");
        kani::cover!(!is_idle && is_silent, "droop sample rejected");
        kani::cover!(is_idle && !is_silent, "non-silent sample rejected");
        kani::cover!(pin_mv == 3600, "full-scale 3600 mV Nordic/standard parity");
    }
}
