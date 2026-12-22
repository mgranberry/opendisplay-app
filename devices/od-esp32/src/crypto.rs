//! ESP32\* hardware TRNG + capability-gated hardware crypto adapters (`OD-28`, `OD-184`).
//!
//! Feature-gated per silicon capability so each ESP32\* board compiles ONLY the hardware
//! crypto peripherals its chip actually has and uses:
//! - Always enabled: [`EspRngSource`] (hardware TRNG via `esp_hal::rng::Rng`) and
//!   [`EspCryptoBackend`] (software AES-128 fallback).
//! - `feature = "hw-aes"` (ESP32, S2, S3, C3, C5, C6, H2): [`EspHwAes`] wrapping
//!   `esp_hal::aes::Aes` as [`od_crypto_rust::BlockCipher128`], plus boot-time HW-vs-SW
//!   parity checks ([`verify_hw_aes_engine_matches_software`]).
//! - `feature = "hw-sha"` (ESP32, S2, S3, C2, C3, C5, C6, H2): [`EspHwSha256`] wrapping
//!   `esp_hal::sha::Sha` as [`od_ota::sha256::OtaHasher`], plus boot-time HW-vs-SW
//!   parity check ([`verify_hw_sha256_matches_software`]).
//! - `feature = "hw-ecc"` (ESP32-C2, C5, C6, H2): [`EspHwEcc`] wrapping
//!   `esp_hal::ecc::Ecc` for P-256 point validation and scalar multiplication (zero ECC
//!   code compiled on chips without the ECC peripheral such as ESP32-C3/S3).

#[cfg(any(feature = "hw-aes", feature = "hw-sha", feature = "hw-ecc"))]
use core::cell::RefCell;
use core::convert::Infallible;

#[cfg(feature = "hw-aes")]
use esp_hal::aes::Aes;
#[cfg(feature = "hw-aes")]
use esp_hal::peripherals::AES;
use esp_hal::rng::Rng;
#[cfg(feature = "hw-aes")]
use od_crypto_rust::BlockCipher128;
use od_crypto_rust::{RandomSource, RustCryptoBackend};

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

/// ESP32 [`od_proto::crypto::CryptoBackend`] using hardware TRNG + software AES-128 fallback.
pub type EspCryptoBackend<const SLOTS: usize = 4> = RustCryptoBackend<EspRngSource, SLOTS>;

/// Constructs an [`EspCryptoBackend`] backed by the ESP32 hardware TRNG (software AES fallback).
pub fn new_crypto_backend<const SLOTS: usize>() -> EspCryptoBackend<SLOTS> {
    RustCryptoBackend::new(EspRngSource::new())
}

// ---------------------------------------------------------------------------
// Hardware AES-128 (`feature = "hw-aes"`)
// ---------------------------------------------------------------------------

/// Hardware AES-128 block encryptor backed by `esp_hal::aes::Aes`.
#[cfg(feature = "hw-aes")]
pub struct EspHwAes<'d> {
    aes: RefCell<Aes<'d>>,
}

#[cfg(feature = "hw-aes")]
impl<'d> EspHwAes<'d> {
    /// Wraps the ESP32 `AES` hardware peripheral.
    pub fn new(aes: AES<'d>) -> Self {
        Self {
            aes: RefCell::new(Aes::new(aes)),
        }
    }
}

#[cfg(feature = "hw-aes")]
impl BlockCipher128 for EspHwAes<'_> {
    fn encrypt_block(&self, key: &[u8; 16], block: &mut [u8; 16]) {
        self.aes.borrow_mut().encrypt(block, *key);
    }
}

/// ESP32 [`od_proto::crypto::CryptoBackend`] using hardware TRNG + hardware AES-128 accelerator.
#[cfg(feature = "hw-aes")]
pub type EspHwCryptoBackend<'d, const SLOTS: usize = 4> =
    RustCryptoBackend<EspRngSource, SLOTS, EspHwAes<'d>>;

/// Constructs an [`EspHwCryptoBackend`] backed by ESP32 hardware TRNG + hardware AES-128.
#[cfg(feature = "hw-aes")]
pub fn new_hw_crypto_backend<'d, const SLOTS: usize>(
    aes: AES<'d>,
) -> EspHwCryptoBackend<'d, SLOTS> {
    RustCryptoBackend::with_aes_engine(EspRngSource::new(), EspHwAes::new(aes))
}

