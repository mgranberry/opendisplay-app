//! Pinned OpenDisplay SEC2 primitives and KDF (`SECURITY_V2.md` §2, §8, §9).
//!
//! All helpers are allocation-free and `no_std`. Every KDF / CMAC / key-wrap helper has a
//! `*_with_engine` variant accepting any [`BlockCipher128`] (e.g. hardware AES-128); the
//! default functions delegate to [`SoftwareAes128`].

use core::fmt;

use od_proto::crypto::{CRYPTO_KEY_LEN, CRYPTO_NONCE_LEN, CRYPTO_TAG_LEN};
use zeroize::Zeroize;

#[cfg(feature = "sw-aes")]
use crate::SoftwareAes128;
use crate::{ccm_open_in_place, ccm_seal_in_place, cmac_parts, BlockCipher128};

/// SEC2 protocol version byte embedded in transcripts.
pub const SEC2_VERSION: u8 = 0x02;
/// Device UID length in bytes.
pub const UID_LEN: usize = 8;
/// P-256 uncompressed public key length (`X || Y`, without SEC1 `0x04` prefix).
pub const POINT_LEN: usize = 64;
/// Claim transcript (`Tc`) length in bytes.
pub const CLAIM_TRANSCRIPT_LEN: usize = 179;
/// Auth transcript (`Ta`) length in bytes.
pub const AUTH_TRANSCRIPT_LEN: usize = 178;
/// Single-use wrap nonce (`W` in claim flow, 13 zero bytes).
pub const WRAP_NONCE: [u8; CRYPTO_NONCE_LEN] = [0u8; CRYPTO_NONCE_LEN];
/// 6-digit claim verification code modulus.
const CODE_MODULUS: u32 = 1_000_000;

/// Maximum KDF input buffer: `1 + max_label(16) + 1 + max_ctx(179) + 2 = 199`.
const KDF_MAX_LABEL_LEN: usize = 16;
const KDF_MAX_CTX_LEN: usize = CLAIM_TRANSCRIPT_LEN;
const KDF_IN_MAX: usize = 1 + KDF_MAX_LABEL_LEN + 1 + KDF_MAX_CTX_LEN + 2;

/// Error returned by SEC2 KDF validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KdfError {
    UnknownLabel,
    InvalidContextLength,
}

/// Validates a normative SEC2 KDF label and its allowed context lengths (`SECURITY_V2.md` §2.3).
fn validate_label_and_ctx(label: &str, ctx_len: usize) -> Result<(), KdfError> {
    let ok = match label {
        "OD2/k-ext" | "OD2/k-conf" | "OD2/k-lan" | "OD2/v1-compat" => ctx_len == UID_LEN,
        "OD2/wrap" | "OD2/claim-c" | "OD2/claim-d" => ctx_len == CLAIM_TRANSCRIPT_LEN,
        "OD2/auth-c" | "OD2/auth-d" => ctx_len == AUTH_TRANSCRIPT_LEN,
        "OD2/h2d" | "OD2/d2h" | "OD2/sid" => {
            ctx_len == CLAIM_TRANSCRIPT_LEN || ctx_len == AUTH_TRANSCRIPT_LEN
        }
        "OD2/rotate-c" => ctx_len == 24,
        _ => return Err(KdfError::UnknownLabel),
    };
    if !ok || label.len() > KDF_MAX_LABEL_LEN || ctx_len > KDF_MAX_CTX_LEN {
        return Err(KdfError::InvalidContextLength);
    }
    Ok(())
}

/// Computes AES-128-CMAC (RFC 4493) over `msg` using any [`BlockCipher128`].
pub fn aes128_cmac_with_engine(
    engine: &dyn BlockCipher128,
    key: &[u8; CRYPTO_KEY_LEN],
    msg: &[u8],
) -> [u8; 16] {
    cmac_parts(engine, key, &[msg])
}

/// Computes AES-128-CMAC (RFC 4493) over `msg` using [`SoftwareAes128`].
#[cfg(feature = "sw-aes")]
pub fn aes128_cmac(key: &[u8; CRYPTO_KEY_LEN], msg: &[u8]) -> [u8; 16] {
    aes128_cmac_with_engine(&SoftwareAes128, key, msg)
}

/// SP 800-56C two-step extraction over any [`BlockCipher128`]: `PRK = CMAC(salt, Z)`.
/// Passing `None` uses the 16-byte all-zero salt (claim flow).
pub fn extract_with_engine(
    engine: &dyn BlockCipher128,
    salt: Option<&[u8; CRYPTO_KEY_LEN]>,
    z: &[u8; 32],
) -> [u8; 16] {
    let zero = [0u8; CRYPTO_KEY_LEN];
    aes128_cmac_with_engine(engine, salt.unwrap_or(&zero), z)
}

/// SP 800-56C two-step extraction using [`SoftwareAes128`]: `PRK = CMAC(salt, Z)`.
/// Passing `None` uses the 16-byte all-zero salt (claim flow).
#[cfg(feature = "sw-aes")]
pub fn extract(salt: Option<&[u8; CRYPTO_KEY_LEN]>, z: &[u8; 32]) -> [u8; 16] {
    extract_with_engine(&SoftwareAes128, salt, z)
}

/// Encodes `0x01 || Label || 0x00 || Context || 0x00 0x80` into `out` and returns the written length.
pub fn kdf_input(label: &str, ctx: &[u8], out: &mut [u8; KDF_IN_MAX]) -> Result<usize, KdfError> {
    validate_label_and_ctx(label, ctx.len())?;
    let mut n = 0usize;
    out[n] = 0x01;
    n += 1;
    let lb = label.as_bytes();
    out[n..n + lb.len()].copy_from_slice(lb);
    n += lb.len();
    out[n] = 0x00;
    n += 1;
    out[n..n + ctx.len()].copy_from_slice(ctx);
    n += ctx.len();
    out[n] = 0x00;
    out[n + 1] = 0x80;
    n += 2;
    Ok(n)
}

