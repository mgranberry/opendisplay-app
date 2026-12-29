//! Authoritative nRF52 board control, crypto, claim-window, and config/bond
//! persistence adapters shared by BLE (`ConfigPersistence`) and Thread
//! (`DeviceControl`) (`OD-181`).

use core::num::NonZeroU16;

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::Instant;
use od_device::config::{find_led_config, DevicePowerConfig, PIN_UNUSED};
#[cfg(feature = "thread")]
use od_device::control::MSD_PAYLOAD_LEN;
use od_device::control::{
    BoardCrypto, DeepSleepError, FeedbackOutcome, MsdTelemetry, TransferTimings,
};
use od_proto::generated::wire_constants as wire;
use od_proto::lifecycle::LedFlashPattern;
use od_device::security::{BoardClaimWindow, ClaimWindow};
use od_device::storage::{BootRecovery, PersistentConfigStore, MAX_PERSISTED_CONFIG_LEN};
use od_device_ble::bond::{load_bond_records, save_bond_record, BondList, BondRecency};
use od_device_ble::{BleRuntimeHooks, ConfigCommitError, ConfigPersistence};
use od_nrf::storage::{NrfFlashRegion, SharedFlash};
use static_cell::StaticCell;

use super::{current_msd_telemetry, notify_msd_changed, FRAME_CAPACITY, TELEMETRY};
use crate::en04::build_en04_config;

static CLAIM_WINDOW_STATE: embassy_sync::blocking_mutex::Mutex<
    CriticalSectionRawMutex,
    ClaimWindow,
> = embassy_sync::blocking_mutex::Mutex::new(ClaimWindow::new());

fn with_claim_window(f: &mut dyn FnMut(&ClaimWindow)) {
    CLAIM_WINDOW_STATE.lock(|w| f(w));
}

fn now_secs() -> u32 {
    Instant::now().as_secs() as u32
}

/// Single authoritative nRF52 physical SEC2 claim-window handle (`A14`).
pub static CLAIM_WINDOW: BoardClaimWindow = BoardClaimWindow::new(with_claim_window, now_secs);

/// Stable, non-zero 8-byte SEC2 device UID derived from factory `FICR.DEVICEID` (`A15`).
pub fn sec2_uid() -> [u8; 8] {
    let ficr = embassy_nrf::pac::FICR;
    let lo = ficr.deviceid(0).read().to_le_bytes();
    let hi = ficr.deviceid(1).read().to_le_bytes();
    [lo[0], lo[1], lo[2], lo[3], hi[0], hi[1], hi[2], hi[3]]
}

/// Shared nRF52 board cryptography & SEC2 claim-window provider (`OD-29`, `OD-184`, `OD-193`).
pub(super) struct NrfBoardCrypto {
    pub(super) crypto: &'static od_nrf::crypto::NrfCrypto,
    pub(super) auth_rng: od_nrf::crypto::NrfSeededRng,
}

impl NrfBoardCrypto {
    pub(super) fn new(crypto: &'static od_nrf::crypto::NrfCrypto, domain_tag: u8) -> Self {
        Self {
            crypto,
            auth_rng: crypto.seeded_rng(domain_tag),
        }
    }
}

impl BoardCrypto for NrfBoardCrypto {
    fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
        self.auth_rng.fill_bytes(dest);
        true
    }

    fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
        self.crypto.aes_engine()
    }

    fn p256_engine(&self) -> &dyn od_device::control::P256Provider {
        self.crypto.p256_engine()
    }

    fn sec2_uid(&self) -> [u8; 8] {
        sec2_uid()
    }

    fn claim_window(&self) -> Option<&BoardClaimWindow> {
        Some(&CLAIM_WINDOW)
    }
}

pub(super) fn log_transfer_timings(t: &TransferTimings) {
    let rate_bps = t.rate_bps();
    defmt::info!(
        "xfer tx={} ok={} ci={}->{}us phy={}M/{}M frames={} rx={} rate={}B/s sacks={} ooo={} dup={} init={}us inflate={}us proto={}us spi={}us xfer={}us refresh={}us total={}us",
        t.transport.as_str(),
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
    crate::usb_println!("{t}");
}

/// Single authoritative synchronous board runtime hooks owner for nRF52.
///
/// Shared by both BLE (`NrfConfigPersistence`, `SharedConfigPersistence`) and
/// Thread (`NrfThreadControl`) so config/power/telemetry/crypto policy is never
/// duplicated across transports.
pub(super) struct NrfBleHooks<'l> {
    pub(super) active_config: &'static [u8],
    pub(super) has_wake_source: bool,
    pub(super) crypto: NrfBoardCrypto,
    pub(super) sleep_lock: &'l od_device::power::SleepLock,
    ble_connected_guard: od_device::power::LatchedSleepLock<'l>,
    ble_transfer_guard: od_device::power::LatchedSleepLock<'l>,
}

