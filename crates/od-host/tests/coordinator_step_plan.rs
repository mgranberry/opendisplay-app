//! OD-168: Production coordinator traces for unified `step_plan`, single-use `FallbackPermit`,
//! absolute deadline conservation, partial baseline rejection, compression refusal fallback,
//! and post-END uncertain commit protection.

#[path = "support/coord_trace.rs"]
mod coord_trace;

use coord_trace::{CoordTraceHarness, RecordedEffect};
use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::{FakeAuthenticator, MemoryStorage};
use od_host::coordinator::types::{
    CallerId, CallerPermissions, CompoundStep, ConnectionGeneration, ConnectionHandle,
    CoordinatorConfig, CoordinatorEffect, CoordinatorEvent, DeviceId, DeviceSnapshot,
    FailureReason, JobSpec, ResultLookup, RouteCapabilities, RouteId, RouteKind, RouteSelection,
    StepResult, TerminalOutcome, TimeoutPhase, UploadImageSpec, UploadRefreshMode, WriteId,
};
use od_host::coordinator::{Coordinator, EffectBatch};
use od_proto::direct::{DirectSecurity, TransferCapabilities, TransferRoute};
use od_proto::drive_modes::{DriveModeCapabilities, PartialRect};
use od_proto::generated::wire_constants as wire;

fn make_ble_device(
    coord: &mut Coordinator<MemoryStorage>,
    mac: [u8; 6],
    caps: TransferCapabilities,
    drive_caps: DriveModeCapabilities,
) -> (DeviceId, RouteId) {
    let name = format!("Tag-{:02X}{:02X}", mac[0], mac[5]);
    let obs = DiscoveryObservation {
        route_kind: RouteKind::Ble {
            address: Some(mac),
            peripheral_id: format!(
                "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
                mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
            ),
        },
        route_caps: RouteCapabilities {
            max_payload: 244,
            supports_ordered_drain: false,
            supports_encryption: true,
            ..RouteCapabilities::default()
        },
        display_name: Some(name.clone()),
        hardware_key: Some(HardwareKey::MacAddress(mac)),
        target_hint: None,
        panel_hint: Some((8, 8)),
        payload: DiscoveryPayload::None,
    };
    let dev = coord
        .ingest_discovery_at(0, obs)
        .expect("ingest BLE discovery");
    let mut snap: DeviceSnapshot = coord
        .snapshot()
        .devices
        .into_iter()
        .find(|d| d.device_id == dev)
        .expect("ingested device snapshot");
    let route = snap.routes[0].route_id;
    snap.panel = Some((8, 8));
    snap.drive_capabilities = Some(drive_caps);
    snap.transfer_capabilities = caps;
    coord.seed_cached_snapshot(dev, &snap);
    (dev, route)
}

fn full_perms() -> CallerPermissions {
    CallerPermissions {
        allow_ble: true,
        allow_lan: true,
        allow_mutate: true,
        require_auth: false,
    }
}

fn mono_drive_caps(supports_partial: bool) -> DriveModeCapabilities {
    DriveModeCapabilities::from_parts(
        false,
        false,
        supports_partial,
        false,
        supports_partial,
        false,
        0,
        8,
        8,
        false,
    )
}

fn step_effects(batch: EffectBatch) -> Vec<CoordinatorEffect> {
    batch.into_vec()
}

fn find_connect_gen(effects: &[CoordinatorEffect]) -> ConnectionGeneration {
    effects
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Connect { generation, .. } => Some(*generation),
            _ => None,
        })
        .expect("expected Connect effect")
}

fn collect_transmits(effects: &[CoordinatorEffect]) -> Vec<(WriteId, Vec<u8>)> {
    effects
        .iter()
        .filter_map(|e| match e {
            CoordinatorEffect::Transmit {
                write_id, frame, ..
            } => Some((*write_id, frame.clone())),
            _ => None,
        })
        .collect()
}

fn drive_pipe_upload_spec(frame_bytes: Vec<u8>, prefer_compression: bool) -> UploadImageSpec {
    UploadImageSpec {
        frame_bytes,
        width: 80,
        height: 10,
        want_partial: false,
        partial_rect: None,
        new_etag: None,
        refresh_mode: UploadRefreshMode::Full,
        prefer_compression,
        require_auth: false,
        security: DirectSecurity::Plaintext,
        drive_mode: Some(0),
    }
}

