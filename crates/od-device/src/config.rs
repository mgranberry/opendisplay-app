//! Config-driven power, pin-latch, and input settings parsed from OpenDisplay TLVs.

use od_proto::config::{decode_config, FlexEnvelope, PacketReader};
use od_proto::generated::tlv_schema::{
    BinaryInputs, DataBus, DataBusRef, DisplayConfig, LedConfig, LedConfigRef, ManufacturerData,
    PassiveBuzzer, PassiveBuzzerRef, PowerOption, SystemConfig,
};
use od_proto::generated::wire_constants as wire;

/// Sentinel pin number indicating an unused GPIO in OpenDisplay config TLVs.
pub const PIN_UNUSED: u8 = 0xFF;

/// Fixed-capacity `no_std` set of reserved GPIO pin numbers (`OD-192`), replacing
/// ad-hoc board `reserved_pins` arrays so FlexTLV conflict-resolution order is
/// identical across nRF52, ESP32, and future board crates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinReservationSet<const N: usize> {
    pins: [u8; N],
    len: usize,
}

impl<const N: usize> Default for PinReservationSet<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> PinReservationSet<N> {
    /// Creates an empty reservation set.
    pub const fn new() -> Self {
        Self {
            pins: [PIN_UNUSED; N],
            len: 0,
        }
    }

    /// Returns the number of reserved pins.
    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when no pins are reserved.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns the reserved pins as a contiguous slice.
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.pins[..self.len]
    }

    /// Returns `true` if `pin` is already reserved.
    #[inline]
    pub const fn contains(&self, pin: u8) -> bool {
        let mut i = 0usize;
        while i < self.len {
            if self.pins[i] == pin {
                return true;
            }
            i += 1;
        }
        false
    }

    /// Returns `true` if any pin in `pins` is already reserved.
    #[inline]
    pub const fn any_reserved(&self, pins: &[u8]) -> bool {
        let mut i = 0usize;
        while i < pins.len() {
            if self.contains(pins[i]) {
                return true;
            }
            i += 1;
        }
        false
    }

    /// Reserves `pin` if not [`PIN_UNUSED`], not already present, and capacity remains.
    /// Returns `true` if newly inserted.
    pub fn reserve(&mut self, pin: u8) -> bool {
        if pin == PIN_UNUSED || self.contains(pin) || self.len >= N {
            return false;
        }
        self.pins[self.len] = pin;
        self.len += 1;
        true
    }

    /// Reserves every pin in `pins` (ignoring [`PIN_UNUSED`] and duplicates).
    pub fn reserve_all(&mut self, pins: &[u8]) {
        let mut i = 0usize;
        while i < pins.len() {
            let _ = self.reserve(pins[i]);
            i += 1;
        }
    }

    /// Reserves `pin` only if it is not currently reserved and returns `true` if claimed.
    #[inline]
    pub fn try_claim(&mut self, pin: u8) -> bool {
        if pin == PIN_UNUSED || self.contains(pin) {
            return false;
        }
        self.reserve(pin)
    }
}

pub use miser::sleep_plan::{MAX_DIGITAL_INPUTS, MAX_SLEEP_HOLD_PINS};

// Post-2.11 `SystemConfig` (0x01) additive fields stored inside bytes 5..14
// (`Firmware_Unified` `od_sleep_hold.h`: 0 or 0xFF means unused entry).
const SYSTEM_CONFIG_SLEEP_HOLD_PINS_OFFSET: usize = 5;
const SYSTEM_CONFIG_SLEEP_HOLD_HIGH_OFFSET: usize = 13;

/// Minimum allowed SPI bus frequency (Hz) when reading `DataBus` config.
pub const MIN_SPI_SPEED_HZ: u32 = 1_000_000;
/// Maximum allowed SPI bus frequency (Hz) when reading `DataBus` config.
pub const MAX_SPI_SPEED_HZ: u32 = 40_000_000;

struct SpiDataBuses {
    spi: Option<DataBus<[u8; 30]>>,
    legacy: Option<DataBus<[u8; 30]>>,
}

/// Find the SPI `DataBus` (`0x24`, `bus_type == OD_BUS_TYPE_SPI`) and optional
/// legacy unspecified (`bus_type == 0`) `DataBus` in a validated FlexTLV blob.
/// Never treats an I2C `DataBus` (`bus_type == OD_BUS_TYPE_I2C`) as SPI.
fn find_spi_data_buses(blob: &[u8]) -> SpiDataBuses {
    let mut found = SpiDataBuses {
        spi: None,
        legacy: None,
    };
    let Ok(payload) = decode_config(blob) else {
        return found;
    };
    let mut reader = PacketReader::new(payload);
    while let Ok(Some(pkt)) = reader.next_packet() {
        if pkt.id != DataBus::<()>::ID {
            continue;
        }
        let Ok(bus) = DataBusRef::decode_ref(pkt.body) else {
            continue;
        };
        let btype = bus.bus_type();
        if btype == wire::OD_BUS_TYPE_SPI as u8 {
            if found.spi.is_none() {
                found.spi = Some(bus.to_owned_packet());
            }
        } else if btype == 0 && found.legacy.is_none() {
            found.legacy = Some(bus.to_owned_packet());
        }
    }
    found
}

/// Extracts the SPI bus frequency in Hz from a Flex `DataBus` (`0x24`) TLV,
/// preferring `bus_type == OD_BUS_TYPE_SPI` over unspecified (`0`) and ignoring
/// I2C buses (`OD_BUS_TYPE_I2C`). Falls back to `default_hz` when missing or
/// zero, clamped to `[MIN_SPI_SPEED_HZ, MAX_SPI_SPEED_HZ]`.
pub fn spi_speed_hz_from_blob(blob: &[u8], default_hz: u32) -> u32 {
    let fallback = default_hz.clamp(MIN_SPI_SPEED_HZ, MAX_SPI_SPEED_HZ);
    let buses = find_spi_data_buses(blob);
    let hz = buses
        .spi
        .map(|b| b.bus_speed_hz())
        .filter(|&v| v != 0)
        .or_else(|| buses.legacy.map(|b| b.bus_speed_hz()).filter(|&v| v != 0))
        .unwrap_or(0);
    if hz == 0 {
        fallback
    } else {
        hz.clamp(MIN_SPI_SPEED_HZ, MAX_SPI_SPEED_HZ)
    }
}