/// `KDF(K_in, Label, Context) = CMAC(K_in, 0x01 || Label || 0x00 || Context || 0x00 0x80)`
/// over any [`BlockCipher128`].
pub fn kdf_with_engine(
    engine: &dyn BlockCipher128,
    k_in: &[u8; CRYPTO_KEY_LEN],
    label: &str,
    ctx: &[u8],
) -> Result<[u8; CRYPTO_KEY_LEN], KdfError> {
    let mut buf = [0u8; KDF_IN_MAX];
    let len = kdf_input(label, ctx, &mut buf)?;
    let out = aes128_cmac_with_engine(engine, k_in, &buf[..len]);
    buf.zeroize();
    Ok(out)
}

/// `KDF(K_in, Label, Context) = CMAC(K_in, 0x01 || Label || 0x00 || Context || 0x00 0x80)`
/// using [`SoftwareAes128`].
#[cfg(feature = "sw-aes")]
pub fn kdf(
    k_in: &[u8; CRYPTO_KEY_LEN],
    label: &str,
    ctx: &[u8],
) -> Result<[u8; CRYPTO_KEY_LEN], KdfError> {
    kdf_with_engine(&SoftwareAes128, k_in, label, ctx)
}

/// Keys derived from `K_dev` (`SECURITY_V2.md` §2.2). Redacted in `Debug`, zeroized on drop.
pub struct KeyHierarchy {
    pub k_ext: [u8; CRYPTO_KEY_LEN],
    pub k_conf: [u8; CRYPTO_KEY_LEN],
    pub k_lan: [u8; CRYPTO_KEY_LEN],
    pub k_v1_derived: [u8; CRYPTO_KEY_LEN],
}

impl fmt::Debug for KeyHierarchy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("KeyHierarchy(<redacted>)")
    }
}

impl Drop for KeyHierarchy {
    fn drop(&mut self) {
        self.k_ext.zeroize();
        self.k_conf.zeroize();
        self.k_lan.zeroize();
        self.k_v1_derived.zeroize();
    }
}

/// Fixed-label KDF specialized for an 8-byte UID (`label.len() <= 16`), structurally infallible.
fn kdf_fixed_uid_with_engine<const LABEL_LEN: usize>(
    engine: &dyn BlockCipher128,
    k_in: &[u8; CRYPTO_KEY_LEN],
    label: &[u8; LABEL_LEN],
    uid: &[u8; UID_LEN],
) -> [u8; CRYPTO_KEY_LEN] {
    let mut buf = [0u8; KDF_IN_MAX];
    buf[0] = 0x01;
    let mut n = 1;
    buf[n..n + LABEL_LEN].copy_from_slice(label);
    n += LABEL_LEN;
    buf[n] = 0x00;
    n += 1;
    buf[n..n + UID_LEN].copy_from_slice(uid);
    n += UID_LEN;
    buf[n] = 0x00;
    buf[n + 1] = 0x80;
    n += 2;
    let out = aes128_cmac_with_engine(engine, k_in, &buf[..n]);
    buf.zeroize();
    out
}

/// Derives `K_ext`, `K_conf`, `K_lan`, and `K_v1_derived` from `K_dev` and `uid`
/// over any [`BlockCipher128`].
pub fn key_hierarchy_with_engine(
    engine: &dyn BlockCipher128,
    k_dev: &[u8; CRYPTO_KEY_LEN],
    uid: &[u8; UID_LEN],
) -> KeyHierarchy {
    KeyHierarchy {
        k_ext: kdf_fixed_uid_with_engine(engine, k_dev, b"OD2/k-ext", uid),
        k_conf: kdf_fixed_uid_with_engine(engine, k_dev, b"OD2/k-conf", uid),
        k_lan: kdf_fixed_uid_with_engine(engine, k_dev, b"OD2/k-lan", uid),
        k_v1_derived: kdf_fixed_uid_with_engine(engine, k_dev, b"OD2/v1-compat", uid),
    }
}

/// Derives `K_ext`, `K_conf`, `K_lan`, and `K_v1_derived` from `K_dev` and `uid`
/// using [`SoftwareAes128`].
#[cfg(feature = "sw-aes")]
pub fn key_hierarchy(k_dev: &[u8; CRYPTO_KEY_LEN], uid: &[u8; UID_LEN]) -> KeyHierarchy {
    key_hierarchy_with_engine(&SoftwareAes128, k_dev, uid)
}

/// `0x27` key at rest (`SECURITY_V2.md` §10.2) over any [`BlockCipher128`].
pub fn k_v1_at_rest_with_engine(
    engine: &dyn BlockCipher128,
    k_dev: &[u8; CRYPTO_KEY_LEN],
    uid: &[u8; UID_LEN],
    legacy_unrotated: bool,
) -> [u8; CRYPTO_KEY_LEN] {
    if legacy_unrotated {
        *k_dev
    } else {
        kdf_fixed_uid_with_engine(engine, k_dev, b"OD2/v1-compat", uid)
    }
}

/// `0x27` key at rest (`SECURITY_V2.md` §10.2) using [`SoftwareAes128`].
#[cfg(feature = "sw-aes")]
pub fn k_v1_at_rest(
    k_dev: &[u8; CRYPTO_KEY_LEN],
    uid: &[u8; UID_LEN],
    legacy_unrotated: bool,
) -> [u8; CRYPTO_KEY_LEN] {
    k_v1_at_rest_with_engine(&SoftwareAes128, k_dev, uid, legacy_unrotated)
}

