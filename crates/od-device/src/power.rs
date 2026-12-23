//! Hardware-agnostic RAII sleep-lock shared by embedded targets (`nRF52`, `ESP32`).

use core::cell::{Cell, RefCell};
use core::future::poll_fn;
use core::sync::atomic::{AtomicBool, AtomicI16, AtomicU16, AtomicU8, Ordering};
use core::task::{Poll, Waker};

use od_proto::battery::{capacity_estimator_or_default, min_safe_write_mv, power_mode_or_default};
use od_proto::generated::wire_constants::{CapacityEstimator, PowerMode};

use crate::config::{
    DevicePowerConfig, PowerLatchMode, PowerRailConfig, ResolvedDigitalInput, SleepHoldPin,
    MAX_DIGITAL_INPUTS, MAX_SLEEP_HOLD_PINS,
};
use crate::control::{
    build_msd_payload_from, MsdTelemetry, MSD_EXTRA_DYNAMIC_LEN, MSD_PAYLOAD_LEN,
};

/// Minimum battery voltage (mV) allowed for risky flash writes or panel refreshes on default 1S Li-Ion.
pub const LOW_BATTERY_GUARD_MV: u16 =
    min_safe_write_mv(CapacityEstimator::LiIon, PowerMode::Battery);

/// Default post-load settling holdoff (ms) after an EPD refresh or heavy radio TX
/// before accepting a fresh idle-OCV battery measurement into MSD telemetry.
pub const DEFAULT_BATTERY_SETTLE_HOLDOFF_MS: u64 = 5_000;

/// Default debounce duration (ms) for [`PowerLatchButton`].
pub const PWR_LATCH_DEBOUNCE_MS: u32 = 50;

/// Default long-press duration (ms) for [`PowerLatchButton`] clean shutdown.
pub const PWR_LATCH_SHUTDOWN_MS: u32 = 3000;

/// Duration (ms) a momentary button press remains latched in MSD `button_data`.
pub const BUTTON_PRESS_LATCH_MS: u32 = 2000;

/// Sentinel button ID meaning no button is pressed on an ADC resistor ladder.
pub const BUTTON_NONE: u8 = 0;

/// Lower 3 bits of OpenDisplay MSD `button_data`: button ID (`0..=7`).
pub const MSD_BUTTON_ID_MASK: u8 = 0x07;

/// 4-bit per-button press counter mask in OpenDisplay MSD `button_data` (`0..=15`).
pub const MSD_BUTTON_PRESS_COUNT_MASK: u8 = 0x0F;

/// Bit shift for per-button press counter in OpenDisplay MSD `button_data` (bits `3..=6`).
pub const MSD_BUTTON_PRESS_COUNT_SHIFT: u8 = 3;

/// Bit shift for current pressed state in OpenDisplay MSD `button_data` (bit `7`: `1` = pressed, `0` = released).
pub const MSD_BUTTON_STATE_SHIFT: u8 = 7;

/// Encode an OpenDisplay BLE MSD `button_data` byte:
/// `(button_id & 0x07) | ((press_count & 0x0F) << 3) | ((pressed as u8) << 7)`.
pub const fn encode_msd_button_byte(button_id: u8, press_count: u8, pressed: bool) -> u8 {
    (button_id & MSD_BUTTON_ID_MASK)
        | ((press_count & MSD_BUTTON_PRESS_COUNT_MASK) << MSD_BUTTON_PRESS_COUNT_SHIFT)
        | ((pressed as u8) << MSD_BUTTON_STATE_SHIFT)
}

/// Outcome of polling [`PowerLatchButton`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerButtonAction {
    None,
    ShortPress,
    LongPressShutdown,
}

/// Hardware-agnostic state machine for `OD_DEVICE_FLAG_PWR_LATCH` (`pwr_pin_3`).
///
/// Requires the power button to be released at least once after boot before arming
/// short-press or 3-second long-press shutdown, preventing a boot-hold from turning
/// the device off before the user lets go.
#[derive(Clone, Copy, Debug)]
pub struct PowerLatchButton {
    debounce_ms: u32,
    long_press_ms: u32,
    released_since_boot: bool,
    pressed_ms: u32,
    shutdown_fired: bool,
}

impl Default for PowerLatchButton {
    fn default() -> Self {
        Self::new(PWR_LATCH_DEBOUNCE_MS, PWR_LATCH_SHUTDOWN_MS)
    }
}

impl PowerLatchButton {
    pub const fn new(debounce_ms: u32, long_press_ms: u32) -> Self {
        Self::with_initial_pressed(debounce_ms, long_press_ms, true)
    }

    /// Create a power-latch button seeded with its boot-time pressed state.
    ///
    /// When `pressed_at_boot` is `false`, the button is already released at boot
    /// and armed immediately so the very first press is never swallowed as a boot-hold.
    /// When `pressed_at_boot` is `true`, the button requires one release before arming
    /// so holding power through boot cannot trigger a 3-second shutdown.
    pub const fn with_initial_pressed(
        debounce_ms: u32,
        long_press_ms: u32,
        pressed_at_boot: bool,
    ) -> Self {
        Self {
            debounce_ms,
            long_press_ms,
            released_since_boot: !pressed_at_boot,
            pressed_ms: 0,
            shutdown_fired: false,
        }
    }

    pub const fn is_pressed(&self) -> bool {
        self.released_since_boot && self.pressed_ms >= self.debounce_ms
    }

    /// Returns `true` when the power button is actively being held (even before
    /// debounce completes), so adaptive pollers immediately boost to fast cadence.
    pub const fn has_pending_activity(&self) -> bool {
        self.pressed_ms > 0
    }

    pub fn poll(&mut self, pressed: bool, dt_ms: u32) -> PowerButtonAction {
        if !self.released_since_boot {
            if !pressed {
                self.released_since_boot = true;
            }
            return PowerButtonAction::None;
        }
        if pressed {
            self.pressed_ms = self.pressed_ms.saturating_add(dt_ms);
            if self.pressed_ms >= self.long_press_ms && !self.shutdown_fired {
                self.shutdown_fired = true;
                return PowerButtonAction::LongPressShutdown;
            }
            return PowerButtonAction::None;
        }
        let action = if self.pressed_ms >= self.debounce_ms && !self.shutdown_fired {
            PowerButtonAction::ShortPress
        } else {
            PowerButtonAction::None
        };
        self.pressed_ms = 0;
        self.shutdown_fired = false;
        action
    }
}

/// Inclusive raw ADC band for one button on a resistor ladder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdcLadderBand {
    pub min_raw: u16,
    pub max_raw: u16,
    pub button_id: u8,
}

/// Hysteresis + consecutive-sample debouncer for ADC resistor-ladder buttons.
#[derive(Clone, Copy, Debug)]
pub struct AdcLadderDebouncer {
    bands: &'static [AdcLadderBand],
    hysteresis: u16,
    debounce_samples: u8,
    active_button: u8,
    candidate_button: u8,
    candidate_count: u8,
}

impl AdcLadderDebouncer {
    pub const fn new(
        bands: &'static [AdcLadderBand],
        hysteresis: u16,
        debounce_samples: u8,
    ) -> Self {
        let req = if debounce_samples == 0 {
            1
        } else {
            debounce_samples
        };
        Self {
            bands,
            hysteresis,
            debounce_samples: req,
            active_button: BUTTON_NONE,
            candidate_button: BUTTON_NONE,
            candidate_count: 0,
        }
    }

    pub const fn active(&self) -> u8 {
        self.active_button
    }

    /// Returns `true` when a button is active or a candidate transition is in progress
    /// (awaiting debounce confirmation), so adaptive pollers boost to fast cadence
    /// immediately on the first sample instead of waiting a full slow-poll interval.
    pub const fn has_pending_activity(&self) -> bool {
        self.active_button != BUTTON_NONE || self.candidate_count > 0
    }

    fn classify(&self, raw: u16) -> u8 {
        if self.active_button != BUTTON_NONE {
            for band in self.bands {
                if band.button_id == self.active_button {
                    let lo = band.min_raw.saturating_sub(self.hysteresis);
                    let hi = band.max_raw.saturating_add(self.hysteresis);
                    if raw >= lo && raw <= hi {
                        return self.active_button;
                    }
                    break;
                }
            }
        }
        for band in self.bands {
            if raw >= band.min_raw && raw <= band.max_raw {
                return band.button_id;
            }
        }
        BUTTON_NONE
    }

    /// Feed a raw ADC reading. Returns `Some(button_id)` on a debounced rising edge
    /// to a non-zero button, or `None` otherwise.
    pub fn update(&mut self, raw: u16) -> Option<u8> {
        let classified = self.classify(raw);
        if classified == self.active_button {
            self.candidate_button = classified;
            self.candidate_count = 0;
            return None;
        }
        if classified != self.candidate_button {
            self.candidate_button = classified;
            self.candidate_count = 1;
        } else {
            self.candidate_count = self.candidate_count.saturating_add(1);
        }
        if self.candidate_count >= self.debounce_samples {
            self.active_button = classified;
            self.candidate_count = 0;
            if classified != BUTTON_NONE {
                return Some(classified);
            }
        }
        None
    }
}

/// Snapshot of live board power and button telemetry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BoardTelemetrySnapshot {
    pub battery_mv: u16,
    pub temperature_half_c: i16,
    pub usb_powered: bool,
    pub charging: bool,
    pub button_data: u8,
    pub loop_counter: u8,
}

