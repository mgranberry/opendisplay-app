//! Platform persistence and crypto hooks for OpenDisplay BLE devices.

use od_device::control::{MsdTelemetry, TransferTimings};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigCommitError {
    /// Storage is temporarily busy or awaiting post-startup offline preparation; retry shortly.
    Busy,
    /// Validation or flash persistence failed.
    Failed,
}

/// Platform persistence hook for `CMD_CONFIG_READ`, `CMD_CONFIG_WRITE`, and `CMD_REBOOT`.
///
/// Mutating flash hooks (`commit_config`, `mark_healthy`, `save_bond`) are `async` so
/// radio-timeslot flash drivers (such as `nrf-mpsl::Flash`) can yield while servicing BLE
/// and only report success once durable.
#[allow(async_fn_in_trait)]
pub trait ConfigPersistence {
    /// Optional read-only OD-139 snapshot. Return the encoded length on success.
    #[cfg(feature = "sleep-trace")]
    fn sleep_trace(&self, _request: &[u8], _out: &mut [u8]) -> Option<usize> {
        None
    }
    fn current_config(&self) -> &[u8];
    async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ConfigCommitError>;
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
    /// Fill `dest` with cryptographically strong random bytes for BLE authentication
    /// challenges (`CMD_AUTHENTICATE` / `0x0050`). Returns `false` when unavailable
    /// so authentication fails closed (`A1`).
    fn fill_auth_random(&mut self, _dest: &mut [u8]) -> bool {
        false
    }
    /// Returns the board's AES-128 block cipher engine for encrypted record
    /// operations (hardware peripheral on ESP32-C3, software AES-128 by default).
    fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
        &od_device::control::SoftwareAes128
    }
    /// 8-byte SEC2 device identifier (`UID`) used for `0x0055` claiming and `0x0056` auth.
    fn sec2_uid(&self) -> [u8; 8] {
        [0; 8]
    }
    /// SEC2 device flags advertised during `0x0055` / `0x0056` handshakes.
    fn sec2_dflags(&self) -> u8 {
        0
    }
    /// Returns `true` when physical/gesture claim mode (`0x0055`) is active.
    fn sec2_claim_mode(&self) -> bool {
        self.sec2_claim_window_s() > 0
    }
    /// Remaining seconds in the active physical claim window (`0` when closed).
    fn sec2_claim_window_s(&self) -> u16 {
        0
    }
    /// Active physical claim window generation (`None` when closed/expired, `A14`).
    fn sec2_claim_generation(&self) -> Option<u32> {
        self.sec2_claim_mode().then_some(1)
    }
    /// Reserves `generation` exclusively before starting durable claim persistence,
    /// returning a unique nonzero attempt token on success.
    fn try_reserve_sec2_claim(&mut self, generation: u32) -> Option<u32> {
        (self.sec2_claim_generation() == Some(generation)).then_some(generation)
    }
    /// Releases `token` reservation on failed claim persistence.
    fn release_sec2_claim_reservation(&mut self, _token: u32) {}
    /// Consumes `token` reservation after durable claim commit succeeds.
    fn consume_sec2_claim_reservation(&mut self, _token: u32) {
        self.consume_sec2_claim_mode();
    }
    /// Consumes/closes the active physical claim window after durable claim commit.
    fn consume_sec2_claim_mode(&mut self) {}
    #[cfg(feature = "bonding")]
    fn load_bond(&mut self) -> Option<trouble_host::BondInformation> {
        None
    }
    #[cfg(feature = "bonding")]
    async fn save_bond(
        &mut self,
        _bond: &trouble_host::BondInformation,
    ) -> Result<(), ConfigCommitError> {
        Ok(())
    }
}

impl<P: ConfigPersistence + ?Sized> ConfigPersistence for &mut P {
    #[cfg(feature = "sleep-trace")]
    fn sleep_trace(&self, request: &[u8], out: &mut [u8]) -> Option<usize> {
        (**self).sleep_trace(request, out)
    }

    fn current_config(&self) -> &[u8] {
        (**self).current_config()
    }

    async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ConfigCommitError> {
        (**self).commit_config(blob).await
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

    async fn mark_healthy(&mut self) {
        (**self).mark_healthy().await
    }

    async fn confirm_advertising_healthy(&mut self) -> bool {
        (**self).confirm_advertising_healthy().await
    }

    async fn on_ble_offline(&mut self) {
        (**self).on_ble_offline().await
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

    fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
        (**self).fill_auth_random(dest)
    }

    fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
        (**self).aes_engine()
    }

    fn sec2_uid(&self) -> [u8; 8] {
        (**self).sec2_uid()
    }

    fn sec2_dflags(&self) -> u8 {
        (**self).sec2_dflags()
    }

    fn sec2_claim_mode(&self) -> bool {
        (**self).sec2_claim_mode()
    }

    fn sec2_claim_window_s(&self) -> u16 {
        (**self).sec2_claim_window_s()
    }

    fn sec2_claim_generation(&self) -> Option<u32> {
        (**self).sec2_claim_generation()
    }

    fn try_reserve_sec2_claim(&mut self, generation: u32) -> Option<u32> {
        (**self).try_reserve_sec2_claim(generation)
    }

    fn release_sec2_claim_reservation(&mut self, token: u32) {
        (**self).release_sec2_claim_reservation(token);
    }

    fn consume_sec2_claim_reservation(&mut self, token: u32) {
        (**self).consume_sec2_claim_reservation(token);
    }

    fn consume_sec2_claim_mode(&mut self) {
        (**self).consume_sec2_claim_mode();
    }

    #[cfg(feature = "bonding")]
    fn load_bond(&mut self) -> Option<trouble_host::BondInformation> {
        (**self).load_bond()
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
}

impl<'a> NoopConfigPersistence<'a> {
    pub const fn new(config_blob: &'a [u8]) -> Self {
        Self { config_blob }
    }
}

impl ConfigPersistence for NoopConfigPersistence<'_> {
    fn current_config(&self) -> &[u8] {
        self.config_blob
    }

    async fn commit_config(&mut self, _blob: &[u8]) -> Result<(), ConfigCommitError> {
        Err(ConfigCommitError::Failed)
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

    async fn mark_healthy(&mut self) {}
}