impl<'l> NrfBleHooks<'l> {
    pub(super) const fn new(
        active_config: &'static [u8],
        has_wake_source: bool,
        crypto: NrfBoardCrypto,
        sleep_lock: &'l od_device::power::SleepLock,
    ) -> Self {
        Self {
            active_config,
            has_wake_source,
            crypto,
            sleep_lock,
            ble_connected_guard: od_device::power::LatchedSleepLock::new(
                sleep_lock,
                od_device::power::SleepLevel::Deep,
            ),
            ble_transfer_guard: od_device::power::LatchedSleepLock::new(
                sleep_lock,
                od_device::power::SleepLevel::Deep,
            ),
        }
    }
}

impl BleRuntimeHooks for NrfBleHooks<'_> {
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

    fn deep_sleep(&mut self, wake_seconds: Option<NonZeroU16>) -> Result<(), DeepSleepError> {
        if od_nrf::power::usb_vbus_present() {
            return Err(DeepSleepError::NotBattery);
        }
        // nRF52840 System OFF wakes only on GPIO SENSE (no RTC timer wake).
        if !self.has_wake_source || wake_seconds.is_some() {
            return Err(DeepSleepError::Unsupported);
        }
        TELEMETRY.request_deep_sleep(None);
        crate::POWER_OFF_WAKE.signal(());
        Ok(())
    }

    fn supports_dfu(&self) -> bool {
        true
    }

    fn enter_dfu(&mut self) -> ! {
        od_nrf::power::enter_uf2_bootloader();
    }

    fn led_activate(&mut self, instance: u8, pattern: LedFlashPattern) -> FeedbackOutcome {
        let Some(cfg) = find_led_config(self.active_config, instance) else {
            return FeedbackOutcome::Unsupported;
        };
        let is_single = cfg.led_type == wire::OD_LED_TYPE_SINGLE as u8;
        for (idx, &pin) in cfg.pins.iter().enumerate() {
            if pin == PIN_UNUSED {
                continue;
            }
            let active = if is_single {
                idx == 0 && pattern.color1 != 0
            } else {
                (pattern.color1 & (1u8 << idx)) != 0
            };
            od_nrf::power::drive_pin_level(pin, active ^ cfg.is_inverted(idx));
            if !active {
                od_nrf::power::disconnect_pin_input(pin);
            }
        }
        FeedbackOutcome::Accepted
    }

    fn led_stop(&mut self, instance: u8) -> FeedbackOutcome {
        let Some(cfg) = find_led_config(self.active_config, instance) else {
            return FeedbackOutcome::Unsupported;
        };
        for (idx, &pin) in cfg.pins.iter().enumerate() {
            if pin == PIN_UNUSED {
                continue;
            }
            od_nrf::power::drive_pin_level(pin, cfg.is_inverted(idx));
            od_nrf::power::disconnect_pin_input(pin);
        }
        FeedbackOutcome::Accepted
    }

    fn on_ble_connected(&mut self, connected: bool) {
        #[cfg(feature = "thread")]
        nrf_802154::note_ble_connection(connected);
        TELEMETRY.set_ble_connected(connected);
        let _ = self.ble_connected_guard.sync(connected);
        if !connected {
            self.ble_transfer_guard.release();
        }
    }

    fn on_ble_transfer_active(&mut self, active: bool) {
        TELEMETRY.set_ble_transfer_active(active);
        let _ = self.ble_transfer_guard.sync(active);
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

pub(super) struct NrfConfigPersistence<'d> {
    flash: Option<NrfFlashRegion<'d>>,
    pub(super) ota_flash: Option<&'d SharedFlash>,
    store: PersistentConfigStore,
    config_loaded: bool,
    ota_settled: bool,
    bond_recency: BondRecency,
    pub(super) hooks: NrfBleHooks<'d>,
}

impl<'d> NrfConfigPersistence<'d> {
    async fn boot(
        mut flash: Option<NrfFlashRegion<'d>>,
        default_blob: &[u8],
        crypto: &'static od_nrf::crypto::NrfCrypto,
        sleep_lock: &'d od_device::power::SleepLock,
    ) -> Self {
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
            hooks: NrfBleHooks::new(
                active_config,
                false,
                NrfBoardCrypto::new(crypto, 0xA5),
                sleep_lock,
            ),
        }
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

