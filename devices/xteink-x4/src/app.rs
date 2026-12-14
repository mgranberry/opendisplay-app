use od_device::config::DevicePowerConfig;
use od_device::flex_epd::FlexDisplaySink;
use od_device::power::BoardTelemetry;
use od_device::storage::{
    BootRecovery, PersistentConfigStore, MAX_PERSISTED_CONFIG_LEN,
};
use od_device::DisplayConfiguration;
use static_cell::StaticCell;
use od_device_ble::{
    ConfigCommitError, ConfigPersistence, MsdTelemetry, NoopConfigPersistence, TransferTimings,
};
use od_esp32::storage::EspFlashRegion;
use od_proto::config::{config_crc, encode_config, ConfigError};
use od_proto::generated::tlv_schema::{
    BinaryInputs, DisplayConfig, ManufacturerData, PowerOption, SystemConfig,
};
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;

const X4_PANEL_IC_TYPE: u16 = 0x0027;
const X4_WIDTH: u16 = 800;
const X4_HEIGHT: u16 = 480;
const FRAME_CAPACITY: usize = 96_000;
const X4_COLOR_SCHEME: u8 = if cfg!(feature = "gray4") {
    wire::ColorScheme::Gray4 as u8
} else {
    wire::ColorScheme::Mono as u8
};

const PIN_NONE: u8 = 0xFF;
const PIN_BATTERY_ADC: u8 = 0;
const PIN_PWR_BUTTON: u8 = 3;
const PIN_EPD_DC: u8 = 4;
const PIN_EPD_RST: u8 = 5;
const PIN_EPD_BUSY: u8 = 6;
const PIN_SPI_CLK: u8 = 8;
const PIN_SPI_MOSI: u8 = 10;
const PIN_PWR_LATCH: u8 = 13;
const PIN_USB_DETECT: u8 = 20;
const PIN_EPD_CS: u8 = 21;

pub static TELEMETRY: BoardTelemetry = BoardTelemetry::new();

pub fn current_msd_telemetry(reboot_flag: bool) -> MsdTelemetry {
    let snap = TELEMETRY.snapshot();
    MsdTelemetry {
        battery_mv: snap.battery_mv,
        temperature_half_c: snap.temperature_half_c,
        button_data: snap.button_data,
        loop_counter: snap.loop_counter,
        reboot_flag,
    }
}

const DISPLAY_CONFIG: DisplayConfiguration = DisplayConfiguration {
    width: X4_WIDTH,
    height: X4_HEIGHT,
    color_scheme: X4_COLOR_SCHEME,
    supports_partial: true,
};

const BOND_RECORD_LEN: usize = 48;
const BOND_MAGIC: [u8; 4] = *b"ODBN";

struct X4ConfigPersistence<'d> {
    flash: EspFlashRegion<'d>,
    store: PersistentConfigStore,
    config_buf: [u8; MAX_PERSISTED_CONFIG_LEN],
    config_len: usize,
    reboot_flag: bool,
}

impl<'d> X4ConfigPersistence<'d> {
    fn boot(mut flash: EspFlashRegion<'d>, default_blob: &[u8]) -> Self {
        let mut store = PersistentConfigStore::new();
        let mut config_buf = [0u8; MAX_PERSISTED_CONFIG_LEN];
        let config_len = match store.boot_and_load(&mut flash, default_blob, &mut config_buf) {
            Ok(outcome) => {
                if !matches!(outcome.recovery, BootRecovery::None) {
                    esp_println::println!(
                        "config boot recovery={:?} gen={} unconfirmed={}",
                        outcome.recovery,
                        outcome.generation,
                        outcome.unconfirmed_boots
                    );
                }
                outcome.len
            }
            Err(err) => {
                esp_println::println!("config boot_and_load failed: {:?}", err);
                let len = default_blob.len().min(MAX_PERSISTED_CONFIG_LEN);
                config_buf[..len].copy_from_slice(&default_blob[..len]);
                len
            }
        };
        TELEMETRY.apply_config(&DevicePowerConfig::from_blob(&config_buf[..config_len]));
        Self {
            flash,
            store,
            config_buf,
            config_len,
            reboot_flag: true,
        }
    }
}

