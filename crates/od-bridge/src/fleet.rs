//! Protected fleet vault, FW 3.0 SEC2 claiming, and bounded telemetry history
//! facade for OpenDisplay Studio (`OD-50` backed by `OD-33` SQLite vault).
//!
//! ## Secret Isolation Contract
//! - Secret 16-byte keys are generated and wrapped strictly inside Rust using
//!   OS CSPRNG and [`od_host::vault::KeyMaterial`] (zeroized on drop).
//! - Every ordinary DTO returned to Flutter (`FleetVaultSummary`,
//!   `FleetVaultDeviceSummary`, `FleetKeySlotInfo`, `FleetClaimActionResult`,
//!   `DeviceTelemetrySnapshot`) and all logs/`Debug` outputs contain **only
//!   redacted metadata** and **never** secret key bytes.
//! - Explicit user-initiated Home Assistant interop (`fleet_export_device_key_hex`
//!   and `fleet_import_device_key_hex`) is the sole narrow boundary for
//!   copy/paste hex key transfer and never logs key material.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use od_proto::crypto::CRYPTO_KEY_LEN;

use crate::ble::DiscoveredDisplay;
use crate::cache::{PhysicalTargetId, RouteAlias};

#[cfg(not(target_arch = "wasm32"))]
use od_host::vault::{
    AuthProtocol, ClaimState, DeviceAlias, DeviceRecord, DeviceVaultSummary, KeyKind, KeyMaterial,
    KeySlot, SharedDeviceVault,
};

/// Maximum telemetry samples retained per canonical device in memory.
pub const MAX_TELEMETRY_SAMPLES_PER_DEVICE: usize = 48;

/// Redacted key-slot metadata safe for Flutter UI (zero secret key bytes).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FleetKeySlotInfo {
    pub slot: u8,
    pub kind: String,
    pub generation: u64,
    pub created_at_ms: u64,
    pub rotated_at_ms: Option<u64>,
}

/// Transport route alias associated with a canonical hardware key.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FleetDeviceAliasInfo {
    pub route_key: String,
    pub route_kind: String,
    pub last_seen_ms: u64,
}

/// Per-device protocol and panel compatibility summary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FleetCompatibilityInfo {
    pub firmware_version: Option<String>,
    pub fw3_sec2_capable: bool,
    pub supports_pipe: bool,
    pub supports_compression: bool,
    pub supports_partial: bool,
    pub supports_fast_refresh: bool,
    pub panel_width: Option<u16>,
    pub panel_height: Option<u16>,
    pub color_scheme_wire: Option<u8>,
}

/// Redacted per-device vault record and compatibility summary (zero secrets).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FleetVaultDeviceSummary {
    pub hardware_key: String,
    pub display_name: Option<String>,
    pub firmware_version: Option<String>,
    pub claim_state: String,
    pub auth_protocol: String,
    pub session_ttl_ms: Option<u64>,
    pub updated_at_ms: u64,
    pub aliases: Vec<FleetDeviceAliasInfo>,
    pub key_slots: Vec<FleetKeySlotInfo>,
    pub has_cached_config: bool,
    pub config_revision: Option<u64>,
    pub needs_reboot_after_write: bool,
    pub compatibility: FleetCompatibilityInfo,
}

/// Redacted fleet-wide vault summary safe for Flutter UI.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FleetVaultSummary {
    pub vault_initialized: bool,
    pub claimed_count: u32,
    pub locked_count: u32,
    pub unclaimed_count: u32,
    pub devices: Vec<FleetVaultDeviceSummary>,
}

/// Outcome of a protected host claim, unclaim, or key-rotation action.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FleetClaimActionResult {
    pub hardware_key: String,
    pub outcome: String,
    pub claim_state: String,
    pub key_slot: Option<u8>,
    pub key_generation: Option<u64>,
    pub needs_reboot_after_write: bool,
    pub message: String,
    pub summary: Option<FleetVaultDeviceSummary>,
}

/// Single point-in-time telemetry observation for a device.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TelemetrySample {
    pub timestamp_ms: u64,
    pub battery_mv: Option<u16>,
    pub battery_percent: Option<u8>,
    pub temperature_c: Option<i8>,
    pub rssi: Option<i16>,
    pub route_kind: String,
}

/// Bounded chronological telemetry history for one canonical device.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeviceTelemetrySnapshot {
    pub hardware_key: String,
    pub latest_timestamp_ms: Option<u64>,
    pub latest_battery_mv: Option<u16>,
    pub latest_battery_percent: Option<u8>,
    pub latest_temperature_c: Option<i8>,
    pub latest_rssi: Option<i16>,
    pub sample_count: u32,
    pub samples: Vec<TelemetrySample>,
}

#[derive(Default)]
struct TelemetryStore {
    by_device: BTreeMap<String, VecDeque<TelemetrySample>>,
}

fn telemetry_store() -> &'static Mutex<TelemetryStore> {
    static STORE: OnceLock<Mutex<TelemetryStore>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(TelemetryStore::default()))
}

fn canonical_hardware_key(device_key: &str) -> String {
    PhysicalTargetId::canonicalize(&RouteAlias::new(device_key))
        .as_str()
        .to_owned()
}

fn is_fw3_sec2_version(fw: Option<&str>) -> bool {
    let Some(raw) = fw.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let stripped = raw
        .strip_prefix('v')
        .or_else(|| raw.strip_prefix('V'))
        .unwrap_or(raw);
    let major = stripped
        .split('.')
        .next()
        .and_then(|part| part.parse::<u32>().ok());
    major.is_some_and(|m| m >= 3)
}