/// Lock-free shared board telemetry and active power-config state for embedded targets.
/// Uses only atomic `load`/`store` so it works on `riscv32imc` without `A` extension.
pub struct BoardTelemetry {
    battery_mv: AtomicU16,
    temperature_half_c: AtomicI16,
    usb_powered: AtomicBool,
    charging: AtomicBool,
    button_data: AtomicU8,
    loop_counter: AtomicU8,
    voltage_scaling_factor: AtomicU16,
    power_mode: AtomicU8,
    capacity_estimator: AtomicU8,
    device_flags: AtomicU8,
    input_invert: AtomicU8,
    sleep_timeout_ms: AtomicU16,
    deep_sleep_time_seconds: AtomicU16,
    min_wake_time_seconds: AtomicU16,
    power_off_requested: AtomicBool,
    ble_connected: AtomicBool,
    ble_transfer_active: AtomicBool,
    ip_transfer_active: AtomicBool,
    epd_refresh_active: AtomicBool,
    heavy_load_seq: AtomicU16,
    reboot_flag: AtomicBool,
}

impl Default for BoardTelemetry {
    fn default() -> Self {
        Self::new()
    }
}

impl BoardTelemetry {
    pub const fn new() -> Self {
        Self {
            battery_mv: AtomicU16::new(0),
            temperature_half_c: AtomicI16::new(0),
            usb_powered: AtomicBool::new(false),
            charging: AtomicBool::new(false),
            button_data: AtomicU8::new(0),
            loop_counter: AtomicU8::new(0),
            voltage_scaling_factor: AtomicU16::new(1000),
            power_mode: AtomicU8::new(PowerMode::Battery as u8),
            capacity_estimator: AtomicU8::new(CapacityEstimator::LiIon as u8),
            device_flags: AtomicU8::new(0),
            input_invert: AtomicU8::new(0),
            sleep_timeout_ms: AtomicU16::new(0),
            deep_sleep_time_seconds: AtomicU16::new(0),
            min_wake_time_seconds: AtomicU16::new(0),
            power_off_requested: AtomicBool::new(false),
            ble_connected: AtomicBool::new(false),
            ble_transfer_active: AtomicBool::new(false),
            ip_transfer_active: AtomicBool::new(false),
            epd_refresh_active: AtomicBool::new(false),
            heavy_load_seq: AtomicU16::new(0),
            reboot_flag: AtomicBool::new(true),
        }
    }

    pub fn apply_config(&self, cfg: &DevicePowerConfig) {
        self.voltage_scaling_factor
            .store(cfg.voltage_scaling_factor, Ordering::Relaxed);
        self.power_mode.store(cfg.power_mode, Ordering::Relaxed);
        self.capacity_estimator
            .store(cfg.capacity_estimator, Ordering::Relaxed);
        self.device_flags.store(cfg.device_flags, Ordering::Relaxed);
        self.input_invert.store(cfg.input_invert, Ordering::Relaxed);
        self.sleep_timeout_ms
            .store(cfg.sleep_timeout_ms, Ordering::Relaxed);
        self.deep_sleep_time_seconds
            .store(cfg.deep_sleep_time_seconds, Ordering::Relaxed);
        self.min_wake_time_seconds
            .store(cfg.min_wake_time_seconds, Ordering::Relaxed);
    }

    pub fn power_mode(&self) -> PowerMode {
        power_mode_or_default(self.power_mode.load(Ordering::Relaxed))
    }

    pub fn capacity_estimator(&self) -> CapacityEstimator {
        capacity_estimator_or_default(self.capacity_estimator.load(Ordering::Relaxed))
    }

    pub fn sleep_timeout_ms(&self) -> u16 {
        self.sleep_timeout_ms.load(Ordering::Relaxed)
    }

    pub fn deep_sleep_time_seconds(&self) -> u16 {
        self.deep_sleep_time_seconds.load(Ordering::Relaxed)
    }

    pub fn min_wake_time_seconds(&self) -> u16 {
        self.min_wake_time_seconds.load(Ordering::Relaxed)
    }

    pub fn request_power_off(&self) {
        self.power_off_requested.store(true, Ordering::Relaxed);
    }

    pub fn take_power_off_requested(&self) -> bool {
        let val = self.power_off_requested.load(Ordering::Relaxed);
        if val {
            self.power_off_requested.store(false, Ordering::Relaxed);
        }
        val
    }

    pub fn set_ble_connected(&self, connected: bool) {
        self.ble_connected.store(connected, Ordering::Relaxed);
        if !connected {
            self.set_ble_transfer_active(false);
        }
    }

    pub fn is_ble_connected(&self) -> bool {
        self.ble_connected.load(Ordering::Relaxed)
    }

    pub fn set_ble_transfer_active(&self, active: bool) {
        let was_active = self.ble_transfer_active.load(Ordering::Relaxed);
        self.ble_transfer_active.store(active, Ordering::Relaxed);
        if was_active && !active {
            self.note_heavy_load_ended();
        }
    }

    pub fn is_ble_transfer_active(&self) -> bool {
        self.ble_transfer_active.load(Ordering::Relaxed)
    }

    pub fn set_ip_transfer_active(&self, active: bool) {
        let was_active = self.ip_transfer_active.load(Ordering::Relaxed);
        self.ip_transfer_active.store(active, Ordering::Relaxed);
        if was_active && !active {
            self.note_heavy_load_ended();
        }
    }

    pub fn is_ip_transfer_active(&self) -> bool {
        self.ip_transfer_active.load(Ordering::Relaxed)
    }

    pub fn is_any_transfer_active(&self) -> bool {
        self.is_ble_transfer_active() || self.is_ip_transfer_active()
    }

    /// Track active EPD refresh load so [`BatterySamplerPolicy`] holds off ADC sampling
    /// during and immediately after a panel refresh.
    pub fn set_epd_refresh_active(&self, active: bool) {
        let was_active = self.epd_refresh_active.load(Ordering::Relaxed);
        self.epd_refresh_active.store(active, Ordering::Relaxed);
        if was_active && !active {
            self.note_heavy_load_ended();
        }
    }

    pub fn is_epd_refresh_active(&self) -> bool {
        self.epd_refresh_active.load(Ordering::Relaxed)
    }

    /// Returns `true` while any heavy battery load (BLE/IP transfer or EPD refresh) is active.
    pub fn is_heavy_load_active(&self) -> bool {
        self.is_any_transfer_active() || self.is_epd_refresh_active()
    }

    /// Record completion of a heavy load burst (EPD refresh, radio TX) so
    /// [`BatterySamplerPolicy`] arms its post-load settling holdoff even if the load
    /// began and finished between two battery monitor ticks.
    pub fn note_heavy_load_ended(&self) {
        let next = self.heavy_load_seq.load(Ordering::Relaxed).wrapping_add(1);
        self.heavy_load_seq.store(next, Ordering::Relaxed);
    }

    /// Monotonic counter incremented whenever a heavy load burst ends.
    pub fn heavy_load_seq(&self) -> u16 {
        self.heavy_load_seq.load(Ordering::Relaxed)
    }

    pub fn reboot_flag(&self) -> bool {
        self.reboot_flag.load(Ordering::Relaxed)
    }

    pub fn set_reboot_flag(&self, val: bool) {
        self.reboot_flag.store(val, Ordering::Relaxed);
    }

    /// Clears `reboot_flag`, returning `true` if it transitioned from `true` to `false`.
    pub fn clear_reboot_flag(&self) -> bool {
        let was_set = self.reboot_flag.load(Ordering::Relaxed);
        if was_set {
            self.reboot_flag.store(false, Ordering::Relaxed);
        }
        was_set
    }

    /// Builds the canonical [`MsdTelemetry`] snapshot shared across BLE advertising,
    /// `CMD_READ_MSD`, Thread SRP `msd=` TXT, and Wi-Fi mDNS `msd=` TXT.
    pub fn msd_telemetry(&self, extra_dynamic_data: [u8; MSD_EXTRA_DYNAMIC_LEN]) -> MsdTelemetry {
        let snap = self.snapshot();
        MsdTelemetry {
            battery_mv: snap.battery_mv,
            temperature_half_c: snap.temperature_half_c,
            button_data: snap.button_data,
            extra_dynamic_data,
            loop_counter: snap.loop_counter,
            reboot_flag: self.reboot_flag(),
        }
    }

    /// Encodes the canonical 14-byte v1 MSD payload directly from live telemetry
    /// (including `reboot_flag`).
    pub fn msd_payload(
        &self,
        extra_dynamic_data: [u8; MSD_EXTRA_DYNAMIC_LEN],
    ) -> [u8; MSD_PAYLOAD_LEN] {
        build_msd_payload_from(self.msd_telemetry(extra_dynamic_data))
    }

    /// Scale an external ADC pin reading (mV) using the active `voltage_scaling_factor`.
    pub fn scale_adc_mv(&self, adc_mv: u16) -> u16 {
        let cfg = DevicePowerConfig {
            voltage_scaling_factor: self.voltage_scaling_factor.load(Ordering::Relaxed),
            ..Default::default()
        };
        cfg.scale_battery_mv(adc_mv)
    }

    /// Scale a Nordic 10-bit calibrated ADC pin reading (mV) using `voltage_scaling_factor`.
    pub fn scale_nordic_adc_mv(&self, pin_mv: u16) -> u16 {
        let raw10 = u32::from(pin_mv) * 1024 / 3600;
        let factor = u32::from(self.voltage_scaling_factor.load(Ordering::Relaxed));
        u16::try_from(raw10 * factor / 100).unwrap_or(u16::MAX)
    }

    pub fn update_power_from_adc_mv(&self, adc_mv: u16, usb_powered: bool) -> u16 {
        let scaled = self.scale_adc_mv(adc_mv);
        self.update_battery_mv(scaled, usb_powered);
        scaled
    }