fn encode_bond_record(bond: &od_device_ble::BondInformation) -> [u8; BOND_RECORD_LEN] {
    let mut buf = [0u8; BOND_RECORD_LEN];
    buf[..4].copy_from_slice(&BOND_MAGIC);
    buf[4..20].copy_from_slice(&bond.ltk.0.to_le_bytes());
    buf[20] = bond.identity.addr.kind.as_raw();
    buf[21..27].copy_from_slice(bond.identity.addr.addr.raw());
    if let Some(irk) = bond.identity.irk {
        buf[27] = 1;
        buf[28..44].copy_from_slice(&irk.0.get().to_le_bytes());
    }
    buf[44] = match bond.security_level {
        od_device_ble::SecurityLevel::NoEncryption => 0,
        od_device_ble::SecurityLevel::Encrypted => 1,
        od_device_ble::SecurityLevel::EncryptedAuthenticated => 2,
    };
    buf[45] = u8::from(bond.is_bonded);
    let crc = config_crc(&buf[..46]).unwrap_or(0);
    buf[46..48].copy_from_slice(&crc.to_le_bytes());
    buf
}

fn decode_bond_record(buf: &[u8; BOND_RECORD_LEN]) -> Option<od_device_ble::BondInformation> {
    if buf[..4] != BOND_MAGIC {
        return None;
    }
    let expected = u16::from_le_bytes([buf[46], buf[47]]);
    if config_crc(&buf[..46]).ok()? != expected {
        return None;
    }
    let ltk = od_device_ble::LongTermKey(u128::from_le_bytes(buf[4..20].try_into().ok()?));
    let kind = od_device_ble::AddrKind::new(buf[20]);
    let mut raw = [0u8; 6];
    raw.copy_from_slice(&buf[21..27]);
    let irk = if buf[27] == 1 {
        let val = core::num::NonZeroU128::new(u128::from_le_bytes(buf[28..44].try_into().ok()?))?;
        Some(od_device_ble::IdentityResolvingKey(val))
    } else {
        None
    };
    let security_level = match buf[44] {
        1 => od_device_ble::SecurityLevel::Encrypted,
        2 => od_device_ble::SecurityLevel::EncryptedAuthenticated,
        _ => od_device_ble::SecurityLevel::NoEncryption,
    };
    let is_bonded = buf[45] != 0;
    Some(od_device_ble::BondInformation::new(
        od_device_ble::Identity {
            addr: od_device_ble::Address::new(kind, od_device_ble::BdAddr::new(raw)),
            irk,
        },
        ltk,
        security_level,
        is_bonded,
    ))
}

