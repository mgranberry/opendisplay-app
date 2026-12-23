//! Shared C ABI validator and key-context adapter for OpenThread platform crypto
//! hooks (`openthread/platform/crypto.h`: `otPlatCryptoAes*`, `otPlatCryptoRandom*`).
//!
//! Centralizes raw pointer, context-size, key-length, in-place `input == output`
//! aliasing, and volatile key-scrubbing invariants in `od-device` (`OD-193`) so
//! bare-metal platform crates (`od-nrf`, future Thread-enabled `od-esp32` C6/H2 and
//! `od-efr32`) expose thin 1-line `#[no_mangle] extern "C"` wrappers backed by a
//! single Kani-proved implementation.

use core::ffi::c_void;

/// `OT_ERROR_NONE` (`openthread/error.h`).
pub const OT_ERROR_NONE: u32 = 0;
/// `OT_ERROR_FAILED` (`openthread/error.h`).
pub const OT_ERROR_FAILED: u32 = 1;
/// `OT_ERROR_INVALID_ARGS` (`openthread/error.h`).
pub const OT_ERROR_INVALID_ARGS: u32 = 7;
/// AES-128 key and block size in bytes required by Thread 1.x MLE/MAC.
pub const OT_AES128_KEY_BYTES: usize = 16;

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
    while i < OT_AES128_KEY_BYTES {
        core::ptr::write_volatile(ptr.add(i), 0);
        i += 1;
    }
}

/// Validates and zero-initializes an OpenThread AES-128 context (`otPlatCryptoAesInit`).
///
/// # Safety
/// If `context` is non-null, it must point to a valid `OtCryptoContext`, and if
/// `(*context).m_context` is non-null with `m_context_size >= 16`, that buffer must be
/// writable for `OT_AES128_KEY_BYTES` bytes.
pub unsafe fn ot_aes_init(context: *mut OtCryptoContext) -> u32 {
    if context.is_null() {
        return OT_ERROR_INVALID_ARGS;
    }
    let ctx = &mut *context;
    if ctx.m_context.is_null() || usize::from(ctx.m_context_size) < OT_AES128_KEY_BYTES {
        return OT_ERROR_FAILED;
    }
    volatile_zero_16(ctx.m_context.cast::<u8>());
    OT_ERROR_NONE
}

/// Validates and copies a 16-byte literal AES-128 key into `context` (`otPlatCryptoAesSetKey`).
///
/// Rejects null pointers, undersized contexts (`< 16` B), PSA key-ref-only keys (`m_key == null`),
/// and non-AES-128 key lengths (`m_key_length != 16`) without mutating existing context bytes.
///
/// # Safety
/// Non-null `context`, `(*context).m_context`, `key`, and `(*key).m_key` pointers must
/// reference valid readable/writable storage matching their declared byte lengths.
pub unsafe fn ot_aes_set_key(context: *mut OtCryptoContext, key: *const OtCryptoKey) -> u32 {
    if context.is_null() || key.is_null() {
        return OT_ERROR_INVALID_ARGS;
    }
    let ctx = &mut *context;
    let k = &*key;
    if ctx.m_context.is_null()
        || usize::from(ctx.m_context_size) < OT_AES128_KEY_BYTES
        || k.m_key.is_null()
        || usize::from(k.m_key_length) != OT_AES128_KEY_BYTES
    {
        return OT_ERROR_FAILED;
    }
    let dst = ctx.m_context.cast::<u8>();
    let mut i = 0usize;
    while i < OT_AES128_KEY_BYTES {
        *dst.add(i) = *k.m_key.add(i);
        i += 1;
    }
    OT_ERROR_NONE
}