/// 1. Normal `ReadConfig` vs `VerifyOrRecover` share one `step_plan` constructor while
///    preserving distinct deadlines (`upload_inactivity_timeout_ms` vs `recovery_timeout_ms`)
///    and distinct terminal result variants (`ConfigRead` vs `Verified`).
#[test]
fn od168_normal_and_verification_config_read_preserve_distinct_deadlines_and_results() {
    let cfg = CoordinatorConfig {
        upload_inactivity_timeout_ms: 400,
        recovery_timeout_ms: 1_250,
        ..Default::default()
    };
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let (dev, route) = make_ble_device(
        &mut coord,
        [0xAA, 0x01, 0x02, 0x03, 0x04, 0x01],
        TransferCapabilities {
            supports_compression: true,
            supports_pipe: true,
            supports_partial: true,
            is_1bpp: true,
        },
        mono_drive_caps(true),
    );
    let caller = CallerId::new("od168-read");

    let j_normal = coord
        .submit_job(
            100,
            caller.clone(),
            full_perms(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .expect("submit normal ReadConfig");
    let turn0 = coord.step_turn(100, None, &mut auth);
    let gen0 = find_connect_gen(&step_effects(turn0.effects));
    let handle = ConnectionHandle(1);

    let turn1 = coord.step_turn(
        100,
        Some(CoordinatorEvent::Connected {
            device_id: dev,
            route_id: route,
            handle,
            generation: gen0,
        }),
        &mut auth,
    );
    let txs_normal = collect_transmits(&step_effects(turn1.effects));
    assert_eq!(txs_normal.len(), 1);
    assert_eq!(txs_normal[0].1, vec![0x00, wire::CMD_CONFIG_READ as u8]);
    let normal_dl = coord.next_deadline().expect("normal read deadline");
    assert_eq!(
        normal_dl,
        100 + 400,
        "normal ReadConfig must use upload_inactivity_timeout_ms"
    );

    // Complete normal read with NoConfig (0x00, 0x40, 0x00, 0x00).
    let _ = coord.step_turn(
        110,
        Some(CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle,
            generation: gen0,
            write_id: txs_normal[0].0,
        }),
        &mut auth,
    );
    let _ = coord.step_turn(
        120,
        Some(CoordinatorEvent::Notification {
            device_id: dev,
            handle,
            generation: gen0,
            frame: vec![wire::RESP_NACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0],
        }),
        &mut auth,
    );
    assert!(matches!(
        coord.lookup_result(120, &caller, j_normal),
        ResultLookup::Completed(TerminalOutcome::Completed(ref res))
            if matches!(res.steps.as_slice(), [StepResult::ConfigRead { .. }])
    ));

    // Now run VerifyOrRecover on the same device and verify it uses recovery_timeout_ms
    // and emits StepResult::Verified { label } rather than StepResult::ConfigRead.
    let j_verify = coord
        .submit_job(
            200,
            caller.clone(),
            full_perms(),
            dev,
            RouteSelection::Automatic,
            JobSpec::Compound {
                steps: vec![CompoundStep::VerifyOrRecover {
                    label: "post-write".into(),
                }],
            },
        )
        .expect("submit VerifyOrRecover");
    let turn_v = coord.step_turn(200, None, &mut auth);
    let txs_verify = collect_transmits(&step_effects(turn_v.effects));
    assert_eq!(txs_verify.len(), 1);
    assert_eq!(txs_verify[0].1, vec![0x00, wire::CMD_CONFIG_READ as u8]);
    let verify_dl = coord.next_deadline().expect("verify read deadline");
    assert_eq!(
        verify_dl,
        200 + 1_250,
        "VerifyOrRecover must use recovery_timeout_ms"
    );

    let _ = coord.step_turn(
        210,
        Some(CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle,
            generation: gen0,
            write_id: txs_verify[0].0,
        }),
        &mut auth,
    );
    let _ = coord.step_turn(
        220,
        Some(CoordinatorEvent::Notification {
            device_id: dev,
            handle,
            generation: gen0,
            frame: vec![wire::RESP_NACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0],
        }),
        &mut auth,
    );
    assert!(matches!(
        coord.lookup_result(220, &caller, j_verify),
        ResultLookup::Completed(TerminalOutcome::Completed(ref res))
            if matches!(
                res.steps.as_slice(),
                [StepResult::Verified { label }] if label == "post-write"
            )
    ));
}

