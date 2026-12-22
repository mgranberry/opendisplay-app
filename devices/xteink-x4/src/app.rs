use embassy_time::Instant;
use od_device::config::DevicePowerConfig;
use od_device::control::{FW_VERSION_STR, MsdTelemetry};
#[cfg(feature = "wifi")]
use od_device::control::MSD_PAYLOAD_LEN;
#[cfg(not(feature = "sleep-diagnostics"))]
use od_device::control::MSD_EXTRA_DYNAMIC_LEN;
use od_device::flex_epd::FlexDisplaySink;
#[cfg(feature = "wifi")]
use od_device::lease::{LeasedDisplaySink, SharedDisplayPool};
use od_device::power::BoardTelemetry;
use od_device::storage::{BootRecovery, PersistentConfigStore, MAX_PERSISTED_CONFIG_LEN};
use od_device::{DisplayConfiguration, DisplaySink, PartialRect, RefreshMode};
use od_device_ble::offline_erase::OfflineEraseFlash;
use od_device_ble::{ConfigCommitError, ConfigPersistence, TransferTimings};
use od_esp32::storage::EspFlashRegion;
use od_proto::config::ConfigError;
use od_proto::generated::tlv_schema::{
    BinaryInputs, DisplayConfig, ManufacturerData, PowerOption, SystemConfig,
};
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;
use static_cell::StaticCell;

use od_device::generated::drive_presets::{DrivePreset, DrivePresetPacket, EP426_800X480};

/// SSD1677 (`EP426_800x480`) fast refresh mode (`0xAE`, mode 3, name `"fast"`):
/// identical init + RAM write (`0x24`) to `EP426_800X480` mode 0 (`"full"`),
/// followed by the SSD1677 OTP fast-LUT activation tail (`0x1A 0x5A 0x00`,
/// `0x22 0x91`, `0x20`, `Busy`, `0x22 0xC7`, `0x20`, `Busy`, `End`).
const X4_FAST_MODE_BODY: &[u8] = &[
    0x00, 0x03, 0x66, 0x61, 0x73, 0x74, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x5e, 0x00, 0x01, 0x12, 0x00, 0x01, 0x02, 0x18, 0x80, 0x06,
    0x0c, 0xae, 0xc7, 0xc3, 0xc0, 0x80, 0x04, 0x01, 0xdf, 0x01, 0x02, 0x02, 0x3c, 0x01, 0x02,
    0x11, 0x02, 0x05, 0x44, 0x1f, 0x03, 0x00, 0x00, 0x03, 0x4e, 0x1f, 0x03, 0x05, 0x45, 0x00,
    0x00, 0xdf, 0x01, 0x03, 0x4f, 0x00, 0x00, 0x00, 0x01, 0x02, 0x11, 0x02, 0x05, 0x44, 0x1f,
    0x03, 0x00, 0x00, 0x05, 0x45, 0x00, 0x00, 0xdf, 0x01, 0x03, 0x4e, 0x1f, 0x03, 0x03, 0x4f,
    0x00, 0x00, 0x01, 0x24, 0x00, 0x03, 0x03, 0x1a, 0x5a, 0x00, 0x02, 0x22, 0x91, 0x01, 0x20,
    0x00, 0x01, 0x02, 0x22, 0xc7, 0x01, 0x20, 0x00, 0x01, 0x00, 0x00,
];

const X4_PANEL_PACKETS: &[DrivePresetPacket] = &[
    EP426_800X480.packets[0],
    EP426_800X480.packets[1],
    EP426_800X480.packets[2],
    EP426_800X480.packets[3],
    DrivePresetPacket {
        number: 3,
        id: 0xAE,
        body: X4_FAST_MODE_BODY,
    },
];

const PANEL: DrivePreset = DrivePreset {
    packets: X4_PANEL_PACKETS,
    ..EP426_800X480
};
const X4_PANEL_IC_TYPE: u16 = PANEL.panel_ic_type;
const X4_WIDTH: u16 = PANEL.width;
const X4_HEIGHT: u16 = PANEL.height;
/// Streaming frame-size upper bound (allocates zero RAM; allows up to 13.3" 4bpp Spectra 6).
const FRAME_CAPACITY: usize = 1_048_576;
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

#[cfg(feature = "wifi")]
static WIFI_MSD_CHANGED: embassy_sync::signal::Signal<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    (),
> = embassy_sync::signal::Signal::new();

#[cfg(feature = "wifi")]
static WIFI_POWER_CHANGED: embassy_sync::signal::Signal<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    (),
> = embassy_sync::signal::Signal::new();

pub fn notify_msd_changed() {
    od_device_ble::notify_msd_telemetry_changed();
    #[cfg(feature = "wifi")]
    WIFI_MSD_CHANGED.signal(());
}

#[cfg(feature = "wifi")]
pub async fn wait_msd_changed() {
    WIFI_MSD_CHANGED.wait().await;
}

#[cfg(feature = "wifi")]
pub fn notify_wifi_power_changed() {
    WIFI_POWER_CHANGED.signal(());
}

#[cfg(feature = "wifi")]
pub async fn wait_wifi_power_changed() {
    WIFI_POWER_CHANGED.wait().await;
}

fn current_extra_dynamic_data() -> [u8; od_device::control::MSD_EXTRA_DYNAMIC_LEN] {
    #[cfg(feature = "sleep-diagnostics")]
    {
        crate::sleep_diagnostics::payload()
    }
    #[cfg(not(feature = "sleep-diagnostics"))]
    {
        [0; MSD_EXTRA_DYNAMIC_LEN]
    }
}

#[cfg(feature = "wifi")]
pub fn current_msd_bytes() -> Option<[u8; MSD_PAYLOAD_LEN]> {
    Some(TELEMETRY.msd_payload(current_extra_dynamic_data()))
}

