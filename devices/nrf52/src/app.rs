use embassy_time::Instant;
use embedded_hal::digital::{InputPin, OutputPin};
use embedded_hal_async::digital::Wait;
use embedded_hal_async::spi::SpiDevice;
use od_device::config::DevicePowerConfig;
#[cfg(feature = "thread")]
use od_device::control::MSD_PAYLOAD_LEN;
use od_device::control::{MsdTelemetry, FW_VERSION_STR, MSD_EXTRA_DYNAMIC_LEN};
use od_device::flex_epd::FlexDisplaySink;
#[cfg(all(feature = "ble", feature = "thread"))]
use od_device::lease::SharedDisplayPool;
use od_device::power::BoardTelemetry;
use od_device::storage::{BootRecovery, PersistentConfigStore, MAX_PERSISTED_CONFIG_LEN};
use od_device::{DisplayConfiguration, DisplaySink, PartialRect, RefreshMode};
use od_device_ble::bond::{load_bond_records, save_bond_record, BondList, BondRecency};
#[cfg(all(feature = "ble", feature = "thread"))]
use od_device_ble::SharedConfigPersistence;
use od_device_ble::{BleRuntimeHooks, ConfigCommitError, ConfigPersistence, TransferTimings};
use od_nrf::storage::{NrfFlashRegion, SharedFlash};
#[cfg(any(feature = "ble", feature = "thread"))]
use od_proto::identity::FirmwareTarget;
use static_cell::StaticCell;

use crate::en04::{build_en04_config, PANEL};
/// Streaming frame-size upper bound (allocates zero RAM; allows up to 13.3" 4bpp Spectra 6).
const FRAME_CAPACITY: usize = 1_048_576;

pub static TELEMETRY: BoardTelemetry = BoardTelemetry::new();

pub fn current_msd_telemetry() -> MsdTelemetry {
    TELEMETRY.msd_telemetry([0; MSD_EXTRA_DYNAMIC_LEN])
}

#[cfg(feature = "thread")]
static THREAD_MSD_CHANGED: embassy_sync::signal::Signal<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    (),
> = embassy_sync::signal::Signal::new();

#[cfg(feature = "thread")]
static THREAD_TELEMETRY_EVENT: embassy_sync::signal::Signal<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    bool,
> = embassy_sync::signal::Signal::new();

#[cfg(feature = "thread")]
static USB_THREAD_DATASET: embassy_sync::blocking_mutex::Mutex<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    core::cell::RefCell<(
        [u8; od_device_net::thread_config::MAX_THREAD_DATASET_LEN],
        usize,
    )>,
> = embassy_sync::blocking_mutex::Mutex::new(core::cell::RefCell::new((
    [0u8; od_device_net::thread_config::MAX_THREAD_DATASET_LEN],
    0,
)));

#[cfg(feature = "thread")]
static USB_THREAD_DATASET_SIG: embassy_sync::signal::Signal<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    (),
> = embassy_sync::signal::Signal::new();

/// Notify all active discovery transports (BLE advertising + Thread SRP TXT)
/// that MSD telemetry (battery, temperature, button state) changed.
pub fn notify_msd_changed() {
    #[cfg(feature = "ble")]
    od_device_ble::notify_msd_telemetry_changed();
    #[cfg(feature = "thread")]
    THREAD_MSD_CHANGED.signal(());
}

/// Notify Thread unicast UDP telemetry push (`0x00A5`) of a button edge (`true`)
/// or battery/temperature sample (`false`).
pub fn notify_telemetry_event(button_edge: bool) {
    #[cfg(feature = "thread")]
    THREAD_TELEMETRY_EVENT.signal(button_edge);
    #[cfg(not(feature = "thread"))]
    let _ = button_edge;
}

#[cfg(feature = "thread")]
pub async fn wait_msd_changed() {
    THREAD_MSD_CHANGED.wait().await;
}

#[cfg(feature = "thread")]
pub async fn wait_telemetry_event() -> bool {
    THREAD_TELEMETRY_EVENT.wait().await
}

/// Queue a USB-serial bring-up Thread Active Operational Dataset for persistence.
#[cfg(feature = "thread")]
pub fn request_usb_thread_dataset(dataset: &[u8]) -> bool {
    if dataset.is_empty() || dataset.len() > od_device_net::thread_config::MAX_THREAD_DATASET_LEN {
        return false;
    }
    USB_THREAD_DATASET.lock(|cell| {
        let mut guard = cell.borrow_mut();
        guard.0[..dataset.len()].copy_from_slice(dataset);
        guard.1 = dataset.len();
    });
    USB_THREAD_DATASET_SIG.signal(());
    true
}

