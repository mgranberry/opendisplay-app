//! Pure, dependency-free prepared-frame cache policy kernel (`OD-170`).
//!
//! This module is the single source of truth for:
//! - [`CompatibilityKey`]: the exact set of display, palette, mapping, layout,
//!   config-revision, and image-setting inputs that govern whether a prepared
//!   upload frame may be reused. Transport/route aliases and live route budgets
//!   are intentionally excluded so switching BLE <-> LAN <-> proxy preserves
//!   compatible prepared work.
//! - [`PreparedPolicyTable`]: bounded-capacity prepared-frame storage with
//!   conditional `publish_if_current` (revision checked strictly *before*
//!   eviction), deterministic oldest-entry eviction, and target-scoped
//!   invalidation.
//!
//! Kept `core`-only so `kani --tests crates/od-bridge/src/cache_policy.rs` can
//! verify the exact production transition functions without pulling in
//! `flutter_rust_bridge` or `backtrace`.
//!
//! ## Proof assumptions
//!
//! - **Identity assumption**: Callers canonicalize every transport route alias
//!   (`ble:`, `lan:`, `proxy:`) to a unique `PhysicalTargetId` before querying
//!   or mutating this table. Distinct physical tags map to distinct `Id` values;
//!   two aliases for the same physical tag map to equal `Id` values.
//! - **Digest assumption**: `palette_digest` is the 256-bit SHA-256 provenance
//!   digest from `od_photo::DisplayPalette` and `image_settings.source_hash` +
//!   `source_len` fingerprint the source image payload. Collision resistance of
//!   those digests is assumed; all other compatibility fields are compared by
//!   exact structural equality.

/// Exact frame-layout compatibility key mirroring `od_imaging::FrameLayout`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LayoutKey {
    pub frame_split: u8,
    pub frame_scan: u8,
    pub part_width: u16,
    pub part_stride: u16,
    pub plane_invert: u8,
    pub pixel_pack: u8,
    pub row_order: u8,
}

/// Exact image-preparation settings key (all render controls + source fingerprint).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ImageSettingsKey {
    pub rotation_deg: u16,
    pub fit_mode: u8,
    pub contrast_bits: u64,
    pub exposure_bits: u32,
    pub saturation_bits: u32,
    pub tone_map_knee_bits: u32,
    pub auto_contrast: bool,
    pub gamma_bits: u64,
    pub shadow_boost_bits: u64,
    pub highlight_compress_bits: u64,
    pub vibrance_bits: u64,
    pub sharpen_bits: u64,
    pub matte_px: u16,
    pub algorithm: u8,
    pub refresh_mode: u8,
    pub source_len: u64,
    pub source_hash: u64,
    pub lab_hash: u64,
}

/// Complete compatibility key for a prepared upload frame.
///
/// Any mismatch in any field prevents cache reuse. Route/transport identity and
/// live route frame budget are deliberately absent so transport switches
/// preserve compatible prepared frames while resolving route budget at send time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompatibilityKey {
    pub width: u16,
    pub height: u16,
    pub scheme_wire: u8,
    pub drive_mode: Option<u8>,
    pub config_revision: u64,
    pub palette_digest: [u8; 32],
    pub gray4_code_map: Option<[u8; 4]>,
    pub layout: LayoutKey,
    pub image_settings: ImageSettingsKey,
}

impl CompatibilityKey {
    /// Returns `true` iff every compatibility dimension matches `other`.
    #[inline]
    pub fn matches(&self, other: &Self) -> bool {
        self == other
    }
}

/// Compatibility key trait for [`PreparedPolicyTable`].
///
/// Production code instantiates [`PreparedPolicyTable`] with [`CompatibilityKey`].
pub trait CompatKey: Eq {
    fn config_revision(&self) -> u64;
}

impl CompatKey for CompatibilityKey {
    #[inline]
    fn config_revision(&self) -> u64 {
        self.config_revision
    }
}