impl ConfigPersistence for X4ConfigPersistence<'_> {
    fn current_config(&self) -> &[u8] {
        &self.config_buf[..self.config_len]
    }

    fn commit_config(&mut self, blob: &[u8]) -> Result<(), ConfigCommitError> {
        if blob.len() > MAX_PERSISTED_CONFIG_LEN {
            return Err(ConfigCommitError);
        }
        self.store
            .commit(&mut self.flash, blob)
            .map_err(|_| ConfigCommitError)?;
        self.config_buf[..blob.len()].copy_from_slice(blob);
        self.config_len = blob.len();
        TELEMETRY.apply_config(&DevicePowerConfig::from_blob(blob));
        Ok(())
    }

    fn reboot(&mut self) -> ! {
        od_esp32::power::reboot();
    }

    fn power_off(&mut self) -> bool {
        if TELEMETRY.has_pwr_latch() {
            TELEMETRY.request_power_off();
            true
        } else {
            false
        }
    }

    fn on_ble_connected(&mut self, connected: bool) {
        TELEMETRY.set_ble_connected(connected);
    }

    fn allow_write(&self) -> bool {
        TELEMETRY.is_safe_for_write()
    }

    fn reboot_flag(&self) -> bool {
        self.reboot_flag
    }

    fn clear_reboot_flag(&mut self) {
        self.reboot_flag = false;
    }

    fn mark_healthy(&mut self) {
        if let Err(err) = self.store.mark_boot_healthy(&mut self.flash) {
            esp_println::println!("mark_boot_healthy failed: {:?}", err);
        }
    }

    fn msd_telemetry(&self) -> MsdTelemetry {
        current_msd_telemetry(self.reboot_flag)
    }

    fn on_transfer_timings(&mut self, t: &TransferTimings) {
        esp_println::println!(
            "xfer ok={} ci={}->{}us phy={}M/{}M rssi={}dBm frames={} rx_bytes={} sacks={} ooo={} dup={} init={}us dispatch={}us (inflate_proto={}us spi={}us) pkt2spi={}/{}/{}us transfer={}us refresh={}us total={}us idle={}us",
            t.completed,
            t.start_conn_interval_us,
            t.conn_interval_us,
            t.tx_phy,
            t.rx_phy,
            t.rssi_dbm,
            t.frames_rx,
            t.bytes_rx,
            t.sacks_tx,
            t.ooo_frames,
            t.dup_frames,
            t.begin_frame_us,
            t.ble_dispatch_us,
            t.inflate_and_proto_us,
            t.spi_write_us,
            t.pkt_to_spi_min_us,
            t.avg_pkt_to_spi_us(),
            t.pkt_to_spi_max_us,
            t.transfer_us,
            t.refresh_us,
            t.total_us,
            t.idle_wait_us,
        );
    }

    fn load_bond(&mut self) -> Option<od_device_ble::BondInformation> {
        let mut buf = [0u8; BOND_RECORD_LEN];
        self.flash.read_bond(&mut buf).ok()?;
        decode_bond_record(&buf)
    }

    fn save_bond(&mut self, bond: &od_device_ble::BondInformation) {
        let record = encode_bond_record(bond);
        if let Err(err) = self.flash.write_bond(&record) {
            esp_println::println!("save_bond failed: {:?}", err);
        }
    }
}

fn push_packet(buf: &mut [u8], pos: &mut usize, id: u8, body: &[u8]) {
    buf[*pos] = 0;
    buf[*pos + 1] = id;
    buf[*pos + 2..*pos + 2 + body.len()].copy_from_slice(body);
    *pos += 2 + body.len();
}

fn push_extended_packet(buf: &mut [u8], pos: &mut usize, num: u8, id: u8, body: &[u8]) {
    buf[*pos] = num;
    buf[*pos + 1] = id;
    buf[*pos + 2..*pos + 4].copy_from_slice(&(body.len() as u16).to_le_bytes());
    buf[*pos + 4..*pos + 4 + body.len()].copy_from_slice(body);
    *pos += 4 + body.len();
}

fn build_x4_config(out: &mut [u8; 1280]) -> Result<usize, ConfigError> {
    let mut pkts = [0u8; 1100];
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
    pwr.set_charge_state_pin(PIN_USB_DETECT);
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
    disp.set_partial_update_support(wire::PartialUpdateSupport::Supported as u8);
    disp.set_color_scheme(X4_COLOR_SCHEME);
    disp.set_transmission_modes(
        (wire::OD_TRANSMISSION_MODE_DIRECT_WRITE
            | wire::OD_TRANSMISSION_MODE_PIPE_WRITE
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
    bin.set_inputpin8(PIN_USB_DETECT);
    // Bits 0..6: Power (GPIO 3) + 6 ADC-ladder buttons; bit 7: USB VBUS detect (GPIO 20).
    bin.set_isused(0xFF);
    bin.set_invert(0x01);
    bin.set_pullups(0x01);
    push_packet(&mut pkts, &mut pos, BinaryInputs::<()>::ID, bin.as_bytes());

    for pkt in od_device::generated::drive_presets::EP426_800X480.packets {
        push_extended_packet(&mut pkts, &mut pos, pkt.number, pkt.id, pkt.body);
    }

    encode_config(&pkts[..pos], out)
}

pub fn build_default_power_config() -> DevicePowerConfig {
    let mut default_buf = [0u8; 1280];
    match build_x4_config(&mut default_buf) {
        Ok(len) => DevicePowerConfig::from_blob(&default_buf[..len]),
        Err(_) => DevicePowerConfig::default(),
    }
}

pub struct BootConfig<'d> {
    persistence: Option<X4ConfigPersistence<'d>>,
    default_buf: [u8; 1280],
    default_len: usize,
}

impl<'d> BootConfig<'d> {
    pub fn current_config(&self) -> &[u8] {
        match &self.persistence {
            Some(p) => p.current_config(),
            None => &self.default_buf[..self.default_len],
        }
    }

    pub fn spi_speed_hz(&self, default_hz: u32) -> u32 {
        od_device::config::spi_speed_hz_from_blob(self.current_config(), default_hz)
    }
}

pub fn boot_config<'d>(flash: Option<EspFlashRegion<'d>>) -> BootConfig<'d> {
    let mut default_buf = [0u8; 1280];
    let default_len = match build_x4_config(&mut default_buf) {
        Ok(len) => len,
        Err(err) => {
            esp_println::println!("config encode error: {:?}", err);
            0
        }
    };
    let persistence = flash.map(|region| X4ConfigPersistence::boot(region, &default_buf[..default_len]));
    BootConfig {
        persistence,
        default_buf,
        default_len,
    }
}

