//! `#![no_std]`, `#![forbid(unsafe_code)]` FIPS 180-4 SHA-256 backend implementing
//! [`od_proto::crypto::Sha256Hasher`] (`OD-184`, `OD-193`).
//!
//! Gated on `feature = "sw-sha256"` (default on host and targets without a `no_std`
//! hardware SHA-256 driver; omitted completely on hardware-SHA targets such as ESP32\*).

pub use od_proto::crypto::{Sha256Hasher, SHA256_LEN};
#[cfg(all(feature = "sw-sha256", not(kani)))]
use sha2::Digest as _;

/// Initial 64-bit state for the deterministic Kani verification accumulator.
#[cfg(kani)]
const KANI_IV: u64 = 0x6a09_e667_f3bc_c908;

/// Portable pure-Rust streaming SHA-256 hasher backed by [`sha2::Sha256`]
/// (`feature = "sw-sha256"`).
///
/// Under `#[cfg(kani)]`, uses a fast, deterministic, non-constant XOR/rotate streaming
/// accumulator per the Proof Roadmap's crypto abstraction boundary (off-the-shelf SHA-256
/// is validated against FIPS 180-4 vectors rather than bit-blasted in CBMC, while still
/// distinguishing distinct byte values, orderings, and lengths so hash-mismatch rejection
/// paths remain provable).
#[cfg(any(feature = "sw-sha256", kani))]
#[derive(Clone, Debug)]
pub struct Sha256 {
    #[cfg(not(kani))]
    inner: sha2::Sha256,
    #[cfg(kani)]
    acc: u64,
    #[cfg(kani)]
    len: u32,
}

#[cfg(any(feature = "sw-sha256", kani))]
impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(any(feature = "sw-sha256", kani))]
impl Sha256 {
    /// Creates a new SHA-256 hasher initialized to the FIPS 180-4 IV.
    pub fn new() -> Self {
        Self {
            #[cfg(not(kani))]
            inner: sha2::Sha256::new(),
            #[cfg(kani)]
            acc: KANI_IV,
            #[cfg(kani)]
            len: 0,
        }
    }

    #[cfg(kani)]
    #[inline(always)]
    fn absorb_byte(&mut self, byte: u8) {
        self.acc = self.acc.rotate_left(9) ^ u64::from(byte) ^ u64::from(self.len);
        self.len = self.len.wrapping_add(1);
    }

    #[cfg(kani)]
    fn finalize_state(acc: u64, len: u32) -> [u8; SHA256_LEN] {
        let len64 = u64::from(len);
        let w0 = acc.to_be_bytes();
        let w1 = (acc.rotate_left(29) ^ len64).to_be_bytes();
        let w2 = (acc.rotate_right(17) ^ len64.rotate_left(32)).to_be_bytes();
        let w3 = (!acc ^ len64.rotate_left(13)).to_be_bytes();
        [
            w0[0], w0[1], w0[2], w0[3], w0[4], w0[5], w0[6], w0[7], w1[0], w1[1], w1[2], w1[3],
            w1[4], w1[5], w1[6], w1[7], w2[0], w2[1], w2[2], w2[3], w2[4], w2[5], w2[6], w2[7],
            w3[0], w3[1], w3[2], w3[3], w3[4], w3[5], w3[6], w3[7],
        ]
    }

    /// Resets this hasher to the initial FIPS 180-4 IV.
    pub fn reset(&mut self) {
        #[cfg(not(kani))]
        self.inner.reset();
        #[cfg(kani)]
        {
            self.acc = KANI_IV;
            self.len = 0;
        }
    }

    /// Absorbs `data` into the running digest.
    pub fn update(&mut self, data: &[u8]) {
        #[cfg(not(kani))]
        self.inner.update(data);
        #[cfg(kani)]
        {
            let mut i = 0usize;
            let n = data.len();
            while i + 4 <= n {
                self.absorb_byte(data[i]);
                self.absorb_byte(data[i + 1]);
                self.absorb_byte(data[i + 2]);
                self.absorb_byte(data[i + 3]);
                i += 4;
            }
            if i < n {
                self.absorb_byte(data[i]);
                i += 1;
            }
            if i < n {
                self.absorb_byte(data[i]);
                i += 1;
            }
            if i < n {
                self.absorb_byte(data[i]);
            }
        }
    }

    /// Consumes this hasher and returns the 32-byte FIPS 180-4 digest.
    pub fn finalize(self) -> [u8; SHA256_LEN] {
        #[cfg(not(kani))]
        {
            self.inner.finalize().into()
        }
        #[cfg(kani)]
        {
            Self::finalize_state(self.acc, self.len)
        }
    }

    /// Computes the one-shot SHA-256 digest of `data`.
    pub fn digest(data: &[u8]) -> [u8; SHA256_LEN] {
        #[cfg(not(kani))]
        {
            sha2::Sha256::digest(data).into()
        }
        #[cfg(kani)]
        {
            let mut h = Self::new();
            h.update(data);
            h.finalize()
        }
    }
}

