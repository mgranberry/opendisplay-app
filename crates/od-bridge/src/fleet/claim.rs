//! Live FW 3.0 SEC2 claiming, fail-closed rotate/unclaim guards, and explicit
//! local-only credential removal (`OD-50`).

#[cfg(not(target_arch = "wasm32"))]
use od_host::sec2_client::{sec2_claim_async, Sec2ClaimError, Sec2FrameLink};
#[cfg(not(target_arch = "wasm32"))]
use od_host::vault::{
    AuthProtocol, ClaimState, DeviceAlias, DeviceRecord, KeyKind, KeyMaterial, KeySlot,
};

use super::{canonical_hardware_key, FleetClaimActionResult};
#[cfg(not(target_arch = "wasm32"))]
use super::{read_device_summary_from, require_bridge_vault};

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

/// Fail-closed transport-less unclaim guard (`OD-50`).
///
/// Unclaiming a physical tag requires an active authenticated BLE or LAN
/// transport connection; this function never silently mutates local SQLite
/// without talking to the device. To explicitly remove only the local vault
/// credentials without contacting the device, call [`fleet_forget_local_key`].
pub fn fleet_unclaim_device(
    device_key: String,
    _now_ms: u64,
) -> Result<FleetClaimActionResult, String> {
    let hw = canonical_hardware_key(&device_key);
    if hw.is_empty() {
        return Err("device_key must not be empty".to_owned());
    }
    Err(
        "Live unclaim requires an active authenticated BLE or LAN transport connection; \
         use fleet_forget_local_key to remove local vault credentials without contacting the device."
            .to_owned(),
    )
}

/// Fail-closed transport-less key rotation guard (`OD-50`).
///
/// Rotating a tag's SEC2 key requires an active authenticated BLE or LAN
/// transport connection; this function never silently mutates local SQLite
/// keys without first committing the new key on the physical device.
pub fn fleet_rotate_device_key(
    device_key: String,
    _slot: u8,
    _now_ms: u64,
) -> Result<FleetClaimActionResult, String> {
    let hw = canonical_hardware_key(&device_key);
    if hw.is_empty() {
        return Err("device_key must not be empty".to_owned());
    }
    Err(
        "Live key rotation requires an active authenticated BLE or LAN transport connection; \
         cannot silently mutate local vault keys without updating the device."
            .to_owned(),
    )
}

/// Explicitly removes locally stored vault keys for `device_key` and resets its
/// local `claim_state` to `unclaimed` **without contacting the physical device**.
///
/// Preserves the device's canonical `hardware_key`, `display_name`,
/// `firmware_version`, and route aliases so it remains identifiable on
/// reconnect.
pub fn fleet_forget_local_key(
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
            outcome: "local_key_forgotten".to_owned(),
            claim_state: ClaimState::Unclaimed.as_str().to_owned(),
            key_slot: None,
            key_generation: None,
            needs_reboot_after_write: false,
            message: "Local vault keys removed (device was not contacted); identity preserved."
                .to_owned(),
            summary,
        })
    }
}
