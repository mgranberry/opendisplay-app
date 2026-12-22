//! Config-driven power, pin-latch, and input settings parsed from OpenDisplay TLVs.

use od_proto::config::FlexEnvelope;
use od_proto::generated::tlv_schema::{BinaryInputs, DataBus, PowerOption, SystemConfig};
use od_proto::generated::wire_constants as wire;

/// Sentinel pin number indicating an unused GPIO in OpenDisplay config TLVs.
pub const PIN_UNUSED: u8 = 0xFF;

/// Maximum number of logical digital inputs in `BinaryInputs` (`0x25`).
pub const MAX_DIGITAL_INPUTS: usize = 8;

/// Maximum number of deep-sleep hold pins in `SystemConfig` (`0x01`).
pub const MAX_SLEEP_HOLD_PINS: usize = 8;

// Post-2.11 `SystemConfig` (0x01) additive fields stored inside bytes 5..14
// (`Firmware_Unified` `od_sleep_hold.h`: 0 or 0xFF means unused entry).
const SYSTEM_CONFIG_SLEEP_HOLD_PINS_OFFSET: usize = 5;
const SYSTEM_CONFIG_SLEEP_HOLD_HIGH_OFFSET: usize = 13;

/// Minimum allowed SPI bus frequency (Hz) when reading `DataBus` config.
pub const MIN_SPI_SPEED_HZ: u32 = 1_000_000;
/// Maximum allowed SPI bus frequency (Hz) when reading `DataBus` config.
pub const MAX_SPI_SPEED_HZ: u32 = 40_000_000;

/// Extracts the SPI bus frequency in Hz from a Flex `DataBus` (`0x21`) TLV,
/// falling back to `default_hz` when missing or zero, clamped to
/// `[MIN_SPI_SPEED_HZ, MAX_SPI_SPEED_HZ]`.
pub fn spi_speed_hz_from_blob(blob: &[u8], default_hz: u32) -> u32 {
    let fallback = default_hz.clamp(MIN_SPI_SPEED_HZ, MAX_SPI_SPEED_HZ);
    let Ok(env) = FlexEnvelope::parse(blob) else {
        return fallback;
    };
    let Ok(Some(bus)) = env.tlvs().get::<DataBus>() else {
        return fallback;
    };
    let hz = bus.bus_speed_hz();
    if hz == 0 {
        fallback
    } else {
        hz.clamp(MIN_SPI_SPEED_HZ, MAX_SPI_SPEED_HZ)
    }
}

/// Internal pull resistor mode resolved from `BinaryInputs` bitmasks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputPull {
    None,
    Up,
    Down,
}

/// Validated, conflict-free logical digital input resolved from `BinaryInputs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedDigitalInput {
    /// Logical input index (`0..8`) encoded into the OpenDisplay MSD button byte.
    pub id: u8,
    /// Platform GPIO number (`0..=max_pin`).
    pub pin: u8,
    /// Configured internal pull resistor (`pullups` takes precedence over `pulldowns`).
    pub pull: InputPull,
    /// When `true`, the input is active-LOW.
    pub inverted: bool,
    /// When `true`, this input may wake the device from deep sleep / System OFF.
    pub wake_enabled: bool,
}

/// Validated deep-sleep hold pin resolved from `SystemConfig.sleep_hold_pins`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SleepHoldPin {
    /// Platform GPIO number (`0..=max_pin`).
    pub pin: u8,
    /// Drive level to hold during deep sleep (`true` = HIGH, `false` = LOW).
    pub high: bool,
}

/// Hardware-agnostic battery voltage measurement source resolved from `PowerOption`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatterySenseSource {
    /// Sample an external ADC pin, optionally gated by a switched divider enable pin.
    ExternalPin {
        pin: u8,
        enable_pin: Option<u8>,
        enable_inverted: bool,
    },
    /// Fall back to internal `VDD` measurement when no external sense pin is configured.
    InternalVdd,
}

/// Hardware-agnostic power-latch circuit topology resolved from `SystemConfig`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerLatchMode {
    /// No external power-latch circuit.
    None,
    /// Direct GPIO hold latch (`OD_DEVICE_FLAG_PWR_LATCH`): `pwr_pin_2` holds power ON
    /// and optional `pwr_pin_3` senses the power button.
    HoldPin {
        enable_pin: u8,
        button_pin: Option<u8>,
    },
    /// D-flip-flop latch (`OD_DEVICE_FLAG_PWR_LATCH_DFF`, e.g. 74AHC1G79):
    /// `pwr_pin_2` = D, `pwr_pin_3` = CP.
    Dff { data_pin: u8, clock_pin: u8 },
}

/// Hardware-agnostic peripheral/display power rail resolved from `SystemConfig`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PowerRailConfig {
    pub pin: u8,
    pub active_low: bool,
}

/// Hardware-agnostic charger GPIO pin and polarity resolved from `PowerOption`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChargerPinConfig {
    pub pin: u8,
    pub active_low: bool,
}

/// Hardware-agnostic charger control/status pins resolved from `PowerOption`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChargerConfig {
    /// Optional charger enable / high-current (`HICHG`) control output.
    pub enable: Option<ChargerPinConfig>,
    /// Optional charger status (`/CHG`) input.
    pub state: Option<ChargerPinConfig>,
}

