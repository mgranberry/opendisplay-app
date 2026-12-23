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

use core::cell::RefCell;
use core::convert::Infallible;
use core::ffi::c_void;
use core::sync::atomic::{AtomicPtr, Ordering};

use embassy_nrf::interrupt::typelevel::Binding;
use embassy_nrf::mode::{Async, Mode};
use embassy_nrf::peripherals;
use embassy_nrf::rng::{self, Rng};
use embassy_nrf::Peri;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::blocking_mutex::Mutex;
use nrf_mpsl::MultiprotocolServiceLayer;
use od_crypto_rust::sec2::ecdh::{P256Provider, SoftwareP256};
use od_crypto_rust::{BlockCipher128, RandomSource, RustCryptoBackend};
use rand_chacha::rand_core::{RngCore as _, SeedableRng as _};
use rand_chacha::ChaCha12Rng;
use static_cell::StaticCell;

/// Domain-separation tag for OpenThread's hardware-TRNG-seeded CSPRNG (`otPlatCryptoRandomGet`).
const OT_RNG_DOMAIN_TAG: u8 = 0x93;

/// Initialized `'static` [`NrfCrypto`] singleton pointer used by C/extern crypto hooks
/// (`otPlatCryptoAes*` and `trouble-host` BLE SMP AES-128).
static GLOBAL_CRYPTO: AtomicPtr<NrfCrypto> = AtomicPtr::new(core::ptr::null_mut());

/// Critical-section-protected hardware-TRNG-seeded CSPRNG backing `otPlatCryptoRandomGet`.
static OT_RNG: Mutex<CriticalSectionRawMutex, RefCell<Option<NrfSeededRng>>> =
    Mutex::new(RefCell::new(None));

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
    GLOBAL_CRYPTO.store((crypto as *const NrfCrypto).cast_mut(), Ordering::Release);
    (crypto, rng)
}

/// Hardware AES-128 block-encrypt hook invoked by `vendor/trouble-host` BLE SMP
/// (`AesCmac`, `ah`, `d1`, `c1`, `s1`) on bare-metal targets (`OD-193`).
#[no_mangle]
pub fn __od_trouble_aes128_encrypt_block(key: &[u8; 16], block: &mut [u8; 16]) {
    let crypto_ptr = GLOBAL_CRYPTO.load(Ordering::Acquire);
    assert!(
        !crypto_ptr.is_null(),
        "od_nrf::crypto::init must run before BLE SMP AES"
    );
    // SAFETY: `GLOBAL_CRYPTO` is initialized once from a `'static` `StaticCell<NrfCrypto>`.
    unsafe { (*crypto_ptr).aes.encrypt_block(key, block) };
}

// ---------------------------------------------------------------------------
// OpenThread C platform crypto overrides (`openthread/platform/crypto.h`)
// ---------------------------------------------------------------------------
//
// `libopenthread-{mtd,ftd}.a` compiles `crypto_platform.cpp` with `-ffunction-sections`
// and marks `otPlatCryptoAes*` and `otPlatCryptoRandom*` `OT_TOOL_WEAK`. Defining
// strong C overrides here routes all Thread MLE/MAC AES-128-ECB/CCM/CMAC operations
// through `nrf-mpsl` hardware `ECB` and Thread CSPRNG requests through the hardware-
// TRNG-seeded `ChaCha12Rng`, allowing `--gc-sections` to strip `mbedtls_aes_*`,
// `mbedtls_ctr_drbg_*`, `mbedtls_entropy_*`, `sCtrDrbgContext`, and `sEntropyContext`.

const OT_ERROR_NONE: u32 = 0;
const OT_ERROR_FAILED: u32 = 1;
const OT_ERROR_INVALID_ARGS: u32 = 7;
const AES128_KEY_BYTES: usize = 16;

/// C ABI mirror of `otCryptoKey` (`openthread/platform/crypto.h`).
#[repr(C)]
pub struct OtCryptoKey {
    pub m_key: *const u8,
    pub m_key_length: u16,
    pub m_key_ref: u32,
}

/// C ABI mirror of `otCryptoContext` (`openthread/platform/crypto.h`).
#[repr(C)]
pub struct OtCryptoContext {
    pub m_context: *mut c_void,
    pub m_context_size: u16,
}

#[inline]
unsafe fn volatile_zero_16(ptr: *mut u8) {
    let mut i = 0usize;
    while i < AES128_KEY_BYTES {
        core::ptr::write_volatile(ptr.add(i), 0);
        i += 1;
    }
}

/// Strong override for OpenThread `otPlatCryptoAesInit`.
#[no_mangle]
pub unsafe extern "C" fn otPlatCryptoAesInit(context: *mut OtCryptoContext) -> u32 {
    if context.is_null() {
        return OT_ERROR_INVALID_ARGS;
    }
    let ctx = &mut *context;
    if ctx.m_context.is_null() || usize::from(ctx.m_context_size) < AES128_KEY_BYTES {
        return OT_ERROR_FAILED;
    }
    volatile_zero_16(ctx.m_context.cast::<u8>());
    OT_ERROR_NONE
}

