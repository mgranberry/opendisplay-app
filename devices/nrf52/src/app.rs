use embedded_hal::digital::{InputPin, OutputPin};
use embedded_hal_async::digital::Wait;
use embedded_hal_async::spi::SpiDevice;
use od_device::config::DevicePowerConfig;
use od_device::flex_epd::FlexDisplaySink;
use od_device::power::BoardTelemetry;
use od_device::storage::{BootRecovery, PersistentConfigStore, MAX_PERSISTED_CONFIG_LEN};
use od_device::DisplayConfiguration;
use od_device_ble::{
    ConfigCommitError, ConfigPersistence, MsdTelemetry, NoopConfigPersistence, TransferTimings,
};
use od_nrf::storage::NrfFlashRegion;
use od_proto::config::{config_crc, encode_config, ConfigError};
use od_proto::generated::tlv_schema::{DisplayConfig, ManufacturerData, PowerOption, SystemConfig};
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;
use static_cell::StaticCell;

/// Default panel profile: Seeed EN04 (XIAO nRF52840) + 7.5" Gen2 800x480 mono (`EP75_800x480_GEN2`).
const EN04_PANEL_IC_TYPE: u16 = 0x0013;
const EN04_WIDTH: u16 = 800;
const EN04_HEIGHT: u16 = 480;
const FRAME_CAPACITY: usize = 96_000;

const PIN_NONE: u8 = 0xFF;
const PIN_BATTERY_ADC: u8 = 2; // P0.02 (AIN0)
const PIN_BATTERY_EN: u8 = 5; // P0.05
const PIN_EPD_RST: u8 = 15; // P0.15
const PIN_EPD_BUSY: u8 = 29; // P0.29
const PIN_EPD_DC: u8 = 31; // P0.31
const PIN_EPD_PWR: u8 = 43; // P1.11
const PIN_EPD_CS: u8 = 44; // P1.12
const PIN_SPI_CLK: u8 = 45; // P1.13
const PIN_SPI_MOSI: u8 = 47; // P1.15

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
    width: EN04_WIDTH,
    height: EN04_HEIGHT,
    color_scheme: wire::ColorScheme::Mono as u8,
    supports_partial: true,
};

const BOND_RECORD_LEN: usize = 48;
const BOND_MAGIC: [u8; 4] = *b"ODBN";

struct NrfConfigPersistence<'d> {
    flash: NrfFlashRegion<'d>,
    store: PersistentConfigStore,
    config_buf: [u8; MAX_PERSISTED_CONFIG_LEN],
    config_len: usize,
    reboot_flag: bool,
}