/// Outcome of [`PreparedPolicyTable::publish_if_current`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PublishOutcome {
    /// Published into an empty slot.
    Inserted,
    /// Replaced an existing entry for the same `job_id` in place (no eviction).
    Replaced,
    /// Evicted the oldest entry (`evicted_job_id`) to make room for this entry.
    Evicted { evicted_job_id: u64 },
    /// Rejected because the ticket's `config_revision` did not match the
    /// target's current revision; table state is completely unchanged.
    StaleRevision,
    /// Rejected because the table capacity is zero; table state is unchanged.
    CapacityZero,
}

impl PublishOutcome {
    /// Returns `true` when the prepared entry was stored in the table.
    #[inline]
    pub const fn is_published(self) -> bool {
        matches!(self, Self::Inserted | Self::Replaced | Self::Evicted { .. })
    }
}

struct PreparedSlot<Id, K, V> {
    job_id: u64,
    target_id: Id,
    key: K,
    seq: u64,
    value: V,
}

/// Bounded-capacity prepared-frame table with conditional publication and
/// deterministic oldest-entry eviction.
pub struct PreparedPolicyTable<Id, K, V, const CAP: usize> {
    slots: [Option<PreparedSlot<Id, K, V>>; CAP],
    next_seq: u64,
}

impl<Id, K, V, const CAP: usize> Default for PreparedPolicyTable<Id, K, V, CAP> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Id, K, V, const CAP: usize> PreparedPolicyTable<Id, K, V, CAP> {
    /// Creates an empty table with capacity `CAP`.
    pub fn new() -> Self {
        Self {
            slots: core::array::from_fn(|_| None),
            next_seq: 1,
        }
    }

    /// Number of currently occupied slots (`<= CAP`).
    pub fn len(&self) -> usize {
        let mut count = 0;
        let mut i = 0;
        while i < CAP {
            if self.slots[i].is_some() {
                count += 1;
            }
            i += 1;
        }
        count
    }

    /// Returns `true` when no slots are occupied.
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns `true` if any slot currently holds `job_id`.
    #[allow(dead_code)]
    pub fn contains_job(&self, job_id: u64) -> bool {
        let mut i = 0;
        while i < CAP {
            if let Some(slot) = &self.slots[i] {
                if slot.job_id == job_id {
                    return true;
                }
            }
            i += 1;
        }
        false
    }

    /// Removes the slot for `job_id`, if present.
    pub fn invalidate_job(&mut self, job_id: u64) -> bool {
        let mut i = 0;
        while i < CAP {
            if let Some(slot) = &self.slots[i] {
                if slot.job_id == job_id {
                    self.slots[i] = None;
                    return true;
                }
            }
            i += 1;
        }
        false
    }
}

impl<Id: Eq, K: CompatKey, V, const CAP: usize> PreparedPolicyTable<Id, K, V, CAP> {
    /// Looks up a prepared value iff `job_id`, `target_id`, and `expected` all match.
    pub fn lookup_matching(&self, job_id: u64, target_id: &Id, expected: &K) -> Option<&V> {
        let mut i = 0;
        while i < CAP {
            if let Some(slot) = &self.slots[i] {
                if slot.job_id == job_id && slot.target_id == *target_id && slot.key == *expected {
                    return Some(&slot.value);
                }
            }
            i += 1;
        }
        None
    }

    /// Consumes a prepared value for `job_id`.
    ///
    /// If an entry exists for `job_id`, it is always removed from the table
    /// (preventing stale job reuse), and its value is returned iff `target_id`
    /// and `expected` match.
    pub fn take_matching(&mut self, job_id: u64, target_id: &Id, expected: &K) -> Option<V> {
        let mut i = 0;
        while i < CAP {
            let is_job = match &self.slots[i] {
                Some(slot) => slot.job_id == job_id,
                None => false,
            };
            if is_job {
                let slot = self.slots[i].take()?;
                if slot.target_id == *target_id && slot.key == *expected {
                    return Some(slot.value);
                }
                return None;
            }
            i += 1;
        }
        None
    }

