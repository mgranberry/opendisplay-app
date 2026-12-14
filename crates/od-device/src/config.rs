//! Config-driven power, pin-latch, and input settings parsed from OpenDisplay TLVs.

use od_proto::config::FlexEnvelope;
use od_proto::generated::tlv_schema::{BinaryInputs, DataBus, PowerOption, SystemConfig};
use od_proto::generated::wire_constants as wire;

/// Sentinel pin number indicating an unused GPIO in OpenDisplay config TLVs.
pub const PIN_UNUSED: u8 = 0xFF;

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

/// Hardware-agnostic power, battery, USB-sense, and binary-input settings
/// extracted from the active OpenDisplay Flex config blob.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DevicePowerConfig {
    pub device_flags: u8,
    pub pwr_pin: u8,
    pub pwr_pin_2: u8,
    pub pwr_pin_3: u8,
    pub power_mode: u8,
    pub sleep_timeout_ms: u16,
    pub deep_sleep_time_seconds: u16,
    pub min_wake_time_seconds: u16,
    pub tx_power: u8,
    pub battery_sense_pin: u8,
    pub battery_sense_enable_pin: u8,
    pub battery_sense_flags: u8,
    pub voltage_scaling_factor: u16,
    pub charge_state_pin: u8,
    pub input_pins: [u8; 8],
    pub input_is_used: u8,
    pub input_invert: u8,
    pub input_pullups: u8,
}

impl Default for DevicePowerConfig {
    fn default() -> Self {
        Self {
            device_flags: 0,
            pwr_pin: PIN_UNUSED,
            pwr_pin_2: PIN_UNUSED,
            pwr_pin_3: PIN_UNUSED,
            power_mode: wire::PowerMode::Battery as u8,
            sleep_timeout_ms: 0,
            deep_sleep_time_seconds: 0,
            min_wake_time_seconds: 0,
            tx_power: 0,
            battery_sense_pin: PIN_UNUSED,
            battery_sense_enable_pin: PIN_UNUSED,
            battery_sense_flags: 0,
            voltage_scaling_factor: 1000,
            charge_state_pin: PIN_UNUSED,
            input_pins: [PIN_UNUSED; 8],
            input_is_used: 0,
            input_invert: 0,
            input_pullups: 0,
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
        }

        if let Ok(Some(pwr)) = tlvs.get::<PowerOption<&[u8; 30]>>() {
            cfg.power_mode = pwr.power_mode();
            cfg.sleep_timeout_ms = pwr.sleep_timeout_ms();
            cfg.deep_sleep_time_seconds = pwr.deep_sleep_time_seconds();
            cfg.min_wake_time_seconds = pwr.min_wake_time_seconds();
            cfg.tx_power = pwr.tx_power();
            cfg.battery_sense_pin = pwr.battery_sense_pin();
            cfg.battery_sense_enable_pin = pwr.battery_sense_enable_pin();
            cfg.battery_sense_flags = pwr.battery_sense_flags();
            cfg.voltage_scaling_factor = pwr.voltage_scaling_factor();
            cfg.charge_state_pin = pwr.charge_state_pin();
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
        }

        cfg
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

    /// Returns `true` when `battery_sense_enable_pin` is configured.
    pub const fn has_battery_sense_enable_pin(&self) -> bool {
        self.battery_sense_enable_pin != PIN_UNUSED
    }

    /// Returns `true` when `OD_BATTERY_SENSE_FLAG_ENABLE_INVERTED` is set.
    pub const fn battery_sense_enable_inverted(&self) -> bool {
        (self.battery_sense_flags & (wire::OD_BATTERY_SENSE_FLAG_ENABLE_INVERTED as u8)) != 0
    }

    /// Configured TX power in dBm, defaulting to `8` when `tx_power == 0`.
    pub const fn tx_power_dbm(&self) -> i8 {
        if self.tx_power != 0 {
            self.tx_power as i8
        } else {
            8
        }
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
}