fn log_transfer_timings(t: &TransferTimings) {
    let rate_bps = if t.transfer_us > 0 {
        (u64::from(t.bytes_rx).saturating_mul(1_000_000)) / t.transfer_us
    } else {
        0
    };
    esp_println::println!(
        "xfer tx={} ok={} ci={}->{}us phy={}M/{}M rssi={}dBm frames={} rx_bytes={} rate={}B/s sacks={} ooo={} dup={} init={}us dispatch={}us (inflate={}us proto={}us spi={}us) pkt2spi={}/{}/{}us transfer={}us refresh={}us total={}us idle={}us",
        t.transport.as_str(),
        t.completed,
        t.start_conn_interval_us,
        t.conn_interval_us,
        t.tx_phy,
        t.rx_phy,
        t.rssi_dbm,
        t.frames_rx,
        t.bytes_rx,
        rate_bps,
        t.sacks_tx,
        t.ooo_frames,
        t.dup_frames,
        t.begin_frame_us,
        t.ble_dispatch_us,
        t.inflate_us,
        t.proto_us,
        t.spi_write_us,
        t.pkt_to_spi_min_us,
        t.avg_pkt_to_spi_us(),
        t.pkt_to_spi_max_us,
        t.transfer_us,
        t.refresh_us,
        t.total_us,
        t.idle_wait_us,
    );
    crate::notify_wake_opportunity();
}

pub fn current_msd_telemetry() -> MsdTelemetry {
    TELEMETRY.msd_telemetry(current_extra_dynamic_data())
}

const DISPLAY_CONFIG: DisplayConfiguration = DisplayConfiguration {
    width: X4_WIDTH,
    height: X4_HEIGHT,
    color_scheme: X4_COLOR_SCHEME,
    supports_partial: true,
};

pub static CLAIM_WINDOW: embassy_sync::blocking_mutex::Mutex<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    od_device::security::ClaimWindow,
> = embassy_sync::blocking_mutex::Mutex::new(od_device::security::ClaimWindow::new());

/// Stable, non-zero 8-byte SEC2 device UID derived from factory Bluetooth eFuse MAC (`A15`).
pub fn sec2_uid() -> [u8; 8] {
    let mac = esp_hal::efuse::interface_mac_address(esp_hal::efuse::InterfaceMacAddress::Bluetooth);
    let b = mac.as_bytes();
    [b[0], b[1], b[2], 0xFF, 0xFE, b[3], b[4], b[5]]
}

/// Opens the bounded physical SEC2 claim window (`DEFAULT_CLAIM_WINDOW_SECS`, `A14`).
pub fn open_claim_window() {
    let now_secs = embassy_time::Instant::now().as_secs() as u32;
    CLAIM_WINDOW.lock(|w| {
        w.open(now_secs, od_device::security::DEFAULT_CLAIM_WINDOW_SECS);
    });
}

/// Remaining seconds in the active physical claim window (`0` when closed/expired).
pub fn claim_window_remaining_s() -> u16 {
    let now_secs = embassy_time::Instant::now().as_secs() as u32;
    CLAIM_WINDOW.lock(|w| w.remaining_seconds(now_secs))
}

/// Active physical claim window generation (`None` when closed/expired).
pub fn claim_window_generation() -> Option<u32> {
    let now_secs = embassy_time::Instant::now().as_secs() as u32;
    CLAIM_WINDOW.lock(|w| w.active_generation(now_secs))
}

/// Reserves `generation` exclusively before starting durable claim persistence,
/// returning a unique nonzero attempt token on success.
pub fn try_reserve_claim_window(generation: u32) -> Option<u32> {
    let now_secs = embassy_time::Instant::now().as_secs() as u32;
    CLAIM_WINDOW.lock(|w| w.try_reserve(now_secs, generation))
}

/// Releases `token` reservation on failed claim persistence.
pub fn release_claim_window_reservation(token: u32) {
    CLAIM_WINDOW.lock(|w| w.release_reservation(token));
}

/// Consumes `token` reservation after durable claim commit succeeds.
pub fn consume_claim_window_reservation(token: u32) {
    CLAIM_WINDOW.lock(|w| w.consume_reservation(token));
}

/// Single board-level crypto adapter shared across X4 BLE-only, concurrent BLE,
/// and concurrent Wi-Fi persistence/control structs.
#[derive(Clone, Copy)]
struct X4BoardCrypto {
    hw_aes: Option<&'static od_esp32::crypto::EspHwAes<'static>>,
}

impl od_device::control::BoardCrypto for X4BoardCrypto {
    fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
        od_esp32::crypto::EspRngSource::new().fill_bytes(dest);
        true
    }

    fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
        match self.hw_aes {
            Some(hw) => hw,
            None => &od_device::control::SoftwareAes128,
        }
    }

    fn sec2_uid(&self) -> [u8; 8] {
        sec2_uid()
    }

    fn sec2_claim_window_s(&self) -> u16 {
        claim_window_remaining_s()
    }

    fn sec2_claim_generation(&self) -> Option<u32> {
        claim_window_generation()
    }

    fn try_reserve_sec2_claim(&mut self, generation: u32) -> Option<u32> {
        try_reserve_claim_window(generation)
    }

    fn release_sec2_claim_reservation(&mut self, token: u32) {
        release_claim_window_reservation(token);
    }

    fn consume_sec2_claim_reservation(&mut self, token: u32) {
        consume_claim_window_reservation(token);
    }
}

struct X4ConfigPersistence<'d> {
    flash: Option<OfflineEraseFlash<EspFlashRegion<'d>>>,
    store: PersistentConfigStore,
    active_config: &'static [u8],
    crypto: X4BoardCrypto,
    boot_loaded: bool,
    ota_settled: bool,
    committed_new_config: bool,
}

