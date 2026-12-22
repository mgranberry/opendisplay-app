//! Nordic nRF52/nRF54 hardware RNG + capability-gated hardware crypto adapters (`OD-28`, `OD-184`).
//!
//! Peripheral ownership on nRF52840 with `nrf-mpsl` + `nrf-sdc`:
//! - `RNG`: borrowed exclusively by `nrf-sdc` for the lifetime of the BLE controller;
//!   [`NrfSeededRng`] seeds a `ChaCha12Rng` CSPRNG from 32 bytes of hardware TRNG at boot
//!   before handing `RNG` to `nrf-sdc`. Callers retaining exclusive ownership of `RNG` can
//!   use [`NrfDirectRng`].
//! - `ECB` (`feature = "hw-aes-ecb"`): owned by `nrf-mpsl` (direct register access is
//!   forbidden while MPSL is active). [`NrfHwAes`] delegates single-block AES-128 encryption
//!   to `nrf_mpsl::MultiprotocolServiceLayer::ecb_block_encrypt` as an
//!   [`od_crypto_rust::BlockCipher128`], accelerating CCM-12, CMAC, and KDF/key-wrap with
//!   zero custom crypto and safe coexistence with BLE (`nrf-sdc`) and Thread (`nrf-802154`).
//! - `CRYPTOCELL` CC310 (`feature = "hw-cc310"`): reserved; `embassy-nrf` currently exposes
//!   only `cryptocell_rng` (TRNG) with no off-the-shelf `no_std` Rust AES/SHA-256/P-256
//!   driver. SHA-256 OTA verification and P-256 ECDH therefore use portable RustCrypto crates.
//! - `CRACEN` (`feature = "hw-cracen"`): reserved for nRF54L / nRF54H targets so nRF54 slots
//!   into the same `od_nrf::crypto` surface without compiling nRF52840-only code.

use core::convert::Infallible;

use embassy_nrf::mode::Mode;
use embassy_nrf::rng::Rng;
#[cfg(feature = "hw-aes-ecb")]
use nrf_mpsl::MultiprotocolServiceLayer;
#[cfg(feature = "hw-aes-ecb")]
use od_crypto_rust::BlockCipher128;
use od_crypto_rust::{RandomSource, RustCryptoBackend};
use rand_chacha::rand_core::{RngCore as _, SeedableRng as _};
use rand_chacha::ChaCha12Rng;

/// Direct hardware TRNG adapter for callers that own `embassy_nrf::rng::Rng`.
pub struct NrfDirectRng<'d, M: Mode> {
    rng: &'d mut Rng<'d, M>,
}

impl<'d, M: Mode> NrfDirectRng<'d, M> {
    pub fn new(rng: &'d mut Rng<'d, M>) -> Self {
        Self { rng }
    }
}

impl<M: Mode> RandomSource for NrfDirectRng<'_, M> {
    type Error = Infallible;

    fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
        self.rng.blocking_fill_bytes(dest);
        Ok(())
    }
}

/// Hardware-seeded CSPRNG (`ChaCha12Rng` seeded from 32 bytes of nRF52840 TRNG).
pub struct NrfSeededRng {
    inner: ChaCha12Rng,
}

impl NrfSeededRng {
    /// Seeds a CSPRNG directly from the nRF52840 hardware `RNG` peripheral.
    pub fn from_hw_rng<M: Mode>(rng: &mut Rng<'_, M>) -> Self {
        let mut seed = [0u8; 32];
        rng.blocking_fill_bytes(&mut seed);
        Self {
            inner: ChaCha12Rng::from_seed(seed),
        }
    }

    /// Seeds a CSPRNG from a 32-byte hardware entropy buffer already collected at boot.
    pub fn from_seed(seed: [u8; 32]) -> Self {
        Self {
            inner: ChaCha12Rng::from_seed(seed),
        }
    }

    /// Fills `dest` with CSPRNG bytes derived from the hardware seed.
    pub fn fill_bytes(&mut self, dest: &mut [u8]) {
        self.inner.fill_bytes(dest);
    }
}

impl RandomSource for NrfSeededRng {
    type Error = Infallible;

    fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
        self.inner.fill_bytes(dest);
        Ok(())
    }
}

/// nRF52 [`od_proto::crypto::CryptoBackend`] combining hardware-seeded CSPRNG with software AES-128.
pub type NrfCryptoBackend<const SLOTS: usize = 4> = RustCryptoBackend<NrfSeededRng, SLOTS>;

/// Constructs an [`NrfCryptoBackend`] seeded from the nRF52840 hardware `RNG` (software AES fallback).
pub fn new_crypto_backend<const SLOTS: usize, M: Mode>(
    rng: &mut Rng<'_, M>,
) -> NrfCryptoBackend<SLOTS> {
    RustCryptoBackend::new(NrfSeededRng::from_hw_rng(rng))
}

// ---------------------------------------------------------------------------
// Hardware AES-128 via MPSL-arbitrated ECB (`feature = "hw-aes-ecb"`)
// ---------------------------------------------------------------------------

