//! Atomic flash config persistence, boot-loop recovery (`OD-97`), and
//! `CMD_CONFIG_WRITE` / `CMD_CONFIG_CHUNK` reassembly.
//!
//! ## Flash layout, wear bounds, and counter rollover
//!
//! [`PersistentConfigStore`] owns three 4 KiB NOR sectors:
//! - Sector 0 (`Slot A`) and Sector 1 (`Slot B`): alternating ping-pong config slots,
//!   each carrying a 16-byte header (`"ODCF"`, `u32` generation, `u16` payload len,
//!   `u16` payload CRC, `u16` reserved, `u16` header CRC) followed by the validated
//!   FlexTLV payload. Payload is programmed before the header so power loss mid-commit
//!   leaves the inactive slot invalid and preserves the previous known-good slot.
//! - Sector 2 (`BootLog`): 4-byte magic (`"ODB1"`) followed by `BOOT_LOG_ENTRIES` (`1023`)
//!   word-aligned 4-byte entries (`[state, 0xFF, 0xFF, 0xFF]`). Each boot programs one
//!   word twice (`0xFE` unconfirmed on boot, then `0x00` healthy at the stable-runtime
//!   milestone), staying within nRF52 NVMC's 2-write-per-word (`nWRITE`) limit.
//!
//! Wear and rollover bounds:
//! - Routine boot: 1 word programmed twice; 1 boot-log sector erase every `1023` boots.
//!   When the boot log fills, the next boot erases Sector 2, writes `"ODB1"`, and carries
//!   any in-progress crash streak (`streak.min(BOOT_LOOP_DEFAULTS_THRESHOLD)`) across rollover
//!   so boot-loop detection and two-stage fallback cannot be bypassed at the sector boundary.
//! - Config write: 1 inactive-slot erase + 1 sequential payload/header program; generation
//!   is strictly monotonic `u32` (`1..=u32::MAX`), failing closed with
//!   [`StorageError::GenerationExhausted`] at `u32::MAX` rather than wrapping (exceeding
//!   100k NOR erase endurance by > 40,000x).
//! - Platform flash adapters:
//!   - **ESP32-C3 (`xteink-x4`)**: `OfflineEraseFlash` keeps all 4 KiB sector erases off
//!     live BLE links by reclaiming `failed_sectors` / `inactive_sector` and compacting its
//!     85-entry append-only bond sector offline at the post-stable-window healthy milestone
//!     (between advertising windows), and writes live commits in 64-byte verified chunks.
//!   - **nRF52 (`devices/nrf52`)**: `nrf-mpsl::Flash` executes async erases and
//!     word-aligned [`WordProgram`] writes inside MPSL radio timeslots, confirming boot
//!     health and reclaiming `failed_sectors` at the same post-stable-window milestone.

use od_proto::command::{Command, CommandDecoder, ConfigWritePayload};
use od_proto::config::{config_crc, ConfigWriter, FlexEnvelope};
use od_proto::generated::wire_constants as wire;

/// NOR flash sector size in bytes (4 KiB).
pub const SECTOR_SIZE: usize = 4096;
/// Number of sectors reserved by [`PersistentConfigStore`]: Slot A, Slot B, BootLog.
pub const STORE_SECTORS: u32 = 3;
/// Size of the slot metadata header preceding the config payload.
pub const SLOT_HEADER_LEN: usize = 16;
/// Maximum persisted FlexTLV config payload size (`4096 - 16`).
pub const MAX_PERSISTED_CONFIG_LEN: usize = SECTOR_SIZE - SLOT_HEADER_LEN;
/// Consecutive unconfirmed boots before falling back to previous config or defaults.
pub const BOOT_LOOP_THRESHOLD: u16 = 3;
/// Consecutive unconfirmed boots before falling back past both persisted slots to defaults
/// (e.g. when both the newest config and the older rollback config crash on startup).
pub const BOOT_LOOP_DEFAULTS_THRESHOLD: u16 = BOOT_LOOP_THRESHOLD * 2;

const SLOT_MAGIC: [u8; 4] = *b"ODCF";
const BOOT_ENTRY_UNCONFIRMED: u8 = 0xFE;
const BOOT_ENTRY_HEALTHY: u8 = 0x00;
const BOOT_ENTRY_ERASED: u8 = 0xFF;

/// First word of a formatted boot-log sector.
const BOOT_LOG_MAGIC: [u8; 4] = *b"ODB1";
/// Every boot entry owns a whole 32-bit flash word, `[state, 0xFF, 0xFF, 0xFF]`. The nRF52 NVMC
/// allows a word to be programmed twice between erases (`nWRITE`); an entry is programmed exactly
/// twice (unconfirmed, then healthy). Byte-packed entries would program each word eight times.
const BOOT_ENTRY_STRIDE: usize = 4;
/// Byte offset of the first entry, right after [`BOOT_LOG_MAGIC`].
const BOOT_LOG_FIRST_ENTRY: usize = BOOT_LOG_MAGIC.len();
/// Entries per boot-log sector.
pub const BOOT_LOG_ENTRIES: usize = (SECTOR_SIZE - BOOT_LOG_FIRST_ENTRY) / BOOT_ENTRY_STRIDE;

/// One boot-log entry word carrying `state` in its first byte.
const fn boot_entry_word(state: u8) -> [u8; BOOT_ENTRY_STRIDE] {
    [
        state,
        BOOT_ENTRY_ERASED,
        BOOT_ENTRY_ERASED,
        BOOT_ENTRY_ERASED,
    ]
}

const SECTOR_SLOT_A: u32 = 0;
const SECTOR_SLOT_B: u32 = 1;
const SECTOR_BOOT_LOG: u32 = 2;

/// Next word-aligned transfer within a previously bounds-checked NOR write.
/// A partial word is padded with erased bits so programming it cannot
/// clear neighboring bytes. The aligned middle borrows the original data.
pub struct WordProgram<'a> {
    pub address: u32,
    pub bytes: &'a [u8],
    pub consumed: usize,
}

impl<'a> WordProgram<'a> {
    pub fn first(address: u32, data: &'a [u8], scratch: &'a mut [u8; 4]) -> Option<Self> {
        if data.is_empty() {
            return None;
        }
        let skip = address as usize % scratch.len();
        if skip == 0 && data.len() >= scratch.len() {
            let consumed = data.len() - data.len() % scratch.len();
            return Some(Self {
                address,
                bytes: &data[..consumed],
                consumed,
            });
        }
        let consumed = data.len().min(scratch.len() - skip);
        scratch.fill(0xff);
        scratch[skip..skip + consumed].copy_from_slice(&data[..consumed]);
        Some(Self {
            address: address - skip as u32,
            bytes: scratch,
            consumed,
        })
    }
}

/// Platform-agnostic NOR flash region of 3 × 4 KiB sectors.
///
/// Offsets passed to `read` and `write` are relative to the start of the
/// reserved 3-sector region (`0..3 * 4096`).
pub trait NorFlashRegion {
    type Error;

    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error>;
    fn write(&mut self, offset: u32, data: &[u8]) -> Result<(), Self::Error>;
    fn erase_sector(&mut self, sector_index: u32) -> Result<(), Self::Error>;
}

/// Separate bond sector. Byte offsets are relative to its start.
pub trait BondSector: NorFlashRegion {
    fn read_bond(&mut self, offset: usize, out: &mut [u8]) -> Result<(), Self::Error>;
    fn program_bond(&mut self, offset: usize, data: &[u8]) -> Result<(), Self::Error>;
    fn erase_bond(&mut self) -> Result<(), Self::Error>;
}