/// 2. Pipe negotiation rejection (`OD_ERR_DRIVE_UNSUPPORTED` on `0x0085`) consumes the
///    single-use `FallbackPermit`, routes through the same preparation path, produces
///    byte-identical Direct `0x0085` wire frames as a fresh Direct start, preserves the
///    original absolute inactivity deadline, and never allows a second fallback.
#[test]
fn od168_drive_pipe_fallback_matches_direct_wire_bytes_and_preserves_absolute_deadline() {
    let payload: Vec<u8> = (0..100u16)
        .map(|i| (i.wrapping_mul(37) & 0xFF) as u8)
        .collect();
    let cfg = CoordinatorConfig {
        upload_inactivity_timeout_ms: 1_000,
        refresh_timeout_ms: 5_000,
        write_timeout_ms: 2_000,
        ..Default::default()
    };

    // --- Run A: starts as DrivePipe, device rejects with OD_ERR_DRIVE_UNSUPPORTED at t=350 ---
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let (dev, route) = make_ble_device(
        &mut coord,
        [0xBB, 0x01, 0x02, 0x03, 0x04, 0x02],
        TransferCapabilities {
            supports_compression: false,
            supports_pipe: true,
            supports_partial: false,
            is_1bpp: true,
        },
        mono_drive_caps(false),
    );
    coord.set_drive_pipe_confirmed(dev, true);
    let caller = CallerId::new("od168-fb");

    let j_fb = coord
        .submit_job(
            100,
            caller.clone(),
            full_perms(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(drive_pipe_upload_spec(payload.clone(), false)),
        )
        .expect("submit drive upload");
    let gen0 = find_connect_gen(&step_effects(coord.step_turn(100, None, &mut auth).effects));
    let handle = ConnectionHandle(2);

    let turn_conn = coord.step_turn(
        100,
        Some(CoordinatorEvent::Connected {
            device_id: dev,
            route_id: route,
            handle,
            generation: gen0,
        }),
        &mut auth,
    );
    let pipe_start_txs = collect_transmits(&step_effects(turn_conn.effects));
    assert_eq!(pipe_start_txs.len(), 1);
    assert_eq!(
        &pipe_start_txs[0].1[..2],
        &[0x00, wire::CMD_DRIVE_WRITE_START as u8],
        "initial transmit must be pipelined 0x0085 START"
    );
    assert_ne!(
        pipe_start_txs[0].1[4] & (wire::DRIVE_WRITE_FLAG_PIPELINED as u8),
        0,
        "initial 0x0085 START must set DRIVE_WRITE_FLAG_PIPELINED"
    );
    let original_deadline = 100 + 1_000;
    assert_eq!(coord.next_deadline(), Some(original_deadline));

    let _ = coord.step_turn(
        120,
        Some(CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle,
            generation: gen0,
            write_id: pipe_start_txs[0].0,
        }),
        &mut auth,
    );

    // At t=350, device rejects pipelined 0x0085 with OD_ERR_DRIVE_UNSUPPORTED (0x05).
    let turn_fb = coord.step_turn(
        350,
        Some(CoordinatorEvent::Notification {
            device_id: dev,
            handle,
            generation: gen0,
            frame: vec![
                wire::RESP_NACK as u8,
                wire::CMD_DRIVE_WRITE_START as u8,
                wire::OD_ERR_DRIVE_UNSUPPORTED as u8,
            ],
        }),
        &mut auth,
    );
    let fb_start_txs = collect_transmits(&step_effects(turn_fb.effects));
    assert_eq!(
        fb_start_txs.len(),
        1,
        "fallback must immediately emit Direct 0x0085 START"
    );
    assert_eq!(
        fb_start_txs[0].1[4] & (wire::DRIVE_WRITE_FLAG_PIPELINED as u8),
        0,
        "fallback 0x0085 START must clear DRIVE_WRITE_FLAG_PIPELINED"
    );
    // CRITICAL INVARIANT: fallback must NOT reset the original absolute deadline (1100, not 1350).
    assert_eq!(
        coord.next_deadline(),
        Some(original_deadline),
        "fallback must preserve original absolute inactivity deadline (1100), not reset to 350 + 1000"
    );

    // Drive fallback Direct upload to completion and record its exact wire frames.
    let mut fallback_wire_frames = vec![fb_start_txs[0].1.clone()];
    let _ = coord.step_turn(
        360,
        Some(CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle,
            generation: gen0,
            write_id: fb_start_txs[0].0,
        }),
        &mut auth,
    );
    let turn_data = coord.step_turn(
        370,
        Some(CoordinatorEvent::Notification {
            device_id: dev,
            handle,
            generation: gen0,
            frame: vec![
                wire::RESP_ACK as u8,
                wire::CMD_DRIVE_WRITE_START as u8,
                0,
                1,
                22,
            ],
        }),
        &mut auth,
    );
    let data_txs = collect_transmits(&step_effects(turn_data.effects));
    assert_eq!(data_txs.len(), 1);
    fallback_wire_frames.push(data_txs[0].1.clone());

    let _ = coord.step_turn(
        380,
        Some(CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle,
            generation: gen0,
            write_id: data_txs[0].0,
        }),
        &mut auth,
    );
    let turn_end = coord.step_turn(
        390,
        Some(CoordinatorEvent::Notification {
            device_id: dev,
            handle,
            generation: gen0,
            frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_DATA as u8],
        }),
        &mut auth,
    );
    let end_txs = collect_transmits(&step_effects(turn_end.effects));
    assert_eq!(end_txs.len(), 1);
    fallback_wire_frames.push(end_txs[0].1.clone());

    let _ = coord.step_turn(
        400,
        Some(CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle,
            generation: gen0,
            write_id: end_txs[0].0,
        }),
        &mut auth,
    );
    let _ = coord.step_turn(
        410,
        Some(CoordinatorEvent::Notification {
            device_id: dev,
            handle,
            generation: gen0,
            frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8],
        }),
        &mut auth,
    );
    let _ = coord.step_turn(
        420,
        Some(CoordinatorEvent::Notification {
            device_id: dev,
            handle,
            generation: gen0,
            frame: vec![wire::RESP_ACK as u8, 0x73], // 0x0073 RefreshSuccess
        }),
        &mut auth,
    );
    assert!(matches!(
        coord.lookup_result(420, &caller, j_fb),
        ResultLookup::Completed(TerminalOutcome::Completed(ref res))
            if matches!(
                res.steps.as_slice(),
                [StepResult::ImageUploaded { route: TransferRoute::DirectUncompressed, .. }]
            )
    ));

    // --- Run B: second upload on the same device (now cached drive_pipe_unsupported=true)
    //     starts directly on Direct 0x0085 and must produce IDENTICAL wire frames! ---
    let j_direct = coord
        .submit_job(
            500,
            caller.clone(),
            full_perms(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(drive_pipe_upload_spec(payload, false)),
        )
        .expect("submit direct upload");
    let turn_d0 = coord.step_turn(500, None, &mut auth);
    let d_start_txs = collect_transmits(&step_effects(turn_d0.effects));
    assert_eq!(d_start_txs.len(), 1);
    let mut direct_wire_frames = vec![d_start_txs[0].1.clone()];

    let _ = coord.step_turn(
        510,
        Some(CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle,
            generation: gen0,
            write_id: d_start_txs[0].0,
        }),
        &mut auth,
    );
    let turn_d1 = coord.step_turn(
        520,
        Some(CoordinatorEvent::Notification {
            device_id: dev,
            handle,
            generation: gen0,
            frame: vec![
                wire::RESP_ACK as u8,
                wire::CMD_DRIVE_WRITE_START as u8,
                0,
                1,
                22,
            ],
        }),
        &mut auth,
    );
    let d_data_txs = collect_transmits(&step_effects(turn_d1.effects));
    assert_eq!(d_data_txs.len(), 1);
    direct_wire_frames.push(d_data_txs[0].1.clone());

    let _ = coord.step_turn(
        530,
        Some(CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle,
            generation: gen0,
            write_id: d_data_txs[0].0,
        }),
        &mut auth,
    );
    let turn_d2 = coord.step_turn(
        540,
        Some(CoordinatorEvent::Notification {
            device_id: dev,
            handle,
            generation: gen0,
            frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_DATA as u8],
        }),
        &mut auth,
    );
    let d_end_txs = collect_transmits(&step_effects(turn_d2.effects));
    assert_eq!(d_end_txs.len(), 1);
    direct_wire_frames.push(d_end_txs[0].1.clone());

    let _ = coord.step_turn(
        550,
        Some(CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle,
            generation: gen0,
            write_id: d_end_txs[0].0,
        }),
        &mut auth,
    );
    let _ = coord.step_turn(
        560,
        Some(CoordinatorEvent::Notification {
            device_id: dev,
            handle,
            generation: gen0,
            frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8],
        }),
        &mut auth,
    );
    let _ = coord.step_turn(
        570,
        Some(CoordinatorEvent::Notification {
            device_id: dev,
            handle,
            generation: gen0,
            frame: vec![wire::RESP_ACK as u8, 0x73], // 0x0073 RefreshSuccess
        }),
        &mut auth,
    );
    assert!(matches!(
        coord.lookup_result(570, &caller, j_direct),
        ResultLookup::Completed(TerminalOutcome::Completed(_))
    ));

    assert_eq!(
        fallback_wire_frames, direct_wire_frames,
        "Direct start and Pipe-to-Direct fallback must emit byte-identical wire frames"
    );
}

