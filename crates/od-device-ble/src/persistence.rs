//! Platform persistence and crypto hooks for OpenDisplay BLE devices.

use embassy_sync::blocking_mutex::raw::RawMutex;
use embassy_sync::mutex::Mutex;
use od_device::control::{BoardCrypto, MsdTelemetry, NoopBoardCrypto, TransferTimings};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigCommitError {
    /// Storage is temporarily busy or awaiting post-startup offline preparation; retry shortly.
    Busy,
    /// Validation or flash persistence failed.
    Failed,
}

/// Async single-sector BLE bond storage backend (e.g. nRF52840 NVMC bond sector).
#[allow(async_fn_in_trait)]
pub trait AsyncBondSector {
    type Error;

    async fn read_bond(&mut self, buf: &mut [u8]) -> Result<(), Self::Error>;
    /// Erase and write `data` to the bond sector, rechecking `allow_write`
    /// after any async flash-lock wait and immediately before erasing.
    ///
    /// Returns `Err(ConfigCommitError::Busy)` when `allow_write()` is `false`
    /// before erase starts so the existing bond remains intact.
    async fn write_bond(
        &mut self,
        data: &[u8],
        allow_write: impl Fn() -> bool,
    ) -> Result<(), ConfigCommitError>;
}

/// Synchronous board runtime hooks shared between single-transport and
/// mutex-shared [`ConfigPersistence`] adapters without locking flash storage.
pub trait BleRuntimeHooks {
    /// Explicit board cryptography, SEC2 identity, and physical claim-window provider.
    type Crypto: BoardCrypto + ?Sized;

    fn board_crypto(&self) -> &Self::Crypto;
    fn board_crypto_mut(&mut self) -> &mut Self::Crypto;

    /// Optional read-only OD-139 snapshot. Return the encoded length on success.
    #[cfg(feature = "sleep-trace")]
    fn sleep_trace(&self, _request: &[u8], _out: &mut [u8]) -> Option<usize> {
        None
    }

    fn current_config(&self) -> &[u8];
    fn reboot(&mut self) -> !;
    fn power_off(&mut self) -> bool {
        false
    }
    fn on_ble_connected(&mut self, _connected: bool) {}
    /// Called whenever a BLE display upload, refresh, or OTA transfer starts or stops.
    /// Idle connections keep this `false` so background RC calibration can still run.
    fn on_ble_transfer_active(&mut self, _active: bool) {}
    fn allow_write(&self) -> bool {
        true
    }
    fn reboot_flag(&self) -> bool;
    fn clear_reboot_flag(&mut self);
    /// Called when BLE startup or the BLE runner encounters an unrecoverable failure.
    fn on_ble_fatal(&mut self, _msg: core::fmt::Arguments<'_>) {}
    fn msd_telemetry(&self) -> MsdTelemetry {
        MsdTelemetry {
            reboot_flag: self.reboot_flag(),
            ..Default::default()
        }
    }
    fn on_transfer_timings(&mut self, _timings: &TransferTimings) {}
    /// Called on BLE lifecycle / error diagnostics.
    fn on_ble_status(&mut self, _msg: core::fmt::Arguments<'_>) {}
}

/// Platform persistence hook for `CMD_CONFIG_READ`, `CMD_CONFIG_WRITE`, and `CMD_REBOOT`.
///
/// Extends [`BleRuntimeHooks`] with only the async flash-touching hooks
/// (`commit_config`, `mark_healthy`, `confirm_advertising_healthy`, `on_ble_offline`,
/// `load_bond`, `save_bond`) so radio-timeslot flash drivers (such as `nrf-mpsl::Flash`)
/// and shared persistence mutexes can yield cooperatively while servicing BLE and only
/// report success once durable.
#[allow(async_fn_in_trait)]
pub trait ConfigPersistence: BleRuntimeHooks {
    async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ConfigCommitError>;
    /// Pre-advertising hook run once before BLE advertising starts.
    async fn mark_healthy(&mut self);
    /// Called offline (between advertising windows, with no active BLE connection)
    /// once BLE advertising has succeeded and survived the stable runtime window.
    async fn confirm_advertising_healthy(&mut self) -> bool {
        true
    }
    /// Called offline (after a connection has fully disconnected and drained,
    /// before advertising resumes) for offline flash maintenance.
    async fn on_ble_offline(&mut self) {}
    #[cfg(feature = "bonding")]
    async fn load_bond(&mut self) -> Option<trouble_host::BondInformation>;
    #[cfg(feature = "bonding")]
    async fn save_bond(
        &mut self,
        bond: &trouble_host::BondInformation,
    ) -> Result<(), ConfigCommitError>;
}

/// Async mutex-backed [`ConfigPersistence`] adapter for concurrent dual-radio
/// firmware (e.g. BLE + Thread, BLE + Wi-Fi).
///
/// Serializes all async persistence operations (`commit_config`, `mark_healthy`,
/// `confirm_advertising_healthy`, `on_ble_offline`, `load_bond`, `save_bond`)
/// through one authoritative [`Mutex`]-owned persistence instance without blocking
/// the executor or treating a contended lock as an absent bond. Rechecks
/// [`BleRuntimeHooks::allow_write`] after acquiring the mutex before starting a
/// flash write so power drops during a lock wait cannot erase or program flash.
pub struct SharedConfigPersistence<'a, M: RawMutex, P, H> {
    mutex: &'a Mutex<M, P>,
    hooks: H,
}

impl<'a, M: RawMutex, P, H> SharedConfigPersistence<'a, M, P, H> {
    pub const fn new(mutex: &'a Mutex<M, P>, hooks: H) -> Self {
        Self { mutex, hooks }
    }
}

impl<M: RawMutex, P, H: BleRuntimeHooks> BleRuntimeHooks for SharedConfigPersistence<'_, M, P, H> {
    type Crypto = H::Crypto;