    /// Nordic presets calibrate against 10-bit counts at 3.6 V full scale.
    /// Firmware_Unified opendisplay_battery.c uses raw10 * factor / 100000 volts.
    pub fn update_power_from_nordic_adc_mv(&self, pin_mv: u16, usb_powered: bool) -> u16 {
        let mv = self.scale_nordic_adc_mv(pin_mv);
        self.update_battery_mv(mv, usb_powered);
        mv
    }

    /// Record a direct calibrated battery voltage in mV (e.g., internal `VDD`
    /// measurement or fuel gauge reading without external divider scaling).
    pub fn update_power_direct_mv(&self, battery_mv: u16, usb_powered: bool) -> u16 {
        self.update_battery_mv(battery_mv, usb_powered);
        battery_mv
    }

    /// Update `usb_powered` while preserving the last settled `battery_mv` (e.g. during
    /// post-load settling holdoff).
    pub fn update_usb_powered(&self, usb_powered: bool) {
        self.usb_powered.store(usb_powered, Ordering::Relaxed);
    }

    /// Seeds `policy` with the initial boot-time settled battery voltage (when already
    /// measured) and the current `heavy_load_seq` (`OD-185`).
    pub fn seed_battery_policy(&self, policy: &mut BatterySamplerPolicy) {
        let initial_mv = self.snapshot().battery_mv;
        if initial_mv > 0 {
            policy.seed_idle_sample(initial_mv, self.heavy_load_seq());
        }
    }

    /// Returns `true` when `policy` permits an idle-OCV ADC measurement at `now_ms`
    /// given this telemetry's live heavy-load flags and burst sequence (`OD-185`).
    pub fn can_sample_battery_now(&self, policy: &mut BatterySamplerPolicy, now_ms: u64) -> bool {
        policy.can_sample_now(now_ms, self.is_heavy_load_active(), self.heavy_load_seq())
    }

    /// Feeds a scaled battery reading (`scaled_mv`) into `policy`, updating `battery_mv`
    /// and `usb_powered` if the sample is accepted as idle-OCV, or preserving the last
    /// settled voltage while still refreshing `usb_powered` if rejected (`OD-185`).
    pub fn record_battery_sample(
        &self,
        policy: &mut BatterySamplerPolicy,
        scaled_mv: u16,
        now_ms: u64,
        usb_powered: bool,
    ) -> Option<u16> {
        let settled = policy.observe(
            scaled_mv,
            now_ms,
            self.is_heavy_load_active(),
            self.heavy_load_seq(),
        );
        if let Some(mv) = settled {
            self.update_power_direct_mv(mv, usb_powered);
        } else {
            self.update_usb_powered(usb_powered);
        }
        settled
    }

    fn update_battery_mv(&self, mv: u16, usb_powered: bool) {
        self.battery_mv.store(mv, Ordering::Relaxed);
        self.usb_powered.store(usb_powered, Ordering::Relaxed);
    }

    pub fn update_charging(&self, charging: bool) {
        self.charging.store(charging, Ordering::Relaxed);
    }

    pub fn update_temperature_half_c(&self, temp_half_c: i16) {
        self.temperature_half_c
            .store(temp_half_c, Ordering::Relaxed);
    }

    pub fn update_buttons(&self, button_mask: u8, pressed_edge: bool) {
        self.button_data.store(button_mask, Ordering::Relaxed);
        if pressed_edge {
            let next = self.loop_counter.load(Ordering::Relaxed).wrapping_add(1);
            self.loop_counter.store(next, Ordering::Relaxed);
        }
    }

    pub fn has_pwr_latch(&self) -> bool {
        let cfg = DevicePowerConfig {
            device_flags: self.device_flags.load(Ordering::Relaxed),
            ..Default::default()
        };
        cfg.has_pwr_latch()
    }

    pub fn input_inverted(&self, input_index: u8) -> bool {
        input_index < 8 && (self.input_invert.load(Ordering::Relaxed) & (1 << input_index)) != 0
    }

    pub fn snapshot(&self) -> BoardTelemetrySnapshot {
        BoardTelemetrySnapshot {
            battery_mv: self.battery_mv.load(Ordering::Relaxed),
            temperature_half_c: self.temperature_half_c.load(Ordering::Relaxed),
            usb_powered: self.usb_powered.load(Ordering::Relaxed),
            charging: self.charging.load(Ordering::Relaxed),
            button_data: self.button_data.load(Ordering::Relaxed),
            loop_counter: self.loop_counter.load(Ordering::Relaxed),
        }
    }

    /// Returns `true` when battery voltage is safe for flash writes / EPD refreshes
    /// under the active `PowerOption` chemistry and power mode (or when USB VBUS is active /
    /// voltage is unmeasured).
    pub fn is_safe_for_write(&self) -> bool {
        let snap = self.snapshot();
        is_battery_safe_for_write_for(
            snap.battery_mv,
            snap.usb_powered,
            self.capacity_estimator(),
            self.power_mode(),
        )
    }
}

/// Result of one [`BoardInputPoller::poll`] tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoardPollOutcome<const N: usize> {
    pub power_action: PowerButtonAction,
    pub ladder_edges: [Option<u8>; N],
    /// Raw bitmask of currently active inputs (bits 0..=6 = buttons, bit 7 = aux/USB).
    pub active_mask: u8,
    /// OpenDisplay packed MSD `button_data` byte (`id[2:0] | count[6:3] | state[7]`).
    pub msd_button_byte: u8,
    pub pressed_edge: bool,
    /// `true` when any button is active, pressed, or mid-debounce (candidate sample seen).
    /// Pass this to [`AdaptivePollCadence::next_interval_ms`] so slow-poll mode immediately
    /// drops to fast cadence on the first sample of a button press.
    pub pending_activity: bool,
    pub sample_power_now: bool,
}

/// Shared poller combining [`PowerLatchButton`], `N` [`AdcLadderDebouncer`] channels,
/// OpenDisplay MSD button event encoding, and periodic power-sampling cadence.
pub struct BoardInputPoller<const N: usize> {
    power_button: PowerLatchButton,
    ladders: [AdcLadderDebouncer; N],
    power_sample_every_ticks: u32,
    ticks: u32,
    prev_active_mask: u8,
    aux_initialized: bool,
    press_counts: [u8; 8],
    msd_button_byte: u8,
}

impl<const N: usize> BoardInputPoller<N> {
    pub const fn new(
        power_button: PowerLatchButton,
        ladders: [AdcLadderDebouncer; N],
        power_sample_every_ticks: u32,
    ) -> Self {
        Self {
            power_button,
            ladders,
            power_sample_every_ticks: if power_sample_every_ticks == 0 {
                1
            } else {
                power_sample_every_ticks
            },
            ticks: 0,
            prev_active_mask: 0,
            aux_initialized: false,
            press_counts: [0; 8],
            msd_button_byte: 0,
        }
    }

    pub fn poll(
        &mut self,
        pwr_pin_high: bool,
        pwr_inverted: bool,
        ladder_raws: [u16; N],
        aux_mask: u8,
        dt_ms: u32,
    ) -> BoardPollOutcome<N> {
        self.ticks = self.ticks.wrapping_add(1);
        let pwr_pressed = if pwr_inverted {
            !pwr_pin_high
        } else {
            pwr_pin_high
        };
        let power_action = self.power_button.poll(pwr_pressed, dt_ms);

        let mut active_mask = u8::from(self.power_button.is_pressed()) | (aux_mask & 0x80);
        if !self.aux_initialized {
            // Seed initial USB/aux state without emitting a spurious boot press edge.
            self.prev_active_mask = (self.prev_active_mask & 0x7F) | (aux_mask & 0x80);
            self.aux_initialized = true;
        }
        let mut ladder_edges = [None; N];
        let mut pending_activity = self.power_button.has_pending_activity() || pwr_pressed;

        for i in 0..N {
            ladder_edges[i] = self.ladders[i].update(ladder_raws[i]);
            if self.ladders[i].has_pending_activity() {
                pending_activity = true;
            }
            let active = self.ladders[i].active();
            if active != BUTTON_NONE && active < 8 {
                active_mask |= 1 << active;
            }
        }

        let mut pressed_edge = false;
        let rising = active_mask & !self.prev_active_mask;
        let falling = self.prev_active_mask & !active_mask;

        for id in 0..8u8 {
            let bit = 1u8 << id;
            if (rising & bit) != 0 {
                self.press_counts[id as usize] =
                    self.press_counts[id as usize].wrapping_add(1) & MSD_BUTTON_PRESS_COUNT_MASK;
                self.msd_button_byte =
                    encode_msd_button_byte(id, self.press_counts[id as usize], true);
                if id < 7 {
                    pressed_edge = true;
                }
            } else if (falling & bit) != 0 {
                self.msd_button_byte =
                    encode_msd_button_byte(id, self.press_counts[id as usize], false);
            }
        }
        self.prev_active_mask = active_mask;

        BoardPollOutcome {
            power_action,
            ladder_edges,
            active_mask,
            msd_button_byte: self.msd_button_byte,
            pressed_edge,
            pending_activity: pending_activity || pressed_edge || (active_mask & 0x7F) != 0,
            sample_power_now: self.ticks.is_multiple_of(self.power_sample_every_ticks),
        }
    }
}

