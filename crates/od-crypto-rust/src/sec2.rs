//! Pinned OpenDisplay SEC2 primitives and KDF (`SECURITY_V2.md` §2, §8, §9).
//!
//! All helpers are allocation-free and `no_std`. Every KDF / CMAC / key-wrap helper has a
//! `*_with_engine` variant accepting any [`BlockCipher128`] (e.g. hardware AES-128); the
//! default functions delegate to [`SoftwareAes128`].

use core::fmt;

use od_proto::crypto::{CRYPTO_KEY_LEN, CRYPTO_NONCE_LEN, CRYPTO_TAG_LEN};
use zeroize::Zeroize;

use crate::{ccm_open_in_place, ccm_seal_in_place, cmac_parts, BlockCipher128, SoftwareAes128};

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
pub fn aes128_cmac_with_engine<A: BlockCipher128 + ?Sized>(
    engine: &A,
    key: &[u8; CRYPTO_KEY_LEN],
    msg: &[u8],
) -> [u8; 16] {
    cmac_parts(engine, key, &[msg])
}

/// Computes AES-128-CMAC (RFC 4493) over `msg` using [`SoftwareAes128`].
pub fn aes128_cmac(key: &[u8; CRYPTO_KEY_LEN], msg: &[u8]) -> [u8; 16] {
    aes128_cmac_with_engine(&SoftwareAes128, key, msg)
}

/// SP 800-56C two-step extraction over any [`BlockCipher128`]: `PRK = CMAC(salt, Z)`.
/// Passing `None` uses the 16-byte all-zero salt (claim flow).
pub fn extract_with_engine<A: BlockCipher128 + ?Sized>(
    engine: &A,
    salt: Option<&[u8; CRYPTO_KEY_LEN]>,
    z: &[u8; 32],
) -> [u8; 16] {
    let zero = [0u8; CRYPTO_KEY_LEN];
    aes128_cmac_with_engine(engine, salt.unwrap_or(&zero), z)
}