    /// Publishes `(job_id, target_id, key, value)` iff `key.config_revision() == current_revision`.
    ///
    /// Revision validation runs strictly *before* capacity checks or eviction so
    /// a stale publication can never overwrite newer data or evict an unrelated
    /// valid entry.
    pub fn publish_if_current(
        &mut self,
        job_id: u64,
        target_id: Id,
        key: K,
        current_revision: u64,
        value: V,
    ) -> PublishOutcome {
        if key.config_revision() != current_revision {
            return PublishOutcome::StaleRevision;
        }
        if CAP == 0 {
            return PublishOutcome::CapacityZero;
        }

        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);

        // 1) In-place replacement for the same job_id avoids evicting unrelated entries.
        let mut i = 0;
        while i < CAP {
            if let Some(slot) = &self.slots[i] {
                if slot.job_id == job_id {
                    self.slots[i] = Some(PreparedSlot {
                        job_id,
                        target_id,
                        key,
                        seq,
                        value,
                    });
                    return PublishOutcome::Replaced;
                }
            }
            i += 1;
        }

        // 2) Insert into the first vacant slot if available.
        let mut i = 0;
        while i < CAP {
            if self.slots[i].is_none() {
                self.slots[i] = Some(PreparedSlot {
                    job_id,
                    target_id,
                    key,
                    seq,
                    value,
                });
                return PublishOutcome::Inserted;
            }
            i += 1;
        }

        // 3) Table is full: deterministically evict the oldest entry (minimum `seq`).
        let mut oldest_idx = 0;
        let mut oldest_seq = match &self.slots[0] {
            Some(s) => s.seq,
            None => unreachable!(),
        };
        let mut i = 1;
        while i < CAP {
            if let Some(s) = &self.slots[i] {
                if s.seq < oldest_seq {
                    oldest_seq = s.seq;
                    oldest_idx = i;
                }
            }
            i += 1;
        }

