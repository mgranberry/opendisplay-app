//! Idle sleep policy tracker, adaptive poll cadence, analog wake trigger, and
//! deep-sleep / System OFF pin plan (`OD-194`).

use crate::config::{
    DevicePowerConfig, PowerLatchMode, PowerRailConfig, ResolvedDigitalInput, SleepHoldPin,
    MAX_DIGITAL_INPUTS, MAX_SLEEP_HOLD_PINS,
};

/// Hardware-agnostic idle deep-sleep policy tracker honoring `PowerOption`
/// (`sleep_timeout_ms` and `min_wake_time_seconds`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdleSleepTracker {
    idle_ms: u32,
    uptime_ms: u32,
}

impl IdleSleepTracker {
    /// Create a new idle sleep tracker starting at zero uptime and zero idle time.
    pub const fn new() -> Self {
        Self {
            idle_ms: 0,
            uptime_ms: 0,
        }
    }

    /// Advance uptime by `elapsed_ms`, reset or accumulate idle time, and return `true`
    /// when `deep_sleep_time_seconds > 0`, `sleep_timeout_ms > 0`, and both idle and
    /// `min_wake_time_seconds` thresholds have been reached.
    pub fn tick(
        &mut self,
        elapsed_ms: u32,
        stay_awake: bool,
        sleep_timeout_ms: u16,
        deep_sleep_time_seconds: u16,
        min_wake_time_seconds: u16,
    ) -> bool {
        self.uptime_ms = self.uptime_ms.saturating_add(elapsed_ms);
        if stay_awake {
            self.idle_ms = 0;
            return false;
        }
        self.idle_ms = self.idle_ms.saturating_add(elapsed_ms);
        let timeout_ms = u32::from(sleep_timeout_ms);
        let min_wake_ms = u32::from(min_wake_time_seconds).saturating_mul(1000);
        deep_sleep_time_seconds > 0
            && timeout_ms > 0
            && self.idle_ms >= timeout_ms
            && self.uptime_ms >= min_wake_ms
    }
}

/// Adaptive polling cadence that runs at `fast_ms` while `active` or within `boost_ms`
/// of the last activity, then relaxes to `slow_ms` to cut idle light-sleep wakeups.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdaptivePollCadence {
    fast_ms: u32,
    slow_ms: u32,
    boost_ms: u32,
    boost_rem_ms: u32,
}

impl AdaptivePollCadence {
    /// Create a cadence controller with fast, slow, and post-activity boost durations in ms.
    pub const fn new(fast_ms: u32, slow_ms: u32, boost_ms: u32) -> Self {
        Self {
            fast_ms,
            slow_ms,
            boost_ms,
            boost_rem_ms: boost_ms,
        }
    }

    /// Return the next sleep interval in ms after advancing the boost window by `elapsed_ms`.
    pub fn next_interval_ms(&mut self, active: bool, elapsed_ms: u32) -> u32 {
        if active {
            self.boost_rem_ms = self.boost_ms;
            return self.fast_ms;
        }
        self.boost_rem_ms = self.boost_rem_ms.saturating_sub(elapsed_ms);
        if self.boost_rem_ms > 0 {
            self.fast_ms
        } else {
            self.slow_ms
        }
    }
}

/// Hardware-agnostic analog comparator wake trigger (e.g., nRF52840 `LPCOMP`
/// monitoring a resistor-ladder button channel at ~0.5 µA with zero CPU polling).
#[allow(async_fn_in_trait)]
pub trait AnalogWakeTrigger {
    /// Wait asynchronously in System ON idle sleep until the analog input crosses
    /// the configured wake threshold.
    async fn wait_for_trigger(&mut self);

    /// Arm the analog comparator as a System OFF / deep-sleep wakeup source.
    fn arm_deep_sleep_wake(&mut self);
}

/// Hardware-agnostic deep-sleep / System OFF pin plan derived from [`DevicePowerConfig`].
///
/// Captures the resolved power rail, power latch, `SystemConfig.sleep_hold_pins`,
/// digital wake inputs, and optional analog wake source, and computes the exact
/// bitmask of pins whose GPIO buffers/states must remain retained during sleep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SleepPinPlan {
    pub power_rail: Option<PowerRailConfig>,
    pub power_latch: PowerLatchMode,
    pub sleep_holds: [Option<SleepHoldPin>; MAX_SLEEP_HOLD_PINS],
    pub sleep_hold_count: usize,
    pub wake_inputs: [Option<ResolvedDigitalInput>; MAX_DIGITAL_INPUTS],
    pub wake_input_count: usize,
    pub has_analog_wake: bool,
}

impl SleepPinPlan {
    /// Build a deep-sleep pin plan from the resolved inputs, holds, and power config.
    pub fn from_config(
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
            sleep_hold_count,
            wake_inputs,
            wake_input_count,
            has_analog_wake,
        }
    }

    /// Returns `true` when at least one digital or analog wake source is armed,
    /// or when an external power latch will cut power cleanly on shutdown.
    pub const fn can_enter_deep_sleep(&self) -> bool {
        self.wake_input_count > 0
            || self.has_analog_wake
            || !matches!(self.power_latch, PowerLatchMode::None)
    }

    /// Returns a 64-bit mask of GPIO numbers (`0..64`) that must NOT have their
    /// pin configuration reset/disconnected when entering System OFF:
    /// armed wake inputs, sleep-hold pins, power rail, power latch pins, and any
    /// board-specified `extra_preserved_pins` (e.g., QSPI flash `CSN`).
    pub fn retained_pin_mask(&self, extra_preserved_pins: &[u8]) -> u64 {
        let mut mask = 0u64;
        let set_pin = |m: &mut u64, pin: u8| {
            if pin < 64 {
                *m |= 1u64 << pin;
            }
        };
        if let Some(rail) = self.power_rail {
            set_pin(&mut mask, rail.pin);
        }
        match self.power_latch {
            PowerLatchMode::None => {}
            PowerLatchMode::HoldPin {
                enable_pin,
                button_pin,
            } => {
                set_pin(&mut mask, enable_pin);
                if let Some(btn) = button_pin {
                    set_pin(&mut mask, btn);
                }
            }
            PowerLatchMode::Dff {
                data_pin,
                clock_pin,
            } => {
                set_pin(&mut mask, data_pin);
                set_pin(&mut mask, clock_pin);
            }
        }
        for hold in self.sleep_holds[..self.sleep_hold_count].iter().flatten() {
            set_pin(&mut mask, hold.pin);
        }
        for input in self.wake_inputs[..self.wake_input_count].iter().flatten() {
            set_pin(&mut mask, input.pin);
        }
        for &pin in extra_preserved_pins {
            set_pin(&mut mask, pin);
        }
        mask
    }
}
