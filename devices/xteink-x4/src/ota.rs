//! ESP32-C3 dual-slot OTA sink (`ota_0` / `ota_1`) backed by `esp-bootloader-esp-idf`.

use crate::reset_log::{self, Phase};
use esp_bootloader_esp_idf::ota::OtaImageState;
use esp_bootloader_esp_idf::ota_updater::OtaUpdater;
use esp_bootloader_esp_idf::partitions::{
    read_partition_table, AppPartitionSubType, DataPartitionSubType, PartitionType,
    PARTITION_TABLE_MAX_LEN,
};
use esp_hal::flash::{Config as FlashConfig, Flash};
use esp_hal::peripherals::FLASH;
use od_device::ota::{
    build_identity_hash_with_header_using, confirm_partitioned_ota_with_retries, OtaBootState,
    OtaConfirmOutcome, OtaPartitionLayout, OtaPartitionSummary, OtaSink, OtaSlotGuard,
    OtaSlotLease, OTA_CONFIRM_MAX_ATTEMPTS,
};
use od_ota::sha256::SHA256_LEN;
use od_ota::wire::{OtaErrorCode, OtaTarget};

const SECTOR_SIZE: u32 = 4096;
/// Write-staging buffer (256 B = 64 words, always 4-byte aligned for ROM flash writes).
const STAGE_LEN: usize = 256;
const BUILD_IDENTITY: &[u8] = env!("OD_BUILD_IDENTITY").as_bytes();