/// Encrypts one 16-byte AES-128-ECB block (`otPlatCryptoAesEncrypt`) using `encrypt_ecb`.
///
/// Copies `input` into a stack buffer before writing `output` so in-place callers
/// (`input == output`) are sound, leaves `output` untouched if `encrypt_ecb` fails,
/// and unconditionally volatile-scrubs its stack key copy before returning.
///
/// # Safety
/// Non-null `context` / `(*context).m_context` (`>= 16` B), `input` (`16` B readable),
/// and `output` (`16` B writable; may alias `input`) must point to valid memory.
pub unsafe fn ot_aes_encrypt_with(
    context: *mut OtCryptoContext,
    input: *const u8,
    output: *mut u8,
    encrypt_ecb: impl FnOnce(
        &[u8; OT_AES128_KEY_BYTES],
        &[u8; OT_AES128_KEY_BYTES],
        &mut [u8; OT_AES128_KEY_BYTES],
    ) -> Result<(), ()>,
) -> u32 {
    if context.is_null() || input.is_null() || output.is_null() {
        return OT_ERROR_INVALID_ARGS;
    }
    let ctx = &*context;
    if ctx.m_context.is_null() || usize::from(ctx.m_context_size) < OT_AES128_KEY_BYTES {
        return OT_ERROR_FAILED;
    }
    let mut key = [0u8; OT_AES128_KEY_BYTES];
    let mut in_block = [0u8; OT_AES128_KEY_BYTES];
    let mut out_block = [0u8; OT_AES128_KEY_BYTES];
    let key_ptr = ctx.m_context.cast::<u8>();
    let mut i = 0usize;
    while i < OT_AES128_KEY_BYTES {
        key[i] = *key_ptr.add(i);
        in_block[i] = *input.add(i);
        i += 1;
    }
    let res = encrypt_ecb(&key, &in_block, &mut out_block);
    volatile_zero_16(key.as_mut_ptr());
    if res.is_err() {
        return OT_ERROR_FAILED;
    }
    let mut j = 0usize;
    while j < OT_AES128_KEY_BYTES {
        *output.add(j) = out_block[j];
        j += 1;
    }
    OT_ERROR_NONE
}

/// Scrubs the 16-byte AES-128 key stored in `context` (`otPlatCryptoAesFree`).
///
/// # Safety
/// If `context` is non-null, it must point to a valid `OtCryptoContext` whose non-null
/// `m_context` (`>= 16` B) is writable for `OT_AES128_KEY_BYTES` bytes.
pub unsafe fn ot_aes_free(context: *mut OtCryptoContext) -> u32 {
    if context.is_null() {
        return OT_ERROR_INVALID_ARGS;
    }
    let ctx = &mut *context;
    if ctx.m_context.is_null() || usize::from(ctx.m_context_size) < OT_AES128_KEY_BYTES {
        return OT_ERROR_FAILED;
    }
    volatile_zero_16(ctx.m_context.cast::<u8>());
    OT_ERROR_NONE
}