/// Hardware-specific sleep/wake hooks for [`DormantPeripheral`].
///
/// Implement this zero-sized marker trait for any HAL peripheral whose `Drop`
/// performs low-power teardown (`Qspi`, `Spim`, `Saadc`, `Twim`, `Tsens`, etc.)
/// so long-lived / `'static` instances stay in `<1 uA` dormancy whenever no
/// operation is actively holding an [`ActivePeripheral`] guard.
pub trait PeripheralDormancy<P> {
    /// Set to `true` when `P`'s own `Drop` requires the peripheral to be awake
    /// (for example, `embassy_nrf::qspi::Qspi::drop` polls `STATUS.DPM` while
    /// `ENABLE == 1`).
    const WAKE_ON_DROP: bool = false;

    /// Place `inner` into its low-power dormant state (disable peripheral,
    /// disconnect `PSEL`/muxes, enter external flash DPM, apply silicon errata).
    fn enter_dormant(inner: &mut P);

    /// Wake `inner` from dormancy before an active operation begins.
    fn wake(inner: &mut P);
}

/// Allocation-free RAII wrapper that keeps a long-lived hardware peripheral
/// dormant whenever no [`ActivePeripheral`] guard is held.
///
/// [`DormantPeripheral::new`] immediately calls [`PeripheralDormancy::enter_dormant`]
/// so a peripheral cannot be forgotten awake at boot. Callers can only access
/// `&mut P` through [`DormantPeripheral::acquire`], whose returned
/// [`ActivePeripheral`] guard unconditionally restores dormancy on `Drop`
/// (including on early `?` returns and cancelled async futures).
///
/// ```compile_fail
/// use od_device::power::{ActivePeripheral, PeripheralDormancy};
///
/// struct Dummy;
/// struct Hooks;
/// impl PeripheralDormancy<Dummy> for Hooks {
///     fn enter_dormant(_: &mut Dummy) {}
///     fn wake(_: &mut Dummy) {}
/// }
///
/// fn forge<'a>(guard: ActivePeripheral<'a, Dummy, Hooks>) {
///     let _dup = guard.clone();
/// }
/// ```
///
/// ```
/// use od_device::power::{DormantPeripheral, PeripheralDormancy};
///
/// struct Dummy { awake: bool }
/// struct Hooks;
/// impl PeripheralDormancy<Dummy> for Hooks {
///     fn enter_dormant(d: &mut Dummy) { d.awake = false; }
///     fn wake(d: &mut Dummy) { d.awake = true; }
/// }
///
/// let mut p = DormantPeripheral::<Dummy, Hooks>::new(Dummy { awake: true });
/// assert!(p.is_dormant());
/// {
///     let mut active = p.acquire();
///     assert!(active.awake);
/// }
/// assert!(p.is_dormant());
/// assert!(!p.inner_ref().awake);
/// ```
pub struct DormantPeripheral<P, H: PeripheralDormancy<P>> {
    inner: P,
    dormant: bool,
    _hooks: core::marker::PhantomData<H>,
}

/// RAII wake guard returned by [`DormantPeripheral::acquire`].
///
/// Non-`Clone`, non-`Copy`, and `#[must_use]`: dropping this guard immediately
/// calls [`PeripheralDormancy::enter_dormant`].
#[must_use = "dropping ActivePeripheral immediately returns the peripheral to dormant state"]
pub struct ActivePeripheral<'a, P, H: PeripheralDormancy<P>> {
    owner: &'a mut DormantPeripheral<P, H>,
}

impl<P, H: PeripheralDormancy<P>> DormantPeripheral<P, H> {
    /// Wrap `inner` and immediately place it into its dormant state.
    pub fn new(mut inner: P) -> Self {
        H::enter_dormant(&mut inner);
        Self {
            inner,
            dormant: true,
            _hooks: core::marker::PhantomData,
        }
    }

    /// Returns `true` while the peripheral is in its dormant state.
    pub const fn is_dormant(&self) -> bool {
        self.dormant
    }

    /// Read-only access to the wrapped peripheral for metadata queries
    /// (such as flash `capacity()`) that do not touch powered hardware.
    pub const fn inner_ref(&self) -> &P {
        &self.inner
    }

    /// Wake the peripheral and return an RAII guard that restores dormancy on `Drop`.
    pub fn acquire(&mut self) -> ActivePeripheral<'_, P, H> {
        if self.dormant {
            H::wake(&mut self.inner);
            self.dormant = false;
        }
        ActivePeripheral { owner: self }
    }
}

impl<P, H: PeripheralDormancy<P>> Drop for DormantPeripheral<P, H> {
    fn drop(&mut self) {
        if H::WAKE_ON_DROP && self.dormant {
            H::wake(&mut self.inner);
            self.dormant = false;
        }
    }
}

impl<P, H: PeripheralDormancy<P>> core::ops::Deref for ActivePeripheral<'_, P, H> {
    type Target = P;

    fn deref(&self) -> &Self::Target {
        &self.owner.inner
    }
}

impl<P, H: PeripheralDormancy<P>> core::ops::DerefMut for ActivePeripheral<'_, P, H> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.owner.inner
    }
}

impl<P, H: PeripheralDormancy<P>> Drop for ActivePeripheral<'_, P, H> {
    fn drop(&mut self) {
        if !self.owner.dormant {
            H::enter_dormant(&mut self.owner.inner);
            self.owner.dormant = true;
        }
    }
}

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

/// Sleep depth inhibited by a [`SleepGuard`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SleepLevel {
    /// Inhibits both light/modem sleep and deep sleep (e.g. active SPI DMA or flash writes).
    Light,
    /// Inhibits deep sleep while allowing light/modem sleep (e.g. BLE connected, EPD `BUSY`, USB).
    Deep,
}

#[derive(Clone, Copy, Debug, Default)]
struct Counts {
    no_light: u16,
    no_deep: u16,
}

/// Cooperative, zero-allocation RAII sleep inhibitor for single-executor embedded runtimes.
pub struct SleepLock {
    counts: Cell<Counts>,
    deep_waker: RefCell<Option<Waker>>,
}

impl Default for SleepLock {
    fn default() -> Self {
        Self::new()
    }
}

impl SleepLock {
    pub const fn new() -> Self {
        Self {
            counts: Cell::new(Counts {
                no_light: 0,
                no_deep: 0,
            }),
            deep_waker: RefCell::new(None),
        }
    }

    /// Inhibit deep sleep while still allowing CPU WFI / light / modem sleep.
    pub fn acquire_no_deep_sleep(&self) -> SleepGuard<'_> {
        let mut c = self.counts.get();
        c.no_deep = c.no_deep.saturating_add(1);
        self.counts.set(c);
        SleepGuard {
            lock: self,
            level: SleepLevel::Deep,
        }
    }

    /// Inhibit both light sleep and deep sleep.
    pub fn acquire_no_light_sleep(&self) -> SleepGuard<'_> {
        let mut c = self.counts.get();
        c.no_light = c.no_light.saturating_add(1);
        self.counts.set(c);
        SleepGuard {
            lock: self,
            level: SleepLevel::Light,
        }
    }

    /// Returns `true` when no [`SleepLevel::Light`] guard is held.
    pub fn can_light_sleep(&self) -> bool {
        self.counts.get().no_light == 0
    }

    /// Returns `true` when neither [`SleepLevel::Light`] nor [`SleepLevel::Deep`] is held.
    pub fn can_deep_sleep(&self) -> bool {
        let c = self.counts.get();
        c.no_light == 0 && c.no_deep == 0
    }

    /// Zero-polling async wait until [`Self::can_deep_sleep`] becomes `true`.
    pub async fn wait_can_deep_sleep(&self) {
        poll_fn(|cx| {
            if self.can_deep_sleep() {
                Poll::Ready(())
            } else {
                *self.deep_waker.borrow_mut() = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await;
    }

    fn release(&self, level: SleepLevel) {
        let mut c = self.counts.get();
        match level {
            SleepLevel::Light => c.no_light = c.no_light.saturating_sub(1),
            SleepLevel::Deep => c.no_deep = c.no_deep.saturating_sub(1),
        }
        self.counts.set(c);
        if c.no_light == 0 && c.no_deep == 0 {
            if let Some(w) = self.deep_waker.borrow_mut().take() {
                w.wake();
            }
        }
    }
}

/// RAII guard that releases a [`SleepLock`] hold on drop.
pub struct SleepGuard<'a> {
    lock: &'a SleepLock,
    level: SleepLevel,
}

impl Drop for SleepGuard<'_> {
    fn drop(&mut self) {
        self.lock.release(self.level);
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

/// Input-pull configuration arm for the OD-139 GPIO7 (MISO) / GPIO6 (BUSY)
/// single-image leakage schedule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum LeakageArm {
    /// GPIO7 no pull, GPIO6 no pull.
    Control = 0,
    /// GPIO7 weak pull-up, GPIO6 no pull.
    MisoPullUp = 1,
    /// GPIO7 no pull, GPIO6 weak pull-down.
    BusyPullDown = 2,
    /// GPIO7 weak pull-up, GPIO6 weak pull-down.
    Both = 3,
}

impl LeakageArm {
    pub const fn miso_pull_up(self) -> bool {
        matches!(self, Self::MisoPullUp | Self::Both)
    }

    pub const fn busy_pull_down(self) -> bool {
        matches!(self, Self::BusyPullDown | Self::Both)
    }
}

/// Timed input-pull schedule for single-image leakage screening without OTA/reboot
/// discontinuities. Starts with two identical controls to measure repeatability,
/// then flanks each pull arm with adjacent controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeakageSchedule {
    step_secs: u64,
    applied_step: Option<u8>,
    transition_uptime_s: u64,
}

impl LeakageSchedule {
    /// 5 hours per arm (`18,000 s`), leaving 60 min of allowance above `leakage.sql`'s
    /// 240-minute (4-hour) minimum for the initial 10-minute boot skip and delayed transitions.
    pub const DEFAULT_STEP_SECS: u64 = 5 * 3600;

