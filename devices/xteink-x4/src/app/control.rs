//! Authoritative Xteink X4 board control, crypto, claim-window, and config/bond
//! persistence adapters shared by BLE (`ConfigPersistence`) and Wi-Fi
//! (`DeviceControl`) (`OD-181`).

use core::num::NonZeroU32;

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::Instant;
use od_device::config::{build_factory_config_preserving_security, DevicePowerConfig};
#[cfg(feature = "wifi")]
use od_device::control::MSD_PAYLOAD_LEN;
use od_device::control::{
    BoardCrypto, DeepSleepAck, DeepSleepError, DeepSleepRequest, MsdTelemetry, TransferTimings,
};
use od_device::security::{BoardClaimWindow, ClaimWindow};
use od_device::storage::{BootRecovery, PersistentConfigStore, MAX_PERSISTED_CONFIG_LEN};
use od_device_ble::offline_erase::OfflineEraseFlash;
use od_device_ble::{BleRuntimeHooks, ConfigCommitError, ConfigPersistence};
use od_esp32::storage::EspFlashRegion;
use od_proto::generated::wire_constants as wire;
use static_cell::StaticCell;

use super::{
    build_x4_config, current_msd_telemetry, notify_msd_changed, FRAME_CAPACITY, TELEMETRY,
};

/// Torn-write-safe `RTC_FAST` slot retaining the recurring `CMD_DEEP_SLEEP`
/// cycle across timed `CoreDeepSleep` wakeups (`OD-199`, `opendisplay_protocol.h:966-970`).
const RTC_CYCLE_MAGIC: u32 = 0x4F44_5343; // "ODSC"

#[esp_hal::ram(unstable(rtc_fast, persistent))]
static mut RTC_DEEP_SLEEP_CYCLE: [u32; 3] = [0; 3];

#[inline]
fn read_rtc_cycle_word(idx: usize) -> u32 {
    // SAFETY: `idx < 3`; single-core RISC-V volatile word read without forming a Rust reference.
    unsafe {
        core::ptr::addr_of!(RTC_DEEP_SLEEP_CYCLE)
            .cast::<u32>()
            .add(idx)
            .read_volatile()
    }
}

#[inline]
fn write_rtc_cycle_word(idx: usize, val: u32) {
    // SAFETY: `idx < 3`; single-core RISC-V volatile word write without forming a Rust reference.
    unsafe {
        core::ptr::addr_of_mut!(RTC_DEEP_SLEEP_CYCLE)
            .cast::<u32>()
            .add(idx)
            .write_volatile(val);
    }
}

/// Persists or clears the RTC-retained recurring deep-sleep cycle using an
/// invalidate -> payload -> checksum -> commit write order.
pub(crate) fn store_rtc_deep_sleep_cycle(cycle: Option<NonZeroU32>) {
    write_rtc_cycle_word(0, 0);
    if let Some(secs) = cycle {
        let raw = secs.get();
        write_rtc_cycle_word(1, raw);
        write_rtc_cycle_word(2, raw ^ RTC_CYCLE_MAGIC);
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
        write_rtc_cycle_word(0, RTC_CYCLE_MAGIC);
    } else {
        write_rtc_cycle_word(1, 0);
        write_rtc_cycle_word(2, 0);
    }
}

/// Restores an RTC-retained recurring deep-sleep cycle only after a timed
/// `CoreDeepSleep` wakeup; clears it on any other reset reason (power-on,
/// software reset, WDT, brownout) per `opendisplay_protocol.h:966-969`.
pub(crate) fn load_rtc_deep_sleep_cycle_on_boot() -> Option<NonZeroU32> {
    if !matches!(
        esp_hal::system::reset_reason(),
        Some(esp_hal::rtc_cntl::SocResetReason::CoreDeepSleep)
    ) {
        store_rtc_deep_sleep_cycle(None);
        return None;
    }
    let magic = read_rtc_cycle_word(0);
    let secs = read_rtc_cycle_word(1);
    let check = read_rtc_cycle_word(2);
    if magic == RTC_CYCLE_MAGIC
        && check == (secs ^ RTC_CYCLE_MAGIC)
        && (wire::OD_DEEP_SLEEP_MIN_SECONDS..=wire::OD_DEEP_SLEEP_MAX_SECONDS).contains(&secs)
    {
        return NonZeroU32::new(secs);
    }
    store_rtc_deep_sleep_cycle(None);
    None
}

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