/// Hardware-agnostic power, battery, USB-sense, and binary-input settings
/// extracted from the active OpenDisplay Flex config blob.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DevicePowerConfig {
    pub device_flags: u8,
    pub pwr_pin: u8,
    pub pwr_pin_2: u8,
    pub pwr_pin_3: u8,
    pub sleep_hold_pins: [u8; MAX_SLEEP_HOLD_PINS],
    pub sleep_hold_high: u8,
    pub power_mode: u8,
    pub capacity_estimator: u8,
    pub sleep_timeout_ms: u16,
    pub sleep_flags: u8,
    pub deep_sleep_time_seconds: u16,
    pub min_wake_time_seconds: u16,
    pub tx_power: u8,
    pub battery_sense_pin: u8,
    pub battery_sense_enable_pin: u8,
    pub battery_sense_flags: u8,
    pub voltage_scaling_factor: u16,
    pub charge_enable_pin: u8,
    pub charge_state_pin: u8,
    pub charger_flags: u8,
    pub input_pins: [u8; MAX_DIGITAL_INPUTS],
    pub input_is_used: u8,
    pub input_invert: u8,
    pub input_pullups: u8,
    pub input_pulldowns: u8,
}

impl Default for DevicePowerConfig {
    fn default() -> Self {
        Self {
            device_flags: 0,
            pwr_pin: PIN_UNUSED,
            pwr_pin_2: PIN_UNUSED,
            pwr_pin_3: PIN_UNUSED,
            sleep_hold_pins: [0; MAX_SLEEP_HOLD_PINS],
            sleep_hold_high: 0,
            power_mode: wire::PowerMode::Battery as u8,
            capacity_estimator: wire::CapacityEstimator::LiIon as u8,
            sleep_timeout_ms: 0,
            sleep_flags: 0,
            deep_sleep_time_seconds: 0,
            min_wake_time_seconds: 0,
            tx_power: 0,
            battery_sense_pin: PIN_UNUSED,
            battery_sense_enable_pin: PIN_UNUSED,
            battery_sense_flags: 0,
            voltage_scaling_factor: 1000,
            charge_enable_pin: PIN_UNUSED,
            charge_state_pin: PIN_UNUSED,
            charger_flags: 0,
            input_pins: [PIN_UNUSED; MAX_DIGITAL_INPUTS],
            input_is_used: 0,
            input_invert: 0,
            input_pullups: 0,
            input_pulldowns: 0,
        }
    }
}

impl DevicePowerConfig {
    /// Parse power, latch, and input settings from a Flex config blob.
    /// Unknown or absent TLVs are ignored gracefully and fall back to defaults.
    pub fn from_blob(blob: &[u8]) -> Self {
        let mut cfg = Self::default();
        let Ok(env) = FlexEnvelope::parse(blob) else {
            return cfg;
        };
        let tlvs = env.tlvs();

        if let Ok(Some(sys)) = tlvs.get::<SystemConfig<&[u8; 22]>>() {
            cfg.device_flags = sys.device_flags();
            cfg.pwr_pin = sys.pwr_pin();
            cfg.pwr_pin_2 = sys.pwr_pin_2();
            cfg.pwr_pin_3 = sys.pwr_pin_3();
            let raw = sys.as_bytes();
            cfg.sleep_hold_pins.copy_from_slice(
                &raw[SYSTEM_CONFIG_SLEEP_HOLD_PINS_OFFSET
                    ..SYSTEM_CONFIG_SLEEP_HOLD_PINS_OFFSET + MAX_SLEEP_HOLD_PINS],
            );
            cfg.sleep_hold_high = raw[SYSTEM_CONFIG_SLEEP_HOLD_HIGH_OFFSET];
        }

        if let Ok(Some(pwr)) = tlvs.get::<PowerOption<&[u8; 30]>>() {
            cfg.power_mode = pwr.power_mode();
            cfg.capacity_estimator = pwr.capacity_estimator();
            cfg.sleep_timeout_ms = pwr.sleep_timeout_ms();
            cfg.sleep_flags = pwr.sleep_flags();
            cfg.deep_sleep_time_seconds = pwr.deep_sleep_time_seconds();
            cfg.min_wake_time_seconds = pwr.min_wake_time_seconds();
            cfg.tx_power = pwr.tx_power();
            cfg.battery_sense_pin = pwr.battery_sense_pin();
            cfg.battery_sense_enable_pin = pwr.battery_sense_enable_pin();
            cfg.battery_sense_flags = pwr.battery_sense_flags();
            cfg.voltage_scaling_factor = pwr.voltage_scaling_factor();
            cfg.charge_enable_pin = pwr.charge_enable_pin();
            cfg.charge_state_pin = pwr.charge_state_pin();
            cfg.charger_flags = pwr.charger_flags();
        }

        if let Ok(Some(bin)) = tlvs.get::<BinaryInputs<&[u8; 30]>>() {
            cfg.input_pins = [
                bin.inputpin1(),
                bin.inputpin2(),
                bin.inputpin3(),
                bin.inputpin4(),
                bin.inputpin5(),
                bin.inputpin6(),
                bin.inputpin7(),
                bin.inputpin8(),
            ];
            cfg.input_is_used = bin.isused();
            cfg.input_invert = bin.invert();
            cfg.input_pullups = bin.pullups();
            cfg.input_pulldowns = bin.pulldowns();
        }

        cfg
    }

