use od_proto::config::ConfigError;
use od_proto::generated::tlv_schema::{
    BinaryInputs, DisplayConfig, ManufacturerData, PowerOption, SystemConfig,
};
use od_proto::generated::wire_constants as wire;
// Default panel profile: Seeed EN04 (XIAO nRF52840) + 7.5" Gen2 800x480 mono (`EP75_800x480_GEN2`).
pub use od_device::generated::drive_presets::EP75_800X480_GEN2 as PANEL;
pub const BUTTON_PINS: [u8; 3] = [3, 28, 4];

const PIN_NONE: u8 = 0xFF;
const PIN_BATTERY_ADC: u8 = 2; // P0.02 (AIN0)
const PIN_BATTERY_EN: u8 = 5; // P0.05
const PIN_CHARGE_HICHG: u8 = 13; // P0.13 (XIAO BQ25101 HICHG, active-LOW = 100 mA)
const PIN_CHARGE_STATE: u8 = 17; // P0.17 (XIAO BQ25101 /CHG, open-drain active-LOW)
const PIN_EPD_RST: u8 = 15; // P0.15
const PIN_EPD_BUSY: u8 = 29; // P0.29
const PIN_EPD_DC: u8 = 31; // P0.31
const PIN_EPD_PWR: u8 = 43; // P1.11
const PIN_EPD_CS: u8 = 44; // P1.12
const PIN_SPI_CLK: u8 = 45; // P1.13
const PIN_SPI_MOSI: u8 = 47; // P1.15

/// Fallback SPI + EPD pinout for Seeed EN04 when the active FlexTLV config
/// does not declare a valid `DisplayConfig` (`0x20`).
pub const DEFAULT_DISPLAY_BUS: od_device::config::DisplayBusDefaults =
    od_device::config::DisplayBusDefaults {
        sck: PIN_SPI_CLK,
        mosi: PIN_SPI_MOSI,
        miso: None,
        cs: PIN_EPD_CS,
        cs2: None,
        dc: PIN_EPD_DC,
        rst: PIN_EPD_RST,
        busy: PIN_EPD_BUSY,
        speed_hz: 8_000_000,
    };

/// Build the default Seeed EN04 (XIAO nRF52840) + `EP75_800x480_GEN2` Flex TLV config.
pub fn build_en04_config(out: &mut [u8]) -> Result<usize, ConfigError> {
    let mut sys = SystemConfig::zeroed();
    sys.set_ic_type(wire::OD_IC_TYPE_NRF52840 as u16);
    sys.set_communication_modes(wire::OD_COMM_MODE_BLE as u8);
    sys.set_device_flags((wire::OD_DEVICE_FLAG_PWR_PIN | wire::OD_DEVICE_FLAG_XIAO_INIT) as u8);
    sys.set_pwr_pin(PIN_EPD_PWR);
    sys.set_pwr_pin_2(PIN_NONE);
    sys.set_pwr_pin_3(PIN_NONE);

    let mut mfg = ManufacturerData::zeroed();
    mfg.set_manufacturer_id(1);
    mfg.set_board_type(1);
    mfg.set_board_revision(1);

    let mut pwr = PowerOption::zeroed();
    pwr.set_power_mode(wire::PowerMode::Battery as u8);
    pwr.set_battery_capacity_mah(1000)?;
    pwr.set_sleep_timeout_ms(40_000);
    pwr.set_tx_power(8);
    pwr.set_battery_sense_pin(PIN_BATTERY_ADC);
    pwr.set_battery_sense_enable_pin(PIN_BATTERY_EN);
    pwr.set_capacity_estimator(wire::CapacityEstimator::SeeedLiIon as u8);
    pwr.set_voltage_scaling_factor(706);
    pwr.set_deep_sleep_current_ua(160);
    pwr.set_charge_enable_pin(PIN_CHARGE_HICHG);
    pwr.set_charge_state_pin(PIN_CHARGE_STATE);
    pwr.set_charger_flags(
        (wire::OD_CHARGER_FLAG_ENABLE_ACTIVE_LOW | wire::OD_CHARGER_FLAG_STATE_ACTIVE_LOW) as u8,
    );

    let mut disp = DisplayConfig::zeroed();
    disp.set_display_technology(wire::DisplayTechnology::EPaper as u8);
    disp.set_active_width_mm(163);
    disp.set_active_height_mm(98);
    disp.set_full_update_mc(42);
    disp.set_color_scheme(PANEL.color_scheme);
    disp.set_transmission_modes(
        (wire::OD_TRANSMISSION_MODE_DIRECT_WRITE
            | wire::OD_TRANSMISSION_MODE_STREAMING_DECOMPRESSION
            | wire::OD_TRANSMISSION_MODE_PIPE_WRITE) as u8,
    );
    disp.set_partial_update_support(wire::PartialUpdateSupport::FullFrame as u8);
    disp.set_reset_pin(PIN_EPD_RST);
    disp.set_busy_pin(PIN_EPD_BUSY);
    disp.set_dc_pin(PIN_EPD_DC);
    disp.set_cs_pin(PIN_EPD_CS);
    disp.set_cs_pin_2(PIN_NONE);
    disp.set_data_pin(PIN_SPI_MOSI);
    disp.set_clk_pin(PIN_SPI_CLK);

    let mut buttons = BinaryInputs::zeroed();
    buttons.set_input_type(wire::OD_INPUT_TYPE_BUTTON as u8);
    buttons.set_display_as(wire::OD_INPUT_DISPLAY_AS_BUTTON as u8);
    buttons.set_inputpin1(BUTTON_PINS[0]);
    buttons.set_inputpin2(BUTTON_PINS[1]);
    buttons.set_inputpin3(BUTTON_PINS[2]);
    buttons.set_inputpin4(PIN_NONE);
    buttons.set_inputpin5(PIN_NONE);
    buttons.set_inputpin6(PIN_NONE);
    buttons.set_inputpin7(PIN_NONE);
    buttons.set_inputpin8(PIN_NONE);
    let used = (1 << BUTTON_PINS.len()) - 1;
    buttons.set_isused(used);
    buttons.set_invert(used);

    od_device::board_config::BoardConfig {
        system: sys,
        manufacturer: mfg,
        power: pwr,
        display: disp,
        buttons,
        panel: &PANEL,
    }
    .encode::<2048>(out)
}
