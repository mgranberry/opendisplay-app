//! Nordic nRF52/nRF54 single-init platform crypto provider (`OD-28`, `OD-184`, `OD-193`).
//!
//! Initialized once at boot via [`init`]:
//! - `RNG`: harvests a 32-byte hardware TRNG master seed into [`NrfCrypto`] before handing
//!   exclusive `Rng` ownership to `nrf-sdc` for BLE controller operation.
//! - `ECB`: `nrf-mpsl` arbitrates `ECB` safely alongside BLE (`nrf-sdc`) and Thread
//!   (`nrf-802154`). [`NrfHwAes`] delegates single-block AES-128 encryption to
//!   `MultiprotocolServiceLayer::ecb_block_encrypt` with zero software `aes` crate in flash.
//! - `P-256` & `SHA-256`: `nRF52840` uses `SoftwareP256` (and `Sha256` inside `NrfOtaSink`);
//!   future `nRF54` (`CRACEN`) targets swap in hardware engines inside `od-nrf` with zero
//!   board `Cargo.toml` flag changes.

use core::convert::Infallible;

use embassy_nrf::interrupt::typelevel::Binding;
use embassy_nrf::mode::{Async, Mode};
use embassy_nrf::peripherals;
use embassy_nrf::rng::{self, Rng};
use embassy_nrf::Peri;
use nrf_mpsl::MultiprotocolServiceLayer;
use od_crypto_rust::sec2::ecdh::{P256Provider, SoftwareP256};
use od_crypto_rust::{BlockCipher128, RandomSource, RustCryptoBackend};
use rand_chacha::rand_core::{RngCore as _, SeedableRng as _};
use rand_chacha::ChaCha12Rng;
use static_cell::StaticCell;

/// Direct hardware TRNG adapter for callers that retain `embassy_nrf::rng::Rng`.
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

/// Hardware AES-128 block encryptor backed by `nrf-mpsl`'s arbitrated `ECB` peripheral (`OD-184`).
#[derive(Clone, Copy)]
pub struct NrfHwAes<'d> {
    mpsl: &'d MultiprotocolServiceLayer<'d>,
}

impl<'d> NrfHwAes<'d> {
    /// Wraps an initialized [`MultiprotocolServiceLayer`] reference to access hardware AES-128-ECB.
    pub const fn new(mpsl: &'d MultiprotocolServiceLayer<'d>) -> Self {
        Self { mpsl }
    }
}

impl BlockCipher128 for NrfHwAes<'_> {
    fn encrypt_block(&self, key: &[u8; 16], block: &mut [u8; 16]) {
        let mut out = [0u8; 16];
        let _ = self.mpsl.ecb_block_encrypt(key, block, &mut out);
        *block = out;
    }
}

/// nRF52 [`od_proto::crypto::CryptoBackend`] using hardware-seeded CSPRNG + MPSL hardware AES-128.
pub type NrfHwCryptoBackend<'d, const SLOTS: usize = 4> =
    RustCryptoBackend<NrfSeededRng, SLOTS, NrfHwAes<'d>>;

/// Single-init nRF52840 platform crypto bundle (`OD-193`).
pub struct NrfCrypto {
    base_seed: [u8; 32],
    aes: NrfHwAes<'static>,
    p256: SoftwareP256,
}

impl NrfCrypto {
    /// Returns a domain-separated 32-byte seed derived from the boot hardware TRNG sample.
    pub fn domain_seed(&self, domain_tag: u8) -> [u8; 32] {
        let mut seed = self.base_seed;
        seed[0] ^= domain_tag;
        seed
    }

    /// Creates a domain-separated [`NrfSeededRng`] (`0xA5` BLE, `0x5A` Thread, etc.).
    pub fn seeded_rng(&self, domain_tag: u8) -> NrfSeededRng {
        NrfSeededRng::from_seed(self.domain_seed(domain_tag))
    }

    /// Returns the platform AES-128 block engine (`NrfHwAes` over MPSL ECB).
    pub fn aes_engine(&self) -> &dyn BlockCipher128 {
        &self.aes
    }

    /// Returns the platform P-256 ECDH provider.
    pub fn p256_engine(&self) -> &dyn P256Provider {
        &self.p256
    }
}

/// Initializes nRF52840 platform crypto once at boot, harvesting hardware TRNG entropy
/// before returning `(&'static NrfCrypto, &'static mut Rng)` so `nrf-sdc` can take `Rng`.
pub fn init<I>(
    mpsl: &'static MultiprotocolServiceLayer<'static>,
    rng_peri: Peri<'static, peripherals::RNG>,
    irqs: I,
) -> (&'static NrfCrypto, &'static mut Rng<'static, Async>)
where
    I: Binding<embassy_nrf::interrupt::typelevel::RNG, rng::InterruptHandler<peripherals::RNG>>
        + 'static,
{
    static RNG_CELL: StaticCell<Rng<'static, Async>> = StaticCell::new();
    let rng = RNG_CELL.init(Rng::new(rng_peri, irqs));
    let mut base_seed = [0u8; 32];
    rng.blocking_fill_bytes(&mut base_seed);
    static CRYPTO: StaticCell<NrfCrypto> = StaticCell::new();
    let crypto = CRYPTO.init(NrfCrypto {
        base_seed,
        aes: NrfHwAes::new(mpsl),
        p256: SoftwareP256,
    });
    (crypto, rng)
}