/// Platform-agnostic asynchronous NOR flash region of 3 × 4 KiB sectors
/// (e.g. Nordic `nrf-mpsl::Flash` executing erases/writes inside BLE radio timeslots).
///
/// `read` remains synchronous because memory-mapped flash reads do not require a
/// radio timeslot; `write` and `erase_sector` yield until durable.
#[allow(async_fn_in_trait)]
pub trait AsyncNorFlashRegion {
    type Error;

    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error>;
    async fn write(&mut self, offset: u32, data: &[u8]) -> Result<(), Self::Error>;
    async fn erase_sector(&mut self, sector_index: u32) -> Result<(), Self::Error>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageError<E> {
    InvalidConfig,
    BufferTooShort,
    /// The inactive slot is a protected rollback copy (active config not yet confirmed
    /// healthy, or another config was already committed in this boot session).
    Busy,
    /// The 32-bit monotonic generation counter reached `u32::MAX`; fail closed rather than
    /// wrapping and inverting slot ordering.
    GenerationExhausted,
    Flash(E),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootRecovery {
    /// Loaded the highest-generation valid persisted slot cleanly.
    None,
    /// Neither slot was valid; loaded the compiled-in default config.
    DefaultInitial,
    /// Boot-loop threshold reached; rolled back to the older valid slot.
    RolledBackToPrevious,
    /// Boot-loop threshold reached (or primary slot corrupt) with no valid fallback; loaded defaults.
    FellBackToDefaults,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootLoadOutcome {
    pub len: usize,
    pub generation: u32,
    pub recovery: BootRecovery,
    pub unconfirmed_boots: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SlotMeta {
    generation: u32,
    payload_len: usize,
    payload_crc: u16,
}

/// 3-sector atomic FlexTLV configuration store with boot-loop recovery.
/// Bitmask of persisted config sectors scheduled for reclaim at the next healthy milestone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FailedSectors(u8);

impl FailedSectors {
    pub const NONE: Self = Self(0);
    pub const SLOT_A: Self = Self(1 << SECTOR_SLOT_A);
    pub const SLOT_B: Self = Self(1 << SECTOR_SLOT_B);
    pub const BOTH: Self = Self((1 << SECTOR_SLOT_A) | (1 << SECTOR_SLOT_B));

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub const fn contains(self, sector: u32) -> bool {
        sector < 8 && (self.0 & (1u8 << sector)) != 0
    }

    fn clear(&mut self, sector: u32) {
        if sector < 8 {
            self.0 &= !(1u8 << sector);
        }
    }
}

pub struct PersistentConfigStore {
    active_slot: Option<u8>,
    active_generation: u32,
    current_boot_index: Option<usize>,
    /// Bitmask of sectors holding crashing configurations skipped during boot-loop recovery,
    /// erased on [`Self::mark_boot_healthy`] before clearing the boot counter so subsequent
    /// reboots never re-enter the same crash loop.
    failed_sectors: FailedSectors,
    last_recovery: BootRecovery,
    /// Set after a successful commit in the current boot session so a second commit
    /// cannot overwrite the previous known-good slot before the new config boots cleanly.
    committed_this_boot: bool,
}

impl PersistentConfigStore {
    pub const fn new() -> Self {
        Self {
            active_slot: None,
            active_generation: 0,
            current_boot_index: None,
            failed_sectors: FailedSectors::NONE,
            last_recovery: BootRecovery::None,
            committed_this_boot: false,
        }
    }

    /// Most recent boot recovery outcome recorded by [`Self::boot_and_load`].
    pub const fn last_recovery(&self) -> BootRecovery {
        self.last_recovery
    }

    /// Sectors holding skipped crashing configurations awaiting reclaim on healthy milestone.
    pub const fn failed_sectors(&self) -> FailedSectors {
        self.failed_sectors
    }

    /// Whether the current boot has completed its healthy milestone (boot entry marked
    /// healthy and any recovered crashing slots reclaimed).
    pub const fn is_boot_healthy(&self) -> bool {
        self.current_boot_index.is_none() && self.failed_sectors.is_empty()
    }

    /// Inspect the boot log, record this boot attempt as unconfirmed (`0xFE`),
    /// and load the active (or recovered) validated FlexTLV config into `out`.
    pub fn boot_and_load<F: NorFlashRegion>(
        &mut self,
        flash: &mut F,
        default_blob: &[u8],
        out: &mut [u8],
    ) -> Result<BootLoadOutcome, StorageError<F::Error>> {
        if default_blob.len() > MAX_PERSISTED_CONFIG_LEN || out.len() < default_blob.len() {
            return Err(StorageError::BufferTooShort);
        }
        FlexEnvelope::parse_validated(default_blob).map_err(|_| StorageError::InvalidConfig)?;

        let (unconfirmed_boots, boot_index) = self.record_boot_attempt(flash)?;
        self.current_boot_index = Some(boot_index);

        let slot_a = read_valid_slot_with(|o, b| flash.read(o, b), SECTOR_SLOT_A, out)?;
        let slot_b = read_valid_slot_with(|o, b| flash.read(o, b), SECTOR_SLOT_B, out)?;

        let choice = choose_boot_slot(slot_a, slot_b, unconfirmed_boots);

        self.finish_boot_load(
            |o, b| flash.read(o, b),
            choice,
            unconfirmed_boots,
            default_blob,
            out,
        )
    }

    /// Async counterpart to [`Self::boot_and_load`] for radio-timeslot flash drivers.
    pub async fn boot_and_load_async<F: AsyncNorFlashRegion>(
        &mut self,
        flash: &mut F,
        default_blob: &[u8],
        out: &mut [u8],
    ) -> Result<BootLoadOutcome, StorageError<F::Error>> {
        if default_blob.len() > MAX_PERSISTED_CONFIG_LEN || out.len() < default_blob.len() {
            return Err(StorageError::BufferTooShort);
        }
        FlexEnvelope::parse_validated(default_blob).map_err(|_| StorageError::InvalidConfig)?;

        let (unconfirmed_boots, boot_index) = self.record_boot_attempt_async(flash).await?;
        self.current_boot_index = Some(boot_index);

        let slot_a = read_valid_slot_with(|o, b| flash.read(o, b), SECTOR_SLOT_A, out)?;
        let slot_b = read_valid_slot_with(|o, b| flash.read(o, b), SECTOR_SLOT_B, out)?;

        let choice = choose_boot_slot(slot_a, slot_b, unconfirmed_boots);

        self.finish_boot_load(
            |o, b| flash.read(o, b),
            choice,
            unconfirmed_boots,
            default_blob,
            out,
        )
    }

    fn finish_boot_load<E, R: FnMut(u32, &mut [u8]) -> Result<(), E>>(
        &mut self,
        mut read_fn: R,
        choice: BootSlotChoice,
        unconfirmed_boots: u16,
        default_blob: &[u8],
        out: &mut [u8],
    ) -> Result<BootLoadOutcome, StorageError<E>> {
        self.failed_sectors = choice.failed_sectors;
        self.last_recovery = choice.recovery;
        self.committed_this_boot = false;
        if let (Some(slot), Some(meta)) = (choice.chosen_slot, choice.chosen_meta) {
            if out.len() < meta.payload_len {
                return Err(StorageError::BufferTooShort);
            }
            let payload_offset = u32::from(slot) * (SECTOR_SIZE as u32) + (SLOT_HEADER_LEN as u32);
            read_fn(payload_offset, &mut out[..meta.payload_len]).map_err(StorageError::Flash)?;
            self.active_slot = Some(slot);
            self.active_generation = meta.generation;
            Ok(BootLoadOutcome {
                len: meta.payload_len,
                generation: meta.generation,
                recovery: choice.recovery,
                unconfirmed_boots,
            })
        } else {
            out[..default_blob.len()].copy_from_slice(default_blob);
            self.active_slot = None;
            self.active_generation = 0;
            Ok(BootLoadOutcome {
                len: default_blob.len(),
                generation: 0,
                recovery: choice.recovery,
                unconfirmed_boots,
            })
        }
    }

    /// Clear the current boot's unconfirmed marker (`0xFE` -> `0x00`) once platform
    /// services are healthy. If this boot recovered from a crash loop, erases all
    /// skipped crashing slots first so subsequent reboots stay on the recovered config.
    pub fn mark_boot_healthy<F: NorFlashRegion>(
        &mut self,
        flash: &mut F,
    ) -> Result<(), StorageError<F::Error>> {
        for bad_sector in [SECTOR_SLOT_A, SECTOR_SLOT_B] {
            if self.failed_sectors.contains(bad_sector) {
                flash
                    .erase_sector(bad_sector)
                    .map_err(StorageError::Flash)?;
                self.failed_sectors.clear(bad_sector);
            }
        }
        let Some(index) = self.current_boot_index else {
            return Ok(());
        };
        let offset = SECTOR_BOOT_LOG * (SECTOR_SIZE as u32) + (index as u32);
        flash
            .write(offset, &boot_entry_word(BOOT_ENTRY_HEALTHY))
            .map_err(StorageError::Flash)?;
        self.current_boot_index = None;
        Ok(())
    }

    /// Async counterpart to [`Self::mark_boot_healthy`] for radio-timeslot flash drivers.
    pub async fn mark_boot_healthy_async<F: AsyncNorFlashRegion>(
        &mut self,
        flash: &mut F,
    ) -> Result<(), StorageError<F::Error>> {
        for bad_sector in [SECTOR_SLOT_A, SECTOR_SLOT_B] {
            if self.failed_sectors.contains(bad_sector) {
                flash
                    .erase_sector(bad_sector)
                    .await
                    .map_err(StorageError::Flash)?;
                self.failed_sectors.clear(bad_sector);
            }
        }
        let Some(index) = self.current_boot_index else {
            return Ok(());
        };
        let offset = SECTOR_BOOT_LOG * (SECTOR_SIZE as u32) + (index as u32);
        flash
            .write(offset, &boot_entry_word(BOOT_ENTRY_HEALTHY))
            .await
            .map_err(StorageError::Flash)?;
        self.current_boot_index = None;
        Ok(())
    }

    /// Validate `blob` as a FlexTLV envelope and atomically commit it to the
    /// inactive flash slot, writing the header last.
    pub fn commit<F: NorFlashRegion>(
        &mut self,
        flash: &mut F,
        blob: &[u8],
    ) -> Result<u32, StorageError<F::Error>> {
        let (target_slot, next_gen, header) = self.prepare_commit(blob)?;
        let sector_index = u32::from(target_slot);
        let base = sector_index * (SECTOR_SIZE as u32);

        flash
            .erase_sector(sector_index)
            .map_err(StorageError::Flash)?;
        flash
            .write(base + (SLOT_HEADER_LEN as u32), blob)
            .map_err(StorageError::Flash)?;
        flash.write(base, &header).map_err(StorageError::Flash)?;

        self.failed_sectors.clear(sector_index);
        self.active_slot = Some(target_slot);
        self.active_generation = next_gen;
        self.committed_this_boot = true;
        Ok(next_gen)
    }

    /// Async counterpart to [`Self::commit`] for radio-timeslot flash drivers.
    /// Reports `Ok` only after erase, payload write, and commit header write are all durable.
    pub async fn commit_async<F: AsyncNorFlashRegion>(
        &mut self,
        flash: &mut F,
        blob: &[u8],
    ) -> Result<u32, StorageError<F::Error>> {
        let (target_slot, next_gen, header) = self.prepare_commit(blob)?;
        let sector_index = u32::from(target_slot);
        let base = sector_index * (SECTOR_SIZE as u32);

        flash
            .erase_sector(sector_index)
            .await
            .map_err(StorageError::Flash)?;
        flash
            .write(base + (SLOT_HEADER_LEN as u32), blob)
            .await
            .map_err(StorageError::Flash)?;
        flash
            .write(base, &header)
            .await
            .map_err(StorageError::Flash)?;

        self.failed_sectors.clear(sector_index);
        self.active_slot = Some(target_slot);
        self.active_generation = next_gen;
        self.committed_this_boot = true;
        Ok(next_gen)
    }

    /// Whether a commit may safely erase and overwrite [`Self::inactive_sector`].
    ///
    /// - Running on compiled-in defaults (`active_slot == None`) is allowed once per boot.
    /// - When a persisted slot is active, overwriting its opposite slot is allowed only after
    ///   the active config has passed its healthy boot milestone ([`Self::is_boot_healthy`])
    ///   and no other unbooted config has already been committed during this boot.
    pub const fn can_commit(&self) -> bool {
        if self.committed_this_boot {
            return false;
        }
        self.active_slot.is_none() || self.is_boot_healthy()
    }

    /// Currently active config slot sector (`Some(0)` or `Some(1)`), or `None` when running on defaults.
    pub const fn active_slot(&self) -> Option<u32> {
        match self.active_slot {
            Some(slot) => Some(slot as u32),
            None => None,
        }
    }

    /// Inactive sector for the next commit. A blocking driver may reclaim
    /// it only after the active configuration has survived startup.
    pub fn inactive_sector(&self) -> u32 {
        match self.active_slot {
            Some(0) => SECTOR_SLOT_B,
            _ => SECTOR_SLOT_A,
        }
    }

    fn prepare_commit<E>(
        &self,
        blob: &[u8],
    ) -> Result<(u8, u32, [u8; SLOT_HEADER_LEN]), StorageError<E>> {
        if !self.can_commit() {
            return Err(StorageError::Busy);
        }
        if blob.len() > MAX_PERSISTED_CONFIG_LEN {
            return Err(StorageError::BufferTooShort);
        }
        FlexEnvelope::parse_validated(blob).map_err(|_| StorageError::InvalidConfig)?;

        let payload_crc = config_crc(blob).map_err(|_| StorageError::InvalidConfig)?;
        let target_slot = self.inactive_sector() as u8;
        let next_gen = self
            .active_generation
            .checked_add(1)
            .ok_or(StorageError::GenerationExhausted)?;
        let header = encode_slot_header(next_gen, blob.len() as u16, payload_crc);
        Ok((target_slot, next_gen, header))
    }

    fn record_boot_attempt<F: NorFlashRegion>(
        &self,
        flash: &mut F,
    ) -> Result<(u16, usize), StorageError<F::Error>> {
        let mut log = [BOOT_ENTRY_ERASED; SECTOR_SIZE];
        flash
            .read(SECTOR_BOOT_LOG * (SECTOR_SIZE as u32), &mut log)
            .map_err(StorageError::Flash)?;

        let base = SECTOR_BOOT_LOG * (SECTOR_SIZE as u32);
        let (streak, write_index) = match scan_boot_log(&log) {
            BootLogScan::Entries {
                first_erased,
                streak,
            } if first_erased < SECTOR_SIZE => (streak, first_erased),
            scan => {
                // Unformatted (first boot or pre-word-entry layout) or full: start a fresh
                // sector, carrying a crash streak across so boot-loop detection survives.
                let streak = match scan {
                    BootLogScan::Entries { streak, .. } => streak,
                    BootLogScan::Unformatted => 0,
                };
                flash
                    .erase_sector(SECTOR_BOOT_LOG)
                    .map_err(StorageError::Flash)?;
                flash
                    .write(base, &BOOT_LOG_MAGIC)
                    .map_err(StorageError::Flash)?;
                let carry = usize::from(rollover_carried_streak(streak));
                for i in 0..carry {
                    let at = base + (BOOT_LOG_FIRST_ENTRY + i * BOOT_ENTRY_STRIDE) as u32;
                    flash
                        .write(at, &boot_entry_word(BOOT_ENTRY_UNCONFIRMED))
                        .map_err(StorageError::Flash)?;
                }
                (streak, BOOT_LOG_FIRST_ENTRY + carry * BOOT_ENTRY_STRIDE)
            }
        };

        flash
            .write(
                base + (write_index as u32),
                &boot_entry_word(BOOT_ENTRY_UNCONFIRMED),
            )
            .map_err(StorageError::Flash)?;

        Ok((streak, write_index))
    }

    async fn record_boot_attempt_async<F: AsyncNorFlashRegion>(
        &self,
        flash: &mut F,
    ) -> Result<(u16, usize), StorageError<F::Error>> {
        let mut log = [BOOT_ENTRY_ERASED; SECTOR_SIZE];
        flash
            .read(SECTOR_BOOT_LOG * (SECTOR_SIZE as u32), &mut log)
            .map_err(StorageError::Flash)?;

        let base = SECTOR_BOOT_LOG * (SECTOR_SIZE as u32);
        let (streak, write_index) = match scan_boot_log(&log) {
            BootLogScan::Entries {
                first_erased,
                streak,
            } if first_erased < SECTOR_SIZE => (streak, first_erased),
            scan => {
                let streak = match scan {
                    BootLogScan::Entries { streak, .. } => streak,
                    BootLogScan::Unformatted => 0,
                };
                flash
                    .erase_sector(SECTOR_BOOT_LOG)
                    .await
                    .map_err(StorageError::Flash)?;
                flash
                    .write(base, &BOOT_LOG_MAGIC)
                    .await
                    .map_err(StorageError::Flash)?;
                let carry = usize::from(rollover_carried_streak(streak));
                for i in 0..carry {
                    let at = base + (BOOT_LOG_FIRST_ENTRY + i * BOOT_ENTRY_STRIDE) as u32;
                    flash
                        .write(at, &boot_entry_word(BOOT_ENTRY_UNCONFIRMED))
                        .await
                        .map_err(StorageError::Flash)?;
                }
                (streak, BOOT_LOG_FIRST_ENTRY + carry * BOOT_ENTRY_STRIDE)
            }
        };

        flash
            .write(
                base + (write_index as u32),
                &boot_entry_word(BOOT_ENTRY_UNCONFIRMED),
            )
            .await
            .map_err(StorageError::Flash)?;

        Ok((streak, write_index))
    }
}

impl Default for PersistentConfigStore {
    fn default() -> Self {
        Self::new()
    }
}

fn encode_slot_header(
    generation: u32,
    payload_len: u16,
    payload_crc: u16,
) -> [u8; SLOT_HEADER_LEN] {
    let mut header = [0u8; SLOT_HEADER_LEN];
    header[..4].copy_from_slice(&SLOT_MAGIC);
    header[4..8].copy_from_slice(&generation.to_le_bytes());
    header[8..10].copy_from_slice(&payload_len.to_le_bytes());
    header[10..12].copy_from_slice(&0u16.to_le_bytes());
    header[12..14].copy_from_slice(&payload_crc.to_le_bytes());
    let header_crc = config_crc(&header[..14]).unwrap_or(0);
    header[14..16].copy_from_slice(&header_crc.to_le_bytes());
    header
}

/// What [`scan_boot_log`] found in the boot-log sector.
enum BootLogScan {
    /// No [`BOOT_LOG_MAGIC`]: erased, or written by the older byte-packed layout.
    Unformatted,
    /// `first_erased` is the byte offset of the first erased entry word (`SECTOR_SIZE` if full).
    Entries { first_erased: usize, streak: u16 },
}

fn scan_boot_log(log: &[u8; SECTOR_SIZE]) -> BootLogScan {
    scan_boot_log_slice(log)
}

fn scan_boot_log_slice(log: &[u8]) -> BootLogScan {
    if log.len() < BOOT_LOG_FIRST_ENTRY || log[..BOOT_LOG_FIRST_ENTRY] != BOOT_LOG_MAGIC {
        return BootLogScan::Unformatted;
    }
    let end = log.len() - (log.len() - BOOT_LOG_FIRST_ENTRY) % BOOT_ENTRY_STRIDE;
    let state_at = |offset: usize| log[offset];
    let first_erased = (BOOT_LOG_FIRST_ENTRY..end)
        .step_by(BOOT_ENTRY_STRIDE)
        .find(|&offset| state_at(offset) == BOOT_ENTRY_ERASED)
        .unwrap_or(end);

    let mut streak = 0u16;
    for offset in (BOOT_LOG_FIRST_ENTRY..first_erased)
        .step_by(BOOT_ENTRY_STRIDE)
        .rev()
    {
        if state_at(offset) == BOOT_ENTRY_UNCONFIRMED {
            streak = streak.saturating_add(1);
        } else {
            break;
        }
    }
    BootLogScan::Entries {
        first_erased,
        streak,
    }
}

/// Unconfirmed boot streak carried into a freshly erased boot-log sector on rollover.
/// Capping at [`BOOT_LOOP_DEFAULTS_THRESHOLD`] keeps rollover bounded to 6 words while
/// remaining observationally equivalent to an unbounded counter for [`choose_boot_slot`].
const fn rollover_carried_streak(streak: u16) -> u16 {
    if streak > BOOT_LOOP_DEFAULTS_THRESHOLD {
        BOOT_LOOP_DEFAULTS_THRESHOLD
    } else {
        streak
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BootSlotChoice {
    chosen_slot: Option<u8>,
    chosen_meta: Option<SlotMeta>,
    recovery: BootRecovery,
    failed_sectors: FailedSectors,
}

fn choose_boot_slot(
    slot_a: Option<SlotMeta>,
    slot_b: Option<SlotMeta>,
    unconfirmed_boots: u16,
) -> BootSlotChoice {
    if let (Some(a), Some(b)) = (slot_a, slot_b) {
        if a.generation == b.generation {
            // Equal non-zero generations cannot occur under strictly monotonic commits and
            // make primary vs. rollback ambiguous; fail closed to defaults and reclaim both.
            return BootSlotChoice {
                chosen_slot: None,
                chosen_meta: None,
                recovery: BootRecovery::FellBackToDefaults,
                failed_sectors: FailedSectors::BOTH,
            };
        }
    }

    if unconfirmed_boots >= BOOT_LOOP_DEFAULTS_THRESHOLD {
        let failed_sectors = match (slot_a.is_some(), slot_b.is_some()) {
            (true, true) => FailedSectors::BOTH,
            (true, false) => FailedSectors::SLOT_A,
            (false, true) => FailedSectors::SLOT_B,
            (false, false) => FailedSectors::NONE,
        };
        BootSlotChoice {
            chosen_slot: None,
            chosen_meta: None,
            recovery: BootRecovery::FellBackToDefaults,
            failed_sectors,
        }
    } else if unconfirmed_boots >= BOOT_LOOP_THRESHOLD {
        match (slot_a, slot_b) {
            (Some(a), Some(b)) => {
                if a.generation > b.generation {
                    BootSlotChoice {
                        chosen_slot: Some(SECTOR_SLOT_B as u8),
                        chosen_meta: Some(b),
                        recovery: BootRecovery::RolledBackToPrevious,
                        failed_sectors: FailedSectors::SLOT_A,
                    }
                } else {
                    BootSlotChoice {
                        chosen_slot: Some(SECTOR_SLOT_A as u8),
                        chosen_meta: Some(a),
                        recovery: BootRecovery::RolledBackToPrevious,
                        failed_sectors: FailedSectors::SLOT_B,
                    }
                }
            }
            (Some(_), None) => BootSlotChoice {
                chosen_slot: None,
                chosen_meta: None,
                recovery: BootRecovery::FellBackToDefaults,
                failed_sectors: FailedSectors::SLOT_A,
            },
            (None, Some(_)) => BootSlotChoice {
                chosen_slot: None,
                chosen_meta: None,
                recovery: BootRecovery::FellBackToDefaults,
                failed_sectors: FailedSectors::SLOT_B,
            },
            (None, None) => BootSlotChoice {
                chosen_slot: None,
                chosen_meta: None,
                recovery: BootRecovery::FellBackToDefaults,
                failed_sectors: FailedSectors::NONE,
            },
        }
    } else {
        match (slot_a, slot_b) {
            (Some(a), Some(b)) => {
                if a.generation > b.generation {
                    BootSlotChoice {
                        chosen_slot: Some(SECTOR_SLOT_A as u8),
                        chosen_meta: Some(a),
                        recovery: BootRecovery::None,
                        failed_sectors: FailedSectors::NONE,
                    }
                } else {
                    BootSlotChoice {
                        chosen_slot: Some(SECTOR_SLOT_B as u8),
                        chosen_meta: Some(b),
                        recovery: BootRecovery::None,
                        failed_sectors: FailedSectors::NONE,
                    }
                }
            }
            (Some(a), None) => BootSlotChoice {
                chosen_slot: Some(SECTOR_SLOT_A as u8),
                chosen_meta: Some(a),
                recovery: BootRecovery::None,
                failed_sectors: FailedSectors::NONE,
            },
            (None, Some(b)) => BootSlotChoice {
                chosen_slot: Some(SECTOR_SLOT_B as u8),
                chosen_meta: Some(b),
                recovery: BootRecovery::None,
                failed_sectors: FailedSectors::NONE,
            },
            (None, None) => BootSlotChoice {
                chosen_slot: None,
                chosen_meta: None,
                recovery: BootRecovery::DefaultInitial,
                failed_sectors: FailedSectors::NONE,
            },
        }
    }
}

fn decode_slot_header(header: &[u8; SLOT_HEADER_LEN]) -> Option<SlotMeta> {
    if header[..4] != SLOT_MAGIC {
        return None;
    }
    let expected_hcrc = u16::from_le_bytes([header[14], header[15]]);
    let actual_hcrc = config_crc(&header[..14]).ok()?;
    if expected_hcrc != actual_hcrc {
        return None;
    }

    let generation = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    let payload_len = usize::from(u16::from_le_bytes([header[8], header[9]]));
    let payload_crc = u16::from_le_bytes([header[12], header[13]]);
    if generation == 0 || payload_len == 0 || payload_len > MAX_PERSISTED_CONFIG_LEN {
        return None;
    }
    Some(SlotMeta {
        generation,
        payload_len,
        payload_crc,
    })
}

fn read_valid_slot_with<E, R: FnMut(u32, &mut [u8]) -> Result<(), E>>(
    mut read_fn: R,
    sector_index: u32,
    scratch: &mut [u8],
) -> Result<Option<SlotMeta>, StorageError<E>> {
    let base = sector_index * (SECTOR_SIZE as u32);
    let mut header = [0u8; SLOT_HEADER_LEN];
    read_fn(base, &mut header).map_err(StorageError::Flash)?;

    let Some(meta) = decode_slot_header(&header) else {
        return Ok(None);
    };
    if scratch.len() < meta.payload_len {
        return Err(StorageError::BufferTooShort);
    }

    let payload = &mut scratch[..meta.payload_len];
    read_fn(base + (SLOT_HEADER_LEN as u32), payload).map_err(StorageError::Flash)?;
    let Ok(actual_pcrc) = config_crc(payload) else {
        return Ok(None);
    };
    if actual_pcrc != meta.payload_crc {
        return Ok(None);
    }
    if FlexEnvelope::parse_validated(payload).is_err() {
        return Ok(None);
    }

    Ok(Some(meta))
}

/// Outcome of feeding one `CMD_CONFIG_WRITE` (`0x41`) or `CMD_CONFIG_CHUNK` (`0x42`) frame.
#[derive(Debug, PartialEq, Eq)]
pub enum ConfigWriteStep<'a> {
    PendingAck,
    Complete(&'a [u8]),
    Nack(u8),
}

/// Bounded reassembler for `CMD_CONFIG_WRITE` + `CMD_CONFIG_CHUNK` frames.
///
/// Borrows caller-provided scratch storage on each [`push`](Self::push) so BLE
/// transports can share one session scratch buffer across config writes, image
/// decompression, and OTA staging.
pub struct ConfigWriteReassembler {
    expected_len: usize,
    received: usize,
    active: bool,
}

impl ConfigWriteReassembler {
    pub const fn new() -> Self {
        Self {
            expected_len: 0,
            received: 0,
            active: false,
        }
    }

    /// Returns `true` while a multi-chunk `CMD_CONFIG_WRITE` is awaiting
    /// follow-up `CMD_CONFIG_CHUNK` frames (`T2`).
    pub const fn is_active(&self) -> bool {
        self.active
    }

    pub fn reset(&mut self) {
        self.expected_len = 0;
        self.received = 0;
        self.active = false;
    }

    pub fn push<'a>(&mut self, frame: &[u8], buf: &'a mut [u8]) -> ConfigWriteStep<'a> {
        let Ok(cmd) = CommandDecoder::decode(frame) else {
            self.reset();
            return ConfigWriteStep::Nack(wire::OD_ERR_CONFIG_WRITE_FAILED as u8);
        };
        match cmd {
            Command::ConfigWrite(ConfigWritePayload::Single { data }) => {
                self.reset();
                if data.len() > MAX_PERSISTED_CONFIG_LEN
                    || data.len() > buf.len()
                    || FlexEnvelope::parse_validated(data).is_err()
                {
                    return ConfigWriteStep::Nack(wire::OD_ERR_CONFIG_WRITE_FAILED as u8);
                }
                buf[..data.len()].copy_from_slice(data);
                ConfigWriteStep::Complete(&buf[..data.len()])
            }
            Command::ConfigWrite(ConfigWritePayload::FirstChunk { total_len, data }) => {
                let total = usize::from(total_len);
                if total == 0
                    || total > MAX_PERSISTED_CONFIG_LEN
                    || data.len() > total
                    || total > ConfigWriter::MAX_SIZE
                    || total > buf.len()
                {
                    self.reset();
                    return ConfigWriteStep::Nack(wire::OD_ERR_CONFIG_WRITE_FAILED as u8);
                }
                buf[..data.len()].copy_from_slice(data);
                self.expected_len = total;
                self.received = data.len();
                self.active = true;
                ConfigWriteStep::PendingAck
            }
            Command::ConfigChunk(data) => {
                if !self.active {
                    return ConfigWriteStep::Nack(wire::OD_ERR_CONFIG_WRITE_FAILED as u8);
                }
                let Some(next) = self.received.checked_add(data.len()) else {
                    self.reset();
                    return ConfigWriteStep::Nack(wire::OD_ERR_CONFIG_WRITE_FAILED as u8);
                };
                if next > self.expected_len || next > buf.len() {
                    self.reset();
                    return ConfigWriteStep::Nack(wire::OD_ERR_CONFIG_WRITE_FAILED as u8);
                }
                buf[self.received..next].copy_from_slice(data);
                self.received = next;
                if self.received == self.expected_len {
                    self.active = false;
                    let total = self.expected_len;
                    self.expected_len = 0;
                    self.received = 0;
                    if FlexEnvelope::parse_validated(&buf[..total]).is_err() {
                        return ConfigWriteStep::Nack(wire::OD_ERR_CONFIG_WRITE_FAILED as u8);
                    }
                    ConfigWriteStep::Complete(&buf[..total])
                } else {
                    ConfigWriteStep::PendingAck
                }
            }
            _ => {
                self.reset();
                ConfigWriteStep::Nack(wire::OD_ERR_CONFIG_WRITE_FAILED as u8)
            }
        }
    }
}

impl Default for ConfigWriteReassembler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use od_proto::config::encode_config;
    use od_proto::generated::tlv_schema::SystemConfig;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum FaultAction {
        Erase(u32),
        WriteAt(u32),
    }

    struct MockFlash {
        data: [u8; (STORE_SECTORS as usize) * SECTOR_SIZE],
        fail_on: Option<FaultAction>,
        write_ops: usize,
        /// Programs of each 32-bit word since its sector was last erased.
        word_writes: [u8; (STORE_SECTORS as usize) * SECTOR_SIZE / 4],
        /// Most programs any word has received between erases.
        max_word_writes: u8,
    }

    impl MockFlash {
        fn new() -> Self {
            Self {
                data: [0xFF; (STORE_SECTORS as usize) * SECTOR_SIZE],
                fail_on: None,
                write_ops: 0,
                word_writes: [0; (STORE_SECTORS as usize) * SECTOR_SIZE / 4],
                max_word_writes: 0,
            }
        }
    }

    impl NorFlashRegion for MockFlash {
        type Error = &'static str;

        fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
            let start = offset as usize;
            let end = start + buf.len();
            buf.copy_from_slice(&self.data[start..end]);
            Ok(())
        }

        fn write(&mut self, offset: u32, data: &[u8]) -> Result<(), Self::Error> {
            if self.fail_on == Some(FaultAction::WriteAt(offset)) {
                return Err("injected power loss during write");
            }
            self.write_ops += 1;
            let start = offset as usize;
            for word in (start / 4)..=((start + data.len() - 1) / 4) {
                self.word_writes[word] += 1;
                self.max_word_writes = self.max_word_writes.max(self.word_writes[word]);
            }
            for (dst, &src) in self.data[start..start + data.len()].iter_mut().zip(data) {
                *dst &= src;
            }
            Ok(())
        }

        fn erase_sector(&mut self, sector_index: u32) -> Result<(), Self::Error> {
            if self.fail_on == Some(FaultAction::Erase(sector_index)) {
                return Err("injected power loss during erase");
            }
            let start = (sector_index as usize) * SECTOR_SIZE;
            self.data[start..start + SECTOR_SIZE].fill(0xFF);
            self.word_writes[start / 4..(start + SECTOR_SIZE) / 4].fill(0);
            Ok(())
        }
    }

    #[test]
    fn nor_program_batches_aligned_payload_and_preserves_adjacent_bytes() {
        for start in 0..4 {
            for len in [0, 1, 2, 3, 4, 5, 7, 8, 47, 48, 63, 64, 65, 4000, 4080] {
                let input = [0x5a; 4080];
                let mut flash = [0xf3u8; 4096];
                let mut scratch = [0; 4];
                let mut pos = 0;
                let mut calls = 0;
                while let Some(chunk) =
                    WordProgram::first((start + pos) as u32, &input[pos..len], &mut scratch)
                {
                    assert_eq!(chunk.address % 4, 0);
                    assert_eq!(chunk.bytes.len() % 4, 0);
                    for (dest, src) in flash[chunk.address as usize..].iter_mut().zip(chunk.bytes) {
                        *dest &= *src;
                    }
                    pos += chunk.consumed;
                    calls += 1;
                    assert!(calls <= 3);
                }
                assert_eq!(pos, len);
                if start == 0 && matches!(len, 4000 | 4080) {
                    assert_eq!(calls, 1);
                }
                assert!(flash[..start].iter().all(|&b| b == 0xf3));
                assert!(flash[start..start + len].iter().all(|&b| b == 0x52));
                assert!(flash[start + len..].iter().all(|&b| b == 0xf3));
            }
        }
    }

    fn make_config(ic_type: u16, extra_bytes: usize) -> ([u8; 512], usize) {
        let mut pkts = [0u8; 400];
        let mut sys = SystemConfig::zeroed();
        sys.set_ic_type(ic_type);
        pkts[0] = 0;
        pkts[1] = SystemConfig::<()>::ID;
        pkts[2..2 + SystemConfig::<()>::HEAD_LEN].copy_from_slice(sys.as_bytes());
        let mut pos = 2 + SystemConfig::<()>::HEAD_LEN;
        if extra_bytes > 0 {
            pkts[pos] = 1;
            pkts[pos + 1] = wire::OD_PKT_DATA_EXTENDED as u8;
            pos += 2 + extra_bytes;
        }
        let mut out = [0u8; 512];
        let len = encode_config(&pkts[..pos], &mut out).unwrap();
        (out, len)
    }

    #[test]
    fn fault_injection_across_commit_stages_preserves_previous_config() {
        let (def_cfg, def_len) = make_config(3, 0);
        let (cfg1, len1) = make_config(4, 0);
        let (cfg2, len2) = make_config(5, 0);

        let mut flash = MockFlash::new();
        let mut store = PersistentConfigStore::new();
        let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];

        let boot0 = store
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        assert_eq!(boot0.recovery, BootRecovery::DefaultInitial);
        assert_eq!(&buf[..boot0.len], &def_cfg[..def_len]);
        store.mark_boot_healthy(&mut flash).unwrap();

        assert_eq!(store.commit(&mut flash, &cfg1[..len1]), Ok(1));

        // Inject fault during erase of Slot B, payload write of Slot B, and header write of Slot B.
        for action in [
            FaultAction::Erase(1),
            FaultAction::WriteAt(SECTOR_SIZE as u32 + SLOT_HEADER_LEN as u32),
            FaultAction::WriteAt(SECTOR_SIZE as u32),
        ] {
            flash.fail_on = Some(action);
            assert!(store.commit(&mut flash, &cfg2[..len2]).is_err());
            flash.fail_on = None;

            let mut rebooted = PersistentConfigStore::new();
            let outcome = rebooted
                .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
                .unwrap();
            assert_eq!(outcome.recovery, BootRecovery::None);
            assert_eq!(outcome.generation, 1);
            assert_eq!(&buf[..outcome.len], &cfg1[..len1]);
            rebooted.mark_boot_healthy(&mut flash).unwrap();
            store = rebooted;
        }

        // Complete commit of cfg2 succeeds and becomes active.
        assert_eq!(store.commit(&mut flash, &cfg2[..len2]), Ok(2));
        let mut rebooted = PersistentConfigStore::new();
        let outcome = rebooted
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        assert_eq!(outcome.generation, 2);
        assert_eq!(&buf[..outcome.len], &cfg2[..len2]);
    }

    #[test]
    fn invalid_config_rejected_and_boot_loop_recovers_previous_then_defaults() {
        let (def_cfg, def_len) = make_config(3, 0);
        let (cfg1, len1) = make_config(4, 0);
        let (cfg2, len2) = make_config(5, 0);

        let mut flash = MockFlash::new();
        let mut store = PersistentConfigStore::new();
        let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];
        store
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        store.mark_boot_healthy(&mut flash).unwrap();

        // Corrupt config cannot replace persisted state.
        let mut bad = cfg1;
        bad[len1 - 1] ^= 0xff;
        assert_eq!(
            store.commit(&mut flash, &bad[..len1]),
            Err(StorageError::InvalidConfig)
        );

        assert_eq!(store.commit(&mut flash, &cfg1[..len1]), Ok(1));
        assert_eq!(
            store.commit(&mut flash, &cfg2[..len2]),
            Err(StorageError::Busy)
        );

        // Reboot into cfg1 and confirm healthy before committing cfg2.
        let mut store = PersistentConfigStore::new();
        let o1 = store
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        assert_eq!(o1.generation, 1);
        store.mark_boot_healthy(&mut flash).unwrap();
        assert_eq!(store.commit(&mut flash, &cfg2[..len2]), Ok(2));

        // Simulate 3 consecutive crashes without mark_boot_healthy().
        for crash in 0..3 {
            let mut s = PersistentConfigStore::new();
            let outcome = s
                .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
                .unwrap();
            assert_eq!(outcome.unconfirmed_boots, crash);
            assert_eq!(outcome.recovery, BootRecovery::None);
            assert_eq!(&buf[..outcome.len], &cfg2[..len2]);
        }

        // 4th boot sees 3 unconfirmed boots and rolls back to cfg1.
        let mut recovered = PersistentConfigStore::new();
        let outcome = recovered
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        assert_eq!(outcome.recovery, BootRecovery::RolledBackToPrevious);
        assert_eq!(
            recovered.last_recovery(),
            BootRecovery::RolledBackToPrevious
        );
        assert_eq!(recovered.failed_sectors(), FailedSectors::SLOT_B);
        assert_eq!(&buf[..outcome.len], &cfg1[..len1]);
        recovered.mark_boot_healthy(&mut flash).unwrap();
        assert_eq!(recovered.failed_sectors(), FailedSectors::NONE);

        // Next boot after healthy mark MUST stay on recovered cfg1 (crashing cfg2 was erased!).
        let mut clean = PersistentConfigStore::new();
        let outcome = clean
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        assert_eq!(outcome.recovery, BootRecovery::None);
        assert_eq!(outcome.unconfirmed_boots, 0);
        assert_eq!(outcome.generation, 1);
        assert_eq!(&buf[..outcome.len], &cfg1[..len1]);
        clean.mark_boot_healthy(&mut flash).unwrap();

        // Now simulate 3 consecutive crashes on lone slot cfg1 -> FellBackToDefaults must erase
        // Slot A on healthy mark so the following boot stays on defaults without looping.
        for _ in 0..3 {
            let mut s = PersistentConfigStore::new();
            let outcome = s
                .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
                .unwrap();
            assert_eq!(outcome.recovery, BootRecovery::None);
            assert_eq!(&buf[..outcome.len], &cfg1[..len1]);
        }
        let mut fallback = PersistentConfigStore::new();
        let outcome = fallback
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        assert_eq!(outcome.recovery, BootRecovery::FellBackToDefaults);
        assert_eq!(fallback.failed_sectors(), FailedSectors::SLOT_A);
        assert_eq!(&buf[..outcome.len], &def_cfg[..def_len]);
        fallback.mark_boot_healthy(&mut flash).unwrap();
        assert_eq!(fallback.failed_sectors(), FailedSectors::NONE);

        let mut after_defaults = PersistentConfigStore::new();
        let outcome = after_defaults
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        assert_eq!(outcome.recovery, BootRecovery::DefaultInitial);
        assert_eq!(outcome.unconfirmed_boots, 0);
        assert_eq!(&buf[..outcome.len], &def_cfg[..def_len]);
    }

