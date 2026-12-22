//! Key-at-rest protection boundary for [`super::DeviceVault`].
//!
//! Host platforms supply an OS-keystore-backed master key via [`AeadKeyProtector`],
//! which wraps each 16-byte device key with AES-128-CCM-12 (via `od-crypto-rust`)
//! bound to `(hardware_key, slot, kind)` as AAD so blobs cannot be transplanted
//! across devices or slots.

use std::fmt;

use od_crypto_rust::{ccm_open_in_place, ccm_seal_in_place, SoftwareAes128};
use od_proto::crypto::{CRYPTO_KEY_LEN, CRYPTO_NONCE_LEN, CRYPTO_TAG_LEN};

use super::{KeyKind, KeyMaterial, KeySlot, VaultError};

const BLOB_FORMAT_PLAINTEXT: u8 = 0x00;
const BLOB_FORMAT_AEAD_CCM_V1: u8 = 0x01;
const AEAD_BLOB_LEN: usize = 1 + CRYPTO_NONCE_LEN + CRYPTO_KEY_LEN + CRYPTO_TAG_LEN;
const PLAINTEXT_BLOB_LEN: usize = 1 + CRYPTO_KEY_LEN;

/// Wraps and unwraps key material stored in SQLite.
pub trait KeyProtector: Send + Sync {
    fn wrap(
        &self,
        hardware_key: &str,
        slot: KeySlot,
        kind: KeyKind,
        plaintext: &KeyMaterial,
    ) -> Result<Vec<u8>, VaultError>;

    fn unwrap(
        &self,
        hardware_key: &str,
        slot: KeySlot,
        kind: KeyKind,
        blob: &[u8],
    ) -> Result<KeyMaterial, VaultError>;
}

/// Unencrypted fallback protector (for tests or hosts without an OS keystore).
#[derive(Clone, Copy, Debug, Default)]
pub struct PlaintextKeyProtector;

impl KeyProtector for PlaintextKeyProtector {
    fn wrap(
        &self,
        _hardware_key: &str,
        _slot: KeySlot,
        _kind: KeyKind,
        plaintext: &KeyMaterial,
    ) -> Result<Vec<u8>, VaultError> {
        let mut out = Vec::with_capacity(PLAINTEXT_BLOB_LEN);
        out.push(BLOB_FORMAT_PLAINTEXT);
        out.extend_from_slice(plaintext.expose_bytes());
        Ok(out)
    }

    fn unwrap(
        &self,
        _hardware_key: &str,
        _slot: KeySlot,
        _kind: KeyKind,
        blob: &[u8],
    ) -> Result<KeyMaterial, VaultError> {
        if blob.len() != PLAINTEXT_BLOB_LEN || blob[0] != BLOB_FORMAT_PLAINTEXT {
            return Err(VaultError::KeyProtection(
                "unexpected plaintext key blob format".into(),
            ));
        }
        let mut key = [0u8; CRYPTO_KEY_LEN];
        key.copy_from_slice(&blob[1..]);
        Ok(KeyMaterial::from_bytes(key))
    }
}

/// AES-128-CCM-12 key protector backed by a 16-byte host master key (typically
/// retrieved from macOS Keychain, Linux Secret Service, Windows DPAPI, or
/// Android Keystore).
pub struct AeadKeyProtector {
    master_key: [u8; CRYPTO_KEY_LEN],
}

impl Drop for AeadKeyProtector {
    fn drop(&mut self) {
        self.master_key.fill(0);
    }
}

impl fmt::Debug for AeadKeyProtector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AeadKeyProtector([REDACTED])")
    }
}

impl AeadKeyProtector {
    pub const fn new(master_key: [u8; CRYPTO_KEY_LEN]) -> Self {
        Self { master_key }
    }

    fn build_aad(hardware_key: &str, slot: KeySlot, kind: KeyKind) -> Vec<u8> {
        let kind_bytes = kind.as_str().as_bytes();
        let mut aad = Vec::with_capacity(14 + hardware_key.len() + kind_bytes.len());
        aad.extend_from_slice(b"od-vault-v1:");
        aad.extend_from_slice(hardware_key.as_bytes());
        aad.push(b':');
        aad.push(slot.as_u8());
        aad.push(b':');
        aad.extend_from_slice(kind_bytes);
        aad
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn random_nonce() -> Result<[u8; CRYPTO_NONCE_LEN], VaultError> {
        use od_crypto_rust::RandomSource;
        let mut nonce = [0u8; CRYPTO_NONCE_LEN];
        let mut rng = crate::sec2_client::OsRandomSource;
        rng.fill_random(&mut nonce)
            .map_err(|e| VaultError::KeyProtection(format!("nonce generation failed: {e}")))?;
        Ok(nonce)
    }

    #[cfg(target_arch = "wasm32")]
    fn random_nonce() -> Result<[u8; CRYPTO_NONCE_LEN], VaultError> {
        Err(VaultError::KeyProtection(
            "OS CSPRNG unavailable on wasm32".into(),
        ))
    }
}

impl KeyProtector for AeadKeyProtector {
    fn wrap(
        &self,
        hardware_key: &str,
        slot: KeySlot,
        kind: KeyKind,
        plaintext: &KeyMaterial,
    ) -> Result<Vec<u8>, VaultError> {
        let nonce = Self::random_nonce()?;
        let aad = Self::build_aad(hardware_key, slot, kind);
        let mut buf = *plaintext.expose_bytes();
        let mut tag = [0u8; CRYPTO_TAG_LEN];
        ccm_seal_in_place(
            &SoftwareAes128,
            &self.master_key,
            &nonce,
            &aad,
            &mut buf,
            &mut tag,
        )
        .map_err(|_| VaultError::KeyProtection("AEAD seal failed".into()))?;

        let mut out = Vec::with_capacity(AEAD_BLOB_LEN);
        out.push(BLOB_FORMAT_AEAD_CCM_V1);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&buf);
        out.extend_from_slice(&tag);
        buf.fill(0);
        Ok(out)
    }

    fn unwrap(
        &self,
        hardware_key: &str,
        slot: KeySlot,
        kind: KeyKind,
        blob: &[u8],
    ) -> Result<KeyMaterial, VaultError> {
        if blob.len() != AEAD_BLOB_LEN || blob[0] != BLOB_FORMAT_AEAD_CCM_V1 {
            return Err(VaultError::KeyProtection(
                "unexpected AEAD key blob format".into(),
            ));
        }
        let mut nonce = [0u8; CRYPTO_NONCE_LEN];
        nonce.copy_from_slice(&blob[1..1 + CRYPTO_NONCE_LEN]);
        let ct_start = 1 + CRYPTO_NONCE_LEN;
        let tag_start = ct_start + CRYPTO_KEY_LEN;
        let mut buf = [0u8; CRYPTO_KEY_LEN];
        buf.copy_from_slice(&blob[ct_start..tag_start]);
        let mut tag = [0u8; CRYPTO_TAG_LEN];
        tag.copy_from_slice(&blob[tag_start..]);

        let aad = Self::build_aad(hardware_key, slot, kind);
        ccm_open_in_place(
            &SoftwareAes128,
            &self.master_key,
            &nonce,
            &aad,
            &mut buf,
            &tag,
        )
        .map_err(|_| VaultError::KeyProtection("AEAD authentication failed".into()))?;
        Ok(KeyMaterial::from_bytes(buf))
    }
}