/// Computes the `CMD_SEC_KEY` `ROTATE_CONFIRM` confirmation tag (`SECURITY_V2.md` §11):
/// `KDF(K_conf_new, "OD2/rotate-c", uid || sid)` where `K_conf_new = KDF(k_new, "OD2/k-conf", uid)`.
///
/// Structurally infallible and zeroizes intermediate key material before returning.
pub fn rotate_confirm_tag_with_engine(
    engine: &dyn BlockCipher128,
    k_new: &[u8; CRYPTO_KEY_LEN],
    uid: &[u8; UID_LEN],
    sid: &[u8; CRYPTO_KEY_LEN],
) -> [u8; 16] {
    const LABEL: &[u8; 12] = b"OD2/rotate-c";
    const CTX_LEN: usize = UID_LEN + CRYPTO_KEY_LEN;
    let mut k_conf_new = kdf_fixed_uid_with_engine(engine, k_new, b"OD2/k-conf", uid);
    let mut buf = [0u8; 1 + LABEL.len() + 1 + CTX_LEN + 2];
    buf[0] = 0x01;
    buf[1..13].copy_from_slice(LABEL);
    buf[13] = 0x00;
    buf[14..14 + UID_LEN].copy_from_slice(uid);
    buf[14 + UID_LEN..14 + CTX_LEN].copy_from_slice(sid);
    buf[14 + CTX_LEN] = 0x00;
    buf[14 + CTX_LEN + 1] = 0x80;
    let tag = aes128_cmac_with_engine(engine, &k_conf_new, &buf);
    k_conf_new.zeroize();
    buf.zeroize();
    tag
}

/// Computes the `CMD_SEC_KEY` `ROTATE_CONFIRM` confirmation tag (`SECURITY_V2.md` §11)
/// using [`SoftwareAes128`].
#[cfg(feature = "sw-aes")]
pub fn rotate_confirm_tag(
    k_new: &[u8; CRYPTO_KEY_LEN],
    uid: &[u8; UID_LEN],
    sid: &[u8; CRYPTO_KEY_LEN],
) -> [u8; 16] {
    rotate_confirm_tag_with_engine(&SoftwareAes128, k_new, uid, sid)
}

/// Directional record keys and session ID derived from a claim (`Tc`) or auth (`Ta`) transcript.
pub struct SessionKeys {
    pub k_h2d: [u8; CRYPTO_KEY_LEN],
    pub k_d2h: [u8; CRYPTO_KEY_LEN],
    pub sid: [u8; CRYPTO_KEY_LEN],
}

impl fmt::Debug for SessionKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SessionKeys(<redacted>)")
    }
}

impl Drop for SessionKeys {
    fn drop(&mut self) {
        self.k_h2d.zeroize();
        self.k_d2h.zeroize();
        self.sid.zeroize();
    }
}

/// Derives `k_h2d`, `k_d2h`, and `sid` from `prk` and a valid 178- or 179-byte transcript
/// over any [`BlockCipher128`].
pub fn session_keys_with_engine(
    engine: &dyn BlockCipher128,
    prk: &[u8; CRYPTO_KEY_LEN],
    transcript: &[u8],
) -> Result<SessionKeys, KdfError> {
    Ok(SessionKeys {
        k_h2d: kdf_with_engine(engine, prk, "OD2/h2d", transcript)?,
        k_d2h: kdf_with_engine(engine, prk, "OD2/d2h", transcript)?,
        sid: kdf_with_engine(engine, prk, "OD2/sid", transcript)?,
    })
}

/// Derives `k_h2d`, `k_d2h`, and `sid` from `prk` and a valid 178- or 179-byte transcript
/// using [`SoftwareAes128`].
#[cfg(feature = "sw-aes")]
pub fn session_keys(
    prk: &[u8; CRYPTO_KEY_LEN],
    transcript: &[u8],
) -> Result<SessionKeys, KdfError> {
    session_keys_with_engine(&SoftwareAes128, prk, transcript)
}

/// `Cd = CMAC(Nd, "OD2/commit" || uid || Qd || Qc)` (`SECURITY_V2.md` §8.3)
/// over any [`BlockCipher128`].
pub fn commitment_with_engine(
    engine: &dyn BlockCipher128,
    nd: &[u8; 16],
    uid: &[u8; UID_LEN],
    qd: &[u8; POINT_LEN],
    qc: &[u8; POINT_LEN],
) -> [u8; 16] {
    cmac_parts(engine, nd, &[b"OD2/commit", uid, qd, qc])
}

/// `Cd = CMAC(Nd, "OD2/commit" || uid || Qd || Qc)` (`SECURITY_V2.md` §8.3)
/// using [`SoftwareAes128`].
#[cfg(feature = "sw-aes")]
pub fn commitment(
    nd: &[u8; 16],
    uid: &[u8; UID_LEN],
    qd: &[u8; POINT_LEN],
    qc: &[u8; POINT_LEN],
) -> [u8; 16] {
    commitment_with_engine(&SoftwareAes128, nd, uid, qd, qc)
}

/// `CMAC(Nc, "OD2/code" || uid || Qc || Qd || Nd)` (`SECURITY_V2.md` §8.4)
/// over any [`BlockCipher128`].
pub fn code_raw_with_engine(
    engine: &dyn BlockCipher128,
    nc: &[u8; 16],
    uid: &[u8; UID_LEN],
    qc: &[u8; POINT_LEN],
    qd: &[u8; POINT_LEN],
    nd: &[u8; 16],
) -> [u8; 16] {
    cmac_parts(engine, nc, &[b"OD2/code", uid, qc, qd, nd])
}

/// `CMAC(Nc, "OD2/code" || uid || Qc || Qd || Nd)` (`SECURITY_V2.md` §8.4)
/// using [`SoftwareAes128`].
#[cfg(feature = "sw-aes")]
pub fn code_raw(
    nc: &[u8; 16],
    uid: &[u8; UID_LEN],
    qc: &[u8; POINT_LEN],
    qd: &[u8; POINT_LEN],
    nd: &[u8; 16],
) -> [u8; 16] {
    code_raw_with_engine(&SoftwareAes128, nc, uid, qc, qd, nd)
}