/// Board-default fallback SPI and EPD control pinout used only when the active
/// FlexTLV blob omits `DisplayConfig` or declares invalid/conflicting pins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayBusDefaults {
    pub sck: u8,
    pub mosi: u8,
    pub miso: Option<u8>,
    pub cs: u8,
    pub cs2: Option<u8>,
    pub dc: u8,
    pub rst: u8,
    pub busy: u8,
    pub speed_hz: u32,
}

/// Reason a FlexTLV `DisplayConfig` (`0x20`) + `DataBus` (`0x24`) pinout was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayBusError {
    /// FlexTLV envelope is invalid or contains no `DisplayConfig` (`0x20`).
    MissingDisplayConfig,
    /// One or more required pins (`sck`, `mosi`, `cs`, `dc`, `rst`, `busy`) is `PIN_UNUSED`.
    MissingRequiredPin,
    /// A configured pin exceeds the target chip's `max_pin`.
    PinOutOfRange(u8),
    /// A configured pin collides with a non-assignable hardware-reserved pin.
    PinReserved(u8),
    /// Two active SPI/EPD signals were assigned the same GPIO number.
    DuplicatePin(u8),
}

/// Validated, conflict-free SPI and EPD control pinout resolved from FlexTLV
/// (`DisplayConfig` `0x20` + `DataBus` `0x24`), or board defaults on fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedDisplayBus {
    pub sck: u8,
    pub mosi: u8,
    pub miso: Option<u8>,
    pub cs: u8,
    pub cs2: Option<u8>,
    pub dc: u8,
    pub rst: u8,
    pub busy: u8,
    pub speed_hz: u32,
    /// `true` when pins were resolved from the active FlexTLV blob rather than board defaults.
    pub from_config: bool,
}

impl ResolvedDisplayBus {
    /// Resolve and strictly validate SPI (`sck`, `mosi`, optional `miso`, `speed_hz`)
    /// and EPD control (`cs`, optional `cs2`, `dc`, `rst`, `busy`) pins from a FlexTLV
    /// config blob (`DisplayConfig` `0x20` + optional `DataBus` `0x24`).
    ///
    /// - `cs_pin_2 == PIN_UNUSED` or `cs_pin_2 == cs_pin` is treated as single-CS (`cs2 = None`),
    ///   matching upstream `Firmware_Unified`.
    /// - A `DataBus` with `bus_type == OD_BUS_TYPE_SPI` may supply `bus_speed_hz`, optional
    ///   `miso` (`pin_3`), and fallback `sck`/`mosi` (`pin_1`/`pin_2`) when `DisplayConfig`
    ///   leaves `clk_pin`/`data_pin` as `PIN_UNUSED`. A speed-only SPI `DataBus` whose
    ///   `pin_1..=pin_3` are all `0` leaves pins unset so GPIO 0 is not falsely claimed.
    pub fn try_from_blob(
        blob: &[u8],
        reserved_pins: &[u8],
        max_pin: u8,
        default_speed_hz: u32,
    ) -> Result<Self, DisplayBusError> {
        let env = FlexEnvelope::parse(blob).map_err(|_| DisplayBusError::MissingDisplayConfig)?;
        let disp = env
            .tlvs()
            .get::<DisplayConfig<&[u8; 46]>>()
            .ok()
            .flatten()
            .ok_or(DisplayBusError::MissingDisplayConfig)?;

        let buses = find_spi_data_buses(blob);
        let spi_pins_present = buses
            .spi
            .filter(|b| !(b.pin_1() == 0 && b.pin_2() == 0 && b.pin_3() == 0));

        let sck = if disp.clk_pin() != PIN_UNUSED {
            disp.clk_pin()
        } else {
            spi_pins_present.map_or(PIN_UNUSED, |b| b.pin_1())
        };
        let mosi = if disp.data_pin() != PIN_UNUSED {
            disp.data_pin()
        } else {
            spi_pins_present.map_or(PIN_UNUSED, |b| b.pin_2())
        };
        let miso = spi_pins_present
            .map(|b| b.pin_3())
            .filter(|&p| p != PIN_UNUSED);

        let cs = disp.cs_pin();
        let cs2 = {
            let raw = disp.cs_pin_2();
            // Treat `0xFF` (`PIN_UNUSED`), `0` (legacy pre-v1.4 `reserved_pin_2 = 0` /
            // zero-initialized `DisplayConfig` default in upstream Python/JS codecs), and
            // `cs_pin_2 == cs_pin` as single-CS (`None`) so pin 0 (e.g. ESP32-C3 `ADC1_CH0`
            // battery sense) is never erroneously claimed as a second chip-select.
            if raw != PIN_UNUSED && raw != 0 && raw != cs {
                Some(raw)
            } else {
                None
            }
        };
        let dc = disp.dc_pin();
        let rst = disp.reset_pin();
        let busy = disp.busy_pin();

        let required = [sck, mosi, cs, dc, rst, busy];
        for pin in required {
            if pin == PIN_UNUSED {
                return Err(DisplayBusError::MissingRequiredPin);
            }
            if pin > max_pin {
                return Err(DisplayBusError::PinOutOfRange(pin));
            }
            if reserved_pins.contains(&pin) {
                return Err(DisplayBusError::PinReserved(pin));
            }
        }
        for pin in [cs2, miso].into_iter().flatten() {
            if pin > max_pin {
                return Err(DisplayBusError::PinOutOfRange(pin));
            }
            if reserved_pins.contains(&pin) {
                return Err(DisplayBusError::PinReserved(pin));
            }
        }

        // Reject any duplicate GPIO assignment across all active SPI/EPD pins.
        let mut active = [0u8; 8];
        let mut count = 0usize;
        for pin in required {
            if active[..count].contains(&pin) {
                return Err(DisplayBusError::DuplicatePin(pin));
            }
            active[count] = pin;
            count += 1;
        }
        for pin in [cs2, miso].into_iter().flatten() {
            if active[..count].contains(&pin) {
                return Err(DisplayBusError::DuplicatePin(pin));
            }
            active[count] = pin;
            count += 1;
        }

        let fallback = default_speed_hz.clamp(MIN_SPI_SPEED_HZ, MAX_SPI_SPEED_HZ);
        let raw_hz = buses
            .spi
            .map(|b| b.bus_speed_hz())
            .filter(|&v| v != 0)
            .or_else(|| buses.legacy.map(|b| b.bus_speed_hz()).filter(|&v| v != 0))
            .unwrap_or(0);
        let speed_hz = if raw_hz == 0 {
            fallback
        } else {
            raw_hz.clamp(MIN_SPI_SPEED_HZ, MAX_SPI_SPEED_HZ)
        };

        Ok(Self {
            sck,
            mosi,
            miso,
            cs,
            cs2,
            dc,
            rst,
            busy,
            speed_hz,
            from_config: true,
        })
    }

