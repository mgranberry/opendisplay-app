//! Persistent `ODBN` bond records and 2-sector A/B copy-forward journal (`ODB2`).
//!
//! Each 4 KiB bond sector holds a 16-byte `ODB2` header followed by `85` fixed
//! 48-byte `ODBN` records (`16 + 85 * 48 = 4,096` bytes exact). Normal pairings
//! append a single 48-byte record without erasing flash. When a sector fills,
//! live deduplicated bonds (up to [`MAX_PERSISTED_BONDS`], ordered by recency
//! so daily-driver peers survive eviction) are copied forward to the standby
//! sector, committed with a 4-byte `"DONE"` marker, and only then is the full
//! sector erased — eliminating the single-sector power-loss window.
//!
//! Legacy single-record sectors (starting with `"ODBN"` at offset 0 of sector 0)
//! are read seamlessly as generation 0 and upgraded to `"ODB2"` generation 1 on
//! the next save.
use od_proto::config::config_crc;

pub const BOND_RECORD_LEN: usize = 48;
pub const BOND_HEADER_LEN: usize = 16;
pub const BOND_SECTOR_SIZE: usize = 4096;
pub const BOND_SLOTS_PER_SECTOR: usize = (BOND_SECTOR_SIZE - BOND_HEADER_LEN) / BOND_RECORD_LEN;
/// Maximum simultaneous bonded peers persisted and restored (within TrouBLE's default 10-bond table).
pub const MAX_PERSISTED_BONDS: usize = 8;

/// Bounded list of deduplicated persisted bonds, ordered oldest/LRU (`0`) to most-recent (`len - 1`).
pub type BondList = heapless::Vec<crate::BondInformation, MAX_PERSISTED_BONDS>;

const BOND_MAGIC: [u8; 4] = *b"ODBN";
const SECTOR_MAGIC: [u8; 4] = *b"ODB2";
const COMMIT_MARKER: [u8; 4] = *b"DONE";
const COMMIT_MARKER_OFFSET: usize = 12;

const _: () = {
    assert!(BOND_HEADER_LEN + BOND_SLOTS_PER_SECTOR * BOND_RECORD_LEN == BOND_SECTOR_SIZE);
    assert!(BOND_RECORD_LEN.is_multiple_of(4));
    assert!(BOND_HEADER_LEN.is_multiple_of(4));
    assert!(COMMIT_MARKER_OFFSET.is_multiple_of(4));
};

/// Lightweight in-RAM recency tracker (oldest -> most recently used) updated on
/// encrypted reconnects and pairings so copy-forward compaction evicts the
/// least-recently-used peer rather than an active daily-driver peer.
#[derive(Default)]
pub struct BondRecency {
    order: heapless::Vec<crate::Identity, MAX_PERSISTED_BONDS>,
}

impl BondRecency {
    pub const fn new() -> Self {
        Self {
            order: heapless::Vec::new(),
        }
    }

    /// Seed recency order from a loaded [`BondList`] (oldest -> newest).
    pub fn seed_from(&mut self, bonds: &[crate::BondInformation]) {
        self.order.clear();
        for bond in bonds {
            self.record_used(&bond.identity);
        }
    }

    /// Mark `identity` as most-recently-used (in RAM only; zero flash writes).
    pub fn record_used(&mut self, identity: &crate::Identity) {
        if let Some(pos) = self
            .order
            .iter()
            .position(|existing| identity.match_identity(existing))
        {
            let entry = self.order.remove(pos);
            let _ = self.order.push(entry);
            return;
        }
        if self.order.is_full() {
            let _ = self.order.remove(0);
        }
        let _ = self.order.push(*identity);
    }
}

/// Insert or update `item` in a bounded MRU list, deduplicating with `same` and evicting
/// index `0` (LRU) when full.
fn merge_mru<T, const CAP: usize>(
    list: &mut heapless::Vec<T, CAP>,
    item: T,
    same: impl Fn(&T, &T) -> bool,
) {
    let mut found = None;
    let mut i = 0;
    while i < list.len() {
        if same(&item, &list[i]) {
            found = Some(i);
            break;
        }
        i += 1;
    }
    if let Some(pos) = found {
        list[pos] = item;
        let mut k = pos;
        while k + 1 < list.len() {
            list.swap(k, k + 1);
            k += 1;
        }
        return;
    }
    if list.is_full() && CAP > 0 {
        let mut k = 0;
        while k + 1 < list.len() {
            list.swap(k, k + 1);
            k += 1;
        }
        list[CAP - 1] = item;
        return;
    }
    let _ = list.push(item);
}

