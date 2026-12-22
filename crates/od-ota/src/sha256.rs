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

/// Portable pure-Rust streaming SHA-256 hasher backed by [`sha2::Sha256`].
///
/// Under `#[cfg(kani)]`, uses a zero-loop stub per the Proof Roadmap's crypto abstraction
/// boundary (off-the-shelf SHA-256 is validated against FIPS 180-4 vectors, never
/// bit-blasted in CBMC).
#[derive(Clone, Debug)]
pub struct Sha256 {
    #[cfg(not(kani))]
    inner: sha2::Sha256,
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
        }
    }

    /// Resets this hasher to the initial FIPS 180-4 IV.
    pub fn reset(&mut self) {
        #[cfg(not(kani))]
        self.inner.reset();
    }

    /// Absorbs `data` into the running digest.
    pub fn update(&mut self, _data: &[u8]) {
        #[cfg(not(kani))]
        self.inner.update(_data);
    }

    /// Consumes this hasher and returns the 32-byte FIPS 180-4 digest.
    pub fn finalize(self) -> [u8; SHA256_LEN] {
        #[cfg(not(kani))]
        {
            self.inner.finalize().into()
        }
        #[cfg(kani)]
        {
            [0u8; SHA256_LEN]
        }
    }

    /// Computes the one-shot SHA-256 digest of `data`.
    pub fn digest(_data: &[u8]) -> [u8; SHA256_LEN] {
        #[cfg(not(kani))]
        {
            sha2::Sha256::digest(_data).into()
        }
        #[cfg(kani)]
        {
            [0u8; SHA256_LEN]
        }
    }
}

impl OtaHasher for Sha256 {
    fn reset(&mut self) {
        #[cfg(not(kani))]
        self.inner.reset();
    }

    fn update(&mut self, _data: &[u8]) {
        #[cfg(not(kani))]
        self.inner.update(_data);
    }

    fn finalize(&mut self) -> [u8; SHA256_LEN] {
        #[cfg(not(kani))]
        {
            self.inner.finalize_reset().into()
        }
        #[cfg(kani)]
        {
            [0u8; SHA256_LEN]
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
