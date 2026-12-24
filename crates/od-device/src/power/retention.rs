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

/// Shared 16-bit magic prefix (`"OD"` = `0x4F44`) placed in bits `16..=31` of every
/// RTC retention slot header word.
pub const RTC_RETENTION_MAGIC: u16 = 0x4F44;

/// Registered RTC retention block tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RtcBlockTag {
    /// Sleep-clock plan and optional calibrated Q19 RC period ([`crate::power::clocks`]).
    ClockPlan = 1,
    /// Two-epoch RC-margin histogram and fast envelope ([`crate::rtc_margin`]).
    MarginHistogram = 2,
}

/// Validation failure returned by [`RtcRetentionSlot::validate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionError {
    /// Header magic is missing or cleared (`0` from cold boot or mid-write torn reset).
    EmptyOrTorn,
    /// Shared magic matched, but the block's `(tag, version)` did not match the caller.
    TagOrVersionMismatch,
    /// Header matched, but the independent per-block checksum failed (corruption/bit-flip).
    ChecksumMismatch,
}

/// Header word layout: `[magic: u16 (bits 16..=31) | tag: u8 (bits 8..=15) | version: u8 (bits 0..=7)]`.
#[inline]
pub const fn encode_header(tag: RtcBlockTag, version: u8) -> u32 {
    ((RTC_RETENTION_MAGIC as u32) << 16) | ((tag as u32) << 8) | (version as u32)
}

/// Independent 32-bit rotate-XOR checksum over `header` and `payload`.
///
/// Uses a non-zero salt (rejecting all-zero RAM) and a constant 5-bit rotation per word,
/// which is linearly injective over GF(2) on every single-bit flip in the header or payload
/// and executes in 1 cycle/word on RV32/Cortex-M.
#[inline]
pub const fn checksum_slot<const N: usize>(header: u32, payload: &[u32; N]) -> u32 {
    let mut acc: u32 = 0xA55A_3C96 ^ header;
    let mut i = 0usize;
    while i < N {
        acc = acc.rotate_left(5) ^ payload[i];
        i += 1;
    }
    acc
}

/// Fixed-size RTC retention slot holding `header (1 word) + payload (N words) + checksum (1 word)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtcRetentionSlot<const N: usize>;

impl<const N: usize> RtcRetentionSlot<N> {
    /// Total number of `u32` words stored in RTC RAM for a payload of `N` words.
    pub const TOTAL_WORDS: usize = N + 2;

    /// Encodes `payload` into a complete `header + payload + checksum` word array.
    pub const fn encode_to_slice(
        tag: RtcBlockTag,
        version: u8,
        payload: &[u32; N],
        out: &mut [u32],
    ) -> bool {
        if out.len() != N + 2 {
            return false;
        }
        let header = encode_header(tag, version);
        let csum = checksum_slot(header, payload);
        out[0] = header;
        let mut i = 0usize;
        while i < N {
            out[1 + i] = payload[i];
            i += 1;
        }
        out[N + 1] = csum;
        true
    }

    /// Validates a raw RTC word slice (`len == N + 2`) against the shared magic,
    /// `(tag, version)`, and independent per-block checksum.
    pub const fn validate(
        words: &[u32],
        tag: RtcBlockTag,
        version: u8,
    ) -> Result<[u32; N], RetentionError> {
        if words.len() != N + 2 {
            return Err(RetentionError::EmptyOrTorn);
        }
        let header = words[0];
        let magic = (header >> 16) as u16;
        if magic != RTC_RETENTION_MAGIC {
            return Err(RetentionError::EmptyOrTorn);
        }
        let expected_header = encode_header(tag, version);
        if header != expected_header {
            return Err(RetentionError::TagOrVersionMismatch);
        }
        let mut payload = [0u32; N];
        let mut i = 0usize;
        while i < N {
            payload[i] = words[1 + i];
            i += 1;
        }
        let expected_csum = checksum_slot(header, &payload);
        if words[N + 1] != expected_csum {
            return Err(RetentionError::ChecksumMismatch);
        }
        Ok(payload)
    }

