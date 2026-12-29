use super::*;
use od_host::lan::LoopbackLanServer;
use od_proto::direct::TransferCapabilities;

#[test]
fn lan_bridge_upload_over_loopback_tcp() {
    let caps = TransferCapabilities {
        supports_pipe: false,
        supports_compression: false,
        supports_partial: true,
        is_1bpp: true,
    };
    let srv = LoopbackLanServer::start(24, 8, 24, caps).unwrap();
    let endpoint = srv.endpoint();
    let (host, port_str) = endpoint.split_once(':').unwrap();
    let port: u16 = port_str.parse().unwrap();
    let cancel = Arc::new(AtomicBool::new(false));

    let tiny_png = vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xFF, 0xFF, 0x3F, 0x00, 0x05, 0xFE, 0x02, 0xFE, 0xDC, 0xCC, 0x59, 0xE7, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    let report = lan_run_upload_session(
        LanUploadRequest {
            job_id: 101,
            host: host.to_owned(),
            port,
            device_key: "lan:LOOPBACK".to_owned(),
            encoded_image: tiny_png,
            width: 24,
            height: 8,
            color_scheme_wire: 0,
            drive_mode: None,
            rotation_deg: 0,
            fit_mode: "cover".to_owned(),
            contrast: 1.0,
            exposure: 1.0,
            saturation: 1.0,
            tone_map_knee: 0.0,
            auto_contrast: false,
            gamma: None,
            shadow_boost: None,
            highlight_compress: None,
            vibrance: None,
            sharpen: None,
            matte_px: None,
            algorithm: "burkes".to_owned(),
            refresh_mode: "full".to_owned(),
        },
        cancel,
    )
    .unwrap();
    assert_eq!(report.outcome, "completed");
    assert_eq!(report.panel_width, 24);
    assert_eq!(report.panel_height, 8);
}

#[test]
fn wire_data_header_len_and_write_start_ops_match_protocol() {
    use od_proto::generated::wire_constants as wire;
    assert_eq!(
        crate::ble::wire_data_header_len(wire::CMD_PIPE_WRITE_DATA),
        3
    );
    assert_eq!(
        crate::ble::wire_data_header_len(wire::CMD_DIRECT_WRITE_DATA),
        2
    );
    assert!(crate::ble::is_write_start_op(wire::CMD_DIRECT_WRITE_START));
    assert!(crate::ble::is_write_start_op(wire::CMD_PARTIAL_WRITE_START));
    assert!(crate::ble::is_write_start_op(wire::CMD_PIPE_WRITE_START));
    assert!(crate::ble::is_write_start_op(wire::CMD_DRIVE_WRITE_START));
    assert!(!crate::ble::is_write_start_op(wire::CMD_PIPE_WRITE_DATA));
}

