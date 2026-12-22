//! Integration tests for `od-bridge` SQLite vault integration, persistent
//! capability/config cache, reboot invalidation, and secret redaction (`OD-33`).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use od_bridge::cache::{active_bridge_vault, init_tag_cache_from_store_path};
use od_host::coordinator::types::{CachedDriveCaps, CachedTagSnapshot};
use od_host::vault::{
    AuthProtocol, CachedDeviceConfig, ClaimState, DeviceVault, KeyKind, KeyMaterial, KeySlot,
};

fn unique_temp_dir(prefix: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("od33-bridge-{prefix}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn bridge_store_init_opens_sqlite_vault_persists_config_cache_and_redacts_secrets() {
    let dir = unique_temp_dir("vault-cache");
    let store_path = dir.join("mirror_state_v1.json");
    let vault_path = dir.join("device_vault.sqlite3");

    // Pre-populate the SQLite vault on disk (simulating a prior session).
    let hw = "aa:bb:cc:dd:ee:01";
    let secret = KeyMaterial::from_bytes([0x5C; 16]);
    {
        let mut vault = DeviceVault::open(&vault_path).expect("open vault");
        vault
            .record_claim(
                hw,
                AuthProtocol::Sec2Ecdh,
                KeySlot::PRIMARY,
                KeyKind::Sec2Master,
                &secret,
                Some(60_000),
                1_000,
            )
            .unwrap();
        vault
            .save_config_cache(&CachedDeviceConfig {
                hardware_key: hw.into(),
                snapshot: CachedTagSnapshot {
                    display_name: Some("Studio Tag".into()),
                    panel_width: 400,
                    panel_height: 300,
                    supports_pipe: true,
                    supports_compression: true,
                    supports_partial: true,
                    is_1bpp: true,
                    drive_caps: Some(CachedDriveCaps {
                        supports_fast_mono: true,
                        supports_colour16: false,
                        supports_rectangle: true,
                        supports_hold_code: false,
                        supports_partial_update: true,
                        is_1bpp: true,
                        color_scheme: 0,
                        width: 400,
                        height: 300,
                        partial_requires_full_frame: false,
                    }),
                    drive_modes: Vec::new(),
                    calibrations: Vec::new(),
                    gray4_code_map: None,
                    config_metadata: None,
                },
                raw_config: None,
                config_revision: 3,
                validated_at_ms: 1_001,
                needs_reboot_after_write: false,
            })
            .unwrap();
    }

    // Initializing bridge cache from store_path opens the sibling SQLite vault.
    init_tag_cache_from_store_path(store_path.to_str().unwrap());
    let shared_vault = active_bridge_vault().expect("bridge vault initialized");

    // Verify Flutter-facing summary is restored and completely redacts key material.
    let summary = shared_vault
        .with_vault(|v| v.device_summary(hw).unwrap())
        .expect("summary present");
    assert_eq!(summary.device.claim_state, ClaimState::Claimed);
    assert_eq!(summary.device.auth_protocol, AuthProtocol::Sec2Ecdh);
    assert!(summary.has_cached_config);
    assert_eq!(summary.config_revision, Some(3));
    assert_eq!(summary.key_slots.len(), 1);
    assert_eq!(summary.key_slots[0].kind, KeyKind::Sec2Master);

    let summary_json = serde_json::to_string(&summary).unwrap();
    assert!(!summary_json.contains("5c5c5c"), "summary leaked key hex");
    assert!(
        !summary_json.contains("92,92,92"),
        "summary leaked key bytes"
    );

    // Verify reboot invalidation removes cached config from SQLite vault.
    let invalidated = shared_vault.with_vault(|v| v.invalidate_config_cache(hw).unwrap());
    assert!(invalidated);
    assert!(shared_vault
        .with_vault(|v| v.load_config_cache(hw).unwrap())
        .is_none());

    let _ = std::fs::remove_dir_all(&dir);
}