/// Single authoritative X4 physical SEC2 claim-window handle (`A14`).
pub static CLAIM_WINDOW: BoardClaimWindow = BoardClaimWindow::new(with_claim_window, now_secs);

/// Stable, non-zero 8-byte SEC2 device UID derived from factory Bluetooth eFuse MAC (`A15`).
pub fn sec2_uid() -> [u8; 8] {
    let mac = esp_hal::efuse::interface_mac_address(esp_hal::efuse::InterfaceMacAddress::Bluetooth);
    let b = mac.as_bytes();
    [b[0], b[1], b[2], 0xFF, 0xFE, b[3], b[4], b[5]]
}

/// Single board-level crypto adapter shared across X4 BLE-only, concurrent BLE,
/// and concurrent Wi-Fi persistence/control structs (`OD-193`).
#[derive(Clone, Copy)]
pub(super) struct X4BoardCrypto {
    pub(super) crypto: &'static od_esp32::crypto::EspCrypto,
}

impl BoardCrypto for X4BoardCrypto {
    fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
        self.crypto.fill_random(dest);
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
    esp_println::println!("{t}");
    crate::notify_wake_opportunity();
}

/// Single authoritative synchronous board runtime hooks owner for Xteink X4.
///
/// Shared by both BLE (`X4ConfigPersistence`, `SharedConfigPersistence`) and
/// Wi-Fi (`SharedWifiControl`) so config/power/telemetry/crypto policy is never
/// duplicated across transports.
pub(super) struct X4BleHooks {
    pub(super) active_config: &'static [u8],
    pub(super) crypto: X4BoardCrypto,
}

impl BleRuntimeHooks for X4BleHooks {
    type Crypto = X4BoardCrypto;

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

    fn deep_sleep(&mut self, req: DeepSleepRequest) -> Result<DeepSleepAck, DeepSleepError> {
        let (ack, rtc_update) = TELEMETRY.evaluate_deep_sleep(req)?;
        if let Some(next_cycle) = rtc_update {
            store_rtc_deep_sleep_cycle(next_cycle);
        }
        crate::notify_wake_opportunity();
        Ok(ack)
    }

    #[cfg(feature = "sleep-diagnostics")]
    fn sleep_trace(&self, request: &[u8], out: &mut [u8]) -> Option<usize> {
        crate::sleep_diagnostics::page(request, out)
    }

    fn on_ble_connected(&mut self, connected: bool) {
        TELEMETRY.set_ble_connected(connected);

        #[cfg(feature = "sleep-diagnostics")]
        crate::sleep_diagnostics::ble_connection_changed(connected);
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
}

pub(super) struct X4ConfigPersistence<'d> {
    flash: Option<OfflineEraseFlash<EspFlashRegion<'d>>>,
    store: PersistentConfigStore,
    pub(super) hooks: X4BleHooks,
    boot_loaded: bool,
    ota_settled: bool,
    committed_new_config: bool,
}

impl<'d> X4ConfigPersistence<'d> {
    #[inline(never)]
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
            Some(mut region) => {
                match self
                    .store
                    .boot_and_load(&mut region, default_blob, config_buf)
                {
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
                            Err(err) => {
                                esp_println::println!("bond journal read failed: {:?}", err)
                            }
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
                }
            }
            None => {
                let len = default_blob.len().min(MAX_PERSISTED_CONFIG_LEN);
                config_buf[..len].copy_from_slice(&default_blob[..len]);
                len
            }
        };
        self.hooks.active_config = &config_buf[..len];
    }
}