    /// Executes the torn-write-safe commit protocol (`invalidate -> payload -> checksum -> commit`)
    /// through caller-provided `write_word(index, value)` and `fence()` hooks.
    ///
    /// Platform adapters (e.g. `od-esp32`) pass volatile RTC-RAM writes and a `SeqCst`
    /// compiler fence so the commit header (`words[0]`) is never reordered ahead of payload
    /// or checksum writes.
    pub fn write_committed<W, F>(
        tag: RtcBlockTag,
        version: u8,
        payload: &[u32; N],
        mut write_word: W,
        mut fence: F,
    ) where
        W: FnMut(usize, u32),
        F: FnMut(),
    {
        let header = encode_header(tag, version);
        let csum = checksum_slot(header, payload);

        // Phase 1: invalidate header before touching payload/checksum.
        write_word(0, 0);
        fence();

        // Phase 2: write payload words.
        let mut i = 0usize;
        while i < N {
            write_word(1 + i, payload[i]);
            i += 1;
        }

        // Phase 3: write independent checksum word.
        write_word(N + 1, csum);
        fence();

        // Phase 4: commit shared magic + tag + version last.
        write_word(0, header);
        fence();
    }
}

/// Boot-time validation summary across independent RTC retention blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootRetentionStatus {
    pub clock_valid: bool,
    pub margin_valid: bool,
}

/// Hardware-agnostic raw word bank in retained SRAM across sleep cycles
/// (e.g. ESP32 `RTC_FAST`, EFR32 `BURAM`, nRF `.uninit`, or `[u32; TOTAL]` in
/// host tests and Kani harnesses).
pub trait RtcWordStorage<const TOTAL: usize> {
    /// Reads all `TOTAL` 32-bit words from retained memory.
    fn read_words(&self) -> [u32; TOTAL];

    /// Writes a single 32-bit word at `index` (`index < TOTAL`) to retained memory.
    fn write_word(&mut self, index: usize, value: u32);

    /// Compiler/memory fence separating header invalidation, payload/checksum writes,
    /// and final header commit so the compiler never reorders the commit word early.
    #[inline]
    fn commit_fence(&mut self) {
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    }
}

impl<const TOTAL: usize> RtcWordStorage<TOTAL> for [u32; TOTAL] {
    #[inline]
    fn read_words(&self) -> [u32; TOTAL] {
        *self
    }

    #[inline]
    fn write_word(&mut self, index: usize, value: u32) {
        self[index] = value;
    }
}

impl<const N: usize> RtcRetentionSlot<N> {
    /// Validates a `TOTAL`-word [`RtcWordStorage`] slot (`TOTAL == N + 2`).
    pub fn load_from<const TOTAL: usize, S: RtcWordStorage<TOTAL>>(
        storage: &S,
        tag: RtcBlockTag,
        version: u8,
    ) -> Result<[u32; N], RetentionError> {
        let words = storage.read_words();
        Self::validate(&words, tag, version)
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
        let header = encode_header(tag, version);
        let csum = checksum_slot(header, payload);

        storage.write_word(0, 0);
        storage.commit_fence();

        let mut i = 0usize;
        while i < N {
            storage.write_word(1 + i, payload[i]);
            i += 1;
        }
        storage.write_word(N + 1, csum);
        storage.commit_fence();

        storage.write_word(0, header);
        storage.commit_fence();
    }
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
            RtcBlockTag::ClockPlan
        } else {
            RtcBlockTag::MarginHistogram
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
        let tag = RtcBlockTag::ClockPlan;
        let other_tag = RtcBlockTag::MarginHistogram;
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
                RtcBlockTag::ClockPlan,
                1,
                &old,
                &mut ram
            ));
            let mut step = 0usize;
            RtcRetentionSlot::<N>::write_committed(
                RtcBlockTag::ClockPlan,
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
                RtcRetentionSlot::<N>::validate(&ram, RtcBlockTag::ClockPlan, 1),
                Err(RetentionError::EmptyOrTorn),
                "torn write at cut={cut} must be rejected"
            );
        }

        let mut ram = [0u32; N + 2];
        RtcRetentionSlot::<N>::write_committed(
            RtcBlockTag::ClockPlan,
            1,
            &new,
            |idx, val| ram[idx] = val,
            || {},
        );
        assert_eq!(
            RtcRetentionSlot::<N>::validate(&ram, RtcBlockTag::ClockPlan, 1),
            Ok(new)
        );
    }
}