    /// Resolved [`wire::PowerMode`] from `PowerOption.power_mode`, defaulting `0`/unknown to `Battery`.
    pub const fn power_mode(&self) -> wire::PowerMode {
        od_proto::battery::power_mode_or_default(self.power_mode)
    }

    /// Resolved [`wire::CapacityEstimator`] from `PowerOption.capacity_estimator`, defaulting `0`/unknown to `LiIon`.
    pub const fn capacity_estimator(&self) -> wire::CapacityEstimator {
        od_proto::battery::capacity_estimator_or_default(self.capacity_estimator)
    }

    /// Returns `true` when `OD_DEVICE_FLAG_PWR_LATCH` is enabled in `SystemConfig`.
    pub const fn has_pwr_latch(&self) -> bool {
        (self.device_flags & (wire::OD_DEVICE_FLAG_PWR_LATCH as u8)) != 0
    }

    /// Returns `true` when `OD_DEVICE_FLAG_PWR_PIN` is enabled in `SystemConfig`.
    pub const fn has_pwr_pin(&self) -> bool {
        (self.device_flags & (wire::OD_DEVICE_FLAG_PWR_PIN as u8)) != 0
    }

    /// Returns `true` when `OD_DEVICE_FLAG_PWR_PIN_ACTIVE_LOW` is enabled in `SystemConfig`.
    pub const fn pwr_pin_active_low(&self) -> bool {
        (self.device_flags & (wire::OD_DEVICE_FLAG_PWR_PIN_ACTIVE_LOW as u8)) != 0
    }

    /// Returns `true` when `OD_DEVICE_FLAG_PWR_LATCH_DFF` is enabled in `SystemConfig`.
    pub const fn has_pwr_latch_dff(&self) -> bool {
        (self.device_flags & (wire::OD_DEVICE_FLAG_PWR_LATCH_DFF as u8)) != 0
    }

    /// Returns `true` when `OD_DEVICE_FLAG_XIAO_INIT` is enabled in `SystemConfig`.
    pub const fn has_xiao_init(&self) -> bool {
        (self.device_flags & (wire::OD_DEVICE_FLAG_XIAO_INIT as u8)) != 0
    }

    /// Returns `true` when `OD_CHARGER_FLAG_ENABLE_ACTIVE_LOW` is set in `PowerOption`.
    pub const fn charge_enable_active_low(&self) -> bool {
        (self.charger_flags & (wire::OD_CHARGER_FLAG_ENABLE_ACTIVE_LOW as u8)) != 0
    }

    /// Returns `true` when `OD_CHARGER_FLAG_STATE_ACTIVE_LOW` is set in `PowerOption`.
    pub const fn charge_state_active_low(&self) -> bool {
        (self.charger_flags & (wire::OD_CHARGER_FLAG_STATE_ACTIVE_LOW as u8)) != 0
    }

    /// Resolve charger enable (`HICHG`) and status (`/CHG`) pins from `PowerOption`,
    /// skipping unused, out-of-range, reserved, or colliding pin assignments.
    pub fn charger_config(&self, reserved_pins: &[u8], max_pin: u8) -> ChargerConfig {
        let enable = if self.charge_enable_pin != PIN_UNUSED
            && self.charge_enable_pin <= max_pin
            && !reserved_pins.contains(&self.charge_enable_pin)
        {
            Some(ChargerPinConfig {
                pin: self.charge_enable_pin,
                active_low: self.charge_enable_active_low(),
            })
        } else {
            None
        };
        let state = if self.charge_state_pin != PIN_UNUSED
            && self.charge_state_pin <= max_pin
            && !reserved_pins.contains(&self.charge_state_pin)
            && enable.is_none_or(|e| e.pin != self.charge_state_pin)
        {
            Some(ChargerPinConfig {
                pin: self.charge_state_pin,
                active_low: self.charge_state_active_low(),
            })
        } else {
            None
        };
        ChargerConfig { enable, state }
    }

    /// Returns `true` when `battery_sense_enable_pin` is configured.
    pub const fn has_battery_sense_enable_pin(&self) -> bool {
        self.battery_sense_enable_pin != PIN_UNUSED
    }

    /// Returns `true` when `OD_BATTERY_SENSE_FLAG_ENABLE_INVERTED` is set.
    pub const fn battery_sense_enable_inverted(&self) -> bool {
        (self.battery_sense_flags & (wire::OD_BATTERY_SENSE_FLAG_ENABLE_INVERTED as u8)) != 0
    }

    /// Returns `true` when `OD_SLEEP_FLAG_BUTTON_WAKE_DISABLE` is set in `PowerOption`.
    pub const fn button_wake_disabled(&self) -> bool {
        (self.sleep_flags & (wire::OD_SLEEP_FLAG_BUTTON_WAKE_DISABLE as u8)) != 0
    }