impl<'d> NrfConfigPersistence<'d> {
    fn boot(mut flash: NrfFlashRegion<'d>, default_blob: &[u8]) -> Self {
        let mut store = PersistentConfigStore::new();
        let mut config_buf = [0u8; MAX_PERSISTED_CONFIG_LEN];
        let config_len = match store.boot_and_load(&mut flash, default_blob, &mut config_buf) {
            Ok(outcome) => {
                if !matches!(outcome.recovery, BootRecovery::None) {
                    defmt::warn!(
                        "config boot recovery gen={} unconfirmed={}",
                        outcome.generation,
                        outcome.unconfirmed_boots
                    );
                }
                outcome.len
            }
            Err(_) => {
                defmt::warn!("config boot_and_load failed; using defaults");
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

impl ConfigPersistence for NrfConfigPersistence<'_> {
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
        od_nrf::power::reboot();
    }

    fn power_off(&mut self) -> bool {
        TELEMETRY.request_power_off();
        true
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
        if self.store.mark_boot_healthy(&mut self.flash).is_err() {
            defmt::warn!("mark_boot_healthy failed");
        }
    }

    fn msd_telemetry(&self) -> MsdTelemetry {
        current_msd_telemetry(self.reboot_flag)
    }

    fn on_transfer_timings(&mut self, t: &TransferTimings) {
        defmt::info!(
            "xfer ok={} ci={}->{}us phy={}M/{}M frames={} rx={} sacks={} ooo={} dup={} init={}us inflate={}us spi={}us xfer={}us refresh={}us total={}us",
            t.completed,
            t.start_conn_interval_us,
            t.conn_interval_us,
            t.tx_phy,
            t.rx_phy,
            t.frames_rx,
            t.bytes_rx,
            t.sacks_tx,
            t.ooo_frames,
            t.dup_frames,
            t.begin_frame_us,
            t.inflate_and_proto_us,
            t.spi_write_us,
            t.transfer_us,
            t.refresh_us,
            t.total_us,
        );
    }

    fn load_bond(&mut self) -> Option<od_device_ble::BondInformation> {
        let mut buf = [0u8; BOND_RECORD_LEN];
        self.flash.read_bond(&mut buf).ok()?;
        decode_bond_record(&buf)
    }

    fn save_bond(&mut self, bond: &od_device_ble::BondInformation) {
        let record = encode_bond_record(bond);
        if self.flash.write_bond(&record).is_err() {
            defmt::warn!("save_bond failed");
        }
    }
}

fn push_packet(dst: &mut [u8], pos: &mut usize, id: u8, body: &[u8]) {
    dst[*pos] = 0;
    dst[*pos + 1] = id;
    dst[*pos + 2..*pos + 2 + body.len()].copy_from_slice(body);
    *pos += 2 + body.len();
}

fn push_extended_packet(dst: &mut [u8], pos: &mut usize, number: u8, id: u8, body: &[u8]) {
    let body_len = u16::try_from(body.len()).unwrap_or(0);
    dst[*pos] = number;
    dst[*pos + 1] = id;
    dst[*pos + 2..*pos + 4].copy_from_slice(&body_len.to_le_bytes());
    dst[*pos + 4..*pos + 4 + body.len()].copy_from_slice(body);
    *pos += 4 + body.len();
}

/// Build the default Seeed EN04 (XIAO nRF52840) + `EP75_800x480_GEN2` Flex TLV config.
pub fn build_en04_config(out: &mut [u8]) -> Result<usize, ConfigError> {
    let mut pkts = [0u8; 2048];
    let mut pos = 0usize;

    let mut sys = SystemConfig::zeroed();
    sys.set_ic_type(wire::OD_IC_TYPE_NRF52840 as u16);
    sys.set_communication_modes(wire::OD_COMM_MODE_BLE as u8);
    sys.set_device_flags(
        (wire::OD_DEVICE_FLAG_PWR_PIN | wire::OD_DEVICE_FLAG_PWR_PIN_ACTIVE_LOW) as u8,
    );
    sys.set_pwr_pin(PIN_EPD_PWR);
    push_packet(&mut pkts, &mut pos, SystemConfig::<()>::ID, sys.as_bytes());

    let mut mfg = ManufacturerData::zeroed();
    mfg.set_manufacturer_id(1);
    mfg.set_board_type(1);
    mfg.set_board_revision(1);
    push_packet(
        &mut pkts,
        &mut pos,
        ManufacturerData::<()>::ID,
        mfg.as_bytes(),
    );

    let mut pwr = PowerOption::zeroed();
    pwr.set_power_mode(wire::PowerMode::Battery as u8);
    pwr.set_battery_capacity_mah(1000)?;
    pwr.set_sleep_timeout_ms(40_000);
    pwr.set_tx_power(8);
    pwr.set_battery_sense_pin(PIN_BATTERY_ADC);
    pwr.set_battery_sense_enable_pin(PIN_BATTERY_EN);
    pwr.set_capacity_estimator(wire::CapacityEstimator::LiIon as u8);
    pwr.set_voltage_scaling_factor(706);
    pwr.set_charge_enable_pin(PIN_NONE);
    pwr.set_charge_state_pin(PIN_NONE);
    push_packet(&mut pkts, &mut pos, PowerOption::<()>::ID, pwr.as_bytes());

    let mut disp = DisplayConfig::zeroed();
    disp.set_display_technology(wire::DisplayTechnology::EPaper as u8);
    disp.set_panel_ic_type(EN04_PANEL_IC_TYPE);
    disp.set_pixel_width(EN04_WIDTH);
    disp.set_pixel_height(EN04_HEIGHT);
    disp.set_active_width_mm(163);
    disp.set_active_height_mm(98);
    disp.set_color_scheme(wire::ColorScheme::Mono as u8);
    disp.set_transmission_modes(
        (wire::OD_TRANSMISSION_MODE_DIRECT_WRITE
            | wire::OD_TRANSMISSION_MODE_ZIP
            | wire::OD_TRANSMISSION_MODE_PIPE_WRITE) as u8,
    );
    disp.set_partial_update_support(wire::PartialUpdateSupport::Supported as u8);
    disp.set_reset_pin(PIN_EPD_RST);
    disp.set_busy_pin(PIN_EPD_BUSY);
    disp.set_dc_pin(PIN_EPD_DC);
    disp.set_cs_pin(PIN_EPD_CS);
    disp.set_data_pin(PIN_SPI_MOSI);
    disp.set_clk_pin(PIN_SPI_CLK);
    push_packet(
        &mut pkts,
        &mut pos,
        DisplayConfig::<()>::ID,
        disp.as_bytes(),
    );

    for pkt in od_device::generated::drive_presets::EP75_800X480_GEN2.packets {
        push_extended_packet(&mut pkts, &mut pos, pkt.number, pkt.id, pkt.body);
    }

    encode_config(&pkts[..pos], out)
}

pub fn build_default_power_config() -> DevicePowerConfig {
    let mut buf = [0u8; 2048];
    match build_en04_config(&mut buf) {
        Ok(len) => DevicePowerConfig::from_blob(&buf[..len]),
        Err(_) => DevicePowerConfig::default(),
    }
}

pub struct BootConfig<'d> {
    default_buf: [u8; 2048],
    default_len: usize,
    persistence: Option<NrfConfigPersistence<'d>>,
}

impl BootConfig<'_> {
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

pub fn boot_config<'d>(flash: Option<NrfFlashRegion<'d>>) -> BootConfig<'d> {
    let mut default_buf = [0u8; 2048];
    let default_len = match build_en04_config(&mut default_buf) {
        Ok(len) => len,
        Err(_) => {
            defmt::warn!("default EN04 config encode error");
            0
        }
    };
    let persistence =
        flash.map(|region| NrfConfigPersistence::boot(region, &default_buf[..default_len]));
    BootConfig {
        default_buf,
        default_len,
        persistence,
    }
}