/// Verifies on-chip that [`EspHwAes`] (ESP32 hardware AES-128 peripheral) produces
/// bit-for-bit identical AES-128-CCM-12 seal/open and AES-128-CMAC transcript MAC output
/// compared to pure-Rust [`od_crypto_rust::SoftwareAes128`] on the pinned v1 vector (`OD-28`).
#[cfg(feature = "hw-aes")]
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
#[cfg(feature = "hw-aes")]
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

// ---------------------------------------------------------------------------
// Hardware SHA-256 (`feature = "hw-sha"`)
// ---------------------------------------------------------------------------

/// Hardware SHA-256 streaming engine backed by `esp_hal::sha::Sha` (`OD-184`).
///
/// Uses `RefCell` interior mutability on single-core cooperative Embassy executors so
/// mutually-exclusive OTA transports (guarded by the board's `OTA_SLOT` lease) can share
/// one `'static` hardware SHA-256 engine via [`EspHwSha256::as_ota_hasher`].
#[cfg(feature = "hw-sha")]
pub struct EspHwSha256<'d> {
    digest: RefCell<esp_hal::sha::ShaDigest<'d, esp_hal::sha::Sha256, esp_hal::sha::Sha<'d>>>,
    dirty: core::cell::Cell<bool>,
}

#[cfg(feature = "hw-sha")]
impl<'d> EspHwSha256<'d> {
    /// Wraps the ESP32 `SHA` hardware peripheral in SHA-256 mode.
    pub fn new(sha: esp_hal::peripherals::SHA<'d>) -> Self {
        Self {
            digest: RefCell::new(esp_hal::sha::Sha::new(sha).start_owned::<esp_hal::sha::Sha256>()),
            dirty: core::cell::Cell::new(false),
        }
    }

    /// Resets any in-progress SHA-256 digest so the next `update` starts a fresh stream.
    pub fn reset(&self) {
        if self.dirty.replace(false) {
            let mut discard = [0u8; od_ota::sha256::SHA256_LEN];
            let mut digest = self.digest.borrow_mut();
            let Ok(()) = nb::block!(digest.finish(&mut discard));
        }
    }

    /// Absorbs `data` into the hardware SHA-256 engine.
    pub fn update(&self, mut data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.dirty.set(true);
        let mut digest = self.digest.borrow_mut();
        while !data.is_empty() {
            let Ok(remaining) = nb::block!(digest.update(data));
            data = remaining;
        }
    }

    /// Finalizes the hardware SHA-256 digest and resets the engine for the next stream.
    pub fn finalize(&self) -> [u8; od_ota::sha256::SHA256_LEN] {
        let mut out = [0u8; od_ota::sha256::SHA256_LEN];
        let mut digest = self.digest.borrow_mut();
        let Ok(()) = nb::block!(digest.finish(&mut out));
        self.dirty.set(false);
        out
    }

    /// Returns a lightweight [`od_ota::sha256::OtaHasher`] handle borrowing this engine.
    pub const fn as_ota_hasher(&self) -> EspHwSha256Ref<'_, 'd> {
        EspHwSha256Ref(self)
    }
}

#[cfg(feature = "hw-sha")]
impl od_ota::sha256::OtaHasher for EspHwSha256<'_> {
    fn reset(&mut self) {
        EspHwSha256::reset(self);
    }

    fn update(&mut self, data: &[u8]) {
        EspHwSha256::update(self, data);
    }

    fn finalize(&mut self) -> [u8; od_ota::sha256::SHA256_LEN] {
        EspHwSha256::finalize(self)
    }
}

/// Borrowed [`od_ota::sha256::OtaHasher`] adapter for a shared `'static` [`EspHwSha256`].
///
/// Callers must guarantee exclusive access across transports (e.g. via `OTA_SLOT` lease).
#[cfg(feature = "hw-sha")]
#[derive(Clone, Copy)]
pub struct EspHwSha256Ref<'a, 'd>(pub &'a EspHwSha256<'d>);

#[cfg(feature = "hw-sha")]
impl od_ota::sha256::OtaHasher for EspHwSha256Ref<'_, '_> {
    fn reset(&mut self) {
        self.0.reset();
    }

    fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    fn finalize(&mut self) -> [u8; od_ota::sha256::SHA256_LEN] {
        self.0.finalize()
    }
}

/// Verifies on-chip that [`EspHwSha256`] (ESP32 hardware SHA-256 peripheral) produces
/// bit-for-bit identical digests to pure-Rust [`od_ota::sha256::Sha256`] on FIPS 180-4
/// vectors (empty, `"abc"`, and chunked 56-byte padding boundary) plus abort/reset reuse (`OD-184`).
#[cfg(feature = "hw-sha")]
pub fn verify_hw_sha256_matches_software(hw: &EspHwSha256<'_>) -> bool {
    use od_ota::sha256::Sha256;

    // 1. Empty message
    hw.reset();
    if hw.finalize() != Sha256::digest(b"") {
        return false;
    }

    // 2. Short message ("abc") after an aborted partial stream + reset
    hw.update(b"discarded-partial-stream");
    hw.reset();
    hw.update(b"abc");
    if hw.finalize() != Sha256::digest(b"abc") {
        return false;
    }

    // 3. Multi-chunk 56-byte padding boundary (FIPS 180-4)
    let msg = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
    for chunk in msg.chunks(7) {
        hw.update(chunk);
    }
    hw.finalize() == Sha256::digest(msg)
}

// ---------------------------------------------------------------------------
// Hardware ECC P-256 (`feature = "hw-ecc"`, ESP32-C2 / C5 / C6 / H2)
// ---------------------------------------------------------------------------

/// Hardware P-256 ECC accelerator backed by `esp_hal::ecc::Ecc` (`OD-184`).
///
/// Compiled ONLY when `feature = "hw-ecc"` is enabled on ESP32\* chips with an ECC
/// peripheral (ESP32-C2, C5, C6, H2). Chips without hardware ECC (ESP32, S2, S3, C3)
/// compile zero ECC driver code and use pure-Rust `p256` under `od-crypto-rust/ecdh`.
#[cfg(feature = "hw-ecc")]
pub struct EspHwEcc<'d> {
    ecc: RefCell<esp_hal::ecc::Ecc<'d, esp_hal::Blocking>>,
}

#[cfg(feature = "hw-ecc")]
impl<'d> EspHwEcc<'d> {
    /// Initializes the ESP32 `ECC` hardware peripheral with default configuration.
    pub fn new(
        ecc: esp_hal::peripherals::ECC<'d>,
    ) -> Result<Self, esp_hal::ecc::ConfigError> {
        let driver = esp_hal::ecc::Ecc::new(ecc, esp_hal::ecc::Config::default())?;
        Ok(Self {
            ecc: RefCell::new(driver),
        })
    }

    /// Reverses a 32-byte big-endian coordinate/scalar into ESP32 ECC little-endian limb order.
    fn reverse_32(src: &[u8; 32]) -> [u8; 32] {
        let mut out = *src;
        out.reverse();
        out
    }

    /// Computes affine P-256 point multiplication `k * (Px, Py)` using hardware ECC.
    ///
    /// Inputs and output use big-endian SEC2 wire byte order (`X || Y`, 64 bytes).
    pub fn scalar_mult_p256(
        &self,
        scalar_be: &[u8; 32],
        point_xy_be: &[u8; 64],
    ) -> Result<[u8; 64], esp_hal::ecc::OperationError> {
        let mut px_be = [0u8; 32];
        let mut py_be = [0u8; 32];
        px_be.copy_from_slice(&point_xy_be[..32]);
        py_be.copy_from_slice(&point_xy_be[32..]);

        let k_le = Self::reverse_32(scalar_be);
        let px_le = Self::reverse_32(&px_be);
        let py_le = Self::reverse_32(&py_be);

        let mut ecc = self.ecc.borrow_mut();
        let handle = ecc.affine_point_multiplication(
            esp_hal::ecc::EllipticCurve::P256,
            &k_le,
            &px_le,
            &py_le,
        )?;
        let mut rx_le = [0u8; 32];
        let mut ry_le = [0u8; 32];
        handle.read_affine_point_result(&mut rx_le, &mut ry_le)?;

        let mut out = [0u8; 64];
        out[..32].copy_from_slice(&Self::reverse_32(&rx_le));
        out[32..].copy_from_slice(&Self::reverse_32(&ry_le));
        Ok(out)
    }
}
