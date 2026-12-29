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

pub use miser::storage::{SectorIdx, SlotGeneration};

/// Next word-aligned transfer within a previously bounds-checked NOR write.
/// A partial word is padded with erased bits so programming it cannot
/// clear neighboring bytes. The aligned middle borrows the original data.
/// Linear obligation token for an in-flight config flash write transaction.
///
/// Must be explicitly retired via [`Self::commit`] or [`Self::abort`]. In test,
/// debug, and Kani builds, dropping an unretired transaction panics (`0 B` release overhead).
///
/// ```compile_fail
/// use od_device::storage::{ConfigWriteTx, SectorIdx, SlotGeneration};
/// let tx = ConfigWriteTx::begin(SectorIdx::SECTOR_A, SlotGeneration::new(1).unwrap());
/// // ERROR: ConfigWriteTx is #[must_use] and cannot be cloned/copied
/// let _copy = tx.clone();
/// ```
///
/// ```compile_fail
/// use od_device::storage::{ConfigWriteTx, SectorIdx, SlotGeneration};
/// let tx = ConfigWriteTx::begin(SectorIdx::SECTOR_A, SlotGeneration::new(1).unwrap());
/// tx.commit();
/// tx.abort();
/// ```
///
/// ```
/// use od_device::storage::{ConfigWriteTx, SectorIdx, SlotGeneration};
/// let tx = ConfigWriteTx::begin(SectorIdx::SECTOR_A, SlotGeneration::new(1).unwrap());
/// tx.commit();
/// ```
#[must_use = "ConfigWriteTx must be explicitly retired via commit() or abort()"]
pub struct ConfigWriteTx {
    _priv: (),
    #[cfg(any(test, debug_assertions, kani))]
    disarmed: bool,
}

impl ConfigWriteTx {
    /// Begin a config flash write transaction for `target_slot` at `generation`.
    pub const fn begin(_target_slot: SectorIdx, _generation: SlotGeneration) -> Self {
        Self {
            _priv: (),
            #[cfg(any(test, debug_assertions, kani))]
            disarmed: false,
        }
    }

    /// Explicitly retire the transaction after header write succeeds.
    pub fn commit(mut self) {
        let _ = &mut self;
        #[cfg(any(test, debug_assertions, kani))]
        {
            self.disarmed = true;
        }
    }

    /// Explicitly abort the transaction on erase/write failure.
    pub fn abort(mut self) {
        let _ = &mut self;
        #[cfg(any(test, debug_assertions, kani))]
        {
            self.disarmed = true;
        }
    }
}

