//! Pure-Rust, `no_std`, `#![forbid(unsafe_code)]` OpenDisplay cryptography backend (`OD-27`).
//!
//! Implements [`od_proto::crypto::CryptoBackend`] using off-the-shelf RustCrypto crates
//! (`aes`, `ccm`, `cmac`, and optionally `p256` under the `ecdh` feature), plus pinned
//! SEC2 (`SECURITY_V2.md`) and legacy v1 (`0x0050`) KDF helpers shared by host and device.
#![no_std]
#![forbid(unsafe_code)]

pub mod handshake;
pub mod sec2;
pub mod sha256;
pub mod v1;

use core::fmt;

#[cfg(feature = "sw-aes")]
use aes::Aes128;
use ccm::aead::AeadInPlace;
#[cfg(feature = "sw-aes")]
use ccm::aead::KeyInit;
use ccm::consts::{U12, U13};
use ccm::Ccm;
use cipher::consts::{U1, U16};
use cipher::inout::InOut;
use cipher::{
    Block, BlockBackend, BlockCipher, BlockClosure, BlockEncrypt, BlockSizeUser, ParBlocksSizeUser,
};
use cmac::digest::InnerInit;
use cmac::{Cmac, CmacCore, Mac};
use od_proto::crypto::{
    CryptoBackend, CryptoOpenError, KeySlot, CRYPTO_KEY_LEN, CRYPTO_NONCE_LEN, CRYPTO_TAG_LEN,
    TRANSCRIPT_MAC_LEN,
};
use rand_core::{CryptoRng, RngCore};
use subtle::ConstantTimeEq;
use zeroize::Zeroize;

/// Volatile-zeroizes every byte in `buf` using [`zeroize::Zeroize`] so the compiler
/// cannot dead-store-eliminate secret scrubbing (usable from `#![forbid(unsafe_code)]` crates).
#[inline]
pub fn zeroize_bytes(buf: &mut [u8]) {
    buf.zeroize();
}

/// Pluggable AES-128 single-block encryptor (software default or hardware peripheral adapter).
pub trait BlockCipher128 {
    /// Encrypts a single 16-byte block in place under `key`.
    fn encrypt_block(&self, key: &[u8; CRYPTO_KEY_LEN], block: &mut [u8; 16]);

    /// Coerces this engine to `&dyn BlockCipher128` without double-indirection.
    fn as_dyn(&self) -> &dyn BlockCipher128
    where
        Self: Sized,
    {
        self
    }
}

/// Default pure-Rust constant-time AES-128 block encryptor (`aes::Aes128`).
#[cfg(feature = "sw-aes")]
#[derive(Clone, Copy, Debug, Default)]
pub struct SoftwareAes128;

#[cfg(feature = "sw-aes")]
impl BlockCipher128 for SoftwareAes128 {
    fn encrypt_block(&self, key: &[u8; CRYPTO_KEY_LEN], block: &mut [u8; 16]) {
        let cipher = Aes128::new(key.into());
        cipher.encrypt_block(block.into());
    }
}

impl BlockCipher128 for &dyn BlockCipher128 {
    fn encrypt_block(&self, key: &[u8; CRYPTO_KEY_LEN], block: &mut [u8; 16]) {
        (**self).encrypt_block(key, block);
    }

    fn as_dyn(&self) -> &dyn BlockCipher128 {
        *self
    }
}

impl<T: BlockCipher128> BlockCipher128 for &T {
    fn encrypt_block(&self, key: &[u8; CRYPTO_KEY_LEN], block: &mut [u8; 16]) {
        (**self).encrypt_block(key, block);
    }

    fn as_dyn(&self) -> &dyn BlockCipher128 {
        *self
    }
}

/// Copies `N` bytes starting at `offset` from `slice` without panicking.
pub(crate) fn take_array<const N: usize>(slice: &[u8], offset: usize) -> Option<[u8; N]> {
    let sub = slice.get(offset..)?.get(..N)?;
    let mut out = [0u8; N];
    out.copy_from_slice(sub);
    Some(out)
}

