//! Idle sleep policy tracker, adaptive poll cadence, analog wake trigger, and
//! deep-sleep / System OFF pin plan (`OD-194`, delegated to [`miser::sleep_plan`]).

use crate::config::{DevicePowerConfig, MAX_DIGITAL_INPUTS};

pub use miser::sleep_plan::{
    AdaptivePollCadence, AnalogWakeTrigger, IdleSleepTracker, SleepPinPlan, WakePinKind,
};

/// OpenDisplay [`DevicePowerConfig`] builder extension for [`SleepPinPlan`].
pub trait SleepPinPlanConfigExt {
    /// Build a deep-sleep pin plan from resolved inputs, holds, and power config.
    fn from_config(
        cfg: &DevicePowerConfig,
        reserved_pins: &[u8],
        max_pin: u8,
        has_analog_wake: bool,
    ) -> Self;
}

impl SleepPinPlanConfigExt for SleepPinPlan {
    fn from_config(
        cfg: &DevicePowerConfig,
        reserved_pins: &[u8],
        max_pin: u8,
        has_analog_wake: bool,
    ) -> Self {
        let (sleep_holds, sleep_hold_count) = cfg.resolve_sleep_hold_pins(reserved_pins, max_pin);
        let (all_inputs, input_count) = cfg.resolve_digital_inputs(reserved_pins, max_pin);
        let mut wake_inputs = [None; MAX_DIGITAL_INPUTS];
        let mut wake_input_count = 0usize;
        for input in all_inputs[..input_count].iter().flatten() {
            if input.wake_enabled {
                wake_inputs[wake_input_count] = Some(*input);
                wake_input_count += 1;
            }
        }
        Self {
            power_rail: cfg.power_rail(max_pin),
            power_latch: cfg.power_latch_mode(max_pin),
            sleep_holds,
            sleep_hold_count: sleep_hold_count as u8,
            wake_inputs,
            wake_input_count: wake_input_count as u8,
            has_analog_wake,
        }
    }
}