    #[test]
    fn boot_log_rolls_over_cleanly_and_config_write_reassembles() {
        let (def_cfg, def_len) = make_config(3, 0);
        let mut flash = MockFlash::new();
        let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];
        for _ in 0..(BOOT_LOG_ENTRIES + 5) {
            let mut s = PersistentConfigStore::new();
            let outcome = s
                .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
                .unwrap();
            assert_eq!(outcome.recovery, BootRecovery::DefaultInitial);
            s.mark_boot_healthy(&mut flash).unwrap();
        }

        // Multi-chunk ConfigWriter -> ConfigWriteReassembler round-trip.
        let (big_cfg, big_len) = make_config(3, 288);
        assert!(big_len > ConfigWriter::CHUNK_SIZE);
        let mut writer = ConfigWriter::new(&big_cfg[..big_len]).unwrap();
        let mut reassembler = ConfigWriteReassembler::new();
        let mut scratch = [0u8; MAX_PERSISTED_CONFIG_LEN];
        let mut step_count = 0usize;
        let mut fbuf = [0u8; 256];
        while let Some(frame) = writer.next_frame(&mut fbuf).unwrap() {
            step_count += 1;
            let opcode = frame.opcode as u8;
            match reassembler.push(frame.bytes, &mut scratch) {
                ConfigWriteStep::PendingAck => {
                    let ack = [wire::RESP_ACK as u8, opcode];
                    writer.accept_response(&ack).unwrap();
                }
                ConfigWriteStep::Complete(assembled) => {
                    assert_eq!(assembled, &big_cfg[..big_len]);
                    let ack = [wire::RESP_ACK as u8, opcode];
                    writer.accept_response(&ack).unwrap();
                }
                ConfigWriteStep::Nack(code) => panic!("unexpected NACK: {code}"),
            }
        }
        assert!(step_count >= 2);