    /// Arm order: two controls for repeatability, then MISO, BUSY, and Both each
    /// flanked by adjacent controls (8 steps = 40 h full cycle).
    pub const SEQUENCE: [LeakageArm; 8] = [
        LeakageArm::Control,
        LeakageArm::Control,
        LeakageArm::MisoPullUp,
        LeakageArm::Control,
        LeakageArm::BusyPullDown,
        LeakageArm::Control,
        LeakageArm::Both,
        LeakageArm::Control,
    ];

    pub const fn new(step_secs: u64) -> Self {
        Self {
            step_secs: if step_secs == 0 { 1 } else { step_secs },
            applied_step: None,
            transition_uptime_s: 0,
        }
    }

    /// Check whether a new arm should be applied at `uptime_s`. Only transitions
    /// when `idle` is `true` so SPI and panel pins are never modified mid-transfer.
    /// Measures `step_secs` from the actual previous transition time so a delayed
    /// transition never shortens the following arm.
    pub fn maybe_advance(&mut self, uptime_s: u64, idle: bool) -> Option<(u8, LeakageArm)> {
        if !idle {
            return None;
        }
        let next_step = match self.applied_step {
            None => 0u8,
            Some(cur) => {
                if uptime_s.saturating_sub(self.transition_uptime_s) < self.step_secs {
                    return None;
                }
                cur.wrapping_add(1)
            }
        };
        self.applied_step = Some(next_step);
        self.transition_uptime_s = uptime_s;
        Some((
            next_step,
            Self::SEQUENCE[usize::from(next_step) % Self::SEQUENCE.len()],
        ))
    }

    pub const fn current_step(&self) -> u8 {
        match self.applied_step {
            Some(s) => s,
            None => 0,
        }
    }

    pub const fn current_arm(&self) -> LeakageArm {
        match self.applied_step {
            Some(s) => Self::SEQUENCE[(s as usize) % Self::SEQUENCE.len()],
            None => LeakageArm::Control,
        }
    }

    pub const fn transition_uptime_s(&self) -> u64 {
        self.transition_uptime_s
    }
}

/// Cross-chip idle-power peripheral leak bitmask (`OD-192`).
///
/// Each bit flags a peripheral class left powered, clocked, or configured in a
/// high-current mode after startup `power_off_idle()` or during idle diagnostics.
/// Probing is one-shot (register read only, 0 µA ongoing cost).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdleLeakFlags(u16);

impl IdleLeakFlags {
    /// External QSPI / SPI NOR flash controller left enabled or out of Deep Power-Down.
    pub const EXT_FLASH: Self = Self(1 << 0);
    /// E-paper SPI controller left enabled or pin-muxed while panel is idle.
    pub const EPD_SPI: Self = Self(1 << 1);
    /// SAR / incremental ADC left enabled while idle.
    pub const ADC: Self = Self(1 << 2);
    /// Internal temperature sensor left powered on continuously.
    pub const TEMP_SENSOR: Self = Self(1 << 3);
    /// High-frequency crystal / PLL clock left active off USB.
    pub const HF_CLOCK: Self = Self(1 << 4);
    /// High-accuracy clocked GPIO event channel (e.g. nRF `GPIOTE.Event`) left armed.
    pub const GPIO_HIGH_ACC: Self = Self(1 << 5);
    /// Auxiliary serial/I2C bus (`UARTE`/`TWIM`/`I2C`) left enabled while idle.
    pub const AUX_BUS: Self = Self(1 << 6);
    /// USB controller left enabled while VBUS is absent.
    pub const USB_OFF_VBUS: Self = Self(1 << 7);
    /// On-chip DC/DC buck regulator disabled (falling back to LDO).
    pub const DCDC_OFF: Self = Self(1 << 8);

    /// Empty (clean) leak mask.
    #[inline]
    pub const fn empty() -> Self {
        Self(0)
    }

    /// Constructs flags from a raw `u16` bitmask.
    #[inline]
    pub const fn from_bits(bits: u16) -> Self {
        Self(bits)
    }

    /// Returns the raw `u16` bitmask.
    #[inline]
    pub const fn bits(self) -> u16 {
        self.0
    }

    /// Returns `true` when zero leaks are flagged.
    #[inline]
    pub const fn is_clean(self) -> bool {
        self.0 == 0
    }

    /// Returns `true` when all bits in `other` are set.
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Sets all bits in `other`.
    #[inline]
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    /// Conditionally sets `flag` when `active` is `true`.
    #[inline]
    pub fn set(&mut self, flag: Self, active: bool) {
        if active {
            self.0 |= flag.0;
        }
    }
}

impl core::ops::BitOr for IdleLeakFlags {
    type Output = Self;

    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl core::ops::BitOrAssign for IdleLeakFlags {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl core::fmt::Display for IdleLeakFlags {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.is_clean() {
            return f.write_str("clean");
        }
        const NAMES: [(IdleLeakFlags, &str); 9] = [
            (IdleLeakFlags::EXT_FLASH, "EXT_FLASH"),
            (IdleLeakFlags::EPD_SPI, "EPD_SPI"),
            (IdleLeakFlags::ADC, "ADC"),
            (IdleLeakFlags::TEMP_SENSOR, "TEMP_SENSOR"),
            (IdleLeakFlags::HF_CLOCK, "HF_CLOCK"),
            (IdleLeakFlags::GPIO_HIGH_ACC, "GPIO_HIGH_ACC"),
            (IdleLeakFlags::AUX_BUS, "AUX_BUS"),
            (IdleLeakFlags::USB_OFF_VBUS, "USB_OFF_VBUS"),
            (IdleLeakFlags::DCDC_OFF, "DCDC_OFF"),
        ];
        let mut first = true;
        for (flag, name) in NAMES {
            if self.contains(flag) {
                if !first {
                    f.write_str(",")?;
                }
                f.write_str(name)?;
                first = false;
            }
        }
        Ok(())
    }
}

/// Portable one-shot idle-power peripheral audit snapshot (`OD-192`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdleAuditReport {
    /// Standardized cross-chip leak bits.
    pub leaks: IdleLeakFlags,
    /// Platform-specific raw register detail mask (e.g., per-instance SPIM/GPIOTE bits).
    pub raw_detail: u32,
}

impl IdleAuditReport {
    /// Returns `true` when zero idle power leaks were detected.
    #[inline]
    pub const fn is_clean(&self) -> bool {
        self.leaks.is_clean()
    }
}

