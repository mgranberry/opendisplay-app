//! Shared `embassy-boot` OTA sink, background erase worker, and boot confirmation
//! for Nordic nRF52840 boards (`nrf52` internal NVMC DFU and `xiao-nrf52` external
//! QSPI NOR DFU) (`OD-138`).

use core::marker::PhantomData;

use embassy_boot::{AlignedBuffer, FirmwareUpdater, FirmwareUpdaterConfig, State};
use embassy_sync::blocking_mutex::raw::{CriticalSectionRawMutex, NoopRawMutex};
use embassy_sync::mutex::Mutex;
use embassy_sync::signal::Signal;
use embedded_storage_async::nor_flash::{NorFlash, ReadNorFlash};
use od_crypto_rust::sha256::Sha256;
use od_device::ota::{
    build_identity_hash_with_header_using, confirm_ota_async_with_retries, OtaBootState,
    OtaConfirmOutcome, OtaEraseRequest, OtaEraseResponse, OtaSink, OtaSlotGuard, OtaSlotLease,
    OTA_CONFIRM_MAX_ATTEMPTS,
};
use od_ota::sha256::{OtaHasher, SHA256_LEN};
use od_ota::wire::{OtaErrorCode, OtaTarget};

/// NVMC / QSPI erase sector size (4 KiB); DFU slots are erased one sector ahead of writes.
pub const ERASE_SIZE: u32 = 4096;
/// Batch one 4 KiB flash sector per write.
pub const STAGE_LEN: usize = ERASE_SIZE as usize;
const READBACK_LEN: usize = 256;

/// Coarse OTA progress phases forwarded to board-specific reset-log hooks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtaProgressPhase {
    Idle,
    Receiving,
    WaitingForErase,
    Writing,
    Verifying,
    MarkingUpdated,
    UpdateReady,
}

/// Zero-sized board progress hook (e.g. `reset_log::progress` / `reset_log::erase`).
pub trait OtaProgressHooks {
    fn progress(_phase: OtaProgressPhase, _offset: u32) {}
    fn erase(_offset: Option<u32>) {}
}

/// Shared static synchronization channel coordinating `OtaSlotGuard` leases and
/// background DFU sector erases between transports and the board's erase worker.
pub struct NrfOtaChannel {
    slot: OtaSlotGuard,
    erase_request: Signal<CriticalSectionRawMutex, OtaEraseRequest>,
    erase_result: Signal<CriticalSectionRawMutex, OtaEraseResponse>,
}

impl Default for NrfOtaChannel {
    fn default() -> Self {
        Self::new()
    }
}

impl NrfOtaChannel {
    pub const fn new() -> Self {
        Self {
            slot: OtaSlotGuard::new(),
            erase_request: Signal::new(),
            erase_result: Signal::new(),
        }
    }
}

/// Background erase loop erasing one 4 KiB DFU sector ahead of incoming OTA writes.
pub async fn run_erase_worker<DFU, STATE, H>(
    channel: &'static NrfOtaChannel,
    dfu_flash: &'static Mutex<NoopRawMutex, DFU>,
    state_flash: &'static Mutex<NoopRawMutex, STATE>,
) -> !
where
    DFU: NorFlash + ReadNorFlash,
    STATE: NorFlash + ReadNorFlash,
    H: OtaProgressHooks,
{
    loop {
        let req = channel.erase_request.wait().await;
        H::erase(Some(req.offset));
        let mut dfu = FirmwareUpdaterConfig::from_linkerfile(dfu_flash, state_flash).dfu;
        let result = dfu
            .erase(req.offset, req.offset + ERASE_SIZE)
            .await
            .map_err(|_| OtaErrorCode::FlashError);
        H::erase(None);
        channel.erase_result.signal(OtaEraseResponse {
            generation: req.generation,
            offset: req.offset,
            result,
        });
    }
}

