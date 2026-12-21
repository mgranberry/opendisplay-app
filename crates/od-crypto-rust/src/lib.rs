//! Pure-Rust, `no_std`, `#![forbid(unsafe_code)]` OpenDisplay cryptography backend (`OD-27`).
//!
//! Implements [`od_proto::crypto::CryptoBackend`] using off-the-shelf RustCrypto crates
//! (`aes`, `ccm`, `cmac`, and optionally `p256` under the `ecdh` feature), plus pinned
//! SEC2 (`SECURITY_V2.md`) and legacy v1 (`0x0050`) KDF helpers shared by host and device.
#![no_std]
#![forbid(unsafe_code)]

pub mod sec2;
pub mod v1;

use core::fmt;

use aes::Aes128;
use ccm::aead::{AeadInPlace, KeyInit};
use ccm::consts::{U12, U13};
use ccm::Ccm;
use cmac::Mac;
use od_proto::crypto::{
    CryptoBackend, CryptoOpenError, KeySlot, CRYPTO_KEY_LEN, CRYPTO_NONCE_LEN, CRYPTO_TAG_LEN,
    TRANSCRIPT_MAC_LEN,
};
use rand_core::{CryptoRng, RngCore};
use subtle::ConstantTimeEq;
use zeroize::Zeroize;

/// AES-128-CCM with 12-byte tag (`M = 12`) and 13-byte nonce (`N = 13`, `L = 2`).
type Aes128Ccm12 = Ccm<Aes128, U12, U13>;

/// Maximum plaintext length permitted by AES-CCM with `L = 2` (RFC 3610).
pub const CCM_MAX_PLAINTEXT_LEN: usize = u16::MAX as usize;
/// Maximum AAD length permitted by `ccm`'s 2-byte AAD length encoding (`0xFEFF`).
pub const CCM_MAX_AAD_LEN: usize = 0xFEFF;

/// Fallible cryptographically secure random byte source injected into [`RustCryptoBackend`].
pub trait RandomSource {
    type Error: fmt::Debug;

    /// Fills `dest` with cryptographically secure random bytes.
    fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), Self::Error>;
}

/// Adapter wrapping any infallible `rand_core::{RngCore + CryptoRng}` as a [`RandomSource`].
pub struct RngCoreSource<R>(pub R);

impl<R: RngCore + CryptoRng> RandomSource for RngCoreSource<R> {
    type Error = core::convert::Infallible;

    fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
        self.0.fill_bytes(dest);
        Ok(())
    }
}

/// Error returned by [`RustCryptoBackend`] for local/backend failures (distinct from tag mismatch).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RustCryptoError<E> {
    /// Key slot index is outside `0..SLOTS`.
    InvalidSlot(u8),
    /// Key slot has not been populated.
    EmptySlot(u8),
    /// Plaintext or AAD exceeds AES-128-CCM (`L = 2`) limits.
    InvalidInputLength,
    /// Underlying RNG source failed.
    Rng(E),
    /// Underlying AEAD primitive returned an unexpected local error.
    Aead,
}

/// Constant-time slice equality helper (re-exported for SEC2/v1 MAC verification).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

/// Pure-Rust `no_std` [`CryptoBackend`] backed by RustCrypto AES-128-CCM-12 and AES-128-CMAC.
///
/// Key material is stored exclusively inside `slots`, redacted in `Debug`, and zeroized on
/// clear or drop.
pub struct RustCryptoBackend<R, const SLOTS: usize = 4> {
    rng: R,
    slots: [Option<[u8; CRYPTO_KEY_LEN]>; SLOTS],
}

impl<R, const SLOTS: usize> fmt::Debug for RustCryptoBackend<R, SLOTS> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let populated = self.slots.iter().filter(|s| s.is_some()).count();
        f.debug_struct("RustCryptoBackend")
            .field("slots", &SLOTS)
            .field("populated", &populated)
            .finish()
    }
}

impl<R, const SLOTS: usize> Drop for RustCryptoBackend<R, SLOTS> {
    fn drop(&mut self) {
        self.clear_all_keys();
    }
}

impl<R, const SLOTS: usize> RustCryptoBackend<R, SLOTS> {
    /// Creates a new backend with all key slots empty.
    pub const fn new(rng: R) -> Self {
        Self {
            rng,
            slots: [None; SLOTS],
        }
    }