/// Error returned by [`ccm_seal_in_place`] / [`ccm_open_in_place`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CcmError {
    /// Plaintext or AAD exceeds AES-128-CCM (`L = 2`) limits.
    InvalidInputLength,
    /// Underlying AEAD primitive returned an unexpected local error.
    Aead,
}

/// Encrypts and authenticates `buf` in place using AES-128-CCM-12 over any [`BlockCipher128`]
/// without allocating a [`RustCryptoBackend`] key-slot table.
pub fn ccm_seal_in_place(
    engine: &dyn BlockCipher128,
    key: &[u8; CRYPTO_KEY_LEN],
    nonce: &[u8; CRYPTO_NONCE_LEN],
    aad: &[u8],
    buf: &mut [u8],
    out_tag: &mut [u8; CRYPTO_TAG_LEN],
) -> Result<(), CcmError> {
    if buf.len() > CCM_MAX_PLAINTEXT_LEN || aad.len() > CCM_MAX_AAD_LEN {
        return Err(CcmError::InvalidInputLength);
    }
    let cipher =
        Ccm::<KeyedBlockCipher<'_>, U12, U13>::from(KeyedBlockCipher { engine, key: *key });
    let tag = cipher
        .encrypt_in_place_detached(nonce.into(), aad, buf)
        .map_err(|_| CcmError::Aead)?;
    out_tag.copy_from_slice(&tag);
    Ok(())
}

/// Decrypts and authenticates `buf` in place using AES-128-CCM-12 over any [`BlockCipher128`].
/// Wipes `buf` before returning `AuthenticationFailed` if tag verification fails.
pub fn ccm_open_in_place(
    engine: &dyn BlockCipher128,
    key: &[u8; CRYPTO_KEY_LEN],
    nonce: &[u8; CRYPTO_NONCE_LEN],
    aad: &[u8],
    buf: &mut [u8],
    tag: &[u8; CRYPTO_TAG_LEN],
) -> Result<(), CryptoOpenError<CcmError>> {
    if buf.len() > CCM_MAX_PLAINTEXT_LEN || aad.len() > CCM_MAX_AAD_LEN {
        return Err(CryptoOpenError::Backend(CcmError::InvalidInputLength));
    }
    let cipher =
        Ccm::<KeyedBlockCipher<'_>, U12, U13>::from(KeyedBlockCipher { engine, key: *key });
    match cipher.decrypt_in_place_detached(nonce.into(), aad, buf, tag.into()) {
        Ok(()) => Ok(()),
        Err(_) => {
            // CCM is decrypt-then-verify; wipe unauthenticated bytes before returning.
            buf.zeroize();
            Err(CryptoOpenError::AuthenticationFailed)
        }
    }
}

/// Computes a 16-byte AES-128-CMAC transcript MAC over any [`BlockCipher128`].
pub fn cmac_transcript(
    engine: &dyn BlockCipher128,
    key: &[u8; CRYPTO_KEY_LEN],
    transcript: &[u8],
    out_tag: &mut [u8; TRANSCRIPT_MAC_LEN],
) {
    *out_tag = cmac_parts(engine, key, &[transcript]);
}

/// Computes AES-128-CMAC (RFC 4493) over a sequence of disjoint slices using any [`BlockCipher128`].
pub(crate) fn cmac_parts(
    engine: &dyn BlockCipher128,
    key: &[u8; CRYPTO_KEY_LEN],
    parts: &[&[u8]],
) -> [u8; TRANSCRIPT_MAC_LEN] {
    let keyed = KeyedBlockCipher { engine, key: *key };
    let mut mac = Cmac::from_core(CmacCore::inner_init(keyed));
    for part in parts {
        mac.update(part);
    }
    let bytes = mac.finalize().into_bytes();
    let mut out = [0u8; TRANSCRIPT_MAC_LEN];
    out.copy_from_slice(&bytes);
    out
}