#[cfg(feature = "thread")]
async fn wait_usb_thread_dataset_commit(
    persistence_mutex: &embassy_sync::mutex::Mutex<
        embassy_sync::blocking_mutex::raw::NoopRawMutex,
        NrfConfigPersistence<'_>,
    >,
    active_blob: &[u8],
) -> ! {
    use od_device_net::thread_config::{
        upsert_thread_dataset_in_flex_config, ThreadDatasetTlv, ThreadTransportFlags,
    };
    struct UsbProvisionBuffers {
        dataset: [u8; od_device_net::thread_config::MAX_THREAD_DATASET_LEN],
        packets_scratch: [u8; MAX_PERSISTED_CONFIG_LEN],
        new_blob: [u8; MAX_PERSISTED_CONFIG_LEN],
    }
    static PROVISION_BUFS: StaticCell<UsbProvisionBuffers> = StaticCell::new();
    let bufs = {
        let slot = PROVISION_BUFS.uninit();
        // SAFETY: `UsbProvisionBuffers` contains only `[u8; N]` arrays, valid
        // for all-zero bit patterns; zeroing in place keeps 8.25 KiB off stacks.
        unsafe {
            slot.as_mut_ptr().write_bytes(0, 1);
            slot.assume_init_mut()
        }
    };
    loop {
        USB_THREAD_DATASET_SIG.wait().await;
        let len = USB_THREAD_DATASET.lock(|cell| {
            let mut guard = cell.borrow_mut();
            let n = guard.1;
            if n > 0 {
                bufs.dataset[..n].copy_from_slice(&guard.0[..n]);
                guard.1 = 0;
            }
            n
        });
        if len == 0 {
            continue;
        }
        let tlv = ThreadDatasetTlv {
            flags: ThreadTransportFlags(
                ThreadTransportFlags::ENABLE_THREAD
                    | ThreadTransportFlags::ENABLE_BLE_WHILE_JOINED
                    | ThreadTransportFlags::ENABLE_UDP_TELEMETRY,
            ),
            idle_poll_ms: 3_000,
            active_poll_ms: 15,
            dataset: &bufs.dataset[..len],
        };
        let new_len = match upsert_thread_dataset_in_flex_config(
            active_blob,
            &tlv,
            &mut bufs.packets_scratch,
            &mut bufs.new_blob,
        ) {
            Ok(n) => n,
            Err(err) => {
                crate::usb_println!("thread: usb dataset encode failed: {:?}", err);
                continue;
            }
        };
        let commit_res = {
            let mut p = persistence_mutex.lock().await;
            if !p.allow_write() {
                Err(ConfigCommitError::Failed)
            } else {
                p.commit_config(&bufs.new_blob[..new_len]).await
            }
        };
        match commit_res {
            Ok(()) => {
                crate::usb_println!(
                    "thread: usb dataset provisioned ({}B -> {}B config), rebooting",
                    len,
                    new_len
                );
                embassy_time::Timer::after_millis(150).await;
                od_nrf::power::reboot();
            }
            Err(err) => {
                crate::usb_println!("thread: usb dataset commit failed: {:?}", err);
            }
        }
    }
}

/// Returns the 14-byte Manufacturer Specific Data (MSD) telemetry payload for
/// SECTION 9 `msd=` DNS-SD/SRP TXT records (28 lowercase hex digits).
#[cfg(feature = "thread")]
pub fn current_msd_bytes() -> Option<[u8; MSD_PAYLOAD_LEN]> {
    Some(TELEMETRY.msd_payload([0; MSD_EXTRA_DYNAMIC_LEN]))
}

const DISPLAY_CONFIG: DisplayConfiguration = DisplayConfiguration {
    width: PANEL.width,
    height: PANEL.height,
    color_scheme: PANEL.color_scheme,
    supports_partial: true,
};

struct NrfBleHooks {
    active_config: &'static [u8],
    has_wake_source: bool,
    crypto: NrfBoardCrypto,
}

impl BleRuntimeHooks for NrfBleHooks {
    type Crypto = NrfBoardCrypto;

    fn board_crypto(&self) -> &Self::Crypto {
        &self.crypto
    }

    fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
        &mut self.crypto
    }

    fn current_config(&self) -> &[u8] {
        self.active_config
    }

    fn reboot(&mut self) -> ! {
        od_nrf::power::reboot();
    }

    fn power_off(&mut self) -> bool {
        if od_nrf::power::usb_vbus_present() || !self.has_wake_source {
            return false;
        }
        TELEMETRY.request_power_off();
        crate::POWER_OFF_WAKE.signal(());
        true
    }

    fn on_ble_connected(&mut self, connected: bool) {
        #[cfg(feature = "thread")]
        nrf_802154::note_ble_connection(connected);
        TELEMETRY.set_ble_connected(connected);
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

    fn on_ble_fatal(&mut self, msg: core::fmt::Arguments<'_>) {
        crate::usb_println!("ble: fatal error ({msg}), rebooting");
        od_nrf::power::reboot();
    }

    fn msd_telemetry(&self) -> MsdTelemetry {
        current_msd_telemetry()
    }

    fn on_ble_status(&mut self, msg: core::fmt::Arguments<'_>) {
        crate::usb_println!("ble: {}", msg);
    }

    fn on_transfer_timings(&mut self, t: &TransferTimings) {
        log_transfer_timings(t);
    }
}

