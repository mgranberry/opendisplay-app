//! Dynamic FlexTLV pin resolution and board hardware bring-up helpers for Xteink X4.

use esp_hal::analog::adc::{AdcCalCurve, AdcConfig, Attenuation};
use esp_hal::gpio::{Input, InputConfig, Pull};
use esp_hal::peripherals::{ADC1, GPIO0, GPIO1, GPIO2, GPIO3, GPIO4};
use od_device::config::{
    BatterySenseSource, ChargerConfig, DevicePowerConfig, PinReservationSet, PowerLatchMode,
};
use od_esp32::power::ESP32C3_MAX_PIN;

use super::monitor::Esp32c3BattAdcPin;

/// Non-assignable ESP32-C3 hardware pins (USB-Serial/JTAG D-/D+).
pub(crate) const ESP32C3_HW_RESERVED_PINS: &[u8] = &[18, 19];

pub(crate) const fn parse_spi_mhz_env() -> u32 {
    let Some(s) = option_env!("X4_SPI_MHZ") else {
        return 20;
    };
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return 20;
    }
    let mut val = 0u32;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b < b'0' || b > b'9' {
            return 20;
        }
        val = val * 10 + (b - b'0') as u32;
        i += 1;
    }
    if val < 1 {
        1
    } else if val > 40 {
        40
    } else {
        val
    }
}

pub(crate) const DEFAULT_SPI_SPEED_HZ: u32 = parse_spi_mhz_env() * 1_000_000;

/// Resolve power rail, charger, and power latch pins from FlexTLV, driving switched
/// `pwr_pin` rails immediately to their inactive level.
pub(crate) fn resolve_power_and_latch(
    power_cfg: &DevicePowerConfig,
    reserved_pins: &mut PinReservationSet<22>,
) -> (
    Option<od_device::config::PowerRailConfig>,
    ChargerConfig,
    Option<u8>,
    Option<u8>,
) {
    let rail_cfg = power_cfg
        .power_rail(ESP32C3_MAX_PIN)
        .filter(|r| !reserved_pins.contains(r.pin));
    if let Some(rail) = rail_cfg {
        od_esp32::power::drive_pin_level(rail.pin, rail.active_low);
        reserved_pins.reserve(rail.pin);
    }
    let charger_cfg = power_cfg.charger_config(reserved_pins.as_slice(), ESP32C3_MAX_PIN);
    if let Some(en) = charger_cfg.enable {
        reserved_pins.reserve(en.pin);
    }
    if let Some(st) = charger_cfg.state {
        reserved_pins.reserve(st.pin);
    }
    od_esp32::power::apply_charger_enable(charger_cfg);

    let latch_mode = power_cfg.power_latch_mode(ESP32C3_MAX_PIN);
    let (pwr_latch_pin_num, pwr_btn_pin_num) = match latch_mode {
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
            if reserved_pins.try_claim(data_pin) {
                od_esp32::power::drive_pin_level(data_pin, true);
            }
            if reserved_pins.try_claim(clock_pin) {
                od_esp32::power::drive_pin_level(clock_pin, false);
            }
            (None, None)
        }
        PowerLatchMode::None => (None, None),
    };
    (rail_cfg, charger_cfg, pwr_latch_pin_num, pwr_btn_pin_num)
}

pub(crate) struct ResolvedBattAdc {
    pub(crate) batt_pin: Option<Esp32c3BattAdcPin>,
    pub(crate) batt_en_pin_num: Option<u8>,
    pub(crate) batt_inverted: bool,
    pub(crate) l1_pin: Option<esp_hal::analog::adc::AdcPin<GPIO1<'static>, ADC1<'static>>>,
    pub(crate) l2_pin: Option<esp_hal::analog::adc::AdcPin<GPIO2<'static>, ADC1<'static>>>,
}

