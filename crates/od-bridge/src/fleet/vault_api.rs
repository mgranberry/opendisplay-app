//! Vault initialization, redacted summaries, and explicit Home Assistant /
//! boot-QR key import/export (`OD-50` / `OD-33`).

#[cfg(not(target_arch = "wasm32"))]
use od_host::vault::{AuthProtocol, ClaimState, DeviceRecord, KeyKind, KeyMaterial, KeySlot};
#[cfg(not(target_arch = "wasm32"))]
use od_proto::crypto::CRYPTO_KEY_LEN;

use super::{canonical_hardware_key, FleetVaultDeviceSummary, FleetVaultSummary};
#[cfg(not(target_arch = "wasm32"))]
use super::{read_device_summary_from, read_vault_summary_from, require_bridge_vault};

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

/// Validates a user-supplied device key input (32-char hex, 16-byte base64,
/// or `opendisplay.org/l/?...` boot QR URL) without mutating the vault.
/// Returns `None` when valid, or `Some(error_message)` when invalid.
pub fn fleet_validate_key_input(raw: String) -> Option<String> {
    parse_device_key_input(&raw).err()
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

/// Imports a user-supplied 32-char hex, base64, or `opendisplay.org/l/?...`
/// device key into the AEAD-protected `OD-33` SQLite vault, marks the device
/// claimed/keyed, and returns the strictly redacted [`FleetVaultDeviceSummary`].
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