struct NrfConfigPersistence<'d> {
    flash: Option<NrfFlashRegion<'d>>,
    ota_flash: Option<&'d SharedFlash>,
    store: PersistentConfigStore,
    config_loaded: bool,
    ota_settled: bool,
    bond_recency: BondRecency,
    hooks: NrfBleHooks,
}

impl<'d> NrfConfigPersistence<'d> {
    async fn boot(mut flash: Option<NrfFlashRegion<'d>>, default_blob: &[u8]) -> Self {
        static ACTIVE_CONFIG_BUF: StaticCell<[u8; MAX_PERSISTED_CONFIG_LEN]> = StaticCell::new();
        let config_buf = {
            let slot = ACTIVE_CONFIG_BUF.uninit();
            // SAFETY: `[u8; N]` is valid for all-zero bit patterns; zeroing in place keeps
            // the 4 KiB config buffer off `embassy_main_task` and `app::run` stacks (`OD-156`).
            unsafe {
                slot.as_mut_ptr().write_bytes(0, 1);
                slot.assume_init_mut()
            }
        };
        let mut store = PersistentConfigStore::new();
        let mut config_loaded = false;
        let config_len = match flash.as_mut() {
            Some(region) => match store
                .boot_and_load_async(region, default_blob, config_buf)
                .await
            {
                Ok(outcome) => {
                    if !matches!(outcome.recovery, BootRecovery::None) {
                        defmt::warn!(
                            "config boot recovery={:?} gen={} unconfirmed={}",
                            defmt::Debug2Format(&outcome.recovery),
                            outcome.generation,
                            outcome.unconfirmed_boots
                        );
                        crate::usb_println!(
                            "config boot recovery={:?} gen={} unconfirmed={}",
                            outcome.recovery,
                            outcome.generation,
                            outcome.unconfirmed_boots
                        );
                    }
                    config_loaded = true;
                    outcome.len
                }
                Err(_) => {
                    defmt::warn!("config boot_and_load_async failed; using defaults");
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
        let active_config: &'static [u8] = &config_buf[..config_len];
        TELEMETRY.set_reboot_flag(true);
        Self {
            flash,
            ota_flash: None,
            store,
            config_loaded,
            ota_settled: false,
            bond_recency: BondRecency::new(),
            hooks: NrfBleHooks {
                active_config,
                has_wake_source: false,
                crypto: NrfBoardCrypto { auth_rng: None },
            },
        }
    }
}

fn log_transfer_timings(t: &TransferTimings) {
    let tx = t.transport.as_str();
    let rate_bps = if t.transfer_us > 0 {
        (u64::from(t.bytes_rx).saturating_mul(1_000_000)) / t.transfer_us
    } else {
        0
    };
    defmt::info!(
        "xfer tx={} ok={} ci={}->{}us phy={}M/{}M frames={} rx={} rate={}B/s sacks={} ooo={} dup={} init={}us inflate={}us proto={}us spi={}us xfer={}us refresh={}us total={}us",
        tx,
        t.completed,
        t.start_conn_interval_us,
        t.conn_interval_us,
        t.tx_phy,
        t.rx_phy,
        t.frames_rx,
        t.bytes_rx,
        rate_bps,
        t.sacks_tx,
        t.ooo_frames,
        t.dup_frames,
        t.begin_frame_us,
        t.inflate_us,
        t.proto_us,
        t.spi_write_us,
        t.transfer_us,
        t.refresh_us,
        t.total_us,
    );
    crate::usb_println!(
        "xfer tx={} ok={} ci={}->{}us phy={}M/{}M frames={} rx={} rate={}B/s sacks={} ooo={} dup={} init={}us inflate={}us proto={}us spi={}us xfer={}us refresh={}us total={}us",
        tx,
        t.completed,
        t.start_conn_interval_us,
        t.conn_interval_us,
        t.tx_phy,
        t.rx_phy,
        t.frames_rx,
        t.bytes_rx,
        rate_bps,
        t.sacks_tx,
        t.ooo_frames,
        t.dup_frames,
        t.begin_frame_us,
        t.inflate_us,
        t.proto_us,
        t.spi_write_us,
        t.transfer_us,
        t.refresh_us,
        t.total_us,
    );
}

pub static CLAIM_WINDOW: embassy_sync::blocking_mutex::Mutex<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    od_device::security::ClaimWindow,
> = embassy_sync::blocking_mutex::Mutex::new(od_device::security::ClaimWindow::new());

/// Stable, non-zero 8-byte SEC2 device UID derived from factory `FICR.DEVICEID` (`A15`).
pub fn sec2_uid() -> [u8; 8] {
    let ficr = embassy_nrf::pac::FICR;
    let lo = ficr.deviceid(0).read().to_le_bytes();
    let hi = ficr.deviceid(1).read().to_le_bytes();
    [lo[0], lo[1], lo[2], lo[3], hi[0], hi[1], hi[2], hi[3]]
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

/// Shared nRF52 board cryptography & SEC2 claim-window provider (`OD-29`).
struct NrfBoardCrypto {
    auth_rng: Option<od_nrf::crypto::NrfSeededRng>,
}

impl od_device::control::BoardCrypto for NrfBoardCrypto {
    fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
        let Some(rng) = self.auth_rng.as_mut() else {
            return false;
        };
        rng.fill_bytes(dest);
        true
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

impl BleRuntimeHooks for NrfConfigPersistence<'_> {
    type Crypto = NrfBoardCrypto;

    fn board_crypto(&self) -> &Self::Crypto {
        self.hooks.board_crypto()
    }

    fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
        self.hooks.board_crypto_mut()
    }

    fn current_config(&self) -> &[u8] {
        self.hooks.current_config()
    }

    fn reboot(&mut self) -> ! {
        self.hooks.reboot()
    }

    fn power_off(&mut self) -> bool {
        self.hooks.power_off()
    }

    fn on_ble_connected(&mut self, connected: bool) {
        self.hooks.on_ble_connected(connected)
    }

    fn allow_write(&self) -> bool {
        self.hooks.allow_write()
    }

    fn reboot_flag(&self) -> bool {
        self.hooks.reboot_flag()
    }

    fn clear_reboot_flag(&mut self) {
        self.hooks.clear_reboot_flag()
    }

    fn on_ble_fatal(&mut self, msg: core::fmt::Arguments<'_>) {
        self.hooks.on_ble_fatal(msg)
    }

    fn msd_telemetry(&self) -> MsdTelemetry {
        self.hooks.msd_telemetry()
    }

    fn on_ble_status(&mut self, msg: core::fmt::Arguments<'_>) {
        self.hooks.on_ble_status(msg)
    }

    fn on_transfer_timings(&mut self, t: &TransferTimings) {
        self.hooks.on_transfer_timings(t)
    }
}

impl ConfigPersistence for NrfConfigPersistence<'_> {
    async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ConfigCommitError> {
        // A failed slot scan leaves no safe choice of inactive sector; reject unapplicable
        // display configs before erasing the inactive slot.
        let Some(flash) = self.flash.as_mut() else {
            return Err(ConfigCommitError::Failed);
        };
        if !self.config_loaded
            || blob.len() > MAX_PERSISTED_CONFIG_LEN
            || od_device::DisplayProfile::validate_for_commit(blob, FRAME_CAPACITY).is_none()
        {
            return Err(ConfigCommitError::Failed);
        }
        self.store
            .commit_async(flash, blob)
            .await
            .map_err(|err| match err {
                od_device::storage::StorageError::Busy => ConfigCommitError::Busy,
                _ => ConfigCommitError::Failed,
            })?;
        // `CMD_CONFIG_WRITE` always reboots immediately after committing to flash,
        // so `active_config` stays frozen for the rest of this boot.
        TELEMETRY.apply_config(&DevicePowerConfig::from_blob(blob));
        Ok(())
    }

    async fn mark_healthy(&mut self) {
        // nRF52 uses MPSL radio-timeslot flash, so boot-health clearing is deferred to
        // `confirm_advertising_healthy()` after BLE advertising survives its stable window.
    }

    async fn confirm_advertising_healthy(&mut self) -> bool {
        if !self.allow_write() {
            return false;
        }
        let mut settled = true;
        if self.config_loaded && !self.store.is_boot_healthy() {
            if let Some(flash) = self.flash.as_mut() {
                if self.store.mark_boot_healthy_async(flash).await.is_err() {
                    defmt::warn!("mark_boot_healthy_async failed");
                    settled = false;
                }
            }
        }
        if !self.ota_settled {
            if let Some(ota_flash) = self.ota_flash {
                let outcome = crate::ota::mark_ota_booted(ota_flash).await;
                crate::usb_println!("ble: advertising confirmed, ota={outcome:?}");
                self.ota_settled = outcome.is_settled();
            } else {
                self.ota_settled = true;
            }
        }
        settled && self.ota_settled
    }

    async fn load_bonds(&mut self) -> BondList {
        let Some(flash) = self.flash.as_mut() else {
            return BondList::new();
        };
        let bonds = load_bond_records(flash).await;
        self.bond_recency.seed_from(&bonds);
        bonds
    }

    async fn save_bond(
        &mut self,
        bond: &od_device_ble::BondInformation,
    ) -> Result<(), ConfigCommitError> {
        let hooks = &self.hooks;
        let recency = &mut self.bond_recency;
        recency.record_used(&bond.identity);
        let Some(flash) = self.flash.as_mut() else {
            return Err(ConfigCommitError::Failed);
        };
        let res = save_bond_record(flash, bond, Some(recency), || hooks.allow_write()).await;
        if res.is_err() {
            defmt::warn!("save_bond failed");
        }
        res
    }

    async fn note_bond_used(&mut self, identity: &od_device_ble::Identity) {
        self.bond_recency.record_used(identity);
    }
}

#[cfg(feature = "thread")]
struct NrfThreadControl<'a, 'd> {
    mutex: &'a embassy_sync::mutex::Mutex<
        embassy_sync::blocking_mutex::raw::NoopRawMutex,
        NrfConfigPersistence<'d>,
    >,
    active_blob: &'static [u8],
    has_wake_source: bool,
    ident: od_device::control::DeviceIdentConfig,
    crypto: NrfBoardCrypto,
}

#[cfg(feature = "thread")]
impl od_device::control::DeviceControl for NrfThreadControl<'_, '_> {
    type Crypto = NrfBoardCrypto;

    fn board_crypto(&self) -> &Self::Crypto {
        &self.crypto
    }

    fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
        &mut self.crypto
    }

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

    fn temperature_c(&self) -> i8 {
        od_device::temp_c_from_half_c(TELEMETRY.snapshot().temperature_half_c)
    }

    fn power_off(&mut self) -> bool {
        if od_nrf::power::usb_vbus_present() || !self.has_wake_source {
            return false;
        }
        TELEMETRY.request_power_off();
        crate::POWER_OFF_WAKE.signal(());
        true
    }

    fn on_transfer_timings(&mut self, t: &TransferTimings) {
        log_transfer_timings(t);
    }

    fn reboot(&mut self) -> ! {
        od_nrf::power::reboot();
    }
}

pub struct BootConfig<'d> {
    persistence: NrfConfigPersistence<'d>,
}