    fn board_crypto(&self) -> &Self::Crypto {
        self.hooks.board_crypto()
    }

    fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
        self.hooks.board_crypto_mut()
    }

    #[cfg(feature = "sleep-trace")]
    fn sleep_trace(&self, request: &[u8], out: &mut [u8]) -> Option<usize> {
        self.hooks.sleep_trace(request, out)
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

    fn on_transfer_timings(&mut self, timings: &TransferTimings) {
        self.hooks.on_transfer_timings(timings)
    }

    fn on_ble_status(&mut self, msg: core::fmt::Arguments<'_>) {
        self.hooks.on_ble_status(msg)
    }
}

impl<M: RawMutex, P: ConfigPersistence, H: BleRuntimeHooks> ConfigPersistence
    for SharedConfigPersistence<'_, M, P, H>
{
    async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ConfigCommitError> {
        let mut inner = self.mutex.lock().await;
        if !self.hooks.allow_write() {
            return Err(ConfigCommitError::Busy);
        }
        inner.commit_config(blob).await
    }

    async fn mark_healthy(&mut self) {
        self.mutex.lock().await.mark_healthy().await
    }

    async fn confirm_advertising_healthy(&mut self) -> bool {
        self.mutex.lock().await.confirm_advertising_healthy().await
    }

    async fn on_ble_offline(&mut self) {
        self.mutex.lock().await.on_ble_offline().await
    }

    #[cfg(feature = "bonding")]
    async fn load_bond(&mut self) -> Option<trouble_host::BondInformation> {
        self.mutex.lock().await.load_bond().await
    }

    #[cfg(feature = "bonding")]
    async fn save_bond(
        &mut self,
        bond: &trouble_host::BondInformation,
    ) -> Result<(), ConfigCommitError> {
        let mut inner = self.mutex.lock().await;
        if !self.hooks.allow_write() {
            return Err(ConfigCommitError::Busy);
        }
        inner.save_bond(bond).await
    }
}

impl<H: BleRuntimeHooks + ?Sized> BleRuntimeHooks for &mut H {
    type Crypto = H::Crypto;

    fn board_crypto(&self) -> &Self::Crypto {
        (**self).board_crypto()
    }

    fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
        (**self).board_crypto_mut()
    }

    #[cfg(feature = "sleep-trace")]
    fn sleep_trace(&self, request: &[u8], out: &mut [u8]) -> Option<usize> {
        (**self).sleep_trace(request, out)
    }

    fn current_config(&self) -> &[u8] {
        (**self).current_config()
    }

    fn reboot(&mut self) -> ! {
        (**self).reboot()
    }

    fn power_off(&mut self) -> bool {
        (**self).power_off()
    }

    fn on_ble_connected(&mut self, connected: bool) {
        (**self).on_ble_connected(connected)
    }

    fn on_ble_transfer_active(&mut self, active: bool) {
        (**self).on_ble_transfer_active(active)
    }

    fn allow_write(&self) -> bool {
        (**self).allow_write()
    }

    fn reboot_flag(&self) -> bool {
        (**self).reboot_flag()
    }

    fn clear_reboot_flag(&mut self) {
        (**self).clear_reboot_flag()
    }

    fn on_ble_fatal(&mut self, msg: core::fmt::Arguments<'_>) {
        (**self).on_ble_fatal(msg)
    }

    fn msd_telemetry(&self) -> MsdTelemetry {
        (**self).msd_telemetry()
    }

    fn on_transfer_timings(&mut self, timings: &TransferTimings) {
        (**self).on_transfer_timings(timings)
    }

    fn on_ble_status(&mut self, msg: core::fmt::Arguments<'_>) {
        (**self).on_ble_status(msg)
    }
}

impl<P: ConfigPersistence + ?Sized> ConfigPersistence for &mut P {
    async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ConfigCommitError> {
        (**self).commit_config(blob).await
    }

    async fn mark_healthy(&mut self) {
        (**self).mark_healthy().await
    }

    async fn confirm_advertising_healthy(&mut self) -> bool {
        (**self).confirm_advertising_healthy().await
    }

    async fn on_ble_offline(&mut self) {
        (**self).on_ble_offline().await
    }

    #[cfg(feature = "bonding")]
    async fn load_bond(&mut self) -> Option<trouble_host::BondInformation> {
        (**self).load_bond().await
    }

    #[cfg(feature = "bonding")]
    async fn save_bond(
        &mut self,
        bond: &trouble_host::BondInformation,
    ) -> Result<(), ConfigCommitError> {
        (**self).save_bond(bond).await
    }
}

/// Read-only in-memory persistence stub for bring-up boards without flash storage.
pub struct NoopConfigPersistence<'a> {
    config_blob: &'a [u8],
    crypto: NoopBoardCrypto,
}

impl<'a> NoopConfigPersistence<'a> {
    pub const fn new(config_blob: &'a [u8]) -> Self {
        Self {
            config_blob,
            crypto: NoopBoardCrypto,
        }
    }
}

impl BleRuntimeHooks for NoopConfigPersistence<'_> {
    type Crypto = NoopBoardCrypto;

    fn board_crypto(&self) -> &Self::Crypto {
        &self.crypto
    }

    fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
        &mut self.crypto
    }

    fn current_config(&self) -> &[u8] {
        self.config_blob
    }

    fn reboot(&mut self) -> ! {
        loop {
            core::hint::spin_loop();
        }
    }

    fn reboot_flag(&self) -> bool {
        false
    }

    fn clear_reboot_flag(&mut self) {}
}

impl ConfigPersistence for NoopConfigPersistence<'_> {
    async fn commit_config(&mut self, _blob: &[u8]) -> Result<(), ConfigCommitError> {
        Err(ConfigCommitError::Failed)
    }

    async fn mark_healthy(&mut self) {}

    #[cfg(feature = "bonding")]
    async fn load_bond(&mut self) -> Option<trouble_host::BondInformation> {
        None
    }

    #[cfg(feature = "bonding")]
    async fn save_bond(
        &mut self,
        _bond: &trouble_host::BondInformation,
    ) -> Result<(), ConfigCommitError> {
        Err(ConfigCommitError::Failed)
    }
}