/// SP 800-56C two-step extraction using [`SoftwareAes128`]: `PRK = CMAC(salt, Z)`.
/// Passing `None` uses the 16-byte all-zero salt (claim flow).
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
pub fn kdf_with_engine<A: BlockCipher128 + ?Sized>(
    engine: &A,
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

/// Derives `K_ext`, `K_conf`, `K_lan`, and `K_v1_derived` from `K_dev` and `uid`
/// over any [`BlockCipher128`].
pub fn key_hierarchy_with_engine<A: BlockCipher128 + ?Sized>(
    engine: &A,
    k_dev: &[u8; CRYPTO_KEY_LEN],
    uid: &[u8; UID_LEN],
) -> KeyHierarchy {
    KeyHierarchy {
        k_ext: kdf_with_engine(engine, k_dev, "OD2/k-ext", uid).expect("valid fixed label/uid"),
        k_conf: kdf_with_engine(engine, k_dev, "OD2/k-conf", uid).expect("valid fixed label/uid"),
        k_lan: kdf_with_engine(engine, k_dev, "OD2/k-lan", uid).expect("valid fixed label/uid"),
        k_v1_derived: kdf_with_engine(engine, k_dev, "OD2/v1-compat", uid)
            .expect("valid fixed label/uid"),
    }
}

/// Derives `K_ext`, `K_conf`, `K_lan`, and `K_v1_derived` from `K_dev` and `uid`
/// using [`SoftwareAes128`].
pub fn key_hierarchy(k_dev: &[u8; CRYPTO_KEY_LEN], uid: &[u8; UID_LEN]) -> KeyHierarchy {
    key_hierarchy_with_engine(&SoftwareAes128, k_dev, uid)
}

/// `0x27` key at rest (`SECURITY_V2.md` §10.2) over any [`BlockCipher128`].
pub fn k_v1_at_rest_with_engine<A: BlockCipher128 + ?Sized>(
    engine: &A,
    k_dev: &[u8; CRYPTO_KEY_LEN],
    uid: &[u8; UID_LEN],
    legacy_unrotated: bool,
) -> [u8; CRYPTO_KEY_LEN] {
    if legacy_unrotated {
        *k_dev
    } else {
        kdf_with_engine(engine, k_dev, "OD2/v1-compat", uid).expect("valid fixed label/uid")
    }
}

/// `0x27` key at rest (`SECURITY_V2.md` §10.2) using [`SoftwareAes128`].
pub fn k_v1_at_rest(
    k_dev: &[u8; CRYPTO_KEY_LEN],
    uid: &[u8; UID_LEN],
    legacy_unrotated: bool,
) -> [u8; CRYPTO_KEY_LEN] {
    k_v1_at_rest_with_engine(&SoftwareAes128, k_dev, uid, legacy_unrotated)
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
pub fn session_keys_with_engine<A: BlockCipher128 + ?Sized>(
    engine: &A,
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
pub fn session_keys(
    prk: &[u8; CRYPTO_KEY_LEN],
    transcript: &[u8],
) -> Result<SessionKeys, KdfError> {
    session_keys_with_engine(&SoftwareAes128, prk, transcript)
}

/// `Cd = CMAC(Nd, "OD2/commit" || uid || Qd || Qc)` (`SECURITY_V2.md` §8.3)
/// over any [`BlockCipher128`].
pub fn commitment_with_engine<A: BlockCipher128 + ?Sized>(
    engine: &A,
    nd: &[u8; 16],
    uid: &[u8; UID_LEN],
    qd: &[u8; POINT_LEN],
    qc: &[u8; POINT_LEN],
) -> [u8; 16] {
    cmac_parts(engine, nd, &[b"OD2/commit", uid, qd, qc])
}

/// `Cd = CMAC(Nd, "OD2/commit" || uid || Qd || Qc)` (`SECURITY_V2.md` §8.3)
/// using [`SoftwareAes128`].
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
pub fn code_raw_with_engine<A: BlockCipher128 + ?Sized>(
    engine: &A,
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
pub fn wrap_claim_key_with_engine<A: BlockCipher128 + ?Sized>(
    engine: &A,
    k_wrap: &[u8; CRYPTO_KEY_LEN],
    uid: &[u8; UID_LEN],
    k_new: &[u8; CRYPTO_KEY_LEN],
) -> [u8; CRYPTO_KEY_LEN + CRYPTO_TAG_LEN] {
    let aad = wrap_aad(uid);
    let mut ct = *k_new;
    let mut tag = [0u8; CRYPTO_TAG_LEN];
    ccm_seal_in_place(engine, k_wrap, &WRAP_NONCE, &aad, &mut ct, &mut tag)
        .expect("16-byte wrap payload fits AES-128-CCM");
    let mut out = [0u8; CRYPTO_KEY_LEN + CRYPTO_TAG_LEN];
    out[..CRYPTO_KEY_LEN].copy_from_slice(&ct);
    out[CRYPTO_KEY_LEN..].copy_from_slice(&tag);
    ct.zeroize();
    out
}

/// Wraps a 16-byte `K_new` with `k_wrap` using [`SoftwareAes128`], returning
/// `ciphertext(16) || tag(12)` (`W`).
pub fn wrap_claim_key(
    k_wrap: &[u8; CRYPTO_KEY_LEN],
    uid: &[u8; UID_LEN],
    k_new: &[u8; CRYPTO_KEY_LEN],
) -> [u8; CRYPTO_KEY_LEN + CRYPTO_TAG_LEN] {
    wrap_claim_key_with_engine(&SoftwareAes128, k_wrap, uid, k_new)
}

/// Unwraps `W` (`ciphertext(16) || tag(12)`) with `k_wrap` over any [`BlockCipher128`],
/// returning `K_new` or `None` on bad tag.
pub fn unwrap_claim_key_with_engine<A: BlockCipher128 + ?Sized>(
    engine: &A,
    k_wrap: &[u8; CRYPTO_KEY_LEN],
    uid: &[u8; UID_LEN],
    wrapped: &[u8; CRYPTO_KEY_LEN + CRYPTO_TAG_LEN],
) -> Option<[u8; CRYPTO_KEY_LEN]> {
    let aad = wrap_aad(uid);
    let mut plain = [0u8; CRYPTO_KEY_LEN];
    plain.copy_from_slice(&wrapped[..CRYPTO_KEY_LEN]);
    let tag: &[u8; CRYPTO_TAG_LEN] = wrapped[CRYPTO_KEY_LEN..]
        .try_into()
        .expect("exact tag slice");
    if ccm_open_in_place(engine, k_wrap, &WRAP_NONCE, &aad, &mut plain, tag).is_ok() {
        Some(plain)
    } else {
        plain.zeroize();
        None
    }
}

/// Unwraps `W` (`ciphertext(16) || tag(12)`) with `k_wrap` using [`SoftwareAes128`],
/// returning `K_new` or `None` on bad tag.
pub fn unwrap_claim_key(
    k_wrap: &[u8; CRYPTO_KEY_LEN],
    uid: &[u8; UID_LEN],
    wrapped: &[u8; CRYPTO_KEY_LEN + CRYPTO_TAG_LEN],
) -> Option<[u8; CRYPTO_KEY_LEN]> {
    unwrap_claim_key_with_engine(&SoftwareAes128, k_wrap, uid, wrapped)
}

#[cfg(feature = "ecdh")]
pub mod ecdh {
    //! P-256 ECDH primitives for SEC2 (`SECURITY_V2.md` §2).

    use core::fmt;

    use p256::elliptic_curve::sec1::ToEncodedPoint;
    use p256::{EncodedPoint, PublicKey, SecretKey};
    use zeroize::Zeroize;

    use super::POINT_LEN;
    use crate::RandomSource;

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

    fn decode_peer_point(pub_xy: &[u8; POINT_LEN]) -> Result<PublicKey, EcdhError> {
        let mut sec1 = [0u8; 1 + POINT_LEN];
        sec1[0] = 0x04;
        sec1[1..].copy_from_slice(pub_xy);
        let point = EncodedPoint::from_bytes(sec1).map_err(|_| EcdhError::BadPoint)?;
        PublicKey::from_sec1_bytes(point.as_bytes()).map_err(|_| EcdhError::BadPoint)
    }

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
    pub fn is_valid_point(pub_xy: &[u8; POINT_LEN]) -> bool {
        decode_peer_point(pub_xy).is_ok()
    }

    /// Derives the 64-byte public key `X || Y` from a 32-byte big-endian scalar.
    pub fn public_from_scalar(scalar: &[u8; 32]) -> Result<[u8; POINT_LEN], EcdhError> {
        let sk = SecretKey::from_slice(scalar).map_err(|_| EcdhError::InvalidScalar)?;
        Ok(encode_public_xy(&sk.public_key()))
    }

    /// Computes P-256 ECDH shared secret `Z` (32-byte big-endian x-coordinate).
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
    pub struct EphemeralKeyPair {
        secret: SecretKey,
    }

    impl fmt::Debug for EphemeralKeyPair {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("EphemeralKeyPair(<redacted>)")
        }
    }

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