impl<'d> X4ConfigPersistence<'d> {
    fn init_in_place(
        &mut self,
        flash: Option<EspFlashRegion<'d>>,
        default_blob: &[u8],
        config_buf: &'static mut [u8; MAX_PERSISTED_CONFIG_LEN],
    ) {
        self.flash = None;
        self.store = PersistentConfigStore::new();
        TELEMETRY.set_reboot_flag(true);
        self.boot_loaded = false;
        self.ota_settled = false;
        self.committed_new_config = false;
        let len = match flash {
            Some(mut region) => match self.store.boot_and_load(
                &mut region,
                default_blob,
                config_buf,
            ) {
                Ok(outcome) => {
                    self.boot_loaded = true;
                    if !matches!(outcome.recovery, BootRecovery::None) {
                        esp_println::println!(
                            "config boot recovery={:?} gen={} unconfirmed={}",
                            outcome.recovery,
                            outcome.generation,
                            outcome.unconfirmed_boots
                        );
                    }
                    match OfflineEraseFlash::open(region, &self.store) {
                        Ok(driver) => self.flash = Some(driver),
                        Err(err) => esp_println::println!("bond journal read failed: {:?}", err),
                    }
                    outcome.len
                }
                Err(err) => {
                    esp_println::println!("config boot_and_load failed: {:?}", err);
                    // No known active slot: never guess which sector is safe to erase.
                    let len = default_blob.len().min(MAX_PERSISTED_CONFIG_LEN);
                    config_buf[..len].copy_from_slice(&default_blob[..len]);
                    len
                }
            },
            None => {
                let len = default_blob.len().min(MAX_PERSISTED_CONFIG_LEN);
                config_buf[..len].copy_from_slice(&default_blob[..len]);
                len
            }
        };
        self.active_config = &config_buf[..len];
    }
}

impl ConfigPersistence for X4ConfigPersistence<'_> {
    fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
        od_device::control::BoardCrypto::fill_auth_random(&mut self.crypto, dest)
    }

    fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
        od_device::control::BoardCrypto::aes_engine(&self.crypto)
    }

    fn sec2_uid(&self) -> [u8; 8] {
        od_device::control::BoardCrypto::sec2_uid(&self.crypto)
    }

    fn sec2_claim_window_s(&self) -> u16 {
        od_device::control::BoardCrypto::sec2_claim_window_s(&self.crypto)
    }

    fn sec2_claim_generation(&self) -> Option<u32> {
        od_device::control::BoardCrypto::sec2_claim_generation(&self.crypto)
    }

    fn try_reserve_sec2_claim(&mut self, generation: u32) -> Option<u32> {
        od_device::control::BoardCrypto::try_reserve_sec2_claim(&mut self.crypto, generation)
    }

    fn release_sec2_claim_reservation(&mut self, token: u32) {
        od_device::control::BoardCrypto::release_sec2_claim_reservation(&mut self.crypto, token);
    }

    fn consume_sec2_claim_reservation(&mut self, token: u32) {
        od_device::control::BoardCrypto::consume_sec2_claim_reservation(&mut self.crypto, token);
    }

    fn current_config(&self) -> &[u8] {
        self.active_config
    }

    async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ConfigCommitError> {
        if blob.len() > MAX_PERSISTED_CONFIG_LEN
            || od_device::DisplayProfile::validate_for_commit(blob, FRAME_CAPACITY).is_none()
        {
            return Err(ConfigCommitError::Failed);
        }
        let flash = self.flash.as_mut().ok_or(ConfigCommitError::Failed)?;
        self.store
            .commit_async(flash, blob)
            .await
            .map_err(|err| match err {
                od_device::storage::StorageError::Busy
                | od_device::storage::StorageError::Flash(
                    od_device_ble::offline_erase::Error::NotPrepared,
                ) => ConfigCommitError::Busy,
                _ => ConfigCommitError::Failed,
            })?;
        // `CMD_CONFIG_WRITE` always reboots immediately after committing to flash,
        // so `active_config` stays frozen for the rest of this boot.
        self.committed_new_config = true;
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

    #[cfg(feature = "sleep-diagnostics")]
    fn sleep_trace(&self, request: &[u8], out: &mut [u8]) -> Option<usize> {
        crate::sleep_diagnostics::page(request, out)
    }

    fn on_ble_connected(&mut self, connected: bool) {
        TELEMETRY.set_ble_connected(connected);

        #[cfg(feature = "sleep-diagnostics")]
        crate::sleep_diagnostics::on_ble_link_change(connected);
        if !connected {
            crate::notify_wake_opportunity();
        }
    }

    fn on_ble_transfer_active(&mut self, active: bool) {
        TELEMETRY.set_ble_transfer_active(active);
        #[cfg(feature = "dynamic-cpu-clock")]
        if active {
            od_esp32::power::set_awake_cpu_speed(true);
        }
    }

    fn allow_write(&self) -> bool {
        TELEMETRY.is_safe_for_write()
    }

    fn reboot_flag(&self) -> bool {
        TELEMETRY.reboot_flag()
    }

    fn clear_reboot_flag(&mut self) {
        if TELEMETRY.clear_reboot_flag() {
            notify_msd_changed();
        }
    }

    async fn mark_healthy(&mut self) {
        // Boot-health clearing and inactive-slot reclamation are deferred to
        // `confirm_advertising_healthy()`, which runs offline between advertising
        // windows once BLE advertising survives the stable runtime interval.
    }

    async fn confirm_advertising_healthy(&mut self) -> bool {
        if !self.allow_write() {
            return false;
        }
        let mut settled = true;
        if let Some(flash) = self.flash.as_mut() {
            if self.committed_new_config {
                // Preserve `store.inactive_sector()` (the previous known-good config)
                // across the upcoming reboot into the newly committed config.
                if !self.store.is_boot_healthy() {
                    if let Err(err) = flash.mark_boot_healthy_only(&mut self.store) {
                        esp_println::println!("offline boot health mark failed: {:?}", err);
                        settled = false;
                    }
                }
            } else if !self.store.is_boot_healthy() || flash.has_pending_work() {
                if let Err(err) = flash.prepare(&mut self.store) {
                    esp_println::println!("offline flash preparation failed: {:?}", err);
                    settled = false;
                }
            }
        } else if self.boot_loaded {
            settled = false;
        }
        if !self.ota_settled {
            let outcome = crate::ota::mark_ota_valid();
            esp_println::println!("ble: advertising confirmed, ota={outcome:?}");
            self.ota_settled = outcome.is_settled();
        }
        settled && self.ota_settled
    }

    async fn on_ble_offline(&mut self) {
        if self.committed_new_config || !self.store.is_boot_healthy() || !self.allow_write() {
            return;
        }
        if let Some(flash) = self.flash.as_mut() {
            if flash.has_pending_work() {
                if let Err(err) = flash.prepare(&mut self.store) {
                    esp_println::println!("offline flash maintenance failed: {:?}", err);
                }
            }
        }
    }

    fn on_ble_fatal(&mut self, msg: core::fmt::Arguments<'_>) {
        esp_println::println!("ble: fatal error ({}), rebooting", msg);
        od_esp32::power::reboot();
    }

    fn msd_telemetry(&self) -> MsdTelemetry {
        current_msd_telemetry()
    }

    fn on_ble_status(&mut self, msg: core::fmt::Arguments<'_>) {
        esp_println::println!("ble: {}", msg);
    }

    fn on_transfer_timings(&mut self, t: &TransferTimings) {
        log_transfer_timings(t);
    }

    fn load_bond(&mut self) -> Option<od_device_ble::BondInformation> {
        self.flash.as_ref()?.load_bond()
    }

    async fn save_bond(
        &mut self,
        bond: &od_device_ble::BondInformation,
    ) -> Result<(), ConfigCommitError> {
        let flash = self.flash.as_mut().ok_or(ConfigCommitError::Failed)?;
        if let Err(err) = flash.save_bond(bond).await {
            esp_println::println!("save_bond deferred/failed: {:?}", err);
            return Err(match err {
                od_device_ble::offline_erase::Error::NotPrepared => ConfigCommitError::Busy,
                _ => ConfigCommitError::Failed,
            });
        }
        Ok(())
    }
}