/// Mark the currently booted image as healthy in `BOOTLOADER_STATE` (cancels rollback),
/// retrying transient flash errors up to [`OTA_CONFIRM_MAX_ATTEMPTS`] times.
pub async fn mark_ota_booted<DFU, STATE>(
    dfu_flash: &Mutex<NoopRawMutex, DFU>,
    state_flash: &Mutex<NoopRawMutex, STATE>,
) -> OtaConfirmOutcome
where
    DFU: NorFlash + ReadNorFlash,
    STATE: NorFlash + ReadNorFlash,
{
    confirm_ota_async_with_retries(OTA_CONFIRM_MAX_ATTEMPTS, async || {
        let config = FirmwareUpdaterConfig::from_linkerfile(dfu_flash, state_flash);
        let mut aligned = AlignedBuffer([0u8; 4]);
        let mut updater = FirmwareUpdater::new(config, &mut aligned.0);
        match updater.get_state().await {
            Ok(State::Boot) => OtaConfirmOutcome::AlreadyValid,
            Ok(_) => match updater.mark_booted().await {
                Ok(()) => OtaConfirmOutcome::Confirmed,
                Err(_) => OtaConfirmOutcome::Failed,
            },
            Err(_) => OtaConfirmOutcome::Failed,
        }
    })
    .await
}

/// Exclusive OTA slot ownership state coupling the RAII [`OtaSlotLease`] to both
/// active reception and staged-awaiting-activation phases so no sibling transport
/// can overwrite the DFU slot before [`OtaSink::mark_staged_pending`].
enum OtaSlotState {
    Idle,
    Receiving { lease: OtaSlotLease<'static> },
    Staged { lease: OtaSlotLease<'static> },
}

impl OtaSlotState {
    fn active_lease(&self) -> Option<&OtaSlotLease<'static>> {
        match self {
            Self::Receiving { lease } | Self::Staged { lease } => Some(lease),
            Self::Idle => None,
        }
    }
}

/// Shared `embassy-boot` OTA sink parameterized over DFU flash (`SharedFlash` on
/// `nrf52`, `SharedQspiDfu` on `xiao-nrf52`), `BOOTLOADER_STATE` flash, and
/// zero-sized progress hooks.
pub struct NrfOtaSink<'a, DFU, STATE, H> {
    channel: &'static NrfOtaChannel,
    dfu_flash: Option<&'a Mutex<NoopRawMutex, DFU>>,
    state_flash: &'a Mutex<NoopRawMutex, STATE>,
    slot_size: u32,
    build_identity: &'static [u8],
    transport_tag: u8,
    slot_state: OtaSlotState,
    stage_len: usize,
    stage_base: u32,
    image_len: u32,
    /// First DFU byte offset that has not been erased yet (always sector aligned).
    next_erase: u32,
    erase_pending: bool,
    sha256: Sha256,
    _hooks: PhantomData<H>,
}

/// Positive Rodie nRF raw-app identity marker retained in `.rodata` for fail-closed
/// host OTA classification (`od_ota::family::classify_ota_image`, `OD-200`).
#[used]
static RODIE_NRF_IMAGE_MARKER_RODATA: [u8; od_ota::family::RODIE_NRF_IMAGE_MARKER.len()] =
    *od_ota::family::RODIE_NRF_IMAGE_MARKER;