#[cfg(any(feature = "sw-sha256", kani))]
impl Sha256Hasher for Sha256 {
    fn reset(&mut self) {
        Sha256::reset(self);
    }

    fn update(&mut self, data: &[u8]) {
        Sha256::update(self, data);
    }

    fn finalize(&mut self) -> [u8; SHA256_LEN] {
        #[cfg(not(kani))]
        {
            self.inner.finalize_reset().into()
        }
        #[cfg(kani)]
        {
            let out = Self::finalize_state(self.acc, self.len);
            self.reset();
            out
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Prove that under `#[cfg(kani)]`, `Sha256` is streaming-equivalent across arbitrary
    /// chunk splits, resets cleanly through `Sha256Hasher`, and rejects digest mismatches on
    /// single-byte corruption, byte swaps, and length changes.
    #[kani::proof]
    fn proof_kani_sha256_streaming_equivalence_and_mismatch_rejection() {
        let msg: [u8; 4] = kani::any();
        let split: usize = kani::any();
        kani::assume(split <= 4);

        let one_shot = Sha256::digest(&msg);

        let mut streaming = Sha256::new();
        match split {
            0 => {
                streaming.update(&[]);
                streaming.update(&msg);
            }
            1 => {
                streaming.update(&msg[..1]);
                streaming.update(&msg[1..]);
            }
            2 => {
                streaming.update(&msg[..2]);
                streaming.update(&msg[2..]);
            }
            3 => {
                streaming.update(&msg[..3]);
                streaming.update(&msg[3..]);
            }
            _ => {
                streaming.update(&msg);
                streaming.update(&[]);
            }
        }
        let streamed = streaming.finalize();
        assert!(streamed == one_shot);
        kani::cover!(split == 0);
        kani::cover!(split == 2);
        kani::cover!(split == 4);

        let mut sw = Sha256::new();
        let hasher: &mut dyn Sha256Hasher = &mut sw;
        hasher.update(&[0x55, 0xAA]);
        hasher.reset();
        hasher.update(&msg);
        let trait_digest = hasher.finalize();
        assert!(trait_digest == one_shot);
        let empty_after_finalize = hasher.finalize();
        assert!(empty_after_finalize == Sha256::digest(&[]));

        let flip_idx: usize = kani::any();
        kani::assume(flip_idx < 4);
        let delta: u8 = kani::any();
        kani::assume(delta != 0);
        let mut mutated = msg;
        mutated[flip_idx] ^= delta;
        let mutated_digest = Sha256::digest(&mutated);
        assert!(mutated_digest != one_shot);
        kani::cover!(flip_idx == 0);
        kani::cover!(flip_idx == 3);

        assert!(Sha256::digest(&[]) != Sha256::digest(&[0u8]));

        if msg[0] != msg[1] {
            let swapped = [msg[1], msg[0], msg[2], msg[3]];
            assert!(Sha256::digest(&swapped) != one_shot);
            kani::cover!(true);
        }
    }
}

#[cfg(all(test, feature = "sw-sha256"))]
mod tests {
    use super::*;

    #[test]
    fn fips_180_4_known_vectors() {
        assert_eq!(
            Sha256::digest(b""),
            [
                0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f,
                0xb9, 0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b,
                0x78, 0x52, 0xb8, 0x55,
            ]
        );
        assert_eq!(
            Sha256::digest(b"abc"),
            [
                0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
                0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
                0xf2, 0x00, 0x15, 0xad,
            ]
        );
        let mut h = Sha256::new();
        let msg = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        for chunk in msg.chunks(7) {
            h.update(chunk);
        }
        assert_eq!(
            h.finalize(),
            [
                0x24, 0x8d, 0x6a, 0x61, 0xd2, 0x06, 0x38, 0xb8, 0xe5, 0xc0, 0x26, 0x93, 0x0c, 0x3e,
                0x60, 0x39, 0xa3, 0x3c, 0xe4, 0x59, 0x64, 0xff, 0x21, 0x67, 0xf6, 0xec, 0xed, 0xd4,
                0x19, 0xdb, 0x06, 0xc1,
            ]
        );
    }

    #[test]
    fn sha256_hasher_trait_supports_reset_and_reuse() {
        let mut sw = Sha256::new();
        let hasher: &mut dyn Sha256Hasher = &mut sw;
        hasher.update(b"aborted partial stream");
        hasher.reset();
        hasher.update(b"abc");
        assert_eq!(hasher.finalize(), Sha256::digest(b"abc"));
        let msg = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        for chunk in msg.chunks(5) {
            hasher.update(chunk);
        }
        assert_eq!(hasher.finalize(), Sha256::digest(msg));
    }
}