/// 3. Verify that if the device goes silent after fallback, timeout fires at the ORIGINAL
///    absolute inactivity deadline (`t0 + inactivity_timeout_ms`), proving fallback did not
///    extend the deadline.
#[test]
fn od168_fallback_expires_at_original_absolute_deadline() {
    let cfg = CoordinatorConfig {
        upload_inactivity_timeout_ms: 1_000,
        refresh_timeout_ms: 5_000,
        write_timeout_ms: 2_000,
        ..Default::default()
    };
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let (dev, route) = make_ble_device(
        &mut coord,
        [0xCC, 0x01, 0x02, 0x03, 0x04, 0x03],
        TransferCapabilities {
            supports_compression: false,
            supports_pipe: true,
            supports_partial: false,
            is_1bpp: true,
        },
        mono_drive_caps(false),
    );
    coord.set_drive_pipe_confirmed(dev, true);
    let caller = CallerId::new("od168-dl");

    let j = coord
        .submit_job(
            100,
            caller.clone(),
            full_perms(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(drive_pipe_upload_spec(vec![0x55; 8], false)),
        )
        .expect("submit");
    let gen0 = find_connect_gen(&step_effects(coord.step_turn(100, None, &mut auth).effects));
    let handle = ConnectionHandle(3);

    let turn1 = coord.step_turn(
        100,
        Some(CoordinatorEvent::Connected {
            device_id: dev,
            route_id: route,
            handle,
            generation: gen0,
        }),
        &mut auth,
    );
    let tx0 = collect_transmits(&step_effects(turn1.effects))[0].0;
    let _ = coord.step_turn(
        120,
        Some(CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle,
            generation: gen0,
            write_id: tx0,
        }),
        &mut auth,
    );
    // Reject pipelined 0x0085 at t=400.
    let turn_fb = coord.step_turn(
        400,
        Some(CoordinatorEvent::Notification {
            device_id: dev,
            handle,
            generation: gen0,
            frame: vec![
                wire::RESP_NACK as u8,
                wire::CMD_DRIVE_WRITE_START as u8,
                wire::OD_ERR_DRIVE_UNSUPPORTED as u8,
            ],
        }),
        &mut auth,
    );
    let fb_tx0 = collect_transmits(&step_effects(turn_fb.effects))[0].0;
    let _ = coord.step_turn(
        410,
        Some(CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle,
            generation: gen0,
            write_id: fb_tx0,
        }),
        &mut auth,
    );

    // Advance to the original absolute deadline (100 + 1000 = 1100). Must expire NOW!
    let turn_exp = coord.step_turn(1_100, None, &mut auth);
    assert!(
        step_effects(turn_exp.effects)
            .iter()
            .any(|e| matches!(e, CoordinatorEffect::Disconnect { .. })),
        "fallback upload must time out at original absolute deadline 1100"
    );
    let _ = coord.step_turn(
        1_100,
        Some(CoordinatorEvent::Disconnected {
            device_id: dev,
            handle,
            generation: gen0,
        }),
        &mut auth,
    );
    assert!(matches!(
        coord.lookup_result(1_100, &caller, j),
        ResultLookup::Completed(TerminalOutcome::TimedOut {
            phase: TimeoutPhase::UploadInactivity,
            outcome_uncertain: false,
            ..
        })
    ));
}

