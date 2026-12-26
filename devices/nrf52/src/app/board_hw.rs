//! Dynamic FlexTLV pin resolution and board hardware helpers for nRF52840 / XIAO nRF52840 Plus.

use embassy_nrf::gpio::{AnyPin, Output, Pull};
use embassy_nrf::spim::Frequency;
use embassy_nrf::Peri;
use od_device::config::{
    ChargerConfig, DevicePowerConfig, InputPull, PinReservationSet, PowerLatchMode, PowerRailConfig,
};
use od_nrf::power::NRF52840_MAX_PIN;

/// Non-GPIO hardware pins (XL1=0, XL2=1, NFC=9/10, nRESET=18) that cannot be assigned
/// to EPD/SPI, battery sense, charger, sleep-hold, or user inputs.
/// Under `od_board_qspi_dfu`, XIAO QSPI NOR pins (P0.20..P0.25) are also hardware-fixed.
#[cfg(not(od_board_qspi_dfu))]
pub(crate) const HW_RESERVED_PINS: &[u8] = &[0, 1, 9, 10, 18];
#[cfg(od_board_qspi_dfu)]
pub(crate) const HW_RESERVED_PINS: &[u8] = &[0, 1, 9, 10, 18, 20, 21, 22, 23, 24, 25];

pub(crate) fn to_embassy_pull(pull: InputPull) -> Pull {
    match pull {
        InputPull::None => Pull::None,
        InputPull::Up => Pull::Up,
        InputPull::Down => Pull::Down,
    }
}

pub(crate) fn select_spim_frequency(hz: u32) -> Frequency {
    // SPIM2 supports up to 8 MHz EasyDMA cleanly (avoids nRF52840 SPIM3 Errata 195/198).
    if hz >= 8_000_000 {
        Frequency::M8
    } else if hz >= 4_000_000 {
        Frequency::M4
    } else if hz >= 2_000_000 {
        Frequency::M2
    } else {
        Frequency::M1
    }
}

/// Reserve configured power rail, charger, and power latch pins before resolving battery/inputs,
/// and drive switched `pwr_pin` rails immediately to their inactive level.
pub(crate) fn resolve_power_and_latch(
    power_cfg: &DevicePowerConfig,
    reserved_pins: &mut PinReservationSet<32>,
) -> (Option<PowerRailConfig>, ChargerConfig) {
    let rail_cfg = power_cfg
        .power_rail(NRF52840_MAX_PIN)
        .filter(|r| !reserved_pins.contains(r.pin));
    if let Some(rail) = rail_cfg {
        od_nrf::power::drive_pin_level(rail.pin, rail.active_low);
        reserved_pins.reserve(rail.pin);
    }
    let charger_cfg = power_cfg.charger_config(reserved_pins.as_slice(), NRF52840_MAX_PIN);
    if let Some(en) = charger_cfg.enable {
        reserved_pins.reserve(en.pin);
    }
    if let Some(st) = charger_cfg.state {
        reserved_pins.reserve(st.pin);
    }
    od_nrf::power::apply_charger_enable(charger_cfg);

    match power_cfg.power_latch_mode(NRF52840_MAX_PIN) {
        PowerLatchMode::None => {}
        PowerLatchMode::HoldPin {
            enable_pin,
            button_pin,
        } => {
            if reserved_pins.try_claim(enable_pin) {
                od_nrf::power::drive_pin_level(enable_pin, true);
            }
            if let Some(btn) = button_pin {
                reserved_pins.try_claim(btn);
            }
        }
        PowerLatchMode::Dff {
            data_pin,
            clock_pin,
        } => {
            if !reserved_pins.contains(data_pin) && !reserved_pins.contains(clock_pin) {
                od_nrf::power::drive_pin_level(data_pin, true);
                od_nrf::power::drive_pin_level(clock_pin, false);
                reserved_pins.reserve(data_pin);
                reserved_pins.reserve(clock_pin);
            }
        }
    }
    (rail_cfg, charger_cfg)
}

/// Park EPD control pins safely: LOW when a switched rail starts OFF (no phantom powering),
/// or standard idle levels (CS/CS2/RST HIGH, DC LOW) when the panel rail is always on.
pub(crate) fn park_epd_cs_or_rst(pin: Peri<'static, AnyPin>, has_rail: bool) -> Output<'static> {
    if has_rail {
        od_nrf::power::park_pin_low(pin)
    } else {
        od_nrf::power::park_pin_high(pin)
    }
}

/// Clear any stale POWER/CLOCK interrupts left enabled by the UF2 bootloader
/// before MPSL enables the shared CLOCK_POWER IRQ.
pub(crate) fn clear_bootloader_power_irqs() {
    let pwr = embassy_nrf::pac::POWER;
    let clk = embassy_nrf::pac::CLOCK;
    pwr.intenclr().write(|w| w.0 = u32::MAX);
    pwr.events_usbdetected().write_value(0);
    pwr.events_usbremoved().write_value(0);
    pwr.events_usbpwrrdy().write_value(0);
    clk.intenclr().write(|w| w.0 = u32::MAX);
}
