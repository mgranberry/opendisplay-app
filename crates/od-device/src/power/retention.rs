//! Shared RTC_FAST retention framing, shared magic, independent per-block checksums,
//! and torn-write-safe commit state machine (`OD-195`).
//!
//! Single source of truth for validating and persisting RTC-retained blocks across
//! sleep cycles. Every block shares [`RTC_RETENTION_MAGIC`] in its header word while
//! carrying its own `(tag, version)` and independent 32-bit rotate-XOR checksum.
//!
//! ## Torn-write commit protocol
//! Writes proceed in four ordered phases (enforced by [`RtcRetentionCommitPlan`]):
//! 1. **Invalidate**: write `words[0] = 0` (clears shared magic before mutating payload).
//! 2. **Payload**: write `words[1..=N]`.
//! 3. **Checksum**: write `words[N + 1] = checksum(header, payload)`.
//! 4. **Commit**: write `words[0] = header` (`magic | tag | version`) last.
//!
//! If power drops or a watchdog fires at any intermediate step (`1..=(N + 1)`),
//! `words[0]` remains `0` and boot validation deterministically rejects the torn block.

pub use miser::retention::{
    checksum_init, checksum_slot, checksum_step, RetentionError, RtcAllocator, RtcBlockTag,
    RtcSlotHandle, RtcStorable, RtcWordBank, RtcWordStorage,
};

/// Shared 16-bit magic prefix (`"OD"` = `0x4F44`) placed in bits `16..=31` of every
/// RTC retention slot header word.
pub const RTC_RETENTION_MAGIC: u16 = 0x4F44;

/// Header word layout: `[magic: u16 (bits 16..=31) | tag: u8 (bits 8..=15) | version: u8 (bits 0..=7)]`.
#[inline]
pub const fn encode_header(tag: RtcBlockTag, version: u8) -> u32 {
    miser::retention::encode_header_with_magic(RTC_RETENTION_MAGIC, tag, version)
}

/// Fixed-size RTC retention slot holding `header (1 word) + payload (N words) + checksum (1 word)`,
/// delegating torn-write-safe commit and validation to [`miser::retention::RtcRetentionSlot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtcRetentionSlot<const N: usize>;

impl<const N: usize> RtcRetentionSlot<N> {
    /// Total number of `u32` words stored in RTC RAM for a payload of `N` words.
    pub const TOTAL_WORDS: usize =
        miser::retention::RtcRetentionSlot::<N, RTC_RETENTION_MAGIC>::TOTAL_WORDS;

    /// Encodes `payload` into a complete `header + payload + checksum` word array.
    pub const fn encode_to_slice(
        tag: RtcBlockTag,
        version: u8,
        payload: &[u32; N],
        out: &mut [u32],
    ) -> bool {
        miser::retention::RtcRetentionSlot::<N, RTC_RETENTION_MAGIC>::encode_to_slice(
            tag, version, payload, out,
        )
    }

    /// Validates a raw RTC word slice (`len == N + 2`) against the shared magic,
    /// `(tag, version)`, and independent per-block checksum.
    pub const fn validate(
        words: &[u32],
        tag: RtcBlockTag,
        version: u8,
    ) -> Result<[u32; N], RetentionError> {
        miser::retention::RtcRetentionSlot::<N, RTC_RETENTION_MAGIC>::validate(words, tag, version)
    }

    /// Executes the torn-write-safe commit protocol (`invalidate -> payload -> checksum -> commit`)
    /// through caller-provided `write_word(index, value)` and `fence()` hooks.
    pub fn write_committed<W, F>(
        tag: RtcBlockTag,
        version: u8,
        payload: &[u32; N],
        write_word: W,
        fence: F,
    ) where
        W: FnMut(usize, u32),
        F: FnMut(),
    {
        miser::retention::RtcRetentionSlot::<N, RTC_RETENTION_MAGIC>::write_committed(
            tag, version, payload, write_word, fence,
        );
    }

    /// Validates a `TOTAL`-word [`RtcWordStorage`] slot (`TOTAL == N + 2`).
    pub fn load_from<const TOTAL: usize, S: RtcWordStorage<TOTAL>>(
        storage: &S,
        tag: RtcBlockTag,
        version: u8,
    ) -> Result<[u32; N], RetentionError> {
        miser::retention::RtcRetentionSlot::<N, RTC_RETENTION_MAGIC>::load_from(
            storage, tag, version,
        )
    }

    /// Commits `payload` into a `TOTAL`-word [`RtcWordStorage`] slot (`TOTAL == N + 2`)
    /// using the torn-write-safe `invalidate -> payload -> checksum -> commit` protocol.
    pub fn save_to<const TOTAL: usize, S: RtcWordStorage<TOTAL>>(
        storage: &mut S,
        tag: RtcBlockTag,
        version: u8,
        payload: &[u32; N],
    ) {
        debug_assert_eq!(TOTAL, N + 2);
        let _ = miser::retention::RtcRetentionSlot::<N, RTC_RETENTION_MAGIC>::save_to(
            storage, tag, version, payload,
        );
    }
}