/// 4. Failed partial baseline check fails closed with `StaleEtag` before any transmit;
///    post-END disconnect/timeout never triggers fallback and reports `UnknownDeviceOutcome`.
#[test]
fn od168_stale_partial_baseline_rejects_and_post_end_disconnect_never_falls_back() {
    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let (dev, route) = make_ble_device(
        &mut coord,
        [0xDD, 0x01, 0x02, 0x03, 0x04, 0x04],
        TransferCapabilities {
            supports_compression: true,
            supports_pipe: false,
            supports_partial: true,
            is_1bpp: true,
        },
        mono_drive_caps(true),
    );
    let caller = CallerId::new("od168-safety");

    // 4a. Partial upload with no verified baseline -> rejected with StaleEtag, zero transmits.
    let j_stale = coord
        .submit_job(
            0,
            caller.clone(),
            full_perms(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(UploadImageSpec {
                frame_bytes: vec![0xFF; 16],
                width: 8,
                height: 8,
                want_partial: true,
                partial_rect: Some(PartialRect {
                    x: 0,
                    y: 0,
                    w: 8,
                    h: 8,
                }),
                new_etag: Some(0x1122_3344),
                refresh_mode: UploadRefreshMode::Partial,
                prefer_compression: false,
                require_auth: false,
                security: DirectSecurity::Plaintext,
                drive_mode: None,
            }),
        )
        .expect("submit stale partial");
    let gen0 = find_connect_gen(&step_effects(coord.step_turn(0, None, &mut auth).effects));
    let handle = ConnectionHandle(4);

    let turn_stale = coord.step_turn(
        10,
        Some(CoordinatorEvent::Connected {
            device_id: dev,
            route_id: route,
            handle,
            generation: gen0,
        }),
        &mut auth,
    );
    assert!(
        collect_transmits(&step_effects(turn_stale.effects)).is_empty(),
        "stale partial baseline must emit zero transmits"
    );
    let _ = coord.step_turn(
        20,
        Some(CoordinatorEvent::Disconnected {
            device_id: dev,
            handle,
            generation: gen0,
        }),
        &mut auth,
    );
    assert!(matches!(
        coord.lookup_result(20, &caller, j_stale),
        ResultLookup::Completed(TerminalOutcome::Failed {
            reason: FailureReason::StaleEtag,
            outcome_uncertain: false,
            ..
        })
    ));

    // 4b. Compressed Direct upload where device refuses compression -> downgrades to raw Direct,
    //     sends END, and then disconnects before RefreshSuccess -> UnknownDeviceOutcome with zero fallback.
    let j_uncertain = coord
        .submit_job(
            30,
            caller.clone(),
            full_perms(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(UploadImageSpec {
                frame_bytes: vec![0xAA; 8],
                width: 8,
                height: 8,
                want_partial: false,
                partial_rect: None,
                new_etag: Some(0x5566_7788),
                refresh_mode: UploadRefreshMode::Full,
                prefer_compression: true,
                require_auth: false,
                security: DirectSecurity::Plaintext,
                drive_mode: None,
            }),
        )
        .expect("submit compressed direct");
    let gen1 = find_connect_gen(&step_effects(coord.step_turn(30, None, &mut auth).effects));
    let handle1 = ConnectionHandle(5);
    let t_conn = coord.step_turn(
        40,
        Some(CoordinatorEvent::Connected {
            device_id: dev,
            route_id: route,
            handle: handle1,
            generation: gen1,
        }),
        &mut auth,
    );
    let start_tx = collect_transmits(&step_effects(t_conn.effects));
    assert_eq!(start_tx.len(), 1);
    let _ = coord.step_turn(
        45,
        Some(CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle: handle1,
            generation: gen1,
            write_id: start_tx[0].0,
        }),
        &mut auth,
    );
    // Device refuses compressed START with 0xFF -> internal compression-refusal downgrade to raw START.
    let t_raw = coord.step_turn(
        50,
        Some(CoordinatorEvent::Notification {
            device_id: dev,
            handle: handle1,
            generation: gen1,
            frame: vec![wire::RESP_NACK as u8, wire::CMD_DIRECT_WRITE_START as u8],
        }),
        &mut auth,
    );
    let raw_start_tx = collect_transmits(&step_effects(t_raw.effects));
    assert_eq!(
        raw_start_tx.len(),
        1,
        "compression refusal must downgrade to raw Direct START"
    );
    let _ = coord.step_turn(
        55,
        Some(CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle: handle1,
            generation: gen1,
            write_id: raw_start_tx[0].0,
        }),
        &mut auth,
    );
    let t_data = coord.step_turn(
        60,
        Some(CoordinatorEvent::Notification {
            device_id: dev,
            handle: handle1,
            generation: gen1,
            frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8],
        }),
        &mut auth,
    );
    let data_tx = collect_transmits(&step_effects(t_data.effects));
    assert_eq!(data_tx.len(), 1);
    assert_eq!(data_tx[0].1[1], wire::CMD_DIRECT_WRITE_DATA as u8);
    let _ = coord.step_turn(
        62,
        Some(CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle: handle1,
            generation: gen1,
            write_id: data_tx[0].0,
        }),
        &mut auth,
    );
    let t_end = coord.step_turn(
        64,
        Some(CoordinatorEvent::Notification {
            device_id: dev,
            handle: handle1,
            generation: gen1,
            frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_DATA as u8],
        }),
        &mut auth,
    );
    let end_tx = collect_transmits(&step_effects(t_end.effects));
    assert_eq!(end_tx.len(), 1);
    assert_eq!(end_tx[0].1[1], wire::CMD_DIRECT_WRITE_END as u8);
    let _ = coord.step_turn(
        65,
        Some(CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle: handle1,
            generation: gen1,
            write_id: end_tx[0].0,
        }),
        &mut auth,
    );
    // Disconnect after END was sent: must NOT retry/fallback, must report UnknownDeviceOutcome!
    let t_disc = coord.step_turn(
        70,
        Some(CoordinatorEvent::Disconnected {
            device_id: dev,
            handle: handle1,
            generation: gen1,
        }),
        &mut auth,
    );
    assert!(
        collect_transmits(&step_effects(t_disc.effects)).is_empty(),
        "post-END disconnect must never resend an uncertain commit"
    );
    assert!(matches!(
        coord.lookup_result(70, &caller, j_uncertain),
        ResultLookup::Completed(TerminalOutcome::UnknownDeviceOutcome { .. })
    ));
}