#[inline(never)]
fn inspect_partition_layout() -> Result<OtaPartitionLayout, ()> {
    let mut pt_buf = [0u8; PARTITION_TABLE_MAX_LEN];
    let mut flash =
        Flash::new(unsafe { FLASH::steal() }, FlashConfig::default()).map_err(|_| ())?;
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

#[inline(never)]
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
#[inline(never)]
pub fn mark_ota_valid() -> OtaConfirmOutcome {
    confirm_partitioned_ota_with_retries(
        OTA_CONFIRM_MAX_ATTEMPTS,
        inspect_partition_layout,
        confirm_dual_slot_once,
    )
}

#[inline(never)]
fn probe_partition_header_and_slot_size(header_buf: &mut [u8; 256]) -> (u32, usize) {
    let mut slot_size = 0u32;
    let mut header_len = 0usize;
    let mut pt_buf = [0u8; PARTITION_TABLE_MAX_LEN];
    if let Ok(mut flash) = Flash::new(unsafe { FLASH::steal() }, FlashConfig::default()) {
        if let Ok(pt) = read_partition_table(&mut flash, &mut pt_buf) {
            if let Ok(Some(booted)) = pt.booted_partition() {
                let mut region = booted.as_auto_flash_region(&mut flash);
                if region.read(0, header_buf).is_ok() {
                    header_len = header_buf.len();
                }
            }
        }
        if let Ok(mut updater) = OtaUpdater::new(&mut flash, &mut pt_buf) {
            if let Ok((region, _)) = updater.next_partition() {
                slot_size = region.capacity() as u32;
            }
        }
    }
    (slot_size, header_len)
}

#[inline(never)]
fn check_begin_ota_state() -> Result<(), OtaErrorCode> {
    let mut pt_buf = [0u8; PARTITION_TABLE_MAX_LEN];
    let mut flash = Flash::new(unsafe { FLASH::steal() }, FlashConfig::default())
        .map_err(|_| OtaErrorCode::FlashError)?;
    let mut updater =
        OtaUpdater::new(&mut flash, &mut pt_buf).map_err(|_| OtaErrorCode::FlashError)?;
    match updater.current_ota_state() {
        Ok(OtaImageState::Valid | OtaImageState::Undefined)
        | Err(esp_bootloader_esp_idf::partitions::Error::InvalidState) => Ok(()),
        Ok(_) => Err(OtaErrorCode::Busy),
        Err(_) => Err(OtaErrorCode::FlashError),
    }
}

#[inline(never)]
fn activate_next_ota_partition() -> Result<(), OtaErrorCode> {
    let mut pt_buf = [0u8; PARTITION_TABLE_MAX_LEN];
    let mut flash = Flash::new(unsafe { FLASH::steal() }, FlashConfig::default())
        .map_err(|_| OtaErrorCode::FlashError)?;
    let mut updater =
        OtaUpdater::new(&mut flash, &mut pt_buf).map_err(|_| OtaErrorCode::FlashError)?;
    updater
        .activate_next_partition_with_state(OtaImageState::New)
        .map_err(|_| OtaErrorCode::FlashError)
}

#[inline(never)]
fn read_ota_boot_state() -> Result<OtaBootState, OtaErrorCode> {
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

#[inline(never)]
fn erase_staged_sync(stage_base: u32) -> Result<(), OtaErrorCode> {
    let mut pt_buf = [0u8; PARTITION_TABLE_MAX_LEN];
    let mut flash = Flash::new(unsafe { FLASH::steal() }, FlashConfig::default())
        .map_err(|_| OtaErrorCode::FlashError)?;
    let current_state = {
        let mut updater =
            OtaUpdater::new(&mut flash, &mut pt_buf).map_err(|_| OtaErrorCode::FlashError)?;
        updater.current_ota_state()
    };
    match current_state {
        // Never erase the rollback partition while running an unconfirmed trial image.
        Ok(OtaImageState::PendingVerify) => return Err(OtaErrorCode::Busy),
        // If `mark_staged_pending` already switched `otadata` to the inactive slot (`New`),
        // revert `otadata` back to the currently booted partition before erasing the staged slot.
        Ok(OtaImageState::New) => {
            let booted_sub = read_partition_table(&mut flash, &mut pt_buf)
                .ok()
                .and_then(|pt| pt.booted_partition().ok().flatten())
                .and_then(|p| match p.partition_type() {
                    PartitionType::App(sub) => Some(sub),
                    _ => None,
                })
                .ok_or(OtaErrorCode::FlashError)?;
            let mut updater =
                OtaUpdater::new(&mut flash, &mut pt_buf).map_err(|_| OtaErrorCode::FlashError)?;
            updater
                .ota_data()
                .map_err(|_| OtaErrorCode::FlashError)?
                .set_current_app_partition_with_state(booted_sub, OtaImageState::Valid)
                .map_err(|_| OtaErrorCode::FlashError)?;
        }
        Ok(OtaImageState::Valid | OtaImageState::Undefined)
        | Err(esp_bootloader_esp_idf::partitions::Error::InvalidState) => {}
        Ok(_) | Err(_) => return Err(OtaErrorCode::FlashError),
    }

    // Erase staged flash sectors in the inactive OTA partition (at minimum the first
    // 4 KiB sector so any staged ESP-IDF image header is genuinely cleared in flash).
    let mut updater =
        OtaUpdater::new(&mut flash, &mut pt_buf).map_err(|_| OtaErrorCode::FlashError)?;
    let (mut region, _) = updater
        .next_partition()
        .map_err(|_| OtaErrorCode::FlashError)?;
    let erase_end = stage_base
        .next_multiple_of(SECTOR_SIZE)
        .max(SECTOR_SIZE)
        .min(region.capacity() as u32);
    let mut offset = 0u32;
    while offset < erase_end {
        region
            .erase(offset, offset + SECTOR_SIZE)
            .map_err(|_| OtaErrorCode::FlashError)?;
        offset += SECTOR_SIZE;
    }
    Ok(())
}

/// Exclusive OTA slot ownership state coupling the RAII [`OtaSlotLease`] to both
/// active reception and staged-awaiting-activation phases so no sibling transport
/// can overwrite the inactive partition before [`OtaSink::mark_staged_pending`].
enum OtaSlotState {
    Idle,
    Receiving { lease: OtaSlotLease<'static> },
    Staged { lease: OtaSlotLease<'static> },
}

/// Unified BLE OTA sink for ESP32-C3 (`ota_0` / `ota_1` dual-slot with rollback).
///
/// Write staging uses the caller-provided shared session scratch buffer
/// (mutually exclusive with image inflate and config writes).
pub struct EspOtaSink {
    slot_guard: &'static OtaSlotGuard,
    slot_size: u32,
    running_hash: [u8; SHA256_LEN],
    transport_tag: u8,
    slot_state: OtaSlotState,
    next_erase_offset: u32,
    stage_len: usize,
    stage_base: u32,
    hw_sha: od_esp32::crypto::EspHwSha256Ref<'static, 'static>,
}

impl EspOtaSink {
    /// Probe the partition table to discover the inactive OTA slot size and compute
    /// `running_hash` via hardware SHA-256 (`OD-193`: zero software `sha2` in flash).
    /// If no OTA partition table is present, `slot_size` is `0` (`Unsupported`).
    pub fn probe_for_transport(
        slot_guard: &'static OtaSlotGuard,
        transport_tag: u8,
        mut hw_sha: od_esp32::crypto::EspHwSha256Ref<'static, 'static>,
    ) -> Self {
        let mut header_buf = [0u8; 256];
        let (slot_size, header_len) = probe_partition_header_and_slot_size(&mut header_buf);
        let running_hash = build_identity_hash_with_header_using(
            &mut hw_sha,
            Some(OtaTarget::Esp32C3),
            BUILD_IDENTITY,
            &header_buf[..header_len],
        );
        Self {
            slot_guard,
            slot_size,
            running_hash,
            transport_tag,
            slot_state: OtaSlotState::Idle,
            next_erase_offset: 0,
            stage_len: 0,
            stage_base: 0,
            hw_sha,
        }
    }

    #[inline(never)]
    fn flush_stage(&mut self, stage: &mut [u8]) -> Result<(), OtaErrorCode> {
        if self.stage_len == 0 {
            return Ok(());
        }
        if stage.len() < STAGE_LEN + PARTITION_TABLE_MAX_LEN || self.stage_len > STAGE_LEN {
            return Err(OtaErrorCode::BadState);
        }
        let aligned_len = self.stage_len.next_multiple_of(4);
        let (chunk_buf, pt_scratch) = stage.split_at_mut(STAGE_LEN);
        let pt_buf: &mut [u8; PARTITION_TABLE_MAX_LEN] = (&mut pt_scratch
            [..PARTITION_TABLE_MAX_LEN])
            .try_into()
            .map_err(|_| OtaErrorCode::BadState)?;
        chunk_buf[self.stage_len..aligned_len].fill(0xFF);

        let mut flash = Flash::new(unsafe { FLASH::steal() }, FlashConfig::default())
            .map_err(|_| OtaErrorCode::FlashError)?;
        let mut updater =
            OtaUpdater::new(&mut flash, pt_buf).map_err(|_| OtaErrorCode::FlashError)?;
        let (mut region, _) = updater
            .next_partition()
            .map_err(|_| OtaErrorCode::FlashError)?;

        let end = self.stage_base + aligned_len as u32;
        while self.next_erase_offset < end {
            reset_log::erase(Some(self.next_erase_offset));
            region
                .erase(self.next_erase_offset, self.next_erase_offset + SECTOR_SIZE)
                .map_err(|_| OtaErrorCode::FlashError)?;
            self.next_erase_offset += SECTOR_SIZE;
        }
        reset_log::erase(None);
        reset_log::progress(Phase::Writing, self.stage_base);
        region
            .write(self.stage_base, &chunk_buf[..aligned_len])
            .map_err(|_| OtaErrorCode::FlashError)?;

        self.stage_base += self.stage_len as u32;
        self.stage_len = 0;
        reset_log::progress(Phase::Receiving, self.stage_base);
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

    fn running_image_hash(&self) -> [u8; SHA256_LEN] {
        self.running_hash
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
        let lease = match core::mem::replace(&mut self.slot_state, OtaSlotState::Idle) {
            OtaSlotState::Idle => self
                .slot_guard
                .try_acquire_lease(self.transport_tag)
                .ok_or(OtaErrorCode::Busy)?,
            OtaSlotState::Staged { lease } => lease,
            OtaSlotState::Receiving { lease } => {
                self.slot_state = OtaSlotState::Receiving { lease };
                return Err(OtaErrorCode::Busy);
            }
        };
        // Refuse to erase the inactive rollback slot while the currently booted
        // image is still an unconfirmed trial (`PendingVerify` / `New`). Any
        // early `?` drops `lease` automatically (`C3`), leaving `slot_state = Idle`.
        check_begin_ota_state()?;
        self.slot_state = OtaSlotState::Receiving { lease };
        self.next_erase_offset = 0;
        self.stage_len = 0;
        self.stage_base = 0;
        reset_log::erase(None);
        reset_log::progress(Phase::Receiving, 0);
        Ok(())
    }

    async fn write_chunk(
        &mut self,
        offset: u32,
        mut data: &[u8],
        stage: &mut [u8],
    ) -> Result<(), OtaErrorCode> {
        if !matches!(self.slot_state, OtaSlotState::Receiving { .. }) || stage.len() < STAGE_LEN {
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
        let lease = match core::mem::replace(&mut self.slot_state, OtaSlotState::Idle) {
            OtaSlotState::Receiving { lease } => lease,
            other => {
                self.slot_state = other;
                return Err(OtaErrorCode::BadState);
            }
        };
        let res = self.flush_stage(stage);
        self.stage_len = 0;
        self.next_erase_offset = 0;
        res?;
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
        reset_log::progress(Phase::MarkingUpdated, self.stage_base);
        activate_next_ota_partition()?;
        reset_log::progress(Phase::UpdateReady, self.stage_base);
        Ok(())
    }

    async fn confirm_running_image(&mut self) -> Result<OtaConfirmOutcome, OtaErrorCode> {
        Ok(mark_ota_valid())
    }

    async fn image_boot_state(&mut self) -> Result<OtaBootState, OtaErrorCode> {
        read_ota_boot_state()
    }

    async fn erase_staged(&mut self) -> Result<(), OtaErrorCode> {
        if self.slot_size == 0 {
            return Err(OtaErrorCode::Unsupported);
        }
        let _lease = match core::mem::replace(&mut self.slot_state, OtaSlotState::Idle) {
            OtaSlotState::Receiving { lease } | OtaSlotState::Staged { lease } => lease,
            OtaSlotState::Idle => self
                .slot_guard
                .try_acquire_lease(self.transport_tag)
                .ok_or(OtaErrorCode::Busy)?,
        };

        erase_staged_sync(self.stage_base)?;

        self.stage_len = 0;
        self.stage_base = 0;
        self.next_erase_offset = 0;
        Ok(())
    }

    async fn abort(&mut self) {
        self.stage_len = 0;
        self.next_erase_offset = 0;
        self.slot_state = OtaSlotState::Idle;
        reset_log::erase(None);
        reset_log::progress(Phase::Idle, 0);
    }

    fn ota_hasher(&mut self) -> &mut dyn od_ota::sha256::OtaHasher {
        &mut self.hw_sha
    }
}