/// Fills `buffer[..size]` with CSPRNG bytes (`otPlatCryptoRandomGet`).
///
/// Returns `OT_ERROR_NONE` immediately when `size == 0` (even if `buffer` is null).
///
/// # Safety
/// When `size > 0` and `buffer` is non-null, `buffer` must be writable for `size` bytes.
pub unsafe fn ot_random_get_with(
    buffer: *mut u8,
    size: u16,
    fill_random: impl FnOnce(&mut [u8]) -> Result<(), ()>,
) -> u32 {
    if size == 0 {
        return OT_ERROR_NONE;
    }
    if buffer.is_null() {
        return OT_ERROR_INVALID_ARGS;
    }
    let out = core::slice::from_raw_parts_mut(buffer, usize::from(size));
    match fill_random(out) {
        Ok(()) => OT_ERROR_NONE,
        Err(()) => OT_ERROR_FAILED,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ot_aes_inplace_encrypt_error_preservation_and_free_zeroize() {
        let mut storage = [0xAAu8; 32];
        let mut ctx = OtCryptoContext {
            m_context: storage.as_mut_ptr().cast::<c_void>(),
            m_context_size: 32,
        };
        assert_eq!(unsafe { ot_aes_init(&mut ctx) }, 0);
        assert_eq!(&storage[..16], &[0u8; 16]);

        let raw_key = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D,
            0x0E, 0x0F,
        ];
        let key_desc = OtCryptoKey {
            m_key: raw_key.as_ptr(),
            m_key_length: 16,
            m_key_ref: 0,
        };
        assert_eq!(unsafe { ot_aes_set_key(&mut ctx, &key_desc) }, 0);
        assert_eq!(&storage[..16], &raw_key);

        // Wrong key length rejects without overwriting stored key.
        let bad_key = OtCryptoKey {
            m_key: [0xFFu8; 32].as_ptr(),
            m_key_length: 32,
            m_key_ref: 0,
        };
        assert_eq!(unsafe { ot_aes_set_key(&mut ctx, &bad_key) }, 1);
        assert_eq!(&storage[..16], &raw_key);

        // In-place encryption (`input == output`) succeeds cleanly.
        let mut block = [0x55u8; 16];
        let rc = unsafe {
            ot_aes_encrypt_with(
                &mut ctx,
                block.as_ptr(),
                block.as_mut_ptr(),
                |k, inp, out| {
                    for i in 0..16 {
                        out[i] = inp[i] ^ k[i];
                    }
                    Ok(())
                },
            )
        };
        assert_eq!(rc, 0);
        for (i, &b) in block.iter().enumerate() {
            assert_eq!(b, 0x55 ^ (i as u8));
        }

        // Engine failure leaves output untouched.
        let snapshot = block;
        let rc_err = unsafe {
            ot_aes_encrypt_with(&mut ctx, block.as_ptr(), block.as_mut_ptr(), |_, _, out| {
                *out = [0xEE; 16];
                Err(())
            })
        };
        assert_eq!(rc_err, 1);
        assert_eq!(block, snapshot);

        // Free scrubs stored key bytes.
        assert_eq!(unsafe { ot_aes_free(&mut ctx) }, 0);
        assert_eq!(&storage[..16], &[0u8; 16]);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Proves OpenThread C crypto FFI pointer/length validation against independent
    /// `openthread/error.h` literals (`0 = NONE`, `1 = FAILED`, `7 = INVALID_ARGS`),
    /// fail-closed preservation on bad inputs or hardware errors, sound in-place
    /// `input == output` aliasing, and unconditional key scrubbing on `ot_aes_free`.
    #[kani::proof]
    #[kani::unwind(18)]
    fn proof_ot_plat_crypto_ffi_bounds_inplace_aliasing_and_zeroize() {
        const EXPECTED_NONE: u32 = 0;
        const EXPECTED_FAILED: u32 = 1;
        const EXPECTED_INVALID_ARGS: u32 = 7;

        let witness: usize = kani::any();
        kani::assume(witness < 16);

        // 1. Null context pointer rejects with INVALID_ARGS (7) across all AES entry points.
        assert!(unsafe { ot_aes_init(core::ptr::null_mut()) } == EXPECTED_INVALID_ARGS);
        let dummy_key_bytes: [u8; 16] = kani::any();
        let valid_key = OtCryptoKey {
            m_key: dummy_key_bytes.as_ptr(),
            m_key_length: 16,
            m_key_ref: 0,
        };
        assert!(
            unsafe { ot_aes_set_key(core::ptr::null_mut(), &valid_key) } == EXPECTED_INVALID_ARGS
        );
        let mut buf: [u8; 16] = kani::any();
        assert!(
            unsafe {
                ot_aes_encrypt_with(
                    core::ptr::null_mut(),
                    buf.as_ptr(),
                    buf.as_mut_ptr(),
                    |_, _, _| {
                        panic!("unreachable on null context");
                    },
                )
            } == EXPECTED_INVALID_ARGS
        );
        assert!(unsafe { ot_aes_free(core::ptr::null_mut()) } == EXPECTED_INVALID_ARGS);

        // 2. Undersized context (< 16 B) or null m_context rejects with FAILED (1) without write.
        let mut storage: [u8; 16] = kani::any();
        let orig_byte = storage[witness];
        let short_size: u16 = kani::any();
        kani::assume(short_size < 16);
        let mut short_ctx = OtCryptoContext {
            m_context: storage.as_mut_ptr().cast::<c_void>(),
            m_context_size: short_size,
        };
        assert!(unsafe { ot_aes_init(&mut short_ctx) } == EXPECTED_FAILED);
        assert!(unsafe { ot_aes_set_key(&mut short_ctx, &valid_key) } == EXPECTED_FAILED);
        assert!(
            unsafe {
                ot_aes_encrypt_with(&mut short_ctx, buf.as_ptr(), buf.as_mut_ptr(), |_, _, _| {
                    panic!("unreachable on undersized context");
                })
            } == EXPECTED_FAILED
        );
        assert!(unsafe { ot_aes_free(&mut short_ctx) } == EXPECTED_FAILED);
        assert!(storage[witness] == orig_byte);

        // 3. Valid context (>= 16 B): init -> set_key -> bad set_key preserves key ->
        //    in-place encrypt (`input == output`) -> engine failure preserves output -> free scrubs key.
        let ctx_size: u16 = kani::any();
        kani::assume(ctx_size >= 16);
        let mut ctx = OtCryptoContext {
            m_context: storage.as_mut_ptr().cast::<c_void>(),
            m_context_size: ctx_size,
        };
        assert!(unsafe { ot_aes_init(&mut ctx) } == EXPECTED_NONE);
        assert!(storage[witness] == 0);

        assert!(unsafe { ot_aes_set_key(&mut ctx, core::ptr::null()) } == EXPECTED_INVALID_ARGS);
        assert!(unsafe { ot_aes_set_key(&mut ctx, &valid_key) } == EXPECTED_NONE);
        assert!(storage[witness] == dummy_key_bytes[witness]);

        let bad_key_len: u16 = kani::any();
        kani::assume(bad_key_len != 16);
        let bad_len_key = OtCryptoKey {
            m_key: dummy_key_bytes.as_ptr(),
            m_key_length: bad_key_len,
            m_key_ref: 0,
        };
        assert!(unsafe { ot_aes_set_key(&mut ctx, &bad_len_key) } == EXPECTED_FAILED);
        assert!(storage[witness] == dummy_key_bytes[witness]);

        let orig_plain = buf[witness];
        let engine_ok: bool = kani::any();
        let rc = unsafe {
            ot_aes_encrypt_with(&mut ctx, buf.as_ptr(), buf.as_mut_ptr(), |k, inp, out| {
                let mut idx = 0usize;
                while idx < 16 {
                    out[idx] = inp[idx] ^ k[idx].rotate_left(1);
                    idx += 1;
                }
                if engine_ok {
                    Ok(())
                } else {
                    Err(())
                }
            })
        };
        kani::cover!(engine_ok, "ot_aes_encrypt_inplace_ok");
        kani::cover!(!engine_ok, "ot_aes_encrypt_engine_err_preserves_out");
        if engine_ok {
            assert!(rc == EXPECTED_NONE);
            assert!(buf[witness] == (orig_plain ^ dummy_key_bytes[witness].rotate_left(1)));
        } else {
            assert!(rc == EXPECTED_FAILED);
            assert!(buf[witness] == orig_plain);
        }

        assert!(unsafe { ot_aes_free(&mut ctx) } == EXPECTED_NONE);
        assert!(storage[witness] == 0);

        // 4. Random FFI contract: size == 0 accepts null; size > 0 rejects null and bounds writes.
        assert!(
            unsafe {
                ot_random_get_with(core::ptr::null_mut(), 0, |_| {
                    panic!("unreachable when size == 0");
                })
            } == EXPECTED_NONE
        );
        let req_len: u16 = kani::any();
        kani::assume(req_len > 0 && req_len <= 16);
        assert!(
            unsafe {
                ot_random_get_with(core::ptr::null_mut(), req_len, |_| {
                    panic!("unreachable when buffer == null");
                })
            } == EXPECTED_INVALID_ARGS
        );
        let mut rnd_buf = [0xCCu8; 16];
        let rng_ok: bool = kani::any();
        let r_rc = unsafe {
            ot_random_get_with(rnd_buf.as_mut_ptr(), req_len, |slice| {
                if !rng_ok {
                    return Err(());
                }
                let mut idx = 0usize;
                while idx < slice.len() {
                    slice[idx] = 0x37;
                    idx += 1;
                }
                Ok(())
            })
        };
        kani::cover!(rng_ok, "ot_random_fill_ok");
        kani::cover!(!rng_ok, "ot_random_fill_err");
        if rng_ok {
            assert!(r_rc == EXPECTED_NONE);
            if witness < usize::from(req_len) {
                assert!(rnd_buf[witness] == 0x37);
            } else {
                assert!(rnd_buf[witness] == 0xCC);
            }
        } else {
            assert!(r_rc == EXPECTED_FAILED);
            assert!(rnd_buf[witness] == 0xCC);
        }
    }
}