/// Numeric 6-digit verification code (`0..=999_999`): `u32_be(raw[12..16]) % 1_000_000`.
pub const fn code_from_raw(raw: &[u8; 16]) -> u32 {
    u32::from_be_bytes([raw[12], raw[13], raw[14], raw[15]]) % CODE_MODULUS
}

/// `Tc = "OD2/claim" || 0x02 || dflags || uid || Qc || Qd || Nc || Nd` (179 bytes).
pub fn claim_transcript(
    dflags: u8,
    uid: &[u8; UID_LEN],
    qc: &[u8; POINT_LEN],
    qd: &[u8; POINT_LEN],
    nc: &[u8; 16],
    nd: &[u8; 16],
) -> [u8; CLAIM_TRANSCRIPT_LEN] {
    let mut out = [0u8; CLAIM_TRANSCRIPT_LEN];
    out[0..9].copy_from_slice(b"OD2/claim");
    out[9] = SEC2_VERSION;
    out[10] = dflags;
    out[11..19].copy_from_slice(uid);
    out[19..83].copy_from_slice(qc);
    out[83..147].copy_from_slice(qd);
    out[147..163].copy_from_slice(nc);
    out[163..179].copy_from_slice(nd);
    out
}

/// `Ta = "OD2/auth" || 0x02 || dflags || uid || Qc || Qd || Nc || Nd` (178 bytes).
pub fn auth_transcript(
    dflags: u8,
    uid: &[u8; UID_LEN],
    qc: &[u8; POINT_LEN],
    qd: &[u8; POINT_LEN],
    nc: &[u8; 16],
    nd: &[u8; 16],
) -> [u8; AUTH_TRANSCRIPT_LEN] {
    let mut out = [0u8; AUTH_TRANSCRIPT_LEN];
    out[0..8].copy_from_slice(b"OD2/auth");
    out[8] = SEC2_VERSION;
    out[9] = dflags;
    out[10..18].copy_from_slice(uid);
    out[18..82].copy_from_slice(qc);
    out[82..146].copy_from_slice(qd);
    out[146..162].copy_from_slice(nc);
    out[162..178].copy_from_slice(nd);
    out
}

/// Associated data for wrapped claim key `W`: `"OD2/wrap" || uid` (16 bytes).
pub fn wrap_aad(uid: &[u8; UID_LEN]) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[0..8].copy_from_slice(b"OD2/wrap");
    out[8..16].copy_from_slice(uid);
    out
}

/// Wraps a 16-byte `K_new` with `k_wrap` over any [`BlockCipher128`], returning
/// `ciphertext(16) || tag(12)` (`W`).
pub fn wrap_claim_key_with_engine(
    engine: &dyn BlockCipher128,
    k_wrap: &[u8; CRYPTO_KEY_LEN],
    uid: &[u8; UID_LEN],
    k_new: &[u8; CRYPTO_KEY_LEN],
) -> [u8; CRYPTO_KEY_LEN + CRYPTO_TAG_LEN] {
    let aad = wrap_aad(uid);
    let mut ct = *k_new;
    let mut tag = [0u8; CRYPTO_TAG_LEN];
    // Fixed 16-byte plaintext and 16-byte AAD are statically within AES-128-CCM (L = 2) limits.
    let res = ccm_seal_in_place(engine, k_wrap, &WRAP_NONCE, &aad, &mut ct, &mut tag);
    debug_assert!(res.is_ok());
    let mut out = [0u8; CRYPTO_KEY_LEN + CRYPTO_TAG_LEN];
    out[..CRYPTO_KEY_LEN].copy_from_slice(&ct);
    out[CRYPTO_KEY_LEN..].copy_from_slice(&tag);
    ct.zeroize();
    out
}

/// Wraps a 16-byte `K_new` with `k_wrap` using [`SoftwareAes128`], returning
/// `ciphertext(16) || tag(12)` (`W`).
#[cfg(feature = "sw-aes")]
pub fn wrap_claim_key(
    k_wrap: &[u8; CRYPTO_KEY_LEN],
    uid: &[u8; UID_LEN],
    k_new: &[u8; CRYPTO_KEY_LEN],
) -> [u8; CRYPTO_KEY_LEN + CRYPTO_TAG_LEN] {
    wrap_claim_key_with_engine(&SoftwareAes128, k_wrap, uid, k_new)
}

/// Unwraps `W` (`ciphertext(16) || tag(12)`) with `k_wrap` over any [`BlockCipher128`],
/// returning `K_new` or `None` on bad tag.
pub fn unwrap_claim_key_with_engine(
    engine: &dyn BlockCipher128,
    k_wrap: &[u8; CRYPTO_KEY_LEN],
    uid: &[u8; UID_LEN],
    wrapped: &[u8; CRYPTO_KEY_LEN + CRYPTO_TAG_LEN],
) -> Option<[u8; CRYPTO_KEY_LEN]> {
    let aad = wrap_aad(uid);
    let mut plain = [0u8; CRYPTO_KEY_LEN];
    plain.copy_from_slice(&wrapped[..CRYPTO_KEY_LEN]);
    let tag: [u8; CRYPTO_TAG_LEN] = crate::take_array(wrapped, CRYPTO_KEY_LEN)?;
    if ccm_open_in_place(engine, k_wrap, &WRAP_NONCE, &aad, &mut plain, &tag).is_ok() {
        Some(plain)
    } else {
        plain.zeroize();
        None
    }
}

