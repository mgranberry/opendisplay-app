//! ESP32-C3 dual-slot OTA sink (`ota_0` / `ota_1`) backed by `esp-bootloader-esp-idf`.

use esp_bootloader_esp_idf::ota::OtaImageState;
use esp_bootloader_esp_idf::ota_updater::OtaUpdater;
use esp_bootloader_esp_idf::partitions::{
    read_partition_table, AppPartitionSubType, DataPartitionSubType, PartitionType,
    PARTITION_TABLE_MAX_LEN,
};
use esp_hal::flash::{Config as FlashConfig, Flash};
use esp_hal::peripherals::FLASH;
use od_device::lease::{LocalExclusiveOwner, LocalOwnerLease};
use od_device::ota::{
    confirm_partitioned_ota_with_retries, OtaBootState, OtaConfirmOutcome, OtaPartitionLayout,
    OtaPartitionSummary, OtaSink, OTA_CONFIRM_MAX_ATTEMPTS,
};
use od_ota::wire::{OtaErrorCode, OtaTarget};

/// Single-core static wrapper for [`LocalExclusiveOwner`] on ESP32-C3 (`riscv32imc`,
/// single cooperative Embassy executor).
struct SingleCoreOwner(LocalExclusiveOwner);
// SAFETY: `od-device-xteink-x4` runs a single-core cooperative Embassy executor;
// OTA tasks execute strictly sequentially on that core without ISR access.
unsafe impl Sync for SingleCoreOwner {}

static OTA_SLOT: SingleCoreOwner = SingleCoreOwner(LocalExclusiveOwner::new());

const SECTOR_SIZE: u32 = 4096;
/// Write-staging buffer (256 B = 64 words, always 4-byte aligned for ROM flash writes).
const STAGE_LEN: usize = 256;

fn inspect_partition_layout() -> Result<OtaPartitionLayout, ()> {
    let mut pt_buf = [0u8; PARTITION_TABLE_MAX_LEN];
    let mut flash = Flash::new(unsafe { FLASH::steal() }, FlashConfig::default()).map_err(|_| ())?;
    // Validate partition table magic + MD5 checksum before classifying the OTA layout,
    // so a corrupted table read returns Err(()) (retryable Failed) rather than FactoryOnly.
    let pt = read_partition_table(&mut flash, &mut pt_buf).map_err(|_| ())?;
    let mut summary = OtaPartitionSummary::new();
    for part in pt.iter() {
        match part.partition_type() {
            PartitionType::App(AppPartitionSubType::Factory) => summary.record_factory_app(),
            PartitionType::App(sub)
                if (AppPartitionSubType::Ota0 as u8..=AppPartitionSubType::Ota15 as u8)
                    .contains(&(sub as u8)) =>
            {
                summary.record_ota_slot(sub as u8 - AppPartitionSubType::Ota0 as u8);
            }
            PartitionType::Data(DataPartitionSubType::Ota) => summary.record_ota_data(),
            _ => {}
        }
    }
    Ok(summary.classify())
}

fn confirm_dual_slot_once() -> OtaConfirmOutcome {
    let mut pt_buf = [0u8; PARTITION_TABLE_MAX_LEN];
    let Ok(mut flash) = Flash::new(unsafe { FLASH::steal() }, FlashConfig::default()) else {
        return OtaConfirmOutcome::Failed;
    };
    let Ok(mut updater) = OtaUpdater::new(&mut flash, &mut pt_buf) else {
        return OtaConfirmOutcome::Failed;
    };
    match updater.current_ota_state() {
        Ok(OtaImageState::PendingVerify) => {
            match updater.set_current_ota_state(OtaImageState::Valid) {
                Ok(()) => OtaConfirmOutcome::Confirmed,
                Err(_) => OtaConfirmOutcome::Failed,
            }
        }
        Ok(OtaImageState::Valid) => OtaConfirmOutcome::AlreadyValid,
        Ok(_) | Err(_) => OtaConfirmOutcome::Failed,
    }
}

/// Mark the currently booted OTA partition as valid (cancels automatic rollback),
/// retrying transient flash or table-checksum errors up to [`OTA_CONFIRM_MAX_ATTEMPTS`]
/// times and distinguishing confirmed, already-valid, factory-only, and failed outcomes.
pub fn mark_ota_valid() -> OtaConfirmOutcome {
    confirm_partitioned_ota_with_retries(
        OTA_CONFIRM_MAX_ATTEMPTS,
        inspect_partition_layout,
        confirm_dual_slot_once,
    )
}