/// Boot-time validation summary across independent RTC retention blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootRetentionStatus {
    pub clock_valid: bool,
    pub margin_valid: bool,
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Proves that interrupting `write_committed` after ANY intermediate step
    /// (`1..=N+1`, i.e. every possible torn write) is deterministically rejected
    /// by `validate` with `Err(EmptyOrTorn)`, even when overwriting a previously
    /// valid block!
    #[kani::proof]
    fn proof_rtc_retention_slot_torn_write_always_rejected() {
        const N: usize = 4;
        let tag = if kani::any() {
            RtcBlockTag::CLOCK_PLAN
        } else {
            RtcBlockTag::MARGIN_HISTOGRAM
        };
        let ver: u8 = kani::any();

        // Start from a previously valid committed block in RTC RAM.
        let old_payload: [u32; N] = [kani::any(), kani::any(), kani::any(), kani::any()];
        let mut ram = [0u32; N + 2];
        assert!(RtcRetentionSlot::<N>::encode_to_slice(
            tag,
            ver,
            &old_payload,
            &mut ram
        ));
        assert!(RtcRetentionSlot::<N>::validate(&ram, tag, ver) == Ok(old_payload));

        // Now overwrite with a new payload, simulating a reset/brownout after `cut` writes.
        // Total writes performed by `write_committed` = N + 3 (invalidate + N payload + csum + commit).
        let new_payload: [u32; N] = [kani::any(), kani::any(), kani::any(), kani::any()];
        let cut: usize = (kani::any::<usize>() % (N + 2)) + 1; // 1..=(N+2): every torn prefix!
        let mut step = 0usize;
        RtcRetentionSlot::<N>::write_committed(
            tag,
            ver,
            &new_payload,
            |idx, val| {
                if step < cut {
                    ram[idx] = val;
                }
                step += 1;
            },
            || {},
        );
        assert!(step == N + 3);

        // Every torn prefix (`1..=N+2`) MUST be rejected as EmptyOrTorn.
        assert!(
            RtcRetentionSlot::<N>::validate(&ram, tag, ver) == Err(RetentionError::EmptyOrTorn)
        );
        kani::cover!(cut == 1, "torn_right_after_invalidate");
        kani::cover!(cut == N + 2, "torn_right_before_commit");
    }

    /// Proves round-trip fidelity, tag/version isolation, all-zero rejection, and
    /// 100% single-bit-flip detection across every word (header, payload, checksum).
    #[kani::proof]
    fn proof_rtc_retention_slot_roundtrip_tag_isolation_and_bitflip_rejection() {
        const N: usize = 4;
        let tag = RtcBlockTag::CLOCK_PLAN;
        let other_tag = RtcBlockTag::MARGIN_HISTOGRAM;
        let ver: u8 = kani::any();
        let payload: [u32; N] = [kani::any(), kani::any(), kani::any(), kani::any()];

        // Cold-boot zeros rejected.
        let zeros = [0u32; N + 2];
        assert!(
            RtcRetentionSlot::<N>::validate(&zeros, tag, ver) == Err(RetentionError::EmptyOrTorn)
        );

        // Full commit succeeds and round-trips exactly.
        let mut ram = [0u32; N + 2];
        RtcRetentionSlot::<N>::write_committed(
            tag,
            ver,
            &payload,
            |idx, val| ram[idx] = val,
            || {},
        );
        assert!(RtcRetentionSlot::<N>::validate(&ram, tag, ver) == Ok(payload));

        // Wrong tag or wrong version rejected with TagOrVersionMismatch.
        assert!(
            RtcRetentionSlot::<N>::validate(&ram, other_tag, ver)
                == Err(RetentionError::TagOrVersionMismatch)
        );
        assert!(
            RtcRetentionSlot::<N>::validate(&ram, tag, ver.wrapping_add(1))
                == Err(RetentionError::TagOrVersionMismatch)
        );

        // Any single-bit flip in any word (header, payload, or checksum) is rejected.
        let word_idx: usize = kani::any::<usize>() % (N + 2);
        let bit: u32 = kani::any::<u32>() % 32;
        ram[word_idx] ^= 1u32 << bit;
        let res = RtcRetentionSlot::<N>::validate(&ram, tag, ver);
        assert!(res.is_err());
        if word_idx == 0 {
            if bit >= 16 {
                assert!(res == Err(RetentionError::EmptyOrTorn));
                kani::cover!(true, "flip_magic_rejected");
            } else {
                assert!(res == Err(RetentionError::TagOrVersionMismatch));
                kani::cover!(true, "flip_tag_or_ver_rejected");
            }
        } else {
            assert!(res == Err(RetentionError::ChecksumMismatch));
            kani::cover!(word_idx <= N, "flip_payload_rejected");
            kani::cover!(word_idx == N + 1, "flip_checksum_rejected");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_protocol_rejects_every_torn_prefix_and_accepts_full_commit() {
        const N: usize = 3;
        let old = [0x1111_2222, 0x3333_4444, 0x5555_6666];
        let new = [0xAAAA_BBBB, 0xCCCC_DDDD, 0xEEEE_FFFF];

        for cut in 1..=(N + 2) {
            let mut ram = [0u32; N + 2];
            assert!(RtcRetentionSlot::<N>::encode_to_slice(
                RtcBlockTag::CLOCK_PLAN,
                1,
                &old,
                &mut ram
            ));
            let mut step = 0usize;
            RtcRetentionSlot::<N>::write_committed(
                RtcBlockTag::CLOCK_PLAN,
                1,
                &new,
                |idx, val| {
                    if step < cut {
                        ram[idx] = val;
                    }
                    step += 1;
                },
                || {},
            );
            assert_eq!(
                RtcRetentionSlot::<N>::validate(&ram, RtcBlockTag::CLOCK_PLAN, 1),
                Err(RetentionError::EmptyOrTorn),
                "torn write at cut={cut} must be rejected"
            );
        }

        let mut ram = [0u32; N + 2];
        RtcRetentionSlot::<N>::write_committed(
            RtcBlockTag::CLOCK_PLAN,
            1,
            &new,
            |idx, val| ram[idx] = val,
            || {},
        );
        assert_eq!(
            RtcRetentionSlot::<N>::validate(&ram, RtcBlockTag::CLOCK_PLAN, 1),
            Ok(new)
        );
    }
}