/// Unwraps `W` (`ciphertext(16) || tag(12)`) with `k_wrap` using [`SoftwareAes128`],
/// returning `K_new` or `None` on bad tag.
#[cfg(feature = "sw-aes")]
pub fn unwrap_claim_key(
    k_wrap: &[u8; CRYPTO_KEY_LEN],
    uid: &[u8; UID_LEN],
    wrapped: &[u8; CRYPTO_KEY_LEN + CRYPTO_TAG_LEN],
) -> Option<[u8; CRYPTO_KEY_LEN]> {
    unwrap_claim_key_with_engine(&SoftwareAes128, k_wrap, uid, wrapped)
}

pub mod ecdh {
    //! P-256 ECDH primitives and pluggable hardware ECC seam for SEC2 (`SECURITY_V2.md` §2).
    //!
    //! Targets with hardware P-256 accelerators (`ESP32-C2/C5/C6/H2` `ECC`, `nRF54` `CRACEN`,
    //! SoluM `EFR32BG22` `CRYPTOACC`) implement [`P256Provider`] directly with `sw-p256`
    //! disabled so zero software `p256` code enters flash.

    use core::fmt;

    #[cfg(feature = "sw-p256")]
    use p256::elliptic_curve::sec1::ToEncodedPoint;
    #[cfg(feature = "sw-p256")]
    use p256::{EncodedPoint, PublicKey, SecretKey};
    use zeroize::Zeroize;

    use super::POINT_LEN;
    use crate::RandomSource;

    /// Maximum RNG scalar rejection retries before failing closed (`P(retry) < 2^-32` on P-256).
    const MAX_SCALAR_GEN_ATTEMPTS: usize = 32;

    /// NIST P-256 prime field modulus `p` (big-endian).
    pub const P256_FIELD_P_BE: [u8; 32] = [
        0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xFF,
    ];

    /// NIST P-256 subgroup order `n` (big-endian).
    pub const P256_ORDER_N_BE: [u8; 32] = [
        0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xBC, 0xE6, 0xFA, 0xAD, 0xA7, 0x17, 0x9E, 0x84, 0xF3, 0xB9, 0xCA, 0xC2, 0xFC, 0x63,
        0x25, 0x51,
    ];

    /// NIST P-256 base point `G = (Gx || Gy)` (uncompressed big-endian, no `0x04` prefix).
    pub const P256_GENERATOR_XY_BE: [u8; POINT_LEN] = [
        0x6B, 0x17, 0xD1, 0xF2, 0xE1, 0x2C, 0x42, 0x47, 0xF8, 0xBC, 0xE6, 0xE5, 0x63, 0xA4, 0x40,
        0xF2, 0x77, 0x03, 0x7D, 0x81, 0x2D, 0xEB, 0x33, 0xA0, 0xF4, 0xA1, 0x39, 0x45, 0xD8, 0x98,
        0xC2, 0x96, 0x4F, 0xE3, 0x42, 0xE2, 0xFE, 0x1A, 0x7F, 0x9B, 0x8E, 0xE7, 0xEB, 0x4A, 0x7C,
        0x0F, 0x9E, 0x16, 0x2B, 0xCE, 0x33, 0x57, 0x6B, 0x31, 0x5E, 0xCE, 0xCB, 0xB6, 0x40, 0x68,
        0x37, 0xBF, 0x51, 0xF5,
    ];

    /// Reverses a 32-byte coordinate or scalar between big-endian wire order and
    /// little-endian hardware-register order (used by hardware ECC accelerators).
    pub fn reverse_32(src: &[u8; 32]) -> [u8; 32] {
        let mut out = [0u8; 32];
        let mut i = 0usize;
        while i < 32 {
            out[i] = src[31 - i];
            i += 1;
        }
        out
    }

    /// Lexicographic big-endian comparison over 32-byte unsigned integers.
    pub fn cmp_be_32(a: &[u8; 32], b: &[u8; 32]) -> core::cmp::Ordering {
        let mut i = 0usize;
        while i < 32 {
            if a[i] < b[i] {
                return core::cmp::Ordering::Less;
            }
            if a[i] > b[i] {
                return core::cmp::Ordering::Greater;
            }
            i += 1;
        }
        core::cmp::Ordering::Equal
    }

    /// Returns `true` iff `1 <= scalar_be < n` on NIST P-256.
    pub fn is_valid_scalar_be(scalar_be: &[u8; 32]) -> bool {
        cmp_be_32(scalar_be, &[0u8; 32]) == core::cmp::Ordering::Greater
            && cmp_be_32(scalar_be, &P256_ORDER_N_BE) == core::cmp::Ordering::Less
    }

    /// Splits a 64-byte uncompressed big-endian point `X || Y` into `(X, Y)` iff
    /// both coordinates are strictly reduced modulo the P-256 prime `p` (`X < p && Y < p`).
    pub fn split_reduced_point_be(point_xy_be: &[u8; POINT_LEN]) -> Option<([u8; 32], [u8; 32])> {
        let mut px_be = [0u8; 32];
        let mut py_be = [0u8; 32];
        let mut i = 0usize;
        while i < 32 {
            px_be[i] = point_xy_be[i];
            py_be[i] = point_xy_be[32 + i];
            i += 1;
        }
        if cmp_be_32(&px_be, &P256_FIELD_P_BE) != core::cmp::Ordering::Less
            || cmp_be_32(&py_be, &P256_FIELD_P_BE) != core::cmp::Ordering::Less
        {
            return None;
        }
        Some((px_be, py_be))
    }