/// Adapter exposing any [`BlockCipher128`] + key as a RustCrypto `BlockEncrypt` for `ccm`/`cmac`.
struct KeyedBlockCipher<'a> {
    engine: &'a dyn BlockCipher128,
    key: [u8; CRYPTO_KEY_LEN],
}

impl Clone for KeyedBlockCipher<'_> {
    fn clone(&self) -> Self {
        Self {
            engine: self.engine,
            key: self.key,
        }
    }
}

impl Drop for KeyedBlockCipher<'_> {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

impl BlockSizeUser for KeyedBlockCipher<'_> {
    type BlockSize = U16;
}

impl BlockCipher for KeyedBlockCipher<'_> {}

impl ParBlocksSizeUser for KeyedBlockCipher<'_> {
    type ParBlocksSize = U1;
}

impl BlockBackend for KeyedBlockCipher<'_> {
    fn proc_block(&mut self, mut block: InOut<'_, '_, Block<Self>>) {
        let mut raw = [0u8; 16];
        raw.copy_from_slice(block.get_in());
        self.engine.encrypt_block(&self.key, &mut raw);
        block.get_out().copy_from_slice(&raw);
    }
}

impl BlockEncrypt for KeyedBlockCipher<'_> {
    fn encrypt_with_backend(&self, f: impl BlockClosure<BlockSize = Self::BlockSize>) {
        let mut backend = Self {
            engine: self.engine,
            key: self.key,
        };
        f.call(&mut backend);
    }
}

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

/// Verifies in host/integration tests that a [`BlockCipher128`] implementation
/// produces bit-for-bit identical AES-128-CCM-12 seal/open and AES-128-CMAC output
/// compared to pure-Rust [`SoftwareAes128`] on the pinned v1 vector (`OD-184`).
#[cfg(feature = "sw-aes")]
pub fn verify_block_cipher128_matches_software(hw: &dyn BlockCipher128) -> bool {
    const KEY: [u8; CRYPTO_KEY_LEN] = [
        0x39, 0xf1, 0x68, 0x31, 0xc2, 0x60, 0x7a, 0xb5, 0x9e, 0xc8, 0x69, 0xde, 0xa5, 0x41, 0x87,
        0xd0,
    ];
    const NONCE: [u8; CRYPTO_NONCE_LEN] = [
        0xa1, 0x17, 0x34, 0x6d, 0x13, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07,
    ];
    const AAD: [u8; 2] = [0x00, 0x70];
    const PLAINTEXT: [u8; 5] = [0x04, 0xde, 0xad, 0xbe, 0xef];
    const EXPECTED_CT: [u8; 5] = [0x05, 0xc4, 0xa6, 0x35, 0x2d];
    const EXPECTED_TAG: [u8; CRYPTO_TAG_LEN] = [
        0xdd, 0x2e, 0x3c, 0x34, 0xc8, 0xdc, 0xf0, 0x5d, 0xa1, 0xd2, 0xc3, 0x38,
    ];

    let sw = SoftwareAes128;
    let mut hw_buf = PLAINTEXT;
    let mut hw_tag = [0u8; CRYPTO_TAG_LEN];
    let mut sw_buf = PLAINTEXT;
    let mut sw_tag = [0u8; CRYPTO_TAG_LEN];
    if ccm_seal_in_place(hw, &KEY, &NONCE, &AAD, &mut hw_buf, &mut hw_tag).is_err()
        || ccm_seal_in_place(&sw, &KEY, &NONCE, &AAD, &mut sw_buf, &mut sw_tag).is_err()
    {
        return false;
    }
    if hw_buf != EXPECTED_CT || hw_tag != EXPECTED_TAG || hw_buf != sw_buf || hw_tag != sw_tag {
        return false;
    }
    if ccm_open_in_place(hw, &KEY, &NONCE, &AAD, &mut hw_buf, &hw_tag).is_err()
        || hw_buf != PLAINTEXT
    {
        return false;
    }

    let mut hw_mac = [0u8; TRANSCRIPT_MAC_LEN];
    let mut sw_mac = [0u8; TRANSCRIPT_MAC_LEN];
    cmac_transcript(hw, &KEY, b"od184-hw-sw-parity", &mut hw_mac);
    cmac_transcript(&sw, &KEY, b"od184-hw-sw-parity", &mut sw_mac);
    hw_mac == sw_mac
}

