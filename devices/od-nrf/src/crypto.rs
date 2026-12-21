//! Nordic nRF52 hardware RNG + `od-crypto-rust` backend adapter (`OD-28`).
//!
//! Because `nrf-sdc` borrows the nRF52840 `RNG` peripheral for the lifetime of the BLE
//! controller, [`NrfSeededRng`] seeds a `ChaCha12Rng` CSPRNG from 32 bytes of hardware
//! `embassy_nrf::rng::Rng::blocking_fill_bytes` at boot before handing `RNG` to `nrf-sdc`.
//! Callers that retain exclusive ownership of `RNG` can also use [`NrfDirectRng`].

use core::convert::Infallible;

use embassy_nrf::mode::Mode;
use embassy_nrf::rng::Rng;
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

/// nRF52 [`od_proto::crypto::CryptoBackend`] combining hardware-seeded CSPRNG with `od-crypto-rust`.
pub type NrfCryptoBackend<const SLOTS: usize = 4> = RustCryptoBackend<NrfSeededRng, SLOTS>;

/// Constructs an [`NrfCryptoBackend`] seeded from the nRF52840 hardware `RNG`.
pub fn new_crypto_backend<const SLOTS: usize, M: Mode>(
    rng: &mut Rng<'_, M>,
) -> NrfCryptoBackend<SLOTS> {
    RustCryptoBackend::new(NrfSeededRng::from_hw_rng(rng))
}
