//! For blocking NOR controllers that mask interrupts during an erase.
//! Reclaim space only at the healthy startup milestone (between advertising windows,
//! with no active BLE link). A config commit consumes one blank sector and the
//! protocol then reboots.
use crate::bond::{
    apply_recency, decode_bond_record, encode_bond_record, merge_bond, BondList, BondRecency,
    BOND_RECORD_LEN, MAX_PERSISTED_BONDS,
};
use crate::{BondInformation, Identity};
use embassy_futures::yield_now;
use od_device::storage::{
    AsyncNorFlashRegion, BondSector, PersistentConfigStore, StorageError, SECTOR_SIZE,
};

type Record = [u8; BOND_RECORD_LEN];
const RECORDS: usize = SECTOR_SIZE / BOND_RECORD_LEN;
const PROGRAM_BYTES: usize = 64;

#[derive(Debug)]
pub enum Error<E> {
    Flash(E),
    NotPrepared,
    Verification,
    Boot(StorageError<E>),
}

pub struct OfflineEraseFlash<F> {
    flash: F,
    blank: Option<u32>,
    backup_sector: Option<u32>,
    recency: BondRecency,
    pending_bond: Option<Record>,
    next: u8,
}

impl<F: BondSector> OfflineEraseFlash<F> {
    fn is_sector_blank(flash: &mut F, sector: u32) -> Result<bool, F::Error> {
        let base = sector * SECTOR_SIZE as u32;
        let mut buf = [0; PROGRAM_BYTES];
        for offset in (0..SECTOR_SIZE).step_by(PROGRAM_BYTES) {
            flash.read(base + offset as u32, &mut buf)?;
            if buf != [0xff; PROGRAM_BYTES] {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The first journal entry is also a valid legacy single-record sector.
    /// A torn entry consumes its slot but does not replace previously committed bonds.
    #[inline(never)]
    pub fn open(mut flash: F, store: &PersistentConfigStore) -> Result<Self, F::Error> {
        let mut bonds = BondList::new();
        let mut next: u8 = 0;
        for i in 0..RECORDS {
            let mut record = [0; BOND_RECORD_LEN];
            flash.read_bond(i * BOND_RECORD_LEN, &mut record)?;
            if record == [0xff; BOND_RECORD_LEN] {
                continue;
            }
            next = (i + 1) as u8;
            if let Some(bond) = decode_bond_record(&record) {
                merge_bond(&mut bonds, bond);
            }
        }
        // Compaction temporarily parks up to `MAX_PERSISTED_BONDS` complete ODBN records
        // in an inactive ODCF slot. Scan both non-active config slots so a subsequent
        // FellBackToDefaults (which flips `inactive_sector()` to Slot A) still recovers
        // a multi-bond backup parked in Slot B.
        let mut backup_sector = None;
        for sector in [0u32, 1u32] {
            if store.active_slot() == Some(sector) {
                continue;
            }
            let base = sector * SECTOR_SIZE as u32;
            let mut scratch = [0; BOND_RECORD_LEN];
            flash.read(base, &mut scratch)?;
            if let Some(first) = decode_bond_record(&scratch) {
                let mut backed_up = BondList::new();
                merge_bond(&mut backed_up, first);
                for slot in 1..MAX_PERSISTED_BONDS {
                    flash.read(base + (slot * BOND_RECORD_LEN) as u32, &mut scratch)?;
                    if scratch == [0xff; BOND_RECORD_LEN] {
                        break;
                    }
                    if let Some(b) = decode_bond_record(&scratch) {
                        merge_bond(&mut backed_up, b);
                    }
                }
                bonds = backed_up;
                backup_sector = Some(sector);
                break;
            }
        }
        let mut recency = BondRecency::new();
        recency.seed_from(&bonds);
        // On routine boots (no crashing slots awaiting reclaim, no interrupted
        // bond backup, and inactive sector already blank), make `blank` ready
        // immediately without any erase so fast-adv config commits succeed.
        let blank = if store.failed_sectors().is_empty()
            && backup_sector.is_none()
            && Self::is_sector_blank(&mut flash, store.inactive_sector())?
        {
            Some(store.inactive_sector())
        } else {
            None
        };
        Ok(Self {
            flash,
            blank,
            recency,
            pending_bond: None,
            next,
            backup_sector,
        })
    }

    fn read_live_bonds(&mut self) -> Result<BondList, F::Error> {
        let mut bonds = BondList::new();
        if let Some(sector) = self.backup_sector {
            let base = sector * SECTOR_SIZE as u32;
            let mut scratch = [0; BOND_RECORD_LEN];
            for slot in 0..MAX_PERSISTED_BONDS {
                self.flash
                    .read(base + (slot * BOND_RECORD_LEN) as u32, &mut scratch)?;
                if scratch == [0xff; BOND_RECORD_LEN] {
                    break;
                }
                if let Some(b) = decode_bond_record(&scratch) {
                    merge_bond(&mut bonds, b);
                }
            }
            return Ok(bonds);
        }
        for i in 0..usize::from(self.next) {
            let mut record = [0; BOND_RECORD_LEN];
            self.flash.read_bond(i * BOND_RECORD_LEN, &mut record)?;
            if record == [0xff; BOND_RECORD_LEN] {
                continue;
            }
            if let Some(bond) = decode_bond_record(&record) {
                merge_bond(&mut bonds, bond);
            }
        }
        Ok(bonds)
    }

    pub fn load_bond(&mut self) -> Option<BondInformation> {
        self.read_live_bonds().ok()?.pop()
    }

    /// Return all deduplicated live bonds from the 85-slot bond journal (oldest -> newest).
    pub fn load_bonds(&mut self) -> BondList {
        self.read_live_bonds().unwrap_or_default()
    }

    /// Mark `identity` as recently used in RAM so offline compaction preserves active peers.
    pub fn note_bond_used(&mut self, identity: &Identity) {
        self.recency.record_used(identity);
    }

    /// Whether an inactive config sector is currently pre-erased and ready for a live commit.
    pub const fn is_prepared(&self) -> bool {
        self.blank.is_some()
    }

    /// Whether offline preparation still has work (inactive sector reclaim, interrupted
    /// bond compaction, or a bond queued while the journal was full).
    pub const fn has_pending_work(&self) -> bool {
        self.blank.is_none() || self.backup_sector.is_some() || self.pending_bond.is_some()
    }

    /// Marks the current boot healthy without erasing `store.inactive_sector()`.
    ///
    /// Used right before rebooting after a fresh `CMD_CONFIG_WRITE` so the
    /// previous known-good config slot stays intact for rollback if the newly
    /// committed config crashes on reboot.
    pub fn mark_boot_healthy_only(
        &mut self,
        store: &mut PersistentConfigStore,
    ) -> Result<(), Error<F::Error>> {
        store
            .mark_boot_healthy(&mut self.flash)
            .map_err(Error::Boot)
    }

    /// Call only when no BLE link or advertising session is active (at the healthy
    /// startup milestone, after advertising has been stopped in the controller).
    /// Retain the previous config until this boot is healthy. Skip erasing already
    /// blank sectors on routine resets.
    pub fn prepare(&mut self, store: &mut PersistentConfigStore) -> Result<(), Error<F::Error>> {
        self.blank = None;
        store
            .mark_boot_healthy(&mut self.flash)
            .map_err(Error::Boot)?;
        let sector = store.inactive_sector();
        let base = sector * SECTOR_SIZE as u32;
        if self.backup_sector.is_some()
            || usize::from(self.next) == RECORDS
            || self.pending_bond.is_some()
        {
            let mut target_bonds = self.read_live_bonds().map_err(Error::Flash)?;
            apply_recency(&mut target_bonds, &self.recency);
            if let Some(pending) = self.pending_bond.and_then(|r| decode_bond_record(&r)) {
                merge_bond(&mut target_bonds, pending);
            }
            let backup_sec = match self.backup_sector {
                Some(sec) => sec,
                None => {
                    if !Self::is_sector_blank(&mut self.flash, sector).map_err(Error::Flash)? {
                        self.flash.erase_sector(sector).map_err(Error::Flash)?;
                    }
                    if !target_bonds.is_empty() {
                        for (i, bond) in target_bonds.iter().enumerate() {
                            let record = encode_bond_record(bond);
                            let addr = base + (i * BOND_RECORD_LEN) as u32;
                            self.flash.write(addr, &record).map_err(Error::Flash)?;
                            let mut copy = [0; BOND_RECORD_LEN];
                            self.flash.read(addr, &mut copy).map_err(Error::Flash)?;
                            if copy != record {
                                return Err(Error::Verification);
                            }
                        }
                        self.backup_sector = Some(sector);
                    }
                    sector
                }
            };
            self.flash.erase_bond().map_err(Error::Flash)?;
            self.next = 0;
            for (i, bond) in target_bonds.iter().enumerate() {
                let record = encode_bond_record(bond);
                let offset = i * BOND_RECORD_LEN;
                self.flash
                    .program_bond(offset, &record)
                    .map_err(Error::Flash)?;
                let mut copy = [0; BOND_RECORD_LEN];
                self.flash
                    .read_bond(offset, &mut copy)
                    .map_err(Error::Flash)?;
                if copy != record {
                    return Err(Error::Verification);
                }
            }
            self.next = target_bonds.len() as u8;
            self.recency.seed_from(&target_bonds);
            if self.backup_sector.is_some() {
                self.flash.erase_sector(backup_sec).map_err(Error::Flash)?;
                self.backup_sector = None;
            }
            self.pending_bond = None;
        }
        if !Self::is_sector_blank(&mut self.flash, sector).map_err(Error::Flash)? {
            self.flash.erase_sector(sector).map_err(Error::Flash)?;
        }
        self.blank = Some(sector);
        Ok(())
    }

    pub async fn save_bond(&mut self, bond: &BondInformation) -> Result<(), Error<F::Error>> {
        self.recency.record_used(&bond.identity);
        let record = encode_bond_record(bond);
        if self.next > 0 && self.pending_bond.is_none() && self.backup_sector.is_none() {
            let mut last = [0; BOND_RECORD_LEN];
            if self
                .flash
                .read_bond((usize::from(self.next) - 1) * BOND_RECORD_LEN, &mut last)
                .is_ok()
                && last == record
            {
                return Ok(());
            }
        }
        if self.backup_sector.is_some() || usize::from(self.next) == RECORDS {
            // Queue the updated bond so the next offline `prepare()` compacts
            // and flushes it rather than silently dropping the pairing.
            self.pending_bond = Some(record);
            return Err(Error::NotPrepared);
        }
        let offset = usize::from(self.next) * BOND_RECORD_LEN;
        self.next += 1;
        let mut written = 0;
        while written < record.len() {
            let addr = offset + written;
            let n = (record.len() - written).min(PROGRAM_BYTES - addr % PROGRAM_BYTES);
            self.flash
                .program_bond(addr, &record[written..written + n])
                .map_err(Error::Flash)?;
            written += n;
            yield_now().await;
        }
        let mut copy = [0; BOND_RECORD_LEN];
        self.flash
            .read_bond(offset, &mut copy)
            .map_err(Error::Flash)?;
        if copy != record {
            return Err(Error::Verification);
        }
        self.pending_bond = None;
        Ok(())
    }

    /// Invalidates both persisted config slots without a blocking sector erase
    /// (NOR 1->0 programming of `[0u8; 4]` over both slot magic headers) so the
    /// next boot falls back cleanly to compiled-in defaults (`CMD_CONFIG_CLEAR`)
    /// and subsequent offline `prepare()` reclaims the erased sector.
    ///
    /// Always invalidates the inactive generation slot first and the active slot
    /// last (`store.clear_sector_order()`) so power loss or a second-op failure
    /// can never resurrect an obsolete configuration.
    pub async fn clear_config(
        &mut self,
        store: &mut PersistentConfigStore,
    ) -> Result<(), Error<F::Error>> {
        if !store.can_commit() {
            return Err(Error::NotPrepared);
        }
        // Consume any blank-sector reservation before programming so an interrupted
        // clear can never leave a dirtied inactive sector marked as pre-erased.
        self.blank = None;
        let zero_magic = [0u8; 4];
        for sector in store.clear_sector_order() {
            let base = sector * SECTOR_SIZE as u32;
            self.flash.write(base, &zero_magic).map_err(Error::Flash)?;
            yield_now().await;
            let mut verify = [0xFFu8; 4];
            self.flash.read(base, &mut verify).map_err(Error::Flash)?;
            if verify != zero_magic {
                return Err(Error::Verification);
            }
        }
        store.mark_cleared();
        Ok(())
    }
}

impl<F: BondSector> AsyncNorFlashRegion for OfflineEraseFlash<F> {
    type Error = Error<F::Error>;

    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
        self.flash.read(offset, buf).map_err(Error::Flash)
    }

    async fn erase_sector(&mut self, sector: u32) -> Result<(), Self::Error> {
        // Consume the reservation before any program, including cancelled
        // or failed attempts. Never fall back to erasing on a live link.
        if self.blank != Some(sector) {
            return Err(Error::NotPrepared);
        }
        self.blank = None;
        Ok(())
    }

    async fn write(&mut self, mut offset: u32, mut data: &[u8]) -> Result<(), Self::Error> {
        let mut verify = [0; PROGRAM_BYTES];
        while !data.is_empty() {
            let n = data
                .len()
                .min(PROGRAM_BYTES - offset as usize % PROGRAM_BYTES);
            let (chunk, rest) = data.split_at(n);
            self.flash.write(offset, chunk).map_err(Error::Flash)?;
            yield_now().await;
            self.read(offset, &mut verify[..n])?;
            if &verify[..n] != chunk {
                return Err(Error::Verification);
            }
            offset += n as u32;
            data = rest;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AddrKind, Address, BdAddr, Identity, LongTermKey, SecurityLevel};
    use core::future::Future;
    use core::task::{Context, Waker};
    use embassy_futures::block_on;
    use od_device::storage::{NorFlashRegion, MAX_PERSISTED_CONFIG_LEN};
    use od_proto::config::FlexBuilder;
    use od_proto::generated::tlv_schema::{DisplayConfig, SystemConfig};

    struct Flash {
        config: [u8; 3 * SECTOR_SIZE],
        bonds: [u8; SECTOR_SIZE],
        live: bool,
        programs: usize,
        fail_at: Option<usize>,
        ignore_program: bool,
        erases: usize,
    }

    impl Flash {
        fn new() -> Self {
            Self {
                config: [0xff; 3 * SECTOR_SIZE],
                bonds: [0xff; SECTOR_SIZE],
                live: false,
                programs: 0,
                fail_at: None,
                ignore_program: false,
                erases: 0,
            }
        }
        fn program(&mut self, offset: usize, data: &[u8], bond: bool) -> Result<(), ()> {
            self.programs += 1;
            if self.ignore_program {
                return Ok(());
            }
            if self.live {
                assert_eq!(offset / 64, (offset + data.len() - 1) / 64);
            }
            let dst: &mut [u8] = if bond {
                &mut self.bonds
            } else {
                &mut self.config
            };
            for (i, &byte) in data.iter().enumerate() {
                if self.fail_at == Some(self.programs) && i == data.len() / 2 {
                    return Err(());
                }
                dst[offset + i] &= byte;
            }
            Ok(())
        }
    }

    impl NorFlashRegion for Flash {
        type Error = ();
        fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), ()> {
            buf.copy_from_slice(&self.config[offset as usize..][..buf.len()]);
            Ok(())
        }
        fn write(&mut self, offset: u32, data: &[u8]) -> Result<(), ()> {
            self.program(offset as usize, data, false)
        }
        fn erase_sector(&mut self, sector: u32) -> Result<(), ()> {
            assert!(!self.live);
            self.erases += 1;
            self.config[sector as usize * SECTOR_SIZE..][..SECTOR_SIZE].fill(0xff);
            Ok(())
        }
    }

    impl BondSector for Flash {
        fn read_bond(&mut self, offset: usize, buf: &mut [u8]) -> Result<(), ()> {
            buf.copy_from_slice(&self.bonds[offset..][..buf.len()]);
            Ok(())
        }
        fn program_bond(&mut self, offset: usize, data: &[u8]) -> Result<(), ()> {
            self.program(offset, data, true)
        }
        fn erase_bond(&mut self) -> Result<(), ()> {
            assert!(!self.live);
            self.erases += 1;
            self.bonds.fill(0xff);
            Ok(())
        }
    }

    fn config(out: &mut [u8], width: u16) -> &[u8] {
        let mut builder = FlexBuilder::new(out).unwrap();
        builder.push(&SystemConfig::zeroed()).unwrap();
        let mut display = DisplayConfig::zeroed();
        display.set_pixel_width(width);
        display.set_pixel_height(480);
        builder.push(&display).unwrap();
        builder.finish().unwrap()
    }

    #[test]
    fn config_yields_before_header_and_consumes_blank_once() {
        let mut store = PersistentConfigStore::new();
        let mut flash = Flash::new();
        let mut a = [0; 128];
        let mut b = [0; 128];
        let old = config(&mut a, 400);
        let new = config(&mut b, 800);
        store.commit(&mut flash, old).unwrap();
        // Simulate rebooting into `old` so the next boot can confirm healthy and commit `new`.
        let mut store = PersistentConfigStore::new();
        let mut out = [0; MAX_PERSISTED_CONFIG_LEN];
        store.boot_and_load(&mut flash, old, &mut out).unwrap();
        // Simulate a torn payload with an erased header.
        flash.config[2 * SECTOR_SIZE - 1] = 0;
        let mut driver = OfflineEraseFlash::open(flash, &store).unwrap();
        let erases_before_prepare = driver.flash.erases;
        driver.prepare(&mut store).unwrap();
        // `prepare` erases only the torn inactive sector (boot-log healthy mark is append-only).
        assert_eq!(driver.flash.erases - erases_before_prepare, 1);
        driver.flash.live = true;
        let mut cx = Context::from_waker(Waker::noop());
        {
            let mut commit = core::pin::pin!(store.commit_async(&mut driver, new));
            assert!(commit.as_mut().poll(&mut cx).is_pending());
            assert!(commit.as_mut().poll(&mut cx).is_pending());
            assert!(commit.as_mut().poll(&mut cx).is_pending());
            assert_eq!(block_on(commit).unwrap(), 2);
        }
        assert!(block_on(store.commit_async(&mut driver, old)).is_err());
        driver.flash.live = false;
        let mut out = [0; MAX_PERSISTED_CONFIG_LEN];
        let loaded = PersistentConfigStore::new()
            .boot_and_load(&mut driver.flash, old, &mut out)
            .unwrap();
        assert_eq!(&out[..loaded.len], new);
    }

    #[test]
    fn maximum_config_is_bounded_and_read_back_before_completion() {
        // One opaque extended packet, including the Flex header and trailing CRC.
        let mut packets = [0x5a; 4075];
        packets[..4].copy_from_slice(&[1, 0xf1, 0xe7, 0x0f]);
        let mut blob = [0; 4080];
        assert_eq!(
            od_proto::config::encode_config(&packets, &mut blob),
            Err(od_proto::config::ConfigError::TooLarge)
        );
        // BLE accepts 20 chunks of 200 bytes, less than a flash slot.
        packets[2..4].copy_from_slice(&3991u16.to_le_bytes());
        let blob = &mut blob[..4000];
        assert_eq!(
            od_proto::config::encode_config(&packets[..3995], blob),
            Ok(4000)
        );
        let mut store = PersistentConfigStore::new();
        let mut driver = OfflineEraseFlash::open(Flash::new(), &store).unwrap();
        driver.prepare(&mut store).unwrap();
        assert_eq!(driver.flash.erases, 0);
        driver.flash.live = true;
        block_on(store.commit_async(&mut driver, blob)).unwrap();
        // 48 initial bytes, 61 full blocks, 48 trailing bytes, then the header.
        assert_eq!(driver.flash.programs, 64);
        assert_eq!(&driver.flash.config[16..4016], blob);
    }

    #[test]
    fn readback_failure_rejects_both_config_and_bond() {
        let mut store = PersistentConfigStore::new();
        let mut driver = OfflineEraseFlash::open(Flash::new(), &store).unwrap();
        driver.prepare(&mut store).unwrap();
        driver.flash.live = true;
        driver.flash.ignore_program = true;
        let mut buf = [0; 128];
        assert!(matches!(
            block_on(store.commit_async(&mut driver, config(&mut buf, 800))),
            Err(StorageError::Flash(Error::Verification))
        ));
        assert_eq!(store.inactive_sector(), 0);
        assert!(matches!(
            block_on(driver.save_bond(&bond(1))),
            Err(Error::Verification)
        ));
        assert!(driver.load_bond().is_none());
        driver.flash.ignore_program = false;
        block_on(driver.save_bond(&bond(2))).unwrap();
        let mut reopened = OfflineEraseFlash::open(driver.flash, &store).unwrap();
        assert_eq!(reopened.load_bond().unwrap().ltk.0, 2);
    }

    #[test]
    fn failed_or_cancelled_program_preserves_known_good_config() {
        let mut a = [0; 128];
        let mut b = [0; 128];
        let old = config(&mut a, 400);
        let new = config(&mut b, 800);
        for step in 0..=3 {
            let mut store = PersistentConfigStore::new();
            let mut flash = Flash::new();
            store.commit(&mut flash, old).unwrap();
            // Simulate rebooting into `old` before preparing and committing `new`.
            let mut store = PersistentConfigStore::new();
            let mut out = [0; MAX_PERSISTED_CONFIG_LEN];
            store.boot_and_load(&mut flash, old, &mut out).unwrap();
            let mut driver = OfflineEraseFlash::open(flash, &store).unwrap();
            driver.prepare(&mut store).unwrap();
            driver.flash.live = true;
            if step == 0 {
                let mut commit = core::pin::pin!(store.commit_async(&mut driver, new));
                assert!(commit
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending());
            } else {
                driver.flash.fail_at = Some(driver.flash.programs + step);
                assert!(block_on(store.commit_async(&mut driver, new)).is_err());
            }
            assert!(block_on(store.commit_async(&mut driver, new)).is_err());
            driver.flash.live = false;
            let mut out = [0; MAX_PERSISTED_CONFIG_LEN];
            let loaded = PersistentConfigStore::new()
                .boot_and_load(&mut driver.flash, new, &mut out)
                .unwrap();
            assert_eq!(&out[..loaded.len], old);
        }
    }

    fn bond(value: u128) -> BondInformation {
        BondInformation::new(
            Identity {
                addr: Address::new(AddrKind::new(1), BdAddr::new([1; 6])),
                irk: None,
            },
            LongTermKey(value),
            SecurityLevel::Encrypted,
            true,
        )
    }

    #[test]
    fn legacy_bond_survives_torn_append_and_duplicates_do_not_wear_flash() {
        let mut flash = Flash::new();
        flash.bonds[..48].copy_from_slice(&encode_bond_record(&bond(1)));
        let store = PersistentConfigStore::new();
        let mut driver = OfflineEraseFlash::open(flash, &store).unwrap();
        driver.flash.live = true;
        block_on(driver.save_bond(&bond(1))).unwrap();
        assert_eq!(driver.flash.programs, 0);
        driver.flash.fail_at = Some(2);
        assert!(block_on(driver.save_bond(&bond(2))).is_err());
        let mut driver = OfflineEraseFlash::open(driver.flash, &store).unwrap();
        assert_eq!(driver.load_bond().unwrap().ltk.0, 1);
        block_on(driver.save_bond(&bond(3))).unwrap();
        let mut driver = OfflineEraseFlash::open(driver.flash, &store).unwrap();
        assert_eq!(driver.load_bond().unwrap().ltk.0, 3);
    }

    #[test]
    fn interrupted_compaction_recovers_last_bond_before_reusing_scratch() {
        let mut store = PersistentConfigStore::new();
        let mut flash = Flash::new();
        for (i, slot) in flash.bonds.as_chunks_mut::<48>().0.iter_mut().enumerate() {
            slot.copy_from_slice(&encode_bond_record(&bond(i as u128 + 1)));
        }
        let mut driver = OfflineEraseFlash::open(flash, &store).unwrap();
        driver.flash.live = false;
        driver.flash.fail_at = Some(2); // restore torn after bond sector erase
        assert!(driver.prepare(&mut store).is_err());
        let mut driver = OfflineEraseFlash::open(driver.flash, &store).unwrap();
        assert_eq!(driver.load_bond().unwrap().ltk.0, 85);
        driver.prepare(&mut store).unwrap();
        assert_eq!(&driver.flash.config[..SECTOR_SIZE], &[0xff; SECTOR_SIZE]);
        driver.flash.live = true;
        block_on(driver.save_bond(&bond(99))).unwrap();
        let mut driver = OfflineEraseFlash::open(driver.flash, &store).unwrap();
        assert_eq!(driver.load_bond().unwrap().ltk.0, 99);
    }

    #[test]
    fn prepare_reclaims_crashing_slot_b_after_fallback_to_defaults() {
        let mut def_buf = [0u8; 128];
        let mut bad_buf = [0u8; 128];
        let def_cfg = config(&mut def_buf, 400);
        let bad_cfg = config(&mut bad_buf, 800);

        let mut flash = Flash::new();
        let mut out = [0u8; MAX_PERSISTED_CONFIG_LEN];
        // Commit v1 (Slot A), reboot into v1 and mark healthy, commit v2 (Slot B),
        // then erase Slot A so Slot B is the lone slot.
        let mut store = PersistentConfigStore::new();
        store.boot_and_load(&mut flash, def_cfg, &mut out).unwrap();
        store.commit(&mut flash, def_cfg).unwrap();
        let mut store = PersistentConfigStore::new();
        store.boot_and_load(&mut flash, def_cfg, &mut out).unwrap();
        store.mark_boot_healthy(&mut flash).unwrap();
        store.commit(&mut flash, bad_cfg).unwrap();
        flash.erase_sector(0).unwrap();

        for _ in 0..od_device::storage::BOOT_LOOP_THRESHOLD {
            let mut s = PersistentConfigStore::new();
            let o = s.boot_and_load(&mut flash, def_cfg, &mut out).unwrap();
            assert_eq!(o.generation, 2);
        }

        // Boot 4 falls back to defaults; prepare() must reclaim Slot B and prepare Slot A.
        let mut s4 = PersistentConfigStore::new();
        let o4 = s4.boot_and_load(&mut flash, def_cfg, &mut out).unwrap();
        assert_eq!(
            o4.recovery,
            od_device::storage::BootRecovery::FellBackToDefaults
        );
        let mut driver = OfflineEraseFlash::open(flash, &s4).unwrap();
        assert!(!driver.is_prepared());
        driver.prepare(&mut s4).unwrap();
        assert!(driver.is_prepared());
        assert!(s4.is_boot_healthy());
        assert_eq!(
            &driver.flash.config[SECTOR_SIZE..2 * SECTOR_SIZE],
            &[0xff; SECTOR_SIZE]
        );

        // Next boot loads defaults cleanly without resurrecting Slot B.
        let mut s5 = PersistentConfigStore::new();
        let o5 = s5
            .boot_and_load(&mut driver.flash, def_cfg, &mut out)
            .unwrap();
        assert_eq!(
            o5.recovery,
            od_device::storage::BootRecovery::DefaultInitial
        );
    }

    #[test]
    fn interrupted_compaction_in_slot_b_survives_fallback_to_defaults_from_slot_a() {
        let mut def_buf = [0u8; 128];
        let mut a_buf = [0u8; 128];
        let def_cfg = config(&mut def_buf, 400);
        let a_cfg = config(&mut a_buf, 600);

        let mut flash = Flash::new();
        let mut out = [0u8; MAX_PERSISTED_CONFIG_LEN];
        // Active config in Slot A; Slot B is inactive and gets the ODBN compaction backup.
        let mut store = PersistentConfigStore::new();
        store.boot_and_load(&mut flash, def_cfg, &mut out).unwrap();
        store.commit(&mut flash, a_cfg).unwrap();
        store.mark_boot_healthy(&mut flash).unwrap();
        for (i, slot) in flash.bonds.as_chunks_mut::<48>().0.iter_mut().enumerate() {
            slot.copy_from_slice(&encode_bond_record(&bond(i as u128 + 1)));
        }
        // Interrupt compaction after backing up ODBN to Slot B and erasing bond sector.
        let mut driver = OfflineEraseFlash::open(flash, &store).unwrap();
        driver.flash.fail_at = Some(driver.flash.programs + 2);
        assert!(driver.prepare(&mut store).is_err());
        driver.flash.fail_at = None;
        let mut flash = driver.flash;

        // Now Slot A crashes 3 times -> Boot 4 enters FellBackToDefaults (active_slot = None,
        // inactive_sector = Slot A), while the ONLY bond copy is parked in Slot B!
        for _ in 0..od_device::storage::BOOT_LOOP_THRESHOLD {
            let mut s = PersistentConfigStore::new();
            s.boot_and_load(&mut flash, def_cfg, &mut out).unwrap();
        }
        let mut s4 = PersistentConfigStore::new();
        let o4 = s4.boot_and_load(&mut flash, def_cfg, &mut out).unwrap();
        assert_eq!(
            o4.recovery,
            od_device::storage::BootRecovery::FellBackToDefaults
        );

        let mut driver = OfflineEraseFlash::open(flash, &s4).unwrap();
        assert_eq!(driver.load_bond().unwrap().ltk.0, 85);
        assert!(!driver.is_prepared());
        driver.prepare(&mut s4).unwrap();
        assert!(driver.is_prepared());
        assert_eq!(
            &driver.flash.config[SECTOR_SIZE..2 * SECTOR_SIZE],
            &[0xff; SECTOR_SIZE]
        );
        let mut reopened = OfflineEraseFlash::open(driver.flash, &s4).unwrap();
        assert_eq!(reopened.load_bond().unwrap().ltk.0, 85);
    }

    #[test]
    fn routine_boot_with_blank_inactive_slot_is_immediately_prepared_and_queues_full_journal_bond()
    {
        let mut def_buf = [0u8; 128];
        let def_cfg = config(&mut def_buf, 400);
        let mut flash = Flash::new();
        let mut out = [0u8; MAX_PERSISTED_CONFIG_LEN];

        // Commit v1 to Slot A (Slot B remains all-0xFF) and mark healthy.
        let mut store = PersistentConfigStore::new();
        store.boot_and_load(&mut flash, def_cfg, &mut out).unwrap();
        store.commit(&mut flash, def_cfg).unwrap();
        store.mark_boot_healthy(&mut flash).unwrap();

        // Fill the 85-entry bond journal.
        for (i, slot) in flash.bonds.as_chunks_mut::<48>().0.iter_mut().enumerate() {
            slot.copy_from_slice(&encode_bond_record(&bond(i as u128 + 1)));
        }

        // Next routine boot: Slot B is already blank, so open() prepares blank immediately.
        let mut s2 = PersistentConfigStore::new();
        s2.boot_and_load(&mut flash, def_cfg, &mut out).unwrap();
        let mut driver = OfflineEraseFlash::open(flash, &s2).unwrap();
        assert!(driver.is_prepared());

        // Pairing while journal is full queues pending_bond instead of losing it.
        driver.flash.live = true;
        assert!(matches!(
            block_on(driver.save_bond(&bond(999))),
            Err(Error::NotPrepared)
        ));
        assert!(driver.has_pending_work());
        assert_eq!(driver.load_bond().unwrap().ltk.0, 85);

        // Offline prepare() compacts and flushes the queued bond to flash.
        driver.flash.live = false;
        driver.prepare(&mut s2).unwrap();
        assert!(!driver.has_pending_work());
        assert_eq!(driver.load_bond().unwrap().ltk.0, 999);
        let mut reopened = OfflineEraseFlash::open(driver.flash, &s2).unwrap();
        assert_eq!(reopened.load_bond().unwrap().ltk.0, 999);
    }

    #[test]
    fn mark_boot_healthy_only_after_commit_preserves_previous_rollback_slot() {
        let mut def_buf = [0u8; 128];
        let mut v1_buf = [0u8; 128];
        let mut v2_buf = [0u8; 128];
        let def_cfg = config(&mut def_buf, 400);
        let v1_cfg = config(&mut v1_buf, 600);
        let v2_cfg = config(&mut v2_buf, 800);

        let mut flash = Flash::new();
        let mut out = [0u8; MAX_PERSISTED_CONFIG_LEN];
        // Boot and commit known-good v1 to Slot A, mark healthy (Slot B stays blank).
        let mut store = PersistentConfigStore::new();
        store.boot_and_load(&mut flash, def_cfg, &mut out).unwrap();
        store.commit(&mut flash, v1_cfg).unwrap();
        store.mark_boot_healthy(&mut flash).unwrap();

        // Next boot loads v1 from Slot A; open() sees Slot B blank and prepares it immediately.
        let mut s_boot = PersistentConfigStore::new();
        let o_boot = s_boot.boot_and_load(&mut flash, def_cfg, &mut out).unwrap();
        assert_eq!(o_boot.generation, 1);
        let mut driver = OfflineEraseFlash::open(flash, &s_boot).unwrap();
        assert!(driver.is_prepared());

        // Before v1 is confirmed healthy on this boot, committing v2 must be rejected as Busy.
        assert!(matches!(
            block_on(s_boot.commit_async(&mut driver, v2_cfg)),
            Err(StorageError::Busy)
        ));
        driver.mark_boot_healthy_only(&mut s_boot).unwrap();

        // Commit untrusted v2 to Slot B before reboot; now inactive_sector() is Slot A (v1).
        block_on(s_boot.commit_async(&mut driver, v2_cfg)).unwrap();
        assert_eq!(s_boot.inactive_sector(), 0);

        // Pre-reboot healthy mark must NOT erase Slot A (v1).
        driver.mark_boot_healthy_only(&mut s_boot).unwrap();
        assert!(s_boot.is_boot_healthy());
        assert_ne!(&driver.flash.config[..SECTOR_SIZE], &[0xff; SECTOR_SIZE]);

        // If v2 crashes 3 times after reboot, boot 4 must roll back to v1 (not defaults!).
        let mut flash = driver.flash;
        for _ in 0..od_device::storage::BOOT_LOOP_THRESHOLD {
            let mut s = PersistentConfigStore::new();
            let o = s.boot_and_load(&mut flash, def_cfg, &mut out).unwrap();
            assert_eq!(o.generation, 2);
        }
        let mut s_rec = PersistentConfigStore::new();
        let o_rec = s_rec.boot_and_load(&mut flash, def_cfg, &mut out).unwrap();
        assert_eq!(
            o_rec.recovery,
            od_device::storage::BootRecovery::RolledBackToPrevious
        );
        assert_eq!(o_rec.generation, 1);
        assert_eq!(&out[..o_rec.len], v1_cfg);
    }

    #[test]
    fn clear_config_invalidates_slots_without_blocking_erase_and_boots_defaults() {
        let mut def_buf = [0u8; 64];
        let mut v1_buf = [0u8; 64];
        let def_cfg = config(&mut def_buf, 400);
        let v1_cfg = config(&mut v1_buf, 600);

        let mut flash = Flash::new();
        let mut out = [0u8; MAX_PERSISTED_CONFIG_LEN];
        let mut store = PersistentConfigStore::new();
        store.boot_and_load(&mut flash, def_cfg, &mut out).unwrap();
        store.commit(&mut flash, v1_cfg).unwrap();
        store.mark_boot_healthy(&mut flash).unwrap();

        let mut s_boot = PersistentConfigStore::new();
        let loaded = s_boot.boot_and_load(&mut flash, def_cfg, &mut out).unwrap();
        assert_eq!(loaded.generation, 1);
        let mut driver = OfflineEraseFlash::open(flash, &s_boot).unwrap();

        // Unconfirmed boot must reject clear_config as NotPrepared.
        assert!(matches!(
            block_on(driver.clear_config(&mut s_boot)),
            Err(Error::NotPrepared)
        ));

        driver.mark_boot_healthy_only(&mut s_boot).unwrap();
        let erases_before = driver.flash.erases;
        block_on(driver.clear_config(&mut s_boot)).unwrap();
        // Zero blocking sector erases during live BLE session!
        assert_eq!(driver.flash.erases, erases_before);
        assert!(s_boot.committed_this_boot());

        // Next boot falls back cleanly to defaults.
        let mut flash = driver.flash;
        let mut s_after = PersistentConfigStore::new();
        let o_after = s_after
            .boot_and_load(&mut flash, def_cfg, &mut out)
            .unwrap();
        assert_eq!(o_after.generation, 0);
        assert_eq!(
            o_after.recovery,
            od_device::storage::BootRecovery::DefaultInitial
        );
        assert_eq!(&out[..o_after.len], def_cfg);
    }

    #[test]
    fn clear_config_fault_injection_never_resurrects_obsolete_slot_in_both_orientations() {
        let mut def_buf = [0u8; 128];
        let mut v1_buf = [0u8; 128];
        let mut v2_buf = [0u8; 128];
        let mut v3_buf = [0u8; 128];
        let def_cfg = config(&mut def_buf, 400);
        let v1_cfg = config(&mut v1_buf, 500);
        let v2_cfg = config(&mut v2_buf, 600);
        let v3_cfg = config(&mut v3_buf, 800);

        #[derive(Clone, Copy)]
        enum Fault {
            ProgramStep1,
            VerifyStep1,
            ProgramStep2,
            VerifyStep2,
        }

        for slot_b_active in [false, true] {
            for fault in [
                Fault::ProgramStep1,
                Fault::VerifyStep1,
                Fault::ProgramStep2,
                Fault::VerifyStep2,
            ] {
                let mut flash = Flash::new();
                let mut out = [0u8; MAX_PERSISTED_CONFIG_LEN];

                // Commit gen 1 (Slot A).
                let mut s = PersistentConfigStore::new();
                s.boot_and_load(&mut flash, def_cfg, &mut out).unwrap();
                s.commit(&mut flash, v1_cfg).unwrap();
                s.mark_boot_healthy(&mut flash).unwrap();

                // Reboot into gen 1 (Slot A), commit gen 2 (Slot B).
                let mut s = PersistentConfigStore::new();
                s.boot_and_load(&mut flash, def_cfg, &mut out).unwrap();
                s.mark_boot_healthy(&mut flash).unwrap();
                s.commit(&mut flash, v2_cfg).unwrap();

                let (active_gen, stale_gen) = if slot_b_active {
                    (2u32, 1u32)
                } else {
                    // Reboot into gen 2 (Slot B), commit gen 3 (Slot A).
                    let mut s = PersistentConfigStore::new();
                    s.boot_and_load(&mut flash, def_cfg, &mut out).unwrap();
                    s.mark_boot_healthy(&mut flash).unwrap();
                    s.commit(&mut flash, v3_cfg).unwrap();
                    (3u32, 2u32)
                };

                let mut s_live = PersistentConfigStore::new();
                let loaded = s_live.boot_and_load(&mut flash, def_cfg, &mut out).unwrap();
                assert_eq!(loaded.generation, active_gen);
                let mut driver = OfflineEraseFlash::open(flash, &s_live).unwrap();
                driver.mark_boot_healthy_only(&mut s_live).unwrap();

                let base_programs = driver.flash.programs;
                match fault {
                    Fault::ProgramStep1 => {
                        driver.flash.fail_at = Some(base_programs + 1);
                        assert!(matches!(
                            block_on(driver.clear_config(&mut s_live)),
                            Err(Error::Flash(()))
                        ));
                    }
                    Fault::VerifyStep1 => {
                        driver.flash.ignore_program = true;
                        assert!(matches!(
                            block_on(driver.clear_config(&mut s_live)),
                            Err(Error::Verification)
                        ));
                    }
                    Fault::ProgramStep2 => {
                        driver.flash.fail_at = Some(base_programs + 2);
                        assert!(matches!(
                            block_on(driver.clear_config(&mut s_live)),
                            Err(Error::Flash(()))
                        ));
                    }
                    Fault::VerifyStep2 => {
                        // Poll once past step 1 program + yield, then ignore step 2 program
                        // so step 1 verification succeeds and step 2 fails verification.
                        let mut cx = Context::from_waker(Waker::noop());
                        {
                            let mut fut = core::pin::pin!(driver.clear_config(&mut s_live));
                            assert!(fut.as_mut().poll(&mut cx).is_pending());
                        }
                        // Re-run with a one-shot verification failure on the second write:
                        // inactive slot was already invalidated on step 1; active slot is intact.
                        driver.flash.ignore_program = true;
                        assert!(matches!(
                            block_on(driver.clear_config(&mut s_live)),
                            Err(Error::Verification)
                        ));
                    }
                }
                assert!(!driver.is_prepared());

                // Reboot after interrupted clear: MUST NEVER resurrect `stale_gen`!
                // Either active_gen remains intact, or both slots are invalid -> defaults (gen 0).
                driver.flash.fail_at = None;
                driver.flash.ignore_program = false;
                let mut s_after = PersistentConfigStore::new();
                let o_after = s_after
                    .boot_and_load(&mut driver.flash, def_cfg, &mut out)
                    .unwrap();
                assert_ne!(
                    o_after.generation, stale_gen,
                    "interrupted clear resurrected obsolete generation {stale_gen}"
                );
                assert!(o_after.generation == active_gen || o_after.generation == 0);
            }
        }
    }
}