/// Strong override for OpenThread `otPlatCryptoAesSetKey`.
#[no_mangle]
pub unsafe extern "C" fn otPlatCryptoAesSetKey(
    context: *mut OtCryptoContext,
    key: *const OtCryptoKey,
) -> u32 {
    if context.is_null() || key.is_null() {
        return OT_ERROR_INVALID_ARGS;
    }
    let ctx = &mut *context;
    let k = &*key;
    if ctx.m_context.is_null()
        || usize::from(ctx.m_context_size) < AES128_KEY_BYTES
        || k.m_key.is_null()
        || usize::from(k.m_key_length) != AES128_KEY_BYTES
    {
        return OT_ERROR_FAILED;
    }
    core::ptr::copy_nonoverlapping(k.m_key, ctx.m_context.cast::<u8>(), AES128_KEY_BYTES);
    OT_ERROR_NONE
}

/// Strong override for OpenThread `otPlatCryptoAesEncrypt` backed by MPSL hardware `ECB`.
#[no_mangle]
pub unsafe extern "C" fn otPlatCryptoAesEncrypt(
    context: *mut OtCryptoContext,
    input: *const u8,
    output: *mut u8,
) -> u32 {
    if context.is_null() || input.is_null() || output.is_null() {
        return OT_ERROR_INVALID_ARGS;
    }
    let ctx = &*context;
    if ctx.m_context.is_null() || usize::from(ctx.m_context_size) < AES128_KEY_BYTES {
        return OT_ERROR_FAILED;
    }
    let crypto_ptr = GLOBAL_CRYPTO.load(Ordering::Acquire);
    if crypto_ptr.is_null() {
        return OT_ERROR_FAILED;
    }
    let mut key = [0u8; AES128_KEY_BYTES];
    let mut in_block = [0u8; AES128_KEY_BYTES];
    let mut out_block = [0u8; AES128_KEY_BYTES];
    core::ptr::copy_nonoverlapping(
        ctx.m_context.cast::<u8>(),
        key.as_mut_ptr(),
        AES128_KEY_BYTES,
    );
    core::ptr::copy_nonoverlapping(input, in_block.as_mut_ptr(), AES128_KEY_BYTES);
    let res = (*crypto_ptr)
        .aes
        .mpsl
        .ecb_block_encrypt(&key, &in_block, &mut out_block);
    volatile_zero_16(key.as_mut_ptr());
    if res.is_err() {
        return OT_ERROR_FAILED;
    }
    core::ptr::copy_nonoverlapping(out_block.as_ptr(), output, AES128_KEY_BYTES);
    OT_ERROR_NONE
}

/// Strong override for OpenThread `otPlatCryptoAesFree` (scrubs key bytes in place).
#[no_mangle]
pub unsafe extern "C" fn otPlatCryptoAesFree(context: *mut OtCryptoContext) -> u32 {
    if context.is_null() {
        return OT_ERROR_INVALID_ARGS;
    }
    let ctx = &mut *context;
    if ctx.m_context.is_null() || usize::from(ctx.m_context_size) < AES128_KEY_BYTES {
        return OT_ERROR_FAILED;
    }
    volatile_zero_16(ctx.m_context.cast::<u8>());
    OT_ERROR_NONE
}

/// Strong override for OpenThread `otPlatCryptoRandomInit` (seeded during [`init`]).
#[no_mangle]
pub extern "C" fn otPlatCryptoRandomInit() {}

/// Strong override for OpenThread `otPlatCryptoRandomDeinit`.
#[no_mangle]
pub extern "C" fn otPlatCryptoRandomDeinit() {}

/// Strong override for OpenThread `otPlatCryptoRandomGet` backed by hardware-seeded `ChaCha12Rng`.
///
/// Seeds `OT_RNG` lazily on first call from [`GLOBAL_CRYPTO`] so BLE-only targets (`nrf52`)
/// strip `OT_RNG` from `.bss` under `--gc-sections`.
#[no_mangle]
pub unsafe extern "C" fn otPlatCryptoRandomGet(buffer: *mut u8, size: u16) -> u32 {
    if size == 0 {
        return OT_ERROR_NONE;
    }
    if buffer.is_null() {
        return OT_ERROR_INVALID_ARGS;
    }
    let out = core::slice::from_raw_parts_mut(buffer, usize::from(size));
    OT_RNG.lock(|cell| {
        let mut slot = cell.borrow_mut();
        let rng = match slot.as_mut() {
            Some(existing) => existing,
            None => {
                let crypto_ptr = GLOBAL_CRYPTO.load(Ordering::Acquire);
                if crypto_ptr.is_null() {
                    return OT_ERROR_FAILED;
                }
                slot.insert((*crypto_ptr).seeded_rng(OT_RNG_DOMAIN_TAG))
            }
        };
        rng.fill_bytes(out);
        OT_ERROR_NONE
    })
}