impl<'a, DFU, STATE, H> NrfOtaSink<'a, DFU, STATE, H>
where
    DFU: NorFlash + ReadNorFlash,
    STATE: NorFlash + ReadNorFlash,
    H: OtaProgressHooks,
{
    pub fn new(
        channel: &'static NrfOtaChannel,
        dfu_flash: Option<&'a Mutex<NoopRawMutex, DFU>>,
        state_flash: &'a Mutex<NoopRawMutex, STATE>,
        slot_size: u32,
        build_identity: &'static [u8],
        transport_tag: u8,
    ) -> Self {
        let _ = core::hint::black_box(&RODIE_NRF_IMAGE_MARKER_RODATA);
        Self {
            channel,
            dfu_flash,
            state_flash,
            slot_size,
            build_identity,
            transport_tag,
            slot_state: OtaSlotState::Idle,
            stage_len: 0,
            stage_base: 0,
            image_len: 0,
            next_erase: 0,
            erase_pending: false,
            sha256: Sha256::new(),
            _hooks: PhantomData,
        }
    }

    fn dfu_flash(&self) -> Result<&'a Mutex<NoopRawMutex, DFU>, OtaErrorCode> {
        self.dfu_flash.ok_or(OtaErrorCode::FlashError)
    }

    fn schedule_erase(&mut self) {
        if let Some(lease) = self.slot_state.active_lease() {
            if self.next_erase < self.image_len && !self.erase_pending {
                self.erase_pending = true;
                self.channel
                    .erase_request
                    .signal(lease.erase_request(self.next_erase));
            }
        }
    }

    async fn wait_for_erase(&mut self) -> Result<(), OtaErrorCode> {
        if self.erase_pending {
            let lease = self
                .slot_state
                .active_lease()
                .ok_or(OtaErrorCode::BadState)?;
            let expected_offset = self.next_erase;
            let result = loop {
                let resp = self.channel.erase_result.wait().await;
                if let Some(matched) = lease.match_erase_response(resp, expected_offset) {
                    break matched;
                }
            };
            self.erase_pending = false;
            result?;
            self.next_erase += ERASE_SIZE;
        }
        Ok(())
    }

    async fn flush_stage(&mut self, stage: &mut [u8]) -> Result<(), OtaErrorCode> {
        if self.stage_len == 0 {
            return Ok(());
        }
        if stage.len() < STAGE_LEN || self.stage_len > STAGE_LEN {
            return Err(OtaErrorCode::BadState);
        }
        let dfu_flash = self.dfu_flash()?;
        let aligned_len = self.stage_len.next_multiple_of(4);
        stage[self.stage_len..aligned_len].fill(0xFF);

        if self.next_erase <= self.stage_base {
            H::progress(OtaProgressPhase::WaitingForErase, self.stage_base);
            self.wait_for_erase().await?;
        }
        let mut dfu = FirmwareUpdaterConfig::from_linkerfile(dfu_flash, self.state_flash).dfu;
        H::progress(OtaProgressPhase::Writing, self.stage_base);
        dfu.write(self.stage_base, &stage[..aligned_len])
            .await
            .map_err(|_| OtaErrorCode::FlashError)?;
        H::progress(OtaProgressPhase::Verifying, self.stage_base);
        #[repr(align(4))]
        struct AlignedReadback([u8; READBACK_LEN]);
        let mut written = AlignedReadback([0u8; READBACK_LEN]);
        for (index, expected) in stage[..aligned_len].chunks(READBACK_LEN).enumerate() {
            let offset = self.stage_base + (index * READBACK_LEN) as u32;
            let readback = &mut written.0[..expected.len()];
            dfu.read(offset, readback)
                .await
                .map_err(|_| OtaErrorCode::FlashError)?;
            if readback != expected {
                return Err(OtaErrorCode::FlashError);
            }
        }

        self.stage_base += self.stage_len as u32;
        self.stage_len = 0;
        Ok(())
    }
}