    /// Configured TX power in dBm, defaulting to `8` when `tx_power == 0`.
    pub const fn tx_power_dbm(&self) -> i8 {
        if self.tx_power != 0 {
            self.tx_power as i8
        } else {
            8
        }
    }

    /// Resolve the peripheral/display power rail from `SystemConfig`, if valid.
    pub const fn power_rail(&self, max_pin: u8) -> Option<PowerRailConfig> {
        if !self.has_pwr_pin() || self.pwr_pin == PIN_UNUSED || self.pwr_pin > max_pin {
            return None;
        }
        Some(PowerRailConfig {
            pin: self.pwr_pin,
            active_low: self.pwr_pin_active_low(),
        })
    }

    /// Resolve the power-latch topology (`HoldPin` or `Dff`) from `SystemConfig`.
    /// `OD_DEVICE_FLAG_PWR_LATCH_DFF` takes precedence over `OD_DEVICE_FLAG_PWR_LATCH`
    /// when both are set.
    pub const fn power_latch_mode(&self, max_pin: u8) -> PowerLatchMode {
        if self.has_pwr_latch_dff() {
            if self.pwr_pin_2 != PIN_UNUSED
                && self.pwr_pin_2 <= max_pin
                && self.pwr_pin_3 != PIN_UNUSED
                && self.pwr_pin_3 <= max_pin
                && self.pwr_pin_2 != self.pwr_pin_3
            {
                return PowerLatchMode::Dff {
                    data_pin: self.pwr_pin_2,
                    clock_pin: self.pwr_pin_3,
                };
            }
            return PowerLatchMode::None;
        }
        if self.has_pwr_latch() && self.pwr_pin_2 != PIN_UNUSED && self.pwr_pin_2 <= max_pin {
            let button_pin = if self.pwr_pin_3 != PIN_UNUSED
                && self.pwr_pin_3 <= max_pin
                && self.pwr_pin_3 != self.pwr_pin_2
            {
                Some(self.pwr_pin_3)
            } else {
                None
            };
            return PowerLatchMode::HoldPin {
                enable_pin: self.pwr_pin_2,
                button_pin,
            };
        }
        PowerLatchMode::None
    }

    /// Resolve the battery sense source (`ExternalPin` or `InternalVdd`), skipping
    /// out-of-range or reserved pins.
    pub fn battery_sense_source(&self, reserved_pins: &[u8], max_pin: u8) -> BatterySenseSource {
        let pin = self.battery_sense_pin;
        if pin == PIN_UNUSED || pin > max_pin || reserved_pins.contains(&pin) {
            return BatterySenseSource::InternalVdd;
        }
        let enable_pin = if self.battery_sense_enable_pin != PIN_UNUSED
            && self.battery_sense_enable_pin <= max_pin
            && self.battery_sense_enable_pin != pin
            && !reserved_pins.contains(&self.battery_sense_enable_pin)
        {
            Some(self.battery_sense_enable_pin)
        } else {
            None
        };
        BatterySenseSource::ExternalPin {
            pin,
            enable_pin,
            enable_inverted: self.battery_sense_enable_inverted(),
        }
    }

    /// Resolve all 8 logical digital inputs from `BinaryInputs`, skipping unused,
    /// out-of-range, board-reserved, and duplicate pin assignments (first logical
    /// input wins on duplicates).
    pub fn resolve_digital_inputs(
        &self,
        reserved_pins: &[u8],
        max_pin: u8,
    ) -> ([Option<ResolvedDigitalInput>; MAX_DIGITAL_INPUTS], usize) {
        let mut out: [Option<ResolvedDigitalInput>; MAX_DIGITAL_INPUTS] =
            [None; MAX_DIGITAL_INPUTS];
        let mut count = 0usize;
        let wake_enabled = !self.button_wake_disabled();

        for (id, &pin) in self.input_pins.iter().enumerate() {
            let bit = 1u8 << id;
            if (self.input_is_used & bit) == 0 {
                continue;
            }
            if pin == PIN_UNUSED || pin > max_pin || reserved_pins.contains(&pin) {
                continue;
            }
            if out[..count]
                .iter()
                .any(|entry| entry.is_some_and(|e| e.pin == pin))
            {
                continue;
            }
            let inverted = (self.input_invert & bit) != 0;
            // Unset pulls bias toward the idle level (active-low inputs idle high) so a
            // button without an external resistor never floats with SENSE armed.
            let pull = if (self.input_pullups & bit) != 0 {
                InputPull::Up
            } else if (self.input_pulldowns & bit) != 0 {
                InputPull::Down
            } else if inverted {
                InputPull::Up
            } else {
                InputPull::Down
            };
            out[count] = Some(ResolvedDigitalInput {
                id: id as u8,
                pin,
                pull,
                inverted,
                wake_enabled,
            });
            count += 1;
        }

        (out, count)
    }