/// Resolve calibrated `ADC1` battery-sense pin (`GPIO0..=GPIO4`, falling back to X4 `GPIO0`)
/// and optional X4 analog resistor ladders (`GPIO1`/`GPIO2`).
pub(crate) fn resolve_batt_adc(
    power_cfg: &DevicePowerConfig,
    reserved_pins: &mut PinReservationSet<22>,
    adc1_cfg: &mut AdcConfig<ADC1<'static>>,
    gpio0: &mut Option<GPIO0<'static>>,
    gpio1: &mut Option<GPIO1<'static>>,
    gpio2: &mut Option<GPIO2<'static>>,
    gpio3: &mut Option<GPIO3<'static>>,
    gpio4: &mut Option<GPIO4<'static>>,
) -> ResolvedBattAdc {
    let batt_source = power_cfg.battery_sense_source(reserved_pins.as_slice(), ESP32C3_MAX_PIN);
    let (batt_pin_num, batt_en_pin_num, batt_inverted) = match batt_source {
        BatterySenseSource::ExternalPin {
            pin,
            enable_pin,
            enable_inverted,
        } => (Some(pin), enable_pin, enable_inverted),
        BatterySenseSource::InternalVdd => ((!reserved_pins.contains(0)).then_some(0), None, false),
    };

    let batt_pin: Option<Esp32c3BattAdcPin> = match batt_pin_num {
        Some(0) => gpio0
            .take()
            .and_then(|p| {
                adc1_cfg
                    .enable_pin_with_cal::<_, AdcCalCurve<ADC1<'static>>>(p, Attenuation::_11dB)
                    .ok()
            })
            .map(Esp32c3BattAdcPin::Gpio0),
        Some(1) => gpio1
            .take()
            .and_then(|p| {
                adc1_cfg
                    .enable_pin_with_cal::<_, AdcCalCurve<ADC1<'static>>>(p, Attenuation::_11dB)
                    .ok()
            })
            .map(Esp32c3BattAdcPin::Gpio1),
        Some(2) => gpio2
            .take()
            .and_then(|p| {
                adc1_cfg
                    .enable_pin_with_cal::<_, AdcCalCurve<ADC1<'static>>>(p, Attenuation::_11dB)
                    .ok()
            })
            .map(Esp32c3BattAdcPin::Gpio2),
        Some(3) => gpio3
            .take()
            .and_then(|p| {
                adc1_cfg
                    .enable_pin_with_cal::<_, AdcCalCurve<ADC1<'static>>>(p, Attenuation::_11dB)
                    .ok()
            })
            .map(Esp32c3BattAdcPin::Gpio3),
        Some(4) => gpio4
            .take()
            .and_then(|p| {
                adc1_cfg
                    .enable_pin_with_cal::<_, AdcCalCurve<ADC1<'static>>>(p, Attenuation::_11dB)
                    .ok()
            })
            .map(Esp32c3BattAdcPin::Gpio4),
        _ => None,
    };
    if let (Some(_), Some(pin)) = (batt_pin.as_ref(), batt_pin_num) {
        reserved_pins.reserve(pin);
        if let Some(en) = batt_en_pin_num {
            reserved_pins.reserve(en);
        }
    }
    let l1_pin = if !reserved_pins.contains(1) {
        gpio1.take().map(|p| {
            reserved_pins.reserve(1);
            adc1_cfg.enable_pin(p, Attenuation::_11dB)
        })
    } else {
        None
    };
    let l2_pin = if !reserved_pins.contains(2) {
        gpio2.take().map(|p| {
            reserved_pins.reserve(2);
            adc1_cfg.enable_pin(p, Attenuation::_11dB)
        })
    } else {
        None
    };
    ResolvedBattAdc {
        batt_pin,
        batt_en_pin_num,
        batt_inverted,
        l1_pin,
        l2_pin,
    }
}

pub(crate) fn park_epd_cs_or_rst(
    pin: esp_hal::gpio::AnyPin<'static>,
    has_rail: bool,
) -> esp_hal::gpio::Output<'static> {
    if has_rail {
        od_esp32::power::park_pin_low(pin)
    } else {
        od_esp32::power::park_pin_high(pin)
    }
}

pub(crate) fn init_busy_input(pin: esp_hal::gpio::AnyPin<'static>) -> Input<'static> {
    // OD-139 tests only the X4 EP426 preset, whose BUSY idle level is low.
    let busy_pull = if cfg!(feature = "leak-busy") {
        Pull::Down
    } else {
        Pull::None
    };
    Input::new(pin, InputConfig::default().with_pull(busy_pull))
}