    /// Installs or replaces a 16-byte AES-128 key in `slot`, zeroizing any previous key.
    pub fn set_key<E>(
        &mut self,
        slot: KeySlot,
        key: [u8; CRYPTO_KEY_LEN],
    ) -> Result<(), RustCryptoError<E>> {
        let entry = self
            .slots
            .get_mut(usize::from(slot.0))
            .ok_or(RustCryptoError::InvalidSlot(slot.0))?;
        if let Some(prev) = entry.as_mut() {
            prev.zeroize();
        }
        *entry = Some(key);
        Ok(())
    }

    /// Zeroizes and clears `slot` if present.
    pub fn clear_key(&mut self, slot: KeySlot) {
        if let Some(entry) = self.slots.get_mut(usize::from(slot.0)) {
            if let Some(prev) = entry.as_mut() {
                prev.zeroize();
            }
            *entry = None;
        }
    }

    /// Zeroizes and clears every key slot.
    pub fn clear_all_keys(&mut self) {
        for entry in &mut self.slots {
            if let Some(prev) = entry.as_mut() {
                prev.zeroize();
            }
            *entry = None;
        }
    }

    /// Returns `true` if `slot` is in bounds and populated.
    pub fn has_key(&self, slot: KeySlot) -> bool {
        self.slots
            .get(usize::from(slot.0))
            .is_some_and(Option::is_some)
    }

    /// Returns a mutable reference to the injected RNG source.
    pub fn rng_mut(&mut self) -> &mut R {
        &mut self.rng
    }

    fn key_for<E>(&self, slot: KeySlot) -> Result<&[u8; CRYPTO_KEY_LEN], RustCryptoError<E>> {
        let entry = self
            .slots
            .get(usize::from(slot.0))
            .ok_or(RustCryptoError::InvalidSlot(slot.0))?;
        entry.as_ref().ok_or(RustCryptoError::EmptySlot(slot.0))
    }
}

impl<R: RandomSource, const SLOTS: usize> CryptoBackend for RustCryptoBackend<R, SLOTS> {
    type Error = RustCryptoError<R::Error>;

    fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
        self.rng.fill_random(dest).map_err(RustCryptoError::Rng)
    }

    fn transcript_mac(
        &mut self,
        slot: KeySlot,
        transcript: &[u8],
        out_tag: &mut [u8; TRANSCRIPT_MAC_LEN],
    ) -> Result<(), Self::Error> {
        let key = self.key_for(slot)?;
        let mut mac =
            <cmac::Cmac<Aes128> as Mac>::new_from_slice(key).map_err(|_| RustCryptoError::Aead)?;
        mac.update(transcript);
        let bytes = mac.finalize().into_bytes();
        out_tag.copy_from_slice(&bytes);
        Ok(())
    }

    fn seal_in_place(
        &mut self,
        slot: KeySlot,
        nonce: &[u8; CRYPTO_NONCE_LEN],
        aad: &[u8],
        buf: &mut [u8],
        out_tag: &mut [u8; CRYPTO_TAG_LEN],
    ) -> Result<(), Self::Error> {
        if buf.len() > CCM_MAX_PLAINTEXT_LEN || aad.len() > CCM_MAX_AAD_LEN {
            return Err(RustCryptoError::InvalidInputLength);
        }
        let key = self.key_for(slot)?;
        let cipher = Aes128Ccm12::new(key.into());
        let tag = cipher
            .encrypt_in_place_detached(nonce.into(), aad, buf)
            .map_err(|_| RustCryptoError::Aead)?;
        out_tag.copy_from_slice(&tag);
        Ok(())
    }

    fn open_in_place(
        &mut self,
        slot: KeySlot,
        nonce: &[u8; CRYPTO_NONCE_LEN],
        aad: &[u8],
        buf: &mut [u8],
        tag: &[u8; CRYPTO_TAG_LEN],
    ) -> Result<(), CryptoOpenError<Self::Error>> {
        if buf.len() > CCM_MAX_PLAINTEXT_LEN || aad.len() > CCM_MAX_AAD_LEN {
            return Err(CryptoOpenError::Backend(
                RustCryptoError::InvalidInputLength,
            ));
        }
        let key = self.key_for(slot).map_err(CryptoOpenError::Backend)?;
        let cipher = Aes128Ccm12::new(key.into());
        match cipher.decrypt_in_place_detached(nonce.into(), aad, buf, tag.into()) {
            Ok(()) => Ok(()),
            Err(_) => {
                // CCM is decrypt-then-verify; wipe unauthenticated bytes before returning.
                buf.zeroize();
                Err(CryptoOpenError::AuthenticationFailed)
            }
        }
    }
}
