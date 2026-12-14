use od_device::{DeviceLogger, DisplayConfiguration};
use od_proto::config::{encode_config, ConfigError};
use od_proto::generated::tlv_schema::{
    BinaryInputs, DisplayConfig, ManufacturerData, PowerOption, SystemConfig,
};
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;

const X4_PANEL_IC_TYPE: u16 = 0x0027;
const X4_WIDTH: u16 = 800;
const X4_HEIGHT: u16 = 480;
const FRAME_CAPACITY: usize = 48_000;

const PIN_NONE: u8 = 0xFF;
const PIN_BATTERY_ADC: u8 = 0;
const PIN_PWR_BUTTON: u8 = 3;
const PIN_EPD_DC: u8 = 4;
const PIN_EPD_RST: u8 = 5;
const PIN_EPD_BUSY: u8 = 6;
const PIN_SPI_CLK: u8 = 8;
const PIN_SPI_MOSI: u8 = 10;
const PIN_PWR_LATCH: u8 = 13;
const PIN_EPD_CS: u8 = 21;

const DISPLAY_CONFIG: DisplayConfiguration = DisplayConfiguration {
    width: X4_WIDTH,
    height: X4_HEIGHT,
    color_scheme: wire::ColorScheme::Mono as u8,
};

#[derive(Clone, Copy)]
struct Logger;

impl DeviceLogger for Logger {
    fn image_chunk(&mut self, offset: usize, packed: &[u8], _display: DisplayConfiguration) {
        esp_println::println!("received offset {} len {}", offset, packed.len());
    }

    fn image_complete(&mut self, _display: DisplayConfiguration) {
        esp_println::println!("image stream complete");
    }
}

fn push_packet(buf: &mut [u8], pos: &mut usize, id: u8, body: &[u8]) {
    buf[*pos] = 0;
    buf[*pos + 1] = id;
    buf[*pos + 2..*pos + 2 + body.len()].copy_from_slice(body);
    *pos += 2 + body.len();
}

fn build_x4_config(out: &mut [u8; 256]) -> Result<usize, ConfigError> {
    let mut pkts = [0u8; 200];
    let mut pos = 0usize;

    let mut sys = SystemConfig::zeroed();
    sys.set_ic_type(wire::OD_IC_TYPE_ESP32C3 as u16);
    sys.set_communication_modes(wire::OD_COMM_MODE_BLE as u8);
    sys.set_device_flags(wire::OD_DEVICE_FLAG_PWR_LATCH as u8);
    sys.set_pwr_pin(PIN_NONE);
    sys.set_pwr_pin_2(PIN_PWR_LATCH);
    sys.set_pwr_pin_3(PIN_PWR_BUTTON);
    push_packet(&mut pkts, &mut pos, SystemConfig::<()>::ID, sys.as_bytes());

    let mut mfg = ManufacturerData::zeroed();
    mfg.set_board_revision(1);
    push_packet(
        &mut pkts,
        &mut pos,
        ManufacturerData::<()>::ID,
        mfg.as_bytes(),
    );

    let mut pwr = PowerOption::zeroed();
    pwr.set_power_mode(wire::PowerMode::Battery as u8);
    pwr.set_battery_capacity_mah(650)?;
    pwr.set_sleep_timeout_ms(40_000);
    pwr.set_tx_power(8);
    pwr.set_battery_sense_pin(PIN_BATTERY_ADC);
    pwr.set_battery_sense_enable_pin(PIN_NONE);
    pwr.set_capacity_estimator(wire::CapacityEstimator::LiIon as u8);
    pwr.set_voltage_scaling_factor(2000);
    pwr.set_charge_enable_pin(PIN_NONE);
    pwr.set_charge_state_pin(PIN_NONE);
    push_packet(&mut pkts, &mut pos, PowerOption::<()>::ID, pwr.as_bytes());

    let mut disp = DisplayConfig::zeroed();
    disp.set_display_technology(wire::DisplayTechnology::EPaper as u8);
    disp.set_panel_ic_type(X4_PANEL_IC_TYPE);
    disp.set_pixel_width(X4_WIDTH);
    disp.set_pixel_height(X4_HEIGHT);
    disp.set_active_width_mm(93);
    disp.set_active_height_mm(56);
    disp.set_reset_pin(PIN_EPD_RST);
    disp.set_busy_pin(PIN_EPD_BUSY);
    disp.set_dc_pin(PIN_EPD_DC);
    disp.set_cs_pin(PIN_EPD_CS);
    disp.set_data_pin(PIN_SPI_MOSI);
    disp.set_clk_pin(PIN_SPI_CLK);
    disp.set_partial_update_support(wire::PartialUpdateSupport::FullFrame as u8);
    disp.set_color_scheme(wire::ColorScheme::Mono as u8);
    disp.set_transmission_modes(
        (wire::OD_TRANSMISSION_MODE_DIRECT_WRITE
            | wire::OD_TRANSMISSION_MODE_STREAMING_DECOMPRESSION) as u8,
    );
    push_packet(&mut pkts, &mut pos, DisplayConfig::<()>::ID, disp.as_bytes());

    let mut bin = BinaryInputs::zeroed();
    bin.set_input_type(1);
    bin.set_display_as(1);
    bin.set_inputpin1(PIN_PWR_BUTTON);
    bin.set_inputpin2(PIN_NONE);
    bin.set_inputpin3(PIN_NONE);
    bin.set_inputpin4(PIN_NONE);
    bin.set_inputpin5(PIN_NONE);
    bin.set_inputpin6(PIN_NONE);
    bin.set_inputpin7(PIN_NONE);
    bin.set_inputpin8(PIN_NONE);
    bin.set_isused(0x01);
    bin.set_invert(0x01);
    bin.set_pullups(0x01);
    push_packet(&mut pkts, &mut pos, BinaryInputs::<()>::ID, bin.as_bytes());

    encode_config(&pkts[..pos], out)
}

pub async fn run<C: od_device_ble::Controller>(controller: C) {
    let mut config_buf = [0u8; 256];
    let config_len = match build_x4_config(&mut config_buf) {
        Ok(len) => len,
        Err(err) => {
            esp_println::println!("config encode error: {:?}", err);
            0
        }
    };
    let config = od_device_ble::ApplicationConfiguration {
        name: "OD-X4",
        display: DISPLAY_CONFIG,
        target: FirmwareTarget::Esp32,
        panel_ic_type: X4_PANEL_IC_TYPE,
        board: Some("x4"),
        config_blob: &config_buf[..config_len],
    };
    od_device_ble::run::<FRAME_CAPACITY, _, _>(controller, config, Logger).await;
}