    /// Resolve `SystemConfig.sleep_hold_pins` (`0` or `0xFF` = unused), skipping
    /// out-of-range, board-reserved, and duplicate pins (first entry wins).
    pub fn resolve_sleep_hold_pins(
        &self,
        reserved_pins: &[u8],
        max_pin: u8,
    ) -> ([Option<SleepHoldPin>; MAX_SLEEP_HOLD_PINS], usize) {
        let mut out: [Option<SleepHoldPin>; MAX_SLEEP_HOLD_PINS] = [None; MAX_SLEEP_HOLD_PINS];
        let mut count = 0usize;

        for (i, &pin) in self.sleep_hold_pins.iter().enumerate() {
            if pin == 0 || pin == PIN_UNUSED || pin > max_pin || reserved_pins.contains(&pin) {
                continue;
            }
            if out[..count]
                .iter()
                .any(|entry| entry.is_some_and(|e| e.pin == pin))
            {
                continue;
            }
            out[count] = Some(SleepHoldPin {
                pin,
                high: (self.sleep_hold_high & (1u8 << i)) != 0,
            });
            count += 1;
        }

        (out, count)
    }

    /// Scale a calibrated ADC pin reading (in mV) by `voltage_scaling_factor`
    /// (`1000` = 1.0x, `2000` = 2.0x; `0` is treated as `1000`).
    pub fn scale_battery_mv(&self, adc_mv: u16) -> u16 {
        let factor = if self.voltage_scaling_factor == 0 {
            1000u32
        } else {
            u32::from(self.voltage_scaling_factor)
        };
        let scaled = u32::from(adc_mv).saturating_mul(factor) / 1000;
        u16::try_from(scaled).unwrap_or(u16::MAX)
    }
}

/// Longest `friendly_name` used as the BLE device name (fits the scan response with MSD).
pub const MAX_ADVERTISED_NAME_LEN: usize = 24;

/// Owned copy of a validated `DataExtended.friendly_name` (the generated view only lends the
/// bytes for the duration of the call).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FriendlyName {
    bytes: [u8; MAX_ADVERTISED_NAME_LEN],
    len: usize,
}

impl FriendlyName {
    pub fn as_str(&self) -> &str {
        // Validated as UTF-8 when constructed.
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }
}

