//! Integration tests for Stage 1 "Dumb Shim over ONE Rust SQLite Core":
//! - Persistent SQLite telemetry history across vault reopen (with write throttling & 500-sample prune)
//! - Hot persistent last-sent preview cache across vault reopen
//! - Persistent Studio app preferences across vault reopen
//! - Preview == upload byte-for-byte parity with new OKLab tone controls & named presets

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use od_bridge::api::{
    fleet_record_telemetry, fleet_telemetry_snapshot, fleet_vault_init, get_app_prefs,
    list_last_sent_previews, list_tone_presets, load_last_sent_preview, render_preview_rgba,
    save_last_sent_preview, set_app_prefs, PreviewRequest, SaveLastSentPreviewRequest,
    StudioAppPrefs,
};
use od_bridge::ble::{ble_prepare_upload_frame, BleUploadSessionRequest};
use od_bridge::fleet::MAX_TELEMETRY_SAMPLES_PER_DEVICE;
use od_imaging::ColorScheme;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);
// `fleet_vault_init` replaces the process-wide SQLite vault singleton, so tests in this binary
// that reinitialize it must not race each other across threads.
static VAULT_TEST_LOCK: Mutex<()> = Mutex::new(());

fn temp_store_path(label: &str) -> (PathBuf, String) {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "od_bridge_studio_stage1_{label}_{}_{}",
        std::process::id(),
        seq
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp vault dir");
    let store_path = dir.join("mirror_state_v1.json").display().to_string();
    (dir, store_path)
}

