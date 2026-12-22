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
use od_host::sec2_client::{sec2_claim_async, Sec2ClaimError, Sec2FrameLink};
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

/// Live SEC2 claiming over an active BLE or LAN [`Sec2FrameLink`].
///
/// - Always preserves device identity (`hardware_key` + route alias) even if
///   cancelled, rejected, or unreachable so the tag remains identifiable.
/// - Runs the real `od_host::sec2_client::sec2_claim_async` (`0x0054`/`0x0055`)
///   P-256 ECDH claim handshake and persists the **actual** device-committed
///   16-byte master key into the `OD-33` SQLite vault **only after** the device
///   commits and proves possession via `tag_d`.
#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn claim_device_sec2_over_link<L: Sec2FrameLink>(
    device_key: String,
    display_name: Option<String>,
    firmware_version: Option<String>,
    route_kind: String,
    session_ttl_ms: Option<u64>,
    job_id: Option<u64>,
    now_ms: u64,
    frag_max: usize,
    link: &mut L,
) -> Result<FleetClaimActionResult, String> {
    let hw = canonical_hardware_key(&device_key);
    if hw.is_empty() {
        return Err("device_key must not be empty".to_owned());
    }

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

    // 2. Check cancellation before touching the physical transport.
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

    // 3. Reject if device is already marked locked out in the vault.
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

    // 4. Execute live FW 3.0 SEC2 P-256 ECDH claim handshake (0x0054 / 0x0055).
    match sec2_claim_async(frag_max, link).await {
        Ok(mut claim_outcome) => {
            let key = KeyMaterial::from_bytes(claim_outcome.k_new);
            claim_outcome.k_new.fill(0);
            let effective_ttl_ms = session_ttl_ms.or_else(|| {
                (claim_outcome.session_timeout_s > 0)
                    .then_some(u64::from(claim_outcome.session_timeout_s) * 1_000)
            });
            let generation = vault.with_vault(|v| {
                v.record_claim(
                    &hw,
                    AuthProtocol::Sec2Ecdh,
                    KeySlot::PRIMARY,
                    KeyKind::Sec2Master,
                    &key,
                    effective_ttl_ms,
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
                message: format!(
                    "Claimed with FW 3.0 SEC2 (slot 0, gen #{generation}, code {:06}).",
                    claim_outcome.verification_code
                ),
                summary,
            })
        }
        Err(Sec2ClaimError::Locked) => {
            let _ = fleet_mark_device_locked(
                device_key,
                display_name,
                firmware_version,
                normalized_route,
                now_ms,
            );
            let summary = read_device_summary_from(&vault, &hw)?;
            Ok(FleetClaimActionResult {
                hardware_key: hw,
                outcome: "rejected".to_owned(),
                claim_state: ClaimState::Locked.as_str().to_owned(),
                key_slot: None,
                key_generation: None,
                needs_reboot_after_write: false,
                message: Sec2ClaimError::Locked.to_string(),
                summary,
            })
        }
        Err(
            err @ (Sec2ClaimError::AlreadyClaimed
            | Sec2ClaimError::NotInClaimMode
            | Sec2ClaimError::RateLimited
            | Sec2ClaimError::Busy
            | Sec2ClaimError::Rejected(_)),
        ) => {
            let summary = read_device_summary_from(&vault, &hw)?;
            Ok(FleetClaimActionResult {
                hardware_key: hw,
                outcome: "rejected".to_owned(),
                claim_state: existing_state.as_str().to_owned(),
                key_slot: None,
                key_generation: None,
                needs_reboot_after_write: false,
                message: err.to_string(),
                summary,
            })
        }
        Err(Sec2ClaimError::Transport(msg)) => {
            let summary = read_device_summary_from(&vault, &hw)?;
            if job_id.is_some_and(crate::api::is_job_cancelled) {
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
            Ok(FleetClaimActionResult {
                hardware_key: hw,
                outcome: "error".to_owned(),
                claim_state: existing_state.as_str().to_owned(),
                key_slot: None,
                key_generation: None,
                needs_reboot_after_write: false,
                message: msg,
                summary,
            })
        }
    }
}

/// Legacy transport-less SEC2 claim entrypoint — intentionally disabled.
///
/// Live SEC2 claiming MUST connect to the physical tag over BLE (`BleLink::claim_sec2`)
/// or LAN TCP (`lan_claim_device_sec2`) and run the real `0x0054`/`0x0055` ECDH
/// handshake. Never silently mints a local-only key.
#[allow(clippy::too_many_arguments)]
pub fn fleet_claim_device_sec2(
    device_key: String,
    _display_name: Option<String>,
    _firmware_version: Option<String>,
    _route_kind: String,
    _session_ttl_ms: Option<u64>,
    _job_id: Option<u64>,
    _now_ms: u64,
) -> Result<FleetClaimActionResult, String> {
    let hw = canonical_hardware_key(&device_key);
    if hw.is_empty() {
        return Err("device_key must not be empty".to_owned());
    }
    Err(
        "Live SEC2 claim requires an active BLE or LAN transport connection; cannot mint a local-only key."
            .to_owned(),
    )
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
fn decode_base64_flexible(input: &str) -> Result<Vec<u8>, String> {
    let mut vals = Vec::with_capacity(input.len());
    let mut saw_pad = false;
    for ch in input.chars() {
        if ch.is_ascii_whitespace() {
            continue;
        }
        if ch == '=' {
            saw_pad = true;
            continue;
        }
        if saw_pad {
            return Err("Invalid base64 padding in device key.".to_owned());
        }
        let v = match ch {
            'A'..='Z' => (ch as u8) - b'A',
            'a'..='z' => (ch as u8) - b'a' + 26,
            '0'..='9' => (ch as u8) - b'0' + 52,
            '+' | '-' => 62,
            '/' | '_' => 63,
            _ => return Err("Invalid base64 character in device key.".to_owned()),
        };
        vals.push(v);
    }
    if vals.len() % 4 == 1 {
        return Err("Invalid base64 length in device key.".to_owned());
    }
    let mut out = Vec::with_capacity((vals.len() * 3) / 4);
    let mut i = 0usize;
    while i + 4 <= vals.len() {
        let a = vals[i];
        let b = vals[i + 1];
        let c = vals[i + 2];
        let d = vals[i + 3];
        out.push((a << 2) | (b >> 4));
        out.push((b << 4) | (c >> 2));
        out.push((c << 6) | d);
        i += 4;
    }
    match vals.len() - i {
        0 => {}
        2 => {
            let a = vals[i];
            let b = vals[i + 1];
            if (b & 0x0F) != 0 {
                return Err("Invalid base64 trailing bits in device key.".to_owned());
            }
            out.push((a << 2) | (b >> 4));
        }
        3 => {
            let a = vals[i];
            let b = vals[i + 1];
            let c = vals[i + 2];
            if (c & 0x03) != 0 {
                return Err("Invalid base64 trailing bits in device key.".to_owned());
            }
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        }
        _ => unreachable!(),
    }
    vals.fill(0);
    Ok(out)
}

#[cfg(not(target_arch = "wasm32"))]
fn parse_device_key_hex_strict(raw: &str) -> Result<KeyMaterial, String> {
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

/// Parses a user-supplied device key from any supported format:
/// - 32-char hex (with optional `0x` prefix, colons, or whitespace),
/// - 16-byte standard or URL-safe base64 (with or without `=` padding), or
/// - an `opendisplay.org/l/?...` boot QR / claim URL (`SECURITY_V2.md` §7.8.1:
///   23-byte base64url payload with 16-byte key at bytes `5..21`, rejecting
///   all-zero unclaimed keys and `f=1` setup URLs).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn parse_device_key_input(raw: &str) -> Result<KeyMaterial, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(
            "Enter a 32-char hex key, 16-byte base64 key, or opendisplay.org/l/?... URL."
                .to_owned(),
        );
    }

    // 1. Check for opendisplay.org/l/?... QR/claim URL.
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("opendisplay.org/l/") {
        let Some(q_idx) = trimmed.find('?') else {
            return Err("Invalid opendisplay.org/l/ URL: missing '?' query payload.".to_owned());
        };
        let query_full = &trimmed[q_idx + 1..];
        let query = query_full.split('#').next().unwrap_or("").trim();
        if query.is_empty() {
            return Err("Invalid opendisplay.org/l/ URL: empty query payload.".to_owned());
        }
        // Reject format-1 setup/reset URLs (`?f=1&k=...&i=...`) which carry no encryption key.
        if query.split('&').any(|part| {
            part.eq_ignore_ascii_case("f=1") || part.to_ascii_lowercase().starts_with("f=")
        }) {
            return Err(
                "Setup URL (f=1) does not contain a device encryption key; use Scan & Claim instead."
                    .to_owned(),
            );
        }
        // Support optional `?key=<hex_or_b64>` query parameter if present.
        if let Some(key_val) = query.split('&').find_map(|part| {
            let (k, v) = part.split_once('=')?;
            k.eq_ignore_ascii_case("key").then_some(v.trim())
        }) {
            return parse_device_key_input(key_val);
        }
        // Standard 23-byte boot QR base64url payload (`tag_type(2) || id24(3) || key(16) || mfr(2)`),
        // or raw 16-byte base64url payload.
        let mut decoded = decode_base64_flexible(query).map_err(|_| {
            "Invalid opendisplay.org/l/ URL payload (expected base64url boot QR payload)."
                .to_owned()
        })?;
        let mut key_bytes = [0u8; CRYPTO_KEY_LEN];
        match decoded.len() {
            23 => key_bytes.copy_from_slice(&decoded[5..21]),
            CRYPTO_KEY_LEN => key_bytes.copy_from_slice(&decoded[..CRYPTO_KEY_LEN]),
            other => {
                decoded.fill(0);
                return Err(format!(
                    "Invalid opendisplay.org/l/ URL payload length: expected 23-byte boot QR (or 16-byte key), got {other} bytes."
                ));
            }
        }
        decoded.fill(0);
        if key_bytes.iter().all(|&b| b == 0) {
            return Err(
                "This opendisplay.org/l/ URL contains an all-zero key (unclaimed tag); use Scan & Claim instead."
                    .to_owned(),
            );
        }
        let mat = KeyMaterial::from_bytes(key_bytes);
        key_bytes.fill(0);
        return Ok(mat);
    }

    // 2. Explicit hex markers (`0x` or colons) -> parse strictly as hex.
    let explicit_hex =
        trimmed.starts_with("0x") || trimmed.starts_with("0X") || trimmed.contains(':');
    if explicit_hex {
        return parse_device_key_hex_strict(trimmed);
    }

    // 3. Try 32-char hex first (32 hex chars never collides with 22/24-char 16-byte base64).
    if let Ok(mat) = parse_device_key_hex_strict(trimmed) {
        return Ok(mat);
    }

    // 4. Try standard or URL-safe base64 decoding to 16 bytes (22 unpadded or 24 padded chars).
    let compact_len = trimmed.chars().filter(|c| !c.is_ascii_whitespace()).count();
    if matches!(compact_len, 22 | 24) {
        if let Ok(mut decoded) = decode_base64_flexible(trimmed) {
            if decoded.len() == CRYPTO_KEY_LEN {
                let mut key_bytes = [0u8; CRYPTO_KEY_LEN];
                key_bytes.copy_from_slice(&decoded);
                decoded.fill(0);
                let mat = KeyMaterial::from_bytes(key_bytes);
                key_bytes.fill(0);
                return Ok(mat);
            }
            decoded.fill(0);
        }
    }

    // 5. Fall back to strict hex error message for clear feedback on bad hex lengths/chars.
    parse_device_key_hex_strict(trimmed)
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
        let key = parse_device_key_input(&key_hex)?;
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

    #[cfg(not(target_arch = "wasm32"))]
    struct InMemorySec2ClaimLink {
        uid: [u8; 8],
        state: u32,
        claim_dev: od_crypto_rust::handshake::Sec2ClaimDevice,
        reasm: od_crypto_rust::handshake::Sec2Reassembler,
        k_new: [u8; CRYPTO_KEY_LEN],
        rx_queue: VecDeque<Vec<u8>>,
        frag_max: usize,
    }

    #[cfg(not(target_arch = "wasm32"))]
    impl InMemorySec2ClaimLink {
        fn new_unclaimed(uid: [u8; 8], k_new: [u8; CRYPTO_KEY_LEN], frag_max: usize) -> Self {
            let mut claim_dev = od_crypto_rust::handshake::Sec2ClaimDevice::new(uid, 0, 120);
            claim_dev.set_claim_mode(true);
            Self {
                uid,
                state: od_proto::generated::wire_constants::OD_SEC2_STATE_UNCLAIMED,
                claim_dev,
                reasm: od_crypto_rust::handshake::Sec2Reassembler::new(),
                k_new,
                rx_queue: VecDeque::new(),
                frag_max,
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    impl Sec2FrameLink for InMemorySec2ClaimLink {
        async fn send_frame(&mut self, frame: &[u8]) -> Result<(), String> {
            use od_crypto_rust::handshake::{encode_sec2_fragments, SEC2_MAX_BODY_LEN};
            use od_crypto_rust::sec2::ecdh::EphemeralKeyPair;
            use od_host::sec2_client::OsRandomSource;
            use od_proto::generated::wire_constants as wire;

            if frame == [0x00, wire::CMD_SEC_STATUS as u8] {
                let mut reply = vec![0u8; wire::OD_SEC2_STATUS_LEN as usize];
                reply[0] = wire::RESP_ACK as u8;
                reply[1] = wire::CMD_SEC_STATUS as u8;
                reply[2] = wire::OD_SEC2_VERSION as u8;
                reply[3] = self.state as u8;
                reply[4] = wire::OD_SEC2_SFLAG_CLAIM_MODE as u8;
                reply[7..15].copy_from_slice(&self.uid);
                self.rx_queue.push_back(reply);
                return Ok(());
            }
            let Some(msg) = self.reasm.push(frame).map_err(|e| format!("{e:?}"))? else {
                return Ok(());
            };
            let mut out_body = [0u8; SEC2_MAX_BODY_LEN];
            let sub_op = msg.sub_op;
            let len = match u32::from(sub_op) {
                wire::OD_SEC2_CLAIM_BEGIN => {
                    let mut rng = OsRandomSource;
                    let kp = EphemeralKeyPair::generate(&mut rng).unwrap();
                    let qd = kp.public_xy();
                    let nd = [0x5Au8; 16];
                    self.claim_dev
                        .handle_begin(
                            msg.body,
                            qd,
                            nd,
                            self.k_new,
                            |peer| kp.agree(peer),
                            &mut out_body,
                        )
                        .map_err(|e| format!("{e:?}"))?
                }
                wire::OD_SEC2_CLAIM_NONCE => {
                    let (n, _code) = self
                        .claim_dev
                        .handle_nonce::<()>(msg.body, &mut out_body)
                        .map_err(|e| format!("{e:?}"))?;
                    n
                }
                wire::OD_SEC2_CLAIM_CONFIRM => {
                    let (n, _outcome) = self
                        .claim_dev
                        .handle_confirm::<()>(msg.body, &mut out_body)
                        .map_err(|e| format!("{e:?}"))?;
                    self.state = wire::OD_SEC2_STATE_CLAIMED;
                    n
                }
                _ => return Err("unexpected sub_op".to_owned()),
            };
            let mut frags = Vec::new();
            encode_sec2_fragments(
                wire::CMD_SEC_CLAIM as u8,
                sub_op,
                &out_body[..len],
                self.frag_max,
                |f| {
                    frags.push(f.to_vec());
                    Ok::<(), ()>(())
                },
            )
            .unwrap();
            self.rx_queue.extend(frags);
            Ok(())
        }

        async fn recv_frame(&mut self) -> Result<Vec<u8>, String> {
            self.rx_queue
                .pop_front()
                .ok_or_else(|| "no reply frame queued".to_owned())
        }
    }

    #[test]
    fn transportless_fleet_claim_device_sec2_refuses_to_mint_fake_local_key() {
        let _guard = vault_test_lock();
        let store_path = unique_test_store_path("refuse_fake_local_key");
        let _ = fleet_vault_init(store_path).unwrap();

        let err = fleet_claim_device_sec2(
            "ble:AA:BB:CC:DD:EE:00".to_owned(),
            Some("Fake Tag".to_owned()),
            Some("3.0.4".to_owned()),
            "ble".to_owned(),
            None,
            None,
            1_000,
        )
        .unwrap_err();
        assert!(err.contains("active BLE or LAN transport"));
        assert!(fleet_device_vault_summary("aa:bb:cc:dd:ee:00".to_owned())
            .unwrap()
            .is_none());
    }

    #[test]
    fn claim_rotate_unclaim_preserves_identity_and_never_leaks_secret_bytes() {
        let _guard = vault_test_lock();
        let store_path = unique_test_store_path("claim_rotate_unclaim");
        let init = fleet_vault_init(store_path).unwrap();
        assert!(init.vault_initialized);

        let dev_key = "ble:AA:BB:CC:DD:EE:01".to_owned();
        let device_key_bytes = [
            0x10, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54,
            0x32, 0x10,
        ];
        let mut link = InMemorySec2ClaimLink::new_unclaimed([0x11; 8], device_key_bytes, 20);
        let claimed = futures::executor::block_on(claim_device_sec2_over_link(
            dev_key.clone(),
            Some("Living Room Desk".to_owned()),
            Some("3.0.4".to_owned()),
            "ble".to_owned(),
            Some(300_000),
            None,
            1_000,
            20,
            &mut link,
        ))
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

        // Persisted key MUST match the actual device-committed k_new, not a local random key.
        let exported_key = fleet_export_device_key_hex(dev_key.clone(), 0).unwrap();
        assert_eq!(exported_key, "1023456789abcdeffedcba9876543210");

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
        assert!(!exported.contains("1023456789abcdef"));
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

        let mut link = InMemorySec2ClaimLink::new_unclaimed([0x22; 8], [0xAA; 16], 20);
        let res = futures::executor::block_on(claim_device_sec2_over_link(
            "ble:AA:BB:CC:DD:EE:02".to_owned(),
            Some("Kitchen Fridge".to_owned()),
            Some("3.0.2".to_owned()),
            "ble".to_owned(),
            None,
            Some(job_id),
            10_000,
            20,
            &mut link,
        ))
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
        let mut link = InMemorySec2ClaimLink::new_unclaimed([0x33; 8], [0xBB; 16], 20);
        let rejected = futures::executor::block_on(claim_device_sec2_over_link(
            "ble:aa:bb:cc:dd:ee:03".to_owned(),
            None,
            None,
            "ble".to_owned(),
            None,
            None,
            21_000,
            20,
            &mut link,
        ))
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

    #[test]
    fn import_device_key_accepts_opendisplay_landing_url_and_base64_and_rejects_zero_key() {
        let _guard = vault_test_lock();
        let store_path = unique_test_store_path("import_url_b64");
        let _ = fleet_vault_init(store_path).unwrap();

        // 1. Real test vector: opendisplay.org/l/?<31-char-b64url> (23-byte boot QR, key at bytes 5..21).
        let summary = fleet_import_device_key_hex(
            "16:63:93:F6:8F:A5".to_owned(),
            0,
            "https://opendisplay.org/l/?AAD2j6UQI0VniavN7_7cuph2VDIQAAA".to_owned(),
            Some("OD-X4".to_owned()),
        )
        .unwrap();
        assert_eq!(summary.hardware_key, "16:63:93:f6:8f:a5");
        assert_eq!(summary.claim_state, "claimed");
        let exported = fleet_export_device_key_hex("16:63:93:F6:8F:A5".to_owned(), 0).unwrap();
        assert_eq!(exported, "1023456789abcdeffedcba9876543210");

        // 2. Standard base64 (padded, 24 chars -> 16 bytes) for 0123456789abcdef0011223344556677.
        let _ = fleet_import_device_key_hex(
            "aa:bb:cc:dd:ee:71".to_owned(),
            0,
            "ASNFZ4mrze8AESIzRFVmdw==".to_owned(),
            None,
        )
        .unwrap();
        assert_eq!(
            fleet_export_device_key_hex("aa:bb:cc:dd:ee:71".to_owned(), 0).unwrap(),
            "0123456789abcdef0011223344556677"
        );

        // 3. URL-safe unpadded base64 (22 chars -> 16 bytes) for 1023456789abcdeffedcba9876543210.
        let _ = fleet_import_device_key_hex(
            "aa:bb:cc:dd:ee:72".to_owned(),
            0,
            "ECNFZ4mrze_-3LqYdlQyEA".to_owned(),
            None,
        )
        .unwrap();
        assert_eq!(
            fleet_export_device_key_hex("aa:bb:cc:dd:ee:72".to_owned(), 0).unwrap(),
            "1023456789abcdeffedcba9876543210"
        );

        // 4. Unclaimed boot QR URL with all-zero key bytes must be rejected!
        let mut zero_url_buf = [0u8; 96];
        let zero_url = od_device::boot_screen::format_boot_qr_url(
            [0x16, 0x63, 0x93, 0xF6, 0x8F, 0xA5],
            0,
            0,
            None,
            &mut zero_url_buf,
        );
        let zero_err = fleet_import_device_key_hex(
            "aa:bb:cc:dd:ee:73".to_owned(),
            0,
            zero_url.to_owned(),
            None,
        )
        .unwrap_err();
        assert!(
            zero_err.contains("all-zero"),
            "expected all-zero key rejection, got: {zero_err}"
        );

        // 5. Setup URL (f=1) contains no encryption key and must be rejected.
        let setup_err = fleet_import_device_key_hex(
            "aa:bb:cc:dd:ee:74".to_owned(),
            0,
            "https://opendisplay.org/l/?f=1&k=1&i=1A2B3C&t=3&v=3.0.0".to_owned(),
            None,
        )
        .unwrap_err();
        assert!(
            setup_err.contains("Setup URL"),
            "expected Setup URL rejection, got: {setup_err}"
        );
    }
}