fn build_x4_config(out: &mut [u8]) -> Result<usize, ConfigError> {
    let mut sys = SystemConfig::zeroed();
    sys.set_ic_type(wire::OD_IC_TYPE_ESP32C3 as u16);
    sys.set_communication_modes(wire::OD_COMM_MODE_BLE as u8);
    sys.set_device_flags(wire::OD_DEVICE_FLAG_PWR_LATCH as u8);
    sys.set_pwr_pin(PIN_NONE);
    sys.set_pwr_pin_2(PIN_PWR_LATCH);
    sys.set_pwr_pin_3(PIN_PWR_BUTTON);

    let mut mfg = ManufacturerData::zeroed();
    mfg.set_board_revision(1);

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

    let mut disp = DisplayConfig::zeroed();
    disp.set_display_technology(wire::DisplayTechnology::EPaper as u8);
    disp.set_active_width_mm(93);
    disp.set_active_height_mm(56);
    disp.set_reset_pin(PIN_EPD_RST);
    disp.set_busy_pin(PIN_EPD_BUSY);
    disp.set_dc_pin(PIN_EPD_DC);
    disp.set_cs_pin(PIN_EPD_CS);
    disp.set_data_pin(PIN_SPI_MOSI);
    disp.set_clk_pin(PIN_SPI_CLK);
    disp.set_partial_update_support(if cfg!(feature = "gray4") {
        wire::PartialUpdateSupport::None as u8
    } else {
        wire::PartialUpdateSupport::Supported as u8
    });
    disp.set_color_scheme(X4_COLOR_SCHEME);
    disp.set_transmission_modes(
        (wire::OD_TRANSMISSION_MODE_DIRECT_WRITE
            | wire::OD_TRANSMISSION_MODE_PIPE_WRITE
            | wire::OD_TRANSMISSION_MODE_STREAMING_DECOMPRESSION) as u8,
    );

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

    od_device::board_config::BoardConfig {
        system: sys,
        manufacturer: mfg,
        power: pwr,
        display: disp,
        buttons: bin,
        panel: &PANEL,
    }
    .encode::<1280>(out)
}

pub struct BootConfig<'d> {
    persistence: X4ConfigPersistence<'d>,
    default_len: usize,
}

impl<'d> BootConfig<'d> {
    pub fn current_config(&self) -> &'static [u8] {
        self.persistence.active_config
    }

    pub fn spi_speed_hz(&self, default_hz: u32) -> u32 {
        od_device::config::spi_speed_hz_from_blob(self.current_config(), default_hz)
    }
}

#[inline(never)]
pub fn boot_config(
    flash: Option<EspFlashRegion<'static>>,
    default_scratch: &mut [u8],
) -> &'static mut BootConfig<'static> {
    static ACTIVE_CONFIG_BUF: StaticCell<[u8; MAX_PERSISTED_CONFIG_LEN]> = StaticCell::new();
    let config_buf = {
        let slot = ACTIVE_CONFIG_BUF.uninit();
        // SAFETY: `[u8; N]` is valid for all-zero bit patterns; zeroing in place keeps
        // the 4 KiB config buffer off `embassy_main_task`'s stack.
        unsafe {
            slot.as_mut_ptr().write_bytes(0, 1);
            slot.assume_init_mut()
        }
    };
    static BOOT_CONFIG: StaticCell<BootConfig<'static>> = StaticCell::new();
    let boot = BOOT_CONFIG.init_with(|| BootConfig {
        persistence: X4ConfigPersistence {
            flash: None,
            store: PersistentConfigStore::new(),
            active_config: &[],
            crypto: X4BoardCrypto { hw_aes: None },
            boot_loaded: false,
            ota_settled: false,
            committed_new_config: false,
        },
        default_len: 0,
    });
    boot.default_len = match build_x4_config(default_scratch) {
        Ok(len) => len,
        Err(err) => {
            esp_println::println!("config encode error: {:?}", err);
            0
        }
    };
    boot.persistence
        .init_in_place(flash, &default_scratch[..boot.default_len], config_buf);
    boot
}