impl BleRuntimeHooks for X4ConfigPersistence<'_> {
    type Crypto = X4BoardCrypto;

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

    fn deep_sleep(&mut self, req: DeepSleepRequest) -> Result<DeepSleepAck, DeepSleepError> {
        self.hooks.deep_sleep(req)
    }

    #[cfg(feature = "sleep-diagnostics")]
    fn sleep_trace(&self, request: &[u8], out: &mut [u8]) -> Option<usize> {
        self.hooks.sleep_trace(request, out)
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

impl ConfigPersistence for X4ConfigPersistence<'_> {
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
        store_rtc_deep_sleep_cycle(None);
        TELEMETRY.apply_config(&DevicePowerConfig::from_blob(blob));
        Ok(())
    }

    async fn clear_config(&mut self, scratch: &mut [u8]) -> Result<(), ConfigCommitError> {
        let flash = self.flash.as_mut().ok_or(ConfigCommitError::Failed)?;
        if od_device::security::DeviceSecurityConfig::from_blob(self.hooks.active_config)
            .is_locked()
        {
            // Preserve claimed SEC2 `0x27` SecurityConfig across `CMD_CONFIG_CLEAR`
            // so clearing user config cannot bypass `0x0057` `OD_SEC2_KEY_UNCLAIM`.
            let mid = scratch.len() / 2;
            let (def_buf, merged_buf) = scratch.split_at_mut(mid);
            let def_len = build_x4_config(def_buf).map_err(|_| ConfigCommitError::Failed)?;
            let merged_len = build_factory_config_preserving_security(
                &def_buf[..def_len],
                self.hooks.active_config,
                merged_buf,
            )
            .ok()
            .flatten()
            .ok_or(ConfigCommitError::Failed)?;
            self.store
                .commit_async(flash, &merged_buf[..merged_len])
                .await
                .map_err(|err| match err {
                    od_device::storage::StorageError::Busy
                    | od_device::storage::StorageError::Flash(
                        od_device_ble::offline_erase::Error::NotPrepared,
                    ) => ConfigCommitError::Busy,
                    _ => ConfigCommitError::Failed,
                })?;
        } else {
            flash
                .clear_config(&mut self.store)
                .await
                .map_err(|err| match err {
                    od_device_ble::offline_erase::Error::NotPrepared => ConfigCommitError::Busy,
                    _ => ConfigCommitError::Failed,
                })?;
        }
        self.committed_new_config = true;
        store_rtc_deep_sleep_cycle(None);
        TELEMETRY.set_rtc_deep_sleep_cycle_seconds(None);
        Ok(())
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

    async fn load_bonds(&mut self) -> od_device_ble::bond::BondList {
        self.flash
            .as_mut()
            .map_or_else(od_device_ble::bond::BondList::new, |f| f.load_bonds())
    }

    async fn note_bond_used(&mut self, identity: &od_device_ble::Identity) {
        if let Some(flash) = self.flash.as_mut() {
            flash.note_bond_used(identity);
        }
    }

    async fn save_bond(
        &mut self,
        bond: &od_device_ble::BondInformation,
    ) -> Result<(), ConfigCommitError> {
        if !self.allow_write() {
            return Err(ConfigCommitError::Busy);
        }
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

/// Thin Wi-Fi [`od_device::control::DeviceControl`] bridge delegating all
/// synchronous policy to [`X4BleHooks`] and serializing config commits through
/// the shared [`X4ConfigPersistence`] mutex.
#[cfg(feature = "wifi")]
pub(super) struct SharedWifiControl {
    pub(super) mutex: &'static embassy_sync::mutex::Mutex<
        embassy_sync::blocking_mutex::raw::NoopRawMutex,
        &'static mut X4ConfigPersistence<'static>,
    >,
    pub(super) hooks: X4BleHooks,
    pub(super) ident: od_device::control::DeviceIdentConfig,
}

#[cfg(feature = "wifi")]
impl od_device::control::DeviceControl for SharedWifiControl {
    type Crypto = X4BoardCrypto;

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

    async fn clear_config(
        &mut self,
        scratch: &mut [u8],
    ) -> Result<(), od_device::control::ControlCommitError> {
        let mut inner = self.mutex.lock().await;
        if !self.hooks.allow_write() {
            return Err(od_device::control::ControlCommitError::Busy);
        }
        inner.clear_config(scratch).await.map_err(|e| match e {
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

    fn deep_sleep(&mut self, req: DeepSleepRequest) -> Result<DeepSleepAck, DeepSleepError> {
        self.hooks.deep_sleep(req)
    }

    fn on_transfer_timings(&mut self, t: &TransferTimings) {
        self.hooks.on_transfer_timings(t);
    }

    fn reboot(&mut self) -> ! {
        self.hooks.reboot()
    }
}

pub struct BootConfig<'d> {
    pub(super) persistence: X4ConfigPersistence<'d>,
    pub(super) default_len: usize,
}

impl BootConfig<'_> {
    pub fn current_config(&self) -> &'static [u8] {
        self.persistence.hooks.active_config
    }
}

#[inline(never)]
pub fn boot_config(
    flash: Option<EspFlashRegion<'static>>,
    default_scratch: &mut [u8],
    crypto: &'static od_esp32::crypto::EspCrypto,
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
            hooks: X4BleHooks {
                active_config: &[],
                crypto: X4BoardCrypto { crypto },
            },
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