impl<DFU, STATE, H> OtaSink for NrfOtaSink<'_, DFU, STATE, H>
where
    DFU: NorFlash + ReadNorFlash,
    STATE: NorFlash + ReadNorFlash,
    H: OtaProgressHooks,
{
    fn target(&self) -> Option<OtaTarget> {
        Some(OtaTarget::Nrf52840)
    }

    fn slot_size(&self) -> u32 {
        self.slot_size
    }

    fn ota_hasher(&mut self) -> &mut dyn OtaHasher {
        &mut self.sha256
    }

    fn running_image_hash(&self) -> [u8; SHA256_LEN] {
        let mut h = Sha256::new();
        build_identity_hash_with_header_using(&mut h, self.target(), self.build_identity, &[])
    }

    async fn begin(&mut self, total_len: u32) -> Result<(), OtaErrorCode> {
        if total_len > self.slot_size {
            return Err(OtaErrorCode::ImageTooLarge);
        }
        if total_len == 0 {
            return Err(OtaErrorCode::LengthMismatch);
        }
        let lease = match core::mem::replace(&mut self.slot_state, OtaSlotState::Idle) {
            OtaSlotState::Idle => self
                .channel
                .slot
                .try_acquire_lease(self.transport_tag)
                .ok_or(OtaErrorCode::Busy)?,
            OtaSlotState::Staged { lease } => lease,
            OtaSlotState::Receiving { lease } => {
                self.slot_state = OtaSlotState::Receiving { lease };
                return Err(OtaErrorCode::Busy);
            }
        };
        // A trial image still needs the previous image in DFU for rollback.
        // Any early `?` return or cancellation drops `lease` and releases `OTA_SLOT`.
        let dfu_flash = self.dfu_flash()?;
        let config = FirmwareUpdaterConfig::from_linkerfile(dfu_flash, self.state_flash);
        let mut aligned = AlignedBuffer([0u8; 4]);
        let mut updater = FirmwareUpdater::new(config, &mut aligned.0);
        let state = updater
            .get_state()
            .await
            .map_err(|_| OtaErrorCode::FlashError)?;
        if state != State::Boot {
            return Err(OtaErrorCode::BadState);
        }
        self.slot_state = OtaSlotState::Receiving { lease };
        self.stage_len = 0;
        self.stage_base = 0;
        self.image_len = total_len;
        H::progress(OtaProgressPhase::Receiving, 0);
        self.next_erase = 0;
        self.schedule_erase();
        Ok(())
    }

    async fn write_chunk(
        &mut self,
        offset: u32,
        mut data: &[u8],
        stage: &mut [u8],
    ) -> Result<(), OtaErrorCode> {
        if stage.len() < STAGE_LEN {
            return Err(OtaErrorCode::BadState);
        }
        if offset != self.stage_base + self.stage_len as u32 {
            return Err(OtaErrorCode::BadState);
        }
        if self.image_len == 0 {
            return Err(OtaErrorCode::BadState);
        }
        if data.len() > (self.image_len - offset) as usize {
            return Err(OtaErrorCode::LengthMismatch);
        }
        while !data.is_empty() {
            let take = (STAGE_LEN - self.stage_len).min(data.len());
            stage[self.stage_len..self.stage_len + take].copy_from_slice(&data[..take]);
            self.stage_len += take;
            data = &data[take..];
            H::progress(
                OtaProgressPhase::Receiving,
                self.stage_base + self.stage_len as u32,
            );
            if self.stage_len == STAGE_LEN {
                self.flush_stage(stage).await?;
                H::progress(OtaProgressPhase::Receiving, self.stage_base);
                self.schedule_erase();
            }
        }
        Ok(())
    }

    async fn finish(&mut self, stage: &mut [u8]) -> Result<(), OtaErrorCode> {
        self.finish_staged(stage).await?;
        self.mark_staged_pending().await
    }

    async fn finish_staged(&mut self, stage: &mut [u8]) -> Result<(), OtaErrorCode> {
        if !matches!(self.slot_state, OtaSlotState::Receiving { .. }) {
            return Err(OtaErrorCode::BadState);
        }
        if self.image_len == 0 || self.stage_base + self.stage_len as u32 != self.image_len {
            return Err(OtaErrorCode::LengthMismatch);
        }
        self.flush_stage(stage).await?;
        let _ = self.wait_for_erase().await;
        let lease = match core::mem::replace(&mut self.slot_state, OtaSlotState::Idle) {
            OtaSlotState::Receiving { lease } => lease,
            other => {
                self.slot_state = other;
                return Err(OtaErrorCode::BadState);
            }
        };
        self.image_len = 0;
        // Retain the exclusive `OtaSlotLease` across staging until `mark_staged_pending`,
        // `erase_staged`, `abort`, or a replacement `begin` on this same transport.
        self.slot_state = OtaSlotState::Staged { lease };
        Ok(())
    }

    async fn mark_staged_pending(&mut self) -> Result<(), OtaErrorCode> {
        let _lease = match core::mem::replace(&mut self.slot_state, OtaSlotState::Idle) {
            OtaSlotState::Staged { lease } => lease,
            other => {
                self.slot_state = other;
                return Err(OtaErrorCode::BadState);
            }
        };
        let dfu_flash = self.dfu_flash()?;
        let config = FirmwareUpdaterConfig::from_linkerfile(dfu_flash, self.state_flash);
        let mut aligned = AlignedBuffer([0u8; 4]);
        let mut updater = FirmwareUpdater::new(config, &mut aligned.0);
        H::progress(OtaProgressPhase::MarkingUpdated, self.stage_base);
        updater
            .mark_updated()
            .await
            .map_err(|_| OtaErrorCode::FlashError)?;
        H::progress(OtaProgressPhase::UpdateReady, self.stage_base);
        Ok(())
    }

    async fn confirm_running_image(&mut self) -> Result<OtaConfirmOutcome, OtaErrorCode> {
        let dfu_flash = self.dfu_flash()?;
        Ok(mark_ota_booted(dfu_flash, self.state_flash).await)
    }

    async fn image_boot_state(&mut self) -> Result<OtaBootState, OtaErrorCode> {
        let dfu_flash = self.dfu_flash()?;
        let config = FirmwareUpdaterConfig::from_linkerfile(dfu_flash, self.state_flash);
        let mut aligned = AlignedBuffer([0u8; 4]);
        let mut updater = FirmwareUpdater::new(config, &mut aligned.0);
        match updater.get_state().await {
            Ok(State::Boot) => Ok(OtaBootState {
                active_confirmed: true,
                active_pending_verify: false,
                inactive_pending: false,
            }),
            Ok(State::Swap | State::DfuDetach) => Ok(OtaBootState {
                active_confirmed: true,
                active_pending_verify: false,
                inactive_pending: true,
            }),
            Ok(State::Revert) => Ok(OtaBootState {
                active_confirmed: false,
                active_pending_verify: true,
                inactive_pending: false,
            }),
            Err(_) => Err(OtaErrorCode::FlashError),
        }
    }

    async fn erase_staged(&mut self) -> Result<(), OtaErrorCode> {
        // Drain any in-flight background erase before touching DFU flash or state.
        let _ = self.wait_for_erase().await;
        // Take any held lease (Receiving/Staged) or acquire a temporary lease if Idle.
        let _lease = match core::mem::replace(&mut self.slot_state, OtaSlotState::Idle) {
            OtaSlotState::Receiving { lease } | OtaSlotState::Staged { lease } => lease,
            OtaSlotState::Idle => self
                .channel
                .slot
                .try_acquire_lease(self.transport_tag)
                .ok_or(OtaErrorCode::Busy)?,
        };

        let dfu_flash = self.dfu_flash()?;
        let config = FirmwareUpdaterConfig::from_linkerfile(dfu_flash, self.state_flash);
        let mut aligned = AlignedBuffer([0u8; 4]);
        let mut updater = FirmwareUpdater::new(config, &mut aligned.0);
        match updater.get_state().await {
            // Never reclaim the rollback DFU slot while running an unconfirmed trial image.
            Ok(State::Revert) => return Err(OtaErrorCode::BadState),
            Ok(State::Swap | State::DfuDetach) => {
                updater
                    .mark_booted()
                    .await
                    .map_err(|_| OtaErrorCode::FlashError)?;
            }
            Ok(State::Boot) => {}
            Err(_) => return Err(OtaErrorCode::FlashError),
        }

        // Erase staged flash sectors (at minimum the first 4 KiB sector so any staged
        // vector table / header is wiped even across a reboot or prior partial write).
        let erase_end = self
            .stage_base
            .next_multiple_of(ERASE_SIZE)
            .max(ERASE_SIZE)
            .min(self.slot_size);
        let mut dfu = FirmwareUpdaterConfig::from_linkerfile(dfu_flash, self.state_flash).dfu;
        let mut offset = 0u32;
        while offset < erase_end {
            H::erase(Some(offset));
            let res = dfu.erase(offset, offset + ERASE_SIZE).await;
            H::erase(None);
            res.map_err(|_| OtaErrorCode::FlashError)?;
            offset += ERASE_SIZE;
        }

        H::progress(OtaProgressPhase::Idle, 0);
        self.stage_len = 0;
        self.stage_base = 0;
        self.image_len = 0;
        self.next_erase = 0;
        Ok(())
    }

    async fn abort(&mut self) {
        H::progress(OtaProgressPhase::Idle, 0);
        let _ = self.wait_for_erase().await;
        self.stage_len = 0;
        self.stage_base = 0;
        self.image_len = 0;
        // Release `OTA_SLOT` only after draining any in-flight erase above.
        self.slot_state = OtaSlotState::Idle;
    }
}
