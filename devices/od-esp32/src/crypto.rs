//! ESP32\* single-init platform crypto provider (`OD-28`, `OD-184`, `OD-193`).
//!
//! Chip features (`esp32c3`, future `esp32c6`/`esp32s3`/`esp32c2`, etc.) select exact
//! silicon crypto accelerators at compile time inside `od-esp32`, initialized once at
//! boot via [`init`] with zero crypto feature flags scattered across board `Cargo.toml`s:
//! - Hardware TRNG: [`EspRngSource`] via `esp_hal::rng::Rng` (all ESP32\* chips).
//! - Hardware AES-128: [`EspHwAes`] via `esp_hal::aes::Aes` (all except ESP32-C2; zero `aes` crate in flash).
//! - Hardware SHA-256: [`EspHwSha256`] via `esp_hal::sha::Sha` (all ESP32\* chips; zero `sha2` crate in flash).
//! - Hardware ECC P-256: [`EspHwEcc`] via `esp_hal::ecc::Ecc` on ESP32-C2/C5/C6/H2 (`SoftwareP256` on C3/S2/S3).

use core::cell::RefCell;
use core::convert::Infallible;

#[cfg(not(feature = "esp32c2"))]
use esp_hal::aes::Aes;
#[cfg(not(feature = "esp32c2"))]
use esp_hal::peripherals::AES;
use esp_hal::rng::Rng;
use od_crypto_rust::sec2::ecdh::P256Provider;
#[cfg(not(any(
    feature = "esp32c2",
    feature = "esp32c5",
    feature = "esp32c6",
    feature = "esp32h2"
)))]
use od_crypto_rust::sec2::ecdh::SoftwareP256;
use od_crypto_rust::{BlockCipher128, RandomSource, RustCryptoBackend};
use static_cell::StaticCell;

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

// ---------------------------------------------------------------------------
// Hardware AES-128 (ESP32, S2, S3, C3, C5, C6, H2)
// ---------------------------------------------------------------------------

/// Hardware AES-128 block encryptor backed by `esp_hal::aes::Aes`.
#[cfg(not(feature = "esp32c2"))]
pub struct EspHwAes<'d> {
    aes: RefCell<Aes<'d>>,
}

#[cfg(not(feature = "esp32c2"))]
impl<'d> EspHwAes<'d> {
    /// Wraps the ESP32 `AES` hardware peripheral.
    pub fn new(aes: AES<'d>) -> Self {
        Self {
            aes: RefCell::new(Aes::new(aes)),
        }
    }
}

#[cfg(not(feature = "esp32c2"))]
impl BlockCipher128 for EspHwAes<'_> {
    fn encrypt_block(&self, key: &[u8; 16], block: &mut [u8; 16]) {
        self.aes.borrow_mut().encrypt(block, *key);
    }
}

/// ESP32 [`od_proto::crypto::CryptoBackend`] using hardware TRNG + hardware AES-128 accelerator.
#[cfg(not(feature = "esp32c2"))]
pub type EspHwCryptoBackend<'d, const SLOTS: usize = 4> =
    RustCryptoBackend<EspRngSource, SLOTS, EspHwAes<'d>>;

// ---------------------------------------------------------------------------
// Hardware SHA-256 (all ESP32\* chips)
// ---------------------------------------------------------------------------

/// Hardware SHA-256 streaming engine backed by `esp_hal::sha::Sha` (`OD-184`, `OD-193`).
pub struct EspHwSha256<'d> {
    digest: RefCell<esp_hal::sha::ShaDigest<'d, esp_hal::sha::Sha256, esp_hal::sha::Sha<'d>>>,
    dirty: core::cell::Cell<bool>,
}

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
#[derive(Clone, Copy)]
pub struct EspHwSha256Ref<'a, 'd>(pub &'a EspHwSha256<'d>);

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

// ---------------------------------------------------------------------------
// Hardware ECC P-256 (ESP32-C2 / C5 / C6 / H2)
// ---------------------------------------------------------------------------