/// Pure-Rust `no_std` [`CryptoBackend`] backed by RustCrypto AES-128-CCM-12 and AES-128-CMAC.
///
/// Defaults to [`SoftwareAes128`] when `feature = "sw-aes"` is enabled, and accepts any
/// hardware [`BlockCipher128`] accelerator via [`with_aes_engine`](Self::with_aes_engine).
/// Key material is stored exclusively inside `slots`, redacted in `Debug`, and zeroized on
/// clear or drop.
#[cfg(feature = "sw-aes")]
pub struct RustCryptoBackend<R, const SLOTS: usize = 4, A = SoftwareAes128> {
    rng: R,
    aes: A,
    slots: [Option<[u8; CRYPTO_KEY_LEN]>; SLOTS],
}

/// Pure-Rust `no_std` [`CryptoBackend`] backed by RustCrypto AES-128-CCM-12 and AES-128-CMAC
/// over a caller-supplied hardware [`BlockCipher128`] engine (`not(feature = "sw-aes")`).
#[cfg(not(feature = "sw-aes"))]
pub struct RustCryptoBackend<R, const SLOTS: usize, A> {
    rng: R,
    aes: A,
    slots: [Option<[u8; CRYPTO_KEY_LEN]>; SLOTS],
}

impl<R, const SLOTS: usize, A> fmt::Debug for RustCryptoBackend<R, SLOTS, A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let populated = self.slots.iter().filter(|s| s.is_some()).count();
        f.debug_struct("RustCryptoBackend")
            .field("slots", &SLOTS)
            .field("populated", &populated)
            .finish()
    }
}

impl<R, const SLOTS: usize, A> Drop for RustCryptoBackend<R, SLOTS, A> {
    fn drop(&mut self) {
        self.clear_all_keys();
    }
}

#[cfg(feature = "sw-aes")]
impl<R, const SLOTS: usize> RustCryptoBackend<R, SLOTS, SoftwareAes128> {
    /// Creates a new backend with all key slots empty using software AES-128.
    pub const fn new(rng: R) -> Self {
        Self::with_aes_engine(rng, SoftwareAes128)
    }
}

impl<R, const SLOTS: usize, A> RustCryptoBackend<R, SLOTS, A> {
    /// Creates a new backend with a caller-supplied AES-128 block engine (e.g. hardware AES).
    pub const fn with_aes_engine(rng: R, aes: A) -> Self {
        Self {
            rng,
            aes,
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

    /// Returns a reference to the injected AES-128 block engine.
    pub fn aes_engine(&self) -> &A {
        &self.aes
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

impl<R: RandomSource, const SLOTS: usize, A: BlockCipher128> CryptoBackend
    for RustCryptoBackend<R, SLOTS, A>
{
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
        let key = *self.key_for(slot)?;
        cmac_transcript(self.aes.as_dyn(), &key, transcript, out_tag);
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
        let key = *self.key_for(slot)?;
        ccm_seal_in_place(self.aes.as_dyn(), &key, nonce, aad, buf, out_tag).map_err(
            |err| match err {
                CcmError::InvalidInputLength => RustCryptoError::InvalidInputLength,
                CcmError::Aead => RustCryptoError::Aead,
            },
        )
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
        let key = *self.key_for(slot).map_err(CryptoOpenError::Backend)?;
        ccm_open_in_place(self.aes.as_dyn(), &key, nonce, aad, buf, tag).map_err(|err| match err {
            CryptoOpenError::AuthenticationFailed => CryptoOpenError::AuthenticationFailed,
            CryptoOpenError::Backend(CcmError::InvalidInputLength) => {
                CryptoOpenError::Backend(RustCryptoError::InvalidInputLength)
            }
            CryptoOpenError::Backend(CcmError::Aead) => {
                CryptoOpenError::Backend(RustCryptoError::Aead)
            }
        })
    }
}
