//! Persistent SQLite device and key vault (`OD-33`).
//!
//! Stores device identity, cross-transport aliases, validated capability/config
//! caches (`CachedTagSnapshot`), claim state, and slot-indexed key material
//! behind a single-writer transactional SQLite store (on native targets).
//!
//! ## Secret Isolation
//! - [`KeyMaterial`] implements a redacted [`core::fmt::Debug`] (`[REDACTED; 16]`),
//!   does not implement [`core::fmt::Display`] or `serde::Serialize`, and zeroizes
//!   its bytes on `Drop`.
//! - UI/diagnostic summaries ([`DeviceVaultSummary`], [`KeySlotSummary`]) and
//!   redacted metadata exports never contain raw key bytes.

pub mod protector;
#[cfg(not(target_arch = "wasm32"))]
mod sqlite;

use std::fmt;

use od_proto::crypto::CRYPTO_KEY_LEN;
use serde::{Deserialize, Serialize};

use crate::coordinator::types::CachedTagSnapshot;

pub use protector::{AeadKeyProtector, KeyProtector, PlaintextKeyProtector};
#[cfg(not(target_arch = "wasm32"))]
pub use sqlite::{DeviceVault, SharedDeviceVault, CURRENT_SCHEMA_VERSION};

/// Key slot index stored per device in the vault.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct KeySlot(pub u8);

impl KeySlot {
    /// Primary active authentication/encryption key slot.
    pub const PRIMARY: Self = Self(0);
    /// Secondary / staged rotation key slot.
    pub const SECONDARY: Self = Self(1);
    /// Recovery / backup key slot.
    pub const RECOVERY: Self = Self(2);

    pub const fn as_u8(self) -> u8 {
        self.0
    }
}

/// Logical key type stored in a [`KeySlot`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyKind {
    /// Legacy v1 (`0x0050`) 16-byte pre-shared authentication key.
    V1Psk,
    /// FW 3.x SEC2 (`0x0056`) 16-byte master key.
    Sec2Master,
    /// Backup / recovery 16-byte key.
    Sec2Backup,
}

impl KeyKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V1Psk => "v1_psk",
            Self::Sec2Master => "sec2_master",
            Self::Sec2Backup => "sec2_backup",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "v1_psk" => Some(Self::V1Psk),
            "sec2_master" => Some(Self::Sec2Master),
            "sec2_backup" => Some(Self::Sec2Backup),
            _ => None,
        }
    }
}

/// 16-byte secret key material. Zeroized on drop, redacted in `Debug`, and
/// intentionally omits `Display` and `Serialize`.
#[derive(Clone, PartialEq, Eq)]
pub struct KeyMaterial([u8; CRYPTO_KEY_LEN]);

impl KeyMaterial {
    pub const fn from_bytes(bytes: [u8; CRYPTO_KEY_LEN]) -> Self {
        Self(bytes)
    }

    /// Explicitly exposes the raw 16-byte key for cryptographic handshakes or
    /// key wrapping. Never log or serialize the returned slice.
    pub const fn expose_bytes(&self) -> &[u8; CRYPTO_KEY_LEN] {
        &self.0
    }
}

impl Drop for KeyMaterial {
    fn drop(&mut self) {
        od_crypto_rust::zeroize_bytes(&mut self.0);
    }
}

impl fmt::Debug for KeyMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("KeyMaterial([REDACTED; 16])")
    }
}

/// Persisted claiming state of a device.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimState {
    #[default]
    Unclaimed,
    Claimed,
    Locked,
}

impl ClaimState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unclaimed => "unclaimed",
            Self::Claimed => "claimed",
            Self::Locked => "locked",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "unclaimed" => Some(Self::Unclaimed),
            "claimed" => Some(Self::Claimed),
            "locked" => Some(Self::Locked),
            _ => None,
        }
    }
}

/// Persisted authentication protocol used by a device.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthProtocol {
    #[default]
    None,
    /// Legacy v1 (`0x0050`) two-step challenge/response.
    V1Challenge,
    /// FW 3.x SEC2 (`0x0054`/`0x0056`) P-256 ECDH + SECTION 10 AES-CCM.
    Sec2Ecdh,
}

impl AuthProtocol {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::V1Challenge => "v1_challenge",
            Self::Sec2Ecdh => "sec2_ecdh",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "none" => Some(Self::None),
            "v1_challenge" => Some(Self::V1Challenge),
            "sec2_ecdh" => Some(Self::Sec2Ecdh),
            _ => None,
        }
    }
}

/// Persisted device identity and auth policy metadata (contains zero secrets).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRecord {
    pub hardware_key: String,
    pub display_name: Option<String>,
    pub firmware_version: Option<String>,
    pub claim_state: ClaimState,
    pub auth_protocol: AuthProtocol,
    /// Optional authenticated session TTL in milliseconds enforced via `expires_at`.
    pub session_ttl_ms: Option<u64>,
    pub updated_at_ms: u64,
}

/// Transport route alias mapped to a canonical `hardware_key`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceAlias {
    pub route_key: String,
    pub hardware_key: String,
    pub route_kind: String,
    pub last_seen_ms: u64,
}

/// Redacted key-slot metadata safe for diagnostics, logs, and Flutter UI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeySlotSummary {
    pub slot: KeySlot,
    pub kind: KeyKind,
    pub generation: u64,
    pub created_at_ms: u64,
    pub rotated_at_ms: Option<u64>,
}

/// Validated device configuration and capability cache persisted in the vault.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedDeviceConfig {
    pub hardware_key: String,
    pub snapshot: CachedTagSnapshot,
    pub raw_config: Option<Vec<u8>>,
    pub config_revision: u64,
    pub validated_at_ms: u64,
    /// Set after a config write or key rotation until a reboot is observed.
    pub needs_reboot_after_write: bool,
}

/// Redacted per-device summary safe for UI, diagnostics, and Flutter FFI responses.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceVaultSummary {
    pub device: DeviceRecord,
    pub aliases: Vec<DeviceAlias>,
    pub key_slots: Vec<KeySlotSummary>,
    pub has_cached_config: bool,
    pub config_revision: Option<u64>,
    pub needs_reboot_after_write: bool,
}

/// Errors returned by vault operations. Never embeds raw key material.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VaultError {
    Io(String),
    Sql(String),
    SchemaVersionUnsupported { found: u32, max_supported: u32 },
    MigrationFailed { from: u32, to: u32, reason: String },
    KeyProtection(String),
    NotFound(String),
    InvalidInput(String),
}

impl fmt::Display for VaultError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(msg) => write!(f, "vault I/O error: {msg}"),
            Self::Sql(msg) => write!(f, "vault SQL error: {msg}"),
            Self::SchemaVersionUnsupported {
                found,
                max_supported,
            } => write!(
                f,
                "unsupported vault schema version {found} (max supported {max_supported})"
            ),
            Self::MigrationFailed { from, to, reason } => {
                write!(f, "vault migration v{from} -> v{to} failed: {reason}")
            }
            Self::KeyProtection(msg) => write!(f, "vault key protection error: {msg}"),
            Self::NotFound(msg) => write!(f, "vault record not found: {msg}"),
            Self::InvalidInput(msg) => write!(f, "invalid vault input: {msg}"),
        }
    }
}

impl std::error::Error for VaultError {}