#[cfg(any(test, debug_assertions, kani))]
impl Drop for ConfigWriteTx {
    fn drop(&mut self) {
        assert!(
            self.disarmed,
            "ConfigWriteTx dropped without calling commit() or abort()"
        );
    }
}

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
    payload_len: u16,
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
    active_generation: u32,
    current_boot_index: Option<u16>,
    active_slot: Option<u8>,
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
        self.current_boot_index = Some(boot_index as u16);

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
        self.current_boot_index = Some(boot_index as u16);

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
            let payload_len = usize::from(meta.payload_len);
            if out.len() < payload_len {
                return Err(StorageError::BufferTooShort);
            }
            let payload_offset = u32::from(slot) * (SECTOR_SIZE as u32) + (SLOT_HEADER_LEN as u32);
            read_fn(payload_offset, &mut out[..payload_len]).map_err(StorageError::Flash)?;
            self.active_slot = Some(slot);
            self.active_generation = meta.generation;
            Ok(BootLoadOutcome {
                len: payload_len,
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
        let sector = if target_slot == 0 {
            SectorIdx::SECTOR_A
        } else {
            SectorIdx::SECTOR_B
        };
        let slot_gen = SlotGeneration::new(next_gen).ok_or(StorageError::GenerationExhausted)?;
        let tx = ConfigWriteTx::begin(sector, slot_gen);
        let sector_index = u32::from(sector.raw());
        let base = sector_index * (SECTOR_SIZE as u32);

        if let Err(e) = flash
            .erase_sector(sector_index)
            .map_err(StorageError::Flash)
        {
            tx.abort();
            return Err(e);
        }
        if let Err(e) = flash
            .write(base + (SLOT_HEADER_LEN as u32), blob)
            .map_err(StorageError::Flash)
        {
            tx.abort();
            return Err(e);
        }
        if let Err(e) = flash.write(base, &header).map_err(StorageError::Flash) {
            tx.abort();
            return Err(e);
        }

        tx.commit();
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
        let sector = if target_slot == 0 {
            SectorIdx::SECTOR_A
        } else {
            SectorIdx::SECTOR_B
        };
        let slot_gen = SlotGeneration::new(next_gen).ok_or(StorageError::GenerationExhausted)?;
        // Wrap in a cancellation-safe guard so dropping the `commit_async` future
        // mid-await cleanly aborts the transaction instead of firing the drop-bomb.
        struct AsyncTxCancelGuard(Option<ConfigWriteTx>);
        impl Drop for AsyncTxCancelGuard {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    tx.abort();
                }
            }
        }
        let mut tx_guard = AsyncTxCancelGuard(Some(ConfigWriteTx::begin(sector, slot_gen)));
        let sector_index = u32::from(sector.raw());
        let base = sector_index * (SECTOR_SIZE as u32);

        if let Err(e) = flash
            .erase_sector(sector_index)
            .await
            .map_err(StorageError::Flash)
        {
            if let Some(tx) = tx_guard.0.take() {
                tx.abort();
            }
            return Err(e);
        }
        if let Err(e) = flash
            .write(base + (SLOT_HEADER_LEN as u32), blob)
            .await
            .map_err(StorageError::Flash)
        {
            if let Some(tx) = tx_guard.0.take() {
                tx.abort();
            }
            return Err(e);
        }
        if let Err(e) = flash
            .write(base, &header)
            .await
            .map_err(StorageError::Flash)
        {
            if let Some(tx) = tx_guard.0.take() {
                tx.abort();
            }
            return Err(e);
        }

        if let Some(tx) = tx_guard.0.take() {
            tx.commit();
        }
        self.failed_sectors.clear(sector_index);
        self.active_slot = Some(target_slot);
        self.active_generation = next_gen;
        self.committed_this_boot = true;
        Ok(next_gen)
    }

    /// Erase both persisted config slots (`SECTOR_SLOT_A` and `SECTOR_SLOT_B`) so the
    /// next boot falls back cleanly to compiled-in factory defaults (`CMD_CONFIG_CLEAR`).
    ///
    /// Always invalidates the inactive generation slot first and the active generation
    /// slot last so power loss or a second-operation flash failure can never resurrect
    /// an obsolete configuration.
    ///
    /// Rejected with [`StorageError::Busy`] while the current boot is unconfirmed or a
    /// config mutation has already been committed during this boot.
    pub fn clear<F: NorFlashRegion>(
        &mut self,
        flash: &mut F,
    ) -> Result<(), StorageError<F::Error>> {
        if !self.can_commit() {
            return Err(StorageError::Busy);
        }
        for sector in self.clear_sector_order() {
            flash.erase_sector(sector).map_err(StorageError::Flash)?;
        }
        self.mark_cleared();
        Ok(())
    }

    /// Async counterpart to [`Self::clear`] for radio-timeslot flash drivers.
    pub async fn clear_async<F: AsyncNorFlashRegion>(
        &mut self,
        flash: &mut F,
    ) -> Result<(), StorageError<F::Error>> {
        if !self.can_commit() {
            return Err(StorageError::Busy);
        }
        for sector in self.clear_sector_order() {
            flash
                .erase_sector(sector)
                .await
                .map_err(StorageError::Flash)?;
        }
        self.mark_cleared();
        Ok(())
    }

    /// Slot invalidation order for [`Self::clear`], [`Self::clear_async`], and
    /// external clear drivers (`OfflineEraseFlash::clear_config`): always invalidates
    /// the inactive generation slot first and the active generation slot last so
    /// interrupted flash operations can never resurrect an obsolete configuration.
    pub const fn clear_sector_order(&self) -> [u32; 2] {
        match self.active_slot {
            Some(0) => [SECTOR_SLOT_B, SECTOR_SLOT_A],
            _ => [SECTOR_SLOT_A, SECTOR_SLOT_B],
        }
    }

    /// Marks both persisted slots as cleared after an external driver (such as
    /// `OfflineEraseFlash`) has durably invalidated both slot headers on flash.
    pub fn mark_cleared(&mut self) {
        self.failed_sectors.clear(SECTOR_SLOT_A);
        self.failed_sectors.clear(SECTOR_SLOT_B);
        self.active_slot = None;
        self.active_generation = 0;
        self.committed_this_boot = true;
    }

    /// Whether a config commit or clear has already succeeded during this boot.
    pub const fn committed_this_boot(&self) -> bool {
        self.committed_this_boot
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
    let fallback = |recovery: BootRecovery, failed_sectors: FailedSectors| BootSlotChoice {
        chosen_slot: None,
        chosen_meta: None,
        recovery,
        failed_sectors,
    };
    let select = |slot: u32,
                  meta: SlotMeta,
                  recovery: BootRecovery,
                  failed_sectors: FailedSectors| BootSlotChoice {
        chosen_slot: Some(slot as u8),
        chosen_meta: Some(meta),
        recovery,
        failed_sectors,
    };

    if let (Some(a), Some(b)) = (slot_a, slot_b) {
        if a.generation == b.generation {
            // Equal non-zero generations cannot occur under strictly monotonic commits and
            // make primary vs. rollback ambiguous; fail closed to defaults and reclaim both.
            return fallback(BootRecovery::FellBackToDefaults, FailedSectors::BOTH);
        }
    }

    if unconfirmed_boots >= BOOT_LOOP_DEFAULTS_THRESHOLD {
        let failed = match (slot_a.is_some(), slot_b.is_some()) {
            (true, true) => FailedSectors::BOTH,
            (true, false) => FailedSectors::SLOT_A,
            (false, true) => FailedSectors::SLOT_B,
            (false, false) => FailedSectors::NONE,
        };
        return fallback(BootRecovery::FellBackToDefaults, failed);
    }

    if unconfirmed_boots >= BOOT_LOOP_THRESHOLD {
        return match (slot_a, slot_b) {
            (Some(a), Some(b)) if a.generation > b.generation => select(
                SECTOR_SLOT_B,
                b,
                BootRecovery::RolledBackToPrevious,
                FailedSectors::SLOT_A,
            ),
            (Some(a), Some(_)) => select(
                SECTOR_SLOT_A,
                a,
                BootRecovery::RolledBackToPrevious,
                FailedSectors::SLOT_B,
            ),
            (Some(_), None) => fallback(BootRecovery::FellBackToDefaults, FailedSectors::SLOT_A),
            (None, Some(_)) => fallback(BootRecovery::FellBackToDefaults, FailedSectors::SLOT_B),
            (None, None) => fallback(BootRecovery::FellBackToDefaults, FailedSectors::NONE),
        };
    }

    match (slot_a, slot_b) {
        (Some(a), Some(b)) if a.generation > b.generation => {
            select(SECTOR_SLOT_A, a, BootRecovery::None, FailedSectors::NONE)
        }
        (Some(_), Some(b)) => select(SECTOR_SLOT_B, b, BootRecovery::None, FailedSectors::NONE),
        (Some(a), None) => select(SECTOR_SLOT_A, a, BootRecovery::None, FailedSectors::NONE),
        (None, Some(b)) => select(SECTOR_SLOT_B, b, BootRecovery::None, FailedSectors::NONE),
        (None, None) => fallback(BootRecovery::DefaultInitial, FailedSectors::NONE),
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
    let payload_len = u16::from_le_bytes([header[8], header[9]]);
    let payload_crc = u16::from_le_bytes([header[12], header[13]]);
    if generation == 0 || payload_len == 0 || usize::from(payload_len) > MAX_PERSISTED_CONFIG_LEN {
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
    let payload_len = usize::from(meta.payload_len);
    if scratch.len() < payload_len {
        return Err(StorageError::BufferTooShort);
    }

    let payload = &mut scratch[..payload_len];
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
    expected_len: u16,
    received: u16,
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
                self.expected_len = total_len;
                self.received = data.len() as u16;
                self.active = true;
                ConfigWriteStep::PendingAck
            }
            Command::ConfigChunk(data) => {
                if !self.active {
                    return ConfigWriteStep::Nack(wire::OD_ERR_CONFIG_WRITE_FAILED as u8);
                }
                let received = usize::from(self.received);
                let expected = usize::from(self.expected_len);
                let Some(next) = received.checked_add(data.len()) else {
                    self.reset();
                    return ConfigWriteStep::Nack(wire::OD_ERR_CONFIG_WRITE_FAILED as u8);
                };
                if next > expected || next > buf.len() {
                    self.reset();
                    return ConfigWriteStep::Nack(wire::OD_ERR_CONFIG_WRITE_FAILED as u8);
                }
                buf[received..next].copy_from_slice(data);
                self.received = next as u16;
                if next == expected {
                    self.active = false;
                    self.expected_len = 0;
                    self.received = 0;
                    if FlexEnvelope::parse_validated(&buf[..expected]).is_err() {
                        return ConfigWriteStep::Nack(wire::OD_ERR_CONFIG_WRITE_FAILED as u8);
                    }
                    ConfigWriteStep::Complete(&buf[..expected])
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
mod tests;

#[cfg(kani)]
mod kani_proofs;