#[cfg(not(target_arch = "wasm32"))]
fn generate_os_random_key() -> Result<KeyMaterial, String> {
    use std::io::Read as _;
    let mut raw = [0u8; CRYPTO_KEY_LEN];
    let mut f = std::fs::File::open("/dev/urandom")
        .map_err(|e| format!("failed to open OS CSPRNG (/dev/urandom): {e}"))?;
    f.read_exact(&mut raw)
        .map_err(|e| format!("failed to read OS CSPRNG bytes: {e}"))?;
    let mat = KeyMaterial::from_bytes(raw);
    raw.fill(0);
    Ok(mat)
}

#[cfg(not(target_arch = "wasm32"))]
fn map_vault_summary(
    summary: DeviceVaultSummary,
    cached_cfg: Option<crate::ble::ProbedDisplayConfig>,
) -> FleetVaultDeviceSummary {
    let fw_version = summary.device.firmware_version.clone();
    let fw3_capable = summary.device.auth_protocol == AuthProtocol::Sec2Ecdh
        || is_fw3_sec2_version(fw_version.as_deref());
    let supports_pipe = fw3_capable || cached_cfg.is_some();
    let supports_compression = cached_cfg.is_some() || fw3_capable;
    let supports_partial = cached_cfg
        .as_ref()
        .is_some_and(|c| c.color_scheme_wire == 0);
    let supports_fast_refresh = cached_cfg
        .as_ref()
        .is_some_and(|c| c.drive_modes.len() > 1 || c.color_scheme_wire == 0);

    let compatibility = FleetCompatibilityInfo {
        firmware_version: fw_version.clone(),
        fw3_sec2_capable: fw3_capable,
        supports_pipe,
        supports_compression,
        supports_partial,
        supports_fast_refresh,
        panel_width: cached_cfg.as_ref().map(|c| c.panel_width),
        panel_height: cached_cfg.as_ref().map(|c| c.panel_height),
        color_scheme_wire: cached_cfg.as_ref().map(|c| c.color_scheme_wire),
    };

    FleetVaultDeviceSummary {
        hardware_key: summary.device.hardware_key,
        display_name: summary.device.display_name,
        firmware_version: fw_version,
        claim_state: summary.device.claim_state.as_str().to_owned(),
        auth_protocol: summary.device.auth_protocol.as_str().to_owned(),
        session_ttl_ms: summary.device.session_ttl_ms,
        updated_at_ms: summary.device.updated_at_ms,
        aliases: summary
            .aliases
            .into_iter()
            .map(|a| FleetDeviceAliasInfo {
                route_key: a.route_key,
                route_kind: a.route_kind,
                last_seen_ms: a.last_seen_ms,
            })
            .collect(),
        key_slots: summary
            .key_slots
            .into_iter()
            .map(|k| FleetKeySlotInfo {
                slot: k.slot.as_u8(),
                kind: k.kind.as_str().to_owned(),
                generation: k.generation,
                created_at_ms: k.created_at_ms,
                rotated_at_ms: k.rotated_at_ms,
            })
            .collect(),
        has_cached_config: summary.has_cached_config,
        config_revision: summary.config_revision,
        needs_reboot_after_write: summary.needs_reboot_after_write,
        compatibility,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn read_vault_summary_from(vault: &SharedDeviceVault) -> Result<FleetVaultSummary, String> {
    let raw_summaries = vault.with_vault(|v| -> Result<Vec<DeviceVaultSummary>, String> {
        let devices = v.list_devices().map_err(|e| e.to_string())?;
        let mut out = Vec::with_capacity(devices.len());
        for dev in devices {
            if let Some(s) = v
                .device_summary(&dev.hardware_key)
                .map_err(|e| e.to_string())?
            {
                out.push(s);
            }
        }
        Ok(out)
    })?;

    let mut claimed_count = 0u32;
    let mut locked_count = 0u32;
    let mut unclaimed_count = 0u32;
    let mut devices = Vec::with_capacity(raw_summaries.len());
    for raw in raw_summaries {
        match raw.device.claim_state {
            ClaimState::Claimed => claimed_count += 1,
            ClaimState::Locked => locked_count += 1,
            ClaimState::Unclaimed => unclaimed_count += 1,
        }
        let cached_cfg = crate::ble::ble_get_cached_tag_config(raw.device.hardware_key.clone());
        devices.push(map_vault_summary(raw, cached_cfg));
    }

    Ok(FleetVaultSummary {
        vault_initialized: true,
        claimed_count,
        locked_count,
        unclaimed_count,
        devices,
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn read_device_summary_from(
    vault: &SharedDeviceVault,
    device_key: &str,
) -> Result<Option<FleetVaultDeviceSummary>, String> {
    let canonical = canonical_hardware_key(device_key);
    let raw = vault.with_vault(|v| -> Result<Option<DeviceVaultSummary>, String> {
        let hw = v
            .resolve_hardware_key(device_key)
            .map_err(|e| e.to_string())?
            .unwrap_or(canonical);
        v.device_summary(&hw).map_err(|e| e.to_string())
    })?;
    Ok(raw.map(|s| {
        let cfg = crate::ble::ble_get_cached_tag_config(s.device.hardware_key.clone());
        map_vault_summary(s, cfg)
    }))
}

#[cfg(not(target_arch = "wasm32"))]
fn require_bridge_vault() -> Result<SharedDeviceVault, String> {
    crate::cache::active_bridge_vault()
        .ok_or_else(|| "SQLite device vault is not initialized yet".to_owned())
}

/// Initializes the shared SQLite device/key vault in the directory of
/// `store_path` and returns the redacted fleet vault summary.
pub fn fleet_vault_init(store_path: String) -> Result<FleetVaultSummary, String> {
    crate::cache::init_tag_cache_from_store_path(&store_path);
    fleet_vault_summary()
}

/// Returns the redacted fleet-wide vault summary (zero secret key bytes).
pub fn fleet_vault_summary() -> Result<FleetVaultSummary, String> {
    #[cfg(target_arch = "wasm32")]
    {
        Ok(FleetVaultSummary {
            vault_initialized: false,
            claimed_count: 0,
            locked_count: 0,
            unclaimed_count: 0,
            devices: Vec::new(),
        })
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let Some(vault) = crate::cache::active_bridge_vault() else {
            return Ok(FleetVaultSummary {
                vault_initialized: false,
                claimed_count: 0,
                locked_count: 0,
                unclaimed_count: 0,
                devices: Vec::new(),
            });
        };
        read_vault_summary_from(&vault)
    }
}

/// Returns the redacted vault summary for a single device (resolved by canonical
/// hardware key or route alias).
pub fn fleet_device_vault_summary(
    device_key: String,
) -> Result<Option<FleetVaultDeviceSummary>, String> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = device_key;
        Ok(None)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let Some(vault) = crate::cache::active_bridge_vault() else {
            return Ok(None);
        };
        read_device_summary_from(&vault, &device_key)
    }
}

/// Executes a protected FW 3.0 SEC2 claim in Rust using the `OD-33` SQLite vault.
///
/// - Always preserves device identity (`hardware_key` + route alias) even if
///   cancelled or rejected so the tag remains identifiable after reconnect.
/// - Generates the 16-byte SEC2 master key inside Rust and never returns raw
///   key material to Flutter.
#[allow(clippy::too_many_arguments)]
pub fn fleet_claim_device_sec2(
    device_key: String,
    display_name: Option<String>,
    firmware_version: Option<String>,
    route_kind: String,
    session_ttl_ms: Option<u64>,
    job_id: Option<u64>,
    now_ms: u64,
) -> Result<FleetClaimActionResult, String> {
    let hw = canonical_hardware_key(&device_key);
    if hw.is_empty() {
        return Err("device_key must not be empty".to_owned());
    }

    #[cfg(target_arch = "wasm32")]
    {
        let _ = (
            display_name,
            firmware_version,
            route_kind,
            session_ttl_ms,
            job_id,
            now_ms,
        );
        return Ok(FleetClaimActionResult {
            hardware_key: hw,
            outcome: "error".to_owned(),
            claim_state: "unclaimed".to_owned(),
            key_slot: None,
            key_generation: None,
            needs_reboot_after_write: false,
            message: "SQLite device vault is unavailable on wasm32".to_owned(),
            summary: None,
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let vault = require_bridge_vault()?;
        let normalized_route = if route_kind.trim().is_empty() {
            "ble".to_owned()
        } else {
            route_kind.trim().to_ascii_lowercase()
        };

        // 1. Ensure device identity + route alias are recorded before checking
        //    cancellation/lockout so the tag stays identifiable after reconnect.
        let existing_state = vault.with_vault(|v| -> Result<ClaimState, String> {
            let existing = v.get_device(&hw).map_err(|e| e.to_string())?;
            let state = existing
                .as_ref()
                .map(|r| r.claim_state)
                .unwrap_or(ClaimState::Unclaimed);
            let record = DeviceRecord {
                hardware_key: hw.clone(),
                display_name: display_name
                    .clone()
                    .or_else(|| existing.as_ref().and_then(|r| r.display_name.clone())),
                firmware_version: firmware_version
                    .clone()
                    .or_else(|| existing.as_ref().and_then(|r| r.firmware_version.clone())),
                claim_state: state,
                auth_protocol: existing
                    .as_ref()
                    .map(|r| r.auth_protocol)
                    .unwrap_or(AuthProtocol::None),
                session_ttl_ms: existing.as_ref().and_then(|r| r.session_ttl_ms),
                updated_at_ms: now_ms,
            };
            v.upsert_device(&record).map_err(|e| e.to_string())?;
            v.upsert_alias(&DeviceAlias {
                route_key: device_key.clone(),
                hardware_key: hw.clone(),
                route_kind: normalized_route.clone(),
                last_seen_ms: now_ms,
            })
            .map_err(|e| e.to_string())?;
            Ok(state)
        })?;

        // 2. Check cancellation before provisioning key material.
        if job_id.is_some_and(crate::api::is_job_cancelled) {
            let summary = read_device_summary_from(&vault, &hw)?;
            return Ok(FleetClaimActionResult {
                hardware_key: hw,
                outcome: "cancelled".to_owned(),
                claim_state: existing_state.as_str().to_owned(),
                key_slot: None,
                key_generation: None,
                needs_reboot_after_write: false,
                message: "Claim cancelled before key provisioning; device identity preserved."
                    .to_owned(),
                summary,
            });
        }

        // 3. Reject if device is locked out.
        if existing_state == ClaimState::Locked {
            let summary = read_device_summary_from(&vault, &hw)?;
            return Ok(FleetClaimActionResult {
                hardware_key: hw,
                outcome: "rejected".to_owned(),
                claim_state: ClaimState::Locked.as_str().to_owned(),
                key_slot: None,
                key_generation: None,
                needs_reboot_after_write: false,
                message: "Claim rejected: device is locked out; factory reset required.".to_owned(),
                summary,
            });
        }

        // 4. Generate a fresh 16-byte SEC2 master key inside Rust and persist atomically.
        let key = generate_os_random_key()?;
        let generation = vault.with_vault(|v| {
            v.record_claim(
                &hw,
                AuthProtocol::Sec2Ecdh,
                KeySlot::PRIMARY,
                KeyKind::Sec2Master,
                &key,
                session_ttl_ms,
                now_ms,
            )
            .map_err(|e| e.to_string())
        })?;
        drop(key);

        let summary = read_device_summary_from(&vault, &hw)?;
        Ok(FleetClaimActionResult {
            hardware_key: hw,
            outcome: "claimed".to_owned(),
            claim_state: ClaimState::Claimed.as_str().to_owned(),
            key_slot: Some(KeySlot::PRIMARY.as_u8()),
            key_generation: Some(generation),
            needs_reboot_after_write: false,
            message: format!("Claimed with FW 3.0 SEC2 (slot 0, gen #{generation})."),
            summary,
        })
    }
}

/// Marks a device as locked out in the vault while preserving its identity and
/// route aliases (e.g., after a live `CMD_SEC_STATUS` lockout or rejected claim).
pub fn fleet_mark_device_locked(
    device_key: String,
    display_name: Option<String>,
    firmware_version: Option<String>,
    route_kind: String,
    now_ms: u64,
) -> Result<FleetClaimActionResult, String> {
    let hw = canonical_hardware_key(&device_key);
    if hw.is_empty() {
        return Err("device_key must not be empty".to_owned());
    }

    #[cfg(target_arch = "wasm32")]
    {
        let _ = (display_name, firmware_version, route_kind, now_ms);
        return Ok(FleetClaimActionResult {
            hardware_key: hw,
            outcome: "error".to_owned(),
            claim_state: "locked".to_owned(),
            key_slot: None,
            key_generation: None,
            needs_reboot_after_write: false,
            message: "SQLite device vault is unavailable on wasm32".to_owned(),
            summary: None,
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let vault = require_bridge_vault()?;
        let normalized_route = if route_kind.trim().is_empty() {
            "ble".to_owned()
        } else {
            route_kind.trim().to_ascii_lowercase()
        };
        vault.with_vault(|v| -> Result<(), String> {
            let existing = v.get_device(&hw).map_err(|e| e.to_string())?;
            let record = DeviceRecord {
                hardware_key: hw.clone(),
                display_name: display_name
                    .clone()
                    .or_else(|| existing.as_ref().and_then(|r| r.display_name.clone())),
                firmware_version: firmware_version
                    .clone()
                    .or_else(|| existing.as_ref().and_then(|r| r.firmware_version.clone())),
                claim_state: ClaimState::Locked,
                auth_protocol: existing
                    .as_ref()
                    .map(|r| r.auth_protocol)
                    .unwrap_or(AuthProtocol::Sec2Ecdh),
                session_ttl_ms: existing.as_ref().and_then(|r| r.session_ttl_ms),
                updated_at_ms: now_ms,
            };
            v.upsert_device(&record).map_err(|e| e.to_string())?;
            v.upsert_alias(&DeviceAlias {
                route_key: device_key.clone(),
                hardware_key: hw.clone(),
                route_kind: normalized_route,
                last_seen_ms: now_ms,
            })
            .map_err(|e| e.to_string())?;
            Ok(())
        })?;
        let summary = read_device_summary_from(&vault, &hw)?;
        Ok(FleetClaimActionResult {
            hardware_key: hw,
            outcome: "locked".to_owned(),
            claim_state: ClaimState::Locked.as_str().to_owned(),
            key_slot: None,
            key_generation: None,
            needs_reboot_after_write: false,
            message: "Device marked locked; identity preserved for reconnect.".to_owned(),
            summary,
        })
    }
}

/// Unclaims a device in the vault (deletes all stored key slots and resets
/// `claim_state` to `unclaimed`) while preserving its canonical `hardware_key`,
/// `display_name`, `firmware_version`, and route aliases.
pub fn fleet_unclaim_device(
    device_key: String,
    now_ms: u64,
) -> Result<FleetClaimActionResult, String> {
    let hw = canonical_hardware_key(&device_key);
    if hw.is_empty() {
        return Err("device_key must not be empty".to_owned());
    }

    #[cfg(target_arch = "wasm32")]
    {
        let _ = now_ms;
        return Ok(FleetClaimActionResult {
            hardware_key: hw,
            outcome: "error".to_owned(),
            claim_state: "unclaimed".to_owned(),
            key_slot: None,
            key_generation: None,
            needs_reboot_after_write: false,
            message: "SQLite device vault is unavailable on wasm32".to_owned(),
            summary: None,
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let vault = require_bridge_vault()?;
        vault.with_vault(|v| -> Result<(), String> {
            let existing = v.get_device(&hw).map_err(|e| e.to_string())?;
            let _ = v
                .delete_key(&hw, KeySlot::PRIMARY)
                .map_err(|e| e.to_string())?;
            let _ = v
                .delete_key(&hw, KeySlot::SECONDARY)
                .map_err(|e| e.to_string())?;
            let _ = v
                .delete_key(&hw, KeySlot::RECOVERY)
                .map_err(|e| e.to_string())?;
            let record = DeviceRecord {
                hardware_key: hw.clone(),
                display_name: existing.as_ref().and_then(|r| r.display_name.clone()),
                firmware_version: existing.as_ref().and_then(|r| r.firmware_version.clone()),
                claim_state: ClaimState::Unclaimed,
                auth_protocol: AuthProtocol::None,
                session_ttl_ms: None,
                updated_at_ms: now_ms,
            };
            v.upsert_device(&record).map_err(|e| e.to_string())?;
            Ok(())
        })?;
        let summary = read_device_summary_from(&vault, &hw)?;
        Ok(FleetClaimActionResult {
            hardware_key: hw,
            outcome: "unclaimed".to_owned(),
            claim_state: ClaimState::Unclaimed.as_str().to_owned(),
            key_slot: None,
            key_generation: None,
            needs_reboot_after_write: false,
            message: "Device unclaimed and vault keys removed; identity preserved.".to_owned(),
            summary,
        })
    }
}

/// Rotates a device's SEC2 key in `slot` inside Rust and marks any cached
/// config as requiring reboot (`replace_key_and_require_reboot`).
pub fn fleet_rotate_device_key(
    device_key: String,
    slot: u8,
    now_ms: u64,
) -> Result<FleetClaimActionResult, String> {
    let hw = canonical_hardware_key(&device_key);
    if hw.is_empty() {
        return Err("device_key must not be empty".to_owned());
    }

    #[cfg(target_arch = "wasm32")]
    {
        let _ = (slot, now_ms);
        return Ok(FleetClaimActionResult {
            hardware_key: hw,
            outcome: "error".to_owned(),
            claim_state: "unclaimed".to_owned(),
            key_slot: None,
            key_generation: None,
            needs_reboot_after_write: false,
            message: "SQLite device vault is unavailable on wasm32".to_owned(),
            summary: None,
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let vault = require_bridge_vault()?;
        let existing = vault.with_vault(|v| v.get_device(&hw).map_err(|e| e.to_string()))?;
        let Some(record) = existing else {
            return Ok(FleetClaimActionResult {
                hardware_key: hw,
                outcome: "rejected".to_owned(),
                claim_state: ClaimState::Unclaimed.as_str().to_owned(),
                key_slot: None,
                key_generation: None,
                needs_reboot_after_write: false,
                message: "Cannot rotate key: device is not claimed in the vault.".to_owned(),
                summary: None,
            });
        };
        if record.claim_state != ClaimState::Claimed {
            let summary = read_device_summary_from(&vault, &hw)?;
            return Ok(FleetClaimActionResult {
                hardware_key: hw,
                outcome: "rejected".to_owned(),
                claim_state: record.claim_state.as_str().to_owned(),
                key_slot: None,
                key_generation: None,
                needs_reboot_after_write: false,
                message: format!(
                    "Cannot rotate key while device is {}.",
                    record.claim_state.as_str()
                ),
                summary,
            });
        }

        let key_slot = KeySlot(slot);
        let key_kind = if key_slot == KeySlot::RECOVERY {
            KeyKind::Sec2Backup
        } else {
            KeyKind::Sec2Master
        };
        let new_key = generate_os_random_key()?;
        let generation = vault.with_vault(|v| {
            v.replace_key_and_require_reboot(&hw, key_slot, key_kind, &new_key, now_ms)
                .map_err(|e| e.to_string())
        })?;
        drop(new_key);

        let summary = read_device_summary_from(&vault, &hw)?;
        Ok(FleetClaimActionResult {
            hardware_key: hw,
            outcome: "rotated".to_owned(),
            claim_state: ClaimState::Claimed.as_str().to_owned(),
            key_slot: Some(slot),
            key_generation: Some(generation),
            needs_reboot_after_write: true,
            message: format!(
                "Rotated key in slot {slot} to generation #{generation}; device reboot required."
            ),
            summary,
        })
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn encode_key_hex_lower(bytes: &[u8; CRYPTO_KEY_LEN]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(CRYPTO_KEY_LEN * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(not(target_arch = "wasm32"))]
fn parse_device_key_hex(raw: &str) -> Result<KeyMaterial, String> {
    let trimmed = raw.trim();
    let without_prefix = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);

    let mut nibbles = [0u8; CRYPTO_KEY_LEN * 2];
    let mut count = 0usize;
    for ch in without_prefix.chars() {
        if ch.is_ascii_whitespace() || ch == ':' {
            continue;
        }
        let val = match ch {
            '0'..='9' => (ch as u8) - b'0',
            'a'..='f' => (ch as u8) - b'a' + 10,
            'A'..='F' => (ch as u8) - b'A' + 10,
            _ => {
                return Err(
                    "Invalid hex character in device key (expected 0-9, a-f, optional colons/spaces)."
                        .to_owned(),
                );
            }
        };
        if count >= nibbles.len() {
            return Err(format!(
                "Device key must be exactly {} hex characters (16 bytes), got more.",
                CRYPTO_KEY_LEN * 2
            ));
        }
        nibbles[count] = val;
        count += 1;
    }

    if count != CRYPTO_KEY_LEN * 2 {
        return Err(format!(
            "Device key must be exactly {} hex characters (16 bytes), got {count}.",
            CRYPTO_KEY_LEN * 2
        ));
    }

    let mut bytes = [0u8; CRYPTO_KEY_LEN];
    for i in 0..CRYPTO_KEY_LEN {
        bytes[i] = (nibbles[i * 2] << 4) | nibbles[i * 2 + 1];
    }
    nibbles.fill(0);
    let mat = KeyMaterial::from_bytes(bytes);
    bytes.fill(0);
    Ok(mat)
}

/// Explicitly exports a stored 16-byte device key as a lowercase 32-char hex
/// string for user-initiated copy-paste into Home Assistant.
///
/// Never logs secret key bytes.
pub fn fleet_export_device_key_hex(hardware_id: String, slot: u8) -> Result<String, String> {
    let hw = canonical_hardware_key(&hardware_id);
    if hw.is_empty() {
        return Err("hardware_id must not be empty".to_owned());
    }

    #[cfg(target_arch = "wasm32")]
    {
        let _ = slot;
        return Err("SQLite device vault is unavailable on wasm32".to_owned());
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let vault = require_bridge_vault()?;
        let key_opt = vault.with_vault(|v| -> Result<Option<KeyMaterial>, String> {
            let resolved = v
                .resolve_hardware_key(&hardware_id)
                .map_err(|e| e.to_string())?
                .unwrap_or_else(|| hw.clone());
            let found = v
                .get_key(&resolved, KeySlot(slot))
                .map_err(|e| e.to_string())?;
            Ok(found.map(|(_kind, mat, _gen)| mat))
        })?;
        let Some(key) = key_opt else {
            return Err(format!("No key stored for {hw} in slot {slot}."));
        };
        let hex = encode_key_hex_lower(key.expose_bytes());
        drop(key);
        Ok(hex)
    }
}

/// Imports a user-supplied 32-char hex device key (ignoring optional whitespace,
/// colons, and leading `0x`), wraps it into the `OD-33` SQLite vault via
/// `AeadKeyProtector`, marks the device claimed/keyed, and returns the strictly
/// redacted [`FleetVaultDeviceSummary`].
///
/// Never logs secret key bytes.
pub fn fleet_import_device_key_hex(
    hardware_id: String,
    slot: u8,
    key_hex: String,
    display_name: Option<String>,
) -> Result<FleetVaultDeviceSummary, String> {
    let hw = canonical_hardware_key(&hardware_id);
    if hw.is_empty() {
        return Err("hardware_id must not be empty".to_owned());
    }

    #[cfg(target_arch = "wasm32")]
    {
        let _ = (slot, key_hex, display_name);
        return Err("SQLite device vault is unavailable on wasm32".to_owned());
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let key = parse_device_key_hex(&key_hex)?;
        let vault = require_bridge_vault()?;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let key_slot = KeySlot(slot);
        let key_kind = if key_slot == KeySlot::RECOVERY {
            KeyKind::Sec2Backup
        } else {
            KeyKind::Sec2Master
        };
        let cleaned_name = display_name
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        let resolved_hw = vault.with_vault(|v| -> Result<String, String> {
            let resolved = v
                .resolve_hardware_key(&hardware_id)
                .map_err(|e| e.to_string())?
                .unwrap_or_else(|| hw.clone());
            let existing = v.get_device(&resolved).map_err(|e| e.to_string())?;
            let record = DeviceRecord {
                hardware_key: resolved.clone(),
                display_name: cleaned_name
                    .clone()
                    .or_else(|| existing.as_ref().and_then(|r| r.display_name.clone())),
                firmware_version: existing.as_ref().and_then(|r| r.firmware_version.clone()),
                claim_state: ClaimState::Claimed,
                auth_protocol: AuthProtocol::Sec2Ecdh,
                session_ttl_ms: existing.as_ref().and_then(|r| r.session_ttl_ms),
                updated_at_ms: now_ms,
            };
            v.upsert_device(&record).map_err(|e| e.to_string())?;
            v.record_claim(
                &resolved,
                AuthProtocol::Sec2Ecdh,
                key_slot,
                key_kind,
                &key,
                record.session_ttl_ms,
                now_ms,
            )
            .map_err(|e| e.to_string())?;
            Ok(resolved)
        })?;
        drop(key);

        read_device_summary_from(&vault, &resolved_hw)?
            .ok_or_else(|| format!("Failed to read imported device summary for {resolved_hw}"))
    }
}

/// Exports redacted vault metadata JSON (strictly zero secret key bytes).
pub fn fleet_export_redacted_vault_json() -> Result<String, String> {
    #[cfg(target_arch = "wasm32")]
    {
        Ok("[]".to_owned())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let Some(vault) = crate::cache::active_bridge_vault() else {
            return Ok("[]".to_owned());
        };
        vault.with_vault(|v| v.export_redacted_metadata_json().map_err(|e| e.to_string()))
    }
}

/// Records a telemetry observation for `device_key` into the bounded per-device
/// ring buffer and returns the updated [`DeviceTelemetrySnapshot`].
pub fn fleet_record_telemetry(
    device_key: String,
    timestamp_ms: u64,
    battery_mv: Option<u16>,
    capacity_estimator_wire: u8,
    temperature_c: Option<i8>,
    rssi: Option<i16>,
    route_kind: String,
) -> DeviceTelemetrySnapshot {
    let hw = canonical_hardware_key(&device_key);
    let battery_percent = battery_mv
        .filter(|&mv| mv > 0)
        .map(|mv| od_proto::battery::battery_soc_percent_or_default(capacity_estimator_wire, mv));
    let sample = TelemetrySample {
        timestamp_ms,
        battery_mv,
        battery_percent,
        temperature_c,
        rssi,
        route_kind: if route_kind.trim().is_empty() {
            "ble".to_owned()
        } else {
            route_kind.trim().to_ascii_lowercase()
        },
    };

    let mut store = telemetry_store().lock().unwrap_or_else(|e| e.into_inner());
    let ring = store.by_device.entry(hw.clone()).or_default();
    if ring.len() >= MAX_TELEMETRY_SAMPLES_PER_DEVICE {
        ring.pop_front();
    }
    ring.push_back(sample);
    snapshot_from_ring(&hw, ring)
}

/// Records telemetry automatically from an accepted BLE advertisement.
pub(crate) fn record_telemetry_from_adv(tag: &DiscoveredDisplay) {
    if tag.battery_mv.is_none() && tag.temperature_c.is_none() && tag.rssi.is_none() {
        return;
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let _ = fleet_record_telemetry(
        tag.device_key.clone(),
        now_ms,
        tag.battery_mv,
        0,
        tag.temperature_c,
        tag.rssi,
        "ble".to_owned(),
    );
}

/// Returns the bounded telemetry history snapshot for a single device.
pub fn fleet_telemetry_snapshot(device_key: String) -> DeviceTelemetrySnapshot {
    let hw = canonical_hardware_key(&device_key);
    let store = telemetry_store().lock().unwrap_or_else(|e| e.into_inner());
    match store.by_device.get(&hw) {
        Some(ring) => snapshot_from_ring(&hw, ring),
        None => DeviceTelemetrySnapshot {
            hardware_key: hw,
            latest_timestamp_ms: None,
            latest_battery_mv: None,
            latest_battery_percent: None,
            latest_temperature_c: None,
            latest_rssi: None,
            sample_count: 0,
            samples: Vec::new(),
        },
    }
}

/// Returns telemetry history snapshots for all devices observed in this process.
pub fn fleet_telemetry_snapshots() -> Vec<DeviceTelemetrySnapshot> {
    let store = telemetry_store().lock().unwrap_or_else(|e| e.into_inner());
    store
        .by_device
        .iter()
        .map(|(hw, ring)| snapshot_from_ring(hw, ring))
        .collect()
}

fn snapshot_from_ring(hw: &str, ring: &VecDeque<TelemetrySample>) -> DeviceTelemetrySnapshot {
    let latest = ring.back();
    DeviceTelemetrySnapshot {
        hardware_key: hw.to_owned(),
        latest_timestamp_ms: latest.map(|s| s.timestamp_ms),
        latest_battery_mv: latest.and_then(|s| s.battery_mv),
        latest_battery_percent: latest.and_then(|s| s.battery_percent),
        latest_temperature_c: latest.and_then(|s| s.temperature_c),
        latest_rssi: latest.and_then(|s| s.rssi),
        sample_count: ring.len() as u32,
        samples: ring.iter().cloned().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vault_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn unique_test_store_path(name: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("od50_fleet_{name}_{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("mirror_state_v1.json")
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn claim_rotate_unclaim_preserves_identity_and_never_leaks_secret_bytes() {
        let _guard = vault_test_lock();
        let store_path = unique_test_store_path("claim_rotate_unclaim");
        let init = fleet_vault_init(store_path).unwrap();
        assert!(init.vault_initialized);

        let dev_key = "ble:AA:BB:CC:DD:EE:01".to_owned();
        let claimed = fleet_claim_device_sec2(
            dev_key.clone(),
            Some("Living Room Desk".to_owned()),
            Some("3.0.4".to_owned()),
            "ble".to_owned(),
            Some(300_000),
            None,
            1_000,
        )
        .unwrap();
        assert_eq!(claimed.outcome, "claimed");
        assert_eq!(claimed.claim_state, "claimed");
        assert_eq!(claimed.hardware_key, "aa:bb:cc:dd:ee:01");
        assert_eq!(claimed.key_slot, Some(0));
        assert_eq!(claimed.key_generation, Some(1));
        let summary = claimed.summary.expect("claimed summary");
        assert_eq!(summary.display_name.as_deref(), Some("Living Room Desk"));
        assert!(summary.compatibility.fw3_sec2_capable);
        assert_eq!(summary.key_slots.len(), 1);
        assert_eq!(summary.key_slots[0].kind, "sec2_master");
        assert_eq!(summary.key_slots[0].generation, 1);

        // Rotate primary key -> gen #2 + needs_reboot_after_write.
        let rotated = fleet_rotate_device_key(dev_key.clone(), 0, 2_000).unwrap();
        assert_eq!(rotated.outcome, "rotated");
        assert_eq!(rotated.key_generation, Some(2));
        assert!(rotated.needs_reboot_after_write);
        let rot_summary = rotated.summary.expect("rotated summary");
        assert_eq!(rot_summary.key_slots[0].generation, 2);
        assert_eq!(rot_summary.key_slots[0].rotated_at_ms, Some(2_000));

        // Redacted JSON export must never contain key bytes or key material fields.
        let exported = fleet_export_redacted_vault_json().unwrap();
        assert!(exported.contains("aa:bb:cc:dd:ee:01"));
        assert!(!exported.contains("wrapped_key"));
        assert!(!exported.contains("key_bytes"));
        assert!(!exported.contains("secret"));

        // Unclaim removes keys while preserving identity + alias.
        let unclaimed = fleet_unclaim_device(dev_key.clone(), 3_000).unwrap();
        assert_eq!(unclaimed.outcome, "unclaimed");
        assert_eq!(unclaimed.claim_state, "unclaimed");
        let unc_summary = unclaimed.summary.expect("unclaimed summary");
        assert_eq!(unc_summary.hardware_key, "aa:bb:cc:dd:ee:01");
        assert_eq!(
            unc_summary.display_name.as_deref(),
            Some("Living Room Desk")
        );
        assert!(unc_summary.key_slots.is_empty());
        assert!(!unc_summary.aliases.is_empty());
    }

    #[test]
    fn claim_cancellation_preserves_identity_and_leaves_unclaimed() {
        let _guard = vault_test_lock();
        let store_path = unique_test_store_path("claim_cancel");
        let _ = fleet_vault_init(store_path).unwrap();

        let job_id = crate::api::allocate_job_id();
        let _ = crate::api::cancel_upload(job_id);

        let res = fleet_claim_device_sec2(
            "ble:AA:BB:CC:DD:EE:02".to_owned(),
            Some("Kitchen Fridge".to_owned()),
            Some("3.0.2".to_owned()),
            "ble".to_owned(),
            None,
            Some(job_id),
            10_000,
        )
        .unwrap();
        crate::api::release_job_id(job_id);

        assert_eq!(res.outcome, "cancelled");
        assert_eq!(res.claim_state, "unclaimed");
        assert_eq!(res.hardware_key, "aa:bb:cc:dd:ee:02");
        let summary = res.summary.expect("summary preserved on cancel");
        assert_eq!(summary.display_name.as_deref(), Some("Kitchen Fridge"));
        assert!(summary.key_slots.is_empty());
        assert_eq!(summary.aliases.len(), 1);
    }

    #[test]
    fn locked_device_rejects_claim_and_remains_identifiable() {
        let _guard = vault_test_lock();
        let store_path = unique_test_store_path("claim_locked");
        let _ = fleet_vault_init(store_path).unwrap();

        let locked = fleet_mark_device_locked(
            "lan:AA:BB:CC:DD:EE:03".to_owned(),
            Some("Entryway Key Tag".to_owned()),
            Some("3.0.1".to_owned()),
            "lan".to_owned(),
            20_000,
        )
        .unwrap();
        assert_eq!(locked.outcome, "locked");
        assert_eq!(locked.claim_state, "locked");

        // Reconnect over BLE alias -> still identifies the same locked device and rejects claim.
        let rejected = fleet_claim_device_sec2(
            "ble:aa:bb:cc:dd:ee:03".to_owned(),
            None,
            None,
            "ble".to_owned(),
            None,
            None,
            21_000,
        )
        .unwrap();
        assert_eq!(rejected.outcome, "rejected");
        assert_eq!(rejected.claim_state, "locked");
        assert_eq!(rejected.hardware_key, "aa:bb:cc:dd:ee:03");
        let summary = rejected.summary.expect("summary preserved on reject");
        assert_eq!(summary.display_name.as_deref(), Some("Entryway Key Tag"));
        assert!(summary.aliases.len() >= 2);
    }

    #[test]
    fn telemetry_history_bounds_ring_buffer_and_canonicalizes_routes() {
        let key_ble = "ble:11:22:33:44:55:66".to_owned();
        let key_lan = "lan:11:22:33:44:55:66".to_owned();

        for i in 0..(MAX_TELEMETRY_SAMPLES_PER_DEVICE + 10) {
            let route = if i % 2 == 0 { "ble" } else { "lan" };
            let key = if i % 2 == 0 { &key_ble } else { &key_lan };
            let _ = fleet_record_telemetry(
                key.clone(),
                1_000 + (i as u64) * 60_000,
                Some(3900 + (i as u16 % 200)),
                1, // LiIon
                Some(22 + (i as i8 % 5)),
                Some(-62),
                route.to_owned(),
            );
        }

        let snap = fleet_telemetry_snapshot(key_lan);
        assert_eq!(snap.hardware_key, "11:22:33:44:55:66");
        assert_eq!(snap.sample_count as usize, MAX_TELEMETRY_SAMPLES_PER_DEVICE);
        assert_eq!(snap.samples.len(), MAX_TELEMETRY_SAMPLES_PER_DEVICE);
        assert!(snap.latest_battery_percent.is_some());
        assert_eq!(
            snap.samples.first().unwrap().timestamp_ms,
            1_000 + 10 * 60_000
        );
    }

    #[test]
    fn import_export_device_key_hex_roundtrips_and_keeps_summary_redacted() {
        let _guard = vault_test_lock();
        let store_path = unique_test_store_path("import_export_hex");
        let _ = fleet_vault_init(store_path).unwrap();

        let raw_hex = "0123456789abcdef0011223344556677";
        let formatted_hex = " 0x01:23:45:67:89:AB:CD:EF 0011223344556677 ";

        // Import formatted hex (with 0x prefix, colons, uppercase, whitespace).
        let summary = fleet_import_device_key_hex(
            "ble:AA:BB:CC:DD:EE:99".to_owned(),
            0,
            formatted_hex.to_owned(),
            Some("HA Imported Tag".to_owned()),
        )
        .unwrap();
        assert_eq!(summary.hardware_key, "aa:bb:cc:dd:ee:99");
        assert_eq!(summary.display_name.as_deref(), Some("HA Imported Tag"));
        assert_eq!(summary.claim_state, "claimed");
        assert_eq!(summary.auth_protocol, "sec2_ecdh");
        assert_eq!(summary.key_slots.len(), 1);
        assert_eq!(summary.key_slots[0].slot, 0);
        assert_eq!(summary.key_slots[0].kind, "sec2_master");

        // Debug representation of redacted summary & JSON export must never contain secret key hex.
        let debug_str = format!("{summary:?}").to_ascii_lowercase();
        assert!(!debug_str.contains(raw_hex));
        assert!(!debug_str.contains("0123456789abcdef"));
        let redacted_json = fleet_export_redacted_vault_json()
            .unwrap()
            .to_ascii_lowercase();
        assert!(!redacted_json.contains(raw_hex));
        assert!(!redacted_json.contains("0123456789abcdef"));

        // Explicit export returns exact lowercase 32-char hex string.
        let exported = fleet_export_device_key_hex("aa:bb:cc:dd:ee:99".to_owned(), 0).unwrap();
        assert_eq!(exported, raw_hex);

        // Plain 32-char lowercase hex without colons also imports cleanly into slot 2 (recovery).
        let backup_hex = "fedcba9876543210ffeeddccbbaa9988";
        let backup_summary = fleet_import_device_key_hex(
            "aa:bb:cc:dd:ee:99".to_owned(),
            2,
            backup_hex.to_owned(),
            None,
        )
        .unwrap();
        assert_eq!(
            backup_summary.display_name.as_deref(),
            Some("HA Imported Tag")
        );
        assert_eq!(backup_summary.key_slots.len(), 2);
        let exported_backup =
            fleet_export_device_key_hex("lan:AA:BB:CC:DD:EE:99".to_owned(), 2).unwrap();
        assert_eq!(exported_backup, backup_hex);
    }

    #[test]
    fn import_export_device_key_hex_rejects_invalid_inputs() {
        let _guard = vault_test_lock();
        let store_path = unique_test_store_path("import_export_invalid");
        let _ = fleet_vault_init(store_path).unwrap();

        // Empty hardware ID.
        assert!(fleet_import_device_key_hex(
            "   ".to_owned(),
            0,
            "0123456789abcdef0011223344556677".to_owned(),
            None,
        )
        .is_err());
        assert!(fleet_export_device_key_hex("".to_owned(), 0).is_err());

        // Too short.
        let short_err = fleet_import_device_key_hex(
            "aa:bb:cc:dd:ee:88".to_owned(),
            0,
            "0123456789abcdef".to_owned(),
            None,
        )
        .unwrap_err();
        assert!(short_err.contains("32 hex characters"));

        // Too long.
        let long_err = fleet_import_device_key_hex(
            "aa:bb:cc:dd:ee:88".to_owned(),
            0,
            "0123456789abcdef001122334455667700".to_owned(),
            None,
        )
        .unwrap_err();
        assert!(long_err.contains("32 hex characters"));

        // Non-hex characters.
        let bad_hex = fleet_import_device_key_hex(
            "aa:bb:cc:dd:ee:88".to_owned(),
            0,
            "0123456789abcdef00112233445566zz".to_owned(),
            None,
        )
        .unwrap_err();
        assert!(bad_hex.contains("Invalid hex character"));

        // Missing slot export.
        let missing = fleet_export_device_key_hex("aa:bb:cc:dd:ee:88".to_owned(), 0).unwrap_err();
        assert!(missing.contains("No key stored"));
    }
}
