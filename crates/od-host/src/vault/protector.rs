//! Key-at-rest protection boundary for [`super::DeviceVault`].
//!
//! Host platforms supply an OS-keystore-backed master key via [`AeadKeyProtector`],
//! which wraps each 16-byte device key with AES-128-CCM-12 (via `od-crypto-rust`)
//! bound to `(hardware_key, slot, kind)` as AAD so blobs cannot be transplanted
//! across devices or slots.

use std::fmt;

use od_crypto_rust::{ccm_open_in_place, ccm_seal_in_place, zeroize_bytes, SoftwareAes128};
use od_proto::crypto::{CRYPTO_KEY_LEN, CRYPTO_NONCE_LEN, CRYPTO_TAG_LEN};

use super::{KeyKind, KeyMaterial, KeySlot, VaultError};

/// Fixed-size secret array that volatile-zeroizes its bytes on [`Drop`].
struct ZeroizingArray<const N: usize>([u8; N]);

impl<const N: usize> ZeroizingArray<N> {
    fn zeroed() -> Self {
        Self([0u8; N])
    }

    fn new(bytes: [u8; N]) -> Self {
        Self(bytes)
    }

    fn as_slice(&self) -> &[u8] {
        &self.0
    }

    fn as_mut_array(&mut self) -> &mut [u8; N] {
        &mut self.0
    }

    fn take(mut self) -> [u8; N] {
        let out = self.0;
        zeroize_bytes(&mut self.0);
        out
    }
}

impl<const N: usize> Drop for ZeroizingArray<N> {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

/// Heap byte buffer that volatile-zeroizes its contents on [`Drop`].
#[cfg(not(target_arch = "wasm32"))]
struct ZeroizingBytesVec(Vec<u8>);

#[cfg(not(target_arch = "wasm32"))]
impl Drop for ZeroizingBytesVec {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

pub(crate) const BLOB_FORMAT_PLAINTEXT: u8 = 0x00;
const BLOB_FORMAT_AEAD_CCM_V1: u8 = 0x01;
const AEAD_BLOB_LEN: usize = 1 + CRYPTO_NONCE_LEN + CRYPTO_KEY_LEN + CRYPTO_TAG_LEN;
const PLAINTEXT_BLOB_LEN: usize = 1 + CRYPTO_KEY_LEN;
#[cfg(not(target_arch = "wasm32"))]
const LOCAL_MASTER_KEY_FILE_LEN: usize = 32;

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
        zeroize_bytes(&mut self.master_key);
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
        let mut buf = ZeroizingArray::new(*plaintext.expose_bytes());
        let mut tag = [0u8; CRYPTO_TAG_LEN];
        ccm_seal_in_place(
            &SoftwareAes128,
            &self.master_key,
            &nonce,
            &aad,
            buf.as_mut_array(),
            &mut tag,
        )
        .map_err(|_| VaultError::KeyProtection("AEAD seal failed".into()))?;

        let mut out = Vec::with_capacity(AEAD_BLOB_LEN);
        out.push(BLOB_FORMAT_AEAD_CCM_V1);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(buf.as_slice());
        out.extend_from_slice(&tag);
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
        let mut buf = ZeroizingArray::<CRYPTO_KEY_LEN>::zeroed();
        buf.as_mut_array()
            .copy_from_slice(&blob[ct_start..tag_start]);
        let mut tag = [0u8; CRYPTO_TAG_LEN];
        tag.copy_from_slice(&blob[tag_start..]);

        let aad = Self::build_aad(hardware_key, slot, kind);
        ccm_open_in_place(
            &SoftwareAes128,
            &self.master_key,
            &nonce,
            &aad,
            buf.as_mut_array(),
            &tag,
        )
        .map_err(|_| VaultError::KeyProtection("AEAD authentication failed".into()))?;
        Ok(KeyMaterial::from_bytes(buf.take()))
    }
}

/// Computes the sibling master-key file path (`<vault_path>.key`).
#[cfg(not(target_arch = "wasm32"))]
pub fn local_master_key_path(vault_path: &std::path::Path) -> std::path::PathBuf {
    let mut os = vault_path.as_os_str().to_os_string();
    os.push(".key");
    std::path::PathBuf::from(os)
}

/// Loads (or atomically creates with `0600` permissions on Unix) the 32-byte
/// device-local master key file `<vault_path>.key` and derives the 16-byte
/// AES-128 key for [`AeadKeyProtector`].
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn load_or_create_local_master_key(
    vault_path: &std::path::Path,
) -> Result<AeadKeyProtector, VaultError> {
    use od_crypto_rust::RandomSource;
    use sha2::{Digest, Sha256};
    use std::io::Write as _;

    let key_path = local_master_key_path(vault_path);
    let mut raw_key = ZeroizingArray::<LOCAL_MASTER_KEY_FILE_LEN>::zeroed();

    match std::fs::read(&key_path) {
        Ok(bytes) => {
            let bytes = ZeroizingBytesVec(bytes);
            if bytes.0.len() != LOCAL_MASTER_KEY_FILE_LEN {
                let actual = bytes.0.len();
                return Err(VaultError::KeyProtection(format!(
                    "invalid master key file length {actual} (expected {LOCAL_MASTER_KEY_FILE_LEN})"
                )));
            }
            raw_key.as_mut_array().copy_from_slice(&bytes.0);
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = key_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)
                    .map_err(|e| VaultError::Io(format!("create vault key dir: {e}")))?;
            }
            let mut rng = crate::sec2_client::OsRandomSource;
            rng.fill_random(raw_key.as_mut_array()).map_err(|e| {
                VaultError::KeyProtection(format!("master key generation failed: {e}"))
            })?;

            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let mut tmp_os = key_path.as_os_str().to_os_string();
            tmp_os.push(format!(".tmp.{}.{nanos}", std::process::id()));
            let tmp_path = std::path::PathBuf::from(tmp_os);

            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                opts.mode(0o600);
            }
            let write_res = (|| -> Result<(), std::io::Error> {
                let mut file = opts.open(&tmp_path)?;
                file.write_all(raw_key.as_slice())?;
                file.sync_all()?;
                Ok(())
            })();
            if let Err(e) = write_res {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(VaultError::Io(format!("write vault master key: {e}")));
            }
            if let Err(e) = std::fs::rename(&tmp_path, &key_path) {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(VaultError::Io(format!("commit vault master key: {e}")));
            }
        }
        Err(e) => {
            return Err(VaultError::Io(format!("read vault master key: {e}")));
        }
    }

    let mut hasher = Sha256::new();
    hasher.update(b"od-vault-master-v1:");
    hasher.update(raw_key.as_slice());
    drop(raw_key);
    let mut digest = ZeroizingArray::<32>::zeroed();
    digest.as_mut_array().copy_from_slice(&hasher.finalize());
    let mut derived = ZeroizingArray::<CRYPTO_KEY_LEN>::zeroed();
    derived
        .as_mut_array()
        .copy_from_slice(&digest.as_slice()[..CRYPTO_KEY_LEN]);
    Ok(AeadKeyProtector::new(derived.take()))
}