    /// Resolve SPI and EPD control pins from `blob`, falling back to `defaults`
    /// when `DisplayConfig` is absent or contains invalid/conflicting pins.
    pub fn from_blob_or_default(
        blob: &[u8],
        reserved_pins: &[u8],
        max_pin: u8,
        defaults: DisplayBusDefaults,
    ) -> Self {
        match Self::try_from_blob(blob, reserved_pins, max_pin, defaults.speed_hz) {
            Ok(resolved) => resolved,
            Err(_) => Self {
                sck: defaults.sck,
                mosi: defaults.mosi,
                miso: defaults.miso,
                cs: defaults.cs,
                cs2: defaults.cs2,
                dc: defaults.dc,
                rst: defaults.rst,
                busy: defaults.busy,
                speed_hz: spi_speed_hz_from_blob(blob, defaults.speed_hz),
                from_config: false,
            },
        }
    }

    /// Return all active SPI and EPD GPIO numbers (`6..=8` entries) so callers
    /// can add them to `reserved_pins` before resolving battery, charger, or button pins.
    pub fn used_pins(&self) -> ([u8; 8], usize) {
        let mut pins = [PIN_UNUSED; 8];
        pins[0] = self.sck;
        pins[1] = self.mosi;
        pins[2] = self.cs;
        pins[3] = self.dc;
        pins[4] = self.rst;
        pins[5] = self.busy;
        let mut len = 6usize;
        if let Some(cs2) = self.cs2 {
            pins[len] = cs2;
            len += 1;
        }
        if let Some(miso) = self.miso {
            pins[len] = miso;
            len += 1;
        }
        (pins, len)
    }
}

pub use miser::sleep_plan::{
    BatterySenseSource, ChargerConfig, ChargerPinConfig, InputPull, PowerLatchMode,
    PowerRailConfig, ResolvedDigitalInput, SleepHoldPin, WakePinKind,
};

/// Result of atomically resolving and reserving power rail, charger, and power-latch pins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedPowerPins {
    pub rail_cfg: Option<PowerRailConfig>,
    pub charger_cfg: ChargerConfig,
    /// Claimed `HoldPin` enable pin (if `PowerLatchMode::HoldPin` was configured and unclaimed).
    pub hold_latch_pin: Option<u8>,
    /// Claimed `HoldPin` button pin (if `PowerLatchMode::HoldPin` was configured and unclaimed).
    pub hold_button_pin: Option<u8>,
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