/// Reorder `list` so items matching entries in `recency` (ordered oldest -> MRU) sit at
/// the back in ascending recency order, preserving relative order among untracked items.
fn apply_mru_order<T: Clone, K, const CAP: usize>(
    list: &mut heapless::Vec<T, CAP>,
    recency: &[K],
    matches: impl Fn(&T, &K) -> bool,
) {
    let mut ordered: heapless::Vec<T, CAP> = heapless::Vec::new();
    for item in list.iter() {
        if !recency.iter().any(|key| matches(item, key)) {
            let _ = ordered.push(item.clone());
        }
    }
    for key in recency {
        if let Some(item) = list.iter().find(|item| matches(item, key)) {
            let _ = ordered.push(item.clone());
        }
    }
    *list = ordered;
}

/// Insert or update `bond` in `bonds` (deduplicated by `Identity::match_identity`),
/// moving it to the most-recent end and evicting index 0 (LRU) if already full.
pub fn merge_bond(bonds: &mut BondList, bond: crate::BondInformation) {
    merge_mru(bonds, bond, |a, b| a.identity.match_identity(&b.identity));
}

/// Reorder `bonds` so peers tracked as recently used in `recency` sit at the
/// back (most-recently-used, highest survival priority on eviction), preserving
/// relative flash order among untracked peers.
pub fn apply_recency(bonds: &mut BondList, recency: &BondRecency) {
    apply_mru_order(bonds, &recency.order, |bond, id| {
        bond.identity.match_identity(id)
    });
}

pub fn encode_bond_record(bond: &crate::BondInformation) -> [u8; BOND_RECORD_LEN] {
    let mut buf = [0u8; BOND_RECORD_LEN];
    buf[..4].copy_from_slice(&BOND_MAGIC);
    buf[4..20].copy_from_slice(&bond.ltk.0.to_le_bytes());
    buf[20] = bond.identity.addr.kind.as_raw();
    buf[21..27].copy_from_slice(bond.identity.addr.addr.raw());
    if let Some(irk) = bond.identity.irk {
        buf[27] = 1;
        buf[28..44].copy_from_slice(&irk.0.get().to_le_bytes());
    }
    buf[44] = match bond.security_level {
        crate::SecurityLevel::NoEncryption => 0,
        crate::SecurityLevel::Encrypted => 1,
        crate::SecurityLevel::EncryptedAuthenticated => 2,
    };
    buf[45] = u8::from(bond.is_bonded);
    let crc = config_crc(&buf[..46]).expect("fixed record includes CRC prefix");
    buf[46..48].copy_from_slice(&crc.to_le_bytes());
    buf
}

pub fn decode_bond_record(buf: &[u8; BOND_RECORD_LEN]) -> Option<crate::BondInformation> {
    if buf[..4] != BOND_MAGIC {
        return None;
    }
    let expected = u16::from_le_bytes([buf[46], buf[47]]);
    if config_crc(&buf[..46]).ok()? != expected {
        return None;
    }
    let ltk = crate::LongTermKey(u128::from_le_bytes(buf[4..20].try_into().ok()?));
    let kind = crate::AddrKind::new(buf[20]);
    let mut raw = [0u8; 6];
    raw.copy_from_slice(&buf[21..27]);
    let irk = if buf[27] == 1 {
        let val = core::num::NonZeroU128::new(u128::from_le_bytes(buf[28..44].try_into().ok()?))?;
        Some(crate::IdentityResolvingKey(val))
    } else {
        None
    };
    let security_level = match buf[44] {
        1 => crate::SecurityLevel::Encrypted,
        2 => crate::SecurityLevel::EncryptedAuthenticated,
        _ => crate::SecurityLevel::NoEncryption,
    };
    let is_bonded = buf[45] != 0;
    Some(crate::BondInformation::new(
        crate::Identity {
            addr: crate::Address::new(kind, crate::BdAddr::new(raw)),
            irk,
        },
        ltk,
        security_level,
        is_bonded,
    ))
}

