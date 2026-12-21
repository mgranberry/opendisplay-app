//! nRF52840 Unified Compressed BLE OTA sink backed by `embassy-boot` + `nrf_mpsl::Flash`
//! (timeslot-safe NOR flash writes while BLE is connected).

use crate::reset_log::{self, Phase};
use embassy_boot::{AlignedBuffer, FirmwareUpdater, FirmwareUpdaterConfig, State};
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal};
use embedded_storage_async::nor_flash::{NorFlash, ReadNorFlash};
use od_device::ota::{
    confirm_ota_async_with_retries, OtaConfirmOutcome, OtaEraseRequest, OtaEraseResponse, OtaSink,
    OtaSlotGuard, OTA_CONFIRM_MAX_ATTEMPTS,
};
use od_nrf::storage::SharedFlash;
use od_ota::wire::{OtaErrorCode, OtaTarget};

/// Active application slot size (444 KiB = `0x0000_3000..0x0007_2000`).
const ACTIVE_SLOT_SIZE: u32 = 444 * 1024;
/// NVMC page size; the DFU slot is erased one page at a time, ahead of the writes.
const ERASE_SIZE: u32 = 4096;
/// Batch one flash page per write so MPSL can reuse a session across its radio timeslots.
const STAGE_LEN: usize = ERASE_SIZE as usize;
const READBACK_LEN: usize = 256;

static OTA_SLOT: OtaSlotGuard = OtaSlotGuard::new();
static ERASE_REQUEST: Signal<CriticalSectionRawMutex, OtaEraseRequest> = Signal::new();
static ERASE_RESULT: Signal<CriticalSectionRawMutex, OtaEraseResponse> = Signal::new();

#[cfg(feature = "thread")]
pub async fn load_ot_settings(_out: &mut [u8]) -> usize {
    0
}

#[cfg(feature = "thread")]
pub async fn save_ot_settings(_data: &[u8]) -> od_device_net::thread_config::OtSettingsSaveResult {
    od_device_net::thread_config::OtSettingsSaveResult::Unsupported
}

/// Erase one page while the BLE receiver fills its RAM staging buffer.
#[embassy_executor::task]
pub async fn erase_worker(flash: &'static SharedFlash) {
    loop {
        let req = ERASE_REQUEST.wait().await;
        reset_log::erase(Some(req.offset));
        let mut dfu = FirmwareUpdaterConfig::from_linkerfile(flash, flash).dfu;
        let result = dfu
            .erase(req.offset, req.offset + ERASE_SIZE)
            .await
            .map_err(|_| OtaErrorCode::FlashError);
        reset_log::erase(None);
        ERASE_RESULT.signal(OtaEraseResponse {
            generation: req.generation,
            offset: req.offset,
            result,
        });
    }
}