    fn deep_sleep(&mut self, wake_seconds: Option<NonZeroU16>) -> Result<(), DeepSleepError> {
        self.hooks.deep_sleep(wake_seconds)
    }

    fn supports_dfu(&self) -> bool {
        self.hooks.supports_dfu()
    }

    fn enter_dfu(&mut self) -> ! {
        self.hooks.enter_dfu()
    }

    fn led_activate(&mut self, instance: u8, pattern: LedFlashPattern) -> FeedbackOutcome {
        self.hooks.led_activate(instance, pattern)
    }

    fn led_stop(&mut self, instance: u8) -> FeedbackOutcome {
        self.hooks.led_stop(instance)
    }

    fn on_ble_connected(&mut self, connected: bool) {
        self.hooks.on_ble_connected(connected)
    }

    fn on_ble_transfer_active(&mut self, active: bool) {
        self.hooks.on_ble_transfer_active(active)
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
        let Ok(sleep_guard) = self.hooks.sleep_lock.acquire_linear_no_deep_sleep() else {
            return Err(ConfigCommitError::Busy);
        };
        let Some(flash) = self.flash.as_mut() else {
            sleep_guard.release();
            return Err(ConfigCommitError::Failed);
        };
        if !self.config_loaded
            || blob.len() > MAX_PERSISTED_CONFIG_LEN
            || od_device::DisplayProfile::validate_for_commit(blob, FRAME_CAPACITY).is_none()
        {
            sleep_guard.release();
            return Err(ConfigCommitError::Failed);
        }
        let res = self
            .store
            .commit_async(flash, blob)
            .await
            .map_err(|err| match err {
                od_device::storage::StorageError::Busy => ConfigCommitError::Busy,
                _ => ConfigCommitError::Failed,
            });
        if res.is_ok() {
            // `CMD_CONFIG_WRITE` always reboots immediately after committing to flash,
            // so `active_config` stays frozen for the rest of this boot.
            TELEMETRY.apply_config(&DevicePowerConfig::from_blob(blob));
        }
        sleep_guard.release();
        res.map(|_| ())
    }

    async fn clear_config(&mut self) -> Result<(), ConfigCommitError> {
        let Ok(sleep_guard) = self.hooks.sleep_lock.acquire_linear_no_deep_sleep() else {
            return Err(ConfigCommitError::Busy);
        };
        let Some(flash) = self.flash.as_mut() else {
            sleep_guard.release();
            return Err(ConfigCommitError::Failed);
        };
        if !self.config_loaded {
            sleep_guard.release();
            return Err(ConfigCommitError::Failed);
        }
        let res = self
            .store
            .clear_async(flash)
            .await
            .map_err(|err| match err {
                od_device::storage::StorageError::Busy => ConfigCommitError::Busy,
                _ => ConfigCommitError::Failed,
            });
        sleep_guard.release();
        res
    }

    async fn mark_healthy(&mut self) {
        // nRF52 uses MPSL radio-timeslot flash, so boot-health clearing is deferred to
        // `confirm_advertising_healthy()` after BLE advertising survives its stable window.
    }

    async fn confirm_advertising_healthy(&mut self) -> bool {
        let Ok(sleep_guard) = self.hooks.sleep_lock.acquire_linear_no_deep_sleep() else {
            return false;
        };
        if !self.allow_write() {
            sleep_guard.release();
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
        sleep_guard.release();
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
        let Ok(sleep_guard) = self.hooks.sleep_lock.acquire_linear_no_deep_sleep() else {
            return Err(ConfigCommitError::Busy);
        };
        let hooks = &self.hooks;
        let recency = &mut self.bond_recency;
        recency.record_used(&bond.identity);
        let Some(flash) = self.flash.as_mut() else {
            sleep_guard.release();
            return Err(ConfigCommitError::Failed);
        };
        let res = save_bond_record(flash, bond, Some(recency), || hooks.allow_write()).await;
        if res.is_err() {
            defmt::warn!("save_bond failed");
        }
        sleep_guard.release();
        res.map(|_| ())
    }

    async fn note_bond_used(&mut self, identity: &od_device_ble::Identity) {
        self.bond_recency.record_used(identity);
    }
}

/// Thin Thread [`od_device::control::DeviceControl`] bridge delegating all
/// synchronous policy to [`NrfBleHooks`] and serializing config commits through
/// the shared [`NrfConfigPersistence`] mutex.
#[cfg(feature = "thread")]
pub(super) struct NrfThreadControl<'a, 'd> {
    pub(super) mutex: &'a embassy_sync::mutex::Mutex<
        embassy_sync::blocking_mutex::raw::NoopRawMutex,
        NrfConfigPersistence<'d>,
    >,
    pub(super) hooks: NrfBleHooks<'d>,
    pub(super) ident: od_device::control::DeviceIdentConfig,
}

#[cfg(feature = "thread")]
impl od_device::control::DeviceControl for NrfThreadControl<'_, '_> {
    type Crypto = NrfBoardCrypto;