/// Hardware P-256 ECC accelerator backed by `esp_hal::ecc::Ecc` (`OD-184`, `OD-193`).
#[cfg(any(
    feature = "esp32c2",
    feature = "esp32c5",
    feature = "esp32c6",
    feature = "esp32h2"
))]
pub struct EspHwEcc<'d> {
    ecc: RefCell<esp_hal::ecc::Ecc<'d, esp_hal::Blocking>>,
}

#[cfg(any(
    feature = "esp32c2",
    feature = "esp32c5",
    feature = "esp32c6",
    feature = "esp32h2"
))]
impl<'d> EspHwEcc<'d> {
    const P256_FIELD_P_BE: [u8; 32] = [
        0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xFF,
    ];

    const P256_ORDER_N_BE: [u8; 32] = [
        0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xBC, 0xE6, 0xFA, 0xAD, 0xA7, 0x17, 0x9E, 0x84, 0xF3, 0xB9, 0xCA, 0xC2, 0xFC, 0x63,
        0x25, 0x51,
    ];

    const P256_GENERATOR_XY_BE: [u8; 64] = [
        0x6B, 0x17, 0xD1, 0xF2, 0xE1, 0x2C, 0x42, 0x47, 0xF8, 0xBC, 0xE6, 0xE5, 0x63, 0xA4, 0x40,
        0xF2, 0x77, 0x03, 0x7D, 0x81, 0x2D, 0xEB, 0x33, 0xA0, 0xF4, 0xA1, 0x39, 0x45, 0xD8, 0x98,
        0xC2, 0x96, 0x4F, 0xE3, 0x42, 0xE2, 0xFE, 0x1A, 0x7F, 0x9B, 0x8E, 0xE7, 0xEB, 0x4A, 0x7C,
        0x0F, 0x9E, 0x16, 0x2B, 0xCE, 0x33, 0x57, 0x6B, 0x31, 0x5E, 0xCE, 0xCB, 0xB6, 0x40, 0x68,
        0x37, 0xBF, 0x51, 0xF5,
    ];

    pub fn new(ecc: esp_hal::peripherals::ECC<'d>) -> Result<Self, esp_hal::ecc::ConfigError> {
        let driver = esp_hal::ecc::Ecc::new(ecc, esp_hal::ecc::Config::default())?;
        Ok(Self {
            ecc: RefCell::new(driver),
        })
    }

    fn reverse_32(src: &[u8; 32]) -> [u8; 32] {
        let mut out = *src;
        out.reverse();
        out
    }

    fn is_valid_scalar_be(scalar_be: &[u8; 32]) -> bool {
        *scalar_be != [0u8; 32] && *scalar_be < Self::P256_ORDER_N_BE
    }

    fn split_reduced_point_be(point_xy_be: &[u8; 64]) -> Option<([u8; 32], [u8; 32])> {
        let mut px_be = [0u8; 32];
        let mut py_be = [0u8; 32];
        px_be.copy_from_slice(&point_xy_be[..32]);
        py_be.copy_from_slice(&point_xy_be[32..]);
        if px_be >= Self::P256_FIELD_P_BE || py_be >= Self::P256_FIELD_P_BE {
            return None;
        }
        Some((px_be, py_be))
    }

    pub fn scalar_mult_p256(
        &self,
        scalar_be: &[u8; 32],
        point_xy_be: &[u8; 64],
    ) -> Result<[u8; 64], od_crypto_rust::sec2::ecdh::EcdhError> {
        use od_crypto_rust::sec2::ecdh::EcdhError;

        if !Self::is_valid_scalar_be(scalar_be) {
            return Err(EcdhError::InvalidScalar);
        }
        let Some((px_be, py_be)) = Self::split_reduced_point_be(point_xy_be) else {
            return Err(EcdhError::BadPoint);
        };
        let k_le = Self::reverse_32(scalar_be);
        let px_le = Self::reverse_32(&px_be);
        let py_le = Self::reverse_32(&py_be);

        let mut ecc = self.ecc.borrow_mut();
        let handle = ecc
            .affine_point_verification_multiplication(
                esp_hal::ecc::EllipticCurve::P256,
                &k_le,
                &px_le,
                &py_le,
            )
            .map_err(|_| EcdhError::BadPoint)?;
        if !handle.success() {
            return Err(EcdhError::BadPoint);
        }
        let mut rx_le = [0u8; 32];
        let mut ry_le = [0u8; 32];
        handle
            .read_affine_point_result(&mut rx_le, &mut ry_le)
            .map_err(|_| EcdhError::BadPoint)?;
        if rx_le == [0u8; 32] && ry_le == [0u8; 32] {
            return Err(EcdhError::BadPoint);
        }

        let mut out = [0u8; 64];
        out[..32].copy_from_slice(&Self::reverse_32(&rx_le));
        out[32..].copy_from_slice(&Self::reverse_32(&ry_le));
        Ok(out)
    }
}