pub async fn run<'d, C, SPI, DC, RST, BUSY, P>(
    controller: C,
    spi: SPI,
    dc: DC,
    rst: RST,
    busy: BUSY,
    stage: &mut [u8],
    boot: BootConfig<'d>,
) where
    C: od_device_ble::LinkController,
    SPI: SpiDevice,
    DC: OutputPin<Error = P>,
    RST: OutputPin<Error = P>,
    BUSY: InputPin<Error = P> + Wait,
{
    static DEFAULT_CONFIG: StaticCell<[u8; 2048]> = StaticCell::new();
    let default_storage = DEFAULT_CONFIG.init([0u8; 2048]);
    default_storage[..boot.default_len].copy_from_slice(&boot.default_buf[..boot.default_len]);
    let default_blob = &default_storage[..boot.default_len];

    let mut app_cfg = od_device_ble::ApplicationConfiguration {
        name: "OD-nRF52",
        display: DISPLAY_CONFIG,
        target: FirmwareTarget::Nrf52840,
        panel_ic_type: EN04_PANEL_IC_TYPE,
        board: Some("en04"),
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
            let sink =
                FlexDisplaySink::new(spi, dc, rst, busy, stage, &active_storage[..active_len]);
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
            app_cfg.display = DisplayConfiguration::from_blob_or(
                &active_storage[..boot.default_len],
                DISPLAY_CONFIG,
            );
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