        // Undersized scratch buffer must be rejected cleanly without corrupting state.
        let mut short_writer = ConfigWriter::new(&big_cfg[..big_len]).unwrap();
        let first_frame = short_writer.next_frame(&mut fbuf).unwrap().unwrap();
        let mut tiny_scratch = [0u8; 16];
        assert_eq!(
            reassembler.push(first_frame.bytes, &mut tiny_scratch),
            ConfigWriteStep::Nack(wire::OD_ERR_CONFIG_WRITE_FAILED as u8)
        );
    }

    #[test]
    fn boot_log_preserves_crash_streak_across_sector_rollover() {
        let (def_cfg, def_len) = make_config(3, 0);
        let (cfg1, len1) = make_config(4, 0);
        let mut flash = MockFlash::new();
        let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];

        let mut store = PersistentConfigStore::new();
        store
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        store.mark_boot_healthy(&mut flash).unwrap();
        store.commit(&mut flash, &cfg1[..len1]).unwrap();

        // Advance BootLog to BOOT_LOG_ENTRIES - 2 healthy entries, then 2 crashes.
        for _ in 0..(BOOT_LOG_ENTRIES - 3) {
            let mut s = PersistentConfigStore::new();
            s.boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
                .unwrap();
            s.mark_boot_healthy(&mut flash).unwrap();
        }
        // Crash 1 and Crash 2 take the last two entry words of the sector.
        for crash in 0..2 {
            let mut s = PersistentConfigStore::new();
            let o = s
                .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
                .unwrap();
            assert_eq!(o.unconfirmed_boots, crash);
            assert_eq!(o.recovery, BootRecovery::None);
        }
        // Crash 3 triggers sector rollover and must still carry streak=2 -> Crash 4 recovers.
        let mut s3 = PersistentConfigStore::new();
        let o3 = s3
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        assert_eq!(o3.unconfirmed_boots, 2);
        assert_eq!(o3.recovery, BootRecovery::None);

        let mut s4 = PersistentConfigStore::new();
        let o4 = s4
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        assert_eq!(o4.unconfirmed_boots, 3);
        assert_eq!(o4.recovery, BootRecovery::FellBackToDefaults);
    }

    /// Each 32-bit word of the store is programmed at most twice between erases (the nRF52840
    /// `nWRITE` limit): boot entries (unconfirmed, then healthy), config headers, and payloads.
    #[test]
    fn flash_words_are_never_programmed_more_than_twice_between_erases() {
        let (def_cfg, def_len) = make_config(3, 0);
        let (cfg1, len1) = make_config(4, 0);
        let (cfg2, len2) = make_config(5, 288);
        let mut flash = MockFlash::new();
        let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];
        for boot in 0..(3 * BOOT_LOG_ENTRIES) {
            let mut s = PersistentConfigStore::new();
            s.boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
                .unwrap();
            s.mark_boot_healthy(&mut flash).unwrap();
            if boot % 700 == 0 && s.can_commit() {
                let next = if boot % 1400 == 0 {
                    &cfg1[..len1]
                } else {
                    &cfg2[..len2]
                };
                s.commit(&mut flash, next).unwrap();
            }
        }
        assert!(
            flash.max_word_writes <= 2,
            "a flash word was programmed {} times between erases",
            flash.max_word_writes
        );
    }

    /// A boot-log sector written by the older byte-packed layout is reformatted, not misread as
    /// a crash streak (which would fall back to default config).
    #[test]
    fn legacy_byte_packed_boot_log_is_reformatted_without_false_boot_loop() {
        let (def_cfg, def_len) = make_config(3, 0);
        let mut flash = MockFlash::new();
        let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];
        let log = SECTOR_BOOT_LOG as usize * SECTOR_SIZE;
        // Old layout: a crash streak of unconfirmed bytes right at the end of the entries.
        flash.data[log..log + 6].copy_from_slice(&[0x00, 0x00, 0xFE, 0xFE, 0xFE, 0xFE]);
        let mut store = PersistentConfigStore::new();
        let outcome = store
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        assert_eq!(outcome.unconfirmed_boots, 0);
        assert_eq!(outcome.recovery, BootRecovery::DefaultInitial);
        assert_eq!(&flash.data[log..log + 4], &BOOT_LOG_MAGIC);
    }

    struct AsyncMemFlash {
        inner: MockFlash,
        fail_write_after: Option<usize>,
        writes: usize,
        fail_next_erase: bool,
    }

    impl AsyncMemFlash {
        fn new() -> Self {
            Self {
                inner: MockFlash::new(),
                fail_write_after: None,
                writes: 0,
                fail_next_erase: false,
            }
        }
    }

    impl AsyncNorFlashRegion for AsyncMemFlash {
        type Error = &'static str;

        fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
            self.inner.read(offset, buf)
        }

        async fn write(&mut self, offset: u32, data: &[u8]) -> Result<(), Self::Error> {
            if let Some(limit) = self.fail_write_after {
                if self.writes >= limit {
                    return Err("injected write failure");
                }
            }
            self.writes += 1;
            self.inner.write(offset, data)
        }

        async fn erase_sector(&mut self, sector_index: u32) -> Result<(), Self::Error> {
            if self.fail_next_erase {
                self.fail_next_erase = false;
                return Err("injected erase failure");
            }
            self.inner.erase_sector(sector_index)
        }
    }

    fn block_on_ready<F: core::future::Future>(fut: F) -> F::Output {
        use core::pin::Pin;
        use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
        const VTABLE: RawWakerVTable =
            RawWakerVTable::new(|p| RawWaker::new(p, &VTABLE), |_| {}, |_| {}, |_| {});
        let waker = unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) };
        let mut cx = Context::from_waker(&waker);
        let mut fut = core::pin::pin!(fut);
        match Pin::as_mut(&mut fut).poll(&mut cx) {
            Poll::Ready(v) => v,
            Poll::Pending => panic!("AsyncMemFlash future unexpectedly returned Pending"),
        }
    }

    #[test]
    fn async_store_commits_handles_write_failure_and_power_loss_mid_commit() {
        let mut flash = AsyncMemFlash::new();
        let (def_cfg, def_len) = make_config(1, 0);
        let (cfg_v1, v1_len) = make_config(2, 0);
        let (cfg_v2, v2_len) = make_config(3, 0);
        let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];

        // Boot 1: initial default load + async commit v1 + mark healthy.
        let mut store = PersistentConfigStore::new();
        let o1 =
            block_on_ready(store.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
                .unwrap();
        assert_eq!(o1.recovery, BootRecovery::DefaultInitial);
        let g1 = block_on_ready(store.commit_async(&mut flash, &cfg_v1[..v1_len])).unwrap();
        assert_eq!(g1, 1);
        // Same-boot second commit before rebooting into v1 is rejected without touching flash.
        assert_eq!(
            block_on_ready(store.commit_async(&mut flash, &cfg_v2[..v2_len])),
            Err(StorageError::Busy)
        );
        // Reboot into v1 and mark it healthy so committing v2 is allowed.
        let mut store = PersistentConfigStore::new();
        let o_v1 =
            block_on_ready(store.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
                .unwrap();
        assert_eq!(o_v1.generation, 1);
        block_on_ready(store.mark_boot_healthy_async(&mut flash)).unwrap();

        // Failed erase leaves active slot/generation untouched.
        flash.fail_next_erase = true;
        assert!(matches!(
            block_on_ready(store.commit_async(&mut flash, &cfg_v2[..v2_len])),
            Err(StorageError::Flash(_))
        ));

        // Simulate power interruption after payload write (before header write):
        // fail on the 2nd write of commit_async (write 0 = payload, write 1 = header).
        flash.writes = 0;
        flash.fail_write_after = Some(1);
        assert!(matches!(
            block_on_ready(store.commit_async(&mut flash, &cfg_v2[..v2_len])),
            Err(StorageError::Flash(_))
        ));
        flash.fail_write_after = None;

        // Reboot after interrupted commit must still load intact v1 cleanly.
        let mut rebooted = PersistentConfigStore::new();
        let o2 =
            block_on_ready(rebooted.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
                .unwrap();
        assert_eq!(o2.recovery, BootRecovery::None);
        assert_eq!(o2.generation, 1);
        assert_eq!(&buf[..o2.len], &cfg_v1[..v1_len]);
    }

    #[test]
    fn transient_write_error_after_reclaim_erase_retries_and_keeps_recovered_config() {
        let mut flash = AsyncMemFlash::new();
        let (def_cfg, def_len) = make_config(1, 0);
        let (cfg_v1, v1_len) = make_config(2, 0);
        let (cfg_v2, v2_len) = make_config(3, 0);
        let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];

        // Commit v1 (Slot A, gen=1) and v2 (Slot B, gen=2).
        let mut store = PersistentConfigStore::new();
        block_on_ready(store.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
            .unwrap();
        block_on_ready(store.commit_async(&mut flash, &cfg_v1[..v1_len])).unwrap();
        let mut store = PersistentConfigStore::new();
        block_on_ready(store.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
            .unwrap();
        block_on_ready(store.mark_boot_healthy_async(&mut flash)).unwrap();
        block_on_ready(store.commit_async(&mut flash, &cfg_v2[..v2_len])).unwrap();

        // Three unconfirmed boots on crashing v2.
        for _ in 0..BOOT_LOOP_THRESHOLD {
            let mut s = PersistentConfigStore::new();
            let o =
                block_on_ready(s.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
                    .unwrap();
            assert_eq!(o.generation, 2);
        }

        // Boot 4 recovers to v1 and schedules Slot B for reclaim. Inject transient write error
        // right after erasing Slot B (before writing BOOT_ENTRY_HEALTHY).
        let mut s4 = PersistentConfigStore::new();
        let o4 = block_on_ready(s4.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
            .unwrap();
        assert_eq!(o4.recovery, BootRecovery::RolledBackToPrevious);
        assert_eq!(s4.failed_sectors(), FailedSectors::SLOT_B);
        assert!(!s4.is_boot_healthy());

        flash.writes = 0;
        flash.fail_write_after = Some(0); // erase succeeds, BOOT_ENTRY_HEALTHY write fails
        assert!(matches!(
            block_on_ready(s4.mark_boot_healthy_async(&mut flash)),
            Err(StorageError::Flash(_))
        ));
        assert_eq!(s4.failed_sectors(), FailedSectors::NONE);
        assert!(!s4.is_boot_healthy());
        flash.fail_write_after = None;

        // Slot B is already erased; same-boot retry marks healthy without re-erasing.
        assert_eq!(
            &flash.inner.data
                [SECTOR_SLOT_B as usize * SECTOR_SIZE..SECTOR_SLOT_B as usize * SECTOR_SIZE + 4],
            &[0xFF; 4]
        );
        block_on_ready(s4.mark_boot_healthy_async(&mut flash)).unwrap();
        assert!(s4.is_boot_healthy());

        let mut s5 = PersistentConfigStore::new();
        let o5 = block_on_ready(s5.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
            .unwrap();
        assert_eq!(o5.recovery, BootRecovery::None);
        assert_eq!(o5.generation, 1);
        assert_eq!(&buf[..o5.len], &cfg_v1[..v1_len]);
    }

    #[test]
    fn power_loss_reboot_between_reclaim_erase_and_healthy_mark_never_resurrects_bad_slot() {
        let mut flash = AsyncMemFlash::new();
        let (def_cfg, def_len) = make_config(1, 0);
        let (cfg_v1, v1_len) = make_config(2, 0);
        let (cfg_v2, v2_len) = make_config(3, 0);
        let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];

        let mut store = PersistentConfigStore::new();
        block_on_ready(store.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
            .unwrap();
        block_on_ready(store.commit_async(&mut flash, &cfg_v1[..v1_len])).unwrap();
        let mut store = PersistentConfigStore::new();
        block_on_ready(store.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
            .unwrap();
        block_on_ready(store.mark_boot_healthy_async(&mut flash)).unwrap();
        block_on_ready(store.commit_async(&mut flash, &cfg_v2[..v2_len])).unwrap();

        for _ in 0..BOOT_LOOP_THRESHOLD {
            let mut s = PersistentConfigStore::new();
            block_on_ready(s.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
                .unwrap();
        }

        // Boot 4 erases crashing Slot B, then loses power before writing BOOT_ENTRY_HEALTHY.
        let mut s4 = PersistentConfigStore::new();
        block_on_ready(s4.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf)).unwrap();
        flash.writes = 0;
        flash.fail_write_after = Some(0);
        assert!(block_on_ready(s4.mark_boot_healthy_async(&mut flash)).is_err());
        flash.fail_write_after = None;

        // Actual reboot (Boot 5): Slot B is already gone and streak == 4 >= 3, so Boot 5
        // falls back safely to defaults (never resurrecting crashing v2) and stabilizes.
        let mut s5 = PersistentConfigStore::new();
        let o5 = block_on_ready(s5.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
            .unwrap();
        assert_eq!(o5.recovery, BootRecovery::FellBackToDefaults);
        assert_eq!(o5.generation, 0);
        assert_eq!(&buf[..o5.len], &def_cfg[..def_len]);
        block_on_ready(s5.mark_boot_healthy_async(&mut flash)).unwrap();

        // Boot 6 stays cleanly on defaults with zero crash streak.
        let mut s6 = PersistentConfigStore::new();
        let o6 = block_on_ready(s6.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
            .unwrap();
        assert_eq!(o6.recovery, BootRecovery::DefaultInitial);
        assert_eq!(o6.unconfirmed_boots, 0);
        assert_eq!(&buf[..o6.len], &def_cfg[..def_len]);
    }

    #[test]
    fn commit_over_failed_slot_clears_failed_sectors_so_healthy_mark_keeps_new_config() {
        let mut flash = AsyncMemFlash::new();
        let (def_cfg, def_len) = make_config(1, 0);
        let (cfg_v1, v1_len) = make_config(2, 0);
        let (cfg_v2, v2_len) = make_config(3, 0);
        let (cfg_v3, v3_len) = make_config(4, 0);
        let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];

        let mut store = PersistentConfigStore::new();
        block_on_ready(store.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
            .unwrap();
        block_on_ready(store.commit_async(&mut flash, &cfg_v1[..v1_len])).unwrap();
        let mut store = PersistentConfigStore::new();
        block_on_ready(store.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
            .unwrap();
        block_on_ready(store.mark_boot_healthy_async(&mut flash)).unwrap();
        block_on_ready(store.commit_async(&mut flash, &cfg_v2[..v2_len])).unwrap();

        for _ in 0..BOOT_LOOP_THRESHOLD {
            let mut s = PersistentConfigStore::new();
            block_on_ready(s.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
                .unwrap();
        }

        // Boot 4 rolls back to v1 (Slot A), marking Slot B as failed.
        let mut s4 = PersistentConfigStore::new();
        let o4 = block_on_ready(s4.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
            .unwrap();
        assert_eq!(o4.recovery, BootRecovery::RolledBackToPrevious);
        assert_eq!(s4.failed_sectors(), FailedSectors::SLOT_B);

        // Before mark_boot_healthy runs, Slot A is not yet confirmed healthy so commit is Busy.
        assert_eq!(
            block_on_ready(s4.commit_async(&mut flash, &cfg_v3[..v3_len])),
            Err(StorageError::Busy)
        );
        assert_eq!(s4.failed_sectors(), FailedSectors::SLOT_B);

        // Healthy mark reclaims crashing Slot B and confirms v1 in Slot A.
        block_on_ready(s4.mark_boot_healthy_async(&mut flash)).unwrap();
        assert!(s4.is_boot_healthy());
        assert_eq!(s4.failed_sectors(), FailedSectors::NONE);

        // Now a new config v3 commits cleanly into inactive Slot B while keeping v1 in Slot A.
        let gen3 = block_on_ready(s4.commit_async(&mut flash, &cfg_v3[..v3_len])).unwrap();
        assert_eq!(gen3, 2);
        assert_eq!(s4.failed_sectors(), FailedSectors::NONE);

        let mut s5 = PersistentConfigStore::new();
        let o5 = block_on_ready(s5.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
            .unwrap();
        assert_eq!(o5.recovery, BootRecovery::None);
        assert_eq!(o5.generation, 2);
        assert_eq!(&buf[..o5.len], &cfg_v3[..v3_len]);
    }

    #[test]
    fn fell_back_to_defaults_reclaims_lone_crashing_slot_b() {
        let mut flash = MockFlash::new();
        let (def_cfg, def_len) = make_config(1, 0);
        let (cfg_v1, v1_len) = make_config(2, 0);
        let (cfg_v2, v2_len) = make_config(3, 0);
        let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];

        // Put v1 in Slot A, v2 in Slot B, then erase Slot A so Slot B is the lone slot.
        let mut store = PersistentConfigStore::new();
        store
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        store.commit(&mut flash, &cfg_v1[..v1_len]).unwrap();
        let mut store = PersistentConfigStore::new();
        store
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        store.mark_boot_healthy(&mut flash).unwrap();
        store.commit(&mut flash, &cfg_v2[..v2_len]).unwrap();
        flash.erase_sector(SECTOR_SLOT_A).unwrap();

        for _ in 0..BOOT_LOOP_THRESHOLD {
            let mut s = PersistentConfigStore::new();
            let o = s
                .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
                .unwrap();
            assert_eq!(o.generation, 2);
        }

        // Boot 4 falls back to defaults and marks lone Slot B as failed_sector.
        let mut s4 = PersistentConfigStore::new();
        let o4 = s4
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        assert_eq!(o4.recovery, BootRecovery::FellBackToDefaults);
        assert_eq!(s4.failed_sectors(), FailedSectors::SLOT_B);
        assert_eq!(&buf[..o4.len], &def_cfg[..def_len]);

        // Healthy milestone erases Slot B and clears boot log.
        s4.mark_boot_healthy(&mut flash).unwrap();
        assert!(s4.is_boot_healthy());

        // Boot 5 stays cleanly on defaults without loading crashing Slot B.
        let mut s5 = PersistentConfigStore::new();
        let o5 = s5
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        assert_eq!(o5.recovery, BootRecovery::DefaultInitial);
        assert_eq!(o5.generation, 0);
        assert_eq!(&buf[..o5.len], &def_cfg[..def_len]);
    }

    #[test]
    fn both_slots_crashing_falls_back_to_defaults_and_reclaims_both_slots() {
        let mut flash = MockFlash::new();
        let (def_cfg, def_len) = make_config(1, 0);
        let (cfg_v1, v1_len) = make_config(2, 0);
        let (cfg_v2, v2_len) = make_config(3, 0);
        let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];

        // Commit v1 (Slot A, gen=1) and v2 (Slot B, gen=2).
        let mut store = PersistentConfigStore::new();
        store
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        store.commit(&mut flash, &cfg_v1[..v1_len]).unwrap();
        let mut store = PersistentConfigStore::new();
        store
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        store.mark_boot_healthy(&mut flash).unwrap();
        store.commit(&mut flash, &cfg_v2[..v2_len]).unwrap();

        // Boots 1..=3: crashing v2 (Slot B).
        for _ in 0..BOOT_LOOP_THRESHOLD {
            let mut s = PersistentConfigStore::new();
            let o = s
                .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
                .unwrap();
            assert_eq!(o.recovery, BootRecovery::None);
            assert_eq!(o.generation, 2);
        }

        // Boots 4..=6: rolled back to v1 (Slot A), which ALSO crashes before mark_boot_healthy.
        for _ in 0..BOOT_LOOP_THRESHOLD {
            let mut s = PersistentConfigStore::new();
            let o = s
                .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
                .unwrap();
            assert_eq!(o.recovery, BootRecovery::RolledBackToPrevious);
            assert_eq!(o.generation, 1);
            assert_eq!(s.failed_sectors(), FailedSectors::SLOT_B);
        }

        // Boot 7 (streak == 6): falls back past both slots to defaults and schedules BOTH for reclaim.
        let mut s7 = PersistentConfigStore::new();
        let o7 = s7
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        assert_eq!(o7.recovery, BootRecovery::FellBackToDefaults);
        assert_eq!(o7.generation, 0);
        assert_eq!(s7.failed_sectors(), FailedSectors::BOTH);
        assert_eq!(&buf[..o7.len], &def_cfg[..def_len]);

        // Healthy milestone erases BOTH Slot A and Slot B and clears the boot log.
        s7.mark_boot_healthy(&mut flash).unwrap();
        assert!(s7.is_boot_healthy());

        // Boot 8 stays cleanly on defaults with zero crash streak.
        let mut s8 = PersistentConfigStore::new();
        let o8 = s8
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        assert_eq!(o8.recovery, BootRecovery::DefaultInitial);
        assert_eq!(o8.unconfirmed_boots, 0);
        assert_eq!(o8.generation, 0);
        assert_eq!(&buf[..o8.len], &def_cfg[..def_len]);
    }

    #[test]
    fn unconfirmed_second_generation_protects_rollback_slot_async_and_sync() {
        let (def_cfg, def_len) = make_config(1, 0);
        let (cfg_a, a_len) = make_config(2, 0);
        let (cfg_b, b_len) = make_config(3, 0);
        let (cfg_c, c_len) = make_config(4, 0);
        let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];

        // --- Async path (matches docs/OD-97-rollback-probe.rs.txt) ---
        let mut flash = AsyncMemFlash::new();
        // 1. Default -> commit A -> reboot into A -> mark A healthy.
        let mut s = PersistentConfigStore::new();
        block_on_ready(s.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf)).unwrap();
        assert_eq!(
            block_on_ready(s.commit_async(&mut flash, &cfg_a[..a_len])),
            Ok(1)
        );
        // Same-boot second commit before rebooting into A is refused.
        assert_eq!(
            block_on_ready(s.commit_async(&mut flash, &cfg_b[..b_len])),
            Err(StorageError::Busy)
        );

        let mut s = PersistentConfigStore::new();
        let a = block_on_ready(s.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
            .unwrap();
        assert_eq!(a.generation, 1);
        block_on_ready(s.mark_boot_healthy_async(&mut flash)).unwrap();
        // 2. Commit B into Slot B -> reboot into B -> leave B unconfirmed.
        assert_eq!(
            block_on_ready(s.commit_async(&mut flash, &cfg_b[..b_len])),
            Ok(2)
        );
        let slot_a_snapshot = flash.inner.data[..SECTOR_SIZE].to_vec();

        let mut s = PersistentConfigStore::new();
        let b = block_on_ready(s.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
            .unwrap();
        assert_eq!(b.generation, 2);
        assert!(!s.is_boot_healthy());
        assert!(!s.can_commit());

        // 3. Attempt C with injected write failure: MUST return Busy BEFORE erasing Slot A.
        flash.fail_write_after = Some(flash.writes);
        assert_eq!(
            block_on_ready(s.commit_async(&mut flash, &cfg_c[..c_len])),
            Err(StorageError::Busy)
        );
        flash.fail_write_after = None;
        assert_eq!(&flash.inner.data[..SECTOR_SIZE], &slot_a_snapshot[..]);

        // 4. After B is confirmed healthy, committing C succeeds (and payload/header write
        // failures leave B valid and intact on reboot).
        block_on_ready(s.mark_boot_healthy_async(&mut flash)).unwrap();
        assert!(s.can_commit());
        flash.writes = 0;
        flash.fail_write_after = Some(1);
        assert!(matches!(
            block_on_ready(s.commit_async(&mut flash, &cfg_c[..c_len])),
            Err(StorageError::Flash(_))
        ));
        flash.fail_write_after = None;
        let mut s_retry = PersistentConfigStore::new();
        let o_b =
            block_on_ready(s_retry.boot_and_load_async(&mut flash, &def_cfg[..def_len], &mut buf))
                .unwrap();
        assert_eq!(o_b.generation, 2);
        assert_eq!(&buf[..o_b.len], &cfg_b[..b_len]);
        block_on_ready(s_retry.mark_boot_healthy_async(&mut flash)).unwrap();
        assert_eq!(
            block_on_ready(s_retry.commit_async(&mut flash, &cfg_c[..c_len])),
            Ok(3)
        );

        // --- Sync path ---
        let mut sync_flash = MockFlash::new();
        let mut ss = PersistentConfigStore::new();
        ss.boot_and_load(&mut sync_flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        assert_eq!(ss.commit(&mut sync_flash, &cfg_a[..a_len]), Ok(1));
        assert_eq!(
            ss.commit(&mut sync_flash, &cfg_b[..b_len]),
            Err(StorageError::Busy)
        );

        let mut ss = PersistentConfigStore::new();
        assert_eq!(
            ss.boot_and_load(&mut sync_flash, &def_cfg[..def_len], &mut buf)
                .unwrap()
                .generation,
            1
        );
        ss.mark_boot_healthy(&mut sync_flash).unwrap();
        assert_eq!(ss.commit(&mut sync_flash, &cfg_b[..b_len]), Ok(2));
        let sync_slot_a = sync_flash.data[..SECTOR_SIZE].to_vec();

        let mut ss = PersistentConfigStore::new();
        assert_eq!(
            ss.boot_and_load(&mut sync_flash, &def_cfg[..def_len], &mut buf)
                .unwrap()
                .generation,
            2
        );
        assert!(!ss.is_boot_healthy());
        assert_eq!(
            ss.commit(&mut sync_flash, &cfg_c[..c_len]),
            Err(StorageError::Busy)
        );
        assert_eq!(&sync_flash.data[..SECTOR_SIZE], &sync_slot_a[..]);
        ss.mark_boot_healthy(&mut sync_flash).unwrap();
        assert_eq!(ss.commit(&mut sync_flash, &cfg_c[..c_len]), Ok(3));
    }

    #[test]
    fn generation_u32_max_fails_closed_and_equal_generations_fall_back_to_defaults() {
        let mut flash = MockFlash::new();
        let (def_cfg, def_len) = make_config(1, 0);
        let (cfg_next, next_len) = make_config(2, 0);

        // Seed Slot A at u32::MAX directly.
        let payload_crc = config_crc(&def_cfg[..def_len]).unwrap();
        let header = encode_slot_header(u32::MAX, def_len as u16, payload_crc);
        flash
            .write(SLOT_HEADER_LEN as u32, &def_cfg[..def_len])
            .unwrap();
        flash.write(0, &header).unwrap();

        let mut store = PersistentConfigStore::new();
        let mut buf = [0u8; 256];
        let outcome = store
            .boot_and_load(&mut flash, &def_cfg[..def_len], &mut buf)
            .unwrap();
        assert_eq!(outcome.generation, u32::MAX);
        assert_eq!(outcome.recovery, BootRecovery::None);
        store.mark_boot_healthy(&mut flash).unwrap();

        // Committing past u32::MAX must fail closed with GenerationExhausted without touching flash.
        let flash_before = flash.data;
        assert_eq!(
            store.commit(&mut flash, &cfg_next[..next_len]),
            Err(StorageError::GenerationExhausted)
        );
        assert_eq!(flash.data, flash_before);

        // Equal non-zero generations in Slot A and Slot B must deterministically fall back to
        // defaults and mark both sectors failed.
        let equal_choice = choose_boot_slot(
            Some(SlotMeta {
                generation: 42,
                payload_len: def_len,
                payload_crc,
            }),
            Some(SlotMeta {
                generation: 42,
                payload_len: def_len,
                payload_crc,
            }),
            0,
        );
        assert_eq!(equal_choice.chosen_slot, None);
        assert_eq!(equal_choice.chosen_meta, None);
        assert_eq!(equal_choice.recovery, BootRecovery::FellBackToDefaults);
        assert_eq!(equal_choice.failed_sectors, FailedSectors::BOTH);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Prove that [`WordProgram::first`] always produces 4-byte-aligned addresses and lengths,
    /// pads all non-target bytes with `0xFF` (erased NOR bits), preserves exact payload bytes,
    /// and makes strict forward progress on any non-empty slice.
    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_word_program_alignment_padding_and_progress() {
        let address: u32 = kani::any();
        kani::assume(address <= u32::MAX - 16);
        let raw: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        let data = &raw[..len];
        let mut scratch = [0u8; 4];

        let res = WordProgram::first(address, data, &mut scratch);
        if len == 0 {
            assert!(res.is_none());
            return;
        }
        let prog = res.expect("non-empty write must yield a word program");
        assert_eq!(prog.address % 4, 0);
        assert!(prog.address <= address);
        assert_eq!(prog.bytes.len() % 4, 0);
        assert!(prog.bytes.len() >= 4);
        assert!(prog.consumed >= 1 && prog.consumed <= len);

        let lead = (address - prog.address) as usize;
        assert!(lead < 4);
        assert!(lead + prog.consumed <= prog.bytes.len());

        for i in 0..prog.bytes.len() {
            if i < lead || i >= lead + prog.consumed {
                assert_eq!(prog.bytes[i], 0xFF);
            } else {
                assert_eq!(prog.bytes[i], data[i - lead]);
            }
        }
    }

    /// Prove that [`choose_boot_slot`] selects the highest-generation valid slot below
    /// [`BOOT_LOOP_THRESHOLD`], rolls back to the older valid slot (or defaults) between
    /// [`BOOT_LOOP_THRESHOLD`] and [`BOOT_LOOP_DEFAULTS_THRESHOLD`], and always falls back
    /// to defaults (scheduling every present slot for reclaim) at or above
    /// [`BOOT_LOOP_DEFAULTS_THRESHOLD`].
    #[kani::proof]
    fn prove_choose_boot_slot_recovery_and_rollback_invariants() {
        let a_valid: bool = kani::any();
        let b_valid: bool = kani::any();
        let gen_a: u32 = kani::any();
        let gen_b: u32 = kani::any();
        let len_a: usize = kani::any();
        let len_b: usize = kani::any();
        kani::assume(gen_a > 0 && gen_b > 0);
        kani::assume(len_a > 0 && len_a <= MAX_PERSISTED_CONFIG_LEN);
        kani::assume(len_b > 0 && len_b <= MAX_PERSISTED_CONFIG_LEN);

        let slot_a = a_valid.then_some(SlotMeta {
            generation: gen_a,
            payload_len: len_a,
            payload_crc: 0x1234,
        });
        let slot_b = b_valid.then_some(SlotMeta {
            generation: gen_b,
            payload_len: len_b,
            payload_crc: 0x5678,
        });
        let unconfirmed_boots: u16 = kani::any();

        let choice = choose_boot_slot(slot_a, slot_b, unconfirmed_boots);
        let (slot, meta, recovery, failed_sectors) = (
            choice.chosen_slot,
            choice.chosen_meta,
            choice.recovery,
            choice.failed_sectors,
        );

        if a_valid && b_valid && gen_a == gen_b {
            kani::cover!(true, "equal non-zero generations fail closed");
            assert_eq!(slot, None);
            assert_eq!(meta, None);
            assert_eq!(recovery, BootRecovery::FellBackToDefaults);
            assert_eq!(failed_sectors, FailedSectors::BOTH);
        } else if unconfirmed_boots >= BOOT_LOOP_DEFAULTS_THRESHOLD {
            assert_eq!(slot, None);
            assert_eq!(meta, None);
            assert_eq!(recovery, BootRecovery::FellBackToDefaults);
            assert_eq!(failed_sectors.contains(SECTOR_SLOT_A), a_valid);
            assert_eq!(failed_sectors.contains(SECTOR_SLOT_B), b_valid);
        } else if unconfirmed_boots >= BOOT_LOOP_THRESHOLD {
            if a_valid && b_valid {
                assert_eq!(recovery, BootRecovery::RolledBackToPrevious);
                let chosen = meta.expect("rollback with two valid slots must yield a slot");
                if gen_a > gen_b {
                    assert_eq!(slot, Some(SECTOR_SLOT_B as u8));
                    assert_eq!(chosen.generation, gen_b);
                    assert_eq!(failed_sectors, FailedSectors::SLOT_A);
                } else {
                    assert_eq!(slot, Some(SECTOR_SLOT_A as u8));
                    assert_eq!(chosen.generation, gen_a);
                    assert_eq!(failed_sectors, FailedSectors::SLOT_B);
                }
            } else {
                assert_eq!(slot, None);
                assert_eq!(meta, None);
                assert_eq!(recovery, BootRecovery::FellBackToDefaults);
                assert_eq!(failed_sectors.contains(SECTOR_SLOT_A), a_valid);
                assert_eq!(failed_sectors.contains(SECTOR_SLOT_B), b_valid);
            }
        } else {
            assert_eq!(failed_sectors, FailedSectors::NONE);
            match (a_valid, b_valid) {
                (true, true) => {
                    assert_eq!(recovery, BootRecovery::None);
                    let chosen = meta.unwrap();
                    if gen_a > gen_b {
                        assert_eq!(slot, Some(SECTOR_SLOT_A as u8));
                        assert_eq!(chosen.generation, gen_a);
                    } else {
                        assert_eq!(slot, Some(SECTOR_SLOT_B as u8));
                        assert_eq!(chosen.generation, gen_b);
                    }
                }
                (true, false) => {
                    assert_eq!(slot, Some(SECTOR_SLOT_A as u8));
                    assert_eq!(meta.unwrap().generation, gen_a);
                    assert_eq!(recovery, BootRecovery::None);
                }
                (false, true) => {
                    assert_eq!(slot, Some(SECTOR_SLOT_B as u8));
                    assert_eq!(meta.unwrap().generation, gen_b);
                    assert_eq!(recovery, BootRecovery::None);
                }
                (false, false) => {
                    assert_eq!(slot, None);
                    assert_eq!(meta, None);
                    assert_eq!(recovery, BootRecovery::DefaultInitial);
                }
            }
        }
    }

    /// Prove that boot-log sector rollover (`rollover_carried_streak`) is observationally
    /// equivalent to an unbounded `u16` boot counter for every slot state and crash streak.
    #[kani::proof]
    fn prove_rollover_preserves_boot_slot_choice() {
        let a_valid: bool = kani::any();
        let b_valid: bool = kani::any();
        let gen_a: u32 = kani::any();
        let gen_b: u32 = kani::any();
        kani::assume(gen_a > 0 && gen_b > 0);
        let slot_a = a_valid.then_some(SlotMeta {
            generation: gen_a,
            payload_len: 16,
            payload_crc: 0x1111,
        });
        let slot_b = b_valid.then_some(SlotMeta {
            generation: gen_b,
            payload_len: 16,
            payload_crc: 0x2222,
        });
        let streak: u16 = kani::any();
        let carried = rollover_carried_streak(streak);
        assert!(carried <= BOOT_LOOP_DEFAULTS_THRESHOLD);
        assert_eq!(
            choose_boot_slot(slot_a, slot_b, carried),
            choose_boot_slot(slot_a, slot_b, streak)
        );
    }

    /// Closed-loop inductive proof that NO boot loop can occur for any initial slot state,
    /// arbitrary crash streak, arbitrary crashing-slot subset, arbitrary completed boot-log
    /// rollover timing, or mid-reclaim power loss—assuming firmware defaults are healthy and
    /// power is not pulled mid-erase of the boot-log sector itself (once every 1023 boots):
    ///
    /// 1. **Bounded termination:** From any `(slot_a, slot_b, streak)`, the device reaches a
    ///    healthy boot in at most `BOOT_LOOP_DEFAULTS_THRESHOLD + 1` (7) boots.
    /// 2. **Post-recovery stability (no recurrence):** Once `mark_boot_healthy` erases
    ///    `choice.failed_sectors` and clears the boot log (`streak = 0`), the next reboot
    ///    deterministically selects the same non-crashing config with `failed_sectors = NONE`
    ///    (inductive fixed point: never re-enters a crash loop on any subsequent reboot).
    /// 3. **Mid-reclaim power-loss safety:** If power fails after erasing any subset of
    ///    `failed_sectors` (before `BOOT_ENTRY_HEALTHY` is written), the resulting state also
    ///    terminates in at most `BOOT_LOOP_DEFAULTS_THRESHOLD + 1` boots and reaches the
    ///    non-crashing fixed point.
    #[kani::proof]
    #[kani::unwind(9)]
    fn prove_boot_loop_terminates_and_never_recurs() {
        const MAX_BOOTS: usize = (BOOT_LOOP_DEFAULTS_THRESHOLD as usize) + 1;

        let a_valid: bool = kani::any();
        let b_valid: bool = kani::any();
        let gen_a: u32 = kani::any();
        let gen_b: u32 = kani::any();
        kani::assume(gen_a > 0 && gen_b > 0);
        let slot_a_crashes: bool = kani::any();
        let slot_b_crashes: bool = kani::any();

        let mut slot_a = a_valid.then_some(SlotMeta {
            generation: gen_a,
            payload_len: 32,
            payload_crc: 0xAAAA,
        });
        let mut slot_b = b_valid.then_some(SlotMeta {
            generation: gen_b,
            payload_len: 32,
            payload_crc: 0xBBBB,
        });
        let mut streak: u16 = kani::any();

        let crashes = |chosen_slot: Option<u8>| -> bool {
            match chosen_slot {
                Some(0) => slot_a_crashes,
                Some(1) => slot_b_crashes,
                _ => false, // firmware defaults are healthy
            }
        };

        // Run up to MAX_BOOTS with arbitrary boot-log rollover timing on each boot.
        let mut healthy_choice = None;
        for _ in 0..MAX_BOOTS {
            let observed_streak = if kani::any::<bool>() {
                rollover_carried_streak(streak)
            } else {
                streak
            };
            let choice = choose_boot_slot(slot_a, slot_b, observed_streak);
            // Boot attempt written as unconfirmed (0xFE) before running config.
            streak = observed_streak.saturating_add(1);

            if !crashes(choice.chosen_slot) {
                healthy_choice = Some(choice);
                break;
            }
        }

        // Theorem 1: bounded termination in <= 7 boots from EVERY reachable state.
        let choice = healthy_choice.expect("boot sequence must reach a healthy boot in <= 7 boots");

        // Branch symbolically between normal healthy completion and a mid-reclaim power loss
        // (some subset of failed_sectors erased before BOOT_ENTRY_HEALTHY is written).
        let mid_reclaim_power_loss: bool = kani::any();
        if mid_reclaim_power_loss {
            let erase_a_before_loss: bool = kani::any();
            let erase_b_before_loss: bool = kani::any();
            if choice.failed_sectors.contains(SECTOR_SLOT_A) && erase_a_before_loss {
                slot_a = None;
            }
            if choice.failed_sectors.contains(SECTOR_SLOT_B) && erase_b_before_loss {
                slot_b = None;
            }
            // Reboot after interrupted mark_boot_healthy must STILL terminate in <= MAX_BOOTS.
            let mut post_loss_healthy = None;
            for _ in 0..MAX_BOOTS {
                let observed_streak = if kani::any::<bool>() {
                    rollover_carried_streak(streak)
                } else {
                    streak
                };
                let c = choose_boot_slot(slot_a, slot_b, observed_streak);
                streak = observed_streak.saturating_add(1);
                if !crashes(c.chosen_slot) {
                    post_loss_healthy = Some(c);
                    break;
                }
            }
            let c = post_loss_healthy
                .expect("recovery after mid-reclaim power loss must still terminate in <= 7 boots");
            if c.failed_sectors.contains(SECTOR_SLOT_A) {
                slot_a = None;
            }
            if c.failed_sectors.contains(SECTOR_SLOT_B) {
                slot_b = None;
            }
            streak = 0;

            // Theorem 2 (after power-loss recovery): inductive fixed point on next reboot.
            let next = choose_boot_slot(slot_a, slot_b, streak);
            assert!(!crashes(next.chosen_slot));
            assert_eq!(next.chosen_slot, c.chosen_slot);
            assert_eq!(next.failed_sectors, FailedSectors::NONE);
        } else {
            // Normal mark_boot_healthy: erase failed_sectors, then clear boot log (streak = 0).
            if choice.failed_sectors.contains(SECTOR_SLOT_A) {
                slot_a = None;
            }
            if choice.failed_sectors.contains(SECTOR_SLOT_B) {
                slot_b = None;
            }
            streak = 0;

            // Theorem 2 (post-recovery stability): next reboot at streak = 0 deterministically
            // chooses the exact same non-crashing config with no failed sectors left behind.
            // Because flash slots and streak (= 0 after healthy) are unchanged, this is an
            // inductive fixed point for all subsequent reboots.
            let next = choose_boot_slot(slot_a, slot_b, streak);
            assert!(!crashes(next.chosen_slot));
            assert_eq!(next.chosen_slot, choice.chosen_slot);
            assert_eq!(next.failed_sectors, FailedSectors::NONE);
        }

        // Reachability checks ensuring all key recovery branches are actually covered.
        kani::cover!(a_valid && b_valid && slot_a_crashes && slot_b_crashes);
        kani::cover!(a_valid && b_valid && slot_b_crashes && !slot_a_crashes && gen_b > gen_a);
        kani::cover!(a_valid && !b_valid && slot_a_crashes);
        kani::cover!(!a_valid && b_valid && slot_b_crashes);
        kani::cover!(mid_reclaim_power_loss);
    }

    /// Prove that `scan_boot_log_slice` accurately computes `first_erased` and trailing
    /// unconfirmed `streak`, and that appending `BOOT_ENTRY_UNCONFIRMED` increments `streak`
    /// by 1 while overwriting it with `BOOT_ENTRY_HEALTHY` resets `streak` to 0.
    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_scan_boot_log_transitions_match_streak_model() {
        const WORDS: usize = 6;
        const LOG_LEN: usize = BOOT_LOG_FIRST_ENTRY + WORDS * BOOT_ENTRY_STRIDE;
        let mut log = [BOOT_ENTRY_ERASED; LOG_LEN];

        let formatted: bool = kani::any();
        if !formatted {
            let bad_magic: [u8; 4] = kani::any();
            kani::assume(bad_magic != BOOT_LOG_MAGIC);
            log[..4].copy_from_slice(&bad_magic);
            assert!(matches!(
                scan_boot_log_slice(&log),
                BootLogScan::Unformatted
            ));
            return;
        }

        log[..4].copy_from_slice(&BOOT_LOG_MAGIC);
        let used: usize = kani::any();
        kani::assume(used <= WORDS);
        let mut expected_streak = 0u16;
        for i in 0..used {
            let is_unconfirmed: bool = kani::any();
            let state = if is_unconfirmed {
                expected_streak += 1;
                BOOT_ENTRY_UNCONFIRMED
            } else {
                expected_streak = 0;
                BOOT_ENTRY_HEALTHY
            };
            let off = BOOT_LOG_FIRST_ENTRY + i * BOOT_ENTRY_STRIDE;
            log[off..off + BOOT_ENTRY_STRIDE].copy_from_slice(&boot_entry_word(state));
        }

        let BootLogScan::Entries {
            first_erased,
            streak,
        } = scan_boot_log_slice(&log)
        else {
            panic!("formatted boot log must scan as Entries");
        };
        assert_eq!(
            first_erased,
            BOOT_LOG_FIRST_ENTRY + used * BOOT_ENTRY_STRIDE
        );
        assert_eq!(streak, expected_streak);

        if used < WORDS {
            log[first_erased..first_erased + BOOT_ENTRY_STRIDE]
                .copy_from_slice(&boot_entry_word(BOOT_ENTRY_UNCONFIRMED));
            let BootLogScan::Entries {
                first_erased: next_erased,
                streak: next_streak,
            } = scan_boot_log_slice(&log)
            else {
                panic!("appended boot log must scan as Entries");
            };
            assert_eq!(next_erased, first_erased + BOOT_ENTRY_STRIDE);
            assert_eq!(next_streak, expected_streak + 1);

            log[first_erased..first_erased + BOOT_ENTRY_STRIDE]
                .copy_from_slice(&boot_entry_word(BOOT_ENTRY_HEALTHY));
            let BootLogScan::Entries {
                first_erased: healthy_erased,
                streak: healthy_streak,
            } = scan_boot_log_slice(&log)
            else {
                panic!("healthy boot log must scan as Entries");
            };
            assert_eq!(healthy_erased, next_erased);
            assert_eq!(healthy_streak, 0);
        }
        kani::cover!(used == 0);
        kani::cover!(used == WORDS);
        kani::cover!(expected_streak >= BOOT_LOOP_THRESHOLD);
    }

    /// Prove that [`encode_slot_header`] / [`decode_slot_header`] round-trips every valid
    /// `(generation, payload_len, payload_crc)`, rejects ANY single-bit flip across all 16
    /// header bytes, and rejects invalid metadata (`generation == 0`, `payload_len == 0`,
    /// `payload_len > MAX_PERSISTED_CONFIG_LEN`) even with valid magic and CRC.
    #[kani::proof]
    fn prove_slot_header_encode_preserves_fields_and_detects_bitflip() {
        let generation: u32 = kani::any();
        let payload_len: u16 = kani::any();
        let payload_crc: u16 = kani::any();
        let header = encode_slot_header(generation, payload_len, payload_crc);
        let is_valid = generation > 0
            && payload_len > 0
            && usize::from(payload_len) <= MAX_PERSISTED_CONFIG_LEN;
        if !is_valid {
            assert!(decode_slot_header(&header).is_none());
            kani::cover!(generation == 0);
            kani::cover!(payload_len == 0);
            kani::cover!(usize::from(payload_len) > MAX_PERSISTED_CONFIG_LEN);
            return;
        }

        let decoded = decode_slot_header(&header).expect("valid encoded header must decode");
        assert_eq!(decoded.generation, generation);
        assert_eq!(decoded.payload_len, usize::from(payload_len));
        assert_eq!(decoded.payload_crc, payload_crc);

        // Any single-bit flip anywhere in the 16-byte header must be rejected.
        let flip_byte: usize = kani::any();
        let flip_bit: u8 = kani::any();
        kani::assume(flip_byte < SLOT_HEADER_LEN && flip_bit < 8);
        let mut corrupted = header;
        corrupted[flip_byte] ^= 1u8 << flip_bit;
        assert!(decode_slot_header(&corrupted).is_none());
    }
}