#[cfg(any(
    feature = "esp32c2",
    feature = "esp32c5",
    feature = "esp32c6",
    feature = "esp32h2"
))]
impl P256Provider for EspHwEcc<'_> {
    fn is_valid_point(&self, pub_xy: &[u8; 64]) -> bool {
        let Some((px_be, py_be)) = Self::split_reduced_point_be(pub_xy) else {
            return false;
        };
        let px_le = Self::reverse_32(&px_be);
        let py_le = Self::reverse_32(&py_be);
        let mut ecc = self.ecc.borrow_mut();
        ecc.affine_point_verification(esp_hal::ecc::EllipticCurve::P256, &px_le, &py_le)
            .is_ok_and(|h| h.success())
    }

    fn public_from_scalar(
        &self,
        scalar: &[u8; 32],
    ) -> Result<[u8; 64], od_crypto_rust::sec2::ecdh::EcdhError> {
        self.scalar_mult_p256(scalar, &Self::P256_GENERATOR_XY_BE)
    }

    fn agree_with_scalar(
        &self,
        scalar: &[u8; 32],
        peer_xy: &[u8; 64],
    ) -> Result<[u8; 32], od_crypto_rust::sec2::ecdh::EcdhError> {
        let point = self.scalar_mult_p256(scalar, peer_xy)?;
        let mut z = [0u8; 32];
        z.copy_from_slice(&point[..32]);
        Ok(z)
    }
}

// ---------------------------------------------------------------------------
// Single-init ESP32-C3 platform crypto singleton (`OD-193`)
// ---------------------------------------------------------------------------

/// Single-init ESP32-C3 platform crypto bundle (HW TRNG + HW AES-128 + HW SHA-256 + P-256).
#[cfg(feature = "esp32c3")]
pub struct EspCrypto {
    aes: EspHwAes<'static>,
    sha256: EspHwSha256<'static>,
    p256: SoftwareP256,
}

#[cfg(feature = "esp32c3")]
impl EspCrypto {
    /// Fills `dest` directly from the ESP32-C3 hardware TRNG.
    pub fn fill_random(&self, dest: &mut [u8]) {
        EspRngSource::new().fill_bytes(dest);
    }

    /// Returns the hardware AES-128 block engine (`EspHwAes`).
    pub fn aes_engine(&self) -> &dyn BlockCipher128 {
        &self.aes
    }

    /// Returns the P-256 ECDH provider (`SoftwareP256` on ESP32-C3).
    pub fn p256_engine(&self) -> &dyn P256Provider {
        &self.p256
    }

    /// Returns a borrowed [`od_ota::sha256::OtaHasher`] backed by hardware SHA-256.
    pub const fn sha256(&'static self) -> EspHwSha256Ref<'static, 'static> {
        self.sha256.as_ota_hasher()
    }
}

/// Initializes ESP32-C3 hardware crypto peripherals once at boot.
#[cfg(feature = "esp32c3")]
pub fn init(
    aes: AES<'static>,
    sha: esp_hal::peripherals::SHA<'static>,
) -> &'static EspCrypto {
    static CRYPTO: StaticCell<EspCrypto> = StaticCell::new();
    CRYPTO.init(EspCrypto {
        aes: EspHwAes::new(aes),
        sha256: EspHwSha256::new(sha),
        p256: SoftwareP256,
    })
}