impl BootConfig<'_> {
    pub fn current_config(&self) -> &'static [u8] {
        self.persistence.hooks.active_config
    }

    pub fn set_has_wake_source(&mut self, has_wake_source: bool) {
        self.persistence.hooks.has_wake_source = has_wake_source;
    }

    pub fn set_auth_seed(&mut self, seed: [u8; 32]) {
        let mut ble_seed = seed;
        ble_seed[0] ^= 0xA5;
        self.persistence.hooks.crypto.auth_rng =
            Some(od_nrf::crypto::NrfSeededRng::from_seed(ble_seed));
    }

    pub fn spi_speed_hz(&self, default_hz: u32) -> u32 {
        od_device::config::spi_speed_hz_from_blob(self.current_config(), default_hz)
    }
}

pub async fn boot_config_async<'d>(
    flash: Option<NrfFlashRegion<'d>>,
    default_scratch: &mut [u8],
) -> BootConfig<'d> {
    let default_len = match build_en04_config(default_scratch) {
        Ok(len) => len,
        Err(_) => {
            defmt::warn!("default EN04 config encode error");
            0
        }
    };
    let persistence = NrfConfigPersistence::boot(flash, &default_scratch[..default_len]).await;
    BootConfig { persistence }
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
        self.inner.set_temperature_c(od_device::temp_c_from_half_c(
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
        crate::usb_println!(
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
    crate::usb_println!(
        "boot_screen ok={} total={}ms (cpu={}ms spi={}ms init={}ms refresh={}ms)",
        ok,
        total_us / 1000,
        cpu_us / 1000,
        timed.spi_us / 1000,
        timed.init_us / 1000,
        timed.refresh_us / 1000,
    );
}

/// EN04 panel bus, control pins, switched rail, and SPI staging buffer, handed to [`run`] as one
/// unit and turned into a [`FlexDisplaySink`] once the active config is known.
pub struct PanelIo<'s, SPI, DC, RST, BUSY, PWR> {
    pub spi: SPI,
    pub dc: DC,
    pub rst: RST,
    pub busy: BUSY,
    pub power_gate: PWR,
    pub stage: &'s mut [u8],
}

impl<'s, SPI, DC, RST, BUSY, PWR, P> PanelIo<'s, SPI, DC, RST, BUSY, PWR>
where
    SPI: SpiDevice,
    DC: OutputPin<Error = P>,
    RST: OutputPin<Error = P>,
    BUSY: InputPin<Error = P> + Wait,
    PWR: od_device::flex_epd::PanelPowerGate,
{
    fn into_sink(self, config: &'s [u8]) -> FlexDisplaySink<'s, SPI, DC, RST, BUSY, PWR> {
        FlexDisplaySink::with_power_gate(
            self.spi,
            self.dc,
            self.rst,
            self.busy,
            self.power_gate,
            self.stage,
            config,
        )
    }
}

/// Use `DataExtended.friendly_name` from the active config as the BLE and boot-screen name.
#[cfg(feature = "ble")]
fn apply_friendly_name(
    app_cfg: &mut od_device_ble::ApplicationConfiguration<'static>,
    boot_info: &mut od_device::boot_screen::BootScreenInfo<'static>,
    blob: &'static [u8],
) {
    static NAME: StaticCell<od_device::config::FriendlyName> = StaticCell::new();
    if let Some(name) = od_device::config::friendly_name(blob) {
        let name: &'static str = NAME.init(name).as_str();
        app_cfg.name = name;
        boot_info.name = name;
    }
}

#[cfg(all(feature = "ble", feature = "thread"))]
static SHARED_COMMITTED_ETAG: od_device::SharedCommittedEtag =
    od_device::SharedCommittedEtag::new();

#[cfg(all(feature = "ble", feature = "thread"))]
#[inline(never)]
fn init_thread_device(
    display: DisplayConfiguration,
) -> Option<&'static mut od_device::SharedDevice<FRAME_CAPACITY>> {
    static THREAD_DEVICE: StaticCell<od_device::SharedDevice<FRAME_CAPACITY>> = StaticCell::new();
    match od_device::SharedDevice::<FRAME_CAPACITY>::new(display) {
        Ok(dev) => Some(THREAD_DEVICE.init(dev.with_shared_etag(&SHARED_COMMITTED_ETAG))),
        Err(err) => {
            crate::usb_println!("thread: device init failed: {:?}", err);
            None
        }
    }
}

#[inline(never)]
fn init_shared_device(
    display: DisplayConfiguration,
) -> Option<&'static core::cell::RefCell<od_device::SharedDevice<FRAME_CAPACITY>>> {
    static SHARED_DEVICE: StaticCell<core::cell::RefCell<od_device::SharedDevice<FRAME_CAPACITY>>> =
        StaticCell::new();
    match od_device::SharedDevice::<FRAME_CAPACITY>::new(display) {
        Ok(dev) => {
            #[cfg(all(feature = "ble", feature = "thread"))]
            let dev = dev.with_shared_etag(&SHARED_COMMITTED_ETAG);
            Some(SHARED_DEVICE.init(core::cell::RefCell::new(dev)))
        }
        Err(err) => {
            crate::usb_println!("ble: device init failed: {:?}", err);
            None
        }
    }
}