/// Mark the currently booted image as healthy in `BOOTLOADER_STATE` (cancels rollback),
/// retrying transient flash errors up to [`OTA_CONFIRM_MAX_ATTEMPTS`] times.
pub async fn mark_ota_booted(flash: &SharedFlash) -> OtaConfirmOutcome {
    confirm_ota_async_with_retries(OTA_CONFIRM_MAX_ATTEMPTS, async || {
        let config = FirmwareUpdaterConfig::from_linkerfile(flash, flash);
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

/// Timeslot-safe `embassy-boot` OTA sink for nRF52840.
///
/// Flash-page staging uses the caller-provided shared session scratch buffer
/// (mutually exclusive with image inflate and config writes).
pub struct NrfOtaSink<'a> {
    flash: &'a SharedFlash,
    transport_tag: u8,
    active_gen: Option<u32>,
    stage_len: usize,
    stage_base: u32,
    image_len: u32,
    /// First DFU byte offset that has not been erased yet (always page aligned).
    next_erase: u32,
    erase_pending: bool,
}

impl<'a> NrfOtaSink<'a> {
    #[allow(dead_code)]
    pub fn new(flash: &'a SharedFlash) -> Self {
        Self::new_for_transport(flash, 1)
    }

    pub fn new_for_transport(flash: &'a SharedFlash, transport_tag: u8) -> Self {
        Self {
            flash,
            transport_tag,
            active_gen: None,
            stage_len: 0,
            stage_base: 0,
            image_len: 0,
            next_erase: 0,
            erase_pending: false,
        }
    }

    fn schedule_erase(&mut self) {
        if let Some(gen) = self.active_gen {
            if self.next_erase < self.image_len && !self.erase_pending {
                self.erase_pending = true;
                ERASE_REQUEST.signal(OtaEraseRequest {
                    generation: gen,
                    offset: self.next_erase,
                });
            }
        }
    }

    async fn wait_for_erase(&mut self) -> Result<(), OtaErrorCode> {
        if self.erase_pending {
            let expected_gen = self.active_gen.ok_or(OtaErrorCode::BadState)?;
            let expected_offset = self.next_erase;
            let result = loop {
                let resp = ERASE_RESULT.wait().await;
                if let Some(matched) = resp.matches(expected_gen, expected_offset) {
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
        let aligned_len = self.stage_len.next_multiple_of(4);
        stage[self.stage_len..aligned_len].fill(0xFF);

        if self.next_erase <= self.stage_base {
            reset_log::progress(Phase::WaitingForErase, self.stage_base);
            self.wait_for_erase().await?;
        }
        let mut dfu = FirmwareUpdaterConfig::from_linkerfile(self.flash, self.flash).dfu;
        reset_log::progress(Phase::Writing, self.stage_base);
        dfu.write(self.stage_base, &stage[..aligned_len])
            .await
            .map_err(|_| OtaErrorCode::FlashError)?;
        reset_log::progress(Phase::Verifying, self.stage_base);
        let mut written = [0u8; READBACK_LEN];
        for (index, expected) in stage[..aligned_len].chunks(READBACK_LEN).enumerate() {
            let offset = self.stage_base + (index * READBACK_LEN) as u32;
            let readback = &mut written[..expected.len()];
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

impl OtaSink for NrfOtaSink<'_> {
    fn target(&self) -> Option<OtaTarget> {
        Some(OtaTarget::Nrf52840)
    }

    fn slot_size(&self) -> u32 {
        ACTIVE_SLOT_SIZE
    }

    async fn begin(&mut self, total_len: u32) -> Result<(), OtaErrorCode> {
        if total_len > ACTIVE_SLOT_SIZE {
            return Err(OtaErrorCode::ImageTooLarge);
        }
        if total_len == 0 {
            return Err(OtaErrorCode::LengthMismatch);
        }
        let gen = OTA_SLOT
            .try_acquire(self.transport_tag)
            .ok_or(OtaErrorCode::Busy)?;
        // A trial image still needs the previous image in DFU for rollback.
        let config = FirmwareUpdaterConfig::from_linkerfile(self.flash, self.flash);
        let mut aligned = AlignedBuffer([0u8; 4]);
        let mut updater = FirmwareUpdater::new(config, &mut aligned.0);
        let state = match updater.get_state().await {
            Ok(s) => s,
            Err(_) => {
                OTA_SLOT.release(self.transport_tag, gen);
                return Err(OtaErrorCode::FlashError);
            }
        };
        if state != State::Boot {
            OTA_SLOT.release(self.transport_tag, gen);
            return Err(OtaErrorCode::BadState);
        }
        self.active_gen = Some(gen);
        self.stage_len = 0;
        self.stage_base = 0;
        self.image_len = total_len;
        reset_log::progress(Phase::Receiving, 0);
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
            reset_log::progress(Phase::Receiving, self.stage_base + self.stage_len as u32);
            if self.stage_len == STAGE_LEN {
                self.flush_stage(stage).await?;
                // Give the controller a chance to receive the next frames while
                // MPSL schedules the erase for the next page in the DFU slot.
                reset_log::progress(Phase::Receiving, self.stage_base);
                self.schedule_erase();
            }
        }
        Ok(())
    }

    async fn finish(&mut self, stage: &mut [u8]) -> Result<(), OtaErrorCode> {
        if self.image_len == 0 || self.stage_base + self.stage_len as u32 != self.image_len {
            return Err(OtaErrorCode::LengthMismatch);
        }
        self.flush_stage(stage).await?;
        let config = FirmwareUpdaterConfig::from_linkerfile(self.flash, self.flash);
        let mut aligned = AlignedBuffer([0u8; 4]);
        let mut updater = FirmwareUpdater::new(config, &mut aligned.0);
        reset_log::progress(Phase::MarkingUpdated, self.image_len);
        updater
            .mark_updated()
            .await
            .map_err(|_| OtaErrorCode::FlashError)?;
        reset_log::progress(Phase::UpdateReady, self.image_len);
        self.image_len = 0;
        Ok(())
    }

    async fn abort(&mut self) {
        reset_log::progress(Phase::Idle, 0);
        let _ = self.wait_for_erase().await;
        self.stage_len = 0;
        self.stage_base = 0;
        self.image_len = 0;
        if let Some(gen) = self.active_gen.take() {
            OTA_SLOT.release(self.transport_tag, gen);
        }
    }
}