struct TimedBootSink<'a, S> {
    inner: &'a mut S,
    init_us: u64,
    spi_us: u64,
    refresh_us: u64,
}

impl<S: DisplaySink> DisplaySink for TimedBootSink<'_, S> {
    type Error = S::Error;

    fn select_drive_mode(&mut self, mode: Option<u8>) {
        self.inner.select_drive_mode(mode);
    }

    fn set_keep_awake(&mut self, keep_awake: bool) {
        self.inner.set_keep_awake(keep_awake);
    }

    async fn begin_frame(
        &mut self,
        display: DisplayConfiguration,
        partial_rect: Option<PartialRect>,
    ) -> Result<(), Self::Error> {
        let t0 = Instant::now();
        self.inner
            .set_temperature_c(od_device::temp_c_from_half_c(
                TELEMETRY.snapshot().temperature_half_c,
            ));
        let res = self.inner.begin_frame(display, partial_rect).await;
        self.init_us += t0.elapsed().as_micros();
        res
    }

    async fn write_chunk(&mut self, offset: usize, packed: &[u8]) -> Result<(), Self::Error> {
        let t0 = Instant::now();
        let res = self.inner.write_chunk(offset, packed).await;
        self.spi_us += t0.elapsed().as_micros();
        res
    }

    async fn refresh(&mut self, mode: RefreshMode) -> Result<(), Self::Error> {
        let t0 = Instant::now();
        let res = self.inner.refresh(mode).await;
        self.refresh_us += t0.elapsed().as_micros();
        res
    }

    async fn abort(&mut self) {
        self.inner.abort().await;
    }
}

async fn run_timed_boot_screen<S: DisplaySink>(
    sink: &mut S,
    display: DisplayConfiguration,
    info: &od_device::boot_screen::BootScreenInfo<'_>,
) {
    if !TELEMETRY.is_safe_for_write() {
        esp_println::println!(
            "boot_screen skipped: low battery ({}mV, usb={})",
            info.battery_mv,
            info.usb_powered
        );
        return;
    }
    let t0 = Instant::now();
    let mut timed = TimedBootSink {
        inner: sink,
        init_us: 0,
        spi_us: 0,
        refresh_us: 0,
    };
    let ok = od_device::boot_screen::render_boot_screen(&mut timed, display, info)
        .await
        .is_ok();
    let total_us = t0.elapsed().as_micros();
    let cpu_us = total_us.saturating_sub(timed.init_us + timed.spi_us + timed.refresh_us);
    esp_println::println!(
        "boot_screen ok={} total={}ms (cpu={}ms spi={}ms init={}ms refresh={}ms)",
        ok,
        total_us / 1000,
        cpu_us / 1000,
        timed.spi_us / 1000,
        timed.init_us / 1000,
        timed.refresh_us / 1000,
    );
}

#[cfg(feature = "wifi")]
static SHARED_COMMITTED_ETAG: od_device::SharedCommittedEtag =
    od_device::SharedCommittedEtag::new();

#[inline(never)]
fn init_shared_device(
    display: DisplayConfiguration,
) -> Option<&'static core::cell::RefCell<od_device::SharedDevice<FRAME_CAPACITY>>> {
    static SHARED_DEVICE: StaticCell<core::cell::RefCell<od_device::SharedDevice<FRAME_CAPACITY>>> =
        StaticCell::new();
    match od_device::SharedDevice::<FRAME_CAPACITY>::new(display) {
        Ok(dev) => {
            #[cfg(feature = "wifi")]
            let dev = dev.with_shared_etag(&SHARED_COMMITTED_ETAG);
            Some(SHARED_DEVICE.init(core::cell::RefCell::new(dev)))
        }
        Err(err) => {
            esp_println::println!("ble: device init failed: {:?}", err);
            None
        }
    }
}

pub type X4Controller = od_esp32::ble::BleController<'static>;
pub type X4SpiDevice = embassy_embedded_hal::shared_bus::asynch::spi::SpiDevice<
    'static,
    embassy_sync::blocking_mutex::raw::NoopRawMutex,
    esp_hal::spi::master::SpiDma<'static, esp_hal::Async>,
    esp_hal::gpio::Output<'static>,
>;
pub type X4DisplaySink = FlexDisplaySink<
    'static,
    X4SpiDevice,
    esp_hal::gpio::Output<'static>,
    esp_hal::gpio::Output<'static>,
    esp_hal::gpio::Input<'static>,
>;

#[embassy_executor::task]
async fn ble_runner_task(stack: &'static od_device_ble::BleStack<'static, X4Controller>) {
    let mut runner = stack.runner();
    let res = runner.run().await;
    esp_println::println!("ble: runner exited unexpectedly ({:?}), rebooting", res);
    od_esp32::power::reboot();
}

#[cfg(feature = "wifi")]
#[inline(never)]
fn init_wifi_device(
    display: DisplayConfiguration,
) -> Option<&'static mut od_device::SharedDevice<FRAME_CAPACITY>> {
    static WIFI_DEVICE: StaticCell<od_device::SharedDevice<FRAME_CAPACITY>> = StaticCell::new();
    match od_device::SharedDevice::<FRAME_CAPACITY>::new(display) {
        Ok(dev) => Some(WIFI_DEVICE.init(dev.with_shared_etag(&SHARED_COMMITTED_ETAG))),
        Err(err) => {
            esp_println::println!("wifi: device init failed: {:?}", err);
            None
        }
    }
}