/// Default BLE TX power (dBm) used when no `PowerOption` (`0x04`) TLV is present.
pub const DEFAULT_TX_POWER_DBM: i8 = 8;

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
            tx_power: DEFAULT_TX_POWER_DBM as u8,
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

    /// Configured BLE TX power in signed dBm (`0` = `0 dBm`, `0xFF` = `-1 dBm`, etc.).
    /// Defaults to [`DEFAULT_TX_POWER_DBM`] (`+8 dBm`) only when no `PowerOption` TLV is present.
    pub const fn tx_power_dbm(&self) -> i8 {
        self.tx_power as i8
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

    /// Atomically resolve and reserve power rail, charger, and power-latch pins,
    /// invoking `drive_pin(pin, high)` to park switched power rails inactive and
    /// initialize D-flip-flop latch pins only when both `data_pin` and `clock_pin`
    /// are unreserved.
    pub fn resolve_power_pins<const N: usize>(
        &self,
        reserved_pins: &mut PinReservationSet<N>,
        max_pin: u8,
        mut drive_pin: impl FnMut(u8, bool),
    ) -> ResolvedPowerPins {
        let rail_cfg = self
            .power_rail(max_pin)
            .filter(|r| !reserved_pins.contains(r.pin));
        if let Some(rail) = rail_cfg {
            drive_pin(rail.pin, rail.active_low);
            reserved_pins.reserve(rail.pin);
        }
        let charger_cfg = self.charger_config(reserved_pins.as_slice(), max_pin);
        if let Some(en) = charger_cfg.enable {
            reserved_pins.reserve(en.pin);
        }
        if let Some(st) = charger_cfg.state {
            reserved_pins.reserve(st.pin);
        }

        let (hold_latch_pin, hold_button_pin) = match self.power_latch_mode(max_pin) {
            PowerLatchMode::None => (None, None),
            PowerLatchMode::HoldPin {
                enable_pin,
                button_pin,
            } => {
                let latch = reserved_pins.try_claim(enable_pin).then_some(enable_pin);
                let btn = button_pin.filter(|&p| reserved_pins.try_claim(p));
                (latch, btn)
            }
            PowerLatchMode::Dff {
                data_pin,
                clock_pin,
            } => {
                if !reserved_pins.contains(data_pin) && !reserved_pins.contains(clock_pin) {
                    drive_pin(data_pin, true);
                    drive_pin(clock_pin, false);
                    reserved_pins.reserve(data_pin);
                    reserved_pins.reserve(clock_pin);
                }
                (None, None)
            }
        };

        ResolvedPowerPins {
            rail_cfg,
            charger_cfg,
            hold_latch_pin,
            hold_button_pin,
        }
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
                wake_kind: WakePinKind::UnconditionalExternal,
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

/// Parsed `LedConfig` (`0x21`) hardware descriptor for one LED instance (`OD-199`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedLedConfig {
    pub instance: u8,
    pub led_type: u8,
    /// GPIO pin numbers `[led_1_r, led_2_g, led_3_b, led_4]` (`PIN_UNUSED` when absent).
    pub pins: [u8; 4],
    /// Bitmask of `OD_LED_FLAG_*` invert/behavior flags.
    pub flags: u8,
}

impl ResolvedLedConfig {
    /// Returns `true` if channel `idx` (`0..4`) is active-low (`OD_LED_FLAG_LED{1..4}_INVERT`).
    #[inline]
    pub const fn is_inverted(&self, idx: usize) -> bool {
        idx < 4 && (self.flags & (1u8 << idx)) != 0
    }

    /// Returns `true` if at least one LED pin is configured (`!= PIN_UNUSED`).
    #[inline]
    pub const fn has_any_pin(&self) -> bool {
        self.pins[0] != PIN_UNUSED
            || self.pins[1] != PIN_UNUSED
            || self.pins[2] != PIN_UNUSED
            || self.pins[3] != PIN_UNUSED
    }
}

/// Finds the `LedConfig` (`0x21`) TLV matching `instance` with at least one usable pin.
pub fn find_led_config(blob: &[u8], instance: u8) -> Option<ResolvedLedConfig> {
    let payload = decode_config(blob).ok()?;
    let mut reader = PacketReader::new(payload);
    while let Ok(Some(pkt)) = reader.next_packet() {
        if pkt.id != LedConfig::<()>::ID {
            continue;
        }
        let Ok(led) = LedConfigRef::decode_ref(pkt.body) else {
            continue;
        };
        if led.instance_number() != instance {
            continue;
        }
        let resolved = ResolvedLedConfig {
            instance,
            led_type: led.led_type(),
            pins: [led.led_1_r(), led.led_2_g(), led.led_3_b(), led.led_4()],
            flags: led.led_flags(),
        };
        if resolved.has_any_pin() {
            return Some(resolved);
        }
    }
    None
}

/// Parsed `PassiveBuzzer` (`0x29`) hardware descriptor for one buzzer instance (`OD-199`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedBuzzerConfig {
    pub instance: u8,
    pub drive_pin: u8,
    pub enable_pin: u8,
    pub flags: u8,
    pub duty_percent: u8,
}

/// Finds the `PassiveBuzzer` (`0x29`) TLV matching `instance` with a valid `drive_pin`.
pub fn find_buzzer_config(blob: &[u8], instance: u8) -> Option<ResolvedBuzzerConfig> {
    let payload = decode_config(blob).ok()?;
    let mut reader = PacketReader::new(payload);
    while let Ok(Some(pkt)) = reader.next_packet() {
        if pkt.id != PassiveBuzzer::<()>::ID {
            continue;
        }
        let Ok(buz) = PassiveBuzzerRef::decode_ref(pkt.body) else {
            continue;
        };
        if buz.instance_number() != instance || buz.drive_pin() == PIN_UNUSED {
            continue;
        }
        return Some(ResolvedBuzzerConfig {
            instance,
            drive_pin: buz.drive_pin(),
            enable_pin: buz.enable_pin(),
            flags: buz.flags(),
            duty_percent: buz.duty_percent(),
        });
    }
    None
}

/// Returns `true` when the FlexTLV `ManufacturerData` (`0x02`) packet marks the
/// configuration read-only (`OD_FW_FLAG_CONFIG_READ_ONLY`).
pub fn is_config_read_only(blob: &[u8]) -> bool {
    let Ok(env) = FlexEnvelope::parse(blob) else {
        return false;
    };
    let Ok(Some(mfr)) = env.tlvs().get::<ManufacturerData>() else {
        return false;
    };
    (mfr.firmware_flags() & (wire::OD_FW_FLAG_CONFIG_READ_ONLY as u8)) != 0
}