        let evicted_job_id = match &self.slots[oldest_idx] {
            Some(s) => s.job_id,
            None => unreachable!(),
        };
        self.slots[oldest_idx] = Some(PreparedSlot {
            job_id,
            target_id,
            key,
            seq,
            value,
        });
        PublishOutcome::Evicted { evicted_job_id }
    }

    /// Removes all prepared entries belonging to `target_id`, leaving every
    /// other target's entries untouched. Returns the number of removed entries.
    pub fn invalidate_target(&mut self, target_id: &Id) -> usize {
        let mut removed = 0;
        let mut i = 0;
        while i < CAP {
            let matches_target = match &self.slots[i] {
                Some(slot) => slot.target_id == *target_id,
                None => false,
            };
            if matches_target {
                self.slots[i] = None;
                removed += 1;
            }
            i += 1;
        }
        removed
    }

    /// Inspects raw slot metadata at `idx` by value (used by proofs).
    #[cfg(kani)]
    pub fn slot_snapshot(&self, idx: usize) -> Option<(u64, Id, K, V)>
    where
        Id: Copy,
        K: Copy,
        V: Copy,
    {
        if idx >= CAP {
            return None;
        }
        match &self.slots[idx] {
            Some(s) => Some((s.job_id, s.target_id, s.key, s.value)),
            None => None,
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn any_layout() -> LayoutKey {
        LayoutKey {
            frame_split: kani::any(),
            frame_scan: kani::any(),
            part_width: kani::any(),
            part_stride: kani::any(),
            plane_invert: kani::any(),
            pixel_pack: kani::any(),
            row_order: kani::any(),
        }
    }

    fn any_image_settings() -> ImageSettingsKey {
        ImageSettingsKey {
            rotation_deg: kani::any(),
            fit_mode: kani::any(),
            contrast_bits: kani::any(),
            exposure_bits: kani::any(),
            saturation_bits: kani::any(),
            tone_map_knee_bits: kani::any(),
            auto_contrast: kani::any(),
            gamma_bits: kani::any(),
            shadow_boost_bits: kani::any(),
            highlight_compress_bits: kani::any(),
            vibrance_bits: kani::any(),
            sharpen_bits: kani::any(),
            matte_px: kani::any(),
            algorithm: kani::any(),
            refresh_mode: kani::any(),
            source_len: kani::any(),
            source_hash: kani::any(),
            lab_hash: kani::any(),
        }
    }

    /// Constructs a symbolic compatibility key with symbolic palette bytes
    /// (varying byte 0 and byte 31 keeps CBMC symex fast while remaining
    /// sound under the palette digest equality assumption).
    fn any_key() -> CompatibilityKey {
        let p0: u8 = kani::any();
        let p31: u8 = kani::any();
        let mut palette_digest = [0u8; 32];
        palette_digest[0] = p0;
        palette_digest[31] = p31;
        CompatibilityKey {
            width: kani::any(),
            height: kani::any(),
            scheme_wire: kani::any(),
            drive_mode: kani::any(),
            config_revision: kani::any(),
            palette_digest,
            gray4_code_map: kani::any(),
            layout: any_layout(),
            image_settings: any_image_settings(),
        }
    }

    /// Compact `CompatKey` for multi-slot table-mechanics proofs (stale publish,
    /// full eviction, capacity zero, reboot isolation). Full field-by-field
    /// `CompatibilityKey` equality is proved separately in
    /// `proof_compatibility_key_any_field_mismatch_prevents_reuse`.
    #[derive(Clone, Copy, Eq, PartialEq)]
    struct CompactKey {
        config_revision: u64,
        fingerprint: u16,
    }

    impl CompatKey for CompactKey {
        fn config_revision(&self) -> u64 {
            self.config_revision
        }
    }

    fn any_compact_key() -> CompactKey {
        CompactKey {
            config_revision: kani::any(),
            fingerprint: kani::any(),
        }
    }

    #[kani::proof]
    fn proof_compatibility_key_any_field_mismatch_prevents_reuse() {
        let mut table: PreparedPolicyTable<u8, CompatibilityKey, u16, 2> =
            PreparedPolicyTable::new();
        let job_id: u64 = kani::any();
        let target: u8 = kani::any();
        let base = any_key();
        let val: u16 = kani::any();

        let out = table.publish_if_current(job_id, target, base, base.config_revision, val);
        assert!(out == PublishOutcome::Inserted);

        // Lookup with a symbolic candidate key on the same physical target
        // (modeling a transport switch with preserved PhysicalTargetId).
        let candidate = any_key();
        let hit = table.lookup_matching(job_id, &target, &candidate);
        let exact = candidate.width == base.width
            && candidate.height == base.height
            && candidate.scheme_wire == base.scheme_wire
            && candidate.drive_mode == base.drive_mode
            && candidate.config_revision == base.config_revision
            && candidate.palette_digest == base.palette_digest
            && candidate.gray4_code_map == base.gray4_code_map
            && candidate.layout == base.layout
            && candidate.image_settings == base.image_settings;

        if exact {
            assert!(hit == Some(&val));
        } else {
            assert!(hit.is_none());
        }

        // Different physical target must never hit even with an identical key.
        let other_target: u8 = kani::any();
        if other_target != target {
            assert!(table
                .lookup_matching(job_id, &other_target, &base)
                .is_none());
        }

        kani::cover!(exact, "exact compatibility hit");
        kani::cover!(candidate.width != base.width, "geometry mismatch");
        kani::cover!(candidate.scheme_wire != base.scheme_wire, "scheme mismatch");
        kani::cover!(
            candidate.drive_mode != base.drive_mode,
            "drive_mode mismatch"
        );
        kani::cover!(
            candidate.config_revision != base.config_revision,
            "config_revision mismatch"
        );
        kani::cover!(
            candidate.palette_digest != base.palette_digest,
            "palette mismatch"
        );
        kani::cover!(
            candidate.gray4_code_map != base.gray4_code_map,
            "gray4_code_map mismatch"
        );
        kani::cover!(candidate.layout != base.layout, "layout mismatch");
        kani::cover!(
            candidate.image_settings != base.image_settings,
            "image_settings mismatch"
        );
    }

    #[kani::proof]
    fn proof_stale_publication_never_replaces_or_evicts_unrelated_entry() {
        let mut table: PreparedPolicyTable<u8, CompactKey, u16, 3> = PreparedPolicyTable::new();

        // Populate table to full capacity (3 entries) with distinct jobs.
        let j0: u64 = kani::any();
        let j1: u64 = kani::any();
        let j2: u64 = kani::any();
        kani::assume(j0 != j1 && j1 != j2 && j0 != j2);

        let t0: u8 = kani::any();
        let t1: u8 = kani::any();
        let t2: u8 = kani::any();

        let k0 = any_compact_key();
        let k1 = any_compact_key();
        let k2 = any_compact_key();
        let v0: u16 = kani::any();
        let v1: u16 = kani::any();
        let v2: u16 = kani::any();

        assert!(
            table.publish_if_current(j0, t0, k0, k0.config_revision, v0)
                == PublishOutcome::Inserted
        );
        assert!(
            table.publish_if_current(j1, t1, k1, k1.config_revision, v1)
                == PublishOutcome::Inserted
        );
        assert!(
            table.publish_if_current(j2, t2, k2, k2.config_revision, v2)
                == PublishOutcome::Inserted
        );
        assert!(table.len() == 3);

        // Pick an arbitrary symbolic witness slot before attempting stale publication.
        let witness_idx: usize = kani::any();
        kani::assume(witness_idx < 3);
        let (w_job, w_target, w_key, w_val) = match table.slot_snapshot(witness_idx) {
            Some(v) => v,
            None => unreachable!(),
        };

        // Attempt a stale publication (either colliding with an existing job_id or a brand new one).
        let stale_job: u64 = kani::any();
        let stale_target: u8 = kani::any();
        let stale_key = any_compact_key();
        let current_rev: u64 = kani::any();
        kani::assume(stale_key.config_revision != current_rev);
        let stale_val: u16 = kani::any();

        let outcome =
            table.publish_if_current(stale_job, stale_target, stale_key, current_rev, stale_val);
        assert!(outcome == PublishOutcome::StaleRevision);
        assert!(table.len() == 3);

        // Witness slot must be completely untouched.
        let after = table.slot_snapshot(witness_idx);
        let Some((aj, at, ak, av)) = after else {
            panic!("witness slot disappeared on stale publication");
        };
        assert!(aj == w_job);
        assert!(at == w_target);
        assert!(ak == w_key);
        assert!(av == w_val);

        kani::cover!(stale_job == w_job, "stale publish targeting existing job");
        kani::cover!(
            stale_job != j0 && stale_job != j1 && stale_job != j2,
            "stale publish on full table with new job"
        );
    }

    #[kani::proof]
    fn proof_full_eviction_preserves_newer_witness_and_bounds_capacity() {
        let mut table: PreparedPolicyTable<u8, CompactKey, u16, 2> = PreparedPolicyTable::new();

        let j0: u64 = kani::any();
        let j1: u64 = kani::any();
        kani::assume(j0 != j1);

        let t0: u8 = kani::any();
        let t1: u8 = kani::any();
        let k0 = any_compact_key();
        let k1 = any_compact_key();
        let v0: u16 = kani::any();
        let v1: u16 = kani::any();

        assert!(
            table.publish_if_current(j0, t0, k0, k0.config_revision, v0)
                == PublishOutcome::Inserted
        );
        assert!(
            table.publish_if_current(j1, t1, k1, k1.config_revision, v1)
                == PublishOutcome::Inserted
        );
        assert!(table.len() == 2);

        let j2: u64 = kani::any();
        let t2: u8 = kani::any();
        let k2 = any_compact_key();
        let v2: u16 = kani::any();

        let out = table.publish_if_current(j2, t2, k2, k2.config_revision, v2);
        assert!(table.len() == 2);

        if j2 == j0 || j2 == j1 {
            assert!(out == PublishOutcome::Replaced);
            // The other existing entry is preserved untouched.
            if j2 == j1 {
                assert!(table.lookup_matching(j0, &t0, &k0) == Some(&v0));
            } else {
                assert!(table.lookup_matching(j1, &t1, &k1) == Some(&v1));
            }
            assert!(table.lookup_matching(j2, &t2, &k2) == Some(&v2));
            kani::cover!(
                true,
                "in-place replacement without evicting unrelated entry"
            );
        } else {
            assert!(out == PublishOutcome::Evicted { evicted_job_id: j0 });
            assert!(!table.contains_job(j0));
            assert!(table.lookup_matching(j1, &t1, &k1) == Some(&v1));
            assert!(table.lookup_matching(j2, &t2, &k2) == Some(&v2));
            kani::cover!(true, "full table evicts oldest and preserves newer witness");
        }
    }

    #[kani::proof]
    fn proof_capacity_zero_never_stores_or_panics() {
        let mut table: PreparedPolicyTable<u8, CompactKey, u16, 0> = PreparedPolicyTable::new();
        let job_id: u64 = kani::any();
        let target: u8 = kani::any();
        let key = any_compact_key();
        let current_rev: u64 = kani::any();
        let val: u16 = kani::any();

        let out = table.publish_if_current(job_id, target, key, current_rev, val);
        if key.config_revision != current_rev {
            assert!(out == PublishOutcome::StaleRevision);
            kani::cover!(true, "capacity zero stale revision");
        } else {
            assert!(out == PublishOutcome::CapacityZero);
            kani::cover!(true, "capacity zero current revision");
        }
        assert!(table.len() == 0);
        assert!(table.lookup_matching(job_id, &target, &key).is_none());
        assert!(table.take_matching(job_id, &target, &key).is_none());
        assert!(table.invalidate_target(&target) == 0);
        assert!(!table.invalidate_job(job_id));
    }

    #[kani::proof]
    fn proof_reboot_invalidation_isolates_unrelated_target_witness() {
        let mut table: PreparedPolicyTable<u8, CompactKey, u16, 3> = PreparedPolicyTable::new();

        let reboot_target: u8 = kani::any();
        let other_target: u8 = kani::any();
        kani::assume(reboot_target != other_target);

        let j_r1: u64 = kani::any();
        let j_r2: u64 = kani::any();
        let j_other: u64 = kani::any();
        kani::assume(j_r1 != j_r2 && j_r1 != j_other && j_r2 != j_other);

        let k_r1 = any_compact_key();
        let k_r2 = any_compact_key();
        let k_other = any_compact_key();
        let v_r1: u16 = kani::any();
        let v_r2: u16 = kani::any();
        let v_other: u16 = kani::any();

        assert!(
            table.publish_if_current(j_r1, reboot_target, k_r1, k_r1.config_revision, v_r1)
                == PublishOutcome::Inserted
        );
        assert!(
            table.publish_if_current(
                j_other,
                other_target,
                k_other,
                k_other.config_revision,
                v_other
            ) == PublishOutcome::Inserted
        );
        assert!(
            table.publish_if_current(j_r2, reboot_target, k_r2, k_r2.config_revision, v_r2)
                == PublishOutcome::Inserted
        );

        // Reboot invalidates only `reboot_target` and bumps its revision.
        let removed = table.invalidate_target(&reboot_target);
        let post_reboot_rev = k_r1.config_revision.wrapping_add(1);
        assert!(removed == 2);
        assert!(table.len() == 1);
        assert!(table.lookup_matching(j_r1, &reboot_target, &k_r1).is_none());
        assert!(table.lookup_matching(j_r2, &reboot_target, &k_r2).is_none());

        // Unrelated target witness survives completely intact.
        assert!(table.lookup_matching(j_other, &other_target, &k_other) == Some(&v_other));

        // Any in-flight preparation with the pre-reboot revision is rejected without touching `other_target`.
        let late_job: u64 = kani::any();
        let late_val: u16 = kani::any();
        let late_out =
            table.publish_if_current(late_job, reboot_target, k_r1, post_reboot_rev, late_val);
        assert!(late_out == PublishOutcome::StaleRevision);
        assert!(table.len() == 1);
        assert!(table.lookup_matching(j_other, &other_target, &k_other) == Some(&v_other));

        kani::cover!(
            true,
            "reboot drops target entries and preserves unrelated witness"
        );
    }
}
