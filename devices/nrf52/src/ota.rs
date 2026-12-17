//! nRF52840 Unified Compressed BLE OTA sink backed by `embassy-boot` + `nrf_mpsl::Flash`
//! (timeslot-safe NOR flash writes while BLE is connected).

use embassy_boot::{AlignedBuffer, FirmwareUpdater, FirmwareUpdaterConfig};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::mutex::Mutex;
use nrf_sdc::mpsl;
use od_device::ota::OtaSink;
use od_ota::wire::{OtaErrorCode, OtaTarget};

/// Active application slot size (444 KiB = `0x0000_3000..0x0007_2000`).
const ACTIVE_SLOT_SIZE: u32 = 444 * 1024;
/// 256-byte 4-byte-aligned staging buffer for `FirmwareUpdater::write_firmware`.
const STAGE_LEN: usize = 256;

/// Mark the currently booted image as healthy in `BOOTLOADER_STATE` (cancels rollback).
pub async fn mark_ota_booted(mpsl: &'static mpsl::MultiprotocolServiceLayer<'static>) {
    let flash = Mutex::<NoopRawMutex, _>::new(mpsl::Flash::take(mpsl, unsafe {
        embassy_nrf::peripherals::NVMC::steal()
    }));
    let config = FirmwareUpdaterConfig::from_linkerfile(&flash, &flash);
    let mut aligned = AlignedBuffer([0u8; 4]);
    let mut updater = FirmwareUpdater::new(config, &mut aligned.0);
    let _ = updater.mark_booted().await;
}

/// Timeslot-safe `embassy-boot` OTA sink for nRF52840.
pub struct NrfOtaSink {
    mpsl: &'static mpsl::MultiprotocolServiceLayer<'static>,
    stage: [u8; STAGE_LEN],
    stage_len: usize,
    stage_base: u32,
}

impl NrfOtaSink {
    pub fn new(mpsl: &'static mpsl::MultiprotocolServiceLayer<'static>) -> Self {
        Self {
            mpsl,
            stage: [0xFFu8; STAGE_LEN],
            stage_len: 0,
            stage_base: 0,
        }
    }

    async fn flush_stage(&mut self) -> Result<(), OtaErrorCode> {
        if self.stage_len == 0 {
            return Ok(());
        }
        let aligned_len = self.stage_len.next_multiple_of(4);
        self.stage[self.stage_len..aligned_len].fill(0xFF);

        let flash = Mutex::<NoopRawMutex, _>::new(mpsl::Flash::take(self.mpsl, unsafe {
            embassy_nrf::peripherals::NVMC::steal()
        }));
        let config = FirmwareUpdaterConfig::from_linkerfile(&flash, &flash);
        let mut aligned = AlignedBuffer([0u8; 4]);
        let mut updater = FirmwareUpdater::new(config, &mut aligned.0);
        updater
            .write_firmware(self.stage_base as usize, &self.stage[..aligned_len])
            .await
            .map_err(|_| OtaErrorCode::FlashError)?;

        self.stage_base += self.stage_len as u32;
        self.stage_len = 0;
        Ok(())
    }
}

impl OtaSink for NrfOtaSink {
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
        self.stage_len = 0;
        self.stage_base = 0;
        Ok(())
    }

    async fn write_chunk(&mut self, offset: u32, mut data: &[u8]) -> Result<(), OtaErrorCode> {
        if offset != self.stage_base + self.stage_len as u32 {
            return Err(OtaErrorCode::BadState);
        }
        while !data.is_empty() {
            let take = (STAGE_LEN - self.stage_len).min(data.len());
            self.stage[self.stage_len..self.stage_len + take].copy_from_slice(&data[..take]);
            self.stage_len += take;
            data = &data[take..];
            if self.stage_len == STAGE_LEN {
                self.flush_stage().await?;
            }
        }
        Ok(())
    }

    async fn finish(&mut self) -> Result<(), OtaErrorCode> {
        self.flush_stage().await?;
        let flash = Mutex::<NoopRawMutex, _>::new(mpsl::Flash::take(self.mpsl, unsafe {
            embassy_nrf::peripherals::NVMC::steal()
        }));
        let config = FirmwareUpdaterConfig::from_linkerfile(&flash, &flash);
        let mut aligned = AlignedBuffer([0u8; 4]);
        let mut updater = FirmwareUpdater::new(config, &mut aligned.0);
        updater
            .mark_updated()
            .await
            .map_err(|_| OtaErrorCode::FlashError)?;
        Ok(())
    }

    async fn abort(&mut self) {
        self.stage_len = 0;
        self.stage_base = 0;
    }
}