/// 6. Explicit fast refresh: even when `supports_pipe == true`, an uncompressed `Fast`
///    upload must NOT silently downgrade onto auto-END Pipe; it routes via Direct, emits
///    explicit `Fast` refresh byte (`0x01`) in `CMD_DIRECT_WRITE_END`, arms `refresh_timeout_ms`,
///    and completes cleanly on `0x0073`.
#[test]
fn od168_explicit_fast_refresh_preserves_wire_mode_and_refresh_deadline() {
    let cfg = CoordinatorConfig {
        upload_inactivity_timeout_ms: 800,
        refresh_timeout_ms: 3_500,
        write_timeout_ms: 2_000,
        ..Default::default()
    };
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let (dev, route) = make_ble_device(
        &mut coord,
        [0xF1, 0x01, 0x02, 0x03, 0x04, 0x06],
        TransferCapabilities {
            supports_compression: false,
            supports_pipe: true,
            supports_partial: false,
            is_1bpp: true,
        },
        DriveModeCapabilities::from_parts(true, false, false, false, false, false, 0, 8, 8, false),
    );
    let caller = CallerId::new("od168-fast");

    let j_fast = coord
        .submit_job(
            100,
            caller.clone(),
            full_perms(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(UploadImageSpec {
                frame_bytes: vec![0x3C; 8],
                width: 8,
                height: 8,
                want_partial: false,
                partial_rect: None,
                new_etag: None,
                refresh_mode: UploadRefreshMode::Fast,
                prefer_compression: false,
                require_auth: false,
                security: DirectSecurity::Plaintext,
                drive_mode: None,
            }),
        )
        .expect("submit explicit Fast upload");
    let gen0 = find_connect_gen(&step_effects(coord.step_turn(100, None, &mut auth).effects));
    let handle = ConnectionHandle(11);

    let t_conn = coord.step_turn(
        100,
        Some(CoordinatorEvent::Connected {
            device_id: dev,
            route_id: route,
            handle,
            generation: gen0,
        }),
        &mut auth,
    );
    let start_txs = collect_transmits(&step_effects(t_conn.effects));
    assert_eq!(start_txs.len(), 1);
    assert_eq!(
        start_txs[0].1[1],
        wire::CMD_DIRECT_WRITE_START as u8,
        "uncompressed explicit Fast refresh must route via Direct, not auto-END Pipe"
    );
    assert_eq!(coord.next_deadline(), Some(100 + 800));

    let _ = coord.step_turn(
        110,
        Some(CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle,
            generation: gen0,
            write_id: start_txs[0].0,
        }),
        &mut auth,
    );
    let t_data = coord.step_turn(
        120,
        Some(CoordinatorEvent::Notification {
            device_id: dev,
            handle,
            generation: gen0,
            frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8],
        }),
        &mut auth,
    );
    let data_txs = collect_transmits(&step_effects(t_data.effects));
    assert_eq!(data_txs.len(), 1);
    assert_eq!(data_txs[0].1[1], wire::CMD_DIRECT_WRITE_DATA as u8);

    let _ = coord.step_turn(
        130,
        Some(CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle,
            generation: gen0,
            write_id: data_txs[0].0,
        }),
        &mut auth,
    );
    let t_end = coord.step_turn(
        140,
        Some(CoordinatorEvent::Notification {
            device_id: dev,
            handle,
            generation: gen0,
            frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_DATA as u8],
        }),
        &mut auth,
    );
    let end_txs = collect_transmits(&step_effects(t_end.effects));
    assert_eq!(end_txs.len(), 1);
    assert_eq!(
        end_txs[0].1,
        vec![0x00, wire::CMD_DIRECT_WRITE_END as u8, 0x01],
        "Direct END must carry explicit Fast refresh mode byte 0x01"
    );
    let _ = coord.step_turn(
        150,
        Some(CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle,
            generation: gen0,
            write_id: end_txs[0].0,
        }),
        &mut auth,
    );
    let _ = coord.step_turn(
        160,
        Some(CoordinatorEvent::Notification {
            device_id: dev,
            handle,
            generation: gen0,
            frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8],
        }),
        &mut auth,
    );
    assert_eq!(
        coord.next_deadline(),
        Some(160 + 3_500),
        "entering Refreshing after END ACK must arm refresh_timeout_ms"
    );
    let _ = coord.step_turn(
        200,
        Some(CoordinatorEvent::Notification {
            device_id: dev,
            handle,
            generation: gen0,
            frame: vec![wire::RESP_ACK as u8, 0x73], // 0x0073 RefreshSuccess
        }),
        &mut auth,
    );
    assert!(matches!(
        coord.lookup_result(200, &caller, j_fast),
        ResultLookup::Completed(TerminalOutcome::Completed(ref res))
            if matches!(
                res.steps.as_slice(),
                [StepResult::ImageUploaded { route: TransferRoute::DirectUncompressed, .. }]
            )
    ));
}