#[cfg(feature = "wifi")]
struct SharedBlePersistence {
    mutex: &'static embassy_sync::mutex::Mutex<
        embassy_sync::blocking_mutex::raw::NoopRawMutex,
        &'static mut X4ConfigPersistence<'static>,
    >,
    active_blob: &'static [u8],
    crypto: X4BoardCrypto,
}

#[cfg(feature = "wifi")]
impl ConfigPersistence for SharedBlePersistence {
    fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
        od_device::control::BoardCrypto::fill_auth_random(&mut self.crypto, dest)
    }

    fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
        od_device::control::BoardCrypto::aes_engine(&self.crypto)
    }

    fn sec2_uid(&self) -> [u8; 8] {
        od_device::control::BoardCrypto::sec2_uid(&self.crypto)
    }

    fn sec2_claim_window_s(&self) -> u16 {
        od_device::control::BoardCrypto::sec2_claim_window_s(&self.crypto)
    }

    fn sec2_claim_generation(&self) -> Option<u32> {
        od_device::control::BoardCrypto::sec2_claim_generation(&self.crypto)
    }

    fn try_reserve_sec2_claim(&mut self, generation: u32) -> Option<u32> {
        od_device::control::BoardCrypto::try_reserve_sec2_claim(&mut self.crypto, generation)
    }

    fn release_sec2_claim_reservation(&mut self, token: u32) {
        od_device::control::BoardCrypto::release_sec2_claim_reservation(&mut self.crypto, token);
    }

    fn consume_sec2_claim_reservation(&mut self, token: u32) {
        od_device::control::BoardCrypto::consume_sec2_claim_reservation(&mut self.crypto, token);
    }

    fn current_config(&self) -> &[u8] {
        self.active_blob
    }

    async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ConfigCommitError> {
        self.mutex.lock().await.commit_config(blob).await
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

    #[cfg(feature = "sleep-diagnostics")]
    fn sleep_trace(&self, request: &[u8], out: &mut [u8]) -> Option<usize> {
        crate::sleep_diagnostics::page(request, out)
    }

    fn on_ble_connected(&mut self, connected: bool) {
        TELEMETRY.set_ble_connected(connected);
        #[cfg(feature = "sleep-diagnostics")]
        crate::sleep_diagnostics::on_ble_link_change(connected);
        if !connected {
            crate::notify_wake_opportunity();
        }
    }

    fn on_ble_transfer_active(&mut self, active: bool) {
        TELEMETRY.set_ble_transfer_active(active);
    }

    fn allow_write(&self) -> bool {
        TELEMETRY.is_safe_for_write()
    }

    fn reboot_flag(&self) -> bool {
        TELEMETRY.reboot_flag()
    }

    fn clear_reboot_flag(&mut self) {
        if TELEMETRY.clear_reboot_flag() {
            notify_msd_changed();
        }
    }

    async fn mark_healthy(&mut self) {}

    async fn confirm_advertising_healthy(&mut self) -> bool {
        self.mutex.lock().await.confirm_advertising_healthy().await
    }

    async fn on_ble_offline(&mut self) {
        self.mutex.lock().await.on_ble_offline().await;
    }

    fn on_ble_fatal(&mut self, msg: core::fmt::Arguments<'_>) {
        esp_println::println!("ble: fatal error ({}), rebooting", msg);
        od_esp32::power::reboot();
    }

    fn msd_telemetry(&self) -> MsdTelemetry {
        current_msd_telemetry()
    }

    fn on_ble_status(&mut self, msg: core::fmt::Arguments<'_>) {
        esp_println::println!("ble: {}", msg);
    }

    fn on_transfer_timings(&mut self, t: &TransferTimings) {
        log_transfer_timings(t);
    }

    fn load_bond(&mut self) -> Option<od_device_ble::BondInformation> {
        self.mutex.try_lock().ok()?.load_bond()
    }

    async fn save_bond(
        &mut self,
        bond: &od_device_ble::BondInformation,
    ) -> Result<(), ConfigCommitError> {
        self.mutex.lock().await.save_bond(bond).await
    }
}

#[cfg(feature = "wifi")]
struct SharedWifiControl {
    mutex: &'static embassy_sync::mutex::Mutex<
        embassy_sync::blocking_mutex::raw::NoopRawMutex,
        &'static mut X4ConfigPersistence<'static>,
    >,
    active_blob: &'static [u8],
    crypto: X4BoardCrypto,
    ident: od_device::control::DeviceIdentConfig,
}

#[cfg(feature = "wifi")]
impl od_device::control::DeviceControl for SharedWifiControl {
    fn ident(&self) -> od_device::control::DeviceIdentConfig {
        self.ident
    }

    fn current_config(&self) -> &[u8] {
        self.active_blob
    }

    async fn commit_config(
        &mut self,
        blob: &[u8],
    ) -> Result<(), od_device::control::ControlCommitError> {
        self.mutex
            .lock()
            .await
            .commit_config(blob)
            .await
            .map_err(|e| match e {
                ConfigCommitError::Busy => od_device::control::ControlCommitError::Busy,
                ConfigCommitError::Failed => od_device::control::ControlCommitError::Failed,
            })
    }

    fn allow_write(&self) -> bool {
        TELEMETRY.is_safe_for_write()
    }

    fn clear_reboot_flag(&mut self) {
        if TELEMETRY.clear_reboot_flag() {
            notify_msd_changed();
        }
    }

    fn msd_payload(&self) -> Option<[u8; MSD_PAYLOAD_LEN]> {
        current_msd_bytes()
    }

    fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
        od_device::control::BoardCrypto::fill_auth_random(&mut self.crypto, dest)
    }

    fn temperature_c(&self) -> i8 {
        od_device::temp_c_from_half_c(TELEMETRY.snapshot().temperature_half_c)
    }

    fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
        od_device::control::BoardCrypto::aes_engine(&self.crypto)
    }

    fn sec2_uid(&self) -> [u8; 8] {
        od_device::control::BoardCrypto::sec2_uid(&self.crypto)
    }

    fn sec2_claim_window_s(&self) -> u16 {
        od_device::control::BoardCrypto::sec2_claim_window_s(&self.crypto)
    }

    fn sec2_claim_generation(&self) -> Option<u32> {
        od_device::control::BoardCrypto::sec2_claim_generation(&self.crypto)
    }

    fn try_reserve_sec2_claim(&mut self, generation: u32) -> Option<u32> {
        od_device::control::BoardCrypto::try_reserve_sec2_claim(&mut self.crypto, generation)
    }

    fn release_sec2_claim_reservation(&mut self, token: u32) {
        od_device::control::BoardCrypto::release_sec2_claim_reservation(&mut self.crypto, token);
    }

    fn consume_sec2_claim_reservation(&mut self, token: u32) {
        od_device::control::BoardCrypto::consume_sec2_claim_reservation(&mut self.crypto, token);
    }

    fn power_off(&mut self) -> bool {
        if TELEMETRY.has_pwr_latch() {
            TELEMETRY.request_power_off();
            true
        } else {
            false
        }
    }

    fn on_transfer_timings(&mut self, t: &TransferTimings) {
        log_transfer_timings(t);
    }

    fn reboot(&mut self) -> ! {
        od_esp32::power::reboot();
    }
}

#[cfg(feature = "wifi")]
struct WifiServerInputs {
    wifi: esp_hal::peripherals::WIFI<'static>,
    creds: crate::wifi::WifiCredentials,
    ble_mac: [u8; 6],
    display: DisplayConfiguration,
    device: &'static mut od_device::SharedDevice<FRAME_CAPACITY>,
    sink: LeasedDisplaySink<'static, X4DisplaySink>,
    control: SharedWifiControl,
    ota_sink: crate::ota::EspOtaSink,
}

#[cfg(feature = "wifi")]
#[embassy_executor::task]
async fn wifi_server_task(mut inputs: WifiServerInputs) {
    crate::wifi::run_wifi_server(
        inputs.wifi,
        inputs.creds,
        inputs.ble_mac,
        inputs.display,
        inputs.device,
        &mut inputs.sink,
        &mut inputs.control,
        &mut inputs.ota_sink,
    )
    .await;
}

struct BlePeripheralInputs {
    stack: &'static od_device_ble::BleStack<'static, X4Controller>,
    app_cfg: od_device_ble::ApplicationConfiguration<'static>,
    device: &'static core::cell::RefCell<od_device::SharedDevice<FRAME_CAPACITY>>,
    #[cfg(feature = "wifi")]
    sink: LeasedDisplaySink<'static, X4DisplaySink>,
    #[cfg(not(feature = "wifi"))]
    sink: X4DisplaySink,
    #[cfg(feature = "wifi")]
    persistence: &'static mut SharedBlePersistence,
    #[cfg(not(feature = "wifi"))]
    persistence: &'static mut X4ConfigPersistence<'static>,
    ota_sink: crate::ota::EspOtaSink,
}

#[embassy_executor::task]
async fn ble_peripheral_task(inputs: BlePeripheralInputs) {
    od_device_ble::run_peripheral_with_device_and_ota::<FRAME_CAPACITY, _, _, _, _>(
        inputs.stack,
        inputs.app_cfg,
        inputs.device,
        inputs.sink,
        inputs.persistence,
        inputs.ota_sink,
    )
    .await;
}

#[inline(never)]
fn init_ble_stack_static(
    controller: X4Controller,
    random_address: Option<[u8; 6]>,
    persistence: &mut X4ConfigPersistence<'static>,
) -> &'static od_device_ble::BleStack<'static, X4Controller> {
    static HOST_RESOURCES: StaticCell<od_device_ble::BleHostResources> = StaticCell::new();
    let resources = HOST_RESOURCES.init_with(od_device_ble::BleHostResources::new);
    static BLE_STACK: StaticCell<od_device_ble::BleStack<'static, X4Controller>> =
        StaticCell::new();
    let stack = BLE_STACK.init(od_device_ble::init_ble_stack(
        controller,
        resources,
        random_address,
    ));
    if let Some(bond) = persistence.load_bond() {
        let _ = stack.add_bond_information(bond);
    }
    stack
}

