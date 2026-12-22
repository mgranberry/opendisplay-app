//! `#![no_std]`, `#![forbid(unsafe_code)]` FIPS 180-4 SHA-256 backend and pluggable
//! streaming [`OtaHasher`] trait for OTA verification (`OD-184`).
//!
//! Uses off-the-shelf RustCrypto [`sha2::Sha256`] as the portable software default while
//! allowing embedded boards to plug in hardware SHA-256 accelerators (e.g. ESP32 `SHA`)
//! via [`OtaHasher`] without pulling HAL crates into `od-ota`.

#[cfg(not(kani))]
use sha2::Digest as _;

/// SHA-256 digest length in bytes.
pub const SHA256_LEN: usize = 32;

/// Object-safe streaming SHA-256 engine trait for pluggable software or hardware OTA hashing.
///
/// Implementations absorb arbitrary byte chunks via [`update`](Self::update) and produce
/// the 32-byte FIPS 180-4 digest via [`finalize`](Self::finalize), resetting internal state
/// so the engine is ready for the next OTA stream. Calling [`reset`](Self::reset) discards
/// any in-progress hash state (for example after an aborted or rejected OTA attempt).
pub trait OtaHasher {
    /// Resets the hasher to the initial FIPS 180-4 state for a new stream.
    fn reset(&mut self);

    /// Absorbs `data` into the running SHA-256 digest.
    fn update(&mut self, data: &[u8]);

    /// Completes the SHA-256 digest, returns the 32-byte output, and resets the engine
    /// to its initial state for subsequent streams.
    fn finalize(&mut self) -> [u8; SHA256_LEN];
}

/// Alias for [`OtaHasher`] emphasizing its role as a pluggable SHA-256 engine.
pub use OtaHasher as Sha256Engine;

/// Initial 64-bit state for the deterministic Kani verification accumulator.
#[cfg(kani)]
const KANI_IV: u64 = 0x6a09_e667_f3bc_c908;

/// Portable pure-Rust streaming SHA-256 hasher backed by [`sha2::Sha256`].
///
/// Under `#[cfg(kani)]`, uses a fast, deterministic, non-constant XOR/rotate streaming
/// accumulator per the Proof Roadmap's crypto abstraction boundary (off-the-shelf SHA-256
/// is validated against FIPS 180-4 vectors rather than bit-blasted in CBMC, while still
/// distinguishing distinct byte values, orderings, and lengths so hash-mismatch rejection
/// paths remain provable).
#[derive(Clone, Debug)]
pub struct Sha256 {
    #[cfg(not(kani))]
    inner: sha2::Sha256,
    #[cfg(kani)]
    acc: u64,
    #[cfg(kani)]
    len: u32,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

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
        // Rotating by 9 bits per byte places up to 7 bytes into disjoint bit lanes of `acc`
        // with zero array indexing and zero carry chains, keeping CBMC verification fast.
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
            // Process 4 bytes per iteration plus a straight-line tail so short payloads
            // (e.g., 4-byte OTA data frames under `#[kani::unwind(4)]`) stay within tight
            // unwind bounds while preserving exact streaming chunk-split equivalence.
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

impl OtaHasher for Sha256 {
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
    /// chunk splits, resets cleanly through `OtaHasher`, and rejects digest mismatches on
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

        // `OtaHasher::reset` discards prior bytes and `OtaHasher::finalize` resets for reuse.
        let mut sw = Sha256::new();
        let hasher: &mut dyn OtaHasher = &mut sw;
        hasher.update(&[0x55, 0xAA]);
        hasher.reset();
        hasher.update(&msg);
        let trait_digest = hasher.finalize();
        assert!(trait_digest == one_shot);
        let empty_after_finalize = hasher.finalize();
        assert!(empty_after_finalize == Sha256::digest(&[]));

        // Single-byte mutation must produce a distinct digest (mismatch is detected).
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

        // Length sensitivity: empty slice differs from a single zero byte.
        assert!(Sha256::digest(&[]) != Sha256::digest(&[0u8]));

        // Order sensitivity: swapping two distinct bytes changes the digest.
        if msg[0] != msg[1] {
            let swapped = [msg[1], msg[0], msg[2], msg[3]];
            assert!(Sha256::digest(&swapped) != one_shot);
            kani::cover!(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fips_180_4_known_vectors() {
        // ""
        assert_eq!(
            Sha256::digest(b""),
            [
                0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f,
                0xb9, 0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b,
                0x78, 0x52, 0xb8, 0x55,
            ]
        );
        // "abc"
        assert_eq!(
            Sha256::digest(b"abc"),
            [
                0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
                0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
                0xf2, 0x00, 0x15, 0xad,
            ]
        );
        // Chunked 56-byte boundary ("abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")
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
    fn ota_hasher_trait_supports_reset_and_reuse() {
        let mut sw = Sha256::new();
        let hasher: &mut dyn OtaHasher = &mut sw;
        hasher.update(b"aborted partial stream");
        hasher.reset();
        hasher.update(b"abc");
        assert_eq!(hasher.finalize(), Sha256::digest(b"abc"));
        // finalize() resets state for the next stream
        let msg = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        for chunk in msg.chunks(5) {
            hasher.update(chunk);
        }
        assert_eq!(hasher.finalize(), Sha256::digest(msg));
    }
}