/// Builds a factory-default FlexTLV config blob that preserves the active
/// `SecurityConfig` (`0x27`) TLV when the device is currently locked/claimed
/// (`CMD_CONFIG_CLEAR`, `OD-199`).
///
/// Returns `Ok(None)` when `active_blob` is not locked (caller should clear/erase
/// persisted slots normally), `Ok(Some(len))` when a merged blob was written to
/// `out[..len]`, or `Err(())` if `default_blob` / `active_blob` is malformed or
/// `out` is too small.
pub fn build_factory_config_preserving_security(
    default_blob: &[u8],
    active_blob: &[u8],
    out: &mut [u8],
) -> Result<Option<usize>, od_proto::config::ConfigError> {
    if !crate::security::DeviceSecurityConfig::from_blob(active_blob).is_locked() {
        return Ok(None);
    }
    let active_env = FlexEnvelope::parse(active_blob)?;
    let sec_pkt = active_env
        .tlvs()
        .get::<od_proto::generated::tlv_schema::SecurityConfig>()?
        .ok_or(od_proto::config::ConfigError::InvalidBody)?;

    let default_payload = decode_config(default_blob)?;
    let mut builder = od_proto::config::FlexBuilder::new(out)?;
    let mut sec_written = false;
    let mut reader = PacketReader::new(default_payload);
    while let Ok(Some(pkt)) = reader.next_packet() {
        if pkt.id == od_proto::generated::tlv_schema::SecurityConfig::<()>::ID {
            continue;
        }
        // Emit fixed-size `0x27` SecurityConfig before any extended (`>= 0xA0`)
        // drive packets so FlexBuilder preserves canonical packet order.
        if !sec_written && pkt.id >= od_proto::config::LENGTH_PREFIXED_PACKET_ID {
            builder.push(&sec_pkt)?;
            sec_written = true;
        }
        builder.push_raw(pkt.id, pkt.body)?;
    }
    if !sec_written {
        builder.push(&sec_pkt)?;
    }
    let finished = builder.finish()?;
    Ok(Some(finished.len()))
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
    fn tx_power_honors_zero_and_signed_values_and_defaults_only_when_absent() {
        use od_proto::config::encode_config;

        // Absent PowerOption TLV falls back to DEFAULT_TX_POWER_DBM (+8 dBm).
        assert_eq!(DevicePowerConfig::from_blob(&[]).tx_power_dbm(), 8);

        for (raw, expected) in [
            (0u8, 0i8),
            (4u8, 4i8),
            (8u8, 8i8),
            (0xFFu8, -1i8),
            (0xFCu8, -4i8),
        ] {
            let mut pwr = PowerOption::zeroed();
            pwr.set_tx_power(raw);
            let mut pkts = [0u8; 64];
            pkts[0] = 0;
            pkts[1] = PowerOption::<()>::ID;
            pkts[2..2 + pwr.as_bytes().len()].copy_from_slice(pwr.as_bytes());
            let mut out = [0u8; 128];
            let len = encode_config(&pkts[..2 + pwr.as_bytes().len()], &mut out).unwrap();
            assert_eq!(
                DevicePowerConfig::from_blob(&out[..len]).tx_power_dbm(),
                expected,
                "raw tx_power={raw:#04x}"
            );
        }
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
                wake_kind: WakePinKind::UnconditionalExternal,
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
                wake_kind: WakePinKind::UnconditionalExternal,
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
                wake_kind: WakePinKind::UnconditionalExternal,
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
                wake_kind: WakePinKind::UnconditionalExternal,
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

    fn encode_packets_for_test(packets: &[(u8, &[u8])]) -> ([u8; 256], usize) {
        use od_proto::config::encode_config;
        let mut raw = [0u8; 224];
        let mut pos = 0usize;
        for (idx, (id, body)) in packets.iter().enumerate() {
            raw[pos] = idx as u8;
            raw[pos + 1] = *id;
            raw[pos + 2..pos + 2 + body.len()].copy_from_slice(body);
            pos += 2 + body.len();
        }
        let mut out = [0u8; 256];
        let len = encode_config(&raw[..pos], &mut out).unwrap();
        (out, len)
    }

    #[test]
    fn resolves_display_bus_single_and_dual_cs_and_spi_data_bus() {
        let mut disp = DisplayConfig::zeroed();
        disp.set_clk_pin(45);
        disp.set_data_pin(47);
        disp.set_cs_pin(44);
        disp.set_cs_pin_2(PIN_UNUSED);
        disp.set_dc_pin(31);
        disp.set_reset_pin(15);
        disp.set_busy_pin(29);

        let (blob, len) = encode_packets_for_test(&[(DisplayConfig::<()>::ID, disp.as_bytes())]);
        let res =
            ResolvedDisplayBus::try_from_blob(&blob[..len], &[0, 1, 9, 10, 18], 47, 8_000_000)
                .unwrap();
        assert_eq!(
            res,
            ResolvedDisplayBus {
                sck: 45,
                mosi: 47,
                miso: None,
                cs: 44,
                cs2: None,
                dc: 31,
                rst: 15,
                busy: 29,
                speed_hz: 8_000_000,
                from_config: true,
            }
        );
        let (used, used_len) = res.used_pins();
        assert_eq!(used_len, 6);
        assert_eq!(&used[..used_len], &[45, 47, 44, 31, 15, 29]);

        // Dual-CS (13.3" EL133UF1 Spectra 6) + I2C bus (must be ignored) + SPI DataBus with MISO & 12 MHz.
        disp.set_cs_pin_2(46);
        let mut i2c = DataBus::zeroed();
        i2c.set_bus_type(wire::OD_BUS_TYPE_I2C as u8);
        i2c.set_pin_1(4);
        i2c.set_pin_2(5);
        i2c.set_bus_speed_hz(100_000);

        let mut spi = DataBus::zeroed();
        spi.set_bus_type(wire::OD_BUS_TYPE_SPI as u8);
        spi.set_pin_1(45);
        spi.set_pin_2(47);
        spi.set_pin_3(42); // optional MISO
        spi.set_bus_speed_hz(12_000_000);

        let (blob2, len2) = encode_packets_for_test(&[
            (DisplayConfig::<()>::ID, disp.as_bytes()),
            (DataBus::<()>::ID, i2c.as_bytes()),
            (DataBus::<()>::ID, spi.as_bytes()),
        ]);
        let res2 =
            ResolvedDisplayBus::try_from_blob(&blob2[..len2], &[0, 1, 9, 10, 18], 47, 8_000_000)
                .unwrap();
        assert_eq!(res2.cs2, Some(46));
        assert_eq!(res2.miso, Some(42));
        assert_eq!(res2.speed_hz, 12_000_000);
        let (used2, used2_len) = res2.used_pins();
        assert_eq!(used2_len, 8);
        assert_eq!(&used2[..used2_len], &[45, 47, 44, 31, 15, 29, 46, 42]);

        // `cs_pin_2 == cs_pin` is treated as single-CS (`None`), matching upstream Firmware_Unified.
        disp.set_cs_pin_2(44);
        let (blob3, len3) = encode_packets_for_test(&[(DisplayConfig::<()>::ID, disp.as_bytes())]);
        let res3 =
            ResolvedDisplayBus::try_from_blob(&blob3[..len3], &[0, 1, 9, 10, 18], 47, 8_000_000)
                .unwrap();
        assert_eq!(res3.cs2, None);

        // Legacy pre-v1.4 `cs_pin_2 == 0` (`reserved_pin_2 = 0`) is also treated as single-CS
        // so it cannot steal GPIO0 (e.g. Xteink X4 battery ADC1_CH0).
        disp.set_cs_pin_2(0);
        let (blob3b, len3b) =
            encode_packets_for_test(&[(DisplayConfig::<()>::ID, disp.as_bytes())]);
        let res3b = ResolvedDisplayBus::try_from_blob(&blob3b[..len3b], &[18, 19], 21, 8_000_000)
            .unwrap_err();
        assert_eq!(res3b, DisplayBusError::PinOutOfRange(45));
        let mut x4_disp = DisplayConfig::zeroed();
        x4_disp.set_clk_pin(8);
        x4_disp.set_data_pin(10);
        x4_disp.set_cs_pin(21);
        x4_disp.set_cs_pin_2(0);
        x4_disp.set_dc_pin(4);
        x4_disp.set_reset_pin(5);
        x4_disp.set_busy_pin(6);
        let (blob3c, len3c) =
            encode_packets_for_test(&[(DisplayConfig::<()>::ID, x4_disp.as_bytes())]);
        let res3c =
            ResolvedDisplayBus::try_from_blob(&blob3c[..len3c], &[18, 19], 21, 20_000_000).unwrap();
        assert_eq!(res3c.cs2, None);
        let (used3c, used3c_len) = res3c.used_pins();
        assert!(!used3c[..used3c_len].contains(&0));
        disp.set_cs_pin_2(44);

        // Speed-only SPI DataBus (pin_1..=pin_3 all 0) must not claim GPIO 0 as MISO.
        let mut speed_only_spi = DataBus::zeroed();
        speed_only_spi.set_bus_type(wire::OD_BUS_TYPE_SPI as u8);
        speed_only_spi.set_bus_speed_hz(16_000_000);
        let (blob4, len4) = encode_packets_for_test(&[
            (DisplayConfig::<()>::ID, disp.as_bytes()),
            (DataBus::<()>::ID, speed_only_spi.as_bytes()),
        ]);
        let res4 =
            ResolvedDisplayBus::try_from_blob(&blob4[..len4], &[0, 1, 9, 10, 18], 47, 8_000_000)
                .unwrap();
        assert_eq!(res4.miso, None);
        assert_eq!(res4.speed_hz, 16_000_000);

        // Fallback SCK/MOSI from SPI DataBus when DisplayConfig leaves clk_pin/data_pin as 0xFF.
        disp.set_clk_pin(PIN_UNUSED);
        disp.set_data_pin(PIN_UNUSED);
        let (blob5, len5) = encode_packets_for_test(&[
            (DisplayConfig::<()>::ID, disp.as_bytes()),
            (DataBus::<()>::ID, spi.as_bytes()),
        ]);
        let res5 =
            ResolvedDisplayBus::try_from_blob(&blob5[..len5], &[0, 1, 9, 10, 18], 47, 8_000_000)
                .unwrap();
        assert_eq!(res5.sck, 45);
        assert_eq!(res5.mosi, 47);
        assert_eq!(res5.miso, Some(42));
    }

    #[test]
    fn display_bus_rejects_invalid_reserved_and_conflicting_pins() {
        let defaults = DisplayBusDefaults {
            sck: 8,
            mosi: 10,
            miso: Some(7),
            cs: 21,
            cs2: None,
            dc: 4,
            rst: 5,
            busy: 6,
            speed_hz: 20_000_000,
        };
        let reserved = &[18u8, 19];

        // Empty/corrupt blob -> MissingDisplayConfig; from_blob_or_default falls back.
        assert_eq!(
            ResolvedDisplayBus::try_from_blob(&[], reserved, 21, 20_000_000),
            Err(DisplayBusError::MissingDisplayConfig)
        );
        let fb = ResolvedDisplayBus::from_blob_or_default(&[], reserved, 21, defaults);
        assert!(!fb.from_config);
        assert_eq!(fb.sck, 8);
        assert_eq!(fb.cs, 21);

        let mut disp = DisplayConfig::zeroed();
        disp.set_clk_pin(8);
        disp.set_data_pin(10);
        disp.set_cs_pin(21);
        disp.set_cs_pin_2(PIN_UNUSED);
        disp.set_dc_pin(4);
        disp.set_reset_pin(5);
        disp.set_busy_pin(6);

        // Missing required pin (DC = 0xFF).
        let mut missing_dc = disp;
        missing_dc.set_dc_pin(PIN_UNUSED);
        let (b, l) = encode_packets_for_test(&[(DisplayConfig::<()>::ID, missing_dc.as_bytes())]);
        assert_eq!(
            ResolvedDisplayBus::try_from_blob(&b[..l], reserved, 21, 20_000_000),
            Err(DisplayBusError::MissingRequiredPin)
        );

        // Out-of-range required pin (CS = 22 > max_pin 21).
        let mut oor = disp;
        oor.set_cs_pin(22);
        let (b, l) = encode_packets_for_test(&[(DisplayConfig::<()>::ID, oor.as_bytes())]);
        assert_eq!(
            ResolvedDisplayBus::try_from_blob(&b[..l], reserved, 21, 20_000_000),
            Err(DisplayBusError::PinOutOfRange(22))
        );

        // Out-of-range optional CS2 (25 > max_pin 21).
        let mut oor_cs2 = disp;
        oor_cs2.set_cs_pin_2(25);
        let (b, l) = encode_packets_for_test(&[(DisplayConfig::<()>::ID, oor_cs2.as_bytes())]);
        assert_eq!(
            ResolvedDisplayBus::try_from_blob(&b[..l], reserved, 21, 20_000_000),
            Err(DisplayBusError::PinOutOfRange(25))
        );

        // Reserved pin (USB D- GPIO18).
        let mut res_pin = disp;
        res_pin.set_busy_pin(18);
        let (b, l) = encode_packets_for_test(&[(DisplayConfig::<()>::ID, res_pin.as_bytes())]);
        assert_eq!(
            ResolvedDisplayBus::try_from_blob(&b[..l], reserved, 21, 20_000_000),
            Err(DisplayBusError::PinReserved(18))
        );

        // Reserved CS2 (GPIO19).
        let mut res_cs2 = disp;
        res_cs2.set_cs_pin_2(19);
        let (b, l) = encode_packets_for_test(&[(DisplayConfig::<()>::ID, res_cs2.as_bytes())]);
        assert_eq!(
            ResolvedDisplayBus::try_from_blob(&b[..l], reserved, 21, 20_000_000),
            Err(DisplayBusError::PinReserved(19))
        );

        // Duplicate required pin (DC == RST == 5).
        let mut dup_req = disp;
        dup_req.set_dc_pin(5);
        let (b, l) = encode_packets_for_test(&[(DisplayConfig::<()>::ID, dup_req.as_bytes())]);
        assert_eq!(
            ResolvedDisplayBus::try_from_blob(&b[..l], reserved, 21, 20_000_000),
            Err(DisplayBusError::DuplicatePin(5))
        );

        // Duplicate CS2 colliding with SCK (8).
        let mut dup_cs2 = disp;
        dup_cs2.set_cs_pin_2(8);
        let (b, l) = encode_packets_for_test(&[(DisplayConfig::<()>::ID, dup_cs2.as_bytes())]);
        assert_eq!(
            ResolvedDisplayBus::try_from_blob(&b[..l], reserved, 21, 20_000_000),
            Err(DisplayBusError::DuplicatePin(8))
        );

        // Duplicate MISO colliding with CS2 (9).
        let mut dup_miso_disp = disp;
        dup_miso_disp.set_cs_pin_2(9);
        let mut spi = DataBus::zeroed();
        spi.set_bus_type(wire::OD_BUS_TYPE_SPI as u8);
        spi.set_pin_1(8);
        spi.set_pin_2(10);
        spi.set_pin_3(9);
        let (b, l) = encode_packets_for_test(&[
            (DisplayConfig::<()>::ID, dup_miso_disp.as_bytes()),
            (DataBus::<()>::ID, spi.as_bytes()),
        ]);
        assert_eq!(
            ResolvedDisplayBus::try_from_blob(&b[..l], reserved, 21, 20_000_000),
            Err(DisplayBusError::DuplicatePin(9))
        );

        // I2C DataBus speed (100 kHz) must not override default SPI speed.
        let mut i2c = DataBus::zeroed();
        i2c.set_bus_type(wire::OD_BUS_TYPE_I2C as u8);
        i2c.set_bus_speed_hz(100_000);
        let (b, l) = encode_packets_for_test(&[(DataBus::<()>::ID, i2c.as_bytes())]);
        assert_eq!(spi_speed_hz_from_blob(&b[..l], 20_000_000), 20_000_000);
    }

    #[test]
    fn pin_reservation_set_deduplicates_bounds_and_ignores_unused() {
        let mut set = PinReservationSet::<4>::new();
        assert!(set.is_empty());
        assert!(!set.reserve(PIN_UNUSED));
        assert!(set.reserve(1));
        assert!(!set.reserve(1));
        assert!(set.try_claim(2));
        assert!(!set.try_claim(2));
        set.reserve_all(&[2, 3, PIN_UNUSED, 4, 5]);
        assert_eq!(set.as_slice(), &[1, 2, 3, 4]);
        assert_eq!(set.len(), 4);
        assert!(set.contains(4));
        assert!(!set.contains(5));
        assert!(set.any_reserved(&[9, 3]));
        assert!(!set.any_reserved(&[9, 10]));
    }
    #[test]
    fn finds_led_buzzer_and_read_only_config_tlvs() {
        let mut led = LedConfig::zeroed();
        led.set_instance_number(0);
        led.set_led_type(wire::OD_LED_TYPE_RGB as u8);
        led.set_led_1_r(26);
        led.set_led_2_g(30);
        led.set_led_3_b(6);
        led.set_led_4(PIN_UNUSED);
        led.set_led_flags(
            (wire::OD_LED_FLAG_LED1_INVERT
                | wire::OD_LED_FLAG_LED2_INVERT
                | wire::OD_LED_FLAG_LED3_INVERT) as u8,
        );

        let mut buz = PassiveBuzzer::zeroed();
        buz.set_instance_number(0);
        buz.set_drive_pin(12);
        buz.set_enable_pin(PIN_UNUSED);
        buz.set_duty_percent(50);

        let mut mfr = ManufacturerData::zeroed();
        mfr.set_firmware_flags(wire::OD_FW_FLAG_CONFIG_READ_ONLY as u8);

        let (blob, len) = encode_packets_for_test(&[
            (ManufacturerData::<()>::ID, mfr.as_bytes()),
            (LedConfig::<()>::ID, led.as_bytes()),
            (PassiveBuzzer::<()>::ID, buz.as_bytes()),
        ]);
        let slice = &blob[..len];

        assert!(is_config_read_only(slice));
        let found_led = find_led_config(slice, 0).expect("led 0");
        assert_eq!(found_led.pins, [26, 30, 6, PIN_UNUSED]);
        assert!(found_led.is_inverted(0));
        assert!(found_led.is_inverted(1));
        assert!(found_led.is_inverted(2));
        assert!(!found_led.is_inverted(3));
        assert_eq!(find_led_config(slice, 1), None);

        let found_buz = find_buzzer_config(slice, 0).expect("buzzer 0");
        assert_eq!(found_buz.drive_pin, 12);
        assert_eq!(found_buz.enable_pin, PIN_UNUSED);
        assert_eq!(found_buz.duty_percent, 50);
        assert_eq!(find_buzzer_config(slice, 1), None);
    }

    #[test]
    fn config_clear_helper_preserves_locked_sec2_key_and_resets_user_tlvs() {
        use od_proto::generated::tlv_schema::SecurityConfig;

        // Build a realistic factory default blob containing both fixed-size (0x01)
        // AND extended length-prefixed (`>= 0xA0`, e.g. 0xB1 drive preset) packets.
        let mut default_sys = SystemConfig::zeroed();
        default_sys.set_ic_type(1);
        let mut def_buf = [0u8; 128];
        let mut def_builder = od_proto::config::FlexBuilder::new(&mut def_buf).unwrap();
        def_builder.push(&default_sys).unwrap();
        def_builder
            .push_raw(0xB1, &[0x01, 0x02, 0x03, 0x04])
            .unwrap();
        let def_blob = def_builder.finish().unwrap();

        // Unlocked active config -> returns Ok(None) so slots can be wiped.
        let mut out = [0u8; 256];
        assert_eq!(
            build_factory_config_preserving_security(def_blob, def_blob, &mut out),
            Ok(None)
        );

        // Locked active config with custom LED + SecurityConfig(0x27) -> resets LED, keeps 0x27
        // and preserves the extended 0xB1 drive packet in canonical order.
        let mut led = LedConfig::zeroed();
        led.set_led_1_r(26);
        let mut sec = SecurityConfig::zeroed();
        sec.set_encryption_enabled(1);
        sec.set_encryption_key(&[0xAB; 16]);
        let (act_buf, act_len) = encode_packets_for_test(&[
            (SystemConfig::<()>::ID, default_sys.as_bytes()),
            (LedConfig::<()>::ID, led.as_bytes()),
            (SecurityConfig::<()>::ID, sec.as_bytes()),
        ]);
        let act_blob = &act_buf[..act_len];

        let merged_len = build_factory_config_preserving_security(def_blob, act_blob, &mut out)
            .expect("merge ok with extended drive packet")
            .expect("locked produces merged blob");
        let merged = &out[..merged_len];
        // Custom LED TLV was reset; SecurityConfig (0x27) key was preserved; 0xB1 survived!
        assert_eq!(find_led_config(merged, 0), None);
        let preserved_sec = crate::security::DeviceSecurityConfig::from_blob(merged);
        assert!(preserved_sec.is_locked());
        assert_eq!(preserved_sec.encryption_key, [0xAB; 16]);
        let parsed = FlexEnvelope::parse(merged).expect("valid FlexEnvelope");
        let mut found_ext = false;
        let mut r = PacketReader::new(parsed.tlvs().packets());
        while let Ok(Some(p)) = r.next_packet() {
            if p.id == 0xB1 && p.body == [0x01, 0x02, 0x03, 0x04] {
                found_ext = true;
            }
        }
        assert!(found_ext, "extended 0xB1 drive packet must be preserved");
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    const CAPACITY: usize = 4;
    const SENTINEL_UNUSED: u8 = 0xFF;

    fn assert_valid_reservation_set(set: &PinReservationSet<CAPACITY>) {
        assert!(set.len <= CAPACITY);
        let mut i = 0usize;
        while i < CAPACITY {
            if i < set.len {
                assert!(set.pins[i] != SENTINEL_UNUSED);
                let mut j = i + 1;
                while j < set.len {
                    assert!(set.pins[i] != set.pins[j]);
                    j += 1;
                }
            } else {
                assert!(set.pins[i] == SENTINEL_UNUSED);
            }
            i += 1;
        }
    }

    #[kani::proof]
    fn proof_pin_reservation_set_uniqueness_bounds_and_sentinel() {
        // Base case: new() produces a valid empty set.
        let empty = PinReservationSet::<CAPACITY>::new();
        assert!(empty.is_empty());
        assert_valid_reservation_set(&empty);

        // Symbolic inductive state satisfying the set invariant.
        let len: usize = kani::any();
        kani::assume(len <= CAPACITY);
        let mut pins = [SENTINEL_UNUSED; CAPACITY];
        let mut i = 0usize;
        while i < CAPACITY {
            if i < len {
                let p: u8 = kani::any();
                kani::assume(p != SENTINEL_UNUSED);
                let mut j = 0usize;
                while j < i {
                    kani::assume(p != pins[j]);
                    j += 1;
                }
                pins[i] = p;
            }
            i += 1;
        }
        let before = PinReservationSet::<CAPACITY> { pins, len };
        assert_valid_reservation_set(&before);

        let candidate: u8 = kani::any();
        let use_try_claim: bool = kani::any();
        let was_present = before.contains(candidate);

        let mut after = before;
        let inserted = if use_try_claim {
            after.try_claim(candidate)
        } else {
            after.reserve(candidate)
        };

        assert_valid_reservation_set(&after);

        let should_insert = candidate != SENTINEL_UNUSED && !was_present && len < CAPACITY;
        assert!(inserted == should_insert);
        assert!(!after.contains(SENTINEL_UNUSED));

        if should_insert {
            assert!(after.len() == len + 1);
            assert!(after.contains(candidate));
            assert!(after.any_reserved(&[SENTINEL_UNUSED, candidate]));
            let mut k = 0usize;
            while k < len {
                assert!(after.pins[k] == before.pins[k]);
                k += 1;
            }
            assert!(after.pins[len] == candidate);
        } else {
            assert!(after == before);
        }

        kani::cover!(
            candidate == SENTINEL_UNUSED && !inserted,
            "sentinel 0xFF pin is rejected"
        );
        kani::cover!(
            candidate != SENTINEL_UNUSED && was_present && !inserted,
            "duplicate pin is rejected"
        );
        kani::cover!(
            len + 1 == CAPACITY && inserted,
            "exact-capacity reservation succeeds"
        );
        kani::cover!(
            len == CAPACITY && candidate != SENTINEL_UNUSED && !was_present && !inserted,
            "overflow at full capacity leaves set unchanged"
        );
    }
}
