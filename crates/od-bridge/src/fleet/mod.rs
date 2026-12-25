//! Protected fleet vault, FW 3.0 SEC2 claiming, and bounded telemetry history
//! facade for OpenDisplay Studio (`OD-50` backed by `OD-33` SQLite vault).
//!
//! ## Submodules
//! - [`vault_api`]: vault initialization, redacted summaries, and explicit
//!   Home Assistant / boot-QR key import/export.
//! - [`claim`]: live SEC2 claiming over active BLE/LAN transports, fail-closed
//!   rotate/unclaim guards, and explicit local-only credential removal.
//! - [`telemetry`]: bounded per-device telemetry ring buffer fed by BLE
//!   advertisements and LAN/Thread discovery & probe events, using probed
//!   battery chemistry (`OD-185`).
//!
//! ## Secret Isolation Contract
//! - Secret 16-byte keys are wrapped strictly inside Rust using
//!   [`od_host::vault::KeyMaterial`] (zeroized on drop) and `AeadKeyProtector`.
//! - Every ordinary DTO returned to Flutter (`FleetVaultSummary`,
//!   `FleetVaultDeviceSummary`, `FleetKeySlotInfo`, `FleetClaimActionResult`,
//!   `DeviceTelemetrySnapshot`) and all logs/`Debug` outputs contain **only
//!   redacted metadata** and **never** secret key bytes.

pub(crate) mod claim;
pub(crate) mod telemetry;
pub(crate) mod vault_api;

#[cfg(test)]
pub(crate) mod tests;

use crate::cache::{PhysicalTargetId, RouteAlias};

#[cfg(not(target_arch = "wasm32"))]
use od_host::vault::{AuthProtocol, ClaimState, DeviceVaultSummary, SharedDeviceVault};

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use claim::claim_device_sec2_over_link;
pub use claim::{
    fleet_claim_device_sec2, fleet_forget_local_key, fleet_mark_device_locked,
    fleet_rotate_device_key, fleet_unclaim_device,
};
pub(crate) use telemetry::record_telemetry_from_adv;
pub use telemetry::{
    fleet_record_telemetry, fleet_telemetry_snapshot, fleet_telemetry_snapshots,
    MAX_TELEMETRY_SAMPLES_PER_DEVICE,
};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use telemetry::{record_telemetry_from_lan_discovery, record_telemetry_from_lan_probe};
pub use vault_api::{
    fleet_device_vault_summary, fleet_export_device_key_hex, fleet_export_redacted_vault_json,
    fleet_import_device_key_hex, fleet_validate_key_input, fleet_vault_init, fleet_vault_summary,
};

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

pub(crate) fn canonical_hardware_key(device_key: &str) -> String {
    PhysicalTargetId::canonicalize(&RouteAlias::new(device_key))
        .as_str()
        .to_owned()
}

#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn is_fw3_sec2_version(fw: Option<&str>) -> bool {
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
pub(crate) fn map_vault_summary(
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
pub(crate) fn read_vault_summary_from(
    vault: &SharedDeviceVault,
) -> Result<FleetVaultSummary, String> {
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
pub(crate) fn read_device_summary_from(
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
pub(crate) fn require_bridge_vault() -> Result<SharedDeviceVault, String> {
    crate::cache::active_bridge_vault()
        .ok_or_else(|| "SQLite device vault is not initialized yet".to_owned())
}