#[test]
fn plan_bridge_upload_routes_mono_partial_via_verified_baseline_and_invalidates_on_gray4() {
    use crate::prepare::plan_bridge_upload;
    use od_host::coordinator::types::DriveModeSummary;
    use od_host::update::{IndexedFrame, UpdateOutcome, UpdateRunId};
    use od_imaging::FrameLayout;

    let key = "test:PARTIAL_PLAN";
    let target = PhysicalTargetId::canonicalize(&RouteAlias::new(key));
    let mono_frame = IndexedFrame {
        width: 24,
        height: 8,
        scheme: ColorScheme::Mono1Bpp,
        layout: FrameLayout::default(),
        pixels: vec![0u8; 24 * 8],
    };
    let mut coord = Coordinator::new(
        BLE_TIMEOUT_BUDGET.coordinator_config(),
        MemoryStorage::default(),
    );
    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: RouteKind::Lan {
                    host: "127.0.0.1".to_owned(),
                    port: 2446,
                },
                route_caps: RouteCapabilities::default(),
                display_name: Some(key.to_owned()),
                hardware_key: Some(HardwareKey::Serial(key.to_owned())),
                target_hint: None,
                panel_hint: Some((24, 8)),
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    let mut snap = coord
        .snapshot()
        .devices
        .into_iter()
        .find(|d| d.device_id == dev)
        .unwrap();
    snap.transfer_capabilities = TransferCapabilities {
        supports_pipe: true,
        supports_compression: true,
        supports_partial: true,
        is_1bpp: true,
    };
    snap.drive_modes = vec![
        DriveModeSummary {
            mode_index: 0,
            name: "full".to_owned(),
            color_scheme: 0,
            passes: 1,
            requires_old_and_new_planes: false,
            supports_rectangle: false,
            rectangle_requires_full_frame: false,
            ..Default::default()
        },
        DriveModeSummary {
            mode_index: 1,
            name: "partial".to_owned(),
            color_scheme: 0,
            passes: 1,
            requires_old_and_new_planes: true,
            supports_rectangle: true,
            rectangle_requires_full_frame: false,
            ..Default::default()
        },
    ];

    // 1) Selecting 2-plane partial mode with no baseline falls back to Full + establish_baseline.
    device_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .invalidate_baseline(&target);
    let plan1 = plan_bridge_upload(&target, Some(&snap), UpdateKind::Full, &mono_frame, Some(1));
    assert!(matches!(
        plan1,
        BridgeUploadPlan::Single {
            kind: UpdateKind::Full,
            drive_mode: None,
            establish_baseline: true
        }
    ));

    // 2) Recording a completed Full upload with committed_etag seeds the baseline.
    let outcome = UpdateOutcome {
        run_id: UpdateRunId(1),
        confirmed_kind: UpdateKind::Full,
        affected_bounds: None,
        committed_etag: Some(42),
        unchanged: false,
        retransmissions: 0,
    };
    device_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .record_upload_outcome(&target, &mono_frame, &outcome);

    let plan2 = plan_bridge_upload(&target, Some(&snap), UpdateKind::Full, &mono_frame, Some(1));
    assert!(matches!(
        plan2,
        BridgeUploadPlan::PartialWithFallback {
            etag: 42,
            supports_partial: true,
            ..
        }
    ));

    // 3) Recording a Gray4 upload invalidates the 1bpp baseline.
    let gray4_frame = IndexedFrame {
        width: 24,
        height: 8,
        scheme: ColorScheme::Gray4Bpp2,
        layout: FrameLayout::default(),
        pixels: vec![0u8; 24 * 8],
    };
    device_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .record_upload_outcome(&target, &gray4_frame, &outcome);
    snap.drive_modes[1].requires_old_and_new_planes = true;
    let plan3 = plan_bridge_upload(&target, Some(&snap), UpdateKind::Full, &mono_frame, Some(1));
    assert!(matches!(
        plan3,
        BridgeUploadPlan::Single {
            kind: UpdateKind::Full,
            drive_mode: None,
            establish_baseline: true
        }
    ));

    // 4) Non-1bpp primary panel (e.g. Solum Newton 2.6" BWRY) with 1bpp mono partial drive mode:
    // keeps drive_mode on baseline establishment and PartialWithFallback instead of dropping to BWRY.
    let bwry_target =
        PhysicalTargetId::canonicalize(&RouteAlias::new("test-plan-bwry-mono-partial"));
    let mut bwry_snap = snap.clone();
    bwry_snap.transfer_capabilities = TransferCapabilities {
        supports_pipe: true,
        supports_compression: true,
        supports_partial: false,
        is_1bpp: false,
    };
    bwry_snap.drive_modes = vec![
        DriveModeSummary {
            mode_index: 0,
            name: "bwry".to_owned(),
            color_scheme: 3, // BWRY
            passes: 1,
            requires_old_and_new_planes: false,
            supports_rectangle: false,
            rectangle_requires_full_frame: false,
            ..Default::default()
        },
        DriveModeSummary {
            mode_index: 1,
            name: "mono_partial".to_owned(),
            color_scheme: 0, // Mono 1bpp
            passes: 1,
            requires_old_and_new_planes: true,
            supports_rectangle: false,
            rectangle_requires_full_frame: false,
            ..Default::default()
        },
    ];
    device_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .invalidate_baseline(&bwry_target);
    let bwry_p1 = plan_bridge_upload(
        &bwry_target,
        Some(&bwry_snap),
        UpdateKind::Partial,
        &mono_frame,
        Some(1),
    );
    assert!(matches!(
        bwry_p1,
        BridgeUploadPlan::Single {
            kind: UpdateKind::Full,
            drive_mode: Some(1),
            establish_baseline: true
        }
    ));
    device_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .record_upload_outcome(&bwry_target, &mono_frame, &outcome);
    let bwry_p2 = plan_bridge_upload(
        &bwry_target,
        Some(&bwry_snap),
        UpdateKind::Partial,
        &mono_frame,
        Some(1),
    );
    assert!(matches!(
        bwry_p2,
        BridgeUploadPlan::PartialWithFallback {
            etag: 42,
            drive_mode: Some(1),
            fallback_drive_mode: Some(1),
            supports_partial: true,
            ..
        }
    ));
    // Adding an explicit 1bpp full mode prefers it for fallback/baseline while keeping mode 1 for partial.
    bwry_snap.drive_modes.push(DriveModeSummary {
        mode_index: 2,
        name: "mono_full".to_owned(),
        color_scheme: 0,
        passes: 1,
        requires_old_and_new_planes: false,
        supports_rectangle: false,
        rectangle_requires_full_frame: false,
        ..Default::default()
    });
    let bwry_p3 = plan_bridge_upload(
        &bwry_target,
        Some(&bwry_snap),
        UpdateKind::Partial,
        &mono_frame,
        Some(1),
    );
    assert!(matches!(
        bwry_p3,
        BridgeUploadPlan::PartialWithFallback {
            etag: 42,
            drive_mode: Some(1),
            fallback_drive_mode: Some(2),
            supports_partial: true,
            ..
        }
    ));
}