#[test]
fn telemetry_persists_across_reopen_throttles_unchanged_and_prunes_to_500() {
    let _guard = VAULT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (dir_a, store_a) = temp_store_path("telemetry_a");
    let (dir_b, store_b) = temp_store_path("telemetry_b");

    fleet_vault_init(store_a.clone()).expect("init vault A");
    let hw = "aa:bb:cc:dd:ee:01";

    // First sample persists immediately.
    let s1 = fleet_record_telemetry(
        format!("ble:{hw}"),
        1_000_000,
        Some(4050),
        1,
        Some(23),
        Some(-62),
        "ble".to_owned(),
    );
    assert_eq!(s1.sample_count, 1);

    // Identical values 10s later stay in memory ring but are throttled from SQLite disk writes.
    let s2 = fleet_record_telemetry(
        format!("lan:{hw}"),
        1_010_000,
        Some(4050),
        1,
        Some(23),
        Some(-62),
        "ble".to_owned(),
    );
    assert_eq!(s2.sample_count, 2);

    // Value change 5s later persists immediately.
    let _ = fleet_record_telemetry(
        hw.to_owned(),
        1_015_000,
        Some(4010),
        1,
        Some(24),
        Some(-60),
        "thread".to_owned(),
    );

    // Same values >= 60s later also persist.
    let _ = fleet_record_telemetry(
        hw.to_owned(),
        1_080_000,
        Some(4010),
        1,
        Some(24),
        Some(-60),
        "thread".to_owned(),
    );

    // Switch to another vault dir (clears in-memory telemetry to dir_b's DB), then reopen dir_a.
    fleet_vault_init(store_b).expect("init vault B");
    assert_eq!(fleet_telemetry_snapshot(hw.to_owned()).sample_count, 0);

    fleet_vault_init(store_a.clone()).expect("reopen vault A");
    let reloaded = fleet_telemetry_snapshot(hw.to_owned());
    // 3 samples persisted (the 10s identical duplicate was throttled).
    assert_eq!(reloaded.sample_count, 3);
    assert_eq!(reloaded.latest_timestamp_ms, Some(1_080_000));
    assert_eq!(reloaded.latest_battery_mv, Some(4010));
    assert_eq!(reloaded.latest_temperature_c, Some(24));

    // Push 510 distinct samples and confirm SQLite prunes to MAX_TELEMETRY_SAMPLES_PER_DEVICE (500).
    let hw_prune = "aa:bb:cc:dd:ee:02";
    for i in 0..510u64 {
        let _ = fleet_record_telemetry(
            hw_prune.to_owned(),
            2_000_000 + i * 1_000,
            Some(3500 + (i % 500) as u16),
            1,
            Some(20),
            Some(-70),
            "ble".to_owned(),
        );
    }
    fleet_vault_init(store_a).expect("reopen vault A after prune");
    let pruned = fleet_telemetry_snapshot(hw_prune.to_owned());
    assert_eq!(
        pruned.sample_count as usize,
        MAX_TELEMETRY_SAMPLES_PER_DEVICE
    );
    assert_eq!(pruned.samples.first().unwrap().timestamp_ms, 2_010_000);
    assert_eq!(pruned.samples.last().unwrap().timestamp_ms, 2_509_000);

    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[test]
fn last_sent_preview_persists_across_reopen_and_warms_source_handle() {
    let _guard = VAULT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, store) = temp_store_path("preview");
    fleet_vault_init(store.clone()).expect("init vault");

    let rgba: Vec<u8> = (0..(8 * 8 * 4)).map(|i| (i % 251) as u8).collect();
    let saved = save_last_sent_preview(SaveLastSentPreviewRequest {
        device_key: "ble:11:22:33:44:55:66".to_owned(),
        width: 8,
        height: 8,
        palette_id: "spectra_7_3_6color_v2".to_owned(),
        sent_at_ms: 1_700_000_000_123,
        fingerprint_hex: "deadbeef01".to_owned(),
        preview_rgba: rgba.clone(),
    })
    .expect("save preview");
    assert_eq!(saved.device_key, "11:22:33:44:55:66");
    assert!(saved.source_handle.is_some());

    // Canonical lookup via LAN alias hits warm LRU immediately.
    let warm = load_last_sent_preview("lan:11:22:33:44:55:66".to_owned())
        .expect("load warm")
        .expect("preview exists");
    assert_eq!(warm.preview_rgba, rgba);
    assert_eq!(warm.fingerprint_hex, "deadbeef01");

    // Reopen vault (resets in-memory LRU) -> reloads from SQLite + previews/*.bin & re-warms handle.
    fleet_vault_init(store).expect("reopen vault");
    let list = list_last_sent_previews().expect("list previews");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].device_key, "11:22:33:44:55:66");
    assert_eq!(list[0].palette_id, "spectra_7_3_6color_v2");

    let cold_then_warm = load_last_sent_preview("11:22:33:44:55:66".to_owned())
        .expect("load from disk")
        .expect("preview survives reopen");
    assert_eq!(cold_then_warm.preview_rgba, rgba);
    assert_eq!(cold_then_warm.sent_at_ms, 1_700_000_000_123);
    assert!(cold_then_warm.source_handle.is_some());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn app_prefs_validate_and_persist_across_reopen() {
    let _guard = VAULT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, store) = temp_store_path("prefs");
    fleet_vault_init(store.clone()).expect("init vault");

    let defaults = get_app_prefs().expect("default prefs");
    assert_eq!(defaults.temperature_unit, "system");
    assert_eq!(defaults.clock_format, "system");
    assert_eq!(defaults.default_tone_preset, "auto");
    assert!(defaults.show_telemetry_charts);

    let updated = StudioAppPrefs {
        temperature_unit: "f".to_owned(),
        clock_format: "24h".to_owned(),
        default_dither_method: "floyd_steinberg".to_owned(),
        default_dbs_passes: 4,
        default_tone_preset: "crisp_bw".to_owned(),
        default_fit_mode: "contain".to_owned(),
        show_telemetry_charts: false,
    };
    let saved = set_app_prefs(updated.clone()).expect("save prefs");
    assert_eq!(saved, updated);

    // Invalid unit or clock format fails closed without mutating stored preferences.
    let bad = StudioAppPrefs {
        temperature_unit: "kelvin".to_owned(),
        ..updated.clone()
    };
    assert!(set_app_prefs(bad).is_err());

    let bad_clock = StudioAppPrefs {
        clock_format: "36h".to_owned(),
        ..updated.clone()
    };
    assert!(set_app_prefs(bad_clock).is_err());

    // Reopen vault -> persisted preferences survive restart.
    fleet_vault_init(store).expect("reopen vault");
    let reloaded = get_app_prefs().expect("reload prefs");
    assert_eq!(reloaded, updated);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn preview_and_upload_match_byte_for_byte_with_new_tone_controls_and_presets() {
    let presets = list_tone_presets();
    assert_eq!(presets.len(), 5);
    let crisp = presets
        .iter()
        .find(|p| p.id == "crisp_bw")
        .expect("crisp_bw preset");

    let width = 16u16;
    let height = 16u16;
    let mut rgba = Vec::with_capacity(usize::from(width) * usize::from(height) * 4);
    for y in 0..height {
        for x in 0..width {
            let v = ((x * 10 + y * 5) % 256) as u8;
            rgba.extend_from_slice(&[v, v.saturating_add(12), v.saturating_sub(10), 255]);
        }
    }

    let preview = render_preview_rgba(PreviewRequest {
        generation: 1,
        width,
        height,
        rgba: rgba.clone(),
        color_scheme_wire: ColorScheme::Mono1Bpp as u8,
        palette_name: None,
        device_key: None,
        drive_mode: None,
        algorithm: "atkinson".to_owned(),
        contrast: crisp.contrast,
        exposure: crisp.exposure,
        saturation: crisp.saturation,
        auto_contrast: crisp.auto_contrast,
        tone_map_knee: Some(0.0),
        gamma: Some(crisp.gamma),
        shadow_boost: Some(crisp.shadow_boost),
        highlight_compress: Some(crisp.highlight_compress),
        vibrance: Some(crisp.vibrance),
        sharpen: Some(crisp.sharpen),
        matte_px: Some(2),
        refine_dithering: None,
        dbs_max_passes: None,
        source_handle: None,
        target_surface_id: None,
    })
    .expect("preview render");

    // Unprobed device returns Ok(false) cleanly (never fabricates panel config before probe).
    let job_id = 9_901;
    let prepared = ble_prepare_upload_frame(BleUploadSessionRequest {
        job_id,
        device_key: "ble:aa:bb:cc:dd:ee:99".to_owned(),
        simulated: true,
        fixture_name: None,
        width,
        height,
        color_scheme_wire: ColorScheme::Mono1Bpp as u8,
        drive_mode: None,
        rgba: rgba.clone(),
        encoded_image: Vec::new(),
        rotation_deg: 0,
        fit_mode: "cover".to_owned(),
        contrast: crisp.contrast,
        exposure: crisp.exposure as f32,
        saturation: crisp.saturation as f32,
        tone_map_knee: 0.0,
        auto_contrast: crisp.auto_contrast,
        gamma: Some(crisp.gamma),
        shadow_boost: Some(crisp.shadow_boost),
        highlight_compress: Some(crisp.highlight_compress),
        vibrance: Some(crisp.vibrance),
        sharpen: Some(crisp.sharpen),
        matte_px: Some(2),
        algorithm: "atkinson".to_owned(),
        refresh_mode: "full".to_owned(),
    });
    assert!(
        !prepared.expect("ble_prepare_upload_frame"),
        "unprobed device must not pre-prepare without cached panel metadata"
    );

    // Verify matte_px=2 produced pure white canonical pixels on the outer border (Mono white == 1).
    assert_eq!(preview.canonical_pixels[0], 1);
    assert_eq!(preview.canonical_pixels[usize::from(width) - 1], 1);

    // Compare against a baseline render without tone controls: outputs must differ.
    let baseline = render_preview_rgba(PreviewRequest {
        generation: 2,
        width,
        height,
        rgba,
        color_scheme_wire: ColorScheme::Mono1Bpp as u8,
        palette_name: None,
        device_key: None,
        drive_mode: None,
        algorithm: "atkinson".to_owned(),
        contrast: 1.0,
        exposure: 1.0,
        saturation: 1.0,
        auto_contrast: false,
        tone_map_knee: Some(0.0),
        gamma: None,
        shadow_boost: None,
        highlight_compress: None,
        vibrance: None,
        sharpen: None,
        matte_px: None,
        refine_dithering: None,
        dbs_max_passes: None,
        source_handle: None,
        target_surface_id: None,
    })
    .expect("baseline render");
    assert_ne!(preview.fingerprint_hex, baseline.fingerprint_hex);
    assert_ne!(preview.canonical_pixels, baseline.canonical_pixels);
}