    /// Error returned by P-256 ECDH operations.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum EcdhError<E = core::convert::Infallible> {
        /// Scalar is zero or >= curve order `n`.
        InvalidScalar,
        /// Peer public key is not a valid uncompressed point on P-256.
        BadPoint,
        /// RNG failed during ephemeral key generation.
        Rng(E),
    }

    /// Pluggable NIST P-256 (`secp256r1`) ECDH provider (`OD-193`).
    pub trait P256Provider {
        /// Returns `true` iff `pub_xy` (`X || Y`, big-endian) is a valid on-curve P-256 point.
        fn is_valid_point(&self, pub_xy: &[u8; POINT_LEN]) -> bool;

        /// Derives the 64-byte uncompressed public point (`X || Y`, big-endian) from a
        /// 32-byte big-endian scalar `1 <= d < n`.
        fn public_from_scalar(&self, scalar: &[u8; 32]) -> Result<[u8; POINT_LEN], EcdhError>;

        /// Validates `peer_xy` and computes the 32-byte big-endian ECDH shared secret `Z`
        /// (affine x-coordinate of `scalar * peer_xy`).
        fn agree_with_scalar(
            &self,
            scalar: &[u8; 32],
            peer_xy: &[u8; POINT_LEN],
        ) -> Result<[u8; 32], EcdhError>;
    }

    impl P256Provider for &dyn P256Provider {
        fn is_valid_point(&self, pub_xy: &[u8; POINT_LEN]) -> bool {
            (**self).is_valid_point(pub_xy)
        }

        fn public_from_scalar(&self, scalar: &[u8; 32]) -> Result<[u8; POINT_LEN], EcdhError> {
            (**self).public_from_scalar(scalar)
        }

        fn agree_with_scalar(
            &self,
            scalar: &[u8; 32],
            peer_xy: &[u8; POINT_LEN],
        ) -> Result<[u8; 32], EcdhError> {
            (**self).agree_with_scalar(scalar, peer_xy)
        }
    }

    /// Single-use ephemeral P-256 key pair compatible with any [`P256Provider`];
    /// zeroizes its 32-byte scalar on [`Drop`] and consumes itself on [`agree`](Self::agree).
    pub struct ProviderEphemeralKeyPair {
        scalar: [u8; 32],
        public_xy: [u8; POINT_LEN],
    }

    impl fmt::Debug for ProviderEphemeralKeyPair {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("ProviderEphemeralKeyPair(<redacted>)")
        }
    }

    impl Drop for ProviderEphemeralKeyPair {
        fn drop(&mut self) {
            self.scalar.zeroize();
        }
    }

    impl ProviderEphemeralKeyPair {
        /// Generates a fresh ephemeral P-256 key pair using `rng` and `provider`.
        pub fn generate<R: RandomSource, P: P256Provider + ?Sized>(
            provider: &P,
            rng: &mut R,
        ) -> Result<Self, EcdhError<R::Error>> {
            Self::generate_with(|dest| rng.fill_random(dest), provider)
        }

        /// Generates a fresh ephemeral P-256 key pair using a closure RNG and `provider`
        /// (allowing callers whose RNG and [`P256Provider`] live on the same struct to
        /// sample randomness and compute `Qd` without overlapping borrows).
        pub fn generate_with<E, P: P256Provider + ?Sized>(
            mut fill_random: impl FnMut(&mut [u8]) -> Result<(), E>,
            provider: &P,
        ) -> Result<Self, EcdhError<E>> {
            let mut scalar = [0u8; 32];
            for _ in 0..MAX_SCALAR_GEN_ATTEMPTS {
                fill_random(&mut scalar).map_err(EcdhError::Rng)?;
                if let Ok(public_xy) = provider.public_from_scalar(&scalar) {
                    return Ok(Self { scalar, public_xy });
                }
            }
            scalar.zeroize();
            Err(EcdhError::InvalidScalar)
        }

        /// Attempts to construct an ephemeral P-256 key pair from a 32-byte random scalar
        /// candidate using `provider`, unconditionally scrubbing `scalar` in place via
        /// [`Zeroize`] before returning.
        pub fn from_scalar_candidate<P: P256Provider + ?Sized>(
            scalar: &mut [u8; 32],
            provider: &P,
        ) -> Result<Self, EcdhError> {
            let mut owned = *scalar;
            scalar.zeroize();
            match provider.public_from_scalar(&owned) {
                Ok(public_xy) => Ok(Self {
                    scalar: owned,
                    public_xy,
                }),
                Err(e) => {
                    owned.zeroize();
                    Err(e)
                }
            }
        }

        /// Returns the 64-byte wire public key (`X || Y`, big-endian, no `0x04` prefix).
        pub const fn public_xy(&self) -> [u8; POINT_LEN] {
            self.public_xy
        }

        /// Consumes this ephemeral key pair to compute the 32-byte shared secret `Z`.
        pub fn agree<P: P256Provider + ?Sized>(
            self,
            provider: &P,
            peer_xy: &[u8; POINT_LEN],
        ) -> Result<[u8; 32], EcdhError> {
            provider.agree_with_scalar(&self.scalar, peer_xy)
        }
    }

    /// Pure-Rust P-256 ECDH provider backed by RustCrypto `p256` (`feature = "sw-p256"`).
    #[cfg(feature = "sw-p256")]
    #[derive(Clone, Copy, Debug, Default)]
    pub struct SoftwareP256;

    #[cfg(feature = "sw-p256")]
    impl P256Provider for SoftwareP256 {
        fn is_valid_point(&self, pub_xy: &[u8; POINT_LEN]) -> bool {
            is_valid_point(pub_xy)
        }

        fn public_from_scalar(&self, scalar: &[u8; 32]) -> Result<[u8; POINT_LEN], EcdhError> {
            public_from_scalar(scalar)
        }

        fn agree_with_scalar(
            &self,
            scalar: &[u8; 32],
            peer_xy: &[u8; POINT_LEN],
        ) -> Result<[u8; 32], EcdhError> {
            agree_with_scalar(scalar, peer_xy)
        }
    }

    #[cfg(feature = "sw-p256")]
    fn decode_peer_point(pub_xy: &[u8; POINT_LEN]) -> Result<PublicKey, EcdhError> {
        let mut sec1 = [0u8; 1 + POINT_LEN];
        sec1[0] = 0x04;
        sec1[1..].copy_from_slice(pub_xy);
        let point = EncodedPoint::from_bytes(sec1).map_err(|_| EcdhError::BadPoint)?;
        PublicKey::from_sec1_bytes(point.as_bytes()).map_err(|_| EcdhError::BadPoint)
    }

    #[cfg(feature = "sw-p256")]
    fn encode_public_xy(pk: &PublicKey) -> [u8; POINT_LEN] {
        let ep = pk.to_encoded_point(false);
        let bytes = ep.as_bytes();
        debug_assert_eq!(bytes.len(), 1 + POINT_LEN);
        debug_assert_eq!(bytes[0], 0x04);
        let mut out = [0u8; POINT_LEN];
        out.copy_from_slice(&bytes[1..]);
        out
    }

    /// Returns `true` iff `pub_xy` (`X || Y`) is a valid on-curve P-256 point (`X < p, Y < p`).
    #[cfg(feature = "sw-p256")]
    pub fn is_valid_point(pub_xy: &[u8; POINT_LEN]) -> bool {
        decode_peer_point(pub_xy).is_ok()
    }

    /// Derives the 64-byte public key `X || Y` from a 32-byte big-endian scalar.
    #[cfg(feature = "sw-p256")]
    pub fn public_from_scalar(scalar: &[u8; 32]) -> Result<[u8; POINT_LEN], EcdhError> {
        let sk = SecretKey::from_slice(scalar).map_err(|_| EcdhError::InvalidScalar)?;
        Ok(encode_public_xy(&sk.public_key()))
    }

    /// Computes P-256 ECDH shared secret `Z` (32-byte big-endian x-coordinate).
    #[cfg(feature = "sw-p256")]
    pub fn agree_with_scalar(
        scalar: &[u8; 32],
        peer_xy: &[u8; POINT_LEN],
    ) -> Result<[u8; 32], EcdhError> {
        let peer = decode_peer_point(peer_xy)?;
        let sk = SecretKey::from_slice(scalar).map_err(|_| EcdhError::InvalidScalar)?;
        let shared = p256::ecdh::diffie_hellman(sk.to_nonzero_scalar(), peer.as_affine());
        let mut out = [0u8; 32];
        out.copy_from_slice(shared.raw_secret_bytes());
        Ok(out)
    }

    /// Single-use ephemeral P-256 key pair; consumed on [`agree`](Self::agree) and zeroized on drop.
    #[cfg(feature = "sw-p256")]
    pub struct EphemeralKeyPair {
        secret: SecretKey,
    }

    #[cfg(feature = "sw-p256")]
    impl fmt::Debug for EphemeralKeyPair {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("EphemeralKeyPair(<redacted>)")
        }
    }

    #[cfg(feature = "sw-p256")]
    impl EphemeralKeyPair {
        /// Generates a fresh ephemeral P-256 key pair using `rng`.
        pub fn generate<R: RandomSource>(rng: &mut R) -> Result<Self, EcdhError<R::Error>> {
            let mut buf = [0u8; 32];
            loop {
                rng.fill_random(&mut buf).map_err(EcdhError::Rng)?;
                if let Ok(secret) = SecretKey::from_slice(&buf) {
                    buf.zeroize();
                    return Ok(Self { secret });
                }
            }
        }

        /// Returns the 64-byte wire public key (`X || Y`, big-endian, no `0x04` prefix).
        pub fn public_xy(&self) -> [u8; POINT_LEN] {
            encode_public_xy(&self.secret.public_key())
        }

        /// Consumes this ephemeral key pair to compute the 32-byte shared secret `Z`.
        pub fn agree(self, peer_xy: &[u8; POINT_LEN]) -> Result<[u8; 32], EcdhError> {
            let peer = decode_peer_point(peer_xy)?;
            let shared =
                p256::ecdh::diffie_hellman(self.secret.to_nonzero_scalar(), peer.as_affine());
            let mut out = [0u8; 32];
            out.copy_from_slice(shared.raw_secret_bytes());
            Ok(out)
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::ecdh::{
        cmp_be_32, is_valid_scalar_be, reverse_32, split_reduced_point_be, EcdhError, P256Provider,
        ProviderEphemeralKeyPair,
    };
    use super::POINT_LEN;

    struct BoundsOnlyP256;

    impl P256Provider for BoundsOnlyP256 {
        fn is_valid_point(&self, pub_xy: &[u8; POINT_LEN]) -> bool {
            split_reduced_point_be(pub_xy).is_some()
        }

        fn public_from_scalar(&self, scalar: &[u8; 32]) -> Result<[u8; POINT_LEN], EcdhError> {
            if !is_valid_scalar_be(scalar) {
                return Err(EcdhError::InvalidScalar);
            }
            let mut out = [0u8; POINT_LEN];
            out[..32].copy_from_slice(scalar);
            out[32..].copy_from_slice(&reverse_32(scalar));
            Ok(out)
        }

        fn agree_with_scalar(
            &self,
            scalar: &[u8; 32],
            peer_xy: &[u8; POINT_LEN],
        ) -> Result<[u8; 32], EcdhError> {
            if !is_valid_scalar_be(scalar) {
                return Err(EcdhError::InvalidScalar);
            }
            let Some((px, _)) = split_reduced_point_be(peer_xy) else {
                return Err(EcdhError::BadPoint);
            };
            Ok(px)
        }
    }

    /// Proves NIST P-256 scalar/coordinate bounds against independent FIPS 186-5 literals,
    /// BE<->LE 32-byte limb reversal involution, and unconditional caller-buffer scrubbing
    /// in `ProviderEphemeralKeyPair::from_scalar_candidate` across both `Ok` and `Err` arms.
    #[kani::proof]
    #[kani::unwind(34)]
    fn proof_p256_limb_bounds_reversal_and_candidate_scrub() {
        // Independent FIPS 186-5 / SEC 2 §2.4.2 secp256r1 literals (not referencing production consts).
        const INDEPENDENT_P: [u8; 32] = [
            0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            0xFF, 0xFF, 0xFF, 0xFF,
        ];
        const INDEPENDENT_P_MINUS_1: [u8; 32] = [
            0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            0xFF, 0xFF, 0xFF, 0xFE,
        ];
        const INDEPENDENT_N: [u8; 32] = [
            0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            0xFF, 0xFF, 0xBC, 0xE6, 0xFA, 0xAD, 0xA7, 0x17, 0x9E, 0x84, 0xF3, 0xB9, 0xCA, 0xC2,
            0xFC, 0x63, 0x25, 0x51,
        ];
        const INDEPENDENT_N_MINUS_1: [u8; 32] = [
            0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            0xFF, 0xFF, 0xBC, 0xE6, 0xFA, 0xAD, 0xA7, 0x17, 0x9E, 0x84, 0xF3, 0xB9, 0xCA, 0xC2,
            0xFC, 0x63, 0x25, 0x50,
        ];
        const INDEPENDENT_G: [u8; 64] = [
            0x6B, 0x17, 0xD1, 0xF2, 0xE1, 0x2C, 0x42, 0x47, 0xF8, 0xBC, 0xE6, 0xE5, 0x63, 0xA4,
            0x40, 0xF2, 0x77, 0x03, 0x7D, 0x81, 0x2D, 0xEB, 0x33, 0xA0, 0xF4, 0xA1, 0x39, 0x45,
            0xD8, 0x98, 0xC2, 0x96, 0x4F, 0xE3, 0x42, 0xE2, 0xFE, 0x1A, 0x7F, 0x9B, 0x8E, 0xE7,
            0xEB, 0x4A, 0x7C, 0x0F, 0x9E, 0x16, 0x2B, 0xCE, 0x33, 0x57, 0x6B, 0x31, 0x5E, 0xCE,
            0xCB, 0xB6, 0x40, 0x68, 0x37, 0xBF, 0x51, 0xF5,
        ];

        // 1. Pinned scalar boundary checks.
        assert!(!is_valid_scalar_be(&[0u8; 32]));
        let mut one = [0u8; 32];
        one[31] = 1;
        assert!(is_valid_scalar_be(&one));
        assert!(is_valid_scalar_be(&INDEPENDENT_N_MINUS_1));
        assert!(!is_valid_scalar_be(&INDEPENDENT_N));

        // 2. Pinned field-element & base-point boundary checks.
        assert!(split_reduced_point_be(&INDEPENDENT_G).is_some());
        let mut p_minus_1_xy = [0u8; 64];
        p_minus_1_xy[..32].copy_from_slice(&INDEPENDENT_P_MINUS_1);
        p_minus_1_xy[32..].copy_from_slice(&INDEPENDENT_P_MINUS_1);
        assert!(split_reduced_point_be(&p_minus_1_xy).is_some());

        let mut bad_x = p_minus_1_xy;
        bad_x[..32].copy_from_slice(&INDEPENDENT_P);
        assert!(split_reduced_point_be(&bad_x).is_none());

        let mut bad_y = p_minus_1_xy;
        bad_y[32..].copy_from_slice(&INDEPENDENT_P);
        assert!(split_reduced_point_be(&bad_y).is_none());

        // 3. Universal symbolic point-reduction check.
        let sym_pt: [u8; 64] = kani::any();
        let mut sx = [0u8; 32];
        let mut sy = [0u8; 32];
        let mut idx = 0usize;
        while idx < 32 {
            sx[idx] = sym_pt[idx];
            sy[idx] = sym_pt[32 + idx];
            idx += 1;
        }
        let x_ok = cmp_be_32(&sx, &INDEPENDENT_P) == core::cmp::Ordering::Less;
        let y_ok = cmp_be_32(&sy, &INDEPENDENT_P) == core::cmp::Ordering::Less;
        let split = split_reduced_point_be(&sym_pt);
        assert!(split.is_some() == (x_ok && y_ok));
        kani::cover!(!x_ok, "point_x_ge_p_rejected");
        kani::cover!(x_ok && !y_ok, "point_y_ge_p_rejected");
        kani::cover!(x_ok && y_ok, "point_xy_reduced_accepted");

        // 4. Symbolic BE <-> LE reversal involution + exact index reflection, and
        //    ProviderEphemeralKeyPair::from_scalar_candidate unconditional scrubbing.
        let orig_cand: [u8; 32] = kani::any();
        let witness: usize = kani::any();
        kani::assume(witness < 32);

        let rev = reverse_32(&orig_cand);
        assert!(rev[witness] == orig_cand[31 - witness]);
        let roundtrip = reverse_32(&rev);
        assert!(roundtrip[witness] == orig_cand[witness]);

        let expected_valid = cmp_be_32(&orig_cand, &[0u8; 32]) == core::cmp::Ordering::Greater
            && cmp_be_32(&orig_cand, &INDEPENDENT_N) == core::cmp::Ordering::Less;
        let is_zero = cmp_be_32(&orig_cand, &[0u8; 32]) == core::cmp::Ordering::Equal;
        let ge_n = cmp_be_32(&orig_cand, &INDEPENDENT_N) != core::cmp::Ordering::Less;
        kani::cover!(is_zero, "scalar_zero_rejected");
        kani::cover!(ge_n, "scalar_ge_n_rejected");
        kani::cover!(expected_valid, "scalar_in_range_accepted");

        let mut cand = orig_cand;
        let res = ProviderEphemeralKeyPair::from_scalar_candidate(&mut cand, &BoundsOnlyP256);
        // Caller stack buffer MUST be zeroed regardless of acceptance or rejection.
        assert!(cand[witness] == 0);
        assert!(res.is_ok() == expected_valid);
        if let Ok(kp) = res {
            assert!(kp.public_xy()[witness] == orig_cand[witness]);
        }
    }
}