#[cfg(feature = "ble")]
pub async fn run<'d, C, SPI, DC, RST, BUSY, PWR, P>(
    controller: C,
    #[cfg(feature = "thread")] thread_radio: Option<(nrf_802154::Radio<'static>, [u8; 32])>,
    panel: PanelIo<'static, SPI, DC, RST, BUSY, PWR>,
    boot: BootConfig<'d>,
    shared_flash: &SharedFlash,
) where
    C: od_device_ble::LinkController,
    SPI: SpiDevice,
    DC: OutputPin<Error = P>,
    RST: OutputPin<Error = P>,
    BUSY: InputPin<Error = P> + Wait,
    PWR: od_device::flex_epd::PanelPowerGate,
{
    let active_blob = boot.current_config();

    let ble_addr = od_nrf::ble::ficr_static_random_address();
    crate::usb_println!(
        "BLE addr {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        ble_addr[5],
        ble_addr[4],
        ble_addr[3],
        ble_addr[2],
        ble_addr[1],
        ble_addr[0]
    );
    let ble_mac = [
        ble_addr[5],
        ble_addr[4],
        ble_addr[3],
        ble_addr[2],
        ble_addr[1],
        ble_addr[0],
    ];
    static DEFAULT_BLE_NAME: StaticCell<[u8; 8]> = StaticCell::new();
    let default_name: &'static str = {
        let buf = DEFAULT_BLE_NAME.init([0u8; 8]);
        od_device::boot_screen::format_default_ble_name(ble_mac, buf)
    };
    let mut app_cfg = od_device_ble::ApplicationConfiguration {
        name: default_name,
        display: DISPLAY_CONFIG,
        target: FirmwareTarget::Nrf52840,
        panel_ic_type: PANEL.panel_ic_type,
        board: Some("en04"),
        config_blob: active_blob,
        random_address: Some(ble_addr),
    };

    let snap = TELEMETRY.snapshot();
    let sec_cfg = od_device::security::DeviceSecurityConfig::from_blob(active_blob);
    let boot_key = sec_cfg.boot_display_key();
    let mut boot_info = od_device::boot_screen::BootScreenInfo {
        name: app_cfg.name,
        mac: ble_mac,
        board: app_cfg.board.unwrap_or("nrf52"),
        target: "nRF52840",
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
        crate::usb_println!(
            "boot: qr={} key_on_screen={}",
            qr_url,
            boot_info.boot_key.is_some()
        );
    }

    let mut persistence = boot.persistence;
    app_cfg.apply_config(active_blob);
    apply_friendly_name(&mut app_cfg, &mut boot_info, active_blob);
    let mut sink = panel.into_sink(active_blob);
    let boot_display = app_cfg.display.for_boot_screen(
        sink.has_color_scheme(od_proto::generated::wire_constants::ColorScheme::Gray4 as u8),
    );
    run_timed_boot_screen(&mut sink, boot_display, &boot_info).await;
    sink.power_off_idle().await;
    let Some(device) = init_shared_device(app_cfg.display) else {
        crate::usb_println!("ble: init_shared_device failed, rebooting");
        od_nrf::power::reboot();
    };
    persistence.ota_flash = Some(shared_flash);
    #[cfg(feature = "thread")]
    {
        // Always wrap sink + persistence in `SharedDisplayPool` / `SharedConfigPersistence`
        // so `od_device_ble::run_with_device_and_ota` is monomorphized ONCE instead of
        // twice (concurrent vs BLE-only fallback), saving ~55 KiB of flash.
        let has_wake_source = persistence.hooks.has_wake_source;
        let sink_pool = SharedDisplayPool::new(sink);
        let Some((ble_sink, mut thread_sink)) = sink_pool.try_split() else {
            od_nrf::power::reboot();
        };
        let ble_auth_rng = persistence.hooks.crypto.auth_rng.take();
        let persistence_mutex = embassy_sync::mutex::Mutex::<
            embassy_sync::blocking_mutex::raw::NoopRawMutex,
            _,
        >::new(persistence);

        let mut ble_persistence = SharedConfigPersistence::new(
            &persistence_mutex,
            NrfBleHooks {
                active_config: active_blob,
                has_wake_source,
                crypto: NrfBoardCrypto {
                    auth_rng: ble_auth_rng,
                },
            },
        );
        let ble_fut = od_device_ble::run_with_device_and_ota::<FRAME_CAPACITY, _, _, _, _>(
            controller,
            app_cfg,
            device,
            ble_sink,
            &mut ble_persistence,
            crate::ota::NrfOtaSink::new_for_transport(shared_flash, 1),
        );

        let thread_start = thread_radio.and_then(|(radio, seed)| {
            let tcfg = crate::thread::extract_thread_config(active_blob)?;
            if !tcfg.flags.thread_enabled() {
                return None;
            }
            let thread_device = init_thread_device(app_cfg.display)?;
            Some((radio, seed, tcfg, thread_device))
        });
        if let Some((radio, seed, tcfg, thread_device)) = thread_start {
            let mut auth_seed = seed;
            auth_seed[0] ^= 0x5A;
            let mut thread_control = NrfThreadControl {
                mutex: &persistence_mutex,
                active_blob,
                has_wake_source,
                ident: od_device::control::DeviceIdentConfig {
                    display: app_cfg.display,
                    target: app_cfg.target,
                    panel_ic_type: app_cfg.panel_ic_type,
                    board: app_cfg.board,
                },
                crypto: NrfBoardCrypto {
                    auth_rng: Some(od_nrf::crypto::NrfSeededRng::from_seed(auth_seed)),
                },
            };
            let mut thread_ota_sink = crate::ota::NrfOtaSink::new_for_transport(shared_flash, 2);

            crate::usb_println!(
                "radio: starting concurrent BLE + Thread (udp={} ble_advisory={})",
                tcfg.flags.udp_telemetry(),
                tcfg.flags.ble_while_joined()
            );
            embassy_futures::join::join3(
                ble_fut,
                wait_usb_thread_dataset_commit(&persistence_mutex, active_blob),
                crate::thread::run_thread_server(
                    radio,
                    seed,
                    crate::thread::ThreadServerConfig {
                        dataset: tcfg.dataset,
                        idle_poll_ms: tcfg.idle_poll_ms,
                        active_poll_ms: tcfg.active_poll_ms,
                        display: app_cfg.display,
                        enable_udp: tcfg.flags.udp_telemetry(),
                        ready_flag: None,
                    },
                    thread_device,
                    &mut thread_sink,
                    &mut thread_control,
                    &mut thread_ota_sink,
                ),
            )
            .await;
            crate::usb_println!("radio: concurrent runner exited, rebooting");
            od_nrf::power::reboot();
        } else {
            embassy_futures::join::join(
                ble_fut,
                wait_usb_thread_dataset_commit(&persistence_mutex, active_blob),
            )
            .await;
            crate::usb_println!("ble: runner exited unexpectedly, rebooting");
            od_nrf::power::reboot();
        }
    }
    #[cfg(not(feature = "thread"))]
    {
        od_device_ble::run_with_device_and_ota::<FRAME_CAPACITY, _, _, _, _>(
            controller,
            app_cfg,
            device,
            sink,
            &mut persistence,
            crate::ota::NrfOtaSink::new(shared_flash),
        )
        .await;
        crate::usb_println!("ble: runner exited unexpectedly, rebooting");
        od_nrf::power::reboot();
    }
}

