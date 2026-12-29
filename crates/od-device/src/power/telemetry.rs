//! Atomic board power, battery, charger, transfer, and button telemetry (`OD-194`).

use core::num::NonZeroU32;
use core::sync::atomic::{AtomicBool, AtomicI16, AtomicU16, AtomicU32, AtomicU8, Ordering};

use od_proto::battery::{capacity_estimator_or_default, power_mode_or_default};
use od_proto::generated::wire_constants::{self as wire, CapacityEstimator, PowerMode};

use crate::config::DevicePowerConfig;
use crate::control::{
    build_msd_payload_from, DeepSleepAck, DeepSleepCycleStatus, DeepSleepError, DeepSleepRequest,
    MsdTelemetry, MSD_EXTRA_DYNAMIC_LEN, MSD_PAYLOAD_LEN,
};

use super::battery::{is_battery_safe_for_write_for, BatterySamplerPolicy};
use super::buttons::PowerButtonAction;

/// Reason a board monitor tick transitions into latched power-off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerOffReason {
    LongPress,
    Command,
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
    deep_sleep_requested: AtomicBool,
    deep_sleep_wake_seconds: AtomicU32,
    rtc_deep_sleep_cycle_seconds: AtomicU32,
    ble_connected: AtomicBool,
    ble_transfer_active: AtomicBool,
    ip_transfer_active: AtomicBool,
    epd_refresh_active: AtomicBool,
    heavy_load_seq: AtomicU16,
    reboot_flag: AtomicBool,
    adc_ceiling_clip_warning: AtomicBool,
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
            deep_sleep_requested: AtomicBool::new(false),
            deep_sleep_wake_seconds: AtomicU32::new(0),
            rtc_deep_sleep_cycle_seconds: AtomicU32::new(0),
            ble_connected: AtomicBool::new(false),
            ble_transfer_active: AtomicBool::new(false),
            ip_transfer_active: AtomicBool::new(false),
            epd_refresh_active: AtomicBool::new(false),
            heavy_load_seq: AtomicU16::new(0),
            reboot_flag: AtomicBool::new(true),
            adc_ceiling_clip_warning: AtomicBool::new(false),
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
        self.rtc_deep_sleep_cycle_seconds
            .store(0, Ordering::Relaxed);
        self.adc_ceiling_clip_warning
            .store(false, Ordering::Relaxed);
    }

    pub fn power_mode(&self) -> PowerMode {
        power_mode_or_default(self.power_mode.load(Ordering::Relaxed))
    }

    /// Returns the raw configured [`PowerMode`] without defaulting `0` or unknown
    /// wire values to [`PowerMode::Battery`].
    pub fn raw_power_mode(&self) -> Option<PowerMode> {
        PowerMode::from_wire(u32::from(self.power_mode.load(Ordering::Relaxed)))
    }

    /// Returns `true` only when the board is explicitly configured for
    /// [`PowerMode::Battery`] (`power_mode == 1`) and is not currently USB-powered.
    ///
    /// Shared single source of truth for both command-driven (`CMD_DEEP_SLEEP`) and
    /// automatic idle deep-sleep eligibility.
    pub fn is_battery_deep_sleep_eligible(&self) -> bool {
        self.raw_power_mode() == Some(PowerMode::Battery) && !self.snapshot().usb_powered
    }

    /// Advances `tracker` for automatic idle deep sleep, enforcing the same
    /// battery-only eligibility gate ([`Self::is_battery_deep_sleep_eligible`]) as
    /// [`Self::evaluate_deep_sleep`].
    pub fn tick_idle_deep_sleep(
        &self,
        tracker: &mut super::sleep_plan::IdleSleepTracker,
        dt_ms: u32,
        stay_awake: bool,
    ) -> bool {
        let ineligible_or_awake = stay_awake || !self.is_battery_deep_sleep_eligible();
        tracker.tick(
            dt_ms,
            ineligible_or_awake,
            self.sleep_timeout_ms(),
            self.deep_sleep_time_seconds(),
            self.min_wake_time_seconds(),
        )
    }

    pub fn capacity_estimator(&self) -> CapacityEstimator {
        capacity_estimator_or_default(self.capacity_estimator.load(Ordering::Relaxed))
    }

    pub fn voltage_scaling_factor(&self) -> u16 {
        self.voltage_scaling_factor.load(Ordering::Relaxed)
    }

    pub fn set_voltage_scaling_factor(&self, factor: u16) {
        self.voltage_scaling_factor.store(factor, Ordering::Relaxed);
    }

    pub fn adc_ceiling_clip_warning(&self) -> bool {
        self.adc_ceiling_clip_warning.load(Ordering::Relaxed)
    }

    pub fn set_adc_ceiling_clip_warning(&self, warning: bool) {
        self.adc_ceiling_clip_warning
            .store(warning, Ordering::Relaxed);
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

    pub fn is_power_off_requested(&self) -> bool {
        self.power_off_requested.load(Ordering::Relaxed)
    }

    pub fn clear_power_off_requested(&self) {
        self.power_off_requested.store(false, Ordering::Relaxed);
    }

    pub fn take_power_off_requested(&self) -> bool {
        let val = self.power_off_requested.load(Ordering::Relaxed);
        if val {
            self.power_off_requested.store(false, Ordering::Relaxed);
        }
        val
    }

    /// Latch a `CMD_DEEP_SLEEP` request with an optional timed wake override (`OD-199`).
    pub fn request_deep_sleep(&self, wake_seconds: Option<NonZeroU32>) {
        self.deep_sleep_wake_seconds
            .store(wake_seconds.map_or(0, NonZeroU32::get), Ordering::Relaxed);
        self.deep_sleep_requested.store(true, Ordering::Release);
    }

    /// Returns `true` when a `CMD_DEEP_SLEEP` request is pending.
    pub fn is_deep_sleep_requested(&self) -> bool {
        self.deep_sleep_requested.load(Ordering::Acquire)
    }

    /// Clears any pending `CMD_DEEP_SLEEP` request without entering sleep.
    pub fn clear_deep_sleep_requested(&self) {
        self.deep_sleep_requested.store(false, Ordering::Release);
        self.deep_sleep_wake_seconds.store(0, Ordering::Relaxed);
    }

    /// Consumes a pending `CMD_DEEP_SLEEP` request, returning `Some(override_wake_seconds)`.
    pub fn take_deep_sleep_requested(&self) -> Option<Option<NonZeroU32>> {
        if !self.deep_sleep_requested.load(Ordering::Acquire) {
            return None;
        }
        let secs = NonZeroU32::new(self.deep_sleep_wake_seconds.load(Ordering::Relaxed));
        self.deep_sleep_requested.store(false, Ordering::Release);
        self.deep_sleep_wake_seconds.store(0, Ordering::Relaxed);
        Some(secs)
    }

    /// Returns the active RTC-retained recurring deep-sleep cycle override, if any.
    pub fn rtc_deep_sleep_cycle_seconds(&self) -> Option<NonZeroU32> {
        NonZeroU32::new(self.rtc_deep_sleep_cycle_seconds.load(Ordering::Relaxed))
    }

    /// Updates the in-RAM mirror of the RTC-retained recurring deep-sleep cycle.
    pub fn set_rtc_deep_sleep_cycle_seconds(&self, cycle: Option<NonZeroU32>) {
        self.rtc_deep_sleep_cycle_seconds
            .store(cycle.map_or(0, NonZeroU32::get), Ordering::Relaxed);
    }

    /// Returns the recurring deep-sleep cycle currently in force: `0` when deep sleep
    /// is disabled in config (`deep_sleep_time_seconds == 0`), otherwise the active
    /// RTC-retained cycle if set, or the configured `deep_sleep_time_seconds`, clamped
    /// to `OD_DEEP_SLEEP_MIN_SECONDS..=OD_DEEP_SLEEP_MAX_SECONDS` (`60..=604_800`).
    pub fn effective_deep_sleep_cycle_seconds(&self) -> u32 {
        let configured = u32::from(self.deep_sleep_time_seconds());
        if configured == 0 {
            return 0;
        }
        self.rtc_deep_sleep_cycle_seconds()
            .map_or(configured, NonZeroU32::get)
            .clamp(
                wire::OD_DEEP_SLEEP_MIN_SECONDS,
                wire::OD_DEEP_SLEEP_MAX_SECONDS,
            )
    }

    /// Evaluates and latches a `CMD_DEEP_SLEEP` request for timed-RTC targets
    /// (e.g. ESP32-C3 / Xteink X4) per `opendisplay_protocol.h:955-1008`.
    ///
    /// Returns `(ack, rtc_update)` where `rtc_update` is `Some(next)` whenever the
    /// board must mirror `next` (`Some(cycle)` to retain, `None` to clear) into
    /// hardware RTC memory.
    pub fn evaluate_deep_sleep(
        &self,
        req: DeepSleepRequest,
    ) -> Result<(DeepSleepAck, Option<Option<NonZeroU32>>), DeepSleepError> {
        let configured_cycle = u32::from(self.deep_sleep_time_seconds());
        if configured_cycle == 0 {
            return Err(DeepSleepError::Disabled);
        }
        if !self.is_battery_deep_sleep_eligible() {
            return Err(DeepSleepError::NotBattery);
        }
        match req {
            DeepSleepRequest::Short { wake_seconds } => {
                let raw = wake_seconds
                    .map(|s| u32::from(s.get()))
                    .unwrap_or_else(|| self.effective_deep_sleep_cycle_seconds());
                let wake = raw.clamp(
                    wire::OD_DEEP_SLEEP_MIN_SECONDS,
                    wire::OD_DEEP_SLEEP_MAX_SECONDS,
                );
                self.request_deep_sleep(NonZeroU32::new(wake));
                Ok((DeepSleepAck::Short, None))
            }
            DeepSleepRequest::Extended {
                first_seconds,
                cycle_seconds,
                persist,
            } => {
                if persist {
                    let Some(cycle) = cycle_seconds else {
                        return Err(DeepSleepError::BadArgs);
                    };
                    if cycle.get() != configured_cycle {
                        return Err(DeepSleepError::PersistFailed);
                    }
                    // Equal stored value: no flash write required; drop any prior RTC
                    // override so the configured cycle is cleanly in force.
                    self.set_rtc_deep_sleep_cycle_seconds(None);
                    let effective_first = first_seconds.map_or(configured_cycle, NonZeroU32::get);
                    self.request_deep_sleep(NonZeroU32::new(effective_first));
                    return Ok((
                        DeepSleepAck::Extended {
                            status: DeepSleepCycleStatus::Unchanged,
                            cycle_seconds: configured_cycle,
                        },
                        Some(None),
                    ));
                }

                let (effective_cycle, rtc_update) = match cycle_seconds {
                    Some(cycle) => {
                        self.set_rtc_deep_sleep_cycle_seconds(Some(cycle));
                        (cycle.get(), Some(Some(cycle)))
                    }
                    None => (self.effective_deep_sleep_cycle_seconds(), None),
                };
                let effective_first = first_seconds.map_or(effective_cycle, NonZeroU32::get);
                self.request_deep_sleep(NonZeroU32::new(effective_first));
                Ok((
                    DeepSleepAck::Extended {
                        status: DeepSleepCycleStatus::Rtc,
                        cycle_seconds: effective_cycle,
                    },
                    rtc_update,
                ))
            }
        }
    }

    /// Resolve whether the current board-monitor tick should enter latched power-off.
    ///
    /// Consumes a pending `CMD_POWER_OFF` request *only* when actually selecting
    /// [`PowerOffReason::Command`]: a simultaneous [`PowerButtonAction::ShortPress`],
    /// missing power latch, active BLE connection, or active heavy load leaves the
    /// pending command request intact for a subsequent tick.
    pub fn resolve_power_off(&self, power_action: PowerButtonAction) -> Option<PowerOffReason> {
        if !self.has_pwr_latch() {
            return None;
        }
        match power_action {
            PowerButtonAction::ShortPress => None,
            PowerButtonAction::LongPressShutdown => Some(PowerOffReason::LongPress),
            PowerButtonAction::None => {
                let idle_for_command = !(self.is_ble_connected() || self.is_heavy_load_active());
                (idle_for_command && self.take_power_off_requested())
                    .then_some(PowerOffReason::Command)
            }
        }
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

    /// Scale a raw ADC pin reading (mV) according to `unit`, bypassing external divider
    /// scaling when `internal_vdd == true`.
    pub fn scale_pin_mv(
        &self,
        pin_mv: u16,
        unit: super::auto_cal::ScalingUnit,
        internal_vdd: bool,
    ) -> u16 {
        if internal_vdd {
            return pin_mv;
        }
        match unit {
            super::auto_cal::ScalingUnit::StandardMilli => self.scale_adc_mv(pin_mv),
            super::auto_cal::ScalingUnit::NordicRaw10 => self.scale_nordic_adc_mv(pin_mv),
        }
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
        policy.sync_load_state(self.is_heavy_load_active(), self.heavy_load_seq(), now_ms);
        let settled = policy
            .record_sample(now_ms, scaled_mv)
            .or_else(|| policy.ema_mv());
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

#[cfg(test)]
mod tests {
    use core::num::{NonZeroU16, NonZeroU32};

    use od_proto::generated::wire_constants::PowerMode;

    use super::*;
    use crate::power::sleep_plan::IdleSleepTracker;

    #[test]
    fn non_battery_power_modes_are_ineligible_for_command_and_idle_deep_sleep() {
        let telemetry = BoardTelemetry::new();
        telemetry.update_usb_powered(false);

        // Exact Astra R3 scenario: power_mode = 3 (Solar), sleep_timeout_ms = 4000,
        // deep_sleep_time_seconds = 65535, min_wake_time_seconds = 0, USB absent.
        // Also cover unset (0), Usb (2), and unknown wire values (99).
        for raw_mode in [PowerMode::Solar as u8, 0u8, PowerMode::Usb as u8, 99u8] {
            telemetry.apply_config(&DevicePowerConfig {
                power_mode: raw_mode,
                sleep_timeout_ms: 4_000,
                deep_sleep_time_seconds: u16::MAX,
                min_wake_time_seconds: 0,
                ..DevicePowerConfig::default()
            });

            assert!(!telemetry.is_battery_deep_sleep_eligible());
            assert_eq!(
                telemetry.evaluate_deep_sleep(DeepSleepRequest::Short { wake_seconds: None }),
                Err(DeepSleepError::NotBattery)
            );
            assert_eq!(
                telemetry.evaluate_deep_sleep(DeepSleepRequest::Short {
                    wake_seconds: NonZeroU16::new(120),
                }),
                Err(DeepSleepError::NotBattery)
            );
            assert_eq!(
                telemetry.evaluate_deep_sleep(DeepSleepRequest::Extended {
                    first_seconds: NonZeroU32::new(600),
                    cycle_seconds: NonZeroU32::new(3600),
                    persist: false,
                }),
                Err(DeepSleepError::NotBattery)
            );
            assert!(!telemetry.is_deep_sleep_requested());

            let mut tracker = IdleSleepTracker::new();
            assert!(!telemetry.tick_idle_deep_sleep(&mut tracker, 4_000, false));
            assert!(!telemetry.tick_idle_deep_sleep(&mut tracker, 60_000, false));
        }

        // Battery mode with USB present is also ineligible for both paths.
        telemetry.apply_config(&DevicePowerConfig {
            power_mode: PowerMode::Battery as u8,
            sleep_timeout_ms: 4_000,
            deep_sleep_time_seconds: u16::MAX,
            min_wake_time_seconds: 0,
            ..DevicePowerConfig::default()
        });
        telemetry.update_usb_powered(true);
        assert!(!telemetry.is_battery_deep_sleep_eligible());
        assert_eq!(
            telemetry.evaluate_deep_sleep(DeepSleepRequest::Short { wake_seconds: None }),
            Err(DeepSleepError::NotBattery)
        );
        let mut tracker = IdleSleepTracker::new();
        assert!(!telemetry.tick_idle_deep_sleep(&mut tracker, 10_000, false));

        // Battery mode with USB absent is eligible for both command and idle deep sleep,
        // and the idle window starts fresh once USB disconnects.
        telemetry.update_usb_powered(false);
        assert!(telemetry.is_battery_deep_sleep_eligible());
        assert_eq!(
            telemetry.evaluate_deep_sleep(DeepSleepRequest::Short { wake_seconds: None }),
            Ok((DeepSleepAck::Short, None))
        );
        assert_eq!(
            telemetry.take_deep_sleep_requested(),
            Some(NonZeroU32::new(u32::from(u16::MAX)))
        );
        assert!(!telemetry.tick_idle_deep_sleep(&mut tracker, 3_999, false));
        assert!(telemetry.tick_idle_deep_sleep(&mut tracker, 1, false));
    }
}