/// Operator-chosen BLE/boot-screen name: `DataExtended.friendly_name`, when present as a non-empty
/// UTF-8 string of at most [`MAX_ADVERTISED_NAME_LEN`] bytes. Anything else yields `None` so the
/// firmware keeps its built-in default.
pub fn friendly_name(blob: &[u8]) -> Option<FriendlyName> {
    use od_proto::config::{decode_config, PacketReader};
    use od_proto::generated::tlv_schema::{DataExtended, DataExtendedRef};

    let mut reader = PacketReader::new(decode_config(blob).ok()?);
    while let Ok(Some(packet)) = reader.next_packet() {
        if packet.id != DataExtended::<()>::ID {
            continue;
        }
        let view = DataExtendedRef::decode_ref(packet.body).ok()?;
        let field = view.friendly_name();
        let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
        let name = core::str::from_utf8(&field[..end]).ok()?;
        if name.is_empty() || name.len() > MAX_ADVERTISED_NAME_LEN {
            return None;
        }
        let mut bytes = [0u8; MAX_ADVERTISED_NAME_LEN];
        bytes[..name.len()].copy_from_slice(name.as_bytes());
        return Some(FriendlyName {
            bytes,
            len: name.len(),
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_system_power_and_binary_inputs_from_blob() {
        let mut pkts = [0u8; 160];
        let mut pos = 0usize;

        let mut sys = SystemConfig::zeroed();
        sys.set_device_flags(wire::OD_DEVICE_FLAG_PWR_LATCH as u8);
        sys.set_pwr_pin(PIN_UNUSED);
        sys.set_pwr_pin_2(13);
        sys.set_pwr_pin_3(3);
        pkts[pos] = 0;
        pkts[pos + 1] = SystemConfig::<()>::ID;
        pkts[pos + 2..pos + 2 + 22].copy_from_slice(sys.as_bytes());
        pos += 24;

        let mut pwr = PowerOption::zeroed();
        pwr.set_power_mode(wire::PowerMode::Battery as u8);
        pwr.set_capacity_estimator(wire::CapacityEstimator::LithiumPrimary as u8);
        pwr.set_sleep_timeout_ms(40_000);
        pwr.set_battery_sense_pin(0);
        pwr.set_battery_sense_enable_pin(PIN_UNUSED);
        pwr.set_voltage_scaling_factor(2000);
        pwr.set_charge_state_pin(20);
        pkts[pos] = 0;
        pkts[pos + 1] = PowerOption::<()>::ID;
        pkts[pos + 2..pos + 2 + 30].copy_from_slice(pwr.as_bytes());
        pos += 32;

        // Unknown TLV packet (ID 0xFE, 4 bytes) must be ignored gracefully.
        pkts[pos] = 0;
        pkts[pos + 1] = 0xFE;
        pkts[pos + 2..pos + 6].copy_from_slice(&[1, 2, 3, 4]);
        pos += 6;

        let mut blob = [0u8; 256];
        let total_len = 3 + pos + 2;
        blob[0..2].copy_from_slice(&(total_len as u16).to_le_bytes());
        blob[2] = 1;
        blob[3..3 + pos].copy_from_slice(&pkts[..pos]);
        let crc = od_proto::config::config_crc(&blob[..3 + pos]).unwrap();
        blob[3 + pos..total_len].copy_from_slice(&crc.to_le_bytes());
        let parsed = DevicePowerConfig::from_blob(&blob[..total_len]);

        assert!(parsed.has_pwr_latch());
        assert_eq!(parsed.pwr_pin, PIN_UNUSED);
        assert_eq!(parsed.pwr_pin_2, 13);
        assert_eq!(parsed.pwr_pin_3, 3);
        assert_eq!(parsed.sleep_timeout_ms, 40_000);
        assert_eq!(parsed.battery_sense_pin, 0);
        assert_eq!(parsed.charge_state_pin, 20);
        assert_eq!(parsed.voltage_scaling_factor, 2000);
        assert_eq!(parsed.power_mode(), wire::PowerMode::Battery);
        assert_eq!(
            parsed.capacity_estimator(),
            wire::CapacityEstimator::LithiumPrimary
        );
        assert_eq!(parsed.scale_battery_mv(1925), 3850);
    }

    #[test]
    fn scale_battery_mv_handles_zero_and_saturation() {
        let mut cfg = DevicePowerConfig {
            voltage_scaling_factor: 0,
            ..Default::default()
        };
        assert_eq!(cfg.scale_battery_mv(3300), 3300);

        cfg.voltage_scaling_factor = 60_000;
        assert_eq!(cfg.scale_battery_mv(2000), u16::MAX);
    }

    #[test]
    fn non_x4_power_and_latch_helpers_decode_flags() {
        let cfg = DevicePowerConfig {
            device_flags: (wire::OD_DEVICE_FLAG_PWR_PIN
                | wire::OD_DEVICE_FLAG_PWR_PIN_ACTIVE_LOW
                | wire::OD_DEVICE_FLAG_PWR_LATCH_DFF) as u8,
            battery_sense_enable_pin: 7,
            battery_sense_flags: wire::OD_BATTERY_SENSE_FLAG_ENABLE_INVERTED as u8,
            tx_power: 0xFB, // -5 dBm signed
            ..Default::default()
        };
        assert!(cfg.has_pwr_pin());
        assert!(cfg.pwr_pin_active_low());
        assert!(cfg.has_pwr_latch_dff());
        assert!(cfg.has_battery_sense_enable_pin());
        assert!(cfg.battery_sense_enable_inverted());
        assert_eq!(cfg.tx_power_dbm(), -5);
        assert_eq!(DevicePowerConfig::default().tx_power_dbm(), 8);
    }

    #[test]
    fn spi_speed_hz_from_blob_handles_missing_zero_valid_and_clamping() {
        use od_proto::config::encode_config;
        assert_eq!(spi_speed_hz_from_blob(&[], 20_000_000), 20_000_000);
        assert_eq!(spi_speed_hz_from_blob(&[], 500_000), MIN_SPI_SPEED_HZ);

        let mut bus = DataBus::zeroed();
        let mut pkts = [0u8; 64];
        pkts[0] = 0;
        pkts[1] = DataBus::<()>::ID;
        pkts[2..2 + bus.as_bytes().len()].copy_from_slice(bus.as_bytes());
        let mut out = [0u8; 128];

        // Zero bus_speed_hz falls back to default.
        let len0 = encode_config(&pkts[..2 + bus.as_bytes().len()], &mut out).unwrap();
        assert_eq!(spi_speed_hz_from_blob(&out[..len0], 20_000_000), 20_000_000);

        // Explicit 10 MHz.
        bus.set_bus_speed_hz(10_000_000);
        pkts[2..2 + bus.as_bytes().len()].copy_from_slice(bus.as_bytes());
        let len1 = encode_config(&pkts[..2 + bus.as_bytes().len()], &mut out).unwrap();
        assert_eq!(spi_speed_hz_from_blob(&out[..len1], 20_000_000), 10_000_000);

        // Clamped above MAX_SPI_SPEED_HZ and below MIN_SPI_SPEED_HZ.
        bus.set_bus_speed_hz(80_000_000);
        pkts[2..2 + bus.as_bytes().len()].copy_from_slice(bus.as_bytes());
        let len2 = encode_config(&pkts[..2 + bus.as_bytes().len()], &mut out).unwrap();
        assert_eq!(
            spi_speed_hz_from_blob(&out[..len2], 20_000_000),
            MAX_SPI_SPEED_HZ
        );

        bus.set_bus_speed_hz(100_000);
        pkts[2..2 + bus.as_bytes().len()].copy_from_slice(bus.as_bytes());
        let len3 = encode_config(&pkts[..2 + bus.as_bytes().len()], &mut out).unwrap();
        assert_eq!(
            spi_speed_hz_from_blob(&out[..len3], 20_000_000),
            MIN_SPI_SPEED_HZ
        );
    }

    /// Outer config holding one `DataExtended` packet whose `friendly_name` is `name`.
    fn config_with_friendly_name(name: &[u8]) -> ([u8; 512], usize) {
        use od_proto::config::encode_config;
        const FRIENDLY_NAME_OFFSET: usize = 96;
        const HEAD: usize = 2; // packet number, DataExtended id
        let mut packets = [0u8; HEAD + 288];
        packets[1] = 0x2c;
        packets[HEAD + FRIENDLY_NAME_OFFSET..HEAD + FRIENDLY_NAME_OFFSET + name.len()]
            .copy_from_slice(name);
        let mut out = [0u8; 512];
        let len = encode_config(&packets, &mut out).unwrap();
        (out, len)
    }

    fn name_of(name: &[u8]) -> Option<([u8; MAX_ADVERTISED_NAME_LEN], usize)> {
        let (cfg, len) = config_with_friendly_name(name);
        friendly_name(&cfg[..len]).map(|n| (n.bytes, n.len))
    }

    #[test]
    fn friendly_name_is_read_only_when_valid() {
        let (cfg, len) = config_with_friendly_name(b"Bedroom Mono");
        assert_eq!(friendly_name(&cfg[..len]).unwrap().as_str(), "Bedroom Mono");
        assert_eq!(name_of(b""), None);
        assert_eq!(name_of(&[0xff, 0xfe]), None);
        assert_eq!(name_of(&[b'x'; MAX_ADVERTISED_NAME_LEN + 1]), None);
        assert!(name_of(&[b'x'; MAX_ADVERTISED_NAME_LEN]).is_some());
        assert_eq!(friendly_name(&[1, 2, 3]), None);
    }

    #[test]
    fn unset_input_pull_biases_toward_idle_level() {
        let cfg = DevicePowerConfig {
            input_pins: [
                3, 28, 4, PIN_UNUSED, PIN_UNUSED, PIN_UNUSED, PIN_UNUSED, PIN_UNUSED,
            ],
            input_is_used: 0b0000_0111,
            input_invert: 0b0000_0001,
            input_pullups: 0,
            input_pulldowns: 0b0000_0100,
            ..Default::default()
        };
        let (inputs, count) = cfg.resolve_digital_inputs(&[], 47);
        assert_eq!(count, 3);
        // Active-low (inverted) idles high; active-high idles low; explicit pulldown is kept.
        assert_eq!(inputs[0].unwrap().pull, InputPull::Up);
        assert_eq!(inputs[1].unwrap().pull, InputPull::Down);
        assert_eq!(inputs[2].unwrap().pull, InputPull::Down);
    }

    #[test]
    fn resolves_all_eight_digital_inputs_with_conflicts_pulls_and_wake_flag() {
        let cfg = DevicePowerConfig {
            input_pins: [3, 28, 4, 28, 47, 48, PIN_UNUSED, 12],
            input_is_used: 0xFF,
            input_invert: 0b1001_0101,
            input_pullups: 0b0000_0111,
            input_pulldowns: 0b1001_0010, // bit 1 has both -> pullup wins; bit 4 & 7 -> pulldown
            ..Default::default()
        };
        // Reserve pin 12 (input 7); pin 28 is duplicated on input 3; pin 48 > max_pin(47); input 6 is PIN_UNUSED.
        let (inputs, count) = cfg.resolve_digital_inputs(&[12], 47);
        assert_eq!(count, 4);
        assert_eq!(
            inputs[0],
            Some(ResolvedDigitalInput {
                id: 0,
                pin: 3,
                pull: InputPull::Up,
                inverted: true,
                wake_enabled: true,
            })
        );
        assert_eq!(
            inputs[1],
            Some(ResolvedDigitalInput {
                id: 1,
                pin: 28,
                pull: InputPull::Up,
                inverted: false,
                wake_enabled: true,
            })
        );
        assert_eq!(
            inputs[2],
            Some(ResolvedDigitalInput {
                id: 2,
                pin: 4,
                pull: InputPull::Up,
                inverted: true,
                wake_enabled: true,
            })
        );
        assert_eq!(
            inputs[3],
            Some(ResolvedDigitalInput {
                id: 4,
                pin: 47,
                pull: InputPull::Down,
                inverted: true,
                wake_enabled: true,
            })
        );
        assert_eq!(inputs[4], None);

        // OD_SLEEP_FLAG_BUTTON_WAKE_DISABLE disables wake on all resolved inputs.
        let cfg_no_wake = DevicePowerConfig {
            sleep_flags: wire::OD_SLEEP_FLAG_BUTTON_WAKE_DISABLE as u8,
            ..cfg
        };
        assert!(cfg_no_wake.button_wake_disabled());
        let (no_wake_inputs, no_wake_count) = cfg_no_wake.resolve_digital_inputs(&[12], 47);
        assert_eq!(no_wake_count, 4);
        assert!(no_wake_inputs[..no_wake_count]
            .iter()
            .all(|e| !e.unwrap().wake_enabled));
    }

    #[test]
    fn resolves_sleep_hold_pins_battery_source_and_power_latch_modes() {
        // Parse post-2.11 SystemConfig with sleep_hold_pins=[5, 12, 0, 5, 48] and sleep_hold_high=0x01.
        let mut sys_raw = [0u8; SystemConfig::<()>::HEAD_LEN];
        sys_raw[3] = (wire::OD_DEVICE_FLAG_PWR_PIN
            | wire::OD_DEVICE_FLAG_PWR_PIN_ACTIVE_LOW
            | wire::OD_DEVICE_FLAG_PWR_LATCH_DFF) as u8;
        sys_raw[4] = 43; // pwr_pin = P1.11
        sys_raw[5] = 5;
        sys_raw[6] = 12;
        sys_raw[7] = 0; // unused
        sys_raw[8] = 5; // duplicate -> skipped
        sys_raw[9] = 48; // out of range -> skipped
        sys_raw[13] = 0x01; // pin 5 HIGH, pin 12 LOW
        sys_raw[20] = 13; // pwr_pin_2 (D)
        sys_raw[21] = 14; // pwr_pin_3 (CP)

        let mut pkts = [0u8; 64];
        pkts[0] = 0;
        pkts[1] = SystemConfig::<()>::ID;
        pkts[2..2 + sys_raw.len()].copy_from_slice(&sys_raw);
        let mut blob = [0u8; 96];
        let total = 3 + 2 + sys_raw.len() + 2;
        blob[0..2].copy_from_slice(&(total as u16).to_le_bytes());
        blob[2] = 1;
        blob[3..3 + 2 + sys_raw.len()].copy_from_slice(&pkts[..2 + sys_raw.len()]);
        let crc = od_proto::config::config_crc(&blob[..3 + 2 + sys_raw.len()]).unwrap();
        blob[3 + 2 + sys_raw.len()..total].copy_from_slice(&crc.to_le_bytes());

        let parsed = DevicePowerConfig::from_blob(&blob[..total]);
        assert_eq!(
            parsed.power_rail(47),
            Some(PowerRailConfig {
                pin: 43,
                active_low: true,
            })
        );
        assert_eq!(
            parsed.power_latch_mode(47),
            PowerLatchMode::Dff {
                data_pin: 13,
                clock_pin: 14,
            }
        );
        let (holds, hold_count) = parsed.resolve_sleep_hold_pins(&[], 47);
        assert_eq!(hold_count, 2);
        assert_eq!(holds[0], Some(SleepHoldPin { pin: 5, high: true }));
        assert_eq!(
            holds[1],
            Some(SleepHoldPin {
                pin: 12,
                high: false
            })
        );

        // Battery source falls back to InternalVdd when unset or reserved.
        assert_eq!(
            parsed.battery_sense_source(&[], 47),
            BatterySenseSource::InternalVdd
        );
        let mut ext_batt = parsed;
        ext_batt.battery_sense_pin = 2;
        ext_batt.battery_sense_enable_pin = 5;
        ext_batt.battery_sense_flags = wire::OD_BATTERY_SENSE_FLAG_ENABLE_INVERTED as u8;
        assert_eq!(
            ext_batt.battery_sense_source(&[], 47),
            BatterySenseSource::ExternalPin {
                pin: 2,
                enable_pin: Some(5),
                enable_inverted: true,
            }
        );
        // Reserved enable pin drops enable_pin while keeping external sense pin.
        assert_eq!(
            ext_batt.battery_sense_source(&[5], 47),
            BatterySenseSource::ExternalPin {
                pin: 2,
                enable_pin: None,
                enable_inverted: true,
            }
        );
        // Reserved sense pin falls back to InternalVdd.
        assert_eq!(
            ext_batt.battery_sense_source(&[2], 47),
            BatterySenseSource::InternalVdd
        );

        // HoldPin power latch mode.
        let hold_latch = DevicePowerConfig {
            device_flags: wire::OD_DEVICE_FLAG_PWR_LATCH as u8,
            pwr_pin_2: 13,
            pwr_pin_3: 3,
            ..Default::default()
        };
        assert_eq!(
            hold_latch.power_latch_mode(47),
            PowerLatchMode::HoldPin {
                enable_pin: 13,
                button_pin: Some(3),
            }
        );

        // Charger enable (HICHG) + state (/CHG) resolution with polarity & conflict checks.
        let charger = DevicePowerConfig {
            device_flags: wire::OD_DEVICE_FLAG_XIAO_INIT as u8,
            charge_enable_pin: 13,
            charge_state_pin: 17,
            charger_flags: (wire::OD_CHARGER_FLAG_ENABLE_ACTIVE_LOW
                | wire::OD_CHARGER_FLAG_STATE_ACTIVE_LOW) as u8,
            ..Default::default()
        };
        assert!(charger.has_xiao_init());
        assert_eq!(
            charger.charger_config(&[], 47),
            ChargerConfig {
                enable: Some(ChargerPinConfig {
                    pin: 13,
                    active_low: true,
                }),
                state: Some(ChargerPinConfig {
                    pin: 17,
                    active_low: true,
                }),
            }
        );
        // Reserved pin drops only the conflicting pin; identical pins drop state.
        assert_eq!(
            charger.charger_config(&[13], 47),
            ChargerConfig {
                enable: None,
                state: Some(ChargerPinConfig {
                    pin: 17,
                    active_low: true,
                }),
            }
        );
        let colliding = DevicePowerConfig {
            charge_enable_pin: 13,
            charge_state_pin: 13,
            ..Default::default()
        };
        assert_eq!(
            colliding.charger_config(&[], 47),
            ChargerConfig {
                enable: Some(ChargerPinConfig {
                    pin: 13,
                    active_low: false,
                }),
                state: None,
            }
        );
    }
}