/// Hardware AES-128 block encryptor backed by `nrf-mpsl`'s arbitrated `ECB` peripheral (`OD-184`).
///
/// Safe to share across BLE and Thread transports because `mpsl_ecb_block_encrypt_extended`
/// is arbitrated by Nordic's Multiprotocol Service Layer alongside radio activity.
#[cfg(feature = "hw-aes-ecb")]
#[derive(Clone, Copy)]
pub struct NrfHwAes<'d> {
    mpsl: &'d MultiprotocolServiceLayer<'d>,
}

#[cfg(feature = "hw-aes-ecb")]
impl<'d> NrfHwAes<'d> {
    /// Wraps an initialized [`MultiprotocolServiceLayer`] reference to access hardware AES-128-ECB.
    pub const fn new(mpsl: &'d MultiprotocolServiceLayer<'d>) -> Self {
        Self { mpsl }
    }
}

#[cfg(feature = "hw-aes-ecb")]
impl BlockCipher128 for NrfHwAes<'_> {
    fn encrypt_block(&self, key: &[u8; 16], block: &mut [u8; 16]) {
        let mut out = [0u8; 16];
        // `mpsl_ecb_block_encrypt_extended` is synchronous and always succeeds for 16-byte blocks.
        let _ = self.mpsl.ecb_block_encrypt(key, block, &mut out);
        *block = out;
    }
}

/// nRF52 [`od_proto::crypto::CryptoBackend`] using hardware-seeded CSPRNG + MPSL hardware AES-128.
#[cfg(feature = "hw-aes-ecb")]
pub type NrfHwCryptoBackend<'d, const SLOTS: usize = 4> =
    RustCryptoBackend<NrfSeededRng, SLOTS, NrfHwAes<'d>>;

/// Constructs an [`NrfHwCryptoBackend`] backed by hardware-seeded CSPRNG + MPSL hardware AES-128.
#[cfg(feature = "hw-aes-ecb")]
pub fn new_hw_crypto_backend<'d, const SLOTS: usize, M: Mode>(
    rng: &mut Rng<'_, M>,
    mpsl: &'d MultiprotocolServiceLayer<'d>,
) -> NrfHwCryptoBackend<'d, SLOTS> {
    RustCryptoBackend::with_aes_engine(NrfSeededRng::from_hw_rng(rng), NrfHwAes::new(mpsl))
}

/// Verifies on-chip that [`NrfHwAes`] (nRF52840 MPSL-arbitrated hardware AES-128 ECB) produces
/// bit-for-bit identical AES-128-CCM-12 seal/open and AES-128-CMAC transcript MAC output
/// compared to pure-Rust [`od_crypto_rust::SoftwareAes128`] on the pinned v1 vector (`OD-184`).
#[cfg(feature = "hw-aes-ecb")]
pub fn verify_hw_aes_engine_matches_software(hw: &NrfHwAes<'_>) -> bool {
    const KEY: [u8; 16] = [
        0x39, 0xf1, 0x68, 0x31, 0xc2, 0x60, 0x7a, 0xb5, 0x9e, 0xc8, 0x69, 0xde, 0xa5, 0x41, 0x87,
        0xd0,
    ];
    const NONCE: [u8; 13] = [
        0xa1, 0x17, 0x34, 0x6d, 0x13, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07,
    ];
    const AAD: [u8; 2] = [0x00, 0x70];
    const PLAINTEXT: [u8; 5] = [0x04, 0xde, 0xad, 0xbe, 0xef];
    const EXPECTED_CT: [u8; 5] = [0x05, 0xc4, 0xa6, 0x35, 0x2d];
    const EXPECTED_TAG: [u8; 12] = [
        0xdd, 0x2e, 0x3c, 0x34, 0xc8, 0xdc, 0xf0, 0x5d, 0xa1, 0xd2, 0xc3, 0x38,
    ];

    let sw = od_crypto_rust::SoftwareAes128;
    let mut hw_buf = PLAINTEXT;
    let mut hw_tag = [0u8; 12];
    let mut sw_buf = PLAINTEXT;
    let mut sw_tag = [0u8; 12];
    if od_crypto_rust::ccm_seal_in_place(hw, &KEY, &NONCE, &AAD, &mut hw_buf, &mut hw_tag).is_err()
        || od_crypto_rust::ccm_seal_in_place(&sw, &KEY, &NONCE, &AAD, &mut sw_buf, &mut sw_tag)
            .is_err()
    {
        return false;
    }
    if hw_buf != EXPECTED_CT || hw_tag != EXPECTED_TAG || hw_buf != sw_buf || hw_tag != sw_tag {
        return false;
    }
    if od_crypto_rust::ccm_open_in_place(hw, &KEY, &NONCE, &AAD, &mut hw_buf, &hw_tag).is_err()
        || hw_buf != PLAINTEXT
    {
        return false;
    }

    let mut hw_mac = [0u8; 16];
    let mut sw_mac = [0u8; 16];
    od_crypto_rust::cmac_transcript(hw, &KEY, b"od184-nrf-hw-sw-parity", &mut hw_mac);
    od_crypto_rust::cmac_transcript(&sw, &KEY, b"od184-nrf-hw-sw-parity", &mut sw_mac);
    hw_mac == sw_mac
}