impl core::fmt::Display for IdleAuditReport {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.is_clean() {
            write!(f, "idle_audit: clean (raw={:#x})", self.raw_detail)
        } else {
            write!(
                f,
                "idle_audit: LEAKS=[{}] (bits={:#06x} raw={:#x})",
                self.leaks,
                self.leaks.bits(),
                self.raw_detail
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn en04_battery_calibration_controls_write_guard() {
        let board = BoardTelemetry::new();
        board.apply_config(&DevicePowerConfig {
            voltage_scaling_factor: 706,
            ..Default::default()
        });
        assert_eq!(board.update_power_from_nordic_adc_mv(1800, false), 3614);
        assert!(board.is_safe_for_write());
        assert_eq!(board.update_power_from_nordic_adc_mv(1600, false), 3212);
        assert!(!board.is_safe_for_write());
        board.update_power_from_nordic_adc_mv(1600, true);
        assert!(board.is_safe_for_write());
    }

    #[test]
    fn idle_audit_report_and_flags_format_clean_and_leaks() {
        extern crate std;

        let clean = IdleAuditReport::default();
        assert!(clean.is_clean());
        assert_eq!(std::format!("{}", clean.leaks), "clean");
        assert_eq!(std::format!("{clean}"), "idle_audit: clean (raw=0x0)");

        let mut flags = IdleLeakFlags::empty();
        flags.set(IdleLeakFlags::EXT_FLASH, true);
        flags.set(IdleLeakFlags::ADC, false);
        flags |= IdleLeakFlags::EPD_SPI | IdleLeakFlags::DCDC_OFF;
        assert!(!flags.is_clean());
        assert!(flags.contains(IdleLeakFlags::EXT_FLASH));
        assert!(flags.contains(IdleLeakFlags::EPD_SPI));
        assert!(!flags.contains(IdleLeakFlags::ADC));

        let report = IdleAuditReport {
            leaks: flags,
            raw_detail: 0x0104,
        };
        assert!(!report.is_clean());
        assert_eq!(
            std::format!("{report}"),
            "idle_audit: LEAKS=[EXT_FLASH,EPD_SPI,DCDC_OFF] (bits=0x0103 raw=0x104)"
        );
    }

    #[test]
    fn nested_guards_control_light_and_deep_sleep() {
        let lock = SleepLock::new();
        assert!(lock.can_light_sleep());
        assert!(lock.can_deep_sleep());

        let g_deep = lock.acquire_no_deep_sleep();
        assert!(lock.can_light_sleep());
        assert!(!lock.can_deep_sleep());

        {
            let _g_light = lock.acquire_no_light_sleep();
            assert!(!lock.can_light_sleep());
            assert!(!lock.can_deep_sleep());
        }

        // Light lock dropped; deep lock still held.
        assert!(lock.can_light_sleep());
        assert!(!lock.can_deep_sleep());

        drop(g_deep);
        assert!(lock.can_light_sleep());
        assert!(lock.can_deep_sleep());
    }

    #[test]
    fn battery_write_guard_checks_usb_and_chemistry_thresholds() {
        assert!(is_battery_safe_for_write(0, false));
        assert!(is_battery_safe_for_write(2900, true));
        assert!(!is_battery_safe_for_write(3200, false));
        assert!(!is_battery_safe_for_write(3349, false));
        assert!(is_battery_safe_for_write(3350, false));
        assert!(is_battery_safe_for_write(4150, false));

        // Per-chemistry thresholds: healthy LithiumPrimary (2900 mV) and Lifepo4 (3150 mV)
        // are allowed, low LiIon (3200 mV) is blocked, and PowerMode::Usb is always allowed.
        assert!(is_battery_safe_for_write_for(
            2900,
            false,
            CapacityEstimator::LithiumPrimary,
            PowerMode::Battery
        ));
        assert!(!is_battery_safe_for_write_for(
            2619,
            false,
            CapacityEstimator::LithiumPrimary,
            PowerMode::Battery
        ));
        assert!(is_battery_safe_for_write_for(
            3150,
            false,
            CapacityEstimator::Lifepo4,
            PowerMode::Battery
        ));
        assert!(!is_battery_safe_for_write_for(
            2749,
            false,
            CapacityEstimator::Lifepo4,
            PowerMode::Battery
        ));
        assert!(!is_battery_safe_for_write_for(
            3200,
            false,
            CapacityEstimator::LiIon,
            PowerMode::Battery
        ));
        assert!(is_battery_safe_for_write_for(
            2400,
            false,
            CapacityEstimator::LiIon,
            PowerMode::Usb
        ));

        // BoardTelemetry honors PowerOption chemistry & power_mode from apply_config.
        let tel = BoardTelemetry::new();
        let cfg = DevicePowerConfig {
            capacity_estimator: CapacityEstimator::LithiumPrimary as u8,
            power_mode: PowerMode::Battery as u8,
            ..Default::default()
        };
        tel.apply_config(&cfg);
        tel.update_power_direct_mv(2900, false);
        assert!(tel.is_safe_for_write());
        tel.update_power_direct_mv(2600, false);
        assert!(!tel.is_safe_for_write());
        // Active USB VBUS overrides battery cutoff.
        tel.update_power_direct_mv(2600, true);
        assert!(tel.is_safe_for_write());
    }

    #[test]
    fn battery_sampler_policy_suppresses_load_sag_and_smooths_noise() {
        let mut policy = BatterySamplerPolicy::new(5_000);
        assert_eq!(policy.seed_idle_sample(3800, 0), 3800);

        // During an active EPD refresh / TX burst, sagged reading (3100 mV) is rejected.
        assert!(!policy.can_sample_now(1_000, true, 0));
        assert_eq!(policy.observe(3100, 1_000, true, 0), Some(3800));

        // Immediately after load ends at t=2_000 ms, holdoff lasts until t=7_000 ms.
        assert!(!policy.can_sample_now(2_000, false, 1));
        assert_eq!(policy.observe(3200, 2_500, false, 1), Some(3800));
        assert_eq!(policy.observe(3250, 6_999, false, 1), Some(3800));

        // At t=7_000 ms holdoff expires; fresh idle-OCV sample is accepted.
        assert!(policy.can_sample_now(7_000, false, 1));
        assert_eq!(policy.observe(3796, 7_000, false, 1), Some(3800));

        // Single-sample ADC spike (3000 mV) is rejected by the 3-point median filter
        // (window [3800, 3796, 3000] -> median 3796, EMA moves 1 mV to 3799 instead of plunging).
        assert_eq!(policy.observe(3000, 12_000, false, 1), Some(3799));

        // Steady gradual discharge (3760 mV) converges smoothly via 1/4 EMA without jitter.
        let s1 = policy.observe(3760, 17_000, false, 1).unwrap();
        let s2 = policy.observe(3760, 22_000, false, 1).unwrap();
        let s3 = policy.observe(3760, 27_000, false, 1).unwrap();
        assert!((3760..3800).contains(&s1));
        assert!(s2 <= s1 && s2 >= 3760);
        assert!(s3 <= s2 && s3 >= 3760);

        // A load that begins and ends between two ticks (load_seq 1 -> 2) still arms holdoff.
        assert!(!policy.can_sample_now(30_000, false, 2));
        assert_eq!(policy.observe(3150, 34_999, false, 2), Some(s3));
        assert!(policy.can_sample_now(35_000, false, 2));
    }

    #[test]
    fn power_latch_button_gates_boot_hold_and_fires_short_and_long() {
        let mut btn = PowerLatchButton::default();
        // Held across boot: must not arm or fire until released.
        for _ in 0..80 {
            assert_eq!(btn.poll(true, 50), PowerButtonAction::None);
            assert!(!btn.is_pressed());
        }
        assert_eq!(btn.poll(false, 50), PowerButtonAction::None);

        // Bounce < 50 ms ignored.
        assert_eq!(btn.poll(true, 25), PowerButtonAction::None);
        assert_eq!(btn.poll(false, 25), PowerButtonAction::None);

        // Short press (100 ms) -> ShortPress on release.
        assert_eq!(btn.poll(true, 50), PowerButtonAction::None);
        assert!(btn.is_pressed());
        assert_eq!(btn.poll(true, 50), PowerButtonAction::None);
        assert_eq!(btn.poll(false, 50), PowerButtonAction::ShortPress);
        assert!(!btn.is_pressed());

        // Long press (>= 3000 ms) -> LongPressShutdown once, no ShortPress on release.
        for _ in 0..59 {
            assert_eq!(btn.poll(true, 50), PowerButtonAction::None);
        }
        assert_eq!(btn.poll(true, 50), PowerButtonAction::LongPressShutdown);
        assert_eq!(btn.poll(true, 50), PowerButtonAction::None);
        assert_eq!(btn.poll(false, 50), PowerButtonAction::None);
    }

    #[test]
    fn adc_ladder_debouncer_filters_glitches_and_applies_hysteresis() {
        static BANDS: [AdcLadderBand; 2] = [
            AdcLadderBand {
                min_raw: 0,
                max_raw: 400,
                button_id: 1,
            },
            AdcLadderBand {
                min_raw: 1000,
                max_raw: 1900,
                button_id: 2,
            },
        ];
        let mut deb = AdcLadderDebouncer::new(&BANDS, 100, 2);

        // Single-sample glitch ignored.
        assert_eq!(deb.update(1450), None);
        assert_eq!(deb.active(), BUTTON_NONE);
        assert_eq!(deb.update(4095), None);

        // Two consecutive samples trigger rising edge.
        assert_eq!(deb.update(1450), None);
        assert_eq!(deb.update(1480), Some(2));
        assert_eq!(deb.active(), 2);

        // Hysteresis keeps button 2 active at 950 (below min_raw 1000, within 100).
        assert_eq!(deb.update(950), None);
        assert_eq!(deb.update(950), None);
        assert_eq!(deb.active(), 2);

        // Two idle samples release.
        assert_eq!(deb.update(4095), None);
        assert_eq!(deb.update(4095), None);
        assert_eq!(deb.active(), BUTTON_NONE);
    }

    #[test]
    fn board_telemetry_and_poller_work_for_digital_and_ladder_boards() {
        let tel = BoardTelemetry::new();
        let cfg = DevicePowerConfig {
            voltage_scaling_factor: 2000,
            device_flags: od_proto::generated::wire_constants::OD_DEVICE_FLAG_PWR_LATCH as u8,
            input_invert: 0x01,
            ..Default::default()
        };
        tel.apply_config(&cfg);
        assert!(tel.has_pwr_latch());
        assert!(tel.input_inverted(0));
        assert!(!tel.input_inverted(1));
        assert_eq!(tel.update_power_from_adc_mv(2100, true), 4200);
        tel.update_temperature_half_c(53);

        static B1: [AdcLadderBand; 1] = [AdcLadderBand {
            min_raw: 0,
            max_raw: 400,
            button_id: 1,
        }];
        static B2: [AdcLadderBand; 1] = [AdcLadderBand {
            min_raw: 1700,
            max_raw: 2650,
            button_id: 6,
        }];
        let mut poller = BoardInputPoller::new(
            PowerLatchButton::default(),
            [
                AdcLadderDebouncer::new(&B1, 100, 2),
                AdcLadderDebouncer::new(&B2, 100, 2),
            ],
            2,
        );

        // Tick 1: release power button (high when inverted), ladder 1 in band (1st sample).
        // Steady USB aux_mask=0x80 at boot must not emit a spurious button_8 press edge.
        let o1 = poller.poll(true, true, [100, 4095], 0x80, 50);
        assert!(!o1.sample_power_now);
        assert!(!o1.pressed_edge);
        assert_eq!(o1.active_mask, 0x80);
        assert_eq!(o1.msd_button_byte, 0x00);
        assert_eq!(o1.ladder_edges, [None, None]);

        // Tick 2: ladder 1 confirms (2nd sample), sample_power_now fires.
        // Expected OpenDisplay MSD byte: button_id=1, press_count=1, pressed=true -> 0x89.
        let o2 = poller.poll(true, true, [100, 4095], 0x80, 50);
        assert!(o2.sample_power_now);
        assert_eq!(o2.ladder_edges, [Some(1), None]);
        assert!(o2.pressed_edge);
        assert_eq!(o2.active_mask, 0x80 | (1 << 1));
        assert_eq!(o2.msd_button_byte, encode_msd_button_byte(1, 1, true));
        tel.update_buttons(o2.msd_button_byte, o2.pressed_edge);

        let snap = tel.snapshot();
        assert_eq!(snap.battery_mv, 4200);
        assert_eq!(snap.temperature_half_c, 53);
        assert!(snap.usb_powered);
        assert_eq!(snap.button_data, encode_msd_button_byte(1, 1, true));
        assert_eq!(snap.loop_counter, 1);

        // Release ladder 1 -> pressed=false, press_count stays 1 -> 0x09.
        let _ = poller.poll(true, true, [4095, 4095], 0x80, 50);
        let rel = poller.poll(true, true, [4095, 4095], 0x80, 50);
        assert!(!rel.pressed_edge);
        assert_eq!(rel.msd_button_byte, encode_msd_button_byte(1, 1, false));

        // Ladder 2 button 6 -> button_id=6, press_count=1, pressed=true -> 0x8E.
        let _ = poller.poll(true, true, [4095, 2200], 0x80, 50);
        let o6 = poller.poll(true, true, [4095, 2200], 0x80, 50);
        assert_eq!(o6.ladder_edges, [None, Some(6)]);
        assert_eq!(o6.msd_button_byte, encode_msd_button_byte(6, 1, true));

        // Digital-only board (N = 0) compiles and polls cleanly.
        let mut digital_only: BoardInputPoller<0> =
            BoardInputPoller::new(PowerLatchButton::default(), [], 1);
        let od = digital_only.poll(true, true, [], 0, 50);
        assert!(od.sample_power_now);
        assert_eq!(od.msd_button_byte, 0x00);

        // Power button press & release emits button_id=0 press_start then press_end.
        let press = digital_only.poll(false, true, [], 0, 50);
        assert!(press.pressed_edge);
        assert_eq!(press.msd_button_byte, encode_msd_button_byte(0, 1, true));
        let tap = digital_only.poll(true, true, [], 0, 50);
        assert_eq!(tap.power_action, PowerButtonAction::ShortPress);
        assert_eq!(tap.msd_button_byte, encode_msd_button_byte(0, 1, false));

        // Aux/USB plug/unplug emits button_id=7 (button_8) press and release.
        let usb_in = digital_only.poll(true, true, [], 0x80, 50);
        assert_eq!(usb_in.msd_button_byte, encode_msd_button_byte(7, 1, true));
        let usb_out = digital_only.poll(true, true, [], 0x00, 50);
        assert_eq!(usb_out.msd_button_byte, encode_msd_button_byte(7, 1, false));
    }

    #[test]
    fn idle_sleep_tracker_enforces_timeout_min_wake_and_stay_awake() {
        let mut tracker = IdleSleepTracker::new();
        // Disabled when sleep_timeout_ms == 0 or deep_sleep_time_seconds == 0.
        assert!(!tracker.tick(10_000, false, 0, 60, 0));
        assert!(!tracker.tick(10_000, false, 4_000, 0, 0));

        let mut tracker = IdleSleepTracker::new();
        // Gated by min_wake_time_seconds even after idle timeout is met.
        assert!(!tracker.tick(5_000, false, 4_000, 60, 10));
        // Activity resets idle_ms, so uptime >= min_wake_ms still waits for a fresh idle window.
        assert!(!tracker.tick(6_000, true, 4_000, 60, 10));
        assert!(!tracker.tick(3_000, false, 4_000, 60, 10));
        assert!(tracker.tick(1_000, false, 4_000, 60, 10));
    }

    #[test]
    fn adaptive_poll_cadence_and_telemetry_write_guard() {
        let mut cadence = AdaptivePollCadence::new(50, 250, 200);
        assert_eq!(cadence.next_interval_ms(false, 100), 50);
        assert_eq!(cadence.next_interval_ms(false, 100), 250);
        assert_eq!(cadence.next_interval_ms(true, 250), 50);
        assert_eq!(cadence.next_interval_ms(false, 50), 50);

        let tel = BoardTelemetry::new();
        assert!(tel.is_safe_for_write()); // unmeasured (0 mV)
        tel.apply_config(&DevicePowerConfig {
            voltage_scaling_factor: 1000,
            ..Default::default()
        });
        tel.update_power_from_adc_mv(3100, false);
        assert!(!tel.is_safe_for_write());
        tel.update_power_from_adc_mv(3100, true);
        assert!(tel.is_safe_for_write());
    }

    #[test]
    fn boot_armed_power_button_and_pending_debounce_boost_catch_first_press() {
        static BANDS: [AdcLadderBand; 1] = [AdcLadderBand {
            min_raw: 0,
            max_raw: 400,
            button_id: 1,
        }];

        // Power button already released at boot fires ShortPress on its very first press
        // without requiring a dummy idle poll first.
        let mut armed = PowerLatchButton::with_initial_pressed(50, 3000, false);
        assert_eq!(armed.poll(true, 25), PowerButtonAction::None);
        assert!(armed.has_pending_activity());
        assert_eq!(armed.poll(true, 25), PowerButtonAction::None);
        assert!(armed.is_pressed());
        assert_eq!(armed.poll(false, 25), PowerButtonAction::ShortPress);

        // Power button held at boot is still gated until released once.
        let mut held_at_boot = PowerLatchButton::with_initial_pressed(50, 3000, true);
        assert_eq!(held_at_boot.poll(true, 3500), PowerButtonAction::None);
        assert!(!held_at_boot.is_pressed());
        assert_eq!(held_at_boot.poll(false, 25), PowerButtonAction::None);
        assert_eq!(held_at_boot.poll(true, 50), PowerButtonAction::None);
        assert_eq!(held_at_boot.poll(false, 25), PowerButtonAction::ShortPress);

        // First candidate sample on a ladder button sets pending_activity immediately so
        // AdaptivePollCadence drops from slow poll (100 ms) back to fast poll (25 ms)
        // before debounce completes.
        let mut poller = BoardInputPoller::new(
            PowerLatchButton::with_initial_pressed(50, 3000, false),
            [AdcLadderDebouncer::new(&BANDS, 100, 2)],
            20,
        );
        let mut cadence = AdaptivePollCadence::new(25, 100, 100);
        // Relax to slow poll.
        assert_eq!(cadence.next_interval_ms(false, 100), 100);

        // Sample 1 of ladder press: not debounced yet, but pending_activity must be true.
        let o1 = poller.poll(true, true, [100], 0, 100);
        assert_eq!(o1.ladder_edges, [None]);
        assert_eq!(o1.active_mask & 0x7F, 0);
        assert!(o1.pending_activity);
        assert_eq!(cadence.next_interval_ms(o1.pending_activity, 100), 25);

        // Sample 2 arrives 25 ms later and confirms the press.
        let o2 = poller.poll(true, true, [100], 0, 25);
        assert_eq!(o2.ladder_edges, [Some(1)]);
        assert!(o2.pressed_edge);
        assert!(o2.pending_activity);
    }

    #[test]
    fn sleep_pin_plan_computes_wake_and_retained_mask() {
        use od_proto::generated::wire_constants as wire;

        let cfg = DevicePowerConfig {
            device_flags: (wire::OD_DEVICE_FLAG_PWR_PIN | wire::OD_DEVICE_FLAG_PWR_LATCH) as u8,
            pwr_pin: 43,
            pwr_pin_2: 13,
            pwr_pin_3: 3,
            sleep_hold_pins: [5, 12, 0, 0, 0, 0, 0, 0],
            sleep_hold_high: 0b01,
            input_pins: [4, 28, 255, 255, 255, 255, 255, 255],
            input_is_used: 0b11,
            input_invert: 0b11,
            input_pullups: 0b11,
            ..Default::default()
        };
        let plan = SleepPinPlan::from_config(&cfg, &[28], 47, false);
        assert!(plan.can_enter_deep_sleep());
        assert_eq!(plan.wake_input_count, 1); // pin 28 reserved -> skipped
        assert_eq!(plan.sleep_hold_count, 2);

        let mask = plan.retained_pin_mask(&[25]);
        for expected in [43u8, 13, 3, 5, 12, 4, 25] {
            assert_ne!(
                mask & (1u64 << expected),
                0,
                "pin {expected} must be retained"
            );
        }
        assert_eq!(
            mask & (1u64 << 28),
            0,
            "reserved unused wake pin 28 should not be retained"
        );

        // No wake inputs, no analog wake, no power latch -> cannot enter deep sleep.
        let no_wake = SleepPinPlan::from_config(&DevicePowerConfig::default(), &[], 47, false);
        assert!(!no_wake.can_enter_deep_sleep());

        // Analog wake alone allows deep sleep.
        let analog_wake = SleepPinPlan::from_config(&DevicePowerConfig::default(), &[], 47, true);
        assert!(analog_wake.can_enter_deep_sleep());

        // Direct VDD battery update sets mV without divider scaling.
        let board = BoardTelemetry::new();
        board.apply_config(&DevicePowerConfig {
            voltage_scaling_factor: 706,
            ..Default::default()
        });
        assert_eq!(board.update_power_direct_mv(3360, false), 3360);
        assert!(board.is_safe_for_write());
        assert_eq!(board.update_power_direct_mv(3150, false), 3150);
        assert!(!board.is_safe_for_write());
    }

    #[test]
    fn leakage_schedule_rotates_arms_only_when_idle() {
        let mut sched = LeakageSchedule::new(LeakageSchedule::DEFAULT_STEP_SECS);
        // Never transitions while busy.
        assert_eq!(sched.maybe_advance(0, false), None);
        // First idle tick applies step 0 (Control) at t = 10 s.
        assert_eq!(
            sched.maybe_advance(10, true),
            Some((0, LeakageArm::Control))
        );
        assert_eq!(sched.transition_uptime_s(), 10);
        // Same step does not re-fire before full step_secs elapses from t = 10 s.
        let step = LeakageSchedule::DEFAULT_STEP_SECS;
        assert_eq!(sched.maybe_advance(10 + step - 1, true), None);

        // Crossing into step 1 while busy defers transition until idle, and the
        // following arm gets a full step_secs from the delayed transition time.
        assert_eq!(sched.maybe_advance(10 + step, false), None);
        assert_eq!(sched.current_step(), 0);
        let delayed_t1 = 10 + step + 45;
        assert_eq!(
            sched.maybe_advance(delayed_t1, true),
            Some((1, LeakageArm::Control))
        );
        assert_eq!(sched.transition_uptime_s(), delayed_t1);
        assert_eq!(sched.maybe_advance(delayed_t1 + step - 1, true), None);

        // Step through remaining arms and verify monotonic step index across cycle wrap.
        let expected = [
            (2u8, LeakageArm::MisoPullUp, true, false),
            (3, LeakageArm::Control, false, false),
            (4, LeakageArm::BusyPullDown, false, true),
            (5, LeakageArm::Control, false, false),
            (6, LeakageArm::Both, true, true),
            (7, LeakageArm::Control, false, false),
            (8, LeakageArm::Control, false, false),
        ];
        let mut cur_t = delayed_t1;
        for (exp_step, exp_arm, miso_pu, busy_pd) in expected {
            cur_t += step;
            assert_eq!(sched.maybe_advance(cur_t, true), Some((exp_step, exp_arm)));
            assert_eq!(sched.current_step(), exp_step);
            assert_eq!(sched.current_arm(), exp_arm);
            assert_eq!(exp_arm.miso_pull_up(), miso_pu);
            assert_eq!(exp_arm.busy_pull_down(), busy_pd);
        }
    }

    #[test]
    fn od185_board_telemetry_battery_policy_helpers_holdoff_during_epd_and_ip_load() {
        let tel = BoardTelemetry::new();
        tel.update_power_direct_mv(4000, false);

        let mut policy = BatterySamplerPolicy::new(5_000);
        tel.seed_battery_policy(&mut policy);

        // Idle initially -> sampling allowed.
        assert!(tel.can_sample_battery_now(&mut policy, 1_000));

        // EPD refresh active -> sampling blocked; sagged reading is ignored and last settled mV
        // is preserved while `usb_powered` still updates.
        tel.set_epd_refresh_active(true);
        assert!(!tel.can_sample_battery_now(&mut policy, 2_000));
        assert_eq!(
            tel.record_battery_sample(&mut policy, 3500, 2_000, true),
            Some(4000)
        );
        assert_eq!(tel.snapshot().battery_mv, 4000);
        assert!(tel.snapshot().usb_powered);

        // EPD refresh ends -> post-load settling holdoff blocks sampling for 5_000 ms.
        tel.set_epd_refresh_active(false);
        assert!(!tel.can_sample_battery_now(&mut policy, 2_500));
        assert!(!tel.can_sample_battery_now(&mut policy, 7_499));
        assert!(tel.can_sample_battery_now(&mut policy, 7_500));

        // IP transfer active -> also blocks sampling and triggers holdoff on end.
        tel.set_ip_transfer_active(true);
        assert!(!tel.can_sample_battery_now(&mut policy, 8_000));
        tel.set_ip_transfer_active(false);
        assert!(!tel.can_sample_battery_now(&mut policy, 10_000));
        assert!(tel.can_sample_battery_now(&mut policy, 15_000));

        let settled = tel.record_battery_sample(&mut policy, 3960, 15_000, false);
        assert!(settled.is_some());
        assert_eq!(tel.snapshot().battery_mv, settled.unwrap());
        assert!(!tel.snapshot().usb_powered);
    }

    #[test]
    fn dormant_peripheral_enforces_initial_sleep_raii_wake_and_wake_on_drop() {
        use core::sync::atomic::{AtomicUsize, Ordering};

        struct FakeHw {
            awake: bool,
            wakes: usize,
            sleeps: usize,
        }

        struct StandardHooks;
        impl PeripheralDormancy<FakeHw> for StandardHooks {
            fn enter_dormant(hw: &mut FakeHw) {
                hw.awake = false;
                hw.sleeps += 1;
            }
            fn wake(hw: &mut FakeHw) {
                hw.awake = true;
                hw.wakes += 1;
            }
        }

        let mut p = DormantPeripheral::<FakeHw, StandardHooks>::new(FakeHw {
            awake: true,
            wakes: 0,
            sleeps: 0,
        });
        assert!(p.is_dormant());
        assert!(!p.inner_ref().awake);
        assert_eq!(p.inner_ref().sleeps, 1);
        assert_eq!(p.inner_ref().wakes, 0);

        {
            let mut active = p.acquire();
            assert!(active.awake);
            assert_eq!(active.wakes, 1);
            active.awake = true;
        }
        assert!(p.is_dormant());
        assert!(!p.inner_ref().awake);
        assert_eq!(p.inner_ref().sleeps, 2);

        // Verify WAKE_ON_DROP wakes dormant peripheral before inner Drop runs.
        static DROPPED_AWAKE: AtomicUsize = AtomicUsize::new(0);
        struct DropCheckedHw {
            awake: bool,
        }
        impl Drop for DropCheckedHw {
            fn drop(&mut self) {
                if self.awake {
                    DROPPED_AWAKE.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
        struct WakeOnDropHooks;
        impl PeripheralDormancy<DropCheckedHw> for WakeOnDropHooks {
            const WAKE_ON_DROP: bool = true;
            fn enter_dormant(hw: &mut DropCheckedHw) {
                hw.awake = false;
            }
            fn wake(hw: &mut DropCheckedHw) {
                hw.awake = true;
            }
        }
        {
            let p2 = DormantPeripheral::<DropCheckedHw, WakeOnDropHooks>::new(DropCheckedHw {
                awake: true,
            });
            assert!(p2.is_dormant());
            assert!(!p2.inner_ref().awake);
        }
        assert_eq!(DROPPED_AWAKE.load(Ordering::SeqCst), 1);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use core::cell::Cell;

    #[kani::proof]
    fn proof_dormant_peripheral_raii_sleep_mux_and_wake_on_drop() {
        struct SymbolicHw<'a> {
            awake: bool,
            mux_connected: bool,
            dropped_state: &'a Cell<Option<(bool, bool)>>,
        }

        impl Drop for SymbolicHw<'_> {
            fn drop(&mut self) {
                self.dropped_state
                    .set(Some((self.awake, self.mux_connected)));
            }
        }

        struct StayDormantOnDrop;
        impl PeripheralDormancy<SymbolicHw<'_>> for StayDormantOnDrop {
            const WAKE_ON_DROP: bool = false;

            fn enter_dormant(hw: &mut SymbolicHw<'_>) {
                hw.mux_connected = false;
                hw.awake = false;
            }

            fn wake(hw: &mut SymbolicHw<'_>) {
                hw.mux_connected = true;
                hw.awake = true;
            }
        }

        struct WakeBeforeDrop;
        impl PeripheralDormancy<SymbolicHw<'_>> for WakeBeforeDrop {
            const WAKE_ON_DROP: bool = true;

            fn enter_dormant(hw: &mut SymbolicHw<'_>) {
                hw.mux_connected = false;
                hw.awake = false;
            }

            fn wake(hw: &mut SymbolicHw<'_>) {
                hw.mux_connected = true;
                hw.awake = true;
            }
        }

        let init_awake: bool = kani::any();
        let init_mux: bool = kani::any();
        let acquire_first: bool = kani::any();
        let acquire_second: bool = kani::any();
        let wake_on_drop: bool = kani::any();

        let dropped_state: Cell<Option<(bool, bool)>> = Cell::new(None);
        let init_hw = SymbolicHw {
            awake: init_awake,
            mux_connected: init_mux,
            dropped_state: &dropped_state,
        };

        if !wake_on_drop {
            let mut p = DormantPeripheral::<SymbolicHw<'_>, StayDormantOnDrop>::new(init_hw);
            // Base case: always dormant and mux-isolated immediately after construction.
            assert!(p.is_dormant());
            assert!(!p.inner_ref().awake && !p.inner_ref().mux_connected);

            if acquire_first {
                let active = p.acquire();
                assert!(active.awake && active.mux_connected);
                drop(active);
                assert!(p.is_dormant());
                assert!(!p.inner_ref().awake && !p.inner_ref().mux_connected);
            }
            if acquire_second {
                let active = p.acquire();
                assert!(active.awake && active.mux_connected);
                drop(active);
                assert!(p.is_dormant());
                assert!(!p.inner_ref().awake && !p.inner_ref().mux_connected);
            }
            drop(p);
            assert!(dropped_state.get() == Some((false, false)));
        } else {
            let mut p = DormantPeripheral::<SymbolicHw<'_>, WakeBeforeDrop>::new(init_hw);
            assert!(p.is_dormant());
            assert!(!p.inner_ref().awake && !p.inner_ref().mux_connected);

            if acquire_first {
                let active = p.acquire();
                assert!(active.awake && active.mux_connected);
                drop(active);
                assert!(p.is_dormant());
                assert!(!p.inner_ref().awake && !p.inner_ref().mux_connected);
            }
            if acquire_second {
                let active = p.acquire();
                assert!(active.awake && active.mux_connected);
                drop(active);
                assert!(p.is_dormant());
                assert!(!p.inner_ref().awake && !p.inner_ref().mux_connected);
            }
            drop(p);
            // Inner HAL Drop (e.g. Qspi::drop polling STATUS.DPM) sees an awake peripheral.
            assert!(dropped_state.get() == Some((true, true)));
        }

        kani::cover!(init_awake && init_mux);
        kani::cover!(!wake_on_drop && !acquire_first && !acquire_second);
        kani::cover!(!wake_on_drop && acquire_first && acquire_second);
        kani::cover!(wake_on_drop && acquire_first);
    }
}