pub async fn run<C, SPI, DC, RST, BUSY, P>(
    controller: C,
    spi: SPI,
    dc: DC,
    rst: RST,
    busy: BUSY,
    stage: &'static mut [u8],
    boot: BootConfig<'_>,
) where
    C: od_device_ble::LinkController,
    SPI: embedded_hal_async::spi::SpiDevice,
    DC: embedded_hal::digital::OutputPin<Error = P>,
    RST: embedded_hal::digital::OutputPin<Error = P>,
    BUSY: embedded_hal::digital::InputPin<Error = P> + embedded_hal_async::digital::Wait,
{
    let default_blob = &boot.default_buf[..boot.default_len];
    let mut app_cfg = od_device_ble::ApplicationConfiguration {
        name: "OD-X4",
        display: DISPLAY_CONFIG,
        target: FirmwareTarget::Esp32,
        panel_ic_type: X4_PANEL_IC_TYPE,
        board: Some("x4"),
        config_blob: default_blob,
    };

    static ACTIVE_FLEX_CONFIG: StaticCell<[u8; MAX_PERSISTED_CONFIG_LEN]> = StaticCell::new();
    let active_storage = ACTIVE_FLEX_CONFIG.init([0u8; MAX_PERSISTED_CONFIG_LEN]);

    match boot.persistence {
        Some(persistence) => {
            let active_len = persistence.current_config().len();
            active_storage[..active_len].copy_from_slice(persistence.current_config());
            app_cfg.display =
                DisplayConfiguration::from_blob_or(&active_storage[..active_len], DISPLAY_CONFIG);
            esp_println::println!(
                "flex config active_len={} default_len={} parse_ok={} color_scheme={}",
                active_len,
                boot.default_len,
                od_proto::config::FlexEnvelope::parse(&active_storage[..active_len]).is_ok(),
                app_cfg.display.color_scheme
            );
            let sink = FlexDisplaySink::new(
                spi,
                dc,
                rst,
                busy,
                stage,
                &active_storage[..active_len],
            );
            od_device_ble::run_with_sink::<FRAME_CAPACITY, _, _, _>(
                controller,
                app_cfg,
                sink,
                persistence,
            )
            .await;
        }
        None => {
            active_storage[..boot.default_len].copy_from_slice(default_blob);
            app_cfg.display =
                DisplayConfiguration::from_blob_or(&active_storage[..boot.default_len], DISPLAY_CONFIG);
            let sink = FlexDisplaySink::new(
                spi,
                dc,
                rst,
                busy,
                stage,
                &active_storage[..boot.default_len],
            );
            let persistence = NoopConfigPersistence::new(default_blob);
            od_device_ble::run_with_sink::<FRAME_CAPACITY, _, _, _>(
                controller,
                app_cfg,
                sink,
                persistence,
            )
            .await;
        }
    }
}