pub async fn run(
    spawner: embassy_executor::Spawner,
    controller: X4Controller,
    #[cfg(feature = "wifi")] wifi_periph: esp_hal::peripherals::WIFI<'static>,
    hw_aes: &'static od_esp32::crypto::EspHwAes<'static>,
    spi: X4SpiDevice,
    dc: esp_hal::gpio::Output<'static>,
    rst: esp_hal::gpio::Output<'static>,
    busy: esp_hal::gpio::Input<'static>,
    stage: &'static mut [u8],
    boot: &'static mut BootConfig<'static>,
) {
    let crypto = X4BoardCrypto {
        hw_aes: Some(hw_aes),
    };
    boot.persistence.crypto = crypto;
    let active_slice = boot.current_config();
    // ESP32-C3 advertised BLE MAC from esp-hal (matches esp-radio BT address).
    let mut mac = [0u8; 6];
    mac.copy_from_slice(
        esp_hal::efuse::interface_mac_address(esp_hal::efuse::InterfaceMacAddress::Bluetooth)
            .as_bytes(),
    );
    static DEFAULT_BLE_NAME: StaticCell<[u8; 8]> = StaticCell::new();
    let default_name: &'static str = {
        let buf = DEFAULT_BLE_NAME.init([0u8; 8]);
        od_device::boot_screen::format_default_ble_name(mac, buf)
    };
    let mut app_cfg = od_device_ble::ApplicationConfiguration {
        name: default_name,
        display: DISPLAY_CONFIG,
        target: FirmwareTarget::Esp32,
        panel_ic_type: X4_PANEL_IC_TYPE,
        board: Some("x4"),
        config_blob: active_slice,
        random_address: None,
    };

    let snap = TELEMETRY.snapshot();
    let sec_cfg = od_device::security::DeviceSecurityConfig::from_blob(active_slice);
    let boot_key = sec_cfg.boot_display_key();
    let boot_info = od_device::boot_screen::BootScreenInfo {
        name: app_cfg.name,
        mac,
        board: app_cfg.board.unwrap_or("x4"),
        target: "ESP32-C3",
        fw_version: FW_VERSION_STR,
        battery_mv: snap.battery_mv,
        temperature_half_c: snap.temperature_half_c,
        usb_powered: snap.usb_powered,
        charging: snap.charging,
        animate_frames: 2,
        boot_key,
        tag_type: 0,
        manufacturer_id: 0,
    };
    {
        // Never emit pairing key material in normal boot logs (R2).
        // The physical boot screen still renders the key/QR when SHOW_KEY_ON_SCREEN is set.
        let mut qr_buf = [0u8; 96];
        let qr_url = od_device::boot_screen::format_boot_qr_url(
            boot_info.mac,
            boot_info.tag_type,
            boot_info.manufacturer_id,
            None,
            &mut qr_buf,
        );
        esp_println::println!(
            "boot: qr={} key_on_screen={}",
            qr_url,
            boot_info.boot_key.is_some()
        );
    }

    let active_len = active_slice.len();
    app_cfg.apply_config(active_slice);
    esp_println::println!(
        "flex config active_len={} default_len={} parse_ok={} color_scheme={}",
        active_len,
        boot.default_len,
        od_proto::config::FlexEnvelope::parse(active_slice).is_ok(),
        app_cfg.display.color_scheme
    );
    let mut sink = FlexDisplaySink::new(spi, dc, rst, busy, stage, active_slice);
    let boot_display = if app_cfg.display.color_scheme == wire::ColorScheme::Mono as u8
        && sink.has_color_scheme(wire::ColorScheme::Gray4 as u8)
    {
        DisplayConfiguration {
            color_scheme: wire::ColorScheme::Gray4 as u8,
            ..app_cfg.display
        }
    } else {
        app_cfg.display
    };
    run_timed_boot_screen(&mut sink, boot_display, &boot_info).await;
    let Some(device) = init_shared_device(app_cfg.display) else {
        esp_println::println!("ble: shared device init failed, rebooting");
        od_esp32::power::reboot();
    };
    let stack = init_ble_stack_static(controller, app_cfg.random_address, &mut boot.persistence);
    match ble_runner_task(stack) {
        Ok(token) => spawner.spawn(token),
        Err(err) => {
            esp_println::println!("ble: runner task spawn failed: {:?}, rebooting", err);
            od_esp32::power::reboot();
        }
    }
    #[cfg(feature = "wifi")]
    {
        static SINK_POOL: StaticCell<SharedDisplayPool<X4DisplaySink>> = StaticCell::new();
        let sink_pool = SINK_POOL.init(SharedDisplayPool::new(sink));
        let Some((ble_sink, wifi_sink)) = sink_pool.try_split() else {
            od_esp32::power::reboot();
        };
        static PERSISTENCE_MUTEX: StaticCell<
            embassy_sync::mutex::Mutex<
                embassy_sync::blocking_mutex::raw::NoopRawMutex,
                &'static mut X4ConfigPersistence<'static>,
            >,
        > = StaticCell::new();
        let persistence_mutex =
            PERSISTENCE_MUTEX.init(embassy_sync::mutex::Mutex::new(&mut boot.persistence));

        static BLE_PERSISTENCE: StaticCell<SharedBlePersistence> = StaticCell::new();
        let ble_persistence = BLE_PERSISTENCE.init(SharedBlePersistence {
            mutex: persistence_mutex,
            active_blob: active_slice,
            crypto,
        });
        if let Some(creds) = crate::wifi::extract_wifi_config(active_slice) {
            if let Some(wifi_device) = init_wifi_device(app_cfg.display) {
                let wifi_inputs = WifiServerInputs {
                    wifi: wifi_periph,
                    creds,
                    ble_mac: mac,
                    display: app_cfg.display,
                    device: wifi_device,
                    sink: wifi_sink,
                    control: SharedWifiControl {
                        mutex: persistence_mutex,
                        active_blob: active_slice,
                        crypto,
                        ident: od_device::control::DeviceIdentConfig {
                            display: app_cfg.display,
                            target: app_cfg.target,
                            panel_ic_type: app_cfg.panel_ic_type,
                            board: app_cfg.board,
                        },
                    },
                    ota_sink: crate::ota::EspOtaSink::probe_for_transport(2),
                };
                match wifi_server_task(wifi_inputs) {
                    Ok(token) => spawner.spawn(token),
                    Err(err) => esp_println::println!("wifi: task spawn failed: {:?}", err),
                }
            }
        }
        match ble_peripheral_task(BlePeripheralInputs {
            stack,
            app_cfg,
            device,
            sink: ble_sink,
            persistence: ble_persistence,
            ota_sink: crate::ota::EspOtaSink::probe_for_transport(1),
        }) {
            Ok(token) => spawner.spawn(token),
            Err(err) => {
                esp_println::println!("ble: peripheral task spawn failed: {:?}, rebooting", err);
                od_esp32::power::reboot();
            }
        }
    }
    #[cfg(not(feature = "wifi"))]
    match ble_peripheral_task(BlePeripheralInputs {
        stack,
        app_cfg,
        device,
        sink,
        persistence: &mut boot.persistence,
        ota_sink: crate::ota::EspOtaSink::probe_for_transport(1),
    }) {
        Ok(token) => spawner.spawn(token),
        Err(err) => {
            esp_println::println!("ble: peripheral task spawn failed: {:?}, rebooting", err);
            od_esp32::power::reboot();
        }
    }
}