/// Unified BLE OTA sink for ESP32-C3 (`ota_0` / `ota_1` dual-slot with rollback).
///
/// Write staging uses the caller-provided shared session scratch buffer
/// (mutually exclusive with image inflate and config writes).
pub struct EspOtaSink {
    slot_size: u32,
    transport_tag: u8,
    active_lease: Option<LocalOwnerLease<'static>>,
    next_erase_offset: u32,
    stage_len: usize,
    stage_base: u32,
    staged_ready: bool,
    hw_sha: Option<od_esp32::crypto::EspHwSha256Ref<'static, 'static>>,
}

impl EspOtaSink {
    /// Probe the partition table to discover the inactive OTA slot size.
    /// If no OTA partition table is present, `slot_size` is `0` (`Unsupported`).
    #[allow(dead_code)]
    pub fn probe() -> Self {
        Self::probe_for_transport(1, None)
    }

    pub fn probe_for_transport(
        transport_tag: u8,
        hw_sha: Option<&'static od_esp32::crypto::EspHwSha256<'static>>,
    ) -> Self {
        let mut slot_size = 0u32;
        let mut pt_buf = [0u8; PARTITION_TABLE_MAX_LEN];
        if let Ok(mut flash) = Flash::new(unsafe { FLASH::steal() }, FlashConfig::default()) {
            if let Ok(mut updater) = OtaUpdater::new(&mut flash, &mut pt_buf) {
                if let Ok((region, _)) = updater.next_partition() {
                    slot_size = region.capacity() as u32;
                }
            }
        }
        Self {
            slot_size,
            transport_tag,
            active_lease: None,
            next_erase_offset: 0,
            stage_len: 0,
            stage_base: 0,
            staged_ready: false,
            hw_sha: hw_sha.map(od_esp32::crypto::EspHwSha256::as_ota_hasher),
        }
    }

    fn flush_stage(&mut self, stage: &mut [u8]) -> Result<(), OtaErrorCode> {
        if self.stage_len == 0 {
            return Ok(());
        }
        if stage.len() < STAGE_LEN || self.stage_len > STAGE_LEN {
            return Err(OtaErrorCode::BadState);
        }
        let aligned_len = self.stage_len.next_multiple_of(4);
        stage[self.stage_len..aligned_len].fill(0xFF);

        let mut pt_buf = [0u8; PARTITION_TABLE_MAX_LEN];
        let mut flash = Flash::new(unsafe { FLASH::steal() }, FlashConfig::default())
            .map_err(|_| OtaErrorCode::FlashError)?;
        let mut updater =
            OtaUpdater::new(&mut flash, &mut pt_buf).map_err(|_| OtaErrorCode::FlashError)?;
        let (mut region, _) = updater
            .next_partition()
            .map_err(|_| OtaErrorCode::FlashError)?;

        let end = self.stage_base + aligned_len as u32;
        while self.next_erase_offset < end {
            region
                .erase(self.next_erase_offset, self.next_erase_offset + SECTOR_SIZE)
                .map_err(|_| OtaErrorCode::FlashError)?;
            self.next_erase_offset += SECTOR_SIZE;
        }
        region
            .write(self.stage_base, &stage[..aligned_len])
            .map_err(|_| OtaErrorCode::FlashError)?;

        self.stage_base += self.stage_len as u32;
        self.stage_len = 0;
        Ok(())
    }
}

impl OtaSink for EspOtaSink {
    fn target(&self) -> Option<OtaTarget> {
        Some(OtaTarget::Esp32C3)
    }

    fn slot_size(&self) -> u32 {
        self.slot_size
    }

    async fn begin(&mut self, total_len: u32) -> Result<(), OtaErrorCode> {
        if self.slot_size == 0 {
            return Err(OtaErrorCode::Unsupported);
        }
        if total_len == 0 {
            return Err(OtaErrorCode::LengthMismatch);
        }
        if total_len > self.slot_size {
            return Err(OtaErrorCode::ImageTooLarge);
        }
        let lease = OTA_SLOT
            .0
            .try_acquire(self.transport_tag)
            .ok_or(OtaErrorCode::Busy)?;
        // Refuse to erase the inactive rollback slot while the currently booted
        // image is still an unconfirmed trial (`PendingVerify` / `New`). Any
        // early `?` drops `lease` automatically (`C3`).
        let mut pt_buf = [0u8; PARTITION_TABLE_MAX_LEN];
        let mut flash = Flash::new(unsafe { FLASH::steal() }, FlashConfig::default())
            .map_err(|_| OtaErrorCode::FlashError)?;
        let mut updater =
            OtaUpdater::new(&mut flash, &mut pt_buf).map_err(|_| OtaErrorCode::FlashError)?;
        match updater.current_ota_state() {
            Ok(OtaImageState::Valid | OtaImageState::Undefined)
            | Err(esp_bootloader_esp_idf::partitions::Error::InvalidState) => {}
            Ok(_) => return Err(OtaErrorCode::Busy),
            Err(_) => return Err(OtaErrorCode::FlashError),
        }
        self.active_lease = Some(lease);
        self.next_erase_offset = 0;
        self.stage_len = 0;
        self.stage_base = 0;
        self.staged_ready = false;
        Ok(())
    }