/// 7. `PlannedReconnect` trace: routes through `step_plan::plan_reconnect_step`, emits
///    `Disconnect` on the pre-reboot link with `reboot_timeout_ms` deadline, keeps a newly
///    staged candidate route unverified (`verified == false`), connects and runs plaintext
///    `CMD_READ_IDENT` with `recovery_timeout_ms`, and emits `StepResult::Reconnected` once
///    target & panel match.
#[test]
fn od168_planned_reconnect_preserves_reboot_deadline_and_verifies_ident() {
    let cfg = CoordinatorConfig {
        reboot_timeout_ms: 4_000,
        recovery_timeout_ms: 900,
        ..Default::default()
    };
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let (dev, ble_route) = make_ble_device(
        &mut coord,
        [0xF2, 0x01, 0x02, 0x03, 0x04, 0x07],
        TransferCapabilities {
            supports_compression: false,
            supports_pipe: false,
            supports_partial: false,
            is_1bpp: true,
        },
        mono_drive_caps(false),
    );
    let caller = CallerId::new("od168-reconnect");
    let staged_lan = RouteKind::Lan {
        host: "192.168.88.77".into(),
        port: 2446,
    };

    let j = coord
        .submit_job(
            100,
            caller.clone(),
            full_perms(),
            dev,
            RouteSelection::Automatic,
            JobSpec::Compound {
                steps: vec![CompoundStep::PlannedReconnect {
                    new_route: Some(staged_lan.clone()),
                    verify_identity: true,
                }],
            },
        )
        .expect("submit PlannedReconnect");
    let gen0 = find_connect_gen(&step_effects(coord.step_turn(100, None, &mut auth).effects));
    let h0 = ConnectionHandle(12);

    // Connecting on pre-reboot BLE link triggers PlannedReconnect -> Disconnect + reboot_deadline.
    let t_disc = coord.step_turn(
        150,
        Some(CoordinatorEvent::Connected {
            device_id: dev,
            route_id: ble_route,
            handle: h0,
            generation: gen0,
        }),
        &mut auth,
    );
    assert!(
        step_effects(t_disc.effects).iter().any(|e| matches!(
            e,
            CoordinatorEffect::Disconnect {
                device_id,
                handle,
                generation
            } if *device_id == dev && *handle == h0 && *generation == gen0
        )),
        "PlannedReconnect must disconnect pre-reboot link"
    );
    assert_eq!(
        coord.next_deadline(),
        Some(150 + 4_000),
        "PlannedReconnect must arm reboot_timeout_ms deadline"
    );

    // Newly staged route must be present in snapshot with verified == false.
    let staged_route = coord
        .snapshot()
        .devices
        .into_iter()
        .find(|d| d.device_id == dev)
        .expect("device")
        .routes
        .into_iter()
        .find(|r| r.kind == staged_lan)
        .expect("staged LAN route");
    assert!(
        !staged_route.verified,
        "newly staged reconnect route must start unverified"
    );

    // Pre-reboot link disconnects -> coordinator connects to staged LAN route.
    let t_reconn = coord.step_turn(
        200,
        Some(CoordinatorEvent::Disconnected {
            device_id: dev,
            handle: h0,
            generation: gen0,
        }),
        &mut auth,
    );
    let gen1 = find_connect_gen(&step_effects(t_reconn.effects));
    let h1 = ConnectionHandle(13);

    // Connected on staged LAN route -> sends plaintext CMD_READ_IDENT with recovery_timeout_ms.
    let t_ident = coord.step_turn(
        250,
        Some(CoordinatorEvent::Connected {
            device_id: dev,
            route_id: staged_route.route_id,
            handle: h1,
            generation: gen1,
        }),
        &mut auth,
    );
    let ident_txs = collect_transmits(&step_effects(t_ident.effects));
    assert_eq!(ident_txs.len(), 1);
    assert_eq!(ident_txs[0].1, vec![0x00, wire::CMD_READ_IDENT as u8]);
    assert_eq!(
        coord.next_deadline(),
        Some(250 + 900),
        "post-reconnect READ_IDENT must arm recovery_timeout_ms"
    );

    let _ = coord.step_turn(
        260,
        Some(CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle: h1,
            generation: gen1,
            write_id: ident_txs[0].0,
        }),
        &mut auth,
    );
    // Reply matching panel=(8, 8) (0x0008 LE, 0x0008 LE), target=5 (Nrf52840).
    let _ = coord.step_turn(
        270,
        Some(CoordinatorEvent::Notification {
            device_id: dev,
            handle: h1,
            generation: gen1,
            frame: vec![
                wire::RESP_ACK as u8,
                wire::CMD_READ_IDENT as u8,
                9,
                5,
                1,
                0x27,
                0x00,
                8,
                0,
                8,
                0,
                0,
            ],
        }),
        &mut auth,
    );
    assert!(matches!(
        coord.lookup_result(270, &caller, j),
        ResultLookup::Completed(TerminalOutcome::Completed(ref res))
            if matches!(
                res.steps.as_slice(),
                [StepResult::Reconnected { route_id }] if *route_id == staged_route.route_id
            )
    ));
}

/// 5. Smoke-check CoordTraceHarness integration for trace ordering.
#[test]
fn od168_trace_harness_records_ordered_connect_and_transmit() {
    let mut h = CoordTraceHarness::new(CoordinatorConfig::default());
    let (dev, route) = h.register_ble_device([0xEE, 0x01, 0x02, 0x03, 0x04, 0x05], "Tag-Trace");
    let _ = h.submit_read_ident("od168", dev);
    let gen = h
        .effects_only()
        .iter()
        .find_map(|e| match e {
            RecordedEffect::Connect { generation, .. } => Some(*generation),
            _ => None,
        })
        .expect("Connect");
    h.handle_event(
        "connected",
        CoordinatorEvent::Connected {
            device_id: dev,
            route_id: route,
            handle: ConnectionHandle(9),
            generation: gen,
        },
    );
    let _ = h.poll_and_record();
    assert!(h
        .effects_only()
        .iter()
        .any(|e| matches!(e, RecordedEffect::Transmit { .. })));
}