    fn board_crypto(&self) -> &Self::Crypto {
        self.hooks.board_crypto()
    }

    fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
        self.hooks.board_crypto_mut()
    }

    fn ident(&self) -> od_device::control::DeviceIdentConfig {
        self.ident
    }

    fn current_config(&self) -> &[u8] {
        self.hooks.current_config()
    }

    async fn commit_config(
        &mut self,
        blob: &[u8],
    ) -> Result<(), od_device::control::ControlCommitError> {
        let mut inner = self.mutex.lock().await;
        if !self.hooks.allow_write() {
            return Err(od_device::control::ControlCommitError::Busy);
        }
        inner.commit_config(blob).await.map_err(|e| match e {
            ConfigCommitError::Busy => od_device::control::ControlCommitError::Busy,
            ConfigCommitError::Failed => od_device::control::ControlCommitError::Failed,
        })
    }

    async fn clear_config(&mut self) -> Result<(), od_device::control::ControlCommitError> {
        let mut inner = self.mutex.lock().await;
        if !self.hooks.allow_write() {
            return Err(od_device::control::ControlCommitError::Busy);
        }
        inner.clear_config().await.map_err(|e| match e {
            ConfigCommitError::Busy => od_device::control::ControlCommitError::Busy,
            ConfigCommitError::Failed => od_device::control::ControlCommitError::Failed,
        })
    }

    fn allow_write(&self) -> bool {
        self.hooks.allow_write()
    }

    fn clear_reboot_flag(&mut self) {
        self.hooks.clear_reboot_flag();
    }

    fn msd_payload(&self) -> Option<[u8; MSD_PAYLOAD_LEN]> {
        Some(od_device::control::build_msd_payload_from(
            self.hooks.msd_telemetry(),
        ))
    }

    fn temperature_c(&self) -> i8 {
        od_device::temp_c_from_half_c(TELEMETRY.snapshot().temperature_half_c)
    }

    fn power_off(&mut self) -> bool {
        self.hooks.power_off()
    }

    fn deep_sleep(&mut self, wake_seconds: Option<NonZeroU16>) -> Result<(), DeepSleepError> {
        self.hooks.deep_sleep(wake_seconds)
    }

    fn supports_dfu(&self) -> bool {
        self.hooks.supports_dfu()
    }

    fn enter_dfu(&mut self) -> ! {
        self.hooks.enter_dfu()
    }

    fn led_activate(&mut self, instance: u8, pattern: LedFlashPattern) -> FeedbackOutcome {
        self.hooks.led_activate(instance, pattern)
    }

    fn led_stop(&mut self, instance: u8) -> FeedbackOutcome {
        self.hooks.led_stop(instance)
    }

    fn on_transfer_timings(&mut self, t: &TransferTimings) {
        self.hooks.on_transfer_timings(t);
    }

    fn reboot(&mut self) -> ! {
        self.hooks.reboot()
    }
}

pub struct BootConfig<'d> {
    pub(super) persistence: NrfConfigPersistence<'d>,
}

impl BootConfig<'_> {
    pub fn current_config(&self) -> &'static [u8] {
        self.persistence.hooks.active_config
    }

    pub fn set_has_wake_source(&mut self, has_wake_source: bool) {
        self.persistence.hooks.has_wake_source = has_wake_source;
    }
}

#[inline(never)]
fn encode_default_en04_config(default_scratch: &mut [u8]) -> usize {
    match build_en04_config(default_scratch) {
        Ok(len) => len,
        Err(_) => {
            defmt::warn!("default EN04 config encode error");
            0
        }
    }
}

pub async fn boot_config_async<'d>(
    flash: Option<NrfFlashRegion<'d>>,
    default_scratch: &mut [u8],
    crypto: &'static od_nrf::crypto::NrfCrypto,
    sleep_lock: &'d od_device::power::SleepLock,
) -> BootConfig<'d> {
    let default_len = encode_default_en04_config(default_scratch);
    let persistence =
        NrfConfigPersistence::boot(flash, &default_scratch[..default_len], crypto, sleep_lock)
            .await;
    BootConfig { persistence }
}