fn encode_sector_header_prefix(generation: u32) -> [u8; COMMIT_MARKER_OFFSET] {
    let mut hdr = [0u8; COMMIT_MARKER_OFFSET];
    hdr[..4].copy_from_slice(&SECTOR_MAGIC);
    hdr[4..8].copy_from_slice(&generation.to_le_bytes());
    hdr[8..10].copy_from_slice(&0u16.to_le_bytes());
    let crc = config_crc(&hdr[..10]).expect("header prefix includes CRC prefix");
    hdr[10..12].copy_from_slice(&crc.to_le_bytes());
    hdr
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SectorState {
    EmptyOrInvalid,
    Legacy,
    Committed { generation: u32 },
}

fn decode_sector_header(hdr: &[u8; BOND_HEADER_LEN]) -> SectorState {
    if hdr[..4] == SECTOR_MAGIC {
        if hdr[COMMIT_MARKER_OFFSET..BOND_HEADER_LEN] != COMMIT_MARKER {
            return SectorState::EmptyOrInvalid;
        }
        let expected = u16::from_le_bytes([hdr[10], hdr[11]]);
        if config_crc(&hdr[..10]).ok() == Some(expected) {
            let generation = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
            if generation != 0 {
                return SectorState::Committed { generation };
            }
        }
        return SectorState::EmptyOrInvalid;
    }
    if hdr[..4] == BOND_MAGIC {
        return SectorState::Legacy;
    }
    SectorState::EmptyOrInvalid
}

/// Compare two committed sector generations with wrapping 32-bit half-range semantics.
fn generation_newer(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

fn select_active_sector(s0: SectorState, s1: SectorState) -> Option<(u8, SectorState)> {
    match (s0, s1) {
        (SectorState::Committed { generation: g0 }, SectorState::Committed { generation: g1 }) => {
            if generation_newer(g1, g0) {
                Some((1, s1))
            } else {
                Some((0, s0))
            }
        }
        (SectorState::Committed { .. }, _) => Some((0, s0)),
        (_, SectorState::Committed { .. }) => Some((1, s1)),
        (SectorState::Legacy, _) => Some((0, s0)),
        (_, SectorState::Legacy) => Some((1, s1)),
        (SectorState::EmptyOrInvalid, SectorState::EmptyOrInvalid) => None,
    }
}

async fn probe_sector<S: crate::AsyncBondSector>(sector: &mut S, idx: u8) -> SectorState {
    let mut hdr = [0u8; BOND_HEADER_LEN];
    if sector.read_bond_at(idx, 0, &mut hdr).await.is_err() {
        return SectorState::EmptyOrInvalid;
    }
    decode_sector_header(&hdr)
}

async fn scan_sector<S: crate::AsyncBondSector>(
    sector: &mut S,
    idx: u8,
    state: SectorState,
) -> Result<(BondList, usize), S::Error> {
    let slot_base = match state {
        SectorState::Committed { .. } => BOND_HEADER_LEN,
        SectorState::Legacy => 0,
        SectorState::EmptyOrInvalid => return Ok((BondList::new(), 0)),
    };
    let mut bonds = BondList::new();
    let mut next_slot = 0usize;
    let mut buf = [0u8; BOND_RECORD_LEN];
    for i in 0..BOND_SLOTS_PER_SECTOR {
        let offset = slot_base + i * BOND_RECORD_LEN;
        sector.read_bond_at(idx, offset, &mut buf).await?;
        if buf == [0xFF; BOND_RECORD_LEN] {
            continue;
        }
        next_slot = i + 1;
        if let Some(bond) = decode_bond_record(&buf) {
            merge_bond(&mut bonds, bond);
        }
    }
    Ok((bonds, next_slot))
}

/// Load and decode all persisted `ODBN` bond records from an async 1- or 2-sector backend,
/// ordered oldest -> newest (up to [`MAX_PERSISTED_BONDS`]).
pub async fn load_bond_records<S: crate::AsyncBondSector>(sector: &mut S) -> BondList {
    let s0 = probe_sector(sector, 0).await;
    let s1 = if sector.sector_count() >= 2 {
        probe_sector(sector, 1).await
    } else {
        SectorState::EmptyOrInvalid
    };
    let Some((active_idx, active_state)) = select_active_sector(s0, s1) else {
        return BondList::new();
    };
    scan_sector(sector, active_idx, active_state)
        .await
        .map_or_else(|_| BondList::new(), |(bonds, _)| bonds)
}

/// Persist a newly paired BLE bond into an async 1- or 2-sector bond journal.
///
/// - When the active `ODB2` sector has free slots (`next_slot < 85`), appends a
///   single 48-byte `ODBN` record without erasing flash.
/// - When the active sector is full (or upgrading from legacy single-record
///   `ODBN` / blank flash), copies forward the deduplicated live set (applying
///   `recency` so active daily-driver peers survive eviction) into the standby
///   sector, commits it with `"DONE"`, and only then erases the old sector.
/// - Rechecks `allow_write` before starting and inside every flash program/erase
///   call so power drops during async lock waits abort cleanly with
///   [`crate::ConfigCommitError::Busy`].
pub async fn save_bond_record<S: crate::AsyncBondSector>(
    sector: &mut S,
    bond: &crate::BondInformation,
    recency: Option<&BondRecency>,
    allow_write: impl Fn() -> bool,
) -> Result<(), crate::ConfigCommitError> {
    if !allow_write() {
        return Err(crate::ConfigCommitError::Busy);
    }

    let count = sector.sector_count();
    let s0 = probe_sector(sector, 0).await;
    let s1 = if count >= 2 {
        probe_sector(sector, 1).await
    } else {
        SectorState::EmptyOrInvalid
    };
    let active = select_active_sector(s0, s1);

    // Fast path: active sector is committed ODB2 and has an erased slot -> append without erase.
    if let Some((active_idx, SectorState::Committed { generation })) = active {
        let (mut bonds, next_slot) =
            scan_sector(sector, active_idx, SectorState::Committed { generation })
                .await
                .map_err(|_| crate::ConfigCommitError::Failed)?;
        if next_slot < BOND_SLOTS_PER_SECTOR {
            let record = encode_bond_record(bond);
            let offset = BOND_HEADER_LEN + next_slot * BOND_RECORD_LEN;
            return sector
                .program_bond_at(active_idx, offset, &record, &allow_write)
                .await;
        }
        // Active sector is full -> copy-forward compaction!
        if let Some(rec) = recency {
            apply_recency(&mut bonds, rec);
        }
        merge_bond(&mut bonds, bond.clone());
        let target_idx = if count >= 2 { 1 - active_idx } else { 0 };
        let new_gen = generation.wrapping_add(1).max(1);
        return write_compacted_sector(
            sector,
            target_idx,
            (count >= 2).then_some(active_idx),
            new_gen,
            &bonds,
            &allow_write,
        )
        .await;
    }

    // Legacy single-record upgrade or fresh blank flash -> write compacted ODB2 generation 1.
    let (mut bonds, old_idx) = match active {
        Some((idx, SectorState::Legacy)) => {
            let (b, _) = scan_sector(sector, idx, SectorState::Legacy)
                .await
                .map_err(|_| crate::ConfigCommitError::Failed)?;
            (b, Some(idx))
        }
        _ => (BondList::new(), None),
    };
    if let Some(rec) = recency {
        apply_recency(&mut bonds, rec);
    }
    merge_bond(&mut bonds, bond.clone());
    let target_idx = match (count >= 2, old_idx) {
        (true, Some(old)) => 1 - old,
        _ => 0,
    };
    let erase_old = if count >= 2 { old_idx } else { None };
    write_compacted_sector(sector, target_idx, erase_old, 1, &bonds, &allow_write).await
}

async fn write_compacted_sector<S: crate::AsyncBondSector>(
    sector: &mut S,
    target_idx: u8,
    old_idx: Option<u8>,
    new_gen: u32,
    bonds: &BondList,
    allow_write: &impl Fn() -> bool,
) -> Result<(), crate::ConfigCommitError> {
    // 1. Erase target standby sector (old sector remains 100% intact if power drops here).
    sector.erase_bond_sector(target_idx, allow_write).await?;
    // 2. Write ODB2 header prefix [0..12], leaving [12..16] erased (0xFF) until records are durable.
    let hdr_prefix = encode_sector_header_prefix(new_gen);
    sector
        .program_bond_at(target_idx, 0, &hdr_prefix, allow_write)
        .await?;
    // 3. Write all surviving ODBN records sequentially at 16 + i * 48.
    for (i, bond) in bonds.iter().enumerate() {
        let record = encode_bond_record(bond);
        let offset = BOND_HEADER_LEN + i * BOND_RECORD_LEN;
        sector
            .program_bond_at(target_idx, offset, &record, allow_write)
            .await?;
    }
    // 4. Commit target sector atomically by writing "DONE" at [12..16].
    sector
        .program_bond_at(
            target_idx,
            COMMIT_MARKER_OFFSET,
            &COMMIT_MARKER,
            allow_write,
        )
        .await?;
    // 5. Erase old full sector now that target_idx is durably committed (best-effort on power drop;
    //    even if skipped, target_idx has strictly higher generation and wins on next boot).
    if let Some(old) = old_idx {
        if old != target_idx {
            let _ = sector.erase_bond_sector(old, allow_write).await;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AddrKind, Address, BdAddr, BondInformation, Identity, IdentityResolvingKey, LongTermKey,
        SecurityLevel,
    };
    use core::num::NonZeroU128;

    fn test_bond(id: u8, ltk: u128) -> BondInformation {
        BondInformation::new(
            Identity {
                addr: Address::new(AddrKind::new(1), BdAddr::new([id, 2, 3, 4, 5, 6])),
                irk: None,
            },
            LongTermKey(ltk),
            SecurityLevel::EncryptedAuthenticated,
            true,
        )
    }

    #[test]
    fn persisted_bonds_round_trip_and_reject_corruption() {
        for irk in [None, NonZeroU128::new(123).map(IdentityResolvingKey)] {
            let bond = BondInformation::new(
                Identity {
                    addr: Address::new(AddrKind::new(1), BdAddr::new([1, 2, 3, 4, 5, 6])),
                    irk,
                },
                LongTermKey(42),
                SecurityLevel::EncryptedAuthenticated,
                true,
            );
            let record = encode_bond_record(&bond);
            assert_eq!(&record[..4], b"ODBN");
            assert_eq!(&record[20..27], &[1, 1, 2, 3, 4, 5, 6]);
            assert_eq!(record[27], u8::from(irk.is_some()));
            assert_eq!(&record[44..46], &[2, 1]);
            let loaded = decode_bond_record(&record).unwrap();
            assert_eq!(encode_bond_record(&loaded), record);
            for index in 0..record.len() {
                let mut damaged = record;
                damaged[index] ^= 1;
                assert!(decode_bond_record(&damaged).is_none());
            }
        }
    }

    #[test]
    fn recency_protects_daily_driver_peer_during_eviction() {
        let mut bonds = BondList::new();
        let mut recency = BondRecency::new();
        for id in 1..=(MAX_PERSISTED_BONDS as u8) {
            let b = test_bond(id, u128::from(id));
            recency.record_used(&b.identity);
            merge_bond(&mut bonds, b);
        }
        // Peer 1 reconnects (daily driver phone) -> bumped to MRU.
        recency.record_used(&test_bond(1, 1).identity);
        apply_recency(&mut bonds, &recency);
        // Now Peer 9 arrives -> Peer 2 (LRU) is evicted, Peer 1 survives!
        merge_bond(&mut bonds, test_bond(9, 9));
        assert_eq!(bonds.len(), MAX_PERSISTED_BONDS);
        assert!(bonds.iter().any(|b| b.identity.addr.addr.raw()[0] == 1));
        assert!(!bonds.iter().any(|b| b.identity.addr.addr.raw()[0] == 2));
        assert!(bonds.iter().any(|b| b.identity.addr.addr.raw()[0] == 9));
    }

    #[test]
    fn sector_header_requires_done_commit_marker_and_selects_newer_generation() {
        let mut hdr = [0xFFu8; BOND_HEADER_LEN];
        hdr[..COMMIT_MARKER_OFFSET].copy_from_slice(&encode_sector_header_prefix(7));
        // Uncommitted header (missing "DONE") is rejected.
        assert_eq!(decode_sector_header(&hdr), SectorState::EmptyOrInvalid);
        hdr[COMMIT_MARKER_OFFSET..].copy_from_slice(&COMMIT_MARKER);
        assert_eq!(
            decode_sector_header(&hdr),
            SectorState::Committed { generation: 7 }
        );
        assert_eq!(
            select_active_sector(
                SectorState::Committed { generation: 7 },
                SectorState::Committed { generation: 8 },
            ),
            Some((1, SectorState::Committed { generation: 8 }))
        );
        assert_eq!(
            select_active_sector(
                SectorState::Legacy,
                SectorState::Committed { generation: 1 },
            ),
            Some((1, SectorState::Committed { generation: 1 }))
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(12)]
    fn proof_ab_sector_selection_commit_marker_and_generation_order() {
        let g0: u32 = kani::any();
        kani::assume(g0 >= 1 && g0 < u32::MAX - 1);
        let g1 = g0.wrapping_add(1);
        let committed_1: bool = kani::any();

        // Sector 0: committed ODB2 gen g0
        let mut hdr0 = [0xFFu8; BOND_HEADER_LEN];
        hdr0[..COMMIT_MARKER_OFFSET].copy_from_slice(&encode_sector_header_prefix(g0));
        hdr0[COMMIT_MARKER_OFFSET..].copy_from_slice(&COMMIT_MARKER);
        let s0 = decode_sector_header(&hdr0);
        assert!(s0 == SectorState::Committed { generation: g0 });

        // Sector 1: copy-forward target gen g1, either mid-write (no DONE) or committed (DONE)
        let mut hdr1 = [0xFFu8; BOND_HEADER_LEN];
        hdr1[..COMMIT_MARKER_OFFSET].copy_from_slice(&encode_sector_header_prefix(g1));
        if committed_1 {
            hdr1[COMMIT_MARKER_OFFSET..].copy_from_slice(&COMMIT_MARKER);
        }
        let s1 = decode_sector_header(&hdr1);

        let chosen = select_active_sector(s0, s1);
        if committed_1 {
            assert!(s1 == SectorState::Committed { generation: g1 });
            assert!(chosen == Some((1, SectorState::Committed { generation: g1 })));
        } else {
            assert!(s1 == SectorState::EmptyOrInvalid);
            assert!(chosen == Some((0, SectorState::Committed { generation: g0 })));
        }

        // Committed ODB2 always supersedes Legacy ODBN regardless of slot order.
        assert!(
            select_active_sector(
                SectorState::Legacy,
                SectorState::Committed { generation: 1 }
            ) == Some((1, SectorState::Committed { generation: 1 }))
        );
        kani::cover!(committed_1);
        kani::cover!(!committed_1);
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn proof_bond_merge_and_lru_eviction_preserves_mru_peer() {
        const CAP: usize = 4;
        let mut bonds: heapless::Vec<u8, CAP> = heapless::Vec::new();
        let mut recency: heapless::Vec<u8, CAP> = heapless::Vec::new();
        let mut id = 1u8;
        while id <= CAP as u8 {
            merge_mru(&mut recency, id, |a, b| a == b);
            merge_mru(&mut bonds, id, |a, b| a == b);
            id += 1;
        }
        assert!(bonds.len() == CAP);

        // Symbolically bump any existing peer `bumped_id` (1..=CAP) as recently used.
        let bumped_id: u8 = kani::any();
        kani::assume(bumped_id >= 1 && bumped_id <= CAP as u8);
        merge_mru(&mut recency, bumped_id, |a, b| a == b);
        apply_mru_order(&mut bonds, &recency, |a, b| a == b);

        // Insert a brand-new peer -> triggers LRU eviction.
        merge_mru(&mut bonds, 99u8, |a, b| a == b);
        assert!(bonds.len() == CAP);

        // The bumped peer MUST survive, 99 MUST be at MRU, and no duplicates exist.
        let mut found_bumped = false;
        let mut i = 0usize;
        while i < bonds.len() {
            if bonds[i] == bumped_id {
                found_bumped = true;
            }
            let mut j = i + 1;
            while j < bonds.len() {
                assert!(bonds[i] != bonds[j]);
                j += 1;
            }
            i += 1;
        }
        assert!(found_bumped);
        assert!(bonds[CAP - 1] == 99);
        let expected_evicted = if bumped_id == 1 { 2u8 } else { 1u8 };
        let mut k = 0usize;
        while k < bonds.len() {
            assert!(bonds[k] != expected_evicted);
            k += 1;
        }
        kani::cover!(bumped_id == 1);
        kani::cover!(bumped_id == 3);
    }
}