#[test]
fn lan_fast_path_preserves_cached_known_config() {
    let caps = TransferCapabilities {
        supports_pipe: false,
        supports_compression: false,
        supports_partial: true,
        is_1bpp: true,
    };
    let srv = LoopbackLanServer::start(24, 8, 24, caps).unwrap();
    let endpoint = srv.endpoint();
    let (host, port_str) = endpoint.split_once(':').unwrap();
    let port: u16 = port_str.parse().unwrap();
    let key = "lan:FASTPATH".to_owned();
    let target = PhysicalTargetId::canonicalize(&RouteAlias::new(&key));
    {
        let mut cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
        cache.seed_config_for_test(
            &target,
            ProbedDisplayConfig {
                device_key: key.clone(),
                config_read_ok: true,
                panel_width: 24,
                panel_height: 8,
                color_scheme_wire: 0,
                has_calibration: false,
                drive_modes: Vec::new(),
                friendly_name: Some("Kitchen".to_owned()),
                model_name: None,
                manufacturer_name: None,
                device_location: None,
                active_width_mm: 0,
                active_height_mm: 0,
                screen_diagonal_tenths_inch: 0,
                display_count: 1,
                capacity_estimator_wire: None,
                power_mode_wire: None,
            },
        );
    }
    let tiny_png = vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xFF, 0xFF, 0x3F, 0x00, 0x05, 0xFE, 0x02, 0xFE, 0xDC, 0xCC, 0x59, 0xE7, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    let report = lan_run_upload_session(
        LanUploadRequest {
            job_id: 102,
            host: host.to_owned(),
            port,
            device_key: key.clone(),
            encoded_image: tiny_png,
            width: 24,
            height: 8,
            color_scheme_wire: 0,
            drive_mode: None,
            rotation_deg: 0,
            fit_mode: "cover".to_owned(),
            contrast: 1.0,
            exposure: 1.0,
            saturation: 1.0,
            tone_map_knee: 0.0,
            auto_contrast: false,
            gamma: None,
            shadow_boost: None,
            highlight_compress: None,
            vibrance: None,
            sharpen: None,
            matte_px: None,
            algorithm: "burkes".to_owned(),
            refresh_mode: "full".to_owned(),
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert_eq!(report.outcome, "completed");
    let cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
    let cached = cache.lookup_config(&target).unwrap();
    assert!(cached.config_read_ok);
    assert_eq!(cached.friendly_name.as_deref(), Some("Kitchen"));
}

#[test]
fn lan_probe_then_upload_reuses_session_over_loopback() {
    let caps = TransferCapabilities {
        supports_pipe: false,
        supports_compression: false,
        supports_partial: true,
        is_1bpp: true,
    };
    let srv = LoopbackLanServer::start(24, 8, 24, caps).unwrap();
    let endpoint = srv.endpoint();
    let (host, port_str) = endpoint.split_once(':').unwrap();
    let port: u16 = port_str.parse().unwrap();
    let tiny_png = vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xFF, 0xFF, 0x3F, 0x00, 0x05, 0xFE, 0x02, 0xFE, 0xDC, 0xCC, 0x59, 0xE7, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    let report = lan_run_upload_session(
        LanUploadRequest {
            job_id: 103,
            host: host.to_owned(),
            port,
            device_key: "lan:PROBE_REUSE".to_owned(),
            encoded_image: tiny_png,
            width: 0,
            height: 0,
            color_scheme_wire: 0xFF,
            drive_mode: None,
            rotation_deg: 0,
            fit_mode: "cover".to_owned(),
            contrast: 1.0,
            exposure: 1.0,
            saturation: 1.0,
            tone_map_knee: 0.0,
            auto_contrast: false,
            gamma: None,
            shadow_boost: None,
            highlight_compress: None,
            vibrance: None,
            sharpen: None,
            matte_px: None,
            algorithm: "burkes".to_owned(),
            refresh_mode: "full".to_owned(),
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert_eq!(report.outcome, "completed");
    assert!(report.config_read_ok);
    assert_eq!(report.panel_width, 24);
    assert_eq!(report.panel_height, 8);
}

#[test]
fn lan_upload_cancel_during_blackholed_connect_returns_promptly_and_stays_in_connecting() {
    let job_id = 104;
    let stages = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let stages_cb = Arc::clone(&stages);
    crate::progress::register_test_progress_sink(job_id, move |ev| {
        stages_cb.lock().unwrap().push(ev.stage);
    });

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_bg = Arc::clone(&cancel);
    let trigger = thread::spawn(move || {
        thread::sleep(Duration::from_millis(60));
        cancel_bg.store(true, Ordering::SeqCst);
    });

    let tiny_png = vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xFF, 0xFF, 0x3F, 0x00, 0x05, 0xFE, 0x02, 0xFE, 0xDC, 0xCC, 0x59, 0xE7, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    let started = Instant::now();
    let report = lan_run_upload_session(
        LanUploadRequest {
            job_id,
            host: "192.0.2.1".to_owned(),
            port: 2446,
            device_key: "lan:BLACKHOLE_CANCEL".to_owned(),
            encoded_image: tiny_png,
            width: 24,
            height: 8,
            color_scheme_wire: 0,
            drive_mode: None,
            rotation_deg: 0,
            fit_mode: "cover".to_owned(),
            contrast: 1.0,
            exposure: 1.0,
            saturation: 1.0,
            tone_map_knee: 0.0,
            auto_contrast: false,
            gamma: None,
            shadow_boost: None,
            highlight_compress: None,
            vibrance: None,
            sharpen: None,
            matte_px: None,
            algorithm: "burkes".to_owned(),
            refresh_mode: "full".to_owned(),
        },
        cancel,
    )
    .expect("cancelled LAN upload must return Ok(cancelled report), not Err");
    let elapsed = started.elapsed();
    trigger.join().expect("cancel trigger");

    assert_eq!(report.outcome, "cancelled");
    assert_eq!(report.error, None);
    assert!(
        elapsed < Duration::from_millis(600),
        "blackholed LAN connect cancel took too long: {elapsed:?}"
    );
    let seen = stages.lock().unwrap().clone();
    assert!(
        seen.iter().any(|s| s == "connecting"),
        "expected connecting stage, got {seen:?}"
    );
    assert!(
        !seen.iter().any(|s| s == "uploading"),
        "must not emit uploading before TCP Connected, got {seen:?}"
    );
    assert_eq!(seen.last().map(String::as_str), Some("cancelled"));
}

#[test]
fn od197_lan_progress_monotonic_no_regression_and_late_sink_replay() {
    let caps = TransferCapabilities {
        supports_pipe: false,
        supports_compression: false,
        supports_partial: true,
        is_1bpp: true,
    };
    let srv = LoopbackLanServer::start(24, 8, 24, caps).unwrap();
    let endpoint = srv.endpoint();
    let (host, port_str) = endpoint.split_once(':').unwrap();
    let port: u16 = port_str.parse().unwrap();

    let tiny_png = vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xFF, 0xFF, 0x3F, 0x00, 0x05, 0xFE, 0x02, 0xFE, 0xDC, 0xCC, 0x59, 0xE7, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    // 1) Fast-path LAN upload (width/height known): connecting (0.05) -> dithering (0.22)
    //    -> uploading (0.25..0.92) -> refreshing (0.92) -> completed (1.0), ZERO 0.22->0.12 drop,
    //    and ZERO reading_config stage.
    let job_fast = 901;
    let fast_evs = Arc::new(std::sync::Mutex::new(Vec::<
        crate::ble::TransferProgressEvent,
    >::new()));
    let cb_fast = Arc::clone(&fast_evs);
    crate::progress::register_test_progress_sink(job_fast, move |ev| {
        cb_fast.lock().unwrap().push(ev);
    });

    let report = lan_run_upload_session(
        LanUploadRequest {
            job_id: job_fast,
            host: host.to_owned(),
            port,
            device_key: "lan:OD197_FAST_MONOTONIC".to_owned(),
            encoded_image: tiny_png.clone(),
            width: 24,
            height: 8,
            color_scheme_wire: 0,
            drive_mode: None,
            rotation_deg: 0,
            fit_mode: "cover".to_owned(),
            contrast: 1.0,
            exposure: 1.0,
            saturation: 1.0,
            tone_map_knee: 0.0,
            auto_contrast: false,
            gamma: None,
            shadow_boost: None,
            highlight_compress: None,
            vibrance: None,
            sharpen: None,
            matte_px: None,
            algorithm: "burkes".to_owned(),
            refresh_mode: "full".to_owned(),
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert_eq!(report.outcome, "completed");

    let evs = fast_evs.lock().unwrap();
    assert_eq!(evs.first().map(|e| e.stage.as_str()), Some("connecting"));
    assert_eq!(evs.first().map(|e| e.fraction), Some(0.05));
    assert!(
        !evs.iter()
            .any(|e| e.stage == "reading_config" || e.stage == "probing"),
        "fast-path LAN upload must not emit reading_config/probing: {evs:?}"
    );
    assert_eq!(evs.last().map(|e| e.stage.as_str()), Some("completed"));
    for pair in evs.windows(2) {
        assert!(
            pair[1].fraction >= pair[0].fraction,
            "LAN progress regressed: {:?} -> {:?}",
            pair[0],
            pair[1]
        );
    }

    // 2) Late sink attach on job_fast immediately replays the buffered latest event.
    let late_evs = Arc::new(std::sync::Mutex::new(Vec::<
        crate::ble::TransferProgressEvent,
    >::new()));
    let cb_late = Arc::clone(&late_evs);
    crate::progress::register_test_progress_sink(job_fast, move |ev| {
        cb_late.lock().unwrap().push(ev);
    });
    let replayed = late_evs.lock().unwrap();
    assert_eq!(
        replayed.len(),
        1,
        "late job progress sink must replay latest event"
    );
    assert_eq!(replayed[0].stage, "completed");
    assert_eq!(replayed[0].fraction, 1.0);

    // 3) Uncached probe-then-upload LAN session (width=0, height=0) emits reading_config (0.18).
    let job_probe = 902;
    let probe_evs = Arc::new(std::sync::Mutex::new(Vec::<
        crate::ble::TransferProgressEvent,
    >::new()));
    let cb_probe = Arc::clone(&probe_evs);
    crate::progress::register_test_progress_sink(job_probe, move |ev| {
        cb_probe.lock().unwrap().push(ev);
    });
    let report_probe = lan_run_upload_session(
        LanUploadRequest {
            job_id: job_probe,
            host: host.to_owned(),
            port,
            device_key: "lan:OD197_PROBE_MONOTONIC".to_owned(),
            encoded_image: tiny_png,
            width: 0,
            height: 0,
            color_scheme_wire: 0,
            drive_mode: None,
            rotation_deg: 0,
            fit_mode: "cover".to_owned(),
            contrast: 1.0,
            exposure: 1.0,
            saturation: 1.0,
            tone_map_knee: 0.0,
            auto_contrast: false,
            gamma: None,
            shadow_boost: None,
            highlight_compress: None,
            vibrance: None,
            sharpen: None,
            matte_px: None,
            algorithm: "burkes".to_owned(),
            refresh_mode: "full".to_owned(),
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert_eq!(report_probe.outcome, "completed");
    let pevs = probe_evs.lock().unwrap();
    assert!(
        pevs.iter()
            .any(|e| e.stage == "reading_config" && (e.fraction - 0.18).abs() < 1e-6),
        "uncached LAN probe-upload must emit reading_config at 0.18, got {pevs:?}"
    );
    for pair in pevs.windows(2) {
        assert!(
            pair[1].fraction >= pair[0].fraction,
            "uncached LAN progress regressed: {:?} -> {:?}",
            pair[0],
            pair[1]
        );
    }
}

#[test]
fn od197_lan_cancelled_upload_preserves_cached_snapshot() {
    let key = "lan:OD197_CANCEL_PRESERVE_CACHE";
    let target = PhysicalTargetId::canonicalize(&RouteAlias::new(key));
    let caps = TransferCapabilities {
        supports_pipe: false,
        supports_compression: false,
        supports_partial: true,
        is_1bpp: true,
    };
    let srv = LoopbackLanServer::start(24, 8, 24, caps).unwrap();
    let endpoint = srv.endpoint();
    let (host, port_str) = endpoint.split_once(':').unwrap();
    let port: u16 = port_str.parse().unwrap();

    let probed = lan_probe_tag(
        910,
        host.to_owned(),
        port,
        key.to_owned(),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert!(probed.config_read_ok);
    assert!(device_cache()
        .lock()
        .unwrap()
        .lookup_snapshot(&target)
        .is_some());

    let tiny_png = vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xFF, 0xFF, 0x3F, 0x00, 0x05, 0xFE, 0x02, 0xFE, 0xDC, 0xCC, 0x59, 0xE7, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    // Pre-cancelled upload returns Ok(cancelled report) and keeps cached snapshot intact.
    let report = lan_run_upload_session(
        LanUploadRequest {
            job_id: 911,
            host: host.to_owned(),
            port,
            device_key: key.to_owned(),
            encoded_image: tiny_png,
            width: 24,
            height: 8,
            color_scheme_wire: 0,
            drive_mode: None,
            rotation_deg: 0,
            fit_mode: "cover".to_owned(),
            contrast: 1.0,
            exposure: 1.0,
            saturation: 1.0,
            tone_map_knee: 0.0,
            auto_contrast: false,
            gamma: None,
            shadow_boost: None,
            highlight_compress: None,
            vibrance: None,
            sharpen: None,
            matte_px: None,
            algorithm: "burkes".to_owned(),
            refresh_mode: "full".to_owned(),
        },
        Arc::new(AtomicBool::new(true)),
    )
    .expect("cancelled LAN upload must return Ok(cancelled report)");

    assert_eq!(report.outcome, "cancelled");
    assert_eq!(report.error, None);
    assert!(
        device_cache()
            .lock()
            .unwrap()
            .lookup_snapshot(&target)
            .is_some(),
        "cancelled LAN upload must NOT invalidate cached tag config"
    );
}

#[test]
fn od197_lan_release_job_id_clears_stale_progress_replay() {
    let job_id = 920;
    {
        let mut guard = JobProgressGuard::new(job_id, Instant::now(), 24, 8, 0);
        guard.emit("completed", 1.0, 24, 24, 24);
    }
    crate::api::release_job_id(job_id);
    let replayed = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let cb = Arc::clone(&replayed);
    crate::progress::register_test_progress_sink(job_id, move |ev| {
        cb.lock().unwrap().push(ev.stage);
    });
    assert!(
        replayed.lock().unwrap().is_empty(),
        "release_job_id must clear buffered replay state for reused job IDs"
    );
}
