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

    /// Fills `dest` directly from the ESP32 hardware TRNG.
    pub fn fill_bytes(&mut self, dest: &mut [u8]) {
        self.rng.read(dest);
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

/// Verifies on-chip that [`EspHwAes`] (ESP32 hardware AES-128 peripheral) produces
/// bit-for-bit identical AES-128-CCM-12 seal/open and AES-128-CMAC transcript MAC output
/// compared to pure-Rust [`od_crypto_rust::SoftwareAes128`] on the pinned v1 vector (`OD-28`).
pub fn verify_hw_aes_engine_matches_software(hw: &EspHwAes<'_>) -> bool {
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
    od_crypto_rust::cmac_transcript(hw, &KEY, b"od28-hw-sw-parity", &mut hw_mac);
    od_crypto_rust::cmac_transcript(&sw, &KEY, b"od28-hw-sw-parity", &mut sw_mac);
    hw_mac == sw_mac
}

/// Verifies on-chip that [`EspHwAes`] (ESP32 hardware AES-128 peripheral) produces
/// bit-for-bit identical AES-128-CCM-12 seal/open and AES-128-CMAC transcript MAC output
/// compared to pure-Rust [`od_crypto_rust::SoftwareAes128`] on the pinned v1 vector (`OD-28`).
pub fn verify_hw_aes_matches_software(hw: &mut EspHwCryptoBackend<'_, 2>) -> bool {
    use od_proto::crypto::{CryptoBackend, KeySlot};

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

    let slot = KeySlot(0);
    if hw.set_key::<Infallible>(slot, KEY).is_err() {
        return false;
    }
    let mut sw = new_crypto_backend::<2>();
    if sw.set_key::<Infallible>(slot, KEY).is_err() {
        return false;
    }

    let mut hw_buf = PLAINTEXT;
    let mut hw_tag = [0u8; 12];
    let mut sw_buf = PLAINTEXT;
    let mut sw_tag = [0u8; 12];
    if hw
        .seal_in_place(slot, &NONCE, &AAD, &mut hw_buf, &mut hw_tag)
        .is_err()
        || sw
            .seal_in_place(slot, &NONCE, &AAD, &mut sw_buf, &mut sw_tag)
            .is_err()
    {
        return false;
    }
    if hw_buf != EXPECTED_CT || hw_tag != EXPECTED_TAG || hw_buf != sw_buf || hw_tag != sw_tag {
        return false;
    }

    if hw
        .open_in_place(slot, &NONCE, &AAD, &mut hw_buf, &hw_tag)
        .is_err()
        || hw_buf != PLAINTEXT
    {
        return false;
    }

    let mut hw_mac = [0u8; 16];
    let mut sw_mac = [0u8; 16];
    if hw
        .transcript_mac(slot, b"od28-hw-sw-parity", &mut hw_mac)
        .is_err()
        || sw
            .transcript_mac(slot, b"od28-hw-sw-parity", &mut sw_mac)
            .is_err()
    {
        return false;
    }
    hw.clear_all_keys();
    sw.clear_all_keys();
    hw_mac == sw_mac
}
