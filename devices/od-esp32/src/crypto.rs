//! ESP32 hardware TRNG + hardware AES-128 peripheral adapters for `od-crypto-rust` (`OD-28`).
//!
//! - [`EspRngSource`]: wraps `esp_hal::rng::Rng` (hardware TRNG backed by RF entropy when
//!   BLE or Wi-Fi is active).
//! - [`EspHwAes`]: wraps `esp_hal::aes::Aes` (hardware AES-128 block accelerator) as an
//!   [`od_crypto_rust::BlockCipher128`], so `ccm::Ccm` and `cmac::Cmac` execute all AES
//!   block operations on the ESP32-C3 hardware AES engine with zero custom crypto.
//! - [`EspCryptoBackend`]: software AES-128 fallback when the `AES` peripheral is not passed.

use core::cell::RefCell;
use core::convert::Infallible;

use esp_hal::aes::Aes;
use esp_hal::peripherals::AES;
use esp_hal::rng::Rng;
use od_crypto_rust::{BlockCipher128, RandomSource, RustCryptoBackend};

/// Hardware TRNG adapter wrapping `esp_hal::rng::Rng`.
#[derive(Clone, Copy)]
pub struct EspRngSource {
    rng: Rng,
}

impl EspRngSource {
    /// Creates a new ESP32 hardware RNG source.
    pub fn new() -> Self {
        Self { rng: Rng::new() }
    }
}

impl Default for EspRngSource {
    fn default() -> Self {
        Self::new()
    }
}

impl RandomSource for EspRngSource {
    type Error = Infallible;

    fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
        self.rng.read(dest);
        Ok(())
    }
}

/// Hardware AES-128 block encryptor backed by `esp_hal::aes::Aes`.
pub struct EspHwAes<'d> {
    aes: RefCell<Aes<'d>>,
}

impl<'d> EspHwAes<'d> {
    /// Wraps the ESP32 `AES` hardware peripheral.
    pub fn new(aes: AES<'d>) -> Self {
        Self {
            aes: RefCell::new(Aes::new(aes)),
        }
    }
}

impl BlockCipher128 for EspHwAes<'_> {
    fn encrypt_block(&self, key: &[u8; 16], block: &mut [u8; 16]) {
        self.aes.borrow_mut().encrypt(block, *key);
    }
}

/// ESP32 [`od_proto::crypto::CryptoBackend`] using hardware TRNG + software AES-128 fallback.
pub type EspCryptoBackend<const SLOTS: usize = 4> = RustCryptoBackend<EspRngSource, SLOTS>;

/// ESP32 [`od_proto::crypto::CryptoBackend`] using hardware TRNG + hardware AES-128 accelerator.
pub type EspHwCryptoBackend<'d, const SLOTS: usize = 4> =
    RustCryptoBackend<EspRngSource, SLOTS, EspHwAes<'d>>;

/// Constructs an [`EspCryptoBackend`] backed by the ESP32 hardware TRNG (software AES fallback).
pub fn new_crypto_backend<const SLOTS: usize>() -> EspCryptoBackend<SLOTS> {
    RustCryptoBackend::new(EspRngSource::new())
}

/// Constructs an [`EspHwCryptoBackend`] backed by ESP32 hardware TRNG + hardware AES-128.
pub fn new_hw_crypto_backend<'d, const SLOTS: usize>(
    aes: AES<'d>,
) -> EspHwCryptoBackend<'d, SLOTS> {
    RustCryptoBackend::with_aes_engine(EspRngSource::new(), EspHwAes::new(aes))
}