    async fn write_chunk(
        &mut self,
        offset: u32,
        mut data: &[u8],
        stage: &mut [u8],
    ) -> Result<(), OtaErrorCode> {
        if self.active_lease.is_none() || stage.len() < STAGE_LEN {
            return Err(OtaErrorCode::BadState);
        }
        if offset != self.stage_base + self.stage_len as u32 {
            return Err(OtaErrorCode::BadState);
        }
        while !data.is_empty() {
            let take = (STAGE_LEN - self.stage_len).min(data.len());
            stage[self.stage_len..self.stage_len + take].copy_from_slice(&data[..take]);
            self.stage_len += take;
            data = &data[take..];
            if self.stage_len == STAGE_LEN {
                self.flush_stage(stage)?;
            }
        }
        Ok(())
    }

    async fn finish(&mut self, stage: &mut [u8]) -> Result<(), OtaErrorCode> {
        self.finish_staged(stage).await?;
        self.mark_staged_pending().await
    }

    async fn finish_staged(&mut self, stage: &mut [u8]) -> Result<(), OtaErrorCode> {
        if self.active_lease.is_none() {
            return Err(OtaErrorCode::BadState);
        }
        let res = self.flush_stage(stage);
        self.stage_len = 0;
        self.next_erase_offset = 0;
        self.active_lease = None;
        res?;
        self.staged_ready = true;
        Ok(())
    }

    async fn mark_staged_pending(&mut self) -> Result<(), OtaErrorCode> {
        if !self.staged_ready {
            return Err(OtaErrorCode::BadState);
        }
        let mut pt_buf = [0u8; PARTITION_TABLE_MAX_LEN];
        let mut flash = Flash::new(unsafe { FLASH::steal() }, FlashConfig::default())
            .map_err(|_| OtaErrorCode::FlashError)?;
        let mut updater =
            OtaUpdater::new(&mut flash, &mut pt_buf).map_err(|_| OtaErrorCode::FlashError)?;
        updater
            .activate_next_partition_with_state(OtaImageState::New)
            .map_err(|_| OtaErrorCode::FlashError)?;
        Ok(())
    }

    async fn confirm_running_image(&mut self) -> Result<OtaConfirmOutcome, OtaErrorCode> {
        Ok(mark_ota_valid())
    }

    async fn image_boot_state(&mut self) -> Result<OtaBootState, OtaErrorCode> {
        let mut pt_buf = [0u8; PARTITION_TABLE_MAX_LEN];
        let mut flash = Flash::new(unsafe { FLASH::steal() }, FlashConfig::default())
            .map_err(|_| OtaErrorCode::FlashError)?;
        let mut updater =
            OtaUpdater::new(&mut flash, &mut pt_buf).map_err(|_| OtaErrorCode::FlashError)?;
        match updater.current_ota_state() {
            Ok(OtaImageState::Valid | OtaImageState::Undefined)
            | Err(esp_bootloader_esp_idf::partitions::Error::InvalidState) => Ok(OtaBootState {
                active_confirmed: true,
                active_pending_verify: false,
                inactive_pending: false,
            }),
            Ok(OtaImageState::PendingVerify | OtaImageState::Invalid | OtaImageState::Aborted) => {
                Ok(OtaBootState {
                    active_confirmed: false,
                    active_pending_verify: true,
                    inactive_pending: false,
                })
            }
            Ok(OtaImageState::New) => Ok(OtaBootState {
                active_confirmed: true,
                active_pending_verify: false,
                inactive_pending: true,
            }),
            Ok(_) => Ok(OtaBootState {
                active_confirmed: false,
                active_pending_verify: true,
                inactive_pending: false,
            }),
            Err(_) => Err(OtaErrorCode::FlashError),
        }
    }

    async fn erase_staged(&mut self) -> Result<(), OtaErrorCode> {
        self.stage_len = 0;
        self.next_erase_offset = 0;
        self.staged_ready = false;
        self.active_lease = None;
        Ok(())
    }

    async fn abort(&mut self) {
        self.stage_len = 0;
        self.next_erase_offset = 0;
        self.staged_ready = false;
        self.active_lease = None;
    }

    fn ota_hasher(&mut self) -> Option<&mut dyn od_ota::sha256::OtaHasher> {
        self.hw_sha
            .as_mut()
            .map(|h| h as &mut dyn od_ota::sha256::OtaHasher)
    }
}