#[cfg(all(feature = "thread", not(feature = "ble")))]
pub async fn run_thread_only<'d, SPI, DC, RST, BUSY, PWR, P>(
    thread_radio: (nrf_802154::Radio<'static>, [u8; 32]),
    panel: PanelIo<'static, SPI, DC, RST, BUSY, PWR>,
    boot: BootConfig<'d>,
    shared_flash: &SharedFlash,
) where
    SPI: SpiDevice,
    DC: OutputPin<Error = P>,
    RST: OutputPin<Error = P>,
    BUSY: InputPin<Error = P> + Wait,
    PWR: od_device::flex_epd::PanelPowerGate,
{
    let active_blob = boot.current_config();
    let mut persistence = boot.persistence;
    persistence.ota_flash = Some(shared_flash);

    let mut display = DISPLAY_CONFIG;
    if let Some(profile) = od_device::DisplayProfile::from_blob(active_blob) {
        display = profile.display;
    }

    let ble_addr = od_nrf::ble::ficr_static_random_address();
    let snap = TELEMETRY.snapshot();
    let sec_cfg = od_device::security::DeviceSecurityConfig::from_blob(active_blob);
    let boot_key = sec_cfg.boot_display_key();
    let boot_info = od_device::boot_screen::BootScreenInfo {
        name: "OD-nRF52",
        mac: [
            ble_addr[5],
            ble_addr[4],
            ble_addr[3],
            ble_addr[2],
            ble_addr[1],
            ble_addr[0],
        ],
        board: "en04",
        target: "nRF52840",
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
        crate::usb_println!(
            "boot: qr={} key_on_screen={}",
            qr_url,
            boot_info.boot_key.is_some()
        );
    }

    let mut sink = panel.into_sink(active_blob);
    let boot_display = display.for_boot_screen(
        sink.has_color_scheme(od_proto::generated::wire_constants::ColorScheme::Gray4 as u8),
    );
    run_timed_boot_screen(&mut sink, boot_display, &boot_info).await;
    sink.power_off_idle().await;

    let Some(device) = init_shared_device(display) else {
        crate::usb_println!("thread: init_shared_device failed, rebooting");
        od_nrf::power::reboot();
    };
    let Some(tcfg) = crate::thread::extract_thread_config(active_blob) else {
        // Do NOT confirm an unconfigured Thread-only trial (`T7`): reboot so
        // boot-loop rollback can revert to the previous healthy config/image.
        crate::usb_println!("thread: missing 0xF0 ThreadDatasetTlv, rebooting");
        embassy_time::Timer::after_secs(2).await;
        od_nrf::power::reboot();
    };
    if !tcfg.flags.thread_enabled() {
        crate::usb_println!("thread: 0xF0 TLV has ENABLE_THREAD cleared, rebooting");
        embassy_time::Timer::after_secs(2).await;
        od_nrf::power::reboot();
    }

    let has_wake_source = persistence.hooks.has_wake_source;
    let ready_flag = core::sync::atomic::AtomicBool::new(false);
    let persistence_mutex = embassy_sync::mutex::Mutex::<
        embassy_sync::blocking_mutex::raw::NoopRawMutex,
        _,
    >::new(persistence);
    let mut auth_seed = thread_radio.1;
    auth_seed[0] ^= 0x5A;
    let mut control = NrfThreadControl {
        mutex: &persistence_mutex,
        active_blob,
        has_wake_source,
        ident: od_device::control::DeviceIdentConfig {
            display,
            target: FirmwareTarget::Nrf52840,
            panel_ic_type: PANEL.panel_ic_type,
            board: Some("en04"),
        },
        crypto: NrfBoardCrypto {
            auth_rng: Some(od_nrf::crypto::NrfSeededRng::from_seed(auth_seed)),
        },
    };
    let mut ota_sink = crate::ota::NrfOtaSink::new(shared_flash);
    let confirm_trial_fut = async {
        // Wait for local transport readiness (does not require an external
        // border router), then retry trial confirmation whenever battery/write
        // power permits (`T7`).
        while !ready_flag.load(core::sync::atomic::Ordering::Acquire) {
            embassy_time::Timer::after_millis(200).await;
        }
        loop {
            if persistence_mutex
                .lock()
                .await
                .confirm_advertising_healthy()
                .await
            {
                crate::usb_println!("thread: trial confirmed healthy");
                break;
            }
            embassy_time::Timer::after_secs(10).await;
        }
    };
    let _ = embassy_futures::join::join3(
        crate::thread::run_thread_server(
            thread_radio.0,
            thread_radio.1,
            crate::thread::ThreadServerConfig {
                dataset: tcfg.dataset,
                idle_poll_ms: tcfg.idle_poll_ms,
                active_poll_ms: tcfg.active_poll_ms,
                display,
                enable_udp: tcfg.flags.udp_telemetry(),
                ready_flag: Some(&ready_flag),
            },
            &mut *device.borrow_mut(),
            &mut sink,
            &mut control,
            &mut ota_sink,
        ),
        confirm_trial_fut,
        wait_usb_thread_dataset_commit(&persistence_mutex, active_blob),
    )
    .await;
}
