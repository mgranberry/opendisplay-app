#![forbid(unsafe_code)]

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Waker};

use od_host::coordinator::async_adapter::{
    LocalCoordinatorDriver, NativeCoordinatorDriver, NativeJobHandle, NativeProgressStream,
};
use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::{Clock, FakeAuthenticator, FakeClock, MemoryStorage, Storage};
use od_host::coordinator::types::{
    BrowserCapabilities, CallerId, CallerPermissions, CancelError, CompoundStep,
    ConnectionGeneration, ConnectionHandle, CoordinatorConfig, FailureReason, JobId, JobSpec,
    JobStage, RejectReason, ResultLookup, RouteCapabilities, RouteId, RouteKind, RouteSelection,
    StepResult, TerminalOutcome, TimeoutPhase, UploadImageSpec, UploadRefreshMode, WriteMode,
};
use od_host::coordinator::{Coordinator, CoordinatorEffect, CoordinatorEvent};
use od_proto::direct::{DirectSecurity, TransferCapabilities, TransferRoute};
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;
use od_proto::response::{ResponseDecoder, SessionPhase};

fn assert_send<T: Send>() {}

fn valid_flex_config_chunk() -> Vec<u8> {
    let mut flex_buf = [0u8; 128];
    let mut builder = od_proto::config::FlexBuilder::new(&mut flex_buf).unwrap();
    let mut d = od_proto::generated::tlv_schema::DisplayConfig::zeroed();
    d.set_instance_number(0);
    d.set_pixel_width(296);
    d.set_pixel_height(128);
    d.set_partial_update_support(1);
    d.set_transmission_modes(
        (wire::OD_TRANSMISSION_MODE_PIPE_WRITE | wire::OD_TRANSMISSION_MODE_STREAMING_DECOMPRESSION)
            as u8,
    );
    builder.push(&d).unwrap();
    let flex_bytes = builder.finish().unwrap();
    let mut chunk0 = vec![wire::RESP_ACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0];
    chunk0.extend_from_slice(&(flex_bytes.len() as u16).to_le_bytes());
    chunk0.extend_from_slice(flex_bytes);
    chunk0
}

fn find_connect(effects: &[CoordinatorEffect]) -> (RouteId, ConnectionGeneration) {
    effects
        .iter()
        .find_map(|e| match *e {
            CoordinatorEffect::Connect {
                route_id,
                generation,
                ..
            } => Some((route_id, generation)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("expected Connect effect, got {effects:?}"))
}

fn ble_route(id: &str) -> RouteKind {
    RouteKind::Ble {
        address: Some([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01]),
        peripheral_id: id.to_string(),
    }
}

fn lan_route(host: &str) -> RouteKind {
    RouteKind::Lan {
        host: host.to_string(),
        port: 9000,
    }
}

fn upload_spec(bytes: Vec<u8>, require_auth: bool) -> UploadImageSpec {
    UploadImageSpec {
        frame_bytes: bytes,
        width: 8,
        height: 8,
        want_partial: false,
        partial_rect: None,
        new_etag: None,
        refresh_mode: UploadRefreshMode::Full,
        prefer_compression: true,
        require_auth,
        security: DirectSecurity::Plaintext,
        drive_mode: None,
    }
}

fn pipe_start_ack_le(max_frame: u16) -> Vec<u8> {
    pipe_start_ack_le_flags(max_frame, 0)
}

fn pipe_start_ack_le_flags(max_frame: u16, resp_flags: u8) -> Vec<u8> {
    let mut f = vec![
        wire::RESP_ACK as u8,
        wire::CMD_PIPE_WRITE_START as u8,
        1, // version
        4, // max_window
        1, // max_ack_every
    ];
    f.extend_from_slice(&max_frame.to_le_bytes());
    f.push(resp_flags);
    assert!(
        ResponseDecoder::decode(
            wire::CommandOpcode(wire::CMD_PIPE_WRITE_START as u16),
            SessionPhase::Reply,
            &f
        )
        .is_ok(),
        "pipe_start_ack_le_flags produced invalid wire frame"
    );
    f
}

fn pipe_sack_le(highest: u8, mask: u32) -> Vec<u8> {
    let mut f = vec![
        wire::RESP_ACK as u8,
        wire::CMD_PIPE_WRITE_DATA as u8,
        highest,
    ];
    f.extend_from_slice(&mask.to_le_bytes());
    assert!(
        ResponseDecoder::decode(
            wire::CommandOpcode(wire::CMD_PIPE_WRITE_DATA as u16),
            SessionPhase::Reply,
            &f
        )
        .is_ok(),
        "pipe_sack_le produced invalid wire frame"
    );
    f
}

fn pipe_end_ack() -> Vec<u8> {
    let f = vec![wire::RESP_ACK as u8, wire::CMD_PIPE_WRITE_END as u8];
    assert!(
        ResponseDecoder::decode(
            wire::CommandOpcode(wire::CMD_PIPE_WRITE_END as u16),
            SessionPhase::PipeEnd,
            &f
        )
        .is_ok(),
        "pipe_end_ack produced invalid wire frame"
    );
    f
}

fn pipe_refresh_complete() -> Vec<u8> {
    let f = vec![
        wire::RESP_ACK as u8,
        wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
    ];
    assert!(
        ResponseDecoder::decode(
            wire::CommandOpcode(wire::CMD_PIPE_WRITE_END as u16),
            SessionPhase::Refresh,
            &f
        )
        .is_ok(),
        "pipe_refresh_complete produced invalid wire frame"
    );
    f
}

#[test]
fn ac1_identity_aliasing_reconciliation_conflicts_and_bounds() {
    let mut coord = Coordinator::new(
        CoordinatorConfig {
            max_queued_jobs_per_device: 2,
            max_global_jobs: 3,
            max_retained_bytes_per_device: 100,
            max_global_retained_bytes: 150,
            ..CoordinatorConfig::default()
        },
        MemoryStorage::default(),
    );

    // 1. Provisional unkeyed BLE route gets device 1, LAN with hw1 gets device 2,
    //    then rediscovering BLE with hw1 migrates it to device 2 without leaving two owners.
    let prov_id = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-1"),
            route_caps: RouteCapabilities::default(),
            display_name: Some("Kitchen".into()),
            hardware_key: None,
            target_hint: Some(FirmwareTarget::Esp32),
            panel_hint: Some((200, 200)),
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    let hw1 = HardwareKey::MacAddress([1, 2, 3, 4, 5, 6]);
    let canon_id = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("192.168.1.50"),
            route_caps: RouteCapabilities::default(),
            display_name: Some("Kitchen".into()),
            hardware_key: Some(hw1.clone()),
            target_hint: Some(FirmwareTarget::Esp32),
            panel_hint: Some((200, 200)),
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    assert_ne!(prov_id, canon_id);

    let reconciled_id = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-1"),
            route_caps: RouteCapabilities::default(),
            display_name: Some("Kitchen".into()),
            hardware_key: Some(hw1.clone()),
            target_hint: Some(FirmwareTarget::Esp32),
            panel_hint: Some((200, 200)),
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    assert_eq!(reconciled_id, canon_id);
    let snap = coord.snapshot();
    assert!(
        snap.devices.iter().all(|d| d.device_id != prov_id),
        "empty ghost provisional device must be removed after route migration"
    );

    // 2. Same display name with different hardware key stays separate.
    let dev_other = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-2"),
            route_caps: RouteCapabilities::default(),
            display_name: Some("Kitchen".into()),
            hardware_key: Some(HardwareKey::MacAddress([9, 9, 9, 9, 9, 9])),
            target_hint: Some(FirmwareTarget::Esp32),
            panel_hint: Some((200, 200)),
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    assert_ne!(canon_id, dev_other);

    // 3. Conflicting discovery record blocks mutation.
    coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("192.168.1.51"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw1),
            target_hint: Some(FirmwareTarget::Nrf52840),
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    let caller_a = CallerId::new("caller-a");
    let caller_b = CallerId::new("caller-b");
    assert_eq!(
        coord.submit_job(
            0,
            caller_a.clone(),
            CallerPermissions::default(),
            canon_id,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(vec![1; 10], false)),
        ),
        Err(RejectReason::ProvisionalConflict)
    );
    coord.clear_provisional_conflicts(canon_id);

    // 4. Queue bounds & unauthorized cross-caller cancellation.
    let j1 = coord
        .submit_job(
            0,
            caller_a.clone(),
            CallerPermissions::default(),
            canon_id,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(vec![1; 50], false)),
        )
        .unwrap();
    let _j2 = coord
        .submit_job(
            0,
            caller_a.clone(),
            CallerPermissions::default(),
            canon_id,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(vec![2; 40], false)),
        )
        .unwrap();
    assert_eq!(
        coord.submit_job(
            0,
            caller_a,
            CallerPermissions::default(),
            canon_id,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        ),
        Err(RejectReason::DeviceQueueFull)
    );
    assert_eq!(
        coord.cancel_job(0, &caller_b, j1),
        Err(CancelError::Unauthorized)
    );
    assert_eq!(
        coord.submit_job(
            0,
            caller_b,
            CallerPermissions::default(),
            dev_other,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(vec![3; 70], false)),
        ),
        Err(RejectReason::GlobalBytesExceeded)
    );
}

#[test]
fn ac2_pipe_decompressed_total_size_le_sack_and_direct_compression_refusal() {
    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-pipe"),
            route_caps: RouteCapabilities {
                max_payload: 64,
                write_mode: WriteMode::WithResponse,
                supports_ordered_drain: true,
                supports_encryption: false,
                browser_caps: None,
            },
            display_name: None,
            hardware_key: Some(HardwareKey::Serial("PIPE-1".into())),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();

    let raw_image = vec![0xAA; 64]; // compresses to < 64 bytes; total_size must be 64!
    let caller = CallerId::new("studio");
    let job = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(UploadImageSpec {
                new_etag: Some(0x1234_5678),
                ..upload_spec(raw_image.clone(), false)
            }),
        )
        .unwrap();

    let effects = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let (route_id, gen) = find_connect(&effects);
    let handle = ConnectionHandle(10);
    let effects = coord
        .step_turn(
            1,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id,
                handle,
                generation: gen,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let (w_start, start_frame) = effects
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit {
                write_id, frame, ..
            } if frame[1] == wire::CMD_PIPE_WRITE_START as u8 => Some((*write_id, frame.clone())),
            _ => None,
        })
        .unwrap();
    // Verify compression flag and decompressed total_size (bytes 8..12 in Pipe START, little-endian u32) == 64.
    assert_ne!(
        start_frame[3] & (wire::PIPE_FLAG_COMPRESSED as u8),
        0,
        "Pipe START must set PIPE_FLAG_COMPRESSED when compression is enabled"
    );
    let declared_total = u32::from_le_bytes(start_frame[8..12].try_into().unwrap());
    assert_eq!(declared_total, raw_image.len() as u32);

    // Early notification before WriteCompleted.
    assert!(coord
        .step_turn(
            2,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen,
                frame: pipe_start_ack_le(32),
            }),
            &mut auth
        )
        .effects
        .into_vec()
        .is_empty());

    let effects = coord
        .step_turn(
            3,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen,
                write_id: w_start,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let (w_data, data_frame) = effects
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit {
                write_id, frame, ..
            } if frame[1] == wire::CMD_PIPE_WRITE_DATA as u8 => Some((*write_id, frame.clone())),
            _ => None,
        })
        .unwrap();
    let data_payload_len = data_frame.len() - (wire::PIPE_FRAME_OVERHEAD as usize);
    assert!(
        data_payload_len < raw_image.len(),
        "compressed Pipe DATA payload ({data_payload_len}) must be smaller than raw image ({})",
        raw_image.len()
    );

    coord
        .step_turn(
            4,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen,
                write_id: w_data,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let effects = coord
        .step_turn(
            5,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen,
                frame: pipe_sack_le(0, 0),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_end = effects
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit {
                write_id, frame, ..
            } if frame[1] == wire::CMD_PIPE_WRITE_END as u8 => Some(*write_id),
            _ => None,
        })
        .unwrap();

    coord
        .step_turn(
            6,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen,
                write_id: w_end,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    coord
        .step_turn(
            7,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen,
                frame: pipe_end_ack(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let effects = coord
        .step_turn(
            8,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen,
                frame: pipe_refresh_complete(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(effects.iter().any(|e| matches!(
        e,
        CoordinatorEffect::JobTerminal {
            job_id,
            outcome: TerminalOutcome::Completed(res),
        } if *job_id == job && matches!(res.steps.as_slice(), [StepResult::ImageUploaded { route: TransferRoute::Pipe, etag: Some(0x1234_5678), .. }])
    )));
}

#[test]
fn ac3_drop_handle_queues_cleanup_effects_and_non_cancelling_progress() {
    let drv = LocalCoordinatorDriver::new(
        CoordinatorConfig::default(),
        MemoryStorage::default(),
        FakeAuthenticator::always_succeed(None),
    );
    let dev = drv.with_coordinator(|c| {
        c.ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-drop"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(HardwareKey::Serial("DROP-1".into())),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap()
    });

    let j1 = drv
        .submit(
            0,
            CallerId::new("u"),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let sub = drv
        .subscribe_progress(&CallerId::new("u"), j1.job_id())
        .unwrap();
    drop(sub);
    assert_eq!(
        drv.with_coordinator(|c| c.lookup_result(0, &CallerId::new("u"), j1.job_id())),
        ResultLookup::Pending,
        "dropping a ProgressStream must not cancel the job"
    );

    let effects = drv.poll_driver(0);
    let (route_id, gen) = find_connect(&effects);
    drv.handle_event(
        1,
        CoordinatorEvent::Connected {
            device_id: dev,
            route_id,
            handle: ConnectionHandle(5),
            generation: gen,
        },
    );

    // Dropping active LocalJobHandle must queue RetireReceivePath + Disconnect for the driver!
    drop(j1);
    let cleanup = drv.drain_pending_effects();
    assert!(cleanup
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::RetireReceivePath { .. })));
    assert!(cleanup
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::Disconnect { .. })));
}

#[test]
fn ac4_identical_reply_isolation_on_reused_handle_and_generation_exhaustion() {
    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default())
        .with_initial_generation(u64::MAX - 2);
    let mut auth = FakeAuthenticator::always_succeed(None);
    let dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-reuse"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(HardwareKey::Serial("REUSE-1".into())),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();

    let caller = CallerId::new("c1");
    let j1 = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(vec![1; 8], false)),
        )
        .unwrap();
    let effects = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let (route_id, gen1) = find_connect(&effects);
    let reused_handle = ConnectionHandle(42);
    coord
        .step_turn(
            1,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id,
                handle: reused_handle,
                generation: gen1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    coord.cancel_job(2, &caller, j1).unwrap();
    coord
        .step_turn(
            3,
            Some(CoordinatorEvent::ReceivePathRetired {
                device_id: dev,
                handle: reused_handle,
                generation: gen1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    let j2 = coord
        .submit_job(
            4,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(vec![2; 8], false)),
        )
        .unwrap();
    let effects = coord.step_turn(4, None, &mut auth).effects.into_vec();
    let (_, gen2) = find_connect(&effects);
    assert_ne!(gen1, gen2);
    let effects = coord
        .step_turn(
            5,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id,
                handle: reused_handle,
                generation: gen2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_start = effects
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            6,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: reused_handle,
                generation: gen2,
                write_id: w_start,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    // Inject stale Pipe START ACK from gen1 on the reused handle while gen2 is expecting Pipe START ACK!
    let stale = coord
        .step_turn(
            7,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: reused_handle,
                generation: gen1,
                frame: pipe_start_ack_le(64),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(stale.is_empty());
    assert_eq!(coord.lookup_result(7, &caller, j2), ResultLookup::Pending);

    // Confirm gen2 was indeed in the matching stage by sending the exact same frame on gen2 -> emits DATA.
    let genuine = coord
        .step_turn(
            8,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: reused_handle,
                generation: gen2,
                frame: pipe_start_ack_le(64),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(
        genuine.iter().any(|e| matches!(
            e,
            CoordinatorEffect::Transmit { frame, .. }
                if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8))
        )),
        "matching gen2 Pipe START ACK must advance j2 to transmit DATA, got {genuine:?}"
    );

    // Generation exhaustion fails closed on next connect.
    coord
        .step_turn(
            9,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev,
                handle: reused_handle,
                generation: gen2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let j3 = coord
        .submit_job(
            10,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let effects = coord.step_turn(10, None, &mut auth).effects.into_vec();
    assert!(effects.iter().any(|e| matches!(
        e,
        CoordinatorEffect::JobTerminal {
            job_id,
            outcome: TerminalOutcome::Rejected(RejectReason::GenerationExhausted),
        } if *job_id == j3
    )));
}

#[test]
fn ac5_ac7_ac8_permissions_explicit_route_inactivity_and_eviction() {
    let mut clock = FakeClock::new(1000);
    let mut coord = Coordinator::new(
        CoordinatorConfig {
            completed_result_ttl_ms: 500,
            max_completed_results: 2,
            ..CoordinatorConfig::default()
        },
        MemoryStorage::default(),
    );
    let mut auth = FakeAuthenticator::always_succeed(None);

    let hw = HardwareKey::Serial("TAG-PERM".into());
    let dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-p"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw.clone()),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.0.0.5"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();

    // Caller with allow_lan = false MUST select BLE, never LAN!
    let ble_only = CallerPermissions {
        allow_ble: true,
        allow_lan: false,
        allow_mutate: true,
        require_auth: false,
    };
    let j1 = coord
        .submit_job(
            clock.now_ms(),
            CallerId::new("ble-caller"),
            ble_only,
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let effects = coord
        .step_turn(clock.now_ms(), None, &mut auth)
        .effects
        .into_vec();
    assert!(effects.iter().any(|e| matches!(
        e,
        CoordinatorEffect::Connect {
            route_kind: RouteKind::Ble { .. },
            ..
        }
    )));
    assert!(!effects.iter().any(|e| matches!(
        e,
        CoordinatorEffect::Connect {
            route_kind: RouteKind::Lan { .. },
            ..
        }
    )));

    // Connect timeout cancels connect attempt and resets link so next job can connect.
    let dl = coord.next_deadline().unwrap();
    clock.set(dl);
    let effects = coord.poll_timers(clock.now_ms());
    assert!(
        effects.iter().any(|e| matches!(
            e,
            CoordinatorEffect::CancelConnect { device_id, .. } if *device_id == dev
        )),
        "Connect timeout must emit CancelConnect, got {effects:?}"
    );
    assert!(effects.iter().any(|e| matches!(
        e,
        CoordinatorEffect::JobTerminal {
            job_id,
            outcome: TerminalOutcome::TimedOut {
                phase: TimeoutPhase::Connect,
                ..
            },
        } if *job_id == j1
    )));

    // Result eviction: Expired vs Unknown.
    assert!(matches!(
        coord.lookup_result(clock.now_ms(), &CallerId::new("ble-caller"), j1),
        ResultLookup::Completed(_)
    ));
    assert_eq!(
        coord.lookup_result(clock.now_ms(), &CallerId::new("ui"), JobId(9999)),
        ResultLookup::Unknown
    );
    clock.advance(500);
    assert_eq!(
        coord.lookup_result(clock.now_ms(), &CallerId::new("ble-caller"), j1),
        ResultLookup::Expired
    );
}

#[test]
fn ac3_cancel_while_connecting_late_connected_cleans_up_and_advances_successor() {
    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-conn-cancel"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(HardwareKey::Serial("CC-1".into())),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();

    let caller = CallerId::new("c");
    let j1 = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let j2 = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();

    let effects = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let (route_id, gen1) = find_connect(&effects);

    // Cancel while Connecting -> emits CancelConnect.
    let cancel_eff = coord.cancel_job(1, &caller, j1).unwrap();
    assert!(cancel_eff.iter().any(
        |e| matches!(e, CoordinatorEffect::CancelConnect { generation, .. } if *generation == gen1)
    ));

    // Late Connected arrives for gen1 -> coordinator binds handle and emits RetireReceivePath + Disconnect!
    let handle = ConnectionHandle(99);
    let late_eff = coord
        .step_turn(
            2,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id,
                handle,
                generation: gen1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(late_eff
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::RetireReceivePath { handle: h, generation: g, .. } if *h == handle && *g == gen1)));
    assert!(late_eff
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::Disconnect { handle: h, generation: g, .. } if *h == handle && *g == gen1)));

    // ReceivePathRetired finishes j1 AND immediately starts connecting for j2!
    let retire_eff = coord
        .step_turn(
            3,
            Some(CoordinatorEvent::ReceivePathRetired {
                device_id: dev,
                handle,
                generation: gen1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(retire_eff.iter().any(|e| matches!(
        e,
        CoordinatorEffect::JobTerminal {
            job_id,
            outcome: TerminalOutcome::Cancelled { cleanup_completed: true, outcome_uncertain: false, .. }
        } if *job_id == j1
    )));
    assert!(retire_eff.iter().any(
        |e| matches!(e, CoordinatorEffect::Connect { generation, .. } if *generation != gen1)
    ));
    assert_eq!(coord.lookup_result(3, &caller, j2), ResultLookup::Pending);
}

#[test]
fn ac5_uncertain_commit_blocks_queued_mutation_and_real_reconcile_clears_it() {
    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-rec"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(HardwareKey::Serial("REC-1".into())),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();

    let caller = CallerId::new("c");
    let j1 = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(vec![0xAA; 16], false)),
        )
        .unwrap();
    // Queue a second mutation BEFORE j1 becomes uncertain.
    let j2 = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(vec![0xBB; 16], false)),
        )
        .unwrap();

    let effects = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let (route_id, gen1) = find_connect(&effects);
    let handle = ConnectionHandle(1);
    let effects = coord
        .step_turn(
            1,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id,
                handle,
                generation: gen1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_start = effects
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            2,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen1,
                write_id: w_start,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let effects = coord
        .step_turn(
            3,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: pipe_start_ack_le(64),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_data = effects
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            4,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen1,
                write_id: w_data,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let effects = coord
        .step_turn(
            5,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: pipe_sack_le(0, 0),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(effects
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::Transmit { frame, .. } if frame[1] == wire::CMD_PIPE_WRITE_END as u8)));

    // Disconnect AFTER CMD_PIPE_WRITE_END was transmitted -> UnknownDeviceOutcome + j2 rejected at dequeue!
    let effects = coord
        .step_turn(
            6,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev,
                handle,
                generation: gen1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(effects.iter().any(|e| matches!(
        e,
        CoordinatorEffect::JobTerminal {
            job_id,
            outcome: TerminalOutcome::UnknownDeviceOutcome { .. }
        } if *job_id == j1
    )));
    assert!(effects.iter().any(|e| matches!(
        e,
        CoordinatorEffect::JobTerminal {
            job_id,
            outcome: TerminalOutcome::Rejected(RejectReason::NeedsReconciliation)
        } if *job_id == j2
    )));
    assert!(coord.snapshot().devices[0].needs_reconciliation);

    // Run real ReconcileState (ConfigRead -> NoConfig NACK [0xFF, CMD_CONFIG_READ, 0, 0]) -> clears barrier!
    let j_rec = coord
        .submit_job(
            7,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReconcileState,
        )
        .unwrap();
    let effects = coord.step_turn(7, None, &mut auth).effects.into_vec();
    let (_, gen2) = find_connect(&effects);
    let effects = coord
        .step_turn(
            8,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id,
                handle,
                generation: gen2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_cfg = effects
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            9,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen2,
                write_id: w_cfg,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let effects = coord
        .step_turn(
            10,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen2,
                frame: valid_flex_config_chunk(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(effects.iter().any(|e| matches!(
        e,
        CoordinatorEffect::JobTerminal {
            job_id,
            outcome: TerminalOutcome::Completed(_)
        } if *job_id == j_rec
    )));
    assert!(!coord.snapshot().devices[0].needs_reconciliation);

    // Next mutation is now accepted!
    assert!(coord
        .submit_job(
            11,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(vec![0xCC; 8], false)),
        )
        .is_ok());
}

#[test]
fn ac6_ac7_deferred_auth_expiry_and_explicit_route_teardown() {
    use od_host::coordinator::ports::AuthOutcome;
    use od_host::coordinator::types::ConnectFailureKind;

    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let mut auth = FakeAuthenticator::deferred();

    let hw = HardwareKey::Serial("AUTH-1".into());
    let dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-auth"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw.clone()),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.0.0.20"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    let ble_id = coord.snapshot().devices[0]
        .routes
        .iter()
        .find(|r| r.kind.is_ble())
        .unwrap()
        .route_id;
    let lan_id = coord.snapshot().devices[0]
        .routes
        .iter()
        .find(|r| r.kind.is_lan_like())
        .unwrap()
        .route_id;

    // 1. AuthFailed on connect must NOT fall back to BLE.
    let caller = CallerId::new("c");
    let j_fail = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let effects = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let (r_fail, gen1) = find_connect(&effects);
    assert_eq!(r_fail, lan_id);
    let effects = coord
        .step_turn(
            1,
            Some(CoordinatorEvent::ConnectFailed {
                device_id: dev,
                route_id: lan_id,
                generation: gen1,
                kind: ConnectFailureKind::AuthFailed,
                reason: "denied".into(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(effects.iter().any(|e| matches!(
        e,
        CoordinatorEffect::JobTerminal {
            job_id,
            outcome: TerminalOutcome::Failed {
                reason: FailureReason::AuthFailed(_),
                outcome_uncertain: false,
        ..
            }
        } if *job_id == j_fail
    )));
    assert!(!effects
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::Connect { .. })));

    // 2. Protected job with CallerPermissions::require_auth triggers deferred StartAuth,
    //    rejects stale AuthCompleted from gen1, and accepts genuine AuthCompleted on gen2.
    let auth_perms = CallerPermissions {
        require_auth: true,
        ..CallerPermissions::default()
    };
    let j_auth = coord
        .submit_job(
            2,
            caller.clone(),
            auth_perms,
            dev,
            RouteSelection::Explicit(lan_id),
            JobSpec::ReadConfig,
        )
        .unwrap();
    let effects = coord.step_turn(2, None, &mut auth).effects.into_vec();
    let (_, gen2) = find_connect(&effects);
    let handle = ConnectionHandle(20);
    let effects = coord
        .step_turn(
            3,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: lan_id,
                handle,
                generation: gen2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let req_id = effects
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::StartAuth { request_id, .. } => Some(*request_id),
            _ => None,
        })
        .unwrap();

    // Stale AuthCompleted from gen1 is ignored.
    assert!(coord
        .step_turn(
            4,
            Some(CoordinatorEvent::AuthCompleted {
                device_id: dev,
                generation: gen1,
                request_id: req_id,
                outcome: AuthOutcome::Authenticated {
                    expires_at: Some(100),
                    session_tag: 1,
                },
            }),
            &mut auth
        )
        .effects
        .into_vec()
        .is_empty());

    // Genuine AuthCompleted on gen2 transmits ConfigRead!
    let effects = coord
        .step_turn(
            5,
            Some(CoordinatorEvent::AuthCompleted {
                device_id: dev,
                generation: gen2,
                request_id: req_id,
                outcome: AuthOutcome::Authenticated {
                    expires_at: Some(100),
                    session_tag: 2,
                },
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_cfg = effects
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            6,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen2,
                write_id: w_cfg,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    coord
        .step_turn(
            7,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen2,
                frame: vec![wire::RESP_NACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0],
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord.lookup_result(7, &caller, j_auth),
        ResultLookup::Completed(TerminalOutcome::Completed(_))
    ));

    // 3. LAN is still connected; explicit BLE job must tear down LAN first, NOT immediately Connect BLE!
    let _j_ble = coord
        .submit_job(
            8,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Explicit(ble_id),
            JobSpec::ReadConfig,
        )
        .unwrap();
    let effects = coord.step_turn(8, None, &mut auth).effects.into_vec();
    assert!(effects
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::Disconnect { handle: h, generation: g, .. } if *h == handle && *g == gen2)));
    assert!(!effects
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::Connect { .. })));

    // Once LAN teardown completes, BLE Connect is emitted.
    let effects = coord
        .step_turn(
            9,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev,
                handle,
                generation: gen2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(effects
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::Connect { route_id, .. } if *route_id == ble_id)));
}

#[test]
fn ac1_provisional_read_non_viable_route_msd_snapshot_and_storage_migration() {
    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let mut auth = FakeAuthenticator::default();
    let caller = CallerId::new("ui");

    // Non-viable route (max_payload = 3 < MIN_VIABLE_ROUTE_PAYLOAD) is rejected.
    let tiny_dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("tiny"),
            route_caps: RouteCapabilities {
                max_payload: 3,
                ..RouteCapabilities::default()
            },
            display_name: Some("Tiny".into()),
            hardware_key: None,
            target_hint: None,
            panel_hint: Some((128, 64)),
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    assert_eq!(
        coord.submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            tiny_dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        ),
        Err(RejectReason::PermissionDenied)
    );

    // Provisional unkeyed BLE tag with valid V1 BleMsd payload populates last_msd and CAN run ReadConfig.
    let msd_v1: [u8; 14] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 126, 0x4B, 0x31];
    assert!(
        coord
            .ingest_discovery(DiscoveryObservation {
                route_kind: ble_route("bad-msd"),
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: None,
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::BleMsd {
                    company_id: od_proto::identity::MANUFACTURER_ID,
                    payload: &[0x01, 0x02, 0x03],
                },
            })
            .is_err(),
        "truncated BLE MSD payload must fail discovery parsing"
    );
    let prov_dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("prov-ble"),
            route_caps: RouteCapabilities::default(),
            display_name: Some("Prov".into()),
            hardware_key: None,
            target_hint: Some(FirmwareTarget::Nrf52840),
            panel_hint: Some((296, 128)),
            payload: DiscoveryPayload::BleMsd {
                company_id: od_proto::identity::MANUFACTURER_ID,
                payload: &msd_v1,
            },
        })
        .unwrap();
    // clear_provisional_conflicts without hardware key must NOT verify provisional routes.
    coord.clear_provisional_conflicts(prov_dev);
    assert_eq!(
        coord.submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            prov_dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(vec![1; 16], false)),
        ),
        Err(RejectReason::PermissionDenied)
    );
    let read_job = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            prov_dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let effects = coord.step_turn(1, None, &mut auth).effects.into_vec();
    assert!(effects.iter().any(
        |e| matches!(e, CoordinatorEffect::Connect { device_id, .. } if *device_id == prov_dev)
    ));
    assert_eq!(
        coord.lookup_result(1, &caller, read_job),
        ResultLookup::Pending
    );

    let snap = coord.snapshot();
    let prov_snap = snap
        .devices
        .iter()
        .find(|d| d.device_id == prov_dev)
        .unwrap();
    assert_eq!(prov_snap.panel, Some((296, 128)));
    let msd = prov_snap
        .last_msd
        .expect("BleMsd discovery must populate DeviceSnapshot::last_msd");
    assert_eq!(msd.temperature_half_c, 46);
    assert_eq!(msd.battery_mv, 3310);
    assert_eq!(msd.loop_counter, 3);
}

#[test]
fn ac2_pipelined_pipe_ack_retry_sack_mask_and_direct_panel_busy() {
    let mut coord = Coordinator::new(
        CoordinatorConfig {
            max_concurrent_pipe_writes: 3,
            pipe_ack_retry_timeout_ms: 500,
            upload_inactivity_timeout_ms: 60_000,
            ..CoordinatorConfig::default()
        },
        MemoryStorage::default(),
    );
    let mut auth = FakeAuthenticator::default();
    let caller = CallerId::new("uploader");
    let dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.0.0.50"),
            route_caps: RouteCapabilities {
                max_payload: 64,
                ..RouteCapabilities::default()
            },
            display_name: Some("PipeTag".into()),
            hardware_key: Some(HardwareKey::MacAddress([1, 2, 3, 4, 5, 6])),
            target_hint: Some(FirmwareTarget::Esp32),
            panel_hint: Some((200, 200)),
            payload: DiscoveryPayload::None,
        })
        .unwrap();

    // Large enough to require >1 frame and test pipelined writes + nonzero SACK mask + retry.
    let job = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(UploadImageSpec {
                prefer_compression: false,
                ..upload_spec(vec![0x5A; 200], false)
            }),
        )
        .unwrap();
    let effects = coord.step_turn(1, None, &mut auth).effects.into_vec();
    let (route_id, gen) = effects
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Connect {
                route_id,
                generation,
                ..
            } => Some((*route_id, *generation)),
            _ => None,
        })
        .unwrap();
    let handle = ConnectionHandle(10);
    let effects = coord
        .step_turn(
            2,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id,
                handle,
                generation: gen,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let start_wid = effects
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            3,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen,
                write_id: start_wid,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let effects = coord
        .step_turn(
            4,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen,
                frame: pipe_start_ack_le(64),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    // Pipelined data writes: should emit >1 Transmit up to max_concurrent_pipe_writes (3).
    let mut pending_wids: std::collections::VecDeque<_> = effects
        .iter()
        .filter_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .collect();
    assert!(
        pending_wids.len() >= 2,
        "expected pipelined pipe data transmits"
    );

    while let Some(wid) = pending_wids.pop_front() {
        let more = coord
            .step_turn(
                5,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle,
                    generation: gen,
                    write_id: wid,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        for e in more {
            if let CoordinatorEffect::Transmit { write_id, .. } = e {
                pending_wids.push_back(write_id);
            }
        }
    }

    // Trigger PipeAckRetry timeout at t = 5 + 500 = 505: must retransmit seq 0 without failing!
    let retry_effects = coord.poll_timers(505);
    assert!(
        retry_effects.iter().any(|e| matches!(
            e,
            CoordinatorEffect::Transmit { frame, .. }
                if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8))
                    && frame.get(2) == Some(&0)
        )),
        "PipeAckRetry timeout must retransmit oldest unacked DATA frame (seq 0), got {retry_effects:?}"
    );
    assert_eq!(
        coord.lookup_result(505, &caller, job),
        ResultLookup::Pending
    );

    // Also verify DirectUpload PanelBusy does not downgrade compression.
    let dev2 = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.0.0.51"),
            route_caps: RouteCapabilities::default(),
            display_name: Some("DirectTag".into()),
            hardware_key: Some(HardwareKey::MacAddress([2, 2, 3, 4, 5, 6])),
            target_hint: Some(FirmwareTarget::Esp32),
            panel_hint: Some((200, 200)),
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    coord.set_transfer_capabilities(
        dev2,
        TransferCapabilities {
            supports_pipe: false,
            supports_compression: true,
            supports_partial: false,
            is_1bpp: false,
        },
    );
    let job2 = coord
        .submit_job(
            600,
            CallerId::new("u2"),
            CallerPermissions::default(),
            dev2,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(vec![0x11; 32], false)),
        )
        .unwrap();
    let e2 = coord.step_turn(600, None, &mut auth).effects.into_vec();
    let (r2, g2) = find_connect(&e2);
    let h2 = ConnectionHandle(20);
    let e2 = coord
        .step_turn(
            601,
            Some(CoordinatorEvent::Connected {
                device_id: dev2,
                route_id: r2,
                handle: h2,
                generation: g2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w2 = e2
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            602,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev2,
                handle: h2,
                generation: g2,
                write_id: w2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    // PanelBusy NACK on Direct START tears down and fails the job without retrying START or clearing supports_compression.
    let busy_eff = coord
        .step_turn(
            603,
            Some(CoordinatorEvent::Notification {
                device_id: dev2,
                handle: h2,
                generation: g2,
                frame: vec![
                    wire::RESP_NACK as u8,
                    wire::CMD_DIRECT_WRITE_START as u8,
                    wire::OD_ERR_PANEL_BUSY as u8,
                ],
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(
        busy_eff.iter().any(|e| matches!(
            e,
            CoordinatorEffect::RetireReceivePath {
                handle,
                generation,
                ..
            } if *handle == h2 && *generation == g2
        )),
        "PanelBusy must emit RetireReceivePath on connected link, got {busy_eff:?}"
    );
    assert!(
        busy_eff.iter().any(|e| matches!(
            e,
            CoordinatorEffect::Disconnect {
                handle,
                generation,
                ..
            } if *handle == h2 && *generation == g2
        )),
        "PanelBusy must emit Disconnect on connected link, got {busy_eff:?}"
    );
    assert!(
        !busy_eff.iter().any(|e| matches!(
            e,
            CoordinatorEffect::Transmit { frame, .. } if frame.get(1) == Some(&(wire::CMD_DIRECT_WRITE_START as u8))
        )),
        "PanelBusy must not retry Direct START"
    );
    let _ = coord
        .step_turn(
            604,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev2,
                handle: h2,
                generation: g2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(
        matches!(
            coord.lookup_result(604, &CallerId::new("u2"), job2),
            ResultLookup::Completed(TerminalOutcome::Failed {
                reason: FailureReason::Protocol(_),
                outcome_uncertain: false,
                ..
            })
        ),
        "expected Protocol failure on PanelBusy, got {:?}",
        coord.lookup_result(604, &CallerId::new("u2"), job2)
    );
    let snap2 = coord.snapshot();
    let d2 = snap2.devices.iter().find(|d| d.device_id == dev2).unwrap();
    assert!(
        d2.transfer_capabilities.supports_compression,
        "PanelBusy must not downgrade compression"
    );
}

#[test]
fn ac3_pre_cancelled_zero_io_and_driver_waker_wakeup() {
    let clock = FakeClock::new(100);
    let local = LocalCoordinatorDriver::new(
        CoordinatorConfig::default(),
        MemoryStorage::default(),
        FakeAuthenticator::default(),
    );
    let native = NativeCoordinatorDriver::new(
        CoordinatorConfig::default(),
        MemoryStorage::default(),
        FakeAuthenticator::default(),
    );

    let (waker_local, local_wakes) = counting_waker();
    local.register_driver_waker(waker_local);
    let (waker_native, native_wakes) = counting_waker();
    native.register_driver_waker(waker_native);

    let dev_l = local.with_coordinator(|c| {
        c.ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.0.0.60"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(HardwareKey::MacAddress([6, 6, 6, 6, 6, 1])),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap()
    });
    let dev_n = native.with_coordinator(|c| {
        c.ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.0.0.61"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(HardwareKey::MacAddress([6, 6, 6, 6, 6, 2])),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap()
    });

    // CancelledBeforeSubmission produces zero I/O and resolves immediately.
    let mut pre = local
        .submit_with_cancel_flag(
            clock.now_ms(),
            CallerId::new("c"),
            CallerPermissions::default(),
            dev_l,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
            true,
        )
        .unwrap();
    assert_eq!(local.drain_pending_effects().len(), 0);
    assert_eq!(
        poll_once(&mut pre),
        std::task::Poll::Ready(TerminalOutcome::CancelledBeforeSubmission)
    );
    assert_eq!(local_wakes.0.load(std::sync::atomic::Ordering::SeqCst), 0);

    // Normal submit + cancel wakes driver_waker on both Local and Native drivers.
    let before = local_wakes.0.load(std::sync::atomic::Ordering::SeqCst);
    let hl = local
        .submit(
            clock.now_ms(),
            CallerId::new("c"),
            CallerPermissions::default(),
            dev_l,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let after_submit = local_wakes.0.load(std::sync::atomic::Ordering::SeqCst);
    assert!(after_submit > before, "local submit must wake driver");
    hl.cancel(clock.now_ms()).unwrap();
    let after_cancel = local_wakes.0.load(std::sync::atomic::Ordering::SeqCst);
    assert!(after_cancel > after_submit, "local cancel must wake driver");

    let before_n = native_wakes.0.load(std::sync::atomic::Ordering::SeqCst);
    let hn = native
        .submit(
            clock.now_ms(),
            CallerId::new("c"),
            CallerPermissions::default(),
            dev_n,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let after_submit_n = native_wakes.0.load(std::sync::atomic::Ordering::SeqCst);
    assert!(after_submit_n > before_n, "native submit must wake driver");
    hn.cancel(clock.now_ms()).unwrap();
    let after_cancel_n = native_wakes.0.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        after_cancel_n > after_submit_n,
        "native cancel must wake driver"
    );
}

#[test]
fn ac4_ac5_ordered_drain_prior_link_cleanup_queue_drain_and_hw_persistence() {
    let mut coord = Coordinator::new(
        CoordinatorConfig {
            cleanup_timeout_ms: 100,
            connect_timeout_ms: 100,
            ..CoordinatorConfig::default()
        },
        MemoryStorage::default(),
    );
    let mut auth = FakeAuthenticator::default();
    let caller = CallerId::new("c");
    let hw = HardwareKey::MacAddress([7, 7, 7, 7, 7, 7]);
    let dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.0.0.70"),
            route_caps: RouteCapabilities {
                supports_ordered_drain: true,
                ..RouteCapabilities::default()
            },
            display_name: None,
            hardware_key: Some(hw.clone()),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    let ble_id = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-70"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    let _ = ble_id;

    // 1. OrderedDrainCompleted keeps link Connected and finishes cancelled job cleanly.
    let j1 = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let effects = coord.step_turn(1, None, &mut auth).effects.into_vec();
    let (r1, g1) = effects
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Connect {
                route_id,
                generation,
                ..
            } => Some((*route_id, *generation)),
            _ => None,
        })
        .unwrap();
    let h1 = ConnectionHandle(70);
    coord
        .step_turn(
            2,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: r1,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    coord.cancel_job(3, &caller, j1).unwrap();
    let drain_eff = coord
        .step_turn(
            4,
            Some(CoordinatorEvent::OrderedDrainCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                drain_token: od_host::coordinator::types::DrainToken(1),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(drain_eff.iter().any(|e| matches!(
        e,
        CoordinatorEffect::JobTerminal {
            job_id,
            outcome: TerminalOutcome::Cancelled {
                cleanup_completed: true,
                ..
            }
        } if *job_id == j1
    )));

    // 2. Prior link cleanup timeout does not blame the queued successor.
    let ble_route_id = coord
        .snapshot()
        .devices
        .iter()
        .find(|d| d.device_id == dev)
        .unwrap()
        .routes
        .iter()
        .find(|r| r.kind.is_ble())
        .unwrap()
        .route_id;
    let j2 = coord
        .submit_job(
            5,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Explicit(ble_route_id),
            JobSpec::ReadConfig,
        )
        .unwrap();
    let effects = coord.step_turn(5, None, &mut auth).effects.into_vec();
    assert!(effects
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::Disconnect { handle, .. } if *handle == h1)));
    // Cleanup expires at 5 + 100 = 105: j2 must NOT fail; instead it must Connect on BLE!
    let effects = coord.step_turn(105, None, &mut auth).effects.into_vec();
    assert_eq!(coord.lookup_result(105, &caller, j2), ResultLookup::Pending);
    assert!(effects.iter().any(
        |e| matches!(e, CoordinatorEffect::Connect { route_id, .. } if *route_id == ble_route_id)
    ));
}

#[test]
fn ac6_ac7_ac8_compound_await_next_step_verify_recover_and_job_id_zero() {
    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let mut auth = FakeAuthenticator::default();
    let caller = CallerId::new("compound");
    let dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.0.0.80"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(HardwareKey::MacAddress([8, 8, 8, 8, 8, 8])),
            target_hint: Some(FirmwareTarget::Esp32),
            panel_hint: Some((200, 200)),
            payload: DiscoveryPayload::None,
        })
        .unwrap();

    // JobId(0) is always Unknown.
    assert_eq!(
        coord.lookup_result(0, &caller, JobId(0)),
        ResultLookup::Unknown
    );

    // Compound job: AwaitNextStep -> VerifyOrRecover
    let job = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::Compound {
                steps: vec![
                    CompoundStep::AwaitNextStep,
                    CompoundStep::VerifyOrRecover {
                        label: "post-check".into(),
                    },
                ],
            },
        )
        .unwrap();
    let effects = coord.step_turn(1, None, &mut auth).effects.into_vec();
    let (route_id, gen) = effects
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Connect {
                route_id,
                generation,
                ..
            } => Some((*route_id, *generation)),
            _ => None,
        })
        .unwrap();
    let handle = ConnectionHandle(80);
    coord
        .step_turn(
            2,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id,
                handle,
                generation: gen,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    // Job is now paused at AwaitNextStep.
    assert_eq!(coord.active_step_results(&caller, job).ok(), Some(&[][..]));
    coord.resume_compound_step(3, &caller, job, None).unwrap();
    // Advancing runs VerifyOrRecover via ConfigReadDriver.
    let effects = coord.step_turn(3, None, &mut auth).effects.into_vec();
    let (w_ver, frame) = effects
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit {
                write_id, frame, ..
            } => Some((*write_id, frame.clone())),
            _ => None,
        })
        .expect("VerifyOrRecover must transmit ConfigRead");
    assert_eq!(frame.get(1), Some(&(wire::CMD_CONFIG_READ as u8)));
    assert_eq!(coord.lookup_result(3, &caller, job), ResultLookup::Pending);
    coord
        .step_turn(
            4,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen,
                write_id: w_ver,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    coord
        .step_turn(
            5,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen,
                frame: vec![wire::RESP_NACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0],
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    match coord.lookup_result(5, &caller, job) {
        ResultLookup::Completed(TerminalOutcome::Completed(res)) => {
            assert!(
                matches!(
                    res.steps.as_slice(),
                    [
                        StepResult::Verified { label: l1 },
                        StepResult::Verified { label: l2 },
                    ] if l1 == "await_next_step" && l2 == "post-check"
                ),
                "expected [Verified(\"await_next_step\"), Verified(\"post-check\")], got {:?}",
                res.steps
            );
        }
        other => panic!("expected Completed Verified outcome, got {other:?}"),
    }
}

fn poll_once<F: Future + Unpin>(fut: &mut F) -> std::task::Poll<F::Output> {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    Pin::new(fut).poll(&mut cx)
}

struct CountWake(std::sync::atomic::AtomicUsize);

impl std::task::Wake for CountWake {
    fn wake(self: std::sync::Arc<Self>) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

fn counting_waker() -> (Waker, std::sync::Arc<CountWake>) {
    let arc = std::sync::Arc::new(CountWake(std::sync::atomic::AtomicUsize::new(0)));
    (Waker::from(arc.clone()), arc)
}

#[test]
fn ac1_concurrent_independent_tag_progress_while_other_tag_stalls() {
    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let mut auth = FakeAuthenticator::default();
    let caller = CallerId::new("ui");

    let tag_a = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.0.1.1"),
            route_caps: RouteCapabilities::default(),
            display_name: Some("Kitchen".into()),
            hardware_key: Some(HardwareKey::MacAddress([1, 0, 0, 0, 0, 1])),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    let tag_b = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.0.1.2"),
            route_caps: RouteCapabilities::default(),
            display_name: Some("Kitchen".into()),
            hardware_key: Some(HardwareKey::MacAddress([1, 0, 0, 0, 0, 2])),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    assert_ne!(tag_a, tag_b);

    let ja = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            tag_a,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let jb = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            tag_b,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();

    let effects = coord.step_turn(1, None, &mut auth).effects.into_vec();
    let mut conns = Vec::new();
    for e in effects {
        if let CoordinatorEffect::Connect {
            device_id,
            route_id,
            generation,
            ..
        } = e
        {
            conns.push((device_id, route_id, generation));
        }
    }
    assert_eq!(conns.len(), 2);

    // Connect both; stall tag_a's Transmit (no WriteCompleted), complete tag_b.
    for (idx, (dev, rid, gen)) in conns.into_iter().enumerate() {
        let h = ConnectionHandle(200 + idx as u64);
        let eff = coord
            .step_turn(
                2,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: h,
                    generation: gen,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        if dev == tag_b {
            let wid = eff
                .iter()
                .find_map(|e| match e {
                    CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                    _ => None,
                })
                .unwrap();
            coord
                .step_turn(
                    3,
                    Some(CoordinatorEvent::WriteCompleted {
                        device_id: tag_b,
                        handle: h,
                        generation: gen,
                        write_id: wid,
                    }),
                    &mut auth,
                )
                .effects
                .into_vec();
            coord
                .step_turn(
                    4,
                    Some(CoordinatorEvent::Notification {
                        device_id: tag_b,
                        handle: h,
                        generation: gen,
                        frame: vec![wire::RESP_NACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0],
                    }),
                    &mut auth,
                )
                .effects
                .into_vec();
        }
    }

    assert_eq!(coord.lookup_result(4, &caller, ja), ResultLookup::Pending);
    assert!(matches!(
        coord.lookup_result(4, &caller, jb),
        ResultLookup::Completed(TerminalOutcome::Completed(_))
    ));
}

#[test]
fn ac2_multichunk_out_of_order_flex_config_sequence_rollover_and_full_direct_fallback() {
    use od_proto::config::FlexBuilder;
    use od_proto::generated::tlv_schema::DisplayConfig;

    let mut coord = Coordinator::new(
        CoordinatorConfig {
            max_concurrent_pipe_writes: 4,
            ..CoordinatorConfig::default()
        },
        MemoryStorage::default(),
    );
    let mut auth = FakeAuthenticator::default();
    let caller = CallerId::new("proto");
    let dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.0.2.1"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(HardwareKey::MacAddress([2, 0, 0, 0, 0, 1])),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();

    // 1. Multi-chunk out-of-order + duplicate FlexTLV ConfigRead updating drive_capabilities.
    let mut flex_buf = [0u8; 256];
    let mut builder = FlexBuilder::new(&mut flex_buf).unwrap();
    for inst in 0..3u8 {
        let mut d = DisplayConfig::zeroed();
        d.set_instance_number(inst);
        d.set_pixel_width(296);
        d.set_pixel_height(128);
        d.set_partial_update_support(1);
        d.set_transmission_modes(
            (wire::OD_TRANSMISSION_MODE_PIPE_WRITE
                | wire::OD_TRANSMISSION_MODE_STREAMING_DECOMPRESSION) as u8,
        );
        builder.push(&d).unwrap();
    }
    let flex_bytes = builder.finish().unwrap().to_vec();
    assert!(flex_bytes.len() > 94, "must span >1 config chunk");

    let mut chunk0 = vec![0x00, wire::CMD_CONFIG_READ as u8, 0, 0];
    chunk0.extend_from_slice(&(flex_bytes.len() as u16).to_le_bytes());
    chunk0.extend_from_slice(&flex_bytes[..94]);

    let mut chunk1 = vec![0x00, wire::CMD_CONFIG_READ as u8, 1, 0];
    chunk1.extend_from_slice(&flex_bytes[94..]);

    let j_cfg = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let eff = coord.step_turn(1, None, &mut auth).effects.into_vec();
    let (route_id, gen1) = find_connect(&eff);
    let handle = ConnectionHandle(21);
    let eff = coord
        .step_turn(
            2,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id,
                handle,
                generation: gen1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_cfg = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            3,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen1,
                write_id: w_cfg,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    // Out-of-order: chunk 1, duplicate chunk 1, then chunk 0.
    coord
        .step_turn(
            4,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: chunk1.clone(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    coord
        .step_turn(
            5,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: chunk1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    coord
        .step_turn(
            6,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: chunk0,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord.lookup_result(6, &caller, j_cfg),
        ResultLookup::Completed(TerminalOutcome::Completed(_))
    ));
    let caps = coord.snapshot().devices[0]
        .drive_capabilities
        .expect("multi-chunk FlexTLV ConfigRead must populate drive_capabilities");
    assert_eq!(caps.width(), 296);
    assert_eq!(caps.height(), 128);
    assert!(caps.supports_partial_update());

    // 2. Uncompressed PipeUpload with >260 DATA frames (1-byte seq rollover) + nonzero SACK mask.
    let j_pipe = coord
        .submit_job(
            7,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(UploadImageSpec {
                prefer_compression: false,
                ..upload_spec(vec![0x33; 4600], false)
            }),
        )
        .unwrap();
    let eff = coord.step_turn(7, None, &mut auth).effects.into_vec();
    let w_start = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            8,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen1,
                write_id: w_start,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let mut start_ack_sr = pipe_start_ack_le(20);
    start_ack_sr[7] = wire::PIPE_RESP_FLAG_SELECTIVE_REPEAT as u8;
    let eff = coord
        .step_turn(
            9,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: start_ack_sr,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    let mut now = 10u64;
    let mut sent_seqs: Vec<u8> = Vec::new();
    let mut saw_rollover = false;
    let mut sent_selective_sack = false;
    let mut end_wid = None;
    let mut pending_tx: std::collections::VecDeque<(od_host::coordinator::types::WriteId, u8)> =
        std::collections::VecDeque::new();

    let collect_tx =
        |eff: &[CoordinatorEffect],
         pending: &mut std::collections::VecDeque<(od_host::coordinator::types::WriteId, u8)>,
         sent: &mut Vec<u8>,
         rollover: &mut bool,
         end: &mut Option<od_host::coordinator::types::WriteId>| {
            for e in eff {
                if let CoordinatorEffect::Transmit {
                    write_id, frame, ..
                } = e
                {
                    if frame[1] == wire::CMD_PIPE_WRITE_DATA as u8 {
                        let seq = frame[2];
                        if sent.contains(&255) && seq == 0 {
                            *rollover = true;
                        }
                        sent.push(seq);
                        pending.push_back((*write_id, seq));
                    } else if frame[1] == wire::CMD_PIPE_WRITE_END as u8 {
                        *end = Some(*write_id);
                    }
                }
            }
        };

    collect_tx(
        &eff,
        &mut pending_tx,
        &mut sent_seqs,
        &mut saw_rollover,
        &mut end_wid,
    );

    for _ in 0..600 {
        if end_wid.is_some() || (saw_rollover && pending_tx.is_empty()) {
            break;
        }
        assert!(
            !pending_tx.is_empty(),
            "expected more pipe frames; sent={:?}, lookup={:?}",
            sent_seqs,
            coord.lookup_result(now, &caller, j_pipe)
        );
        let mut ack_batch = Vec::new();
        while let Some((wid, seq)) = pending_tx.pop_front() {
            ack_batch.push(seq);
            let e2 = coord
                .step_turn(
                    now,
                    Some(CoordinatorEvent::WriteCompleted {
                        device_id: dev,
                        handle,
                        generation: gen1,
                        write_id: wid,
                    }),
                    &mut auth,
                )
                .effects
                .into_vec();
            now += 1;
            collect_tx(
                &e2,
                &mut pending_tx,
                &mut sent_seqs,
                &mut saw_rollover,
                &mut end_wid,
            );
        }
        if !sent_selective_sack && ack_batch.len() >= 4 {
            sent_selective_sack = true;
            let e2 = coord
                .step_turn(
                    now,
                    Some(CoordinatorEvent::Notification {
                        device_id: dev,
                        handle,
                        generation: gen1,
                        frame: pipe_sack_le(ack_batch[2], 0b0010),
                    }),
                    &mut auth,
                )
                .effects
                .into_vec();
            now += 1;
            let e2_seqs: Vec<u8> = e2
                .iter()
                .filter_map(|e| match e {
                    CoordinatorEffect::Transmit { frame, .. }
                        if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8)) =>
                    {
                        Some(frame[2])
                    }
                    _ => None,
                })
                .collect();
            collect_tx(
                &e2,
                &mut pending_tx,
                &mut sent_seqs,
                &mut saw_rollover,
                &mut end_wid,
            );
            let e3 = coord
                .step_turn(
                    now,
                    Some(CoordinatorEvent::Notification {
                        device_id: dev,
                        handle,
                        generation: gen1,
                        frame: pipe_sack_le(ack_batch[3], 0b0101),
                    }),
                    &mut auth,
                )
                .effects
                .into_vec();
            now += 1;
            let e3_seqs: Vec<u8> = e3
                .iter()
                .filter_map(|e| match e {
                    CoordinatorEffect::Transmit { frame, .. }
                        if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8)) =>
                    {
                        Some(frame[2])
                    }
                    _ => None,
                })
                .collect();
            assert!(
                e2_seqs.contains(&ack_batch[1]),
                "selective SACK must retransmit missing gap seq {} immediately on hole detection, got e2={e2_seqs:?}, e3={e3_seqs:?}",
                ack_batch[1]
            );
            for &sacked in &[ack_batch[0], ack_batch[2], ack_batch[3]] {
                assert!(
                    !e2_seqs.contains(&sacked) && !e3_seqs.contains(&sacked),
                    "selective SACK must not retransmit already-SACKed seq {sacked} (e2={e2_seqs:?}, e3={e3_seqs:?})"
                );
            }
            collect_tx(
                &e3,
                &mut pending_tx,
                &mut sent_seqs,
                &mut saw_rollover,
                &mut end_wid,
            );
        } else if let Some(&last_seq) = ack_batch.last() {
            let e2 = coord
                .step_turn(
                    now,
                    Some(CoordinatorEvent::Notification {
                        device_id: dev,
                        handle,
                        generation: gen1,
                        frame: pipe_sack_le(last_seq, u32::MAX),
                    }),
                    &mut auth,
                )
                .effects
                .into_vec();
            now += 1;
            collect_tx(
                &e2,
                &mut pending_tx,
                &mut sent_seqs,
                &mut saw_rollover,
                &mut end_wid,
            );
        }
    }
    assert!(sent_selective_sack, "must exercise selective SACK path");
    assert!(saw_rollover, "must exercise >255 DATA sequence rollover");
    // Uncompressed full-frame Pipe auto-commits without sending an explicit CMD_PIPE_WRITE_END (A6).
    assert!(
        end_wid.is_none(),
        "uncompressed full-frame Pipe must not send explicit END"
    );
    coord
        .step_turn(
            now + 1,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: pipe_end_ack(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    coord
        .step_turn(
            now + 2,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: pipe_refresh_complete(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord.lookup_result(now + 2, &caller, j_pipe),
        ResultLookup::Completed(TerminalOutcome::Completed(_))
    ));

    // 3. Full DirectUpload completion after [0xFF, 0xFF] compression refusal.
    coord.set_transfer_capabilities(
        dev,
        TransferCapabilities {
            supports_pipe: false,
            supports_compression: true,
            supports_partial: false,
            is_1bpp: false,
        },
    );
    let j_dir = coord
        .submit_job(
            now + 3,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(vec![0x44; 10], false)),
        )
        .unwrap();
    let eff = coord.step_turn(now + 3, None, &mut auth).effects.into_vec();
    let w0 = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            now + 4,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen1,
                write_id: w0,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    // Compression refusal [0xFF, 0xFF] -> downgrades supports_compression, rewinds, and emits bare START.
    let eff = coord
        .step_turn(
            now + 5,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: vec![0xFF, 0xFF],
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(
        !coord.snapshot().devices[0]
            .transfer_capabilities
            .supports_compression,
        "Direct compression refusal must clear supports_compression"
    );
    let (w_bare, bare_frame) = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit {
                write_id, frame, ..
            } => Some((*write_id, frame.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        bare_frame,
        vec![0x00, wire::CMD_DIRECT_WRITE_START as u8],
        "Direct compression refusal must emit bare uncompressed START"
    );
    coord
        .step_turn(
            now + 6,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen1,
                write_id: w_bare,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let eff = coord
        .step_turn(
            now + 7,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: vec![0x00, wire::CMD_DIRECT_WRITE_START as u8],
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_ddata = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            now + 8,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen1,
                write_id: w_ddata,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let eff = coord
        .step_turn(
            now + 9,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: vec![0x00, wire::CMD_DIRECT_WRITE_DATA as u8],
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_dend = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            now + 10,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen1,
                write_id: w_dend,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    coord
        .step_turn(
            now + 11,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: vec![0x00, wire::CMD_DIRECT_WRITE_END as u8],
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    coord
        .step_turn(
            now + 12,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: vec![
                    wire::RESP_ACK as u8,
                    wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
                ],
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    match coord.lookup_result(now + 12, &caller, j_dir) {
        ResultLookup::Completed(TerminalOutcome::Completed(res)) => {
            assert!(
                matches!(
                    res.steps.as_slice(),
                    [StepResult::ImageUploaded {
                        route: TransferRoute::DirectUncompressed,
                        ..
                    }]
                ),
                "expected DirectUncompressed upload after compression fallback, got {:?}",
                res.steps
            );
        }
        other => panic!("expected Completed DirectUncompressed outcome, got {other:?}"),
    }
}

#[test]
fn ac3_cancel_stages_and_success_disconnect_races() {
    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let mut auth = FakeAuthenticator::default();
    let caller = CallerId::new("c");
    let dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-races"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(HardwareKey::Serial("RACE-1".into())),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();

    // 1. Cancel while queued: zero I/O.
    let j1 = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(vec![1; 16], false)),
        )
        .unwrap();
    let j_queued = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let ce = coord.cancel_job(0, &caller, j_queued).unwrap();
    assert_eq!(ce.len(), 1);
    assert!(matches!(
        &ce[0],
        CoordinatorEffect::JobTerminal {
            job_id,
            outcome: TerminalOutcome::Cancelled {
                cleanup_completed: true,
                outcome_uncertain: false,
        ..
            }
        } if *job_id == j_queued
    ));

    // 2. Drive j1 to awaiting refresh, then race cancel_job with late refresh + Disconnected.
    let eff = coord.step_turn(1, None, &mut auth).effects.into_vec();
    let (route_id, gen1) = find_connect(&eff);
    let handle = ConnectionHandle(30);
    let eff = coord
        .step_turn(
            2,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id,
                handle,
                generation: gen1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_start = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            3,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen1,
                write_id: w_start,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let eff = coord
        .step_turn(
            4,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: pipe_start_ack_le(64),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_data = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            5,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen1,
                write_id: w_data,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let eff = coord
        .step_turn(
            6,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: pipe_sack_le(0, 0),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_end = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            7,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen1,
                write_id: w_end,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    coord
        .step_turn(
            8,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: pipe_end_ack(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    // Queue successor j_next, then cancel j1 while awaiting refresh!
    let j_next = coord
        .submit_job(
            9,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    coord.cancel_job(9, &caller, j1).unwrap();
    // Late refresh arrives during CleaningUp: ignored.
    assert!(coord
        .step_turn(
            10,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen1,
                frame: pipe_refresh_complete(),
            }),
            &mut auth
        )
        .effects
        .into_vec()
        .is_empty());
    // Disconnected completes j1 as Cancelled(outcome_uncertain: true) and starts j_next.
    let eff = coord
        .step_turn(
            11,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev,
                handle,
                generation: gen1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(eff.iter().any(|e| matches!(
        e,
        CoordinatorEffect::JobTerminal {
            job_id,
            outcome: TerminalOutcome::Cancelled {
                cleanup_completed: true,
                outcome_uncertain: true,
        ..
            }
        } if *job_id == j1
    )));
    assert_eq!(
        coord.lookup_result(11, &caller, j_next),
        ResultLookup::Pending,
        "non-mutating ReadConfig successor must remain Pending and start after uncertain cancel"
    );
    assert!(
        !eff.iter().any(|e| matches!(
            e,
            CoordinatorEffect::JobTerminal { job_id, .. } if *job_id == j_next
        )),
        "non-mutating ReadConfig successor must not be rejected on uncertain cancel"
    );
    assert!(
        eff.iter().any(|e| matches!(
            e,
            CoordinatorEffect::Connect { device_id, .. } if *device_id == dev
        )),
        "expected Connect for queued successor j_next, got {eff:?}"
    );
}

#[test]
fn ac4_reused_handle_stale_sack_end_ack_and_refresh_during_matching_stages() {
    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let mut auth = FakeAuthenticator::default();
    let caller = CallerId::new("c");
    let dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-stale"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(HardwareKey::Serial("STALE-1".into())),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();

    let j1 = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let (route_id, gen1) = find_connect(&eff);
    let reused_handle = ConnectionHandle(77);
    coord
        .step_turn(
            1,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id,
                handle: reused_handle,
                generation: gen1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    coord.cancel_job(2, &caller, j1).unwrap();
    coord
        .step_turn(
            3,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev,
                handle: reused_handle,
                generation: gen1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    let j2 = coord
        .submit_job(
            4,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(UploadImageSpec {
                new_etag: Some(0x1234_5678),
                ..upload_spec(vec![0x77; 16], false)
            }),
        )
        .unwrap();
    let eff = coord.step_turn(4, None, &mut auth).effects.into_vec();
    let (_, gen2) = find_connect(&eff);
    let eff = coord
        .step_turn(
            5,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id,
                handle: reused_handle,
                generation: gen2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_start = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            6,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: reused_handle,
                generation: gen2,
                write_id: w_start,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let eff = coord
        .step_turn(
            7,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: reused_handle,
                generation: gen2,
                frame: pipe_start_ack_le(64),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_data = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            8,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: reused_handle,
                generation: gen2,
                write_id: w_data,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    // While j2 awaits SACK on gen2, stale gen1 SACK is ignored!
    assert!(coord
        .step_turn(
            9,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: reused_handle,
                generation: gen1,
                frame: pipe_sack_le(0, 0),
            }),
            &mut auth
        )
        .effects
        .into_vec()
        .is_empty());

    // Genuine gen2 SACK advances to END.
    let eff = coord
        .step_turn(
            10,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: reused_handle,
                generation: gen2,
                frame: pipe_sack_le(0, 0),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_end = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            11,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: reused_handle,
                generation: gen2,
                write_id: w_end,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    // While j2 awaits END ACK on gen2, stale gen1 END ACK is ignored!
    assert!(coord
        .step_turn(
            12,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: reused_handle,
                generation: gen1,
                frame: pipe_end_ack(),
            }),
            &mut auth
        )
        .effects
        .into_vec()
        .is_empty());

    // Genuine gen2 END ACK advances to AwaitingRefresh.
    coord
        .step_turn(
            13,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: reused_handle,
                generation: gen2,
                frame: pipe_end_ack(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    // While j2 awaits refresh on gen2, stale gen1 refresh is ignored and ETag is NOT updated!
    assert!(coord
        .step_turn(
            14,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: reused_handle,
                generation: gen1,
                frame: pipe_refresh_complete(),
            }),
            &mut auth
        )
        .effects
        .into_vec()
        .is_empty());
    assert_eq!(
        coord.snapshot().devices[0].partial_state,
        od_proto::drive_modes::PartialState::default()
    );

    // Genuine gen2 refresh completes j2 and records ETag!
    coord
        .step_turn(
            15,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: reused_handle,
                generation: gen2,
                frame: pipe_refresh_complete(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord.lookup_result(15, &caller, j2),
        ResultLookup::Completed(TerminalOutcome::Completed(_))
    ));
    let mut expected_ps = od_proto::drive_modes::PartialState::default();
    expected_ps.record_full_refresh(Some(0x1234_5678));
    assert_eq!(coord.snapshot().devices[0].partial_state, expected_ps);
}

#[test]
fn ac5_deadline_ties_duplicate_sack_reconcile_queue_and_reversed_hw_storage() {
    let mut storage = MemoryStorage::default();
    let hw1 = HardwareKey::MacAddress([5, 5, 5, 5, 5, 1]);
    let hw2 = HardwareKey::MacAddress([5, 5, 5, 5, 5, 2]);
    let mut auth = FakeAuthenticator::default();
    let caller = CallerId::new("c");

    // 1. Deadline ties & duplicate SACK non-renewal vs newly_acked > 0 renewal.
    let mut coord = Coordinator::new(
        CoordinatorConfig {
            upload_inactivity_timeout_ms: 30_000,
            pipe_ack_retry_timeout_ms: 50_000, // keep inactivity as the bounding timer
            ..CoordinatorConfig::default()
        },
        storage.clone(),
    );
    let dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.0.5.1"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw1.clone()),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    let j1 = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(UploadImageSpec {
                prefer_compression: false,
                ..upload_spec(vec![0x55; 128], false)
            }),
        )
        .unwrap();
    let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let (r1, g1) = find_connect(&eff);
    let h1 = ConnectionHandle(50);
    let eff = coord
        .step_turn(
            0,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: r1,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_start = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            0,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w_start,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let eff = coord
        .step_turn(
            0,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: pipe_start_ack_le(40),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    for e in &eff {
        if let CoordinatorEffect::Transmit { write_id, .. } = e {
            coord
                .step_turn(
                    0,
                    Some(CoordinatorEvent::WriteCompleted {
                        device_id: dev,
                        handle: h1,
                        generation: g1,
                        write_id: *write_id,
                    }),
                    &mut auth,
                )
                .effects
                .into_vec();
        }
    }
    // Genuine SACK at t=20_000 (newly_acked > 0) extends deadline to 50_000.
    coord
        .step_turn(
            20_000,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: pipe_sack_le(0, 0),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    // Still alive at 35_000 (> original 30_000)!
    assert!(coord.poll_timers(35_000).is_empty());
    assert_eq!(
        coord.lookup_result(35_000, &caller, j1),
        ResultLookup::Pending
    );
    // Duplicate SACK at t=40_000 (newly_acked == 0) must NOT extend deadline past 50_000!
    coord
        .step_turn(
            40_000,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: pipe_sack_le(0, 0),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(coord.poll_timers(49_999).is_empty());
    // Simultaneous genuinely-advancing SACK at exact deadline 50_000: timer expiry MUST win before
    // the late notification is processed (`now >= deadline` tie policy in handle_event).
    let exp = coord
        .step_turn(
            50_000,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: pipe_sack_le(1, 0),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(
        exp.iter()
            .any(|e| matches!(e, CoordinatorEffect::Disconnect { .. })),
        "deadline tie at t=50_000 must expire before processing late SACK, got {exp:?}"
    );

    // 2. Disconnected finishes j1 with UnknownDeviceOutcome (uncompressed full-frame DATA already sent),
    //    then test reversed-order StorageKey::Hardware persistence.
    coord
        .step_turn(
            50_001,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(
        matches!(
            coord.lookup_result(50_001, &caller, j1),
            ResultLookup::Completed(TerminalOutcome::UnknownDeviceOutcome { .. })
        ),
        "expected UnknownDeviceOutcome after UploadInactivity timeout with full uncompressed DATA sent, got {:?}",
        coord.lookup_result(50_001, &caller, j1)
    );
    assert!(
        coord.snapshot().devices[0].needs_reconciliation,
        "uncertain UploadInactivity timeout must mark device needs_reconciliation"
    );

    // Save ETag via storage and reload in a fresh Coordinator in REVERSED discovery order (hw2 then hw1).
    let mut ps = od_proto::drive_modes::PartialState::default();
    ps.record_full_refresh(Some(0xAABB_CCDD));
    storage.save_partial_state(
        &od_host::coordinator::ports::StorageKey::Hardware(hw1.clone()),
        ps,
    );
    let mut coord2 = Coordinator::new(CoordinatorConfig::default(), storage);
    let d2 = coord2
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.0.5.2"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw2),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    let d1 = coord2
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.0.5.1"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw1),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    assert_ne!(d1, d2);
    let snap = coord2.snapshot();
    assert_eq!(
        snap.devices
            .iter()
            .find(|d| d.device_id == d1)
            .unwrap()
            .partial_state,
        ps
    );
}

#[test]
fn ac6_planned_reconnect_ident_verification_mid_upload_auth_expiry_and_coalescing() {
    use od_host::coordinator::ports::AuthOutcome;

    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let mut auth = FakeAuthenticator::deferred();
    let caller = CallerId::new("c");
    let hw = HardwareKey::Serial("RECON-1".into());
    let dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-recon"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw),
            target_hint: Some(FirmwareTarget::Nrf52840),
            panel_hint: Some((296, 128)),
            payload: DiscoveryPayload::None,
        })
        .unwrap();

    // 1. PlannedReconnect with verify_identity: true -> mismatch fails with FailureReason::Protocol.
    let rev0 = coord.snapshot().revision;
    let j1 = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::Compound {
                steps: vec![CompoundStep::PlannedReconnect {
                    new_route: Some(lan_route("10.0.6.1")),
                    verify_identity: true,
                }],
            },
        )
        .unwrap();
    assert!(coord.snapshot().revision > rev0);
    let eff = coord.step_turn(1, None, &mut auth).effects.into_vec();
    let (r1, g1) = find_connect(&eff);
    let h1 = ConnectionHandle(60);
    coord
        .step_turn(
            2,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: r1,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let eff = coord
        .step_turn(
            3,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let (r2, g2) = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Connect {
                route_id,
                generation,
                ..
            } => Some((*route_id, *generation)),
            _ => None,
        })
        .unwrap();
    let h2 = ConnectionHandle(61);
    let eff = coord
        .step_turn(
            4,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: r2,
                handle: h2,
                generation: g2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_ident = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            5,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h2,
                generation: g2,
                write_id: w_ident,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    // Respond with mismatched target 0x01 (Esp32) instead of 0x05 (Nrf52840).
    coord
        .step_turn(
            6,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h2,
                generation: g2,
                frame: b"\x00\x46\x09\x01\x01\x34\x12\x28\x01\x80\x00\x02".to_vec(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let eff = coord
        .step_turn(
            7,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev,
                handle: h2,
                generation: g2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(eff.iter().any(|e| matches!(
        e,
        CoordinatorEffect::JobTerminal {
            job_id,
            outcome: TerminalOutcome::Failed {
                reason: FailureReason::IdentityMismatch,
                outcome_uncertain: true,
        ..
            }
        } if *job_id == j1
    )));

    // Failed post-reboot identity verification must enforce the reconciliation barrier
    // before admitting further unsafe mutations.
    assert_eq!(
        coord.submit_job(
            8,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(vec![0x11; 16], true)),
        ),
        Err(RejectReason::NeedsReconciliation)
    );
    let rec = coord
        .submit_job(
            8,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReconcileState,
        )
        .unwrap();
    let eff = coord.step_turn(8, None, &mut auth).effects.into_vec();
    let (rr, rg) = find_connect(&eff);
    let rh = ConnectionHandle(615);
    let eff = coord
        .step_turn(
            8,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: rr,
                handle: rh,
                generation: rg,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let rw = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            8,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: rh,
                generation: rg,
                write_id: rw,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let eff = coord
        .step_turn(
            8,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: rh,
                generation: rg,
                frame: valid_flex_config_chunk(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(eff.iter().any(|e| matches!(
        e,
        CoordinatorEffect::JobTerminal {
            job_id,
            outcome: TerminalOutcome::Completed(_),
        } if *job_id == rec
    )));
    coord
        .step_turn(
            8,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev,
                handle: rh,
                generation: rg,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    // 2. Mid-upload auth expiry immediately retires link and fails active protected job with AuthFailed.
    let j2 = coord
        .submit_job(
            8,
            caller.clone(),
            CallerPermissions {
                require_auth: true,
                ..CallerPermissions::default()
            },
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(vec![0x11; 16], true)),
        )
        .unwrap();
    let sub = coord.subscribe_progress(&caller, j2).unwrap();
    let eff = coord.step_turn(8, None, &mut auth).effects.into_vec();
    let (r3, g3) = find_connect(&eff);
    let h3 = ConnectionHandle(62);
    let eff = coord
        .step_turn(
            9,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: r3,
                handle: h3,
                generation: g3,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let req_id = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::StartAuth { request_id, .. } => Some(*request_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            10,
            Some(CoordinatorEvent::AuthCompleted {
                device_id: dev,
                generation: g3,
                request_id: req_id,
                outcome: AuthOutcome::Authenticated {
                    expires_at: Some(50),
                    session_tag: 99,
                },
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    // At t=50, auth expires mid-upload -> immediately emits RetireReceivePath + Disconnect!
    let eff = coord.poll_timers(50);
    assert!(eff
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::Disconnect { handle, .. } if *handle == h3)));
    coord
        .step_turn(
            51,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev,
                handle: h3,
                generation: g3,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord.lookup_result(51, &caller, j2),
        ResultLookup::Completed(TerminalOutcome::Failed {
            reason: FailureReason::AuthFailed(_),
            ..
        })
    ));
    // Slow observer coalescing: draining once yields latest stage update.
    let latest = coord.drain_progress(sub).unwrap();
    assert_eq!(latest.stage, JobStage::CleaningUp);
    assert!(coord.drain_progress(sub).is_none());
}

#[test]
fn ac7_connection_reuse_browser_caps_and_lost_write_pinning() {
    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let mut auth = FakeAuthenticator::default();
    let caller = CallerId::new("c");
    let hw = HardwareKey::Serial("ROUTE-1".into());
    let lan_id_dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: RouteKind::WebBridge {
                endpoint: "wss://bridge.local".into(),
            },
            route_caps: RouteCapabilities {
                browser_caps: Some(BrowserCapabilities {
                    web_bluetooth: true,
                    secure_context: true,
                    lan_bridge_available: true,
                }),
                ..RouteCapabilities::default()
            },
            display_name: None,
            hardware_key: Some(hw.clone()),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-route"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();

    // 1. Healthy connection reuse: job 1 connects, completes; job 2 reuses handle with zero Connect.
    let j1 = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            lan_id_dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let (r1, g1, r1_kind) = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Connect {
                route_id,
                generation,
                route_kind,
                ..
            } => Some((*route_id, *generation, route_kind.clone())),
            _ => None,
        })
        .expect("expected Connect effect");
    assert!(
        matches!(r1_kind, RouteKind::WebBridge { .. }),
        "preferred viable WebBridge route should be selected over BLE, got {r1_kind:?}"
    );
    let h1 = ConnectionHandle(70);
    let eff = coord
        .step_turn(
            1,
            Some(CoordinatorEvent::Connected {
                device_id: lan_id_dev,
                route_id: r1,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w1 = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            2,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: lan_id_dev,
                handle: h1,
                generation: g1,
                write_id: w1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    coord
        .step_turn(
            3,
            Some(CoordinatorEvent::Notification {
                device_id: lan_id_dev,
                handle: h1,
                generation: g1,
                frame: vec![wire::RESP_NACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0],
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord.lookup_result(3, &caller, j1),
        ResultLookup::Completed(TerminalOutcome::Completed(_))
    ));

    let j2 = coord
        .submit_job(
            4,
            caller.clone(),
            CallerPermissions::default(),
            lan_id_dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(vec![0x22; 8], false)),
        )
        .unwrap();
    let eff = coord.step_turn(4, None, &mut auth).effects.into_vec();
    assert!(!eff
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::Connect { .. })));
    assert!(eff
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::Transmit { handle, .. } if *handle == h1)));

    // 2. Lost WriteCompleted: Disconnected after Transmit pins the route and does NOT fall back to BLE.
    let eff = coord
        .step_turn(
            5,
            Some(CoordinatorEvent::Disconnected {
                device_id: lan_id_dev,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(eff.iter().any(|e| matches!(
        e,
        CoordinatorEffect::JobTerminal {
            job_id,
            outcome: TerminalOutcome::Disconnected { .. }
        } if *job_id == j2
    )));
    assert!(!eff
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::Connect { .. })));

    // 3. Negative BrowserCapabilities: disallowed WebBridge / BLE routes are skipped or rejected.
    let dev_no_bridge = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: RouteKind::WebBridge {
                endpoint: "wss://disabled.local".into(),
            },
            route_caps: RouteCapabilities {
                browser_caps: Some(BrowserCapabilities {
                    web_bluetooth: true,
                    secure_context: true,
                    lan_bridge_available: false,
                }),
                ..RouteCapabilities::default()
            },
            display_name: None,
            hardware_key: Some(HardwareKey::Serial("BROWSER-NEG-1".into())),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    assert_eq!(
        coord.submit_job(
            10,
            caller.clone(),
            CallerPermissions::default(),
            dev_no_bridge,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        ),
        Err(RejectReason::PermissionDenied)
    );
    // Adding a viable BLE route to that device lets Automatic skip the non-viable WebBridge.
    coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-fallback-browser"),
            route_caps: RouteCapabilities {
                browser_caps: Some(BrowserCapabilities {
                    web_bluetooth: true,
                    secure_context: true,
                    lan_bridge_available: false,
                }),
                ..RouteCapabilities::default()
            },
            display_name: None,
            hardware_key: Some(HardwareKey::Serial("BROWSER-NEG-1".into())),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    let _j_ble_ok = coord
        .submit_job(
            11,
            caller.clone(),
            CallerPermissions::default(),
            dev_no_bridge,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let eff = coord.step_turn(11, None, &mut auth).effects.into_vec();
    assert!(eff.iter().any(|e| matches!(
        e,
        CoordinatorEffect::Connect {
            device_id,
            route_kind: RouteKind::Ble { .. },
            ..
        } if *device_id == dev_no_bridge
    )));

    // BLE without secure_context or without web_bluetooth must be rejected.
    for (serial, bc) in [
        (
            "BROWSER-NO-SECURE",
            BrowserCapabilities {
                web_bluetooth: true,
                secure_context: false,
                lan_bridge_available: true,
            },
        ),
        (
            "BROWSER-NO-WEBBLE",
            BrowserCapabilities {
                web_bluetooth: false,
                secure_context: true,
                lan_bridge_available: true,
            },
        ),
    ] {
        let dev_bad_ble = coord
            .ingest_discovery(DiscoveryObservation {
                route_kind: ble_route(serial),
                route_caps: RouteCapabilities {
                    browser_caps: Some(bc),
                    ..RouteCapabilities::default()
                },
                display_name: None,
                hardware_key: Some(HardwareKey::Serial(serial.into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            })
            .unwrap();
        assert_eq!(
            coord.submit_job(
                12,
                caller.clone(),
                CallerPermissions::default(),
                dev_bad_ble,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            ),
            Err(RejectReason::PermissionDenied),
            "BLE route with {bc:?} must be rejected"
        );
    }
}

#[test]
fn ac8_reservation_idle_handoff_and_count_eviction_independent_handle() {
    let drv = LocalCoordinatorDriver::new(
        CoordinatorConfig {
            reservation_idle_timeout_ms: 100,
            cleanup_timeout_ms: 50,
            max_completed_results: 2,
            ..CoordinatorConfig::default()
        },
        MemoryStorage::default(),
        FakeAuthenticator::default(),
    );
    let dev = drv.with_coordinator(|c| {
        c.ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.0.8.1"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(HardwareKey::Serial("EVICT-1".into())),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap()
    });

    // 1. Caller A stalls at AwaitNextStep -> ReservationIdle expires -> Caller B starts connecting.
    let mut ha = drv
        .submit(
            0,
            CallerId::new("a"),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::Compound {
                steps: vec![CompoundStep::AwaitNextStep],
            },
        )
        .unwrap();
    let _hb = drv
        .submit(
            0,
            CallerId::new("b"),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let eff = drv.poll_driver(0);
    let (rid, g1) = find_connect(&eff);
    let h1 = ConnectionHandle(80);
    drv.handle_event(
        1,
        CoordinatorEvent::Connected {
            device_id: dev,
            route_id: rid,
            handle: h1,
            generation: g1,
        },
    );
    // At t = 1 + 100 = 101, ReservationIdle expires.
    drv.poll_driver(101);
    let eff = drv.handle_event(
        102,
        CoordinatorEvent::Disconnected {
            device_id: dev,
            handle: h1,
            generation: g1,
        },
    );
    assert_eq!(
        poll_once(&mut ha),
        std::task::Poll::Ready(TerminalOutcome::TimedOut {
            phase: TimeoutPhase::ReservationIdle,
            outcome_uncertain: false,
            chosen_route: Some(RouteId(1)),
            attempted_routes: Vec::new()
        })
    );
    assert!(eff
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::Connect { .. })));

    // 2. Complete 3 queued/cancelled jobs -> count-based eviction evicts job 1 from lookup_result,
    //    while LocalJobHandle still delivers its TerminalOutcome!
    let mut h_evict = drv
        .submit(
            103,
            CallerId::new("c1"),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let id_evict = h_evict.job_id();
    h_evict.cancel(103).unwrap();
    let h_keep1 = drv
        .submit(
            104,
            CallerId::new("c2"),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    h_keep1.cancel(104).unwrap();
    let h_keep2 = drv
        .submit(
            105,
            CallerId::new("c3"),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    h_keep2.cancel(105).unwrap();

    assert_eq!(
        drv.with_coordinator(|c| c.lookup_result(105, &CallerId::new("c1"), id_evict)),
        ResultLookup::Expired
    );
    assert!(matches!(
        poll_once(&mut h_evict),
        std::task::Poll::Ready(TerminalOutcome::Cancelled { .. })
    ));
}

#[test]
fn ac9_full_authenticated_upload_parity_local_vs_native() {
    use od_host::coordinator::ports::AuthOutcome;

    assert_send::<NativeCoordinatorDriver<MemoryStorage, FakeAuthenticator>>();
    assert_send::<NativeJobHandle<MemoryStorage, FakeAuthenticator>>();
    assert_send::<NativeProgressStream<MemoryStorage, FakeAuthenticator>>();

    macro_rules! run_auth_upload_trace {
        ($driver_ty:ident) => {{
            let mut all_effects = Vec::new();
            let drv = $driver_ty::new(
                CoordinatorConfig::default(),
                MemoryStorage::default(),
                FakeAuthenticator::deferred(),
            );
            let dev = drv.with_coordinator(|c| {
                c.ingest_discovery(DiscoveryObservation {
                    route_kind: lan_route("10.0.9.1"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(HardwareKey::Serial("PARITY-FULL".into())),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                })
                .unwrap()
            });
            let mut h = drv
                .submit(
                    0,
                    CallerId::new("p"),
                    CallerPermissions {
                        require_auth: true,
                        ..CallerPermissions::default()
                    },
                    dev,
                    RouteSelection::Automatic,
                    JobSpec::UploadImage(upload_spec(vec![0xAA; 16], true)),
                )
                .unwrap();
            let eff = drv.poll_driver(0);
            let (rid, gen) = find_connect(&eff);
            all_effects.extend(eff);
            let ch = ConnectionHandle(90);
            let eff = drv.handle_event(
                1,
                CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: ch,
                    generation: gen,
                },
            );
            let req_id = eff
                .iter()
                .find_map(|e| match *e {
                    CoordinatorEffect::StartAuth { request_id, .. } => Some(request_id),
                    _ => None,
                })
                .unwrap();
            all_effects.extend(eff);
            let eff = drv.handle_event(
                2,
                CoordinatorEvent::AuthCompleted {
                    device_id: dev,
                    generation: gen,
                    request_id: req_id,
                    outcome: AuthOutcome::Authenticated {
                        expires_at: None,
                        session_tag: 1,
                    },
                },
            );
            let w_start = eff
                .iter()
                .find_map(|e| match *e {
                    CoordinatorEffect::Transmit { write_id, .. } => Some(write_id),
                    _ => None,
                })
                .unwrap();
            all_effects.extend(eff);
            all_effects.extend(drv.handle_event(
                3,
                CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: ch,
                    generation: gen,
                    write_id: w_start,
                },
            ));
            let eff = drv.handle_event(
                4,
                CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: ch,
                    generation: gen,
                    frame: pipe_start_ack_le(64),
                },
            );
            let w_data = eff
                .iter()
                .find_map(|e| match *e {
                    CoordinatorEffect::Transmit { write_id, .. } => Some(write_id),
                    _ => None,
                })
                .unwrap();
            all_effects.extend(eff);
            all_effects.extend(drv.handle_event(
                5,
                CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: ch,
                    generation: gen,
                    write_id: w_data,
                },
            ));
            let eff = drv.handle_event(
                6,
                CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: ch,
                    generation: gen,
                    frame: pipe_sack_le(0, 0),
                },
            );
            let w_end = eff
                .iter()
                .find_map(|e| match *e {
                    CoordinatorEffect::Transmit { write_id, .. } => Some(write_id),
                    _ => None,
                })
                .unwrap();
            all_effects.extend(eff);
            all_effects.extend(drv.handle_event(
                7,
                CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: ch,
                    generation: gen,
                    write_id: w_end,
                },
            ));
            all_effects.extend(drv.handle_event(
                8,
                CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: ch,
                    generation: gen,
                    frame: pipe_end_ack(),
                },
            ));
            all_effects.extend(drv.handle_event(
                9,
                CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: ch,
                    generation: gen,
                    frame: pipe_refresh_complete(),
                },
            ));
            let std::task::Poll::Ready(out) = poll_once(&mut h) else {
                panic!("expected ready");
            };
            (all_effects, out)
        }};
    }

    let local_res = run_auth_upload_trace!(LocalCoordinatorDriver);
    let native_res = run_auth_upload_trace!(NativeCoordinatorDriver);
    assert!(
        matches!(local_res.1, TerminalOutcome::Completed(_)),
        "expected authenticated upload to complete, got {:?}",
        local_res.1
    );
    assert_eq!(local_res, native_res);
}

#[test]
fn round4_regressions_admission_smuggling_alias_migration_auto_end_reboot_and_stale_etag() {
    use od_host::coordinator::ports::{AuthOutcome, StorageKey};
    use od_host::coordinator::types::ResumeStepError;
    use od_proto::drive_modes::{InvalidationReason, PartialRect};

    // 1. resume_compound_step blocks allow_mutate=false smuggling and byte-limit bypass.
    let mut coord = Coordinator::new(
        CoordinatorConfig {
            max_retained_bytes_per_device: 32,
            ..CoordinatorConfig::default()
        },
        MemoryStorage::default(),
    );
    let mut auth = FakeAuthenticator::default();
    let hw = HardwareKey::Serial("R4-1".into());
    let dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-r4"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw.clone()),
            target_hint: Some(FirmwareTarget::Nrf52840),
            panel_hint: Some((296, 128)),
            payload: DiscoveryPayload::None,
        })
        .unwrap();

    // Verify passive discovery (`hardware_key: None`) does NOT downgrade verified route (#5),
    // and provisional-to-verified upgrade persists `save_verified_alias`.
    let prov_dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-prov-upgrade"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: None,
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    let hw_upg = HardwareKey::Serial("UPG-1".into());
    coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-prov-upgrade"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw_upg.clone()),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    assert!(
        coord
            .storage()
            .verified_aliases
            .contains_key(&StorageKey::Hardware(hw_upg)),
        "provisional -> verified upgrade must persist save_verified_alias"
    );
    coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-prov-upgrade"),
            route_caps: RouteCapabilities::default(),
            display_name: Some("PassiveScan".into()),
            hardware_key: None,
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    let upg_snap = coord
        .snapshot()
        .devices
        .into_iter()
        .find(|d| d.device_id == prov_dev)
        .unwrap();
    assert!(
        upg_snap.routes[0].verified,
        "passive refresh without conflict must not downgrade verified route"
    );

    let ro_caller = CallerId::new("ro");
    let j_ro = coord
        .submit_job(
            0,
            ro_caller.clone(),
            CallerPermissions {
                allow_mutate: false,
                ..CallerPermissions::default()
            },
            dev,
            RouteSelection::Automatic,
            JobSpec::Compound {
                steps: vec![CompoundStep::AwaitNextStep],
            },
        )
        .unwrap();
    let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let (r_id, g1) = find_connect(&eff);
    let h1 = ConnectionHandle(401);
    coord
        .step_turn(
            1,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: r_id,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert_eq!(
        coord.resume_compound_step(
            2,
            &ro_caller,
            j_ro,
            Some(CompoundStep::UploadImage(upload_spec(vec![1; 8], false))),
        ),
        Err(ResumeStepError::Rejected(RejectReason::PermissionDenied))
    );
    coord
        .resume_compound_step(2, &ro_caller, j_ro, None)
        .unwrap();
    coord.step_turn(2, None, &mut auth).effects.into_vec();

    // Byte-cap enforcement in resume_compound_step for mutating caller.
    let rw_caller = CallerId::new("rw");
    let j_rw = coord
        .submit_job(
            3,
            rw_caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::Compound {
                steps: vec![CompoundStep::AwaitNextStep],
            },
        )
        .unwrap();
    coord.step_turn(3, None, &mut auth).effects.into_vec();
    assert_eq!(
        coord.resume_compound_step(
            4,
            &rw_caller,
            j_rw,
            Some(CompoundStep::UploadImage(upload_spec(vec![1; 64], false))),
        ),
        Err(ResumeStepError::Rejected(RejectReason::DeviceBytesExceeded))
    );
    coord
        .resume_compound_step(4, &rw_caller, j_rw, None)
        .unwrap();
    coord.step_turn(4, None, &mut auth).effects.into_vec();

    // 2. Alias migration while provisional ReadConfig is active + queued (#2: no panic, queue migrates).
    let prov_active = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-migrating-live"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: None,
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    let j_live = coord
        .submit_job(
            5,
            rw_caller.clone(),
            CallerPermissions::default(),
            prov_active,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let j_migrated_queued = coord
        .submit_job(
            5,
            rw_caller.clone(),
            CallerPermissions::default(),
            prov_active,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    coord.step_turn(5, None, &mut auth).effects.into_vec();
    // Reconcile `ble-migrating-live` onto `dev` (which owns `hw`) mid-connection!
    let merged = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-migrating-live"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    assert_eq!(merged, dev);
    let eff = coord.step_turn(6, None, &mut auth).effects.into_vec();
    assert!(matches!(
        coord.lookup_result(6, &rw_caller, j_live),
        ResultLookup::Completed(TerminalOutcome::Disconnected { .. })
    ));
    // Queued job migrated to `dev` and immediately started on `dev`'s live connection `h1`!
    assert!(eff
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::Transmit { device_id, .. } if *device_id == dev)));
    let w_mig = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            7,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w_mig,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    coord
        .step_turn(
            8,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: vec![wire::RESP_NACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0],
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord.lookup_result(8, &rw_caller, j_migrated_queued),
        ResultLookup::Completed(TerminalOutcome::Completed(_))
    ));

    // 3. Uncompressed Pipe automatic-END without host CMD_PIPE_WRITE_END (#3).
    let j_auto = coord
        .submit_job(
            9,
            rw_caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(UploadImageSpec {
                prefer_compression: false,
                ..upload_spec(vec![0xAB; 16], false)
            }),
        )
        .unwrap();
    let eff = coord.step_turn(9, None, &mut auth).effects.into_vec();
    let w_start = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            10,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w_start,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let eff = coord
        .step_turn(
            11,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: pipe_start_ack_le(64),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_data = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            12,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w_data,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    // Firmware auto-commits at total_size and sends END ACK directly (no SACK, no host END)!
    let eff = coord
        .step_turn(
            13,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: pipe_end_ack(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(
        !eff.iter()
            .any(|e| matches!(e, CoordinatorEffect::Disconnect { .. })),
        "auto-END must transition to AwaitingRefresh without WrongPhase failure"
    );
    coord
        .step_turn(
            14,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: pipe_refresh_complete(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord.lookup_result(14, &rw_caller, j_auto),
        ResultLookup::Completed(TerminalOutcome::Completed(_))
    ));

    // 4. StaleEtag NACK invalidates PartialState (#6).
    let mut seeded_ps = od_proto::drive_modes::PartialState::new();
    seeded_ps.record_full_refresh(Some(0x1111_2222));
    coord.storage_mut().save_partial_state(
        &StorageKey::Hardware(HardwareKey::Serial("R4-2".into())),
        seeded_ps,
    );
    let dev_etag = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.4.4.4"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(HardwareKey::Serial("R4-2".into())),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    coord.set_transfer_capabilities(
        dev_etag,
        TransferCapabilities {
            supports_pipe: true,
            supports_compression: true,
            supports_partial: true,
            is_1bpp: true,
        },
    );
    let j_partial = coord
        .submit_job(
            15,
            rw_caller.clone(),
            CallerPermissions::default(),
            dev_etag,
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
                new_etag: Some(0x3333_4444),
                refresh_mode: UploadRefreshMode::Partial,
                prefer_compression: true,
                require_auth: false,
                security: DirectSecurity::Plaintext,
                drive_mode: None,
            }),
        )
        .unwrap();
    let eff = coord.step_turn(15, None, &mut auth).effects.into_vec();
    let (r_e, g_e) = find_connect(&eff);
    let h_e = ConnectionHandle(402);
    let eff = coord
        .step_turn(
            16,
            Some(CoordinatorEvent::Connected {
                device_id: dev_etag,
                route_id: r_e,
                handle: h_e,
                generation: g_e,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_ps = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            17,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev_etag,
                handle: h_e,
                generation: g_e,
                write_id: w_ps,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    // Send Pipe START NACK with OD_ERR_PIPE_START_ETAG_MISMATCH.
    coord
        .step_turn(
            18,
            Some(CoordinatorEvent::Notification {
                device_id: dev_etag,
                handle: h_e,
                generation: g_e,
                frame: vec![
                    wire::RESP_NACK as u8,
                    wire::CMD_PIPE_WRITE_START as u8,
                    wire::OD_ERR_PIPE_START_ETAG_MISMATCH as u8,
                    0,
                ],
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    coord
        .step_turn(
            19,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev_etag,
                handle: h_e,
                generation: g_e,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert_eq!(
        coord.lookup_result(19, &rw_caller, j_partial),
        ResultLookup::Completed(TerminalOutcome::Failed {
            reason: FailureReason::StaleEtag,
            outcome_uncertain: false,
            chosen_route: Some(RouteId(4)),
            attempted_routes: Vec::new()
        })
    );
    let etag_snap = coord
        .snapshot()
        .devices
        .into_iter()
        .find(|d| d.device_id == dev_etag)
        .unwrap();
    assert_eq!(etag_snap.partial_state.displayed_etag(), None);
    assert_eq!(
        etag_snap.partial_state.last_invalidation(),
        Some(InvalidationReason::StaleEtag)
    );

    // 5. PlannedReconnect: reboot_timeout_ms (45s) is not clobbered by connect_timeout_ms (10s).
    coord
        .step_turn(
            21,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    let j_reboot = coord
        .submit_job(
            100,
            rw_caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::Compound {
                steps: vec![CompoundStep::PlannedReconnect {
                    new_route: None,
                    verify_identity: false,
                }],
            },
        )
        .unwrap();
    let eff = coord.step_turn(100, None, &mut auth).effects.into_vec();
    let (r_rb, g_rb1) = find_connect(&eff);
    let h_rb = ConnectionHandle(403);
    coord
        .step_turn(
            101,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: r_rb,
                handle: h_rb,
                generation: g_rb1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let eff = coord
        .step_turn(
            102,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev,
                handle: h_rb,
                generation: g_rb1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let g_rb2 = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Connect { generation, .. } => Some(*generation),
            _ => None,
        })
        .unwrap();
    // 20,000 ms into reboot (> 10s connect_timeout_ms, < 45s reboot_timeout_ms): still Pending!
    assert!(coord.poll_timers(20_101).is_empty());
    assert_eq!(
        coord.lookup_result(20_101, &rw_caller, j_reboot),
        ResultLookup::Pending
    );
    // Reconnect at t=25_000 succeeds!
    coord
        .step_turn(
            25_000,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: r_rb,
                handle: h_rb,
                generation: g_rb2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord.lookup_result(25_000, &rw_caller, j_reboot),
        ResultLookup::Completed(TerminalOutcome::Completed(_))
    ));

    // 6. Synchronous ensure_auth failure retires link AND advances queued successor (#8).
    let mut fail_auth = FakeAuthenticator {
        immediate_outcome: Some(AuthOutcome::Failed("bad key".into())),
        started_requests: Vec::new(),
    };
    let j_sync_fail = coord
        .submit_job(
            25_001,
            rw_caller.clone(),
            CallerPermissions {
                require_auth: true,
                ..CallerPermissions::default()
            },
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let j_successor = coord
        .submit_job(
            25_001,
            rw_caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let eff = coord
        .step_turn(25_001, None, &mut fail_auth)
        .effects
        .into_vec();
    assert!(eff
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::Disconnect { handle, .. } if *handle == h_rb)));
    let eff = coord
        .step_turn(
            25_002,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev,
                handle: h_rb,
                generation: g_rb2,
            }),
            &mut fail_auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord.lookup_result(25_002, &rw_caller, j_sync_fail),
        ResultLookup::Completed(TerminalOutcome::Failed {
            reason: FailureReason::AuthFailed(_),
            ..
        })
    ));
    assert!(
        eff.iter()
            .any(|e| matches!(e, CoordinatorEffect::Connect { .. })),
        "queued successor must immediately advance after auth failure teardown"
    );
    assert_eq!(
        coord.lookup_result(25_002, &rw_caller, j_successor),
        ResultLookup::Pending
    );
}

#[test]
fn stateful_random_action_fuzzer_upholds_all_invariants() {
    use od_host::coordinator::ports::AuthOutcome;
    use od_host::coordinator::types::{
        ConnectFailureKind, ConnectionGeneration, ConnectionStateSnapshot, RouteId, WriteId,
    };
    use od_proto::drive_modes::PartialRect;
    use std::collections::HashMap;

    struct Rng(u64);
    impl Rng {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
        fn gen_usize(&mut self, bound: usize) -> usize {
            if bound == 0 {
                0
            } else {
                (self.next_u64() as usize) % bound
            }
        }
        fn gen_bool(&mut self) -> bool {
            (self.next_u64() & 1) != 0
        }
    }

    #[derive(Clone)]
    struct LiveConn {
        device_id: od_host::coordinator::types::DeviceId,
        route_id: RouteId,
        generation: ConnectionGeneration,
        handle: Option<ConnectionHandle>,
        writes: Vec<(WriteId, Vec<u8>)>,
        auth_req: Option<od_host::coordinator::types::AuthRequestId>,
        last_completed_opcode: Option<u8>,
    }

    let mut witness_completed = false;
    let mut witness_stale_or_rejected = false;
    let mut witness_recovery = false;
    let mut witness_two_tags = false;
    let mut witness_queue_handoff = false;

    for seed in 1..=256u64 {
        let mut rng = Rng(seed);
        let cfg = CoordinatorConfig {
            max_queued_jobs_per_device: 3,
            max_global_jobs: 5,
            max_retained_bytes_per_device: 96,
            max_global_retained_bytes: 160,
            max_completed_results: 4,
            completed_result_ttl_ms: 200,
            connect_timeout_ms: 50,
            auth_timeout_ms: 50,
            write_timeout_ms: 40,
            upload_inactivity_timeout_ms: 120,
            pipe_ack_retry_timeout_ms: 30,
            refresh_timeout_ms: 80,
            reservation_idle_timeout_ms: 60,
            reboot_timeout_ms: 150,
            recovery_timeout_ms: 70,
            cleanup_timeout_ms: 30,
            max_pending_early_notifications: 4,
            max_compound_steps: 4,
            max_concurrent_pipe_writes: 3,
            ..CoordinatorConfig::default()
        };
        let mut coord = Coordinator::new(cfg, MemoryStorage::default());
        let mut auth = if rng.gen_bool() {
            FakeAuthenticator::deferred()
        } else {
            FakeAuthenticator::always_succeed(Some(500))
        };

        let mut now_ms = 10u64;
        let mut known_devices = Vec::new();
        let mut submitted_jobs: Vec<(JobId, CallerId)> = Vec::new();
        let mut seen_terminals: HashMap<JobId, TerminalOutcome> = HashMap::new();
        let mut live_conns: Vec<LiveConn> = Vec::new();

        let record_effects = |effects: &[CoordinatorEffect],
                              seen: &mut HashMap<JobId, TerminalOutcome>,
                              conns: &mut Vec<LiveConn>| {
            for e in effects {
                match e {
                    CoordinatorEffect::JobTerminal { job_id, outcome } => {
                        let prev = seen.insert(*job_id, outcome.clone());
                        assert!(
                            prev.is_none(),
                            "seed {seed}: JobId {job_id:?} emitted JobTerminal twice!"
                        );
                    }
                    CoordinatorEffect::Connect {
                        device_id,
                        route_id,
                        generation,
                        ..
                    } => {
                        conns.push(LiveConn {
                            device_id: *device_id,
                            route_id: *route_id,
                            generation: *generation,
                            handle: None,
                            writes: Vec::new(),
                            auth_req: None,
                            last_completed_opcode: None,
                        });
                    }
                    CoordinatorEffect::Transmit {
                        device_id,
                        handle,
                        generation,
                        write_id,
                        frame,
                    } => {
                        if let Some(c) = conns.iter_mut().find(|c| {
                            c.device_id == *device_id
                                && c.generation == *generation
                                && c.handle == Some(*handle)
                        }) {
                            c.writes.push((*write_id, frame.clone()));
                        }
                    }
                    CoordinatorEffect::StartAuth {
                        device_id,
                        generation,
                        request_id,
                    } => {
                        if let Some(c) = conns
                            .iter_mut()
                            .find(|c| c.device_id == *device_id && c.generation == *generation)
                        {
                            c.auth_req = Some(*request_id);
                        }
                    }
                    CoordinatorEffect::CancelConnect {
                        device_id,
                        generation,
                    } => {
                        conns.retain(|c| {
                            !(c.device_id == *device_id && c.generation == *generation)
                        });
                    }
                    _ => {}
                }
            }
            if conns.len() > 16 {
                conns.drain(0..conns.len() - 16);
            }
        };

        let mut waiting = HashMap::new();
        for _step in 0..100 {
            let action = rng.gen_usize(10);
            match action {
                0 | 1 => {
                    // IngestDiscovery: provisional, keyed, passive refresh, conflict, or alias merge.
                    let routes = [
                        ble_route("f-ble-0"),
                        ble_route("f-ble-1"),
                        lan_route("10.77.0.1"),
                        RouteKind::WebBridge {
                            endpoint: "wss://fuzz.local".into(),
                        },
                    ];
                    let rkind = routes[rng.gen_usize(routes.len())].clone();
                    let hw = match rng.gen_usize(4) {
                        0 => None,
                        1 => Some(HardwareKey::Serial("FZ-A".into())),
                        2 => Some(HardwareKey::Serial("FZ-B".into())),
                        _ => Some(HardwareKey::MacAddress([9, 8, 7, 6, 5, 4])),
                    };
                    let target = match rng.gen_usize(3) {
                        0 => None,
                        1 => Some(FirmwareTarget::Esp32),
                        _ => Some(FirmwareTarget::Nrf52840),
                    };
                    let panel = if rng.gen_bool() {
                        Some((296, 128))
                    } else {
                        None
                    };
                    let caps = RouteCapabilities {
                        max_payload: [3, 24, 64, 244][rng.gen_usize(4)],
                        write_mode: if rng.gen_bool() {
                            WriteMode::WithResponse
                        } else {
                            WriteMode::WithoutResponse
                        },
                        supports_ordered_drain: rng.gen_bool(),
                        supports_encryption: rng.gen_bool(),
                        browser_caps: None,
                    };
                    if let Ok(id) = coord.ingest_discovery(DiscoveryObservation {
                        route_kind: rkind,
                        route_caps: caps,
                        display_name: Some("SameName".into()),
                        hardware_key: hw,
                        target_hint: target,
                        panel_hint: panel,
                        payload: DiscoveryPayload::None,
                    }) {
                        if !known_devices.contains(&id) {
                            known_devices.push(id);
                        }
                        let hk = coord.drain_housekeeping_effects();
                        record_effects(&hk, &mut seen_terminals, &mut live_conns);
                    }
                }
                2 => {
                    // SubmitJob across varied callers, permissions, routes, and specs.
                    if !known_devices.is_empty() {
                        let dev = known_devices[rng.gen_usize(known_devices.len())];
                        let caller = CallerId::new(["c0", "c1", "c2"][rng.gen_usize(3)]);
                        let perms = CallerPermissions {
                            allow_ble: rng.gen_usize(4) != 0,
                            allow_lan: rng.gen_usize(4) != 0,
                            allow_mutate: rng.gen_usize(3) != 0,
                            require_auth: rng.gen_bool(),
                        };
                        let route_sel = if rng.gen_bool() {
                            RouteSelection::Automatic
                        } else {
                            RouteSelection::Explicit(RouteId((rng.gen_usize(5) + 1) as u64))
                        };
                        let mk_upload = |rng: &mut Rng| {
                            let len = [8, 24, 48, 80][rng.gen_usize(4)];
                            let partial = rng.gen_usize(4) == 0;
                            UploadImageSpec {
                                frame_bytes: vec![0x5C; len],
                                width: 8,
                                height: 8,
                                want_partial: partial,
                                partial_rect: partial.then_some(PartialRect {
                                    x: 0,
                                    y: 0,
                                    w: 8,
                                    h: 8,
                                }),
                                new_etag: if rng.gen_bool() {
                                    Some(0xABCD_0001)
                                } else {
                                    None
                                },
                                refresh_mode: UploadRefreshMode::Full,
                                prefer_compression: rng.gen_bool(),
                                require_auth: rng.gen_bool(),
                                security: if rng.gen_usize(4) == 0 {
                                    DirectSecurity::Encrypted
                                } else {
                                    DirectSecurity::Plaintext
                                },
                                drive_mode: None,
                            }
                        };
                        let spec = match rng.gen_usize(6) {
                            0 => JobSpec::ReadConfig,
                            1 => JobSpec::ReadIdent,
                            2 => JobSpec::ReconcileState,
                            3 => JobSpec::UploadImage(mk_upload(&mut rng)),
                            _ => {
                                let count = rng.gen_usize(3) + 1;
                                let mut steps = Vec::with_capacity(count);
                                for _ in 0..count {
                                    steps.push(match rng.gen_usize(6) {
                                        0 => CompoundStep::ReadConfig,
                                        1 => CompoundStep::ReadIdent,
                                        2 => CompoundStep::AwaitNextStep,
                                        3 => CompoundStep::VerifyOrRecover {
                                            label: "chk".into(),
                                        },
                                        4 => CompoundStep::PlannedReconnect {
                                            new_route: if rng.gen_bool() {
                                                None
                                            } else {
                                                Some(lan_route("10.77.0.9"))
                                            },
                                            verify_identity: rng.gen_bool(),
                                        },
                                        _ => CompoundStep::UploadImage(mk_upload(&mut rng)),
                                    });
                                }
                                JobSpec::Compound { steps }
                            }
                        };
                        if let Ok(jid) =
                            coord.submit_job(now_ms, caller.clone(), perms, dev, route_sel, spec)
                        {
                            submitted_jobs.push((jid, caller));
                        }
                    }
                }
                3 => {
                    // ResumeCompoundStep (including adversarial smuggling attempts).
                    if !submitted_jobs.is_empty() {
                        let (jid, _) = &submitted_jobs[rng.gen_usize(submitted_jobs.len())];
                        let caller = CallerId::new(["c0", "c1", "c2"][rng.gen_usize(3)]);
                        let next = match rng.gen_usize(4) {
                            0 => None,
                            1 => Some(CompoundStep::ReadIdent),
                            2 => Some(CompoundStep::UploadImage(upload_spec(vec![9; 24], false))),
                            _ => Some(CompoundStep::UploadImage(upload_spec(vec![9; 120], true))),
                        };
                        let _ = coord.resume_compound_step(now_ms, &caller, *jid, next);
                    }
                }
                4 => {
                    // CancelJob (authorized or unauthorized).
                    if !submitted_jobs.is_empty() {
                        let (jid, _) = &submitted_jobs[rng.gen_usize(submitted_jobs.len())];
                        let caller = CallerId::new(["c0", "c1", "c2"][rng.gen_usize(3)]);
                        if let Ok(eff) = coord.cancel_job(now_ms, &caller, *jid) {
                            record_effects(&eff, &mut seen_terminals, &mut live_conns);
                        }
                    }
                }
                5 => {
                    // Clear conflicts & toggle transfer caps.
                    if !known_devices.is_empty() {
                        let dev = known_devices[rng.gen_usize(known_devices.len())];
                        if rng.gen_bool() {
                            coord.clear_provisional_conflicts(dev);
                        } else {
                            coord.set_transfer_capabilities(
                                dev,
                                TransferCapabilities {
                                    supports_pipe: rng.gen_bool(),
                                    supports_compression: rng.gen_bool(),
                                    supports_partial: rng.gen_bool(),
                                    is_1bpp: rng.gen_bool(),
                                },
                            );
                        }
                    }
                }
                6 => {
                    // Advance time (including exact deadline ties) + poll.
                    match rng.gen_usize(4) {
                        0 => {}
                        1 => {
                            if let Some(dl) = coord.next_deadline() {
                                if dl > now_ms {
                                    now_ms = dl - 1;
                                }
                            }
                        }
                        2 => {
                            if let Some(dl) = coord.next_deadline() {
                                now_ms = now_ms.max(dl);
                            }
                        }
                        _ => {
                            now_ms = now_ms.saturating_add((rng.gen_usize(80) + 1) as u64);
                        }
                    }
                    let eff = coord.step_turn(now_ms, None, &mut auth).effects.into_vec();
                    record_effects(&eff, &mut seen_terminals, &mut live_conns);

                    // Post-poll no-stranded-queue oracle!
                    for d in coord.snapshot().devices {
                        if d.active_job.is_none() && d.queued_jobs > 0 {
                            assert_eq!(
                                d.connection,
                                ConnectionStateSnapshot::CleaningUp,
                                "seed {seed}: device {:?} has {} queued jobs stranded while {:?}",
                                d.device_id,
                                d.queued_jobs,
                                d.connection
                            );
                        }
                    }
                }
                _ => {
                    // Deliver genuine or stale/reused-handle CoordinatorEvents!
                    if !live_conns.is_empty() {
                        let idx = rng.gen_usize(live_conns.len());
                        let mut c = live_conns[idx].clone();
                        // Reuse numeric handles `[1, 2]` deliberately to stress generation isolation.
                        let handle = c
                            .handle
                            .unwrap_or_else(|| ConnectionHandle((rng.gen_usize(2) + 1) as u64));
                        let ev = match rng.gen_usize(10) {
                            0 => {
                                c.handle = Some(handle);
                                live_conns[idx].handle = Some(handle);
                                CoordinatorEvent::Connected {
                                    device_id: c.device_id,
                                    route_id: c.route_id,
                                    handle,
                                    generation: c.generation,
                                }
                            }
                            1 => {
                                let kinds = [
                                    ConnectFailureKind::Transport,
                                    ConnectFailureKind::Subscription,
                                    ConnectFailureKind::PermissionDenied,
                                    ConnectFailureKind::AuthFailed,
                                    ConnectFailureKind::IdentityMismatch,
                                ];
                                CoordinatorEvent::ConnectFailed {
                                    device_id: c.device_id,
                                    route_id: c.route_id,
                                    generation: c.generation,
                                    kind: kinds[rng.gen_usize(kinds.len())],
                                    reason: "fuzz".into(),
                                }
                            }
                            2 | 3 if !c.writes.is_empty() => {
                                let w_idx = rng.gen_usize(c.writes.len());
                                let (wid, w_frame) = live_conns[idx].writes.remove(w_idx);
                                if rng.gen_usize(5) == 0 {
                                    CoordinatorEvent::WriteFailed {
                                        device_id: c.device_id,
                                        handle,
                                        generation: c.generation,
                                        write_id: wid,
                                        reason: "tx err".into(),
                                    }
                                } else {
                                    live_conns[idx].last_completed_opcode = w_frame.get(1).copied();
                                    CoordinatorEvent::WriteCompleted {
                                        device_id: c.device_id,
                                        handle,
                                        generation: c.generation,
                                        write_id: wid,
                                    }
                                }
                            }
                            4..=6 => {
                                let frames: [Vec<u8>; 11] = [
                                    vec![wire::RESP_NACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0],
                                    b"\x00\x46\x09\x05\x01\x34\x12\x28\x01\x80\x00\x02".to_vec(),
                                    pipe_start_ack_le(48),
                                    pipe_sack_le(0, u32::MAX),
                                    pipe_end_ack(),
                                    pipe_refresh_complete(),
                                    vec![
                                        wire::RESP_NACK as u8,
                                        wire::CMD_PIPE_WRITE_START as u8,
                                        wire::OD_ERR_PIPE_START_ETAG_MISMATCH as u8,
                                        0,
                                    ],
                                    vec![0x00, wire::CMD_DIRECT_WRITE_START as u8],
                                    vec![0x00, wire::CMD_DIRECT_WRITE_DATA as u8],
                                    vec![0x00, wire::CMD_DIRECT_WRITE_END as u8],
                                    vec![
                                        wire::RESP_ACK as u8,
                                        wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
                                    ],
                                ];
                                let frame = if live_conns[idx].writes.is_empty() && rng.gen_bool() {
                                    match live_conns[idx].last_completed_opcode {
                                        Some(op) if op == wire::CMD_CONFIG_READ as u8 => {
                                            valid_flex_config_chunk()
                                        }
                                        Some(op) if op == wire::CMD_READ_IDENT as u8 => {
                                            b"\x00\x46\x09\x05\x01\x34\x12\x28\x01\x80\x00\x02"
                                                .to_vec()
                                        }
                                        _ => valid_flex_config_chunk(),
                                    }
                                } else {
                                    frames[rng.gen_usize(frames.len())].clone()
                                };
                                CoordinatorEvent::Notification {
                                    device_id: c.device_id,
                                    handle,
                                    generation: c.generation,
                                    frame,
                                }
                            }
                            7 => {
                                let req = c
                                    .auth_req
                                    .unwrap_or(od_host::coordinator::types::AuthRequestId(1));
                                let out = match rng.gen_usize(3) {
                                    0 => AuthOutcome::Authenticated {
                                        expires_at: Some(now_ms + 40),
                                        session_tag: 7,
                                    },
                                    1 => AuthOutcome::Authenticated {
                                        expires_at: Some(now_ms),
                                        session_tag: 8,
                                    },
                                    _ => AuthOutcome::Failed("denied".into()),
                                };
                                CoordinatorEvent::AuthCompleted {
                                    device_id: c.device_id,
                                    generation: c.generation,
                                    request_id: req,
                                    outcome: out,
                                }
                            }
                            8 => {
                                if rng.gen_bool() {
                                    CoordinatorEvent::OrderedDrainCompleted {
                                        device_id: c.device_id,
                                        handle,
                                        generation: c.generation,
                                        drain_token: od_host::coordinator::types::DrainToken(1),
                                    }
                                } else {
                                    CoordinatorEvent::ReceivePathRetired {
                                        device_id: c.device_id,
                                        handle,
                                        generation: c.generation,
                                    }
                                }
                            }
                            _ => CoordinatorEvent::Disconnected {
                                device_id: c.device_id,
                                handle,
                                generation: c.generation,
                            },
                        };
                        let remove_conn = matches!(
                            ev,
                            CoordinatorEvent::Disconnected { .. }
                                | CoordinatorEvent::ReceivePathRetired { .. }
                        );
                        let eff = coord
                            .step_turn(now_ms, Some(ev), &mut auth)
                            .effects
                            .into_vec();
                        if remove_conn {
                            live_conns.remove(idx);
                        }
                        record_effects(&eff, &mut seen_terminals, &mut live_conns);
                    }
                }
            }

            // Explicit invariant + result-lookup monotonicity check at every step!
            coord.debug_check_invariants();
            assert_eq!(
                coord.lookup_result(now_ms, &CallerId::new("fuzz"), JobId(0)),
                ResultLookup::Unknown
            );
            assert_eq!(
                coord.lookup_result(now_ms, &CallerId::new("fuzz"), JobId(u64::MAX)),
                ResultLookup::Unknown
            );
            // Independent ShadowLedger checks: terminal count <= 1 per job, owner isolation,
            // and 5 reachability witnesses across the 256-seed suite.
            let snap = coord.snapshot();
            witness_two_tags |= snap
                .devices
                .iter()
                .filter(|d| d.active_job.is_some())
                .count()
                >= 2;
            for device in &snap.devices {
                if let Some(current) = device.active_job {
                    if let Some(previous) = waiting.get(&device.device_id) {
                        witness_queue_handoff |=
                            current != *previous && seen_terminals.contains_key(previous);
                    }
                    if device.queued_jobs > 0 {
                        waiting.insert(device.device_id, current);
                    } else {
                        waiting.remove(&device.device_id);
                    }
                } else if device.queued_jobs == 0 {
                    waiting.remove(&device.device_id);
                }
            }
            if snap.devices.iter().any(|d| d.needs_reconciliation) {
                witness_recovery = true;
            }
            for outcome in seen_terminals.values() {
                if matches!(outcome, TerminalOutcome::Completed(_)) {
                    witness_completed = true;
                }
                if matches!(
                    outcome,
                    TerminalOutcome::Rejected(_) | TerminalOutcome::Cancelled { .. }
                ) {
                    witness_stale_or_rejected = true;
                }
            }
            for (jid, j_caller) in &submitted_jobs {
                let wrong_caller = CallerId::new("intruder-ledger");
                let res = coord.lookup_result(now_ms, j_caller, *jid);
                if res != ResultLookup::Expired {
                    assert_eq!(
                        coord.lookup_result(now_ms, &wrong_caller, *jid),
                        ResultLookup::Unauthorized,
                        "seed {seed}: ShadowLedger caller isolation violated for {jid:?}"
                    );
                }
                assert_ne!(
                    res,
                    ResultLookup::Unknown,
                    "seed {seed}: allocated JobId {jid:?} returned Unknown"
                );
                if let Some(expected) = seen_terminals.get(jid) {
                    match res {
                        ResultLookup::Completed(ref got) => assert_eq!(got, expected),
                        ResultLookup::Expired => {}
                        other => {
                            panic!("seed {seed}: terminal JobId {jid:?} regressed to {other:?}")
                        }
                    }
                } else {
                    assert_eq!(
                        res,
                        ResultLookup::Pending,
                        "seed {seed}: non-terminal JobId {jid:?} was {res:?}"
                    );
                }
            }
        }
    }
    assert!(witness_completed, "fuzzer must witness Completed outcome");
    assert!(
        witness_stale_or_rejected,
        "fuzzer must witness Rejected/Cancelled"
    );
    assert!(witness_recovery, "fuzzer must witness needs_reconciliation");
    assert!(
        witness_two_tags,
        "fuzzer must witness >=2 simultaneous tags"
    );
    assert!(witness_queue_handoff, "fuzzer must witness queued handoff");
}

#[test]
fn round5_regressions_reconnect_retry_recovery_barriers_alias_clock_explicit_route_and_direct_early_refusal(
) {
    use od_host::coordinator::ports::StorageKey;
    use od_host::coordinator::types::ConnectFailureKind;

    let caller = CallerId("r5".into());

    // -------------------------------------------------------------------------
    // Bugs A & B: PlannedReconnect transient ConnectFailed retries on the planned
    // route within reboot_timeout_ms (no fallback to BLE, no premature failure),
    // and both Reboot and Recovery timeouts enforce needs_reconciliation + RecoveryRecord.
    // -------------------------------------------------------------------------
    {
        let mut coord = Coordinator::new(
            CoordinatorConfig {
                connect_timeout_ms: 100,
                reboot_timeout_ms: 500,
                recovery_timeout_ms: 150,
                ..CoordinatorConfig::default()
            },
            MemoryStorage::default(),
        );
        let mut auth = FakeAuthenticator::always_succeed(None);
        let hw = HardwareKey::MacAddress([0x51, 0x52, 0x53, 0x54, 0x55, 0x56]);
        let dev = coord
            .ingest_discovery_at(
                10,
                DiscoveryObservation {
                    route_kind: lan_route("10.5.0.1"),
                    route_caps: RouteCapabilities::default(),
                    display_name: Some("R5".into()),
                    hardware_key: Some(hw.clone()),
                    target_hint: Some(FirmwareTarget::Esp32),
                    panel_hint: Some((8, 8)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        coord
            .ingest_discovery_at(
                10,
                DiscoveryObservation {
                    route_kind: ble_route("ble-r5"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(hw.clone()),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        let snap = coord.snapshot();
        let lan_rid = snap.devices[0]
            .routes
            .iter()
            .find(|r| r.kind.is_lan_like())
            .unwrap()
            .route_id;

        // 1) Transient ConnectFailed during PlannedReconnect retries LAN and succeeds before reboot_deadline.
        let j_retry = coord
            .submit_job(
                10,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::Compound {
                    steps: vec![CompoundStep::PlannedReconnect {
                        new_route: None,
                        verify_identity: false,
                    }],
                },
            )
            .unwrap();
        let eff = coord.step_turn(10, None, &mut auth).effects.into_vec();
        let g1 = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Connect {
                    route_id,
                    generation,
                    ..
                } => {
                    assert_eq!(*route_id, lan_rid);
                    Some(*generation)
                }
                _ => None,
            })
            .unwrap();
        let h1 = ConnectionHandle(901);
        coord
            .step_turn(
                20,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: lan_rid,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        // Disconnect enters PlannedReconnect (reboot_deadline = 20 + 500 = 520) and issues Connect on LAN.
        let eff = coord
            .step_turn(
                30,
                Some(CoordinatorEvent::Disconnected {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let g2 = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Connect {
                    route_id,
                    generation,
                    ..
                } => {
                    assert_eq!(*route_id, lan_rid);
                    Some(*generation)
                }
                _ => None,
            })
            .unwrap();

        // Tag is still rebooting at t=50 -> ECONNREFUSED (Transport). Must NOT fail or fall back to BLE!
        let eff = coord
            .step_turn(
                50,
                Some(CoordinatorEvent::ConnectFailed {
                    device_id: dev,
                    route_id: lan_rid,
                    generation: g2,
                    kind: ConnectFailureKind::Transport,
                    reason: "ECONNREFUSED while rebooting".into(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(
            eff.is_empty(),
            "transient ConnectFailed during PlannedReconnect should stay pending without fallback: {eff:?}"
        );
        assert_eq!(
            coord.lookup_result(50, &caller, j_retry),
            ResultLookup::Pending
        );

        // Next poll at t=300 (past reconnect_retry_backoff_ms=250, before reboot_deadline=520) retries LAN!
        let eff = coord.step_turn(300, None, &mut auth).effects.into_vec();
        let g3 = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Connect {
                    route_id,
                    generation,
                    ..
                } => {
                    assert_eq!(*route_id, lan_rid, "must retry planned LAN route, not BLE");
                    Some(*generation)
                }
                _ => None,
            })
            .unwrap();
        let h3 = ConnectionHandle(903);
        let eff = coord
            .step_turn(
                250,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: lan_rid,
                    handle: h3,
                    generation: g3,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(eff.iter().any(|e| matches!(
            e,
            CoordinatorEffect::JobTerminal {
                job_id,
                outcome: TerminalOutcome::Completed(_),
            } if *job_id == j_retry
        )));

        // 2) PlannedReconnect expiring at reboot_deadline emits TimedOut { Reboot, outcome_uncertain: true },
        //    sets needs_reconciliation = true, and saves a RecoveryRecord under Hardware key.
        let j_reboot_exp = coord
            .submit_job(
                300,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::Compound {
                    steps: vec![CompoundStep::PlannedReconnect {
                        new_route: None,
                        verify_identity: false,
                    }],
                },
            )
            .unwrap();
        let _ = coord.step_turn(300, None, &mut auth).effects.into_vec(); // starts PlannedReconnect on connected h3, reboot_deadline = 800
        let eff = coord.step_turn(800, None, &mut auth).effects.into_vec();
        // Link was still Connected while awaiting Disconnect; retire_link_and_finish starts CleaningUp.
        assert!(eff
            .iter()
            .any(|e| matches!(e, CoordinatorEffect::RetireReceivePath { .. })));
        let eff = coord
            .step_turn(
                810,
                Some(CoordinatorEvent::ReceivePathRetired {
                    device_id: dev,
                    handle: h3,
                    generation: g3,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(eff.iter().any(|e| matches!(
            e,
            CoordinatorEffect::JobTerminal {
                job_id,
                outcome: TerminalOutcome::TimedOut {
                    phase: TimeoutPhase::Reboot,
                    outcome_uncertain: true,
        ..
                },
            } if *job_id == j_reboot_exp
        )));
        assert!(coord.snapshot().devices[0].needs_reconciliation);
        assert!(
            !coord
                .storage()
                .load_recovery_records(&StorageKey::Hardware(hw.clone()))
                .is_empty(),
            "Reboot timeout must persist RecoveryRecord"
        );
        assert_eq!(
            coord.submit_job(
                820,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![1; 16], false)),
            ),
            Err(RejectReason::NeedsReconciliation)
        );

        // 3) VerifyOrRecover timeout emits TimedOut { Recovery, outcome_uncertain: true } and
        //    preserves needs_reconciliation + RecoveryRecord.
        let j_rec_exp = coord
            .submit_job(
                900,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::Compound {
                    steps: vec![CompoundStep::VerifyOrRecover {
                        label: "post-reboot".into(),
                    }],
                },
            )
            .unwrap();
        let eff = coord.step_turn(900, None, &mut auth).effects.into_vec();
        let g4 = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Connect { generation, .. } => Some(*generation),
                _ => None,
            })
            .unwrap();
        let h4 = ConnectionHandle(904);
        let eff = coord
            .step_turn(
                910,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: lan_rid,
                    handle: h4,
                    generation: g4,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w4 = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        coord
            .step_turn(
                915,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h4,
                    generation: g4,
                    write_id: w4,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        // recovery_timeout_ms = 150 -> expires at 910 + 150 = 1060.
        let _ = coord.step_turn(1060, None, &mut auth).effects.into_vec();
        let eff = coord
            .step_turn(
                1065,
                Some(CoordinatorEvent::ReceivePathRetired {
                    device_id: dev,
                    handle: h4,
                    generation: g4,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(eff.iter().any(|e| matches!(
            e,
            CoordinatorEffect::JobTerminal {
                job_id,
                outcome: TerminalOutcome::TimedOut {
                    phase: TimeoutPhase::Recovery,
                    outcome_uncertain: true,
        ..
                },
            } if *job_id == j_rec_exp
        )));
        assert!(coord.snapshot().devices[0].needs_reconciliation);
        assert!(
            coord
                .storage()
                .load_recovery_records(&StorageKey::Hardware(hw))
                .len()
                >= 2
        );
    }

    // -------------------------------------------------------------------------
    // Bugs C & D: Alias migration at high monotonic clock (now_ms = 1_000_000 > TTL)
    // records accurate timestamps (no premature TTL expiry) AND preserves Explicit
    // BLE route selection instead of silently rewriting to Automatic (LAN).
    // -------------------------------------------------------------------------
    {
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let mut auth = FakeAuthenticator::always_succeed(None);
        let t_now = 1_000_000u64; // > default completed_result_ttl_ms (300_000)

        let prov_id = coord
            .ingest_discovery_at(
                t_now,
                DiscoveryObservation {
                    route_kind: ble_route("ble-explicit"),
                    route_caps: RouteCapabilities::default(),
                    display_name: Some("Dual".into()),
                    hardware_key: None,
                    target_hint: Some(FirmwareTarget::Esp32),
                    panel_hint: Some((8, 8)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        let ble_rid = coord.snapshot().devices[0].routes[0].route_id;

        let hw = HardwareKey::MacAddress([0x61, 0x62, 0x63, 0x64, 0x65, 0x66]);
        let canon_id = coord
            .ingest_discovery_at(
                t_now,
                DiscoveryObservation {
                    route_kind: lan_route("10.6.0.1"),
                    route_caps: RouteCapabilities::default(),
                    display_name: Some("Dual".into()),
                    hardware_key: Some(hw.clone()),
                    target_hint: Some(FirmwareTarget::Esp32),
                    panel_hint: Some((8, 8)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();

        // Active job on prov_id + queued job explicitly pinned to BLE ble_rid.
        let j_active = coord
            .submit_job(
                t_now,
                caller.clone(),
                CallerPermissions::default(),
                prov_id,
                RouteSelection::Explicit(ble_rid),
                JobSpec::ReadIdent,
            )
            .unwrap();
        let j_queued_ble = coord
            .submit_job(
                t_now,
                caller.clone(),
                CallerPermissions::default(),
                prov_id,
                RouteSelection::Explicit(ble_rid),
                JobSpec::ReadIdent,
            )
            .unwrap();
        let _ = coord.step_turn(t_now, None, &mut auth).effects.into_vec(); // starts j_active Connecting on ble_rid

        // Now rediscover ble-explicit with canon_id's hardware key at t_now + 100.
        let merged = coord
            .ingest_discovery_at(
                t_now + 100,
                DiscoveryObservation {
                    route_kind: ble_route("ble-explicit"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(hw),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        assert_eq!(merged, canon_id);

        // Bug C check: j_active must be Completed(Disconnected), NOT prematurely Expired!
        assert_eq!(
            coord.lookup_result(t_now + 100, &caller, j_active),
            ResultLookup::Completed(TerminalOutcome::Disconnected {
                outcome_uncertain: false,
                chosen_route: Some(RouteId(1)),
                attempted_routes: Vec::new()
            })
        );

        // Bug D check: j_queued_ble must connect over BLE (ble_rid), NOT LAN!
        let eff = coord
            .step_turn(t_now + 200, None, &mut auth)
            .effects
            .into_vec();
        let connected_route = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Connect {
                    device_id,
                    route_id,
                    route_kind,
                    ..
                } if *device_id == canon_id => Some((*route_id, route_kind.clone())),
                _ => None,
            })
            .expect("migrated explicit BLE job should issue Connect on canonical device");
        assert_eq!(connected_route.0, ble_rid);
        assert!(
            connected_route.1.is_ble(),
            "migrated explicit BLE job must NOT silently switch to LAN: {:?}",
            connected_route.1
        );
        assert_eq!(
            coord.lookup_result(t_now + 200, &caller, j_queued_ble),
            ResultLookup::Pending
        );
    }

    // -------------------------------------------------------------------------
    // Bug E: DirectUploadDriver receives early [0xFF, 0xFF] (CompressionRefused)
    // plus a trailing notification BEFORE WriteCompleted of compressed START;
    // draining stops at CompressionRefused so bare START is sent first and the
    // trailing notification is preserved until bare START's WriteCompleted.
    // -------------------------------------------------------------------------
    {
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let mut auth = FakeAuthenticator::always_succeed(None);
        let hw = HardwareKey::MacAddress([0x71, 0x72, 0x73, 0x74, 0x75, 0x76]);
        let dev = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: ble_route("ble-direct-early"),
                    route_caps: RouteCapabilities::default(),
                    display_name: Some("DirectEarly".into()),
                    hardware_key: Some(hw),
                    target_hint: Some(FirmwareTarget::Esp32),
                    panel_hint: Some((8, 8)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        coord.set_transfer_capabilities(
            dev,
            TransferCapabilities {
                supports_pipe: false,
                supports_compression: true,
                supports_partial: false,
                is_1bpp: false,
            },
        );
        let j = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0xAA; 8], false)),
            )
            .unwrap();
        let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
        let (rid, gen) = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Connect {
                    route_id,
                    generation,
                    ..
                } => Some((*route_id, *generation)),
                _ => None,
            })
            .unwrap();
        let h = ConnectionHandle(950);
        let eff = coord
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: h,
                    generation: gen,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_comp_start = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit {
                    write_id, frame, ..
                } => {
                    assert!(frame.len() > 2, "expected compressed START frame");
                    Some(*write_id)
                }
                _ => None,
            })
            .unwrap();

        // Buffer BOTH [0xFF, 0xFF] refusal AND a trailing bare-START ACK before WriteCompleted!
        coord
            .step_turn(
                2,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h,
                    generation: gen,
                    frame: vec![0xFF, 0xFF],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        coord
            .step_turn(
                3,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h,
                    generation: gen,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();

        // WriteCompleted for compressed START must process [0xFF, 0xFF], STOP draining,
        // and immediately transmit bare uncompressed START ([0x00, 0x70]).
        let eff = coord
            .step_turn(
                4,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h,
                    generation: gen,
                    write_id: w_comp_start,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_bare_start = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit {
                    write_id, frame, ..
                } => {
                    assert_eq!(frame, &vec![0x00, wire::CMD_DIRECT_WRITE_START as u8]);
                    Some(*write_id)
                }
                _ => None,
            })
            .expect("must transmit bare uncompressed START after refusal");

        // WriteCompleted for bare START must NOT drain the stale ACK buffered during the
        // refused compressed-START epoch (A3 causality).
        let eff = coord
            .step_turn(
                5,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h,
                    generation: gen,
                    write_id: w_bare_start,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let saw_data = eff.iter().any(|e| {
            matches!(
                e,
                CoordinatorEffect::Transmit { frame, .. }
                    if frame.starts_with(&[0x00, wire::CMD_DIRECT_WRITE_DATA as u8])
            )
        });
        assert!(
            !saw_data,
            "stale notification from compressed-START epoch must NOT authorize DATA after bare START: {eff:?}"
        );
        // Now a fresh ACK for bare START authorizes DATA!
        let eff = coord
            .step_turn(
                6,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h,
                    generation: gen,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(
            eff.iter().any(|e| matches!(
                e,
                CoordinatorEffect::Transmit { frame, .. }
                    if frame.starts_with(&[0x00, wire::CMD_DIRECT_WRITE_DATA as u8])
            )),
            "fresh bare-START ACK must trigger DATA transmit: {eff:?}"
        );
        assert_eq!(coord.lookup_result(6, &caller, j), ResultLookup::Pending);
    }
}

#[test]
fn native_adapter_future_waker_progress_stream_and_drop_clock_sync() {
    let drv = NativeCoordinatorDriver::new(
        CoordinatorConfig {
            cleanup_timeout_ms: 50,
            ..CoordinatorConfig::default()
        },
        MemoryStorage::default(),
        FakeAuthenticator::default(),
    );
    let dev = drv.with_coordinator(|c| {
        c.ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.88.0.1"),
            route_caps: RouteCapabilities::default(),
            display_name: Some("Native".into()),
            hardware_key: Some(HardwareKey::MacAddress([
                0x11, 0x10, 0x20, 0x30, 0x40, 0x50,
            ])),
            target_hint: Some(FirmwareTarget::Esp32),
            panel_hint: Some((8, 8)),
            payload: DiscoveryPayload::None,
        })
        .unwrap()
    });

    // 1. Future waker wakes on completion and NativeProgressStream delivers progress updates.
    let mut handle = drv
        .submit(
            0,
            CallerId::new("c1"),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let sub = drv
        .subscribe_progress(&CallerId::new("c1"), handle.job_id())
        .unwrap();

    let (fw, f_wakes) = counting_waker();
    let mut fcx = Context::from_waker(&fw);
    assert!(Pin::new(&mut handle).poll(&mut fcx).is_pending());

    let eff = drv.poll_driver(0);
    let (rid, gen1) = find_connect(&eff);
    let ch = ConnectionHandle(901);
    let eff = drv.handle_event(
        1,
        CoordinatorEvent::Connected {
            device_id: dev,
            route_id: rid,
            handle: ch,
            generation: gen1,
        },
    );
    let w_cfg = eff
        .iter()
        .find_map(|e| match *e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(write_id),
            _ => None,
        })
        .expect("expected ConfigRead Transmit");
    drv.handle_event(
        2,
        CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle: ch,
            generation: gen1,
            write_id: w_cfg,
        },
    );
    drv.handle_event(
        3,
        CoordinatorEvent::Notification {
            device_id: dev,
            handle: ch,
            generation: gen1,
            frame: vec![wire::RESP_NACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0],
        },
    );
    assert!(
        f_wakes.0.load(std::sync::atomic::Ordering::SeqCst) > 0,
        "NativeJobHandle future waker must be woken on completion"
    );
    let std::task::Poll::Ready(out) = Pin::new(&mut handle).poll(&mut fcx) else {
        panic!("expected Ready after completion");
    };
    assert!(matches!(out, TerminalOutcome::Completed(_)));
    let updates = sub.drain();
    assert!(
        updates.iter().any(|p| p.stage == JobStage::ReadingConfig),
        "expected ReadingConfig progress update, got {updates:?}"
    );
    drop(sub);

    // 2. Drop-triggered cancellation uses the coordinator clock updated via with_coordinator.
    let h2 = drv
        .submit(
            10,
            CallerId::new("c1"),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let eff = drv.poll_driver(10);
    assert!(eff
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::Transmit { .. })));
    // Advance coordinator's last_now_ms directly via with_coordinator (bypassing poll_driver).
    drv.with_coordinator(|c| {
        let _ = c.poll_timers(500);
    });
    // Dropping h2 while active must cancel at now_ms = 500 -> cleanup deadline = 550 (not 60).
    drop(h2);
    let drop_eff = drv.drain_pending_effects();
    assert!(
        drop_eff
            .iter()
            .any(|e| matches!(e, CoordinatorEffect::Disconnect { .. })),
        "dropping active handle must queue link teardown, got {drop_eff:?}"
    );
    assert_eq!(
        drv.with_coordinator(|c| c.next_deadline()),
        Some(550),
        "Drop cancellation must anchor cleanup deadline to coordinator.last_now_ms() (500 + 50)"
    );
}

#[test]
fn pass2_regressions_alias_reconcile_sync_queue_advance_registry_bijection_and_reconnect_guard() {
    use od_host::coordinator::identity::IdentityRegistry;
    use od_host::coordinator::types::DeviceId;

    // 1. IdentityRegistry::default() starts IDs at 1 and bind_hardware maintains a 1:1 bijection.
    let mut reg = IdentityRegistry::default();
    let d1 = reg.alloc_device_id().unwrap();
    let d2 = reg.alloc_device_id().unwrap();
    let r1 = reg.alloc_route_id().unwrap();
    assert_eq!(d1, DeviceId(1));
    assert_eq!(d2, DeviceId(2));
    assert_eq!(r1, RouteId(1));

    let hw_a = HardwareKey::Serial("BIJ-A".into());
    let hw_b = HardwareKey::Serial("BIJ-B".into());
    reg.bind_hardware(hw_a.clone(), d1);
    assert_eq!(reg.lookup_by_hardware(&hw_a), Some(d1));
    assert_eq!(reg.hardware_for_device(d1), Some(&hw_a));
    // Rebinding hw_a to d2 must evict d1's reverse entry.
    reg.bind_hardware(hw_a.clone(), d2);
    assert_eq!(reg.lookup_by_hardware(&hw_a), Some(d2));
    assert_eq!(reg.hardware_for_device(d1), None);
    assert_eq!(reg.hardware_for_device(d2), Some(&hw_a));
    // Rebinding d2 to hw_b must evict hw_a's forward entry.
    reg.bind_hardware(hw_b.clone(), d2);
    assert_eq!(reg.lookup_by_hardware(&hw_a), None);
    assert_eq!(reg.lookup_by_hardware(&hw_b), Some(d2));
    assert_eq!(reg.hardware_for_device(d2), Some(&hw_b));

    // 2. Alias merge with persisted provisional RecoveryRecord propagates needs_reconciliation
    //    and partial_state into the canonical device in memory (not only in storage).
    let mut storage = MemoryStorage::default();
    let mut prov_ps = od_proto::drive_modes::PartialState::default();
    prov_ps.record_full_refresh(Some(0xCAFE_BABE));
    // DeviceId(1) will be `canon`, DeviceId(2) will be `prov`.
    let prov_key = od_host::coordinator::ports::StorageKey::Provisional(DeviceId(2));
    storage.save_partial_state(&prov_key, prov_ps);
    storage.save_recovery_record(od_host::coordinator::ports::RecoveryRecord {
        job_id: JobId(99),
        key: prov_key,
        step_index: 0,
        obligation: od_host::coordinator::ports::RecoveryObligation::ValidateConfiguration,
        reason: "prior-crash".into(),
        recorded_at_ms: 1,
    });
    let mut coord = Coordinator::new(CoordinatorConfig::default(), storage);
    let mut auth = FakeAuthenticator::default();
    let caller = CallerId::new("c");

    let hw_merge = HardwareKey::MacAddress([0xAA, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let canon = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.99.0.1"),
            route_caps: RouteCapabilities::default(),
            display_name: Some("Canon".into()),
            hardware_key: Some(hw_merge.clone()),
            target_hint: Some(FirmwareTarget::Esp32),
            panel_hint: Some((8, 8)),
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    let prov = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("prov-ble-merge"),
            route_caps: RouteCapabilities::default(),
            display_name: Some("Prov".into()),
            hardware_key: None,
            target_hint: Some(FirmwareTarget::Esp32),
            panel_hint: Some((8, 8)),
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    assert_eq!(prov, DeviceId(2));
    assert_ne!(canon, prov);
    // Merge prov's BLE route into canon by revealing hw_merge!
    let merged = coord
        .ingest_discovery_at(
            8,
            DiscoveryObservation {
                route_kind: ble_route("prov-ble-merge"),
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(hw_merge),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    assert_eq!(merged, canon);
    let snap = coord.snapshot();
    let canon_snap = snap.devices.iter().find(|d| d.device_id == canon).unwrap();
    assert!(
        canon_snap.needs_reconciliation,
        "migrating provisional RecoveryRecord into canonical device must set needs_reconciliation in memory"
    );
    assert_eq!(
        canon_snap.partial_state, prov_ps,
        "migrating provisional RecoveryRecord into canonical device must sync partial_state in memory"
    );
    assert_eq!(
        coord.submit_job(
            9,
            caller.clone(),
            CallerPermissions::default(),
            canon,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(vec![0x66; 16], false)),
        ),
        Err(RejectReason::NeedsReconciliation)
    );

    // 3a. on_connect_failed finishing a job must immediately advance queued jobs in the same event.
    let mut coord2 = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let hw_adv = HardwareKey::Serial("ADV-QUEUE".into());
    let dev_adv = coord2
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.99.0.2"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw_adv.clone()),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    coord2
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("adv-ble"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw_adv.clone()),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    let lan_rid = coord2.snapshot().devices[0]
        .routes
        .iter()
        .find(|r| matches!(r.kind, RouteKind::Lan { .. }))
        .unwrap()
        .route_id;
    let j0 = coord2
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev_adv,
            RouteSelection::Explicit(lan_rid),
            JobSpec::ReadConfig,
        )
        .unwrap();
    let j1_doomed = coord2
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev_adv,
            RouteSelection::Explicit(lan_rid),
            JobSpec::ReadConfig,
        )
        .unwrap();
    let j2_ok = coord2
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev_adv,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let eff = coord2.step_turn(0, None, &mut auth).effects.into_vec();
    let (_, g0) = find_connect(&eff);
    // Downgrade LAN route below MIN_VIABLE_ROUTE_PAYLOAD (4) while j0 is connecting.
    coord2
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.99.0.2"),
            route_caps: RouteCapabilities {
                max_payload: 2,
                ..RouteCapabilities::default()
            },
            display_name: None,
            hardware_key: Some(hw_adv),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    // Fail j0's connect -> j1_doomed is rejected at dequeue (RouteUnavailable),
    // and j2_ok MUST immediately connect over BLE in the same event turn!
    let eff = coord2
        .step_turn(
            1,
            Some(CoordinatorEvent::ConnectFailed {
                device_id: dev_adv,
                route_id: lan_rid,
                generation: g0,
                kind: od_host::coordinator::types::ConnectFailureKind::Transport,
                reason: "down".into(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord2.lookup_result(1, &caller, j0),
        ResultLookup::Completed(TerminalOutcome::Failed { .. })
    ));
    assert_eq!(
        coord2.lookup_result(1, &caller, j1_doomed),
        ResultLookup::Completed(TerminalOutcome::Rejected(RejectReason::RouteUnavailable))
    );
    assert_eq!(
        coord2.lookup_result(1, &caller, j2_ok),
        ResultLookup::Pending
    );
    assert!(
        eff.iter().any(|e| matches!(
            e,
            CoordinatorEffect::Connect {
                device_id,
                route_kind: RouteKind::Ble { .. },
                ..
            } if *device_id == dev_adv
        )),
        "queued successor j2_ok must immediately connect after ConnectFailed, got {eff:?}"
    );

    // 3b. ensure_eligible_connection failing an ALREADY-ACTIVE job during poll() must immediately
    //     advance the next queued successor in the same poll() without stranding it.
    let mut coord2b = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let hw_adv2 = HardwareKey::Serial("ADV-ACTIVE".into());
    let dev_adv2 = coord2b
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.99.0.20"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw_adv2.clone()),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    coord2b
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("adv2-ble"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw_adv2.clone()),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    let lan_rid2 = coord2b.snapshot().devices[0]
        .routes
        .iter()
        .find(|r| matches!(r.kind, RouteKind::Lan { .. }))
        .unwrap()
        .route_id;
    let j_active = coord2b
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev_adv2,
            RouteSelection::Explicit(lan_rid2),
            JobSpec::Compound {
                steps: vec![CompoundStep::AwaitNextStep, CompoundStep::ReadConfig],
            },
        )
        .unwrap();
    let j_succ = coord2b
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev_adv2,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let eff = coord2b.step_turn(0, None, &mut auth).effects.into_vec();
    let (_, ga) = find_connect(&eff);
    let ha = ConnectionHandle(915);
    // Connect on LAN -> j_active pauses at AwaitNextStep.
    coord2b
        .step_turn(
            1,
            Some(CoordinatorEvent::Connected {
                device_id: dev_adv2,
                route_id: lan_rid2,
                handle: ha,
                generation: ga,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    // Disconnect link while paused at AwaitNextStep? No — Disconnected fails active job.
    // Instead, resume while still Connected after downgrading LAN, wait: Connected link teardown
    // starts CleaningUp; once Disconnected arrives, ensure_eligible_connection runs on active j_active
    // in Ready with Disconnected link and fails j_active with FailureReason::RouteUnavailable!
    coord2b
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.99.0.20"),
            route_caps: RouteCapabilities {
                max_payload: 2,
                ..RouteCapabilities::default()
            },
            display_name: None,
            hardware_key: Some(hw_adv2),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    coord2b
        .resume_compound_step(2, &caller, j_active, None)
        .unwrap();
    // Poll tears down the now-non-viable LAN link (TearingDownPriorLink).
    let eff = coord2b.step_turn(2, None, &mut auth).effects.into_vec();
    assert!(eff
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::Disconnect { .. })));
    // Disconnected completes cleanup and advances active j_active -> ensure_eligible_connection
    // sees Disconnected + no eligible route -> fails j_active with FailureReason::RouteUnavailable
    // (StageOutcome::JobFinished) -> MUST immediately dequeue and connect j_succ on BLE!
    let eff = coord2b
        .step_turn(
            3,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev_adv2,
                handle: ha,
                generation: ga,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert_eq!(
        coord2b.lookup_result(3, &caller, j_active),
        ResultLookup::Completed(TerminalOutcome::Failed {
            reason: FailureReason::RouteUnavailable,
            outcome_uncertain: false,
            chosen_route: Some(RouteId(1)),
            attempted_routes: Vec::new()
        })
    );
    assert_eq!(
        coord2b.lookup_result(3, &caller, j_succ),
        ResultLookup::Pending
    );
    assert!(
        eff.iter().any(|e| matches!(
            e,
            CoordinatorEffect::Connect {
                device_id,
                route_kind: RouteKind::Ble { .. },
                ..
            } if *device_id == dev_adv2
        )),
        "queued successor j_succ must not be stranded after ensure_eligible_connection finishes j_active, got {eff:?}"
    );

    // 4. PlannedReconnect with a permission-disallowed new_route (both LAN->BLE and BLE->LAN)
    //    must initiate teardown, fail PermissionDenied, and never register a phantom route.
    let cases = [
        (
            "RECONN-GUARD-BLE",
            lan_route("10.99.0.3"),
            ble_route("phantom-ble"),
            CallerPermissions {
                allow_ble: false,
                ..CallerPermissions::default()
            },
        ),
        (
            "RECONN-GUARD-LAN",
            ble_route("init-ble"),
            lan_route("10.99.0.4"),
            CallerPermissions {
                allow_lan: false,
                ..CallerPermissions::default()
            },
        ),
    ];
    for (idx, (serial, initial_route, forbidden_route, perms)) in cases.into_iter().enumerate() {
        let mut coord3 = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let dev_rc = coord3
            .ingest_discovery(DiscoveryObservation {
                route_kind: initial_route,
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(HardwareKey::Serial(serial.into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            })
            .unwrap();
        let j_rc = coord3
            .submit_job(
                0,
                caller.clone(),
                perms,
                dev_rc,
                RouteSelection::Automatic,
                JobSpec::Compound {
                    steps: vec![CompoundStep::PlannedReconnect {
                        new_route: Some(forbidden_route.clone()),
                        verify_identity: true,
                    }],
                },
            )
            .unwrap();
        let eff = coord3.step_turn(0, None, &mut auth).effects.into_vec();
        let (r_rc, g_rc) = find_connect(&eff);
        let h_rc = ConnectionHandle(920 + idx as u64);
        let eff = coord3
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: dev_rc,
                    route_id: r_rc,
                    handle: h_rc,
                    generation: g_rc,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(
            eff.iter().any(
                |e| matches!(e, CoordinatorEffect::Disconnect { handle, .. } if *handle == h_rc)
            ),
            "failing PlannedReconnect on live link must initiate teardown, got {eff:?}"
        );
        let eff = coord3
            .step_turn(
                2,
                Some(CoordinatorEvent::Disconnected {
                    device_id: dev_rc,
                    handle: h_rc,
                    generation: g_rc,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(
            eff.iter().any(|e| matches!(
                    e,
                    CoordinatorEffect::JobTerminal {
                        job_id,
                        outcome: TerminalOutcome::Failed {
                            reason: FailureReason::PermissionDenied(_),
                            outcome_uncertain: false,
            ..
                        },
                    } if *job_id == j_rc
                )),
            "expected Failed(PermissionDenied) for disallowed PlannedReconnect, got {eff:?}"
        );
        let snap3 = coord3.snapshot();
        assert!(
            !snap3.devices[0]
                .routes
                .iter()
                .any(|r| r.kind == forbidden_route),
            "disallowed PlannedReconnect route must not be registered on device"
        );
    }
}

#[test]
fn round2_audit_regressions_pipe_mtu_clamp_hw_reassignment_trailing_reconnect_auth_and_coarse_timeout(
) {
    let mut auth = FakeAuthenticator::default();
    let caller = CallerId::new("r2");

    // 1. Mid-MTU route (PIPE_MAX_FRAME < max_payload < DIRECT_PREFERRED_MIN_PAYLOAD) still selects
    //    Pipe and clamps client_max_frame to PIPE_MAX_FRAME (244) for compatibility.
    {
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let dev = coord
            .ingest_discovery(DiscoveryObservation {
                route_kind: lan_route("10.100.0.1"),
                route_caps: RouteCapabilities {
                    max_payload: 512,
                    ..RouteCapabilities::default()
                },
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("LAN-MTU".into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            })
            .unwrap();
        let job = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0xAB; 64], false)),
            )
            .unwrap();
        let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
        let (rid, gen) = find_connect(&eff);
        let ch = ConnectionHandle(1001);
        let eff = coord
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: ch,
                    generation: gen,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let start_frame = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { frame, .. }
                    if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_START as u8)) =>
                {
                    Some(frame.clone())
                }
                _ => None,
            })
            .expect("Pipe START must succeed on mid-MTU route above PIPE_MAX_FRAME");
        let client_max_frame = u16::from_le_bytes([start_frame[6], start_frame[7]]);
        assert_eq!(client_max_frame, wire::PIPE_MAX_FRAME as u16);
        assert_eq!(coord.lookup_result(1, &caller, job), ResultLookup::Pending);
    }

    // 1b. High-MTU LAN route (max_payload = OD_LAN_MAX_PAYLOAD >= DIRECT_PREFERRED_MIN_PAYLOAD)
    //     selects Direct Write for multi-KB chunks instead of 240-byte Pipe frames.
    {
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let dev = coord
            .ingest_discovery(DiscoveryObservation {
                route_kind: lan_route("10.100.0.2"),
                route_caps: RouteCapabilities {
                    max_payload: wire::OD_LAN_MAX_PAYLOAD as usize,
                    ..RouteCapabilities::default()
                },
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("LAN-DIRECT".into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            })
            .unwrap();
        let job = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0xAB; 64], false)),
            )
            .unwrap();
        let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
        let (rid, gen) = find_connect(&eff);
        let ch = ConnectionHandle(1002);
        let eff = coord
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: ch,
                    generation: gen,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let has_direct_start = eff.iter().any(|e| {
            matches!(
                e,
                CoordinatorEffect::Transmit { frame, .. }
                    if frame.get(0..2)
                        == Some(&(wire::CMD_DIRECT_WRITE_START as u16).to_be_bytes()[..])
            )
        });
        assert!(
            has_direct_start,
            "High-MTU LAN route must select Direct Write START instead of 240 B Pipe"
        );
        assert_eq!(coord.lookup_result(1, &caller, job), ResultLookup::Pending);
    }

    // 2. Reassigning a LAN IP from hardware-bound HW_B to HW_A must NOT hijack HW_B's queued jobs
    //    onto HW_A and must NOT brick HW_B when HW_B reappears on a new IP.
    {
        let mut storage = MemoryStorage::default();
        let hw_a = HardwareKey::Serial("HW-A".into());
        let hw_b = HardwareKey::Serial("HW-B".into());
        let mut ps_b = od_proto::drive_modes::PartialState::default();
        ps_b.record_full_refresh(Some(0xBEEF_1234));
        storage.save_partial_state(
            &od_host::coordinator::ports::StorageKey::Hardware(hw_b.clone()),
            ps_b,
        );

        let mut coord = Coordinator::new(CoordinatorConfig::default(), storage);
        let dev_a = coord
            .ingest_discovery(DiscoveryObservation {
                route_kind: lan_route("10.100.0.10"),
                route_caps: RouteCapabilities::default(),
                display_name: Some("A".into()),
                hardware_key: Some(hw_a.clone()),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            })
            .unwrap();
        let dev_b = coord
            .ingest_discovery(DiscoveryObservation {
                route_kind: lan_route("10.100.0.20"),
                route_caps: RouteCapabilities::default(),
                display_name: Some("B".into()),
                hardware_key: Some(hw_b.clone()),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            })
            .unwrap();
        let j_b = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev_b,
                RouteSelection::Automatic,
                JobSpec::UploadImage(UploadImageSpec {
                    new_etag: Some(0x1234_5678),
                    ..upload_spec(vec![0x77; 16], false)
                }),
            )
            .unwrap();

        // DHCP reassigns 10.100.0.20 to HW_A.
        let resolved = coord
            .ingest_discovery_at(
                5,
                DiscoveryObservation {
                    route_kind: lan_route("10.100.0.20"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(hw_a),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        assert_eq!(resolved, dev_a);
        // HW_B's mutating job must be rejected (RouteUnavailable), NEVER hijacked onto HW_A!
        assert_eq!(
            coord.lookup_result(5, &caller, j_b),
            ResultLookup::Completed(TerminalOutcome::Rejected(RejectReason::RouteUnavailable))
        );
        let snap = coord.snapshot();
        let snap_a = snap.devices.iter().find(|d| d.device_id == dev_a).unwrap();
        assert_eq!(snap_a.queued_jobs, 0);
        assert!(snap_a.active_job.is_none());

        // HW_B reappears on a new IP -> must be cleanly re-registered with its durable partial_state intact!
        let dev_b_new = coord
            .ingest_discovery_at(
                10,
                DiscoveryObservation {
                    route_kind: lan_route("10.100.0.21"),
                    route_caps: RouteCapabilities::default(),
                    display_name: Some("B".into()),
                    hardware_key: Some(hw_b),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        let snap2 = coord.snapshot();
        let snap_b = snap2
            .devices
            .iter()
            .find(|d| d.device_id == dev_b_new)
            .expect("HW_B must be cleanly re-registered on new IP");
        assert_eq!(snap_b.partial_state, ps_b);
    }

    // 3. Trailing PlannedReconnect with require_auth: true completes on Connected without spurious StartAuth.
    {
        let mut auth_def = FakeAuthenticator::deferred();
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let dev = coord
            .ingest_discovery(DiscoveryObservation {
                route_kind: lan_route("10.100.0.30"),
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("TRAIL-RECONN".into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            })
            .unwrap();
        let j = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions {
                    require_auth: true,
                    ..CallerPermissions::default()
                },
                dev,
                RouteSelection::Automatic,
                JobSpec::Compound {
                    steps: vec![CompoundStep::PlannedReconnect {
                        new_route: None,
                        verify_identity: false,
                    }],
                },
            )
            .unwrap();
        let eff = coord.step_turn(0, None, &mut auth_def).effects.into_vec();
        let (rid, g1) = find_connect(&eff);
        let h1 = ConnectionHandle(1030);
        let eff = coord
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth_def,
            )
            .effects
            .into_vec();
        let req_id = eff
            .iter()
            .find_map(|e| match *e {
                CoordinatorEffect::StartAuth { request_id, .. } => Some(request_id),
                _ => None,
            })
            .expect("initial step requires auth");
        let eff = coord
            .step_turn(
                2,
                Some(CoordinatorEvent::AuthCompleted {
                    device_id: dev,
                    generation: g1,
                    request_id: req_id,
                    outcome: od_host::coordinator::ports::AuthOutcome::Authenticated {
                        expires_at: None,
                        session_tag: 1,
                    },
                }),
                &mut auth_def,
            )
            .effects
            .into_vec();
        assert!(eff
            .iter()
            .any(|e| matches!(e, CoordinatorEffect::Disconnect { handle, .. } if *handle == h1)));
        let eff = coord
            .step_turn(
                3,
                Some(CoordinatorEvent::Disconnected {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth_def,
            )
            .effects
            .into_vec();
        let (_, g2) = find_connect(&eff);
        let h2 = ConnectionHandle(1031);
        let eff = coord
            .step_turn(
                4,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: h2,
                    generation: g2,
                }),
                &mut auth_def,
            )
            .effects
            .into_vec();
        assert!(
            !eff.iter()
                .any(|e| matches!(e, CoordinatorEffect::StartAuth { .. })),
            "trailing PlannedReconnect completion must not trigger spurious StartAuth, got {eff:?}"
        );
        assert!(matches!(
            coord.lookup_result(4, &caller, j),
            ResultLookup::Completed(TerminalOutcome::Completed(_))
        ));
    }

    // 4. NativeJobHandle::cancel on a terminal-but-unpolled handle returns AlreadyTerminal (not NotFound).
    {
        let drv = NativeCoordinatorDriver::new(
            CoordinatorConfig::default(),
            MemoryStorage::default(),
            FakeAuthenticator::default(),
        );
        let dev = drv.with_coordinator(|c| {
            c.ingest_discovery(DiscoveryObservation {
                route_kind: lan_route("10.100.0.40"),
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("CANCEL-TERM".into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            })
            .unwrap()
        });
        let h = drv
            .submit(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();
        // First cancel finishes the queued job immediately, recording TerminalOutcome in slot.
        assert_eq!(h.cancel(1), Ok(()));
        // Second cancel BEFORE polling `h` must return AlreadyTerminal, not NotFound.
        assert_eq!(h.cancel(2), Err(CancelError::AlreadyTerminal));
    }

    // 5. Coarse clock jump past both PipeAckRetry and UploadInactivity expires with UploadInactivity
    //    timeout rather than Protocol("... Session(InvalidTiming)").
    {
        let mut coord = Coordinator::new(
            CoordinatorConfig {
                pipe_ack_retry_timeout_ms: 500,
                upload_inactivity_timeout_ms: 2_000,
                ..CoordinatorConfig::default()
            },
            MemoryStorage::default(),
        );
        let dev = coord
            .ingest_discovery(DiscoveryObservation {
                route_kind: lan_route("10.100.0.50"),
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("COARSE-JUMP".into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            })
            .unwrap();
        let job = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0x5A; 64], false)),
            )
            .unwrap();
        let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
        let (rid, gen) = find_connect(&eff);
        let ch = ConnectionHandle(1050);
        let eff = coord
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: ch,
                    generation: gen,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_start = eff
            .iter()
            .find_map(|e| match *e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(write_id),
                _ => None,
            })
            .unwrap();
        coord
            .step_turn(
                2,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: ch,
                    generation: gen,
                    write_id: w_start,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff = coord
            .step_turn(
                3,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: ch,
                    generation: gen,
                    frame: pipe_start_ack_le(32),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        for e in eff {
            if let CoordinatorEffect::Transmit { write_id, .. } = e {
                coord
                    .step_turn(
                        4,
                        Some(CoordinatorEvent::WriteCompleted {
                            device_id: dev,
                            handle: ch,
                            generation: gen,
                            write_id,
                        }),
                        &mut auth,
                    )
                    .effects
                    .into_vec();
            }
        }
        // Next deadline is PipeAckRetry at 504; inactivity deadline is 2003.
        // Jump straight to 5000 (past both!) and verify UploadInactivity timeout wins cleanly.
        let exp = coord.poll_timers(5_000);
        assert!(exp
            .iter()
            .any(|e| matches!(e, CoordinatorEffect::Disconnect { .. })));
        coord
            .step_turn(
                5_001,
                Some(CoordinatorEvent::Disconnected {
                    device_id: dev,
                    handle: ch,
                    generation: gen,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert_eq!(
            coord.lookup_result(5_001, &caller, job),
            ResultLookup::Completed(TerminalOutcome::TimedOut {
                phase: TimeoutPhase::UploadInactivity,
                outcome_uncertain: false,
                chosen_route: Some(RouteId(1)),
                attempted_routes: Vec::new()
            })
        );
    }
}

#[test]
fn a1_endpoint_verification_and_planned_reconnect_hardening() {
    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let caller = CallerId::new("a1-caller");

    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: ble_route("AA:BB:CC:DD:EE:01"),
                route_caps: RouteCapabilities::default(),
                display_name: Some("TagA1".into()),
                hardware_key: Some(HardwareKey::Serial("HW-A1".into())),
                target_hint: Some(FirmwareTarget::Esp32),
                panel_hint: Some((296, 128)),
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();

    // 1. PlannedReconnect { new_route: Some(_), verify_identity: false } rejected at submit_job.
    let bad = coord.submit_job(
        1,
        caller.clone(),
        CallerPermissions::default(),
        dev,
        RouteSelection::Automatic,
        JobSpec::Compound {
            steps: vec![CompoundStep::PlannedReconnect {
                new_route: Some(lan_route("10.0.1.10")),
                verify_identity: false,
            }],
        },
    );
    assert_eq!(bad, Err(RejectReason::InvalidSpec));

    // 2. PlannedReconnect { new_route: Some(lan), verify_identity: true } without HW confirmation:
    //    matching READ_IDENT keeps route provisional (verified == false, no alias persisted) and
    //    fails mutating continuation (UploadImage) with FailureReason::IdentityMismatch.
    let j_mut = coord
        .submit_job(
            2,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::Compound {
                steps: vec![
                    CompoundStep::PlannedReconnect {
                        new_route: Some(lan_route("10.0.1.10")),
                        verify_identity: true,
                    },
                    CompoundStep::UploadImage(UploadImageSpec {
                        frame_bytes: vec![0xAA; 16],
                        width: 296,
                        height: 128,
                        want_partial: false,
                        partial_rect: None,
                        new_etag: Some(1),
                        refresh_mode: UploadRefreshMode::Full,
                        prefer_compression: false,
                        require_auth: false,
                        security: DirectSecurity::Plaintext,
                        drive_mode: None,
                    }),
                ],
            },
        )
        .unwrap();

    let eff = coord.step_turn(2, None, &mut auth).effects.into_vec();
    let (ble_rid, g1) = find_connect(&eff);
    let h1 = ConnectionHandle(101);
    let _ = coord
        .step_turn(
            3,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: ble_rid,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let eff = coord
        .step_turn(
            4,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let (lan_rid, g2) = find_connect(&eff);
    let h2 = ConnectionHandle(102);
    let eff = coord
        .step_turn(
            5,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: lan_rid,
                handle: h2,
                generation: g2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_ident = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .expect("READ_IDENT transmit");
    let _ = coord
        .step_turn(
            6,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h2,
                generation: g2,
                write_id: w_ident,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    // Compatible READ_IDENT (Esp32 = 0x01, 296x128) without HardwareKey on lan_rid -> fails mutating tail!
    let ident_frame = b"\x00\x46\x09\x01\x01\x34\x12\x28\x01\x80\x00\x02".to_vec();
    let _ = coord
        .step_turn(
            7,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h2,
                generation: g2,
                frame: ident_frame,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let _ = coord
        .step_turn(
            8,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev,
                handle: h2,
                generation: g2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord.lookup_result(8, &caller, j_mut),
        ResultLookup::Completed(TerminalOutcome::Failed {
            reason: FailureReason::IdentityMismatch,
            outcome_uncertain: true,
            ..
        })
    ));
    // Staged unverified route must be detached on abnormal termination and never persisted as verified.
    let snap = coord.snapshot();
    assert!(
        !snap.devices[0].routes.iter().any(|r| r.route_id == lan_rid),
        "unverified staged route must be detached on IdentityMismatch"
    );

    // 3. DHCP reassignment onto a brand-new HardwareKey (hw_device == None) detaches from old_id.
    let lan_dhcp = lan_route("10.0.1.55");
    let dev_old = coord
        .ingest_discovery_at(
            10,
            DiscoveryObservation {
                route_kind: lan_dhcp.clone(),
                route_caps: RouteCapabilities::default(),
                display_name: Some("OldDHCP".into()),
                hardware_key: Some(HardwareKey::Serial("HW-OLD".into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    let dev_new = coord
        .ingest_discovery_at(
            11,
            DiscoveryObservation {
                route_kind: lan_dhcp.clone(),
                route_caps: RouteCapabilities::default(),
                display_name: Some("NewDHCP".into()),
                hardware_key: Some(HardwareKey::Serial("HW-NEW".into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    assert_ne!(
        dev_old, dev_new,
        "new hardware key on reused DHCP IP must get a new DeviceId"
    );
    let snap = coord.snapshot();
    assert!(
        snap.devices.iter().all(|d| d.device_id != dev_old),
        "emptied old_id ghost must be removed"
    );
}

#[test]
fn a2_obligation_scoped_recovery_and_noconfig_preservation() {
    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let caller = CallerId::new("a2-caller");

    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: lan_route("10.0.2.1"),
                route_caps: RouteCapabilities::default(),
                display_name: Some("TagA2".into()),
                hardware_key: Some(HardwareKey::Serial("HW-A2".into())),
                target_hint: Some(FirmwareTarget::Esp32),
                panel_hint: Some((296, 128)),
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    coord.set_transfer_capabilities(
        dev,
        TransferCapabilities {
            supports_pipe: false,
            supports_compression: false,
            supports_partial: true,
            is_1bpp: true,
        },
    );

    // Trigger uncertain commit (disconnect after Direct END).
    let j1 = coord
        .submit_job(
            1,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(UploadImageSpec {
                frame_bytes: vec![0x11; 8],
                width: 296,
                height: 128,
                want_partial: false,
                partial_rect: None,
                new_etag: Some(10),
                refresh_mode: UploadRefreshMode::Full,
                prefer_compression: false,
                require_auth: false,
                security: DirectSecurity::Plaintext,
                drive_mode: None,
            }),
        )
        .unwrap();
    let eff = coord.step_turn(1, None, &mut auth).effects.into_vec();
    let (rid, g1) = find_connect(&eff);
    let h1 = ConnectionHandle(201);
    let eff = coord
        .step_turn(
            2,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: rid,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_start = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    let _ = coord
        .step_turn(
            3,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w_start,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let eff = coord
        .step_turn(
            4,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8],
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_data = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    let _ = coord
        .step_turn(
            5,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w_data,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let eff = coord
        .step_turn(
            6,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_DATA as u8],
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_end = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    let _ = coord
        .step_turn(
            7,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w_end,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    // Disconnect after END -> UnknownDeviceOutcome -> BOTH ValidateConfiguration and ConfirmDisplayBaseline!
    let _ = coord
        .step_turn(
            8,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord.lookup_result(8, &caller, j1),
        ResultLookup::Completed(TerminalOutcome::UnknownDeviceOutcome { .. })
    ));
    let snap = coord.snapshot();
    assert!(snap.devices[0].needs_reconciliation);
    assert!(snap.devices[0].needs_display_baseline);

    // 1. ReconcileState with NoConfig must NOT clear either barrier!
    let j_noconfig = coord
        .submit_job(
            9,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReconcileState,
        )
        .unwrap();
    let eff = coord.step_turn(9, None, &mut auth).effects.into_vec();
    let (_, g2) = find_connect(&eff);
    let h2 = ConnectionHandle(202);
    let eff = coord
        .step_turn(
            10,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: rid,
                handle: h2,
                generation: g2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_cfg = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    let _ = coord
        .step_turn(
            11,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h2,
                generation: g2,
                write_id: w_cfg,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let _ = coord
        .step_turn(
            12,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h2,
                generation: g2,
                frame: vec![wire::RESP_NACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0],
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord.lookup_result(12, &caller, j_noconfig),
        ResultLookup::Completed(TerminalOutcome::Completed(_))
    ));
    let snap = coord.snapshot();
    assert!(
        snap.devices[0].needs_reconciliation,
        "NoConfig must preserve ValidateConfiguration"
    );
    assert!(
        snap.devices[0].needs_display_baseline,
        "NoConfig must preserve ConfirmDisplayBaseline"
    );

    // 2. ReconcileState with valid non-empty FlexTLV clears ValidateConfiguration but keeps ConfirmDisplayBaseline!
    let j_rec = coord
        .submit_job(
            13,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReconcileState,
        )
        .unwrap();
    let eff = coord.step_turn(13, None, &mut auth).effects.into_vec();
    let w_cfg2 = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    let _ = coord
        .step_turn(
            14,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h2,
                generation: g2,
                write_id: w_cfg2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let _ = coord
        .step_turn(
            15,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h2,
                generation: g2,
                frame: valid_flex_config_chunk(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord.lookup_result(15, &caller, j_rec),
        ResultLookup::Completed(TerminalOutcome::Completed(_))
    ));
    let snap = coord.snapshot();
    assert!(
        !snap.devices[0].needs_reconciliation,
        "valid config clears ValidateConfiguration"
    );
    assert!(
        snap.devices[0].needs_display_baseline,
        "ConfirmDisplayBaseline must remain until full-frame upload"
    );

    // Partial upload is STILL blocked with NeedsReconciliation!
    let partial_err = coord.submit_job(
        16,
        caller.clone(),
        CallerPermissions::default(),
        dev,
        RouteSelection::Automatic,
        JobSpec::UploadImage(UploadImageSpec {
            frame_bytes: vec![0x22; 8],
            width: 296,
            height: 128,
            want_partial: true,
            partial_rect: Some(od_proto::drive_modes::PartialRect {
                x: 0,
                y: 0,
                w: 8,
                h: 8,
            }),
            new_etag: Some(11),
            refresh_mode: UploadRefreshMode::Partial,
            prefer_compression: false,
            require_auth: false,
            security: DirectSecurity::Plaintext,
            drive_mode: None,
        }),
    );
    assert_eq!(partial_err, Err(RejectReason::NeedsReconciliation));
}

#[test]
fn a4_tokenized_ordered_drain_exclusivity_stale_token_and_timeout_teardown() {
    let cfg = CoordinatorConfig {
        cleanup_timeout_ms: 50,
        ..CoordinatorConfig::default()
    };
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let caller = CallerId::new("a4-caller");

    let caps = RouteCapabilities {
        supports_ordered_drain: true,
        ..RouteCapabilities::default()
    };
    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: lan_route("10.0.4.1"),
                route_caps: caps,
                display_name: Some("TagA4".into()),
                hardware_key: Some(HardwareKey::Serial("HW-A4".into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();

    let j1 = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let (rid, g1) = find_connect(&eff);
    let h1 = ConnectionHandle(401);
    let _ = coord
        .step_turn(
            1,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: rid,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    // Cancel active job on ordered-drain route: MUST emit ONLY BeginOrderedDrain (no Disconnect/RetireReceivePath).
    let cancel_eff = coord.cancel_job(2, &caller, j1).unwrap();
    assert!(
        !cancel_eff.iter().any(|e| matches!(
            e,
            CoordinatorEffect::Disconnect { .. } | CoordinatorEffect::RetireReceivePath { .. }
        )),
        "ordered-drain retirement must not emit Disconnect or RetireReceivePath: {cancel_eff:?}"
    );
    let token = cancel_eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::BeginOrderedDrain { drain_token, .. } => Some(*drain_token),
            _ => None,
        })
        .expect("must emit BeginOrderedDrain");

    // Stale/wrong DrainToken is ignored.
    let stale_eff = coord
        .step_turn(
            3,
            Some(CoordinatorEvent::OrderedDrainCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                drain_token: od_host::coordinator::types::DrainToken(token.0 + 99),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(stale_eff.is_empty());
    assert_eq!(coord.lookup_result(3, &caller, j1), ResultLookup::Pending);

    // Matching DrainToken reuses Connected link with authenticated == false.
    let ok_eff = coord
        .step_turn(
            4,
            Some(CoordinatorEvent::OrderedDrainCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                drain_token: token,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(ok_eff
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::JobTerminal { job_id, .. } if *job_id == j1)));
    assert!(matches!(
        coord.snapshot().devices[0].connection,
        od_host::coordinator::types::ConnectionStateSnapshot::Connected {
            authenticated: false,
            ..
        }
    ));

    // Second job: cancel and let BeginOrderedDrain time out -> emits RetireReceivePath + Disconnect!
    let j2 = coord
        .submit_job(
            10,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let _ = coord.step_turn(10, None, &mut auth).effects.into_vec();
    let cancel2 = coord.cancel_job(11, &caller, j2).unwrap();
    assert!(cancel2
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::BeginOrderedDrain { .. })));
    let timeout_eff = coord.poll_timers(11 + 50);
    assert!(timeout_eff
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::RetireReceivePath { .. })));
    assert!(timeout_eff
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::Disconnect { .. })));
}

#[test]
fn a5_resume_compound_step_expiry_precedence_and_unauthorized_non_extension() {
    let cfg = CoordinatorConfig {
        reservation_idle_timeout_ms: 100,
        ..CoordinatorConfig::default()
    };
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let owner = CallerId::new("owner");
    let intruder = CallerId::new("intruder");

    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: lan_route("10.0.5.1"),
                route_caps: RouteCapabilities::default(),
                display_name: Some("TagA5".into()),
                hardware_key: Some(HardwareKey::Serial("HW-A5".into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();

    let job = coord
        .submit_job(
            0,
            owner.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::Compound {
                steps: vec![CompoundStep::AwaitNextStep],
            },
        )
        .unwrap();
    let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let (rid, g1) = find_connect(&eff);
    let _ = coord
        .step_turn(
            10,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: rid,
                handle: ConnectionHandle(501),
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    // idle_deadline is now 10 + 100 = 110.
    // 1. Unauthorized caller cannot extend or expire the reservation.
    assert_eq!(
        coord.resume_compound_step(50, &intruder, job, None),
        Err(od_host::coordinator::types::ResumeStepError::Unauthorized)
    );
    // 2. Invalid Some(CompoundStep::AwaitNextStep) rejected without extending idle_deadline.
    assert_eq!(
        coord.resume_compound_step(60, &owner, job, Some(CompoundStep::AwaitNextStep)),
        Err(od_host::coordinator::types::ResumeStepError::Rejected(
            RejectReason::InvalidSpec
        ))
    );
    // 3. Calling resume_compound_step at now_ms >= 110 returns Expired and times out the job!
    assert_eq!(
        coord.resume_compound_step(110, &owner, job, None),
        Err(od_host::coordinator::types::ResumeStepError::Expired)
    );
    let hk = coord.drain_housekeeping_effects();
    assert!(hk
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::Disconnect { .. })));
}

#[test]
fn b1_b2_b3_bounds_metadata_accounting_trust_boundary_and_injected_clock() {
    let cfg = CoordinatorConfig {
        max_pending_driver_effects: 1,
        max_progress_subscriptions: 1,
        max_metadata_string_bytes: 16,
        cleanup_timeout_ms: 50,
        ..CoordinatorConfig::default()
    };

    let clock = od_host::coordinator::ports::SharedFakeClock::new(100);
    let drv = LocalCoordinatorDriver::new_with_clock(
        cfg,
        MemoryStorage::default(),
        FakeAuthenticator::always_succeed(None),
        clock.clone(),
    );

    // B2: oversized discovery route_kind rejected before storing.
    let bad_disc = drv.ingest_discovery_at(
        100,
        DiscoveryObservation {
            route_kind: lan_route("this-hostname-is-way-too-long-for-16-bytes"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(HardwareKey::Serial("HW-B".into())),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        },
    );
    assert!(bad_disc.is_err());

    let dev = drv
        .ingest_discovery_at(
            100,
            DiscoveryObservation {
                route_kind: lan_route("10.0.6.1"),
                route_caps: RouteCapabilities::default(),
                display_name: Some("TagB".into()),
                hardware_key: Some(HardwareKey::Serial("HW-B".into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();

    let alice = CallerId::new("alice");
    let bob = CallerId::new("bob");

    // Pre-cancelled submit still validates unknown device!
    let pre_err = drv.submit_with_cancel_flag(
        100,
        alice.clone(),
        CallerPermissions::default(),
        od_host::coordinator::types::DeviceId(999),
        RouteSelection::Automatic,
        JobSpec::ReadConfig,
        true,
    );
    assert!(matches!(pre_err, Err(RejectReason::UnknownDevice)));

    let handle = drv
        .submit(
            100,
            alice.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let jid = handle.job_id();

    // B3: cross-caller lookup_result, active_step_results, subscribe_progress -> Unauthorized.
    assert_eq!(
        drv.lookup_result(100, &bob, jid),
        ResultLookup::Unauthorized
    );
    assert!(matches!(
        drv.subscribe_progress(&bob, jid),
        Err(od_host::coordinator::types::SubscribeError::Unauthorized)
    ));
    // B1: max_progress_subscriptions = 1 enforced.
    let _sub1 = drv.subscribe_progress(&alice, jid).unwrap();
    assert!(matches!(
        drv.subscribe_progress(&alice, jid),
        Err(od_host::coordinator::types::SubscribeError::TooManySubscriptions)
    ));

    // Advance SharedFakeClock to 500, drop active handle -> cleanup deadline uses clock (500 + 50 = 550).
    let eff = drv.poll_driver(100);
    let (rid, g1) = find_connect(&eff);
    let _ = drv.handle_event(
        101,
        CoordinatorEvent::Connected {
            device_id: dev,
            route_id: rid,
            handle: ConnectionHandle(601),
            generation: g1,
        },
    );
    clock.set(500);
    drop(handle);
    // pending_effects now has >= 1 effect (RetireReceivePath + Disconnect), so B1 backpressure rejects new submit!
    let bp = drv.submit(
        500,
        alice.clone(),
        CallerPermissions::default(),
        dev,
        RouteSelection::Automatic,
        JobSpec::ReadConfig,
    );
    assert!(matches!(bp, Err(RejectReason::DriverBackpressure)));
    assert_eq!(drv.next_deadline(), Some(550));
}

#[test]
#[should_panic(expected = "job future polled after completion")]
fn async_adapter_panics_when_polled_after_completion() {
    let drv = LocalCoordinatorDriver::new(
        CoordinatorConfig::default(),
        MemoryStorage::default(),
        FakeAuthenticator::always_succeed(None),
    );
    let dev = drv
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: lan_route("10.0.7.1"),
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("HW-POLL".into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    let mut handle = drv
        .submit_with_cancel_flag(
            0,
            CallerId::new("c"),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
            true,
        )
        .unwrap();
    let (w, _) = counting_waker();
    let mut cx = Context::from_waker(&w);
    assert_eq!(
        Pin::new(&mut handle).poll(&mut cx),
        std::task::Poll::Ready(TerminalOutcome::CancelledBeforeSubmission)
    );
    let _ = Pin::new(&mut handle).poll(&mut cx);
}

#[test]
fn r1_staged_route_not_promoted_by_discovery_or_conflict_clear_before_ident() {
    use od_host::coordinator::ports::StorageKey;

    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let caller = CallerId::new("r1-caller");
    let hw = HardwareKey::Serial("HW-R1".into());
    let sk = StorageKey::Hardware(hw.clone());

    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: ble_route("AA:BB:CC:00:00:01"),
                route_caps: RouteCapabilities::default(),
                display_name: Some("TagR1".into()),
                hardware_key: Some(hw.clone()),
                target_hint: Some(FirmwareTarget::Esp32),
                panel_hint: Some((296, 128)),
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();

    let lan_b = lan_route("10.10.1.1");
    let job = coord
        .submit_job(
            1,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::Compound {
                steps: vec![CompoundStep::PlannedReconnect {
                    new_route: Some(lan_b.clone()),
                    verify_identity: true,
                }],
            },
        )
        .unwrap();

    let eff = coord.step_turn(1, None, &mut auth).effects.into_vec();
    let (ble_rid, g1) = find_connect(&eff);
    let h1 = ConnectionHandle(1001);
    let _ = coord
        .step_turn(
            2,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: ble_rid,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let eff = coord
        .step_turn(
            3,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let (lan_rid, g2) = find_connect(&eff);
    let h2 = ConnectionHandle(1002);
    let _ = coord
        .step_turn(
            5,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: lan_rid,
                handle: h2,
                generation: g2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    // While READ_IDENT is pending, ingest matching HardwareKey on staged B AND call clear_provisional_conflicts.
    let dev2 = coord
        .ingest_discovery_at(
            6,
            DiscoveryObservation {
                route_kind: lan_b.clone(),
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(hw.clone()),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    assert_eq!(dev2, dev);
    coord.clear_provisional_conflicts(dev);

    // Staged route B MUST remain unverified and NOT persisted to storage yet!
    let snap = coord.snapshot();
    assert!(
        !snap.devices[0]
            .routes
            .iter()
            .find(|r| r.route_id == lan_rid)
            .unwrap()
            .verified
    );
    assert_eq!(
        coord
            .storage()
            .verified_aliases
            .get(&sk)
            .map_or(0, Vec::len),
        1,
        "only original BLE route may be in verified_aliases while LAN is staged"
    );

    // Cancel while staged -> B detached, original A intact, zero alias save for B.
    let _ = coord.cancel_job(7, &caller, job).unwrap();
    let _ = coord
        .step_turn(
            8,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev,
                handle: h2,
                generation: g2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let snap = coord.snapshot();
    assert!(snap.devices[0].routes.iter().all(|r| r.route_id != lan_rid));
    assert!(snap.devices[0].routes.iter().any(|r| r.route_id == ble_rid));
    assert_eq!(
        coord.storage().alias_save_calls,
        1,
        "zero alias save calls allowed for cancelled staged route B"
    );

    // 2. Stage B2 + mutating continuation on a clean device, ingest matching HW +
    //    clear_provisional_conflicts while READ_IDENT is pending, then return a MISMATCHED panel
    //    (400x300 vs 296x128) -> zero alias save, B2 detached, original A intact, zero mutation writes!
    let mut coord_mis = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let dev_mis = coord_mis
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: ble_route("AA:BB:CC:00:00:02"),
                route_caps: RouteCapabilities::default(),
                display_name: Some("TagR1Mis".into()),
                hardware_key: Some(hw.clone()),
                target_hint: Some(FirmwareTarget::Esp32),
                panel_hint: Some((296, 128)),
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    let lan_b2 = lan_route("10.10.1.2");
    let job_mismatch = coord_mis
        .submit_job(
            10,
            caller.clone(),
            CallerPermissions::default(),
            dev_mis,
            RouteSelection::Automatic,
            JobSpec::Compound {
                steps: vec![
                    CompoundStep::PlannedReconnect {
                        new_route: Some(lan_b2.clone()),
                        verify_identity: true,
                    },
                    CompoundStep::UploadImage(UploadImageSpec {
                        frame_bytes: vec![0xEE; 8],
                        width: 296,
                        height: 128,
                        want_partial: false,
                        partial_rect: None,
                        new_etag: Some(0x1111),
                        refresh_mode: UploadRefreshMode::Full,
                        prefer_compression: false,
                        require_auth: false,
                        security: DirectSecurity::Plaintext,
                        drive_mode: None,
                    }),
                ],
            },
        )
        .unwrap();
    let eff = coord_mis.step_turn(10, None, &mut auth).effects.into_vec();
    let (ble_rid_mis, g3) = find_connect(&eff);
    let h3 = ConnectionHandle(1003);
    let _ = coord_mis
        .step_turn(
            11,
            Some(CoordinatorEvent::Connected {
                device_id: dev_mis,
                route_id: ble_rid_mis,
                handle: h3,
                generation: g3,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let eff = coord_mis
        .step_turn(
            12,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev_mis,
                handle: h3,
                generation: g3,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let (lan_rid2, g4) = find_connect(&eff);
    let h4 = ConnectionHandle(1004);
    let eff = coord_mis
        .step_turn(
            13,
            Some(CoordinatorEvent::Connected {
                device_id: dev_mis,
                route_id: lan_rid2,
                handle: h4,
                generation: g4,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_ident2 = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .expect("READ_IDENT transmit");
    let _ = coord_mis.ingest_discovery_at(
        14,
        DiscoveryObservation {
            route_kind: lan_b2.clone(),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw.clone()),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        },
    );
    coord_mis.clear_provisional_conflicts(dev_mis);
    assert_eq!(coord_mis.storage().alias_save_calls, 1);
    let _ = coord_mis
        .step_turn(
            15,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev_mis,
                handle: h4,
                generation: g4,
                write_id: w_ident2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    // Mismatched panel 400x300 (0x0190, 0x012c LE) with matching target Esp32 (0x01):
    let bad_ident = b"\x00\x46\x09\x01\x01\x34\x12\x90\x01\x2c\x01\x02".to_vec();
    let bad_eff = coord_mis
        .step_turn(
            16,
            Some(CoordinatorEvent::Notification {
                device_id: dev_mis,
                handle: h4,
                generation: g4,
                frame: bad_ident,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(
        !bad_eff
            .iter()
            .any(|e| matches!(e, CoordinatorEffect::Transmit { .. })),
        "zero mutation writes allowed after mismatched READ_IDENT"
    );
    let _ = coord_mis
        .step_turn(
            17,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev_mis,
                handle: h4,
                generation: g4,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord_mis.lookup_result(17, &caller, job_mismatch),
        ResultLookup::Completed(TerminalOutcome::Failed {
            reason: FailureReason::IdentityMismatch,
            ..
        })
    ));
    let snap = coord_mis.snapshot();
    assert!(snap.devices[0]
        .routes
        .iter()
        .all(|r| r.route_id != lan_rid2));
    assert!(snap.devices[0]
        .routes
        .iter()
        .any(|r| r.route_id == ble_rid_mis));
    assert_eq!(
        coord_mis.storage().alias_save_calls,
        1,
        "zero alias save calls allowed on mismatched READ_IDENT"
    );

    // 3. Positive control: matching HW + compatible READ_IDENT (296x128) on clean device ->
    //    exactly ONE alias save for B3, B3 promoted verified=true, and mutation proceeds!
    let mut coord_ok = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let dev_ok = coord_ok
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: ble_route("AA:BB:CC:00:00:99"),
                route_caps: RouteCapabilities::default(),
                display_name: Some("TagR1Ok".into()),
                hardware_key: Some(hw.clone()),
                target_hint: Some(FirmwareTarget::Esp32),
                panel_hint: Some((296, 128)),
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    assert_eq!(coord_ok.storage().alias_save_calls, 1);
    let lan_b3 = lan_route("10.10.1.3");
    let _job_ok = coord_ok
        .submit_job(
            1,
            caller,
            CallerPermissions::default(),
            dev_ok,
            RouteSelection::Automatic,
            JobSpec::Compound {
                steps: vec![
                    CompoundStep::PlannedReconnect {
                        new_route: Some(lan_b3.clone()),
                        verify_identity: true,
                    },
                    CompoundStep::UploadImage(UploadImageSpec {
                        frame_bytes: vec![0xAA; 8],
                        width: 296,
                        height: 128,
                        want_partial: false,
                        partial_rect: None,
                        new_etag: Some(0x2222),
                        refresh_mode: UploadRefreshMode::Full,
                        prefer_compression: false,
                        require_auth: false,
                        security: DirectSecurity::Plaintext,
                        drive_mode: None,
                    }),
                ],
            },
        )
        .unwrap();
    let eff = coord_ok.step_turn(1, None, &mut auth).effects.into_vec();
    let (ble_ok, g_ok1) = find_connect(&eff);
    let h_ok1 = ConnectionHandle(1091);
    let _ = coord_ok
        .step_turn(
            2,
            Some(CoordinatorEvent::Connected {
                device_id: dev_ok,
                route_id: ble_ok,
                handle: h_ok1,
                generation: g_ok1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let eff = coord_ok
        .step_turn(
            3,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev_ok,
                handle: h_ok1,
                generation: g_ok1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let (lan_rid3, g_ok2) = find_connect(&eff);
    let h_ok2 = ConnectionHandle(1092);
    let eff = coord_ok
        .step_turn(
            4,
            Some(CoordinatorEvent::Connected {
                device_id: dev_ok,
                route_id: lan_rid3,
                handle: h_ok2,
                generation: g_ok2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_ident3 = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    let _ = coord_ok.ingest_discovery_at(
        5,
        DiscoveryObservation {
            route_kind: lan_b3,
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        },
    );
    coord_ok.clear_provisional_conflicts(dev_ok);
    assert_eq!(
        coord_ok.storage().alias_save_calls,
        1,
        "discovery while staged must record hw_confirmed_routes without saving alias early"
    );
    let _ = coord_ok
        .step_turn(
            6,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev_ok,
                handle: h_ok2,
                generation: g_ok2,
                write_id: w_ident3,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let ok_ident = b"\x00\x46\x09\x01\x01\x34\x12\x28\x01\x80\x00\x02".to_vec();
    let ok_eff = coord_ok
        .step_turn(
            7,
            Some(CoordinatorEvent::Notification {
                device_id: dev_ok,
                handle: h_ok2,
                generation: g_ok2,
                frame: ok_ident,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert_eq!(
        coord_ok.storage().alias_save_calls,
        2,
        "matching HW + successful READ_IDENT must persist save_verified_alias exactly once for B3"
    );
    assert!(
        coord_ok.snapshot().devices[0]
            .routes
            .iter()
            .find(|r| r.route_id == lan_rid3)
            .unwrap()
            .verified
    );
    assert!(
        ok_eff.iter().any(|e| matches!(
            e,
            CoordinatorEffect::Transmit { frame, .. }
                if frame.first() == Some(&0x00)
                    && (frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_START as u8))
                        || frame.get(1) == Some(&(wire::CMD_DIRECT_WRITE_START as u8)))
        )),
        "mutating step must proceed on promoted route B3: {ok_eff:?}"
    );
}

#[test]
fn r2_pipe_retry_waits_for_local_write_completion_and_handles_out_of_order_writes() {
    let cfg = CoordinatorConfig {
        pipe_ack_retry_timeout_ms: 1_500,
        write_timeout_ms: 5_000,
        upload_inactivity_timeout_ms: 30_000,
        max_concurrent_pipe_writes: 4,
        ..CoordinatorConfig::default()
    };
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let caller = CallerId::new("r2-caller");

    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: lan_route("10.10.2.1"),
                route_caps: RouteCapabilities::default(),
                display_name: Some("TagR2".into()),
                hardware_key: Some(HardwareKey::Serial("HW-R2".into())),
                target_hint: None,
                panel_hint: Some((296, 128)),
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    coord.set_transfer_capabilities(
        dev,
        TransferCapabilities {
            supports_pipe: true,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: false,
        },
    );

    let _job = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(vec![0x33; 40], false)),
        )
        .unwrap();
    let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let (rid, g1) = find_connect(&eff);
    let h1 = ConnectionHandle(2001);
    let eff = coord
        .step_turn(
            1,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: rid,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_start = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    let _ = coord
        .step_turn(
            2,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w_start,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let eff = coord
        .step_turn(
            3,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: pipe_start_ack_le(64),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_data = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit {
                write_id, frame, ..
            } if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8)) => Some(*write_id),
            _ => None,
        })
        .unwrap();

    // Hold local PipeData write completion for 2000ms (with 1500ms retry, 5000ms write timeout).
    assert!(
        coord.poll_timers(1_503).is_empty(),
        "must NOT retransmit while local write is still pending at 1500ms"
    );
    assert!(
        coord.poll_timers(1_999).is_empty(),
        "must NOT retransmit before local write completes at 2000ms"
    );

    // Complete local write at t=2000 -> retry becomes eligible at 2000 + 1500 = 3500.
    let _ = coord
        .step_turn(
            2_000,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w_data,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(
        coord.poll_timers(3_499).is_empty(),
        "must NOT retransmit at 3499ms before 3500ms retry deadline"
    );
    let retry_eff = coord.poll_timers(3_500);
    assert!(
        retry_eff.iter().any(|e| matches!(
            e,
            CoordinatorEffect::Transmit { frame, .. }
                if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8))
        )),
        "expected first eligible retransmit at 3500ms, got {retry_eff:?}"
    );

    // 2. Four PipeData writes completing out of order, an early SACK, and one stalled write:
    //    a slow later write (seq 3 stalled locally) must NOT hide an older lost frame (seq 1).
    {
        let cfg2 = CoordinatorConfig {
            pipe_ack_retry_timeout_ms: 1_500,
            write_timeout_ms: 5_000,
            upload_inactivity_timeout_ms: 30_000,
            max_concurrent_pipe_writes: 4,
            ..CoordinatorConfig::default()
        };
        let mut c2 = Coordinator::new(cfg2, MemoryStorage::default());
        let mut a2 = FakeAuthenticator::always_succeed(None);
        let d2 = c2
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.10.2.2"),
                    route_caps: RouteCapabilities::default(),
                    display_name: Some("TagR2Four".into()),
                    hardware_key: Some(HardwareKey::Serial("HW-R2-FOUR".into())),
                    target_hint: None,
                    panel_hint: Some((296, 128)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        c2.set_transfer_capabilities(
            d2,
            TransferCapabilities {
                supports_pipe: true,
                supports_compression: false,
                supports_partial: false,
                is_1bpp: false,
            },
        );
        let j2 = c2
            .submit_job(
                0,
                caller,
                CallerPermissions::default(),
                d2,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0x44; 60], false)),
            )
            .unwrap();
        let eff = c2.step_turn(0, None, &mut a2).effects.into_vec();
        let (rid2, g2) = find_connect(&eff);
        let h2 = ConnectionHandle(2002);
        let eff = c2
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: d2,
                    route_id: rid2,
                    handle: h2,
                    generation: g2,
                }),
                &mut a2,
            )
            .effects
            .into_vec();
        let ws = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = c2
            .step_turn(
                2,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: d2,
                    handle: h2,
                    generation: g2,
                    write_id: ws,
                }),
                &mut a2,
            )
            .effects
            .into_vec();
        // Negotiate payload_cap = 10 with selective repeat -> 40 bytes queues 4 frames (seq 0..=3) at t=10.
        let eff = c2
            .step_turn(
                10,
                Some(CoordinatorEvent::Notification {
                    device_id: d2,
                    handle: h2,
                    generation: g2,
                    frame: pipe_start_ack_le_flags(
                        10 + wire::PIPE_FRAME_OVERHEAD as u16,
                        wire::PIPE_RESP_FLAG_SELECTIVE_REPEAT as u8,
                    ),
                }),
                &mut a2,
            )
            .effects
            .into_vec();
        let data_wids: Vec<_> = eff
            .iter()
            .filter_map(|e| match e {
                CoordinatorEffect::Transmit {
                    write_id, frame, ..
                } if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8)) => Some(*write_id),
                _ => None,
            })
            .collect();
        assert_eq!(data_wids.len(), 4, "must emit 4 pipelined DATA frames");

        // Out-of-order completion: seq 2 completes first at t=300 (eligible at 1800).
        let _ = c2
            .step_turn(
                300,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: d2,
                    handle: h2,
                    generation: g2,
                    write_id: data_wids[2],
                }),
                &mut a2,
            )
            .effects
            .into_vec();
        // Early SACK for seq 0 arrives at t=500 BEFORE WriteCompleted(seq 0) -> refreshes seq 2 eligibility to 2000.
        let _ = c2
            .step_turn(
                500,
                Some(CoordinatorEvent::Notification {
                    device_id: d2,
                    handle: h2,
                    generation: g2,
                    frame: pipe_sack_le(0, 0),
                }),
                &mut a2,
            )
            .effects
            .into_vec();
        // Out-of-order completions for seq 0 and seq 1 at t=600 (seq 1 eligible at 2100); seq 3 remains STALLED!
        for &wid in &[data_wids[0], data_wids[1]] {
            let _ = c2
                .step_turn(
                    600,
                    Some(CoordinatorEvent::WriteCompleted {
                        device_id: d2,
                        handle: h2,
                        generation: g2,
                        write_id: wid,
                    }),
                    &mut a2,
                )
                .effects
                .into_vec();
        }
        // Seq 2 is eligible at 2000, but timeout_retransmit probes the window
        // base (seq 1), whose local write completed at 600.
        assert!(c2.poll_timers(2_000).is_empty());
        assert!(c2.poll_timers(2_099).is_empty());
        let r_eff = c2.poll_timers(2_100);
        let retx_seq = r_eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { frame, .. }
                    if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8)) =>
                {
                    frame.get(2).copied()
                }
                _ => None,
            })
            .expect("stalled seq 3 must not hide the base retry at 2100ms");
        assert_eq!(
            retx_seq, 1,
            "timeout probe must retransmit oldest unacked seq 1"
        );

        // Stalled seq 3 write submitted at t=10 eventually hits write_timeout_ms at t=5010.
        let wt_eff = c2.poll_timers(5_010);
        assert!(wt_eff
            .iter()
            .any(|e| matches!(e, CoordinatorEffect::Disconnect { .. })));
        let _ = c2
            .step_turn(
                5_011,
                Some(CoordinatorEvent::Disconnected {
                    device_id: d2,
                    handle: h2,
                    generation: g2,
                }),
                &mut a2,
            )
            .effects
            .into_vec();
        assert!(matches!(
            c2.lookup_result(5_011, &CallerId::new("r2-caller"), j2),
            ResultLookup::Completed(TerminalOutcome::TimedOut {
                phase: od_host::coordinator::types::TimeoutPhase::Write,
                ..
            })
        ));
    }
}

#[test]
fn r3_async_resume_and_conflict_clear_wake_driver_on_both_adapters() {
    let caller = CallerId::new("r3-caller");

    // 1. LocalCoordinatorDriver
    let local = LocalCoordinatorDriver::new(
        CoordinatorConfig::default(),
        MemoryStorage::default(),
        FakeAuthenticator::always_succeed(None),
    );
    let (lw, l_wakes) = counting_waker();
    local.register_driver_waker(lw);
    let ldev = local
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: lan_route("10.10.3.1"),
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("HW-R3-L".into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    let _lh = local
        .submit(
            0,
            caller.clone(),
            CallerPermissions::default(),
            ldev,
            RouteSelection::Automatic,
            JobSpec::Compound {
                steps: vec![CompoundStep::AwaitNextStep],
            },
        )
        .unwrap();
    let eff = local.poll_driver(0);
    let (lrid, lg) = find_connect(&eff);
    let _ = local.handle_event(
        1,
        CoordinatorEvent::Connected {
            device_id: ldev,
            route_id: lrid,
            handle: ConnectionHandle(3001),
            generation: lg,
        },
    );
    let _ = local.poll_driver(1); // Now at AwaitingNextStep.
    l_wakes.0.store(0, std::sync::atomic::Ordering::SeqCst);
    local
        .resume_compound_step(2, &caller, _lh.job_id(), Some(CompoundStep::ReadConfig))
        .unwrap();
    assert!(
        l_wakes.0.load(std::sync::atomic::Ordering::SeqCst) > 0,
        "LocalCoordinatorDriver must wake driver on resume_compound_step"
    );
    let next_eff = local.poll_driver(2);
    assert!(next_eff
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::Transmit { .. })));

    // 2. NativeCoordinatorDriver
    let native = NativeCoordinatorDriver::new(
        CoordinatorConfig::default(),
        MemoryStorage::default(),
        FakeAuthenticator::always_succeed(None),
    );
    let (nw, n_wakes) = counting_waker();
    native.register_driver_waker(nw);
    let ndev = native
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: lan_route("10.10.3.2"),
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("HW-R3-N".into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    let _nh = native
        .submit(
            0,
            caller.clone(),
            CallerPermissions::default(),
            ndev,
            RouteSelection::Automatic,
            JobSpec::Compound {
                steps: vec![CompoundStep::AwaitNextStep],
            },
        )
        .unwrap();
    let eff = native.poll_driver(0);
    let (nrid, ng) = find_connect(&eff);
    let _ = native.handle_event(
        1,
        CoordinatorEvent::Connected {
            device_id: ndev,
            route_id: nrid,
            handle: ConnectionHandle(3002),
            generation: ng,
        },
    );
    let _ = native.poll_driver(1);
    n_wakes.0.store(0, std::sync::atomic::Ordering::SeqCst);
    native
        .resume_compound_step(2, &caller, _nh.job_id(), Some(CompoundStep::ReadConfig))
        .unwrap();
    assert!(
        n_wakes.0.load(std::sync::atomic::Ordering::SeqCst) > 0,
        "NativeCoordinatorDriver must wake driver on resume_compound_step"
    );
    native.clear_provisional_conflicts(ndev);
}

#[test]
fn r4_pending_effects_hard_bound_under_stalled_driver_and_mass_drop() {
    let cfg = CoordinatorConfig {
        max_pending_driver_effects: 1,
        max_global_jobs: 4,
        ..CoordinatorConfig::default()
    };
    let drv = LocalCoordinatorDriver::new(
        cfg,
        MemoryStorage::default(),
        FakeAuthenticator::always_succeed(None),
    );
    let caller = CallerId::new("r4-caller");
    let dev = drv
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: lan_route("10.10.4.1"),
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("HW-R4".into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();

    let mut handles = Vec::new();
    for _ in 0..3 {
        handles.push(
            drv.submit(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap(),
        );
    }
    // Drive first job to Connected, then stall driver and drop all 3 handles.
    let eff = drv.poll_driver(0);
    let (rid, g1) = find_connect(&eff);
    let _ = drv.handle_event(
        1,
        CoordinatorEvent::Connected {
            device_id: dev,
            route_id: rid,
            handle: ConnectionHandle(4001),
            generation: g1,
        },
    );
    drop(handles);
    let peak = drv.pending_effect_count();
    assert!(
        peak > 0 && peak <= 3 * od_host::coordinator::async_adapter::MAX_TEARDOWN_EFFECTS_PER_JOB,
        "peak pending effects {peak} must obey reserved teardown allowance"
    );
    // Backpressure rejects new submissions while stalled effects remain.
    assert_eq!(
        drv.submit(
            2,
            caller,
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .err(),
        Some(RejectReason::DriverBackpressure)
    );
    let reassigned = DiscoveryObservation {
        route_kind: lan_route("10.10.4.1"),
        route_caps: RouteCapabilities::default(),
        display_name: None,
        hardware_key: Some(HardwareKey::Serial("replacement".into())),
        target_hint: None,
        panel_hint: None,
        payload: DiscoveryPayload::None,
    };
    let before = drv.snapshot();
    assert_eq!(
        drv.ingest_discovery_at(3, reassigned.clone()),
        Err(od_host::coordinator::async_adapter::DiscoveryError::DriverBackpressure)
    );
    assert_eq!(drv.snapshot(), before);
    let drained = drv.drain_pending_effects();
    assert_eq!(drained.len(), peak);
    assert_eq!(drv.pending_effect_count(), 0);
    assert_ne!(drv.ingest_discovery_at(4, reassigned).unwrap(), dev);
}

#[test]
fn r5_counter_exhaustion_fails_closed_without_panic_or_reuse() {
    let cfg = CoordinatorConfig::default();
    let caps = RouteCapabilities {
        supports_ordered_drain: true,
        ..RouteCapabilities::default()
    };
    let mut coord = Coordinator::new(cfg, MemoryStorage::default())
        .with_initial_drain_token(u64::MAX - 1)
        .with_initial_auth_req_id(u64::MAX - 1);
    let mut auth = FakeAuthenticator::always_succeed(None);
    let caller = CallerId::new("r5-caller");

    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: lan_route("10.10.5.1"),
                route_caps: caps,
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("HW-R5".into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();

    // First job uses DrainToken(u64::MAX).
    let j1 = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let (rid, g1) = find_connect(&eff);
    let h1 = ConnectionHandle(5001);
    let _ = coord
        .step_turn(
            1,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: rid,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let c1 = coord.cancel_job(2, &caller, j1).unwrap();
    let tok = c1
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::BeginOrderedDrain { drain_token, .. } => Some(*drain_token),
            _ => None,
        })
        .expect("u64::MAX drain token used once");
    let _ = coord
        .step_turn(
            3,
            Some(CoordinatorEvent::OrderedDrainCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                drain_token: tok,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    // Second job: drain_token exhausted -> must force full Disconnect (no token reuse!).
    let j2 = coord
        .submit_job(
            4,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let _ = coord.step_turn(4, None, &mut auth).effects.into_vec();
    let c2 = coord.cancel_job(5, &caller, j2).unwrap();
    assert!(
        c2.iter()
            .any(|e| matches!(e, CoordinatorEffect::Disconnect { .. })),
        "exhausted drain token must force Disconnect: {c2:?}"
    );
    assert!(
        !c2.iter()
            .any(|e| matches!(e, CoordinatorEffect::BeginOrderedDrain { .. })),
        "must not emit BeginOrderedDrain on exhausted token"
    );
    // Delayed old OrderedDrainCompleted callback with exhausted `tok` is ignored; Disconnect releases reservation
    // so successor j3 runs cleanly!
    let j3 = coord
        .submit_job(
            5,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    assert!(coord
        .step_turn(
            6,
            Some(CoordinatorEvent::OrderedDrainCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                drain_token: tok,
            }),
            &mut auth
        )
        .effects
        .into_vec()
        .is_empty());
    let eff = coord
        .step_turn(
            7,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(
        eff.iter()
            .any(|e| matches!(e, CoordinatorEffect::Connect { .. })),
        "successor j3 must not be stranded after exhausted drain-token disconnect"
    );
    assert_eq!(coord.lookup_result(7, &caller, j3), ResultLookup::Pending);

    // 2. AuthRequestId exhaustion across last two IDs (u64::MAX succeeds, then repeated failures) +
    //    delayed old AuthCompleted callback ignored without stranding reservation.
    {
        let mut c_auth = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default())
            .with_initial_auth_req_id(u64::MAX - 1);
        let mut deferred_auth = FakeAuthenticator {
            immediate_outcome: None,
            started_requests: Vec::new(),
        };
        let d_a = c_auth
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.10.5.2"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(HardwareKey::Serial("HW-R5-AUTH".into())),
                    target_hint: None,
                    panel_hint: Some((296, 128)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        let ja1 = c_auth
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                d_a,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0x55; 8], true)),
            )
            .unwrap();
        let eff = c_auth
            .step_turn(0, None, &mut deferred_auth)
            .effects
            .into_vec();
        let (ra, ga1) = find_connect(&eff);
        let ha1 = ConnectionHandle(5101);
        let eff = c_auth
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: d_a,
                    route_id: ra,
                    handle: ha1,
                    generation: ga1,
                }),
                &mut deferred_auth,
            )
            .effects
            .into_vec();
        let last_req = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::StartAuth { request_id, .. } => Some(*request_id),
                _ => None,
            })
            .expect("AuthRequestId(u64::MAX - 1) must be allocated");
        assert_eq!(last_req.0, u64::MAX - 1);
        let _ = c_auth.cancel_job(2, &caller, ja1).unwrap();
        let _ = c_auth
            .step_turn(
                3,
                Some(CoordinatorEvent::Disconnected {
                    device_id: d_a,
                    handle: ha1,
                    generation: ga1,
                }),
                &mut deferred_auth,
            )
            .effects
            .into_vec();
        // Repeated authenticated jobs after exhaustion fail closed cleanly without panic, reuse, or stranding.
        for (idx, t_base) in [(0u64, 10u64), (1u64, 20u64)] {
            let ja_fail = c_auth
                .submit_job(
                    t_base,
                    caller.clone(),
                    CallerPermissions::default(),
                    d_a,
                    RouteSelection::Automatic,
                    JobSpec::UploadImage(upload_spec(vec![0x55; 8], true)),
                )
                .unwrap();
            let eff = c_auth
                .step_turn(t_base, None, &mut deferred_auth)
                .effects
                .into_vec();
            let (_, ga) = find_connect(&eff);
            let ha = ConnectionHandle(5110 + idx);
            let conn_eff = c_auth
                .step_turn(
                    t_base + 1,
                    Some(CoordinatorEvent::Connected {
                        device_id: d_a,
                        route_id: ra,
                        handle: ha,
                        generation: ga,
                    }),
                    &mut deferred_auth,
                )
                .effects
                .into_vec();
            assert!(
                !conn_eff
                    .iter()
                    .any(|e| matches!(e, CoordinatorEffect::StartAuth { .. })),
                "exhausted auth_req_id must never reuse an ID"
            );
            // Delayed old AuthCompleted callback for u64::MAX is ignored.
            assert!(c_auth
                .step_turn(
                    t_base + 2,
                    Some(CoordinatorEvent::AuthCompleted {
                        device_id: d_a,
                        generation: ga,
                        request_id: last_req,
                        outcome: od_host::coordinator::ports::AuthOutcome::Authenticated {
                            expires_at: None,
                            session_tag: 1,
                        },
                    }),
                    &mut deferred_auth
                )
                .effects
                .into_vec()
                .is_empty());
            let _ = c_auth
                .step_turn(
                    t_base + 3,
                    Some(CoordinatorEvent::Disconnected {
                        device_id: d_a,
                        handle: ha,
                        generation: ga,
                    }),
                    &mut deferred_auth,
                )
                .effects
                .into_vec();
            assert!(matches!(
                c_auth.lookup_result(t_base + 3, &caller, ja_fail),
                ResultLookup::Completed(TerminalOutcome::Failed {
                    reason: FailureReason::AuthFailed(_),
                    ..
                })
            ));
            assert!(c_auth.snapshot().devices[0].active_job.is_none());
        }
    }

    // 3. WriteId exhaustion across last two IDs with pre-existing ConfirmDisplayBaseline recovery
    //    obligation: u64::MAX write succeeds on step 0, step 1 fails closed without losing recovery obligation,
    //    delayed old WriteCompleted(u64::MAX) is ignored, and repeated failure does not strand reservation.
    {
        use od_host::coordinator::ports::{
            RecoveryObligation, RecoveryRecord, Storage, StorageKey,
        };
        let hw_w = HardwareKey::Serial("HW-R5-WRITE".into());
        let sk_w = StorageKey::Hardware(hw_w.clone());
        let mut store = MemoryStorage::default();
        store.save_recovery_record(RecoveryRecord {
            job_id: od_host::coordinator::types::JobId(1),
            key: sk_w.clone(),
            step_index: 0,
            recorded_at_ms: 0,
            reason: "uncertain upload commit".into(),
            obligation: RecoveryObligation::ConfirmDisplayBaseline,
        });
        let mut c_w = Coordinator::new(CoordinatorConfig::default(), store)
            .with_initial_write_id(u64::MAX - 1);
        let d_w = c_w
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.10.5.3"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(hw_w),
                    target_hint: None,
                    panel_hint: Some((296, 128)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        assert!(c_w.snapshot().devices[0].needs_display_baseline);
        let jw = c_w
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                d_w,
                RouteSelection::Automatic,
                JobSpec::Compound {
                    steps: vec![
                        CompoundStep::ReadConfig,
                        CompoundStep::UploadImage(UploadImageSpec {
                            frame_bytes: vec![0x66; 8],
                            width: 296,
                            height: 128,
                            want_partial: false,
                            partial_rect: None,
                            new_etag: Some(0x9999),
                            refresh_mode: UploadRefreshMode::Full,
                            prefer_compression: false,
                            require_auth: false,
                            security: DirectSecurity::Plaintext,
                            drive_mode: None,
                        }),
                    ],
                },
            )
            .unwrap();
        let eff = c_w.step_turn(0, None, &mut auth).effects.into_vec();
        let (rw, gw1) = find_connect(&eff);
        let hw1 = ConnectionHandle(5201);
        let eff = c_w
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: d_w,
                    route_id: rw,
                    handle: hw1,
                    generation: gw1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_max = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .expect("WriteId(u64::MAX - 1) must be allocated on step 0");
        assert_eq!(w_max.0, u64::MAX - 1);
        let _ = c_w
            .step_turn(
                2,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: d_w,
                    handle: hw1,
                    generation: gw1,
                    write_id: w_max,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        // Completing step 0 advances to step 1, which hits write_id exhaustion and begins teardown.
        let step1_eff = c_w
            .step_turn(
                3,
                Some(CoordinatorEvent::Notification {
                    device_id: d_w,
                    handle: hw1,
                    generation: gw1,
                    frame: valid_flex_config_chunk(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(
            !step1_eff
                .iter()
                .any(|e| matches!(e, CoordinatorEffect::Transmit { .. })),
            "exhausted write_id must never reuse an ID on step 1"
        );
        // Delayed replay of WriteCompleted(u64::MAX) is ignored.
        assert!(c_w
            .step_turn(
                4,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: d_w,
                    handle: hw1,
                    generation: gw1,
                    write_id: w_max,
                }),
                &mut auth
            )
            .effects
            .into_vec()
            .is_empty());
        let _ = c_w
            .step_turn(
                5,
                Some(CoordinatorEvent::Disconnected {
                    device_id: d_w,
                    handle: hw1,
                    generation: gw1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(matches!(
            c_w.lookup_result(5, &caller, jw),
            ResultLookup::Completed(TerminalOutcome::Failed {
                reason: FailureReason::Transport(_),
                ..
            })
        ));
        // Repeated failure on next job also fails closed cleanly and preserves ConfirmDisplayBaseline!
        let jw2 = c_w
            .submit_job(
                6,
                caller.clone(),
                CallerPermissions::default(),
                d_w,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();
        let eff = c_w.step_turn(6, None, &mut auth).effects.into_vec();
        let (_, gw2) = find_connect(&eff);
        let hw2 = ConnectionHandle(5202);
        let _ = c_w
            .step_turn(
                7,
                Some(CoordinatorEvent::Connected {
                    device_id: d_w,
                    route_id: rw,
                    handle: hw2,
                    generation: gw2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = c_w
            .step_turn(
                8,
                Some(CoordinatorEvent::Disconnected {
                    device_id: d_w,
                    handle: hw2,
                    generation: gw2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(matches!(
            c_w.lookup_result(8, &caller, jw2),
            ResultLookup::Completed(TerminalOutcome::Failed {
                reason: FailureReason::Transport(_),
                ..
            })
        ));
        assert!(c_w.snapshot().devices[0].active_job.is_none());
        assert!(
            c_w.snapshot().devices[0].needs_display_baseline,
            "ConfirmDisplayBaseline recovery obligation must not be lost on write_id exhaustion"
        );
        assert!(!c_w.storage().load_recovery_records(&sk_w).is_empty());
    }

    // The last allocatable registry ID is u64::MAX - 1.
    {
        let mut c_reg = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default())
            .with_initial_registry_ids(u64::MAX - 1, u64::MAX - 1);
        let d_last = c_reg
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.10.5.10"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(HardwareKey::Serial("HW-R5-LAST".into())),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .expect("u64::MAX - 1 DeviceId and RouteId must succeed");
        assert_eq!(d_last.0, u64::MAX - 1);
        let before = c_reg.snapshot();
        for host in ["10.10.5.11", "10.10.5.12"] {
            assert!(
                c_reg
                    .ingest_discovery_at(
                        1,
                        DiscoveryObservation {
                            route_kind: lan_route(host),
                            route_caps: RouteCapabilities::default(),
                            display_name: None,
                            hardware_key: Some(HardwareKey::Serial(format!("HW-{host}"))),
                            target_hint: None,
                            panel_hint: None,
                            payload: DiscoveryPayload::None,
                        },
                    )
                    .is_err(),
                "exhausted DeviceId must fail closed repeatedly"
            );
            assert!(
                c_reg
                    .ingest_discovery_at(
                        2,
                        DiscoveryObservation {
                            route_kind: lan_route(host),
                            route_caps: RouteCapabilities::default(),
                            display_name: None,
                            hardware_key: Some(HardwareKey::Serial("HW-R5-LAST".into())),
                            target_hint: None,
                            panel_hint: None,
                            payload: DiscoveryPayload::None,
                        },
                    )
                    .is_err(),
                "exhausted RouteId must fail closed repeatedly"
            );
            c_reg.debug_check_invariants();
            assert_eq!(c_reg.snapshot(), before);
        }
    }
}

#[test]
fn r6_r7_r8_r9_combined_coverage_and_edge_cases() {
    // R8: active_step_results caller isolation while paused at AwaitNextStep with ConfigRead bytes.
    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let owner = CallerId::new("r8-owner");
    let intruder = CallerId::new("r8-intruder");
    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: lan_route("10.10.8.1"),
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("HW-R8".into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    let job = coord
        .submit_job(
            0,
            owner.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::Compound {
                steps: vec![CompoundStep::ReadConfig, CompoundStep::AwaitNextStep],
            },
        )
        .unwrap();
    let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let (rid, g1) = find_connect(&eff);
    let h1 = ConnectionHandle(8001);
    let eff = coord
        .step_turn(
            1,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: rid,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_cfg = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    let _ = coord
        .step_turn(
            2,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w_cfg,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let _ = coord
        .step_turn(
            3,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: valid_flex_config_chunk(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert_eq!(
        coord.active_step_results(&intruder, job),
        Err(od_host::coordinator::types::AccessError::Unauthorized)
    );
    assert!(matches!(
        coord.active_step_results(&owner, job),
        Ok([StepResult::ConfigRead {
            capabilities: Some(_),
            ..
        }])
    ));

    // R6: non-empty FlexTLV config without DisplayConfig clears stale drive_capabilities & supports_partial.
    let mut empty_flex = [0u8; 32];
    let b = od_proto::config::FlexBuilder::new(&mut empty_flex).unwrap();
    let empty_bytes = b.finish().unwrap();
    let mut chunk_empty = vec![wire::RESP_ACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0];
    chunk_empty.extend_from_slice(&(empty_bytes.len() as u16).to_le_bytes());
    chunk_empty.extend_from_slice(empty_bytes);

    coord
        .resume_compound_step(4, &owner, job, Some(CompoundStep::ReadConfig))
        .unwrap();
    let eff = coord.step_turn(4, None, &mut auth).effects.into_vec();
    let w_cfg2 = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    let _ = coord
        .step_turn(
            5,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w_cfg2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let _ = coord
        .step_turn(
            6,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: chunk_empty,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let snap = coord.snapshot();
    assert!(
        snap.devices[0].drive_capabilities.is_none(),
        "non-empty config without capabilities must clear stale drive_capabilities"
    );
    assert!(!snap.devices[0].transfer_capabilities.supports_partial);
    assert!(!snap.devices[0].transfer_capabilities.is_1bpp);

    // Establish that stale capabilities from the earlier valid config CANNOT authorize the next partial upload:
    // zero outbound Transmit frames are emitted and the job fails closed with FailureReason::Protocol.
    let j_stale_partial = coord
        .submit_job(
            7,
            owner.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(UploadImageSpec {
                frame_bytes: vec![0x99; 8],
                width: 296,
                height: 128,
                want_partial: true,
                partial_rect: Some(od_proto::drive_modes::PartialRect {
                    x: 0,
                    y: 0,
                    w: 8,
                    h: 8,
                }),
                new_etag: Some(0x7777),
                refresh_mode: UploadRefreshMode::Partial,
                prefer_compression: false,
                require_auth: false,
                security: DirectSecurity::Plaintext,
                drive_mode: None,
            }),
        )
        .unwrap();
    let stale_eff = coord.step_turn(7, None, &mut auth).effects.into_vec();
    assert!(
        !stale_eff
            .iter()
            .any(|e| matches!(e, CoordinatorEffect::Transmit { .. })),
        "stale capabilities must not authorize any partial upload transmit: {stale_eff:?}"
    );
    let _ = coord
        .step_turn(
            8,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord.lookup_result(8, &owner, j_stale_partial),
        ResultLookup::Completed(TerminalOutcome::Failed {
            reason: FailureReason::Protocol(_),
            ..
        })
    ));

    // R6 (A2 closeout): uncertain baseline -> confirmed full replacement -> storage reload -> valid partial upload.
    {
        let mut c1 = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let mut auth1 = FakeAuthenticator::always_succeed(None);
        let caller = CallerId::new("r6-reload");
        let obs = DiscoveryObservation {
            route_kind: lan_route("10.16.0.1"),
            route_caps: RouteCapabilities::default(),
            display_name: Some("TagR6".into()),
            hardware_key: Some(HardwareKey::Serial("HW-R6-RELOAD".into())),
            target_hint: Some(FirmwareTarget::Esp32),
            panel_hint: Some((296, 128)),
            payload: DiscoveryPayload::None,
        };
        let d1 = c1.ingest_discovery_at(0, obs.clone()).unwrap();
        let caps = TransferCapabilities {
            supports_pipe: false,
            supports_compression: false,
            supports_partial: true,
            is_1bpp: true,
        };
        c1.set_transfer_capabilities(d1, caps);

        // Helper closure to drive one Direct upload through START -> DATA -> END -> optional disconnect/complete.
        let drive_direct = |c: &mut Coordinator<MemoryStorage>,
                            a: &mut FakeAuthenticator,
                            t_base: u64,
                            d: od_host::coordinator::types::DeviceId,
                            h: ConnectionHandle,
                            g: ConnectionGeneration,
                            mut eff: Vec<CoordinatorEffect>,
                            start_cmd: u8,
                            drop_after_end: bool| {
            let mut t = t_base;
            let w_start = eff
                .iter()
                .find_map(|e| match e {
                    CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                    _ => None,
                })
                .unwrap();
            let _ = c
                .step_turn(
                    t,
                    Some(CoordinatorEvent::WriteCompleted {
                        device_id: d,
                        handle: h,
                        generation: g,
                        write_id: w_start,
                    }),
                    a,
                )
                .effects
                .into_vec();
            t += 1;
            eff = c
                .step_turn(
                    t,
                    Some(CoordinatorEvent::Notification {
                        device_id: d,
                        handle: h,
                        generation: g,
                        frame: vec![wire::RESP_ACK as u8, start_cmd],
                    }),
                    a,
                )
                .effects
                .into_vec();
            let w_data = eff
                .iter()
                .find_map(|e| match e {
                    CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                    _ => None,
                })
                .unwrap();
            t += 1;
            let _ = c
                .step_turn(
                    t,
                    Some(CoordinatorEvent::WriteCompleted {
                        device_id: d,
                        handle: h,
                        generation: g,
                        write_id: w_data,
                    }),
                    a,
                )
                .effects
                .into_vec();
            t += 1;
            eff = c
                .step_turn(
                    t,
                    Some(CoordinatorEvent::Notification {
                        device_id: d,
                        handle: h,
                        generation: g,
                        frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_DATA as u8],
                    }),
                    a,
                )
                .effects
                .into_vec();
            let w_end = eff
                .iter()
                .find_map(|e| match e {
                    CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                    _ => None,
                })
                .unwrap();
            t += 1;
            let _ = c
                .step_turn(
                    t,
                    Some(CoordinatorEvent::WriteCompleted {
                        device_id: d,
                        handle: h,
                        generation: g,
                        write_id: w_end,
                    }),
                    a,
                )
                .effects
                .into_vec();
            t += 1;
            if drop_after_end {
                let _ = c
                    .step_turn(
                        t,
                        Some(CoordinatorEvent::Disconnected {
                            device_id: d,
                            handle: h,
                            generation: g,
                        }),
                        a,
                    )
                    .effects
                    .into_vec();
            } else {
                let _ = c
                    .step_turn(
                        t,
                        Some(CoordinatorEvent::Notification {
                            device_id: d,
                            handle: h,
                            generation: g,
                            frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8],
                        }),
                        a,
                    )
                    .effects
                    .into_vec();
                t += 1;
                let _ = c
                    .step_turn(
                        t,
                        Some(CoordinatorEvent::Notification {
                            device_id: d,
                            handle: h,
                            generation: g,
                            frame: vec![
                                wire::RESP_ACK as u8,
                                wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
                            ],
                        }),
                        a,
                    )
                    .effects
                    .into_vec();
            }
            t
        };

        // 1. Trigger uncertain Direct commit -> needs_display_baseline = true.
        let j_unc = c1
            .submit_job(
                1,
                caller.clone(),
                CallerPermissions::default(),
                d1,
                RouteSelection::Automatic,
                JobSpec::UploadImage(UploadImageSpec {
                    frame_bytes: vec![0x11; 8],
                    width: 296,
                    height: 128,
                    want_partial: false,
                    partial_rect: None,
                    new_etag: Some(0x1001),
                    refresh_mode: UploadRefreshMode::Full,
                    prefer_compression: false,
                    require_auth: false,
                    security: DirectSecurity::Plaintext,
                    drive_mode: None,
                }),
            )
            .unwrap();
        let eff = c1.step_turn(1, None, &mut auth1).effects.into_vec();
        let (rid, g1) = find_connect(&eff);
        let h1 = ConnectionHandle(8601);
        let eff = c1
            .step_turn(
                2,
                Some(CoordinatorEvent::Connected {
                    device_id: d1,
                    route_id: rid,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth1,
            )
            .effects
            .into_vec();
        let t = drive_direct(
            &mut c1,
            &mut auth1,
            3,
            d1,
            h1,
            g1,
            eff,
            wire::CMD_DIRECT_WRITE_START as u8,
            true,
        );
        assert!(matches!(
            c1.lookup_result(t, &caller, j_unc),
            ResultLookup::Completed(TerminalOutcome::UnknownDeviceOutcome { .. })
        ));
        assert!(c1.snapshot().devices[0].needs_reconciliation);
        assert!(c1.snapshot().devices[0].needs_display_baseline);

        // Reconcile config first to clear ValidateConfiguration while ConfirmDisplayBaseline remains.
        let j_rec = c1
            .submit_job(
                t + 1,
                caller.clone(),
                CallerPermissions::default(),
                d1,
                RouteSelection::Automatic,
                JobSpec::ReconcileState,
            )
            .unwrap();
        let eff = c1.step_turn(t + 1, None, &mut auth1).effects.into_vec();
        let (rid_r, g_r) = find_connect(&eff);
        let h_r = ConnectionHandle(8600);
        let eff = c1
            .step_turn(
                t + 2,
                Some(CoordinatorEvent::Connected {
                    device_id: d1,
                    route_id: rid_r,
                    handle: h_r,
                    generation: g_r,
                }),
                &mut auth1,
            )
            .effects
            .into_vec();
        let w_rec = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = c1
            .step_turn(
                t + 3,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: d1,
                    handle: h_r,
                    generation: g_r,
                    write_id: w_rec,
                }),
                &mut auth1,
            )
            .effects
            .into_vec();
        let _ = c1
            .step_turn(
                t + 4,
                Some(CoordinatorEvent::Notification {
                    device_id: d1,
                    handle: h_r,
                    generation: g_r,
                    frame: valid_flex_config_chunk(),
                }),
                &mut auth1,
            )
            .effects
            .into_vec();
        assert!(matches!(
            c1.lookup_result(t + 4, &caller, j_rec),
            ResultLookup::Completed(TerminalOutcome::Completed(_))
        ));
        assert!(!c1.snapshot().devices[0].needs_reconciliation);
        assert!(c1.snapshot().devices[0].needs_display_baseline);
        c1.set_transfer_capabilities(d1, caps);
        let t = t + 4;

        // 2. Confirmed full replacement clears needs_display_baseline and persists PartialState.
        let j_full = c1
            .submit_job(
                t + 1,
                caller.clone(),
                CallerPermissions::default(),
                d1,
                RouteSelection::Automatic,
                JobSpec::UploadImage(UploadImageSpec {
                    frame_bytes: vec![0x33; 8],
                    width: 296,
                    height: 128,
                    want_partial: false,
                    partial_rect: None,
                    new_etag: Some(0xABCD_1234),
                    refresh_mode: UploadRefreshMode::Full,
                    prefer_compression: false,
                    require_auth: false,
                    security: DirectSecurity::Plaintext,
                    drive_mode: None,
                }),
            )
            .unwrap();
        let eff = c1.step_turn(t + 1, None, &mut auth1).effects.into_vec();
        let t2 = drive_direct(
            &mut c1,
            &mut auth1,
            t + 2,
            d1,
            h_r,
            g_r,
            eff,
            wire::CMD_DIRECT_WRITE_START as u8,
            false,
        );
        assert!(matches!(
            c1.lookup_result(t2, &caller, j_full),
            ResultLookup::Completed(TerminalOutcome::Completed(_))
        ));
        assert!(!c1.snapshot().devices[0].needs_display_baseline);

        // 3. Reload persisted storage into a fresh Coordinator and run a valid partial upload.
        let persisted = c1.storage().clone();
        let mut c2 = Coordinator::new(CoordinatorConfig::default(), persisted);
        let mut auth2 = FakeAuthenticator::always_succeed(None);
        let d2 = c2.ingest_discovery_at(0, obs).unwrap();
        c2.set_transfer_capabilities(d2, caps);
        assert!(!c2.snapshot().devices[0].needs_display_baseline);
        let j_part = c2
            .submit_job(
                1,
                caller.clone(),
                CallerPermissions::default(),
                d2,
                RouteSelection::Automatic,
                JobSpec::UploadImage(UploadImageSpec {
                    frame_bytes: vec![0x44; 16],
                    width: 296,
                    height: 128,
                    want_partial: true,
                    partial_rect: Some(od_proto::drive_modes::PartialRect {
                        x: 0,
                        y: 0,
                        w: 8,
                        h: 8,
                    }),
                    new_etag: Some(0xABCD_5678),
                    refresh_mode: UploadRefreshMode::Partial,
                    prefer_compression: false,
                    require_auth: false,
                    security: DirectSecurity::Plaintext,
                    drive_mode: None,
                }),
            )
            .unwrap();
        let eff = c2.step_turn(1, None, &mut auth2).effects.into_vec();
        let (rid3, g3) = find_connect(&eff);
        let h3 = ConnectionHandle(8603);
        let eff = c2
            .step_turn(
                2,
                Some(CoordinatorEvent::Connected {
                    device_id: d2,
                    route_id: rid3,
                    handle: h3,
                    generation: g3,
                }),
                &mut auth2,
            )
            .effects
            .into_vec();
        let t3 = drive_direct(
            &mut c2,
            &mut auth2,
            3,
            d2,
            h3,
            g3,
            eff,
            wire::CMD_PARTIAL_WRITE_START as u8,
            false,
        );
        match c2.lookup_result(t3, &caller, j_part) {
            ResultLookup::Completed(TerminalOutcome::Completed(res)) => {
                assert!(matches!(
                    res.steps.as_slice(),
                    [StepResult::ImageUploaded {
                        is_partial: true,
                        etag: Some(0xABCD_5678),
                        ..
                    }]
                ));
            }
            other => panic!("expected completed partial upload, got {other:?}"),
        }
    }
}

#[test]
fn r7_a3_early_bare_ack_a4_stale_token_on_second_drain_a5_tie_handoff_and_a6_final_offset_hole() {
    // 1. A3: fresh ACK arriving *between* bare START transmit and WriteCompleted(w_bare_start)
    //    advances exactly once on WriteCompleted.
    {
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let mut auth = FakeAuthenticator::always_succeed(None);
        let caller = CallerId::new("r7-a3");
        let dev = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.17.3.1"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(HardwareKey::Serial("HW-R7-A3".into())),
                    target_hint: None,
                    panel_hint: Some((296, 128)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        coord.set_transfer_capabilities(
            dev,
            TransferCapabilities {
                supports_pipe: false,
                supports_compression: true,
                supports_partial: false,
                is_1bpp: false,
            },
        );
        let _j = coord
            .submit_job(
                0,
                caller,
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(UploadImageSpec {
                    new_etag: Some(0x1234_5678),
                    ..upload_spec(vec![0x77; 16], false)
                }),
            )
            .unwrap();
        let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
        let (rid, g1) = find_connect(&eff);
        let h1 = ConnectionHandle(7301);
        let eff = coord
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_comp = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                2,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: w_comp,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff = coord
            .step_turn(
                3,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: vec![0xFF, 0xFF],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_bare = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit {
                    write_id, frame, ..
                } if frame == &vec![0x00, wire::CMD_DIRECT_WRITE_START as u8] => Some(*write_id),
                _ => None,
            })
            .unwrap();
        // Inject genuine fresh bare-START ACK *before* WriteCompleted(w_bare).
        let pre_eff = coord
            .step_turn(
                4,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(pre_eff.is_empty());
        let done_eff = coord
            .step_turn(
                5,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: w_bare,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let data_tx_count = done_eff
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    CoordinatorEffect::Transmit { frame, .. }
                        if frame.starts_with(&[0x00, wire::CMD_DIRECT_WRITE_DATA as u8])
                )
            })
            .count();
        assert_eq!(
            data_tx_count, 1,
            "must advance exactly once on WriteCompleted"
        );
    }

    // 2. A4: Drain A (T1), reuse link for B, cancel B (T2), replay T1 while B drains ->
    //    C remains queued until T2 arrives.
    {
        let caps = RouteCapabilities {
            supports_ordered_drain: true,
            ..RouteCapabilities::default()
        };
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let mut auth = FakeAuthenticator::always_succeed(None);
        let caller = CallerId::new("r7-a4");
        let dev = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.17.4.1"),
                    route_caps: caps,
                    display_name: None,
                    hardware_key: Some(HardwareKey::Serial("HW-R7-A4".into())),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        let ja = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();
        let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
        let (rid, g1) = find_connect(&eff);
        let h1 = ConnectionHandle(7401);
        let _ = coord
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let ca = coord.cancel_job(2, &caller, ja).unwrap();
        let t1 = ca
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::BeginOrderedDrain { drain_token, .. } => Some(*drain_token),
                _ => None,
            })
            .unwrap();
        let jb = coord
            .submit_job(
                2,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();
        let jc = coord
            .submit_job(
                2,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();
        let _ = coord
            .step_turn(
                3,
                Some(CoordinatorEvent::OrderedDrainCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    drain_token: t1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let cb = coord.cancel_job(4, &caller, jb).unwrap();
        let t2 = cb
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::BeginOrderedDrain { drain_token, .. } => Some(*drain_token),
                _ => None,
            })
            .unwrap();
        assert_ne!(t1, t2);
        // Replay T1 while B drains -> ignored, C stays queued (no Transmit).
        let replay = coord
            .step_turn(
                5,
                Some(CoordinatorEvent::OrderedDrainCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    drain_token: t1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(replay.is_empty());
        assert_eq!(coord.lookup_result(5, &caller, jc), ResultLookup::Pending);
        // Deliver T2 -> B finishes and C starts + transmits!
        let ok = coord
            .step_turn(
                6,
                Some(CoordinatorEvent::OrderedDrainCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    drain_token: t2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(ok
            .iter()
            .any(|e| matches!(e, CoordinatorEffect::Transmit { .. })));
    }

    // 3. A5: tie & successor handoff after expiry.
    {
        let cfg = CoordinatorConfig {
            reservation_idle_timeout_ms: 50,
            ..CoordinatorConfig::default()
        };
        let mut coord = Coordinator::new(cfg, MemoryStorage::default());
        let mut auth = FakeAuthenticator::always_succeed(None);
        let caller = CallerId::new("r7-a5");
        let dev = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.17.5.1"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(HardwareKey::Serial("HW-R7-A5".into())),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        let j1 = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::Compound {
                    steps: vec![CompoundStep::AwaitNextStep],
                },
            )
            .unwrap();
        let j2 = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();
        let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
        let (rid, g1) = find_connect(&eff);
        let h1 = ConnectionHandle(7501);
        let _ = coord
            .step_turn(
                10,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        // 3a. Before the tie (59 < 60): resume succeeds!
        let mut c_before = Coordinator::new(
            CoordinatorConfig {
                reservation_idle_timeout_ms: 50,
                ..CoordinatorConfig::default()
            },
            MemoryStorage::default(),
        );
        let d_b = c_before
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.17.5.0"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(HardwareKey::Serial("HW-R7-A5-PRE".into())),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        let jb1 = c_before
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                d_b,
                RouteSelection::Automatic,
                JobSpec::Compound {
                    steps: vec![CompoundStep::AwaitNextStep],
                },
            )
            .unwrap();
        let eff_b = c_before.step_turn(0, None, &mut auth).effects.into_vec();
        let (rb, gb) = find_connect(&eff_b);
        let hb = ConnectionHandle(7500);
        let _ = c_before
            .step_turn(
                10,
                Some(CoordinatorEvent::Connected {
                    device_id: d_b,
                    route_id: rb,
                    handle: hb,
                    generation: gb,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert_eq!(
            c_before.resume_compound_step(59, &caller, jb1, None),
            Ok(())
        );
        let _ = c_before.step_turn(59, None, &mut auth).effects.into_vec();
        assert!(matches!(
            c_before.lookup_result(59, &caller, jb1),
            ResultLookup::Completed(TerminalOutcome::Completed(_))
        ));

        // 3b. At the tie (60 == 60): Expired, and successor j2 starts AND completes cleanly after disconnect.
        assert_eq!(
            coord.resume_compound_step(60, &caller, j1, None),
            Err(od_host::coordinator::types::ResumeStepError::Expired)
        );
        let _ = coord.drain_housekeeping_effects();
        let eff = coord
            .step_turn(
                61,
                Some(CoordinatorEvent::Disconnected {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let (rid2, g2) = find_connect(&eff);
        let h2 = ConnectionHandle(7502);
        let eff2 = coord
            .step_turn(
                62,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid2,
                    handle: h2,
                    generation: g2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_j2 = eff2
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                63,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                    write_id: w_j2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                64,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                    frame: valid_flex_config_chunk(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(matches!(
            coord.lookup_result(64, &caller, j2),
            ResultLookup::Completed(TerminalOutcome::Completed(_))
        ));

        // 3c. Strictly after the tie (65 > 60) without intervening poll: Expired + successor handoff.
        let j3 = coord
            .submit_job(
                70,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::Compound {
                    steps: vec![CompoundStep::AwaitNextStep],
                },
            )
            .unwrap();
        let j4 = coord
            .submit_job(
                70,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();
        let _ = coord.step_turn(70, None, &mut auth).effects.into_vec(); // idle_deadline = 70 + 50 = 120 on reused h2/g2.
        assert_eq!(
            coord.resume_compound_step(125, &caller, j3, None),
            Err(od_host::coordinator::types::ResumeStepError::Expired)
        );
        let _ = coord.drain_housekeeping_effects();
        let eff4 = coord
            .step_turn(
                126,
                Some(CoordinatorEvent::Disconnected {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(eff4
            .iter()
            .any(|e| matches!(e, CoordinatorEffect::Connect { .. })));
        assert_eq!(coord.lookup_result(126, &caller, j4), ResultLookup::Pending);
    }

    // 4. A6: uncompressed full-frame Pipe final-offset SACK hole -> repair -> zero explicit END ->
    //    early PipeEvent::Complete deferred until final WriteCompleted(PipeData).
    {
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let mut auth = FakeAuthenticator::always_succeed(None);
        let caller = CallerId::new("r7-a6");
        let dev = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.17.6.1"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(HardwareKey::Serial("HW-R7-A6".into())),
                    target_hint: None,
                    panel_hint: Some((296, 128)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        coord.set_transfer_capabilities(
            dev,
            TransferCapabilities {
                supports_pipe: true,
                supports_compression: false,
                supports_partial: false,
                is_1bpp: false,
            },
        );
        let payload = vec![0xA6; 20];
        let j = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(payload.clone(), false)),
            )
            .unwrap();
        let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
        let (rid, g1) = find_connect(&eff);
        let h1 = ConnectionHandle(7601);
        let eff = coord
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_start = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                2,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: w_start,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        // Negotiate effective_payload_cap = 10 -> 20 bytes spans 2 frames (seq 0 and seq 1).
        let eff = coord
            .step_turn(
                3,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: pipe_start_ack_le(10 + wire::PIPE_FRAME_OVERHEAD as u16),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let data_tx: Vec<_> = eff
            .iter()
            .filter_map(|e| match e {
                CoordinatorEffect::Transmit {
                    write_id, frame, ..
                } => Some((*write_id, frame.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(data_tx.len(), 2, "must queue both seq 0 and seq 1");
        for (wid, _) in &data_tx {
            let _ = coord
                .step_turn(
                    4,
                    Some(CoordinatorEvent::WriteCompleted {
                        device_id: dev,
                        handle: h1,
                        generation: g1,
                        write_id: *wid,
                    }),
                    &mut auth,
                )
                .effects
                .into_vec();
        }
        // SACK with highest = 1 and mask = 0 (seq 1 acked, seq 0 missing!) triggers retransmit of seq 0.
        let hole_eff = coord
            .step_turn(
                5,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: pipe_sack_le(1, 0),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let retx_tx: Vec<_> = hole_eff
            .iter()
            .filter_map(|e| match e {
                CoordinatorEffect::Transmit {
                    write_id, frame, ..
                } => Some((*write_id, frame.clone())),
                _ => None,
            })
            .collect();
        // pipe_start_ack_le negotiates resp_flags = 0 (Go-Back-N rewind), so hole recovery
        // retransmits both seq 0 and seq 1.
        assert_eq!(
            retx_tx.len(),
            2,
            "final-offset SACK hole with rewind must retransmit seq 0 and seq 1"
        );
        assert_eq!(retx_tx[0].1[2], 0, "first retransmit sequence must be 0");
        assert_eq!(&retx_tx[0].1[3..], &payload[..10]);
        assert_eq!(retx_tx[1].1[2], 1, "second retransmit sequence must be 1");
        assert_eq!(&retx_tx[1].1[3..], &payload[10..]);
        assert!(
            !hole_eff
                .iter()
                .any(|e| matches!(e, CoordinatorEffect::Transmit { frame, .. } if frame[1] == wire::CMD_PIPE_WRITE_END as u8)),
            "uncompressed full-frame Pipe must never send explicit END"
        );
        // Deliver SACK(highest=1, mask=0b01 -> window_base=2) + automatic EndAcked + Complete BEFORE retransmits finish!
        let _ = coord
            .step_turn(
                6,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: pipe_sack_le(1, 0b01),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                7,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: pipe_end_ack(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let early_comp = coord
            .step_turn(
                8,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: pipe_refresh_complete(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(
            !early_comp
                .iter()
                .any(|e| matches!(e, CoordinatorEffect::JobTerminal { .. })),
            "PipeEvent::Complete must be deferred while retransmit PipeData writes are still in flight"
        );
        let mid_eff = coord
            .step_turn(
                9,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: retx_tx[0].0,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(
            !mid_eff
                .iter()
                .any(|e| matches!(e, CoordinatorEffect::JobTerminal { .. })),
            "PipeEvent::Complete must remain deferred while retx_tx[1] is still in flight"
        );
        assert_eq!(coord.lookup_result(9, &caller, j), ResultLookup::Pending);
        let final_eff = coord
            .step_turn(
                10,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: retx_tx[1].0,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(
            final_eff.iter().any(|e| matches!(
                e,
                CoordinatorEffect::JobTerminal {
                    job_id,
                    outcome: TerminalOutcome::Completed(_),
                    ..
                } if *job_id == j
            )),
            "final PipeData completion must complete the job: final_eff={final_eff:?}"
        );
        assert!(
            !final_eff.iter().any(|e| matches!(
                e,
                CoordinatorEffect::RetireReceivePath { .. } | CoordinatorEffect::Disconnect { .. }
            )),
            "healthy completion must reuse the link without tearing down: final_eff={final_eff:?}"
        );
        assert!(matches!(
            coord.lookup_result(10, &caller, j),
            ResultLookup::Completed(TerminalOutcome::Completed(_))
        ));

        // 4b. Selective Repeat (`PIPE_RESP_FLAG_SELECTIVE_REPEAT`) final-offset SACK hole:
        //     only the missing hole (seq 0) is retransmitted (not seq 1), zero explicit END.
        let payload_sr = vec![0xB7; 20];
        let j_sr = coord
            .submit_job(
                20,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(payload_sr.clone(), false)),
            )
            .unwrap();
        let eff = coord.step_turn(20, None, &mut auth).effects.into_vec();
        let w_sr_start = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                21,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: w_sr_start,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff = coord
            .step_turn(
                22,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: pipe_start_ack_le_flags(
                        10 + wire::PIPE_FRAME_OVERHEAD as u16,
                        wire::PIPE_RESP_FLAG_SELECTIVE_REPEAT as u8,
                    ),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let sr_data: Vec<_> = eff
            .iter()
            .filter_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .collect();
        assert_eq!(sr_data.len(), 2);
        for wid in sr_data {
            let _ = coord
                .step_turn(
                    23,
                    Some(CoordinatorEvent::WriteCompleted {
                        device_id: dev,
                        handle: h1,
                        generation: g1,
                        write_id: wid,
                    }),
                    &mut auth,
                )
                .effects
                .into_vec();
        }
        let sr_hole = coord
            .step_turn(
                24,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: pipe_sack_le(1, 0),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let sr_retx: Vec<_> = sr_hole
            .iter()
            .filter_map(|e| match e {
                CoordinatorEffect::Transmit {
                    write_id, frame, ..
                } => Some((*write_id, frame.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            sr_retx.len(),
            1,
            "selective-repeat SACK hole must retransmit ONLY missing seq 0"
        );
        assert_eq!(sr_retx[0].1[2], 0);
        assert_eq!(&sr_retx[0].1[3..], &payload_sr[..10]);
        let _ = coord
            .step_turn(
                25,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: pipe_sack_le(1, 0b01),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                26,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: pipe_end_ack(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                27,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: pipe_refresh_complete(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert_eq!(
            coord.lookup_result(27, &caller, j_sr),
            ResultLookup::Pending
        );
        let _ = coord
            .step_turn(
                28,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: sr_retx[0].0,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(matches!(
            coord.lookup_result(28, &caller, j_sr),
            ResultLookup::Completed(TerminalOutcome::Completed(_))
        ));

        // 4c. Lost final acknowledgement on uncompressed full-frame Pipe (after all bytes queued ->
        //     auto-commit possible on device) MUST preserve uncertainty & recovery barriers!
        let j_lost = coord
            .submit_job(
                30,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0xC8; 10], false)),
            )
            .unwrap();
        let eff = coord.step_turn(30, None, &mut auth).effects.into_vec();
        let w_lstart = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                31,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: w_lstart,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff = coord
            .step_turn(
                32,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: pipe_start_ack_le_flags(
                        10 + wire::PIPE_FRAME_OVERHEAD as u16,
                        wire::PIPE_RESP_FLAG_SELECTIVE_REPEAT as u8,
                    ),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_ldata = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                33,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: w_ldata,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        // Lose all final ACKs and expire upload_inactivity_timeout_ms (default 30_000ms -> 30_050ms).
        let _ = coord.poll_timers(30_050);
        let _ = coord
            .step_turn(
                30_051,
                Some(CoordinatorEvent::Disconnected {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(matches!(
            coord.lookup_result(30_051, &caller, j_lost),
            ResultLookup::Completed(TerminalOutcome::UnknownDeviceOutcome { .. })
        ));
        let snap = coord.snapshot();
        assert!(
            snap.devices[0].needs_reconciliation && snap.devices[0].needs_display_baseline,
            "lost final ACK after full uncompressed Pipe payload queued must preserve uncertainty barriers"
        );
    }
}

/// Complete coverage matrix for OD-107 §7's seven concrete scenarios:
/// 1. §7.1 Unified two-tag scenario (`ConfigRead` + compressed `UploadImage` on Tag A, queued upload
///    on Tag A, concurrent Tag B job, Tag A cancel + delayed upload replies -> zero false completion
///    on Tag A's queued job while Tag B completes concurrently): `r9_two_simultaneous_tags_and_section7_coverage_matrix` (Part 1).
/// 2. §7.2 Automatic route fallback & `attempted_routes` failure diagnostics (LAN transient fail -> single
///    BLE fallback -> `Completed`; no second fallback + populated `attempted_routes` when BLE also fails;
///    forbidden fallback on `IdentityMismatch` and `PermissionDenied`): `r9_two_simultaneous_tags_and_section7_coverage_matrix` (Part 2).
/// 3. §7.3 Dependent compound steps (`[ReadConfig, AwaitNextStep]` -> `active_step_results` -> async
///    `resume_compound_step` wakeup) & multi-step `[UploadImage, PlannedReconnect(verify_identity: true),
///    UploadImage(require_auth: true)]` with Reboot ETag invalidation, stale pre-reconnect auth clear,
///    fresh post-reconnect auth, and competing queued caller: `r3_async_resume_and_conflict_clear_wake_driver_on_both_adapters`,
///    `ac6_planned_reconnect_ident_verification_mid_upload_auth_expiry_and_coalescing`, and Part 3 below.
/// 4. §7.4 Live-link ordered drain (`BeginOrderedDrain` without `Disconnect` + delayed `START ACK`/`SACK`/
///    `END ACK`/`REFRESH_SUCCESS` + successor reuse on same `(handle, generation)`), retired deadline
///    non-interference, and `u32::MAX` (`4_294_967_295` ms) `od_proto::session::Ms` clock wrap during
///    an active upload: `a4_tokenized_ordered_drain_exclusivity_stale_token_and_timeout_teardown` and Part 4 below.
/// 5. §7.5 Deterministic before/at/after checks for `TimeoutPhase::{Auth, Write, Refresh}` (`Refresh`
///    timeout recording `UnknownDeviceOutcome` + reconciliation barrier) and active-job
///    `Cancelled { cleanup_completed: false, .. }`: Part 5 below.
/// 6. §7.6 Async future `Drop` across all 5 await stages (queued, connecting, authenticating, awaiting ACK,
///    awaiting refresh) with live `SharedFakeClock`, full `cleanup_timeout_ms` budget, zero leaked
///    bytes/timers, and clean successor completion: `b1_b2_b3_bounds_metadata_accounting_trust_boundary_and_injected_clock`,
///    `native_adapter_future_waker_progress_stream_and_drop_clock_sync`, and Part 6 below.
/// 7. §7.7 Exact `N` and `N + 1` capacity boundaries for `max_global_jobs` (`GlobalQueueFull`),
///    `max_retained_bytes_per_device` (`DeviceBytesExceeded`), and `max_global_retained_bytes`
///    (`GlobalBytesExceeded`): Part 7 below.
#[test]
fn r9_two_simultaneous_tags_and_section7_coverage_matrix() {
    use od_host::coordinator::ports::{AuthOutcome, SharedFakeClock};
    use od_host::coordinator::types::{ConnectFailureKind, TimeoutPhase};

    // --- Part 1 (§7.1): Unified two-tag scenario ---
    {
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let mut auth = FakeAuthenticator::always_succeed(None);
        let c_a = CallerId::new("tag-a-caller");
        let c_b = CallerId::new("tag-b-caller");

        let tag_a = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.19.0.1"),
                    route_caps: RouteCapabilities {
                        supports_ordered_drain: true,
                        ..RouteCapabilities::default()
                    },
                    display_name: Some("TagA".into()),
                    hardware_key: Some(HardwareKey::Serial("TAG-A".into())),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        let tag_b = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: ble_route("BB:BB:BB:00:00:02"),
                    route_caps: RouteCapabilities::default(),
                    display_name: Some("TagB".into()),
                    hardware_key: Some(HardwareKey::Serial("TAG-B".into())),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();

        // Tag A active job: [ReadConfig, UploadImage(compressed via ZlibRsEncoder)].
        let ja1 = coord
            .submit_job(
                0,
                c_a.clone(),
                CallerPermissions::default(),
                tag_a,
                RouteSelection::Automatic,
                JobSpec::Compound {
                    steps: vec![
                        CompoundStep::ReadConfig,
                        CompoundStep::UploadImage(upload_spec(vec![0xA1; 32], false)),
                    ],
                },
            )
            .unwrap();
        // Tag A queued upload-expecting job:
        let ja2 = coord
            .submit_job(
                0,
                c_a.clone(),
                CallerPermissions::default(),
                tag_a,
                RouteSelection::Automatic,
                JobSpec::UploadImage(UploadImageSpec {
                    prefer_compression: false,
                    ..upload_spec(vec![0xA2; 8], false)
                }),
            )
            .unwrap();
        // Tag B concurrent job:
        let jb1 = coord
            .submit_job(
                0,
                c_b.clone(),
                CallerPermissions::default(),
                tag_b,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();

        let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
        let (ra, ga) = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Connect {
                    device_id,
                    route_id,
                    generation,
                    ..
                } if *device_id == tag_a => Some((*route_id, *generation)),
                _ => None,
            })
            .unwrap();
        let (rb, gb) = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Connect {
                    device_id,
                    route_id,
                    generation,
                    ..
                } if *device_id == tag_b => Some((*route_id, *generation)),
                _ => None,
            })
            .unwrap();
        let ha = ConnectionHandle(9101);
        let hb = ConnectionHandle(9102);

        // Connect both tags concurrently.
        let eff_a = coord
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: tag_a,
                    route_id: ra,
                    handle: ha,
                    generation: ga,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff_b = coord
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: tag_b,
                    route_id: rb,
                    handle: hb,
                    generation: gb,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let wa_cfg = eff_a
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let wb_cfg = eff_b
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();

        // Tag A finishes ReadConfig and automatically starts compressed Pipe UploadImage (ZlibRsEncoder).
        let _ = coord
            .step_turn(
                2,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: tag_a,
                    handle: ha,
                    generation: ga,
                    write_id: wa_cfg,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff_a_up = coord
            .step_turn(
                3,
                Some(CoordinatorEvent::Notification {
                    device_id: tag_a,
                    handle: ha,
                    generation: ga,
                    frame: valid_flex_config_chunk(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let (_, start_frame) = eff_a_up
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit {
                    write_id, frame, ..
                } => Some((*write_id, frame.clone())),
                _ => None,
            })
            .expect("Tag A must emit compressed Pipe START");
        assert_eq!(start_frame[1], wire::CMD_PIPE_WRITE_START as u8);
        assert_ne!(
            start_frame[3] & (wire::PIPE_FLAG_COMPRESSED as u8),
            0,
            "Pipe START must set PIPE_FLAG_COMPRESSED"
        );

        // Cancel Tag A's active upload -> emits BeginOrderedDrain (not Disconnect).
        let cancel_eff = coord.cancel_job(4, &c_a, ja1).unwrap();
        let drain_tok = cancel_eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::BeginOrderedDrain { drain_token, .. } => Some(*drain_token),
                _ => None,
            })
            .expect("Tag A ordered-drain route must emit BeginOrderedDrain");
        assert!(!cancel_eff
            .iter()
            .any(|e| matches!(e, CoordinatorEffect::Disconnect { .. })));

        // Inject Tag A's delayed upload replies while draining: ZERO false completion on queued ja2!
        for delayed in [
            pipe_start_ack_le(64),
            pipe_sack_le(0, 0),
            pipe_end_ack(),
            pipe_refresh_complete(),
        ] {
            let late = coord
                .step_turn(
                    5,
                    Some(CoordinatorEvent::Notification {
                        device_id: tag_a,
                        handle: ha,
                        generation: ga,
                        frame: delayed,
                    }),
                    &mut auth,
                )
                .effects
                .into_vec();
            assert!(
                late.is_empty(),
                "delayed upload reply during drain must be ignored"
            );
        }
        assert_eq!(
            coord.lookup_result(5, &c_a, ja2),
            ResultLookup::Pending,
            "queued upload ja2 must not falsely complete from ja1's delayed replies"
        );

        // Meanwhile Tag B completes concurrently without interference!
        let _ = coord
            .step_turn(
                6,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: tag_b,
                    handle: hb,
                    generation: gb,
                    write_id: wb_cfg,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                7,
                Some(CoordinatorEvent::Notification {
                    device_id: tag_b,
                    handle: hb,
                    generation: gb,
                    frame: valid_flex_config_chunk(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(matches!(
            coord.lookup_result(7, &c_b, jb1),
            ResultLookup::Completed(TerminalOutcome::Completed(_))
        ));
        assert_eq!(
            coord.lookup_result(7, &c_a, jb1),
            ResultLookup::Unauthorized
        );

        // Finish Tag A's drain -> ja2 starts on reused (ha, ga) and completes cleanly!
        let drain_done = coord
            .step_turn(
                8,
                Some(CoordinatorEvent::OrderedDrainCompleted {
                    device_id: tag_a,
                    handle: ha,
                    generation: ga,
                    drain_token: drain_tok,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let wa2_start = drain_done
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit {
                    handle,
                    generation,
                    write_id,
                    ..
                } if *handle == ha && *generation == ga => Some(*write_id),
                _ => None,
            })
            .expect("queued ja2 must reuse live (ha, ga) after OrderedDrainCompleted");
        let _ = coord
            .step_turn(
                9,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: tag_a,
                    handle: ha,
                    generation: ga,
                    write_id: wa2_start,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff_d = coord
            .step_turn(
                10,
                Some(CoordinatorEvent::Notification {
                    device_id: tag_a,
                    handle: ha,
                    generation: ga,
                    frame: pipe_start_ack_le(64),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let wa2_data = eff_d
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                11,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: tag_a,
                    handle: ha,
                    generation: ga,
                    write_id: wa2_data,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                12,
                Some(CoordinatorEvent::Notification {
                    device_id: tag_a,
                    handle: ha,
                    generation: ga,
                    frame: pipe_end_ack(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                13,
                Some(CoordinatorEvent::Notification {
                    device_id: tag_a,
                    handle: ha,
                    generation: ga,
                    frame: pipe_refresh_complete(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(matches!(
            coord.lookup_result(13, &c_a, ja2),
            ResultLookup::Completed(TerminalOutcome::Completed(_))
        ));
    }

    // --- Part 2 (§7.2): Automatic route fallback & attempted_routes failure diagnostics ---
    {
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let mut auth = FakeAuthenticator::always_succeed(None);
        let caller = CallerId::new("s7-2");
        let hw = HardwareKey::Serial("HW-S7-2".into());
        let dev = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.19.2.1"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(hw.clone()),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        let _ = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: ble_route("CC:CC:CC:00:00:01"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(hw),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();

        // 2a. LAN transient failure -> single fallback to BLE -> Completed with chosen_route & attempted_routes.
        let j_fb = coord
            .submit_job(
                1,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();
        let eff = coord.step_turn(1, None, &mut auth).effects.into_vec();
        let (r_lan, g1) = find_connect(&eff);
        let fb_eff = coord
            .step_turn(
                2,
                Some(CoordinatorEvent::ConnectFailed {
                    device_id: dev,
                    route_id: r_lan,
                    generation: g1,
                    kind: ConnectFailureKind::Transport,
                    reason: "lan unreachable".into(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let (r_ble, g2) = find_connect(&fb_eff);
        assert_ne!(r_lan, r_ble, "must fall back from LAN to BLE");
        let h_ble = ConnectionHandle(9201);
        let eff = coord
            .step_turn(
                3,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: r_ble,
                    handle: h_ble,
                    generation: g2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                4,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h_ble,
                    generation: g2,
                    write_id: w,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                5,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h_ble,
                    generation: g2,
                    frame: valid_flex_config_chunk(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                6,
                Some(CoordinatorEvent::Disconnected {
                    device_id: dev,
                    handle: h_ble,
                    generation: g2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        match coord.lookup_result(6, &caller, j_fb) {
            ResultLookup::Completed(TerminalOutcome::Completed(res)) => {
                assert_eq!(res.chosen_route, Some(r_ble));
                assert_eq!(
                    res.attempted_routes,
                    vec![(r_lan, ConnectFailureKind::Transport)]
                );
            }
            other => panic!("expected Completed after single fallback, got {other:?}"),
        }

        // 2b. Both LAN and BLE fail -> no second fallback, failure diagnostics populated.
        let j_both = coord
            .submit_job(
                10,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();
        let eff = coord.step_turn(10, None, &mut auth).effects.into_vec();
        let (r1, g3) = find_connect(&eff);
        let eff2 = coord
            .step_turn(
                11,
                Some(CoordinatorEvent::ConnectFailed {
                    device_id: dev,
                    route_id: r1,
                    generation: g3,
                    kind: ConnectFailureKind::Transport,
                    reason: "lan down".into(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let (r2, g4) = find_connect(&eff2);
        let eff3 = coord
            .step_turn(
                12,
                Some(CoordinatorEvent::ConnectFailed {
                    device_id: dev,
                    route_id: r2,
                    generation: g4,
                    kind: ConnectFailureKind::Subscription,
                    reason: "cccd failed".into(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(
            !eff3
                .iter()
                .any(|e| matches!(e, CoordinatorEffect::Connect { .. })),
            "must not attempt a second fallback"
        );
        match coord.lookup_result(12, &caller, j_both) {
            ResultLookup::Completed(TerminalOutcome::Failed {
                chosen_route,
                attempted_routes,
                ..
            }) => {
                assert_eq!(chosen_route, Some(r2));
                assert_eq!(
                    attempted_routes,
                    vec![
                        (r1, ConnectFailureKind::Transport),
                        (r2, ConnectFailureKind::Subscription),
                    ]
                );
            }
            other => panic!("expected Failed with attempted_routes, got {other:?}"),
        }

        // 2c. Forbidden fallback on IdentityMismatch and PermissionDenied.
        for (idx, bad_kind) in [
            (0u64, ConnectFailureKind::IdentityMismatch),
            (1u64, ConnectFailureKind::PermissionDenied),
        ] {
            let t0 = 20 + idx * 5;
            let j_nf = coord
                .submit_job(
                    t0,
                    caller.clone(),
                    CallerPermissions::default(),
                    dev,
                    RouteSelection::Automatic,
                    JobSpec::ReadConfig,
                )
                .unwrap();
            let eff = coord.step_turn(t0, None, &mut auth).effects.into_vec();
            let (r_init, g_nf) = find_connect(&eff);
            let nf_eff = coord
                .step_turn(
                    t0 + 1,
                    Some(CoordinatorEvent::ConnectFailed {
                        device_id: dev,
                        route_id: r_init,
                        generation: g_nf,
                        kind: bad_kind,
                        reason: "non-transient".into(),
                    }),
                    &mut auth,
                )
                .effects
                .into_vec();
            assert!(
                !nf_eff
                    .iter()
                    .any(|e| matches!(e, CoordinatorEffect::Connect { .. })),
                "forbidden fallback on {bad_kind:?}"
            );
            match coord.lookup_result(t0 + 1, &caller, j_nf) {
                ResultLookup::Completed(TerminalOutcome::Failed {
                    attempted_routes, ..
                }) => assert_eq!(attempted_routes, vec![(r_init, bad_kind)]),
                other => panic!("expected immediate Failed on {bad_kind:?}, got {other:?}"),
            }
        }
    }

    // --- Part 3 (§7.3): Multi-step [UploadImage, PlannedReconnect(verify_identity), UploadImage(require_auth)]
    //     with Reboot ETag invalidation, stale pre-reconnect auth clear, fresh post-reconnect auth, and competing caller ---
    {
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let mut auth = FakeAuthenticator::deferred();
        let c1 = CallerId::new("s7-3-owner");
        let c2 = CallerId::new("s7-3-competing");
        let hw = HardwareKey::Serial("HW-S7-3".into());
        let dev = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: ble_route("DD:DD:DD:00:00:01"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(hw.clone()),
                    target_hint: Some(FirmwareTarget::Esp32),
                    panel_hint: Some((296, 128)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        coord.set_transfer_capabilities(
            dev,
            TransferCapabilities {
                supports_pipe: false,
                supports_compression: false,
                supports_partial: false,
                is_1bpp: false,
            },
        );
        let new_lan = lan_route("10.19.3.1");
        let j_cmp = coord
            .submit_job(
                0,
                c1.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::Compound {
                    steps: vec![
                        CompoundStep::UploadImage(UploadImageSpec {
                            frame_bytes: vec![0x11; 8],
                            width: 296,
                            height: 128,
                            want_partial: false,
                            partial_rect: None,
                            new_etag: Some(0xAAAA_0001),
                            refresh_mode: UploadRefreshMode::Full,
                            prefer_compression: false,
                            require_auth: true,
                            security: DirectSecurity::Plaintext,
                            drive_mode: None,
                        }),
                        CompoundStep::PlannedReconnect {
                            new_route: Some(new_lan.clone()),
                            verify_identity: true,
                        },
                        CompoundStep::UploadImage(UploadImageSpec {
                            frame_bytes: vec![0x22; 8],
                            width: 296,
                            height: 128,
                            want_partial: false,
                            partial_rect: None,
                            new_etag: Some(0xAAAA_0002),
                            refresh_mode: UploadRefreshMode::Full,
                            prefer_compression: false,
                            require_auth: true,
                            security: DirectSecurity::Plaintext,
                            drive_mode: None,
                        }),
                    ],
                },
            )
            .unwrap();
        // Competing caller queued across the reboot gap!
        let j_competing = coord
            .submit_job(
                0,
                c2.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();

        let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
        let (r_ble, g1) = find_connect(&eff);
        let h1 = ConnectionHandle(9301);
        let eff = coord
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: r_ble,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let auth_req1 = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::StartAuth { request_id, .. } => Some(*request_id),
                _ => None,
            })
            .expect("pre-reboot StartAuth");
        let eff = coord
            .step_turn(
                2,
                Some(CoordinatorEvent::AuthCompleted {
                    device_id: dev,
                    generation: g1,
                    request_id: auth_req1,
                    outcome: AuthOutcome::Authenticated {
                        expires_at: None,
                        session_tag: 1,
                    },
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        // Complete pre-reboot Direct UploadImage (records ETag 0xAAAA_0001).
        let w_s1 = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                3,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: w_s1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff = coord
            .step_turn(
                4,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_d1 = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                5,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: w_d1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff = coord
            .step_turn(
                6,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_DATA as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_e1 = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                7,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: w_e1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                8,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                9,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: vec![
                        wire::RESP_ACK as u8,
                        wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
                    ],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        // Step 0 finished -> PlannedReconnect disconnects h1/g1; competing caller MUST remain queued!
        assert_eq!(
            coord.lookup_result(9, &c2, j_competing),
            ResultLookup::Pending
        );
        let eff = coord
            .step_turn(
                10,
                Some(CoordinatorEvent::Disconnected {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let (r_lan, g2) = find_connect(&eff);
        assert_eq!(
            coord.lookup_result(10, &c2, j_competing),
            ResultLookup::Pending,
            "competing caller must remain queued across the reboot gap"
        );
        let h2 = ConnectionHandle(9302);
        let eff = coord
            .step_turn(
                11,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: r_lan,
                    handle: h2,
                    generation: g2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_id = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord.ingest_discovery_at(
            12,
            DiscoveryObservation {
                route_kind: new_lan,
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(hw),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        );
        let _ = coord
            .step_turn(
                13,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                    write_id: w_id,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        // Matching READ_IDENT invalidates ETag with Reboot AND demands FRESH StartAuth (pre-reboot auth not reused!).
        let post_id_eff = coord
            .step_turn(
                14,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                    frame: b"\x00\x46\x09\x01\x01\x34\x12\x28\x01\x80\x00\x02".to_vec(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert_eq!(
            coord.snapshot().devices[0].partial_state.displayed_etag(),
            None,
            "PlannedReconnect must invalidate PartialState ETag with InvalidationReason::Reboot"
        );
        let auth_req2 = post_id_eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::StartAuth { request_id, .. } => Some(*request_id),
                _ => None,
            })
            .expect("post-reconnect step with require_auth must request fresh StartAuth");
        assert_ne!(auth_req1, auth_req2);
        // Stale pre-reconnect auth completion (g1 / auth_req1) is rejected!
        assert!(coord
            .step_turn(
                15,
                Some(CoordinatorEvent::AuthCompleted {
                    device_id: dev,
                    generation: g2,
                    request_id: auth_req1,
                    outcome: AuthOutcome::Authenticated {
                        expires_at: None,
                        session_tag: 1,
                    },
                }),
                &mut auth
            )
            .effects
            .into_vec()
            .is_empty());
        // Fresh post-reconnect auth authorizes step 2 UploadImage!
        let auth2_eff = coord
            .step_turn(
                16,
                Some(CoordinatorEvent::AuthCompleted {
                    device_id: dev,
                    generation: g2,
                    request_id: auth_req2,
                    outcome: AuthOutcome::Authenticated {
                        expires_at: None,
                        session_tag: 2,
                    },
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_s2 = auth2_eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .expect("fresh auth must start post-reboot UploadImage");
        let _ = coord
            .step_turn(
                17,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                    write_id: w_s2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff = coord
            .step_turn(
                18,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_d2 = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                19,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                    write_id: w_d2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff = coord
            .step_turn(
                20,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_DATA as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_e2 = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                21,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                    write_id: w_e2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                22,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let comp_eff = coord
            .step_turn(
                23,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                    frame: vec![
                        wire::RESP_ACK as u8,
                        wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
                    ],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(matches!(
            coord.lookup_result(23, &c1, j_cmp),
            ResultLookup::Completed(TerminalOutcome::Completed(_))
        ));
        assert!(
            comp_eff
                .iter()
                .any(|e| matches!(e, CoordinatorEffect::Transmit { .. })),
            "competing caller j_competing must immediately start after compound job finishes"
        );
    }

    // --- Part 4 (§7.4): Active upload across u32::MAX (`4_294_967_295` ms) `od_proto::session::Ms` wrap
    //     and non-interference of retired Job 1 deadline during active Job 2 ---
    {
        let cfg = CoordinatorConfig {
            upload_inactivity_timeout_ms: 1_000,
            ..CoordinatorConfig::default()
        };
        let mut coord = Coordinator::new(cfg, MemoryStorage::default());
        let mut auth = FakeAuthenticator::always_succeed(None);
        let caller = CallerId::new("s7-4");
        let dev = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.19.4.1"),
                    route_caps: RouteCapabilities {
                        supports_ordered_drain: true,
                        ..RouteCapabilities::default()
                    },
                    display_name: None,
                    hardware_key: Some(HardwareKey::Serial("HW-S7-4".into())),
                    target_hint: None,
                    panel_hint: Some((296, 128)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        coord.set_transfer_capabilities(
            dev,
            TransferCapabilities {
                supports_pipe: false,
                supports_compression: false,
                supports_partial: false,
                is_1bpp: false,
            },
        );
        let t0 = u64::from(u32::MAX) - 100; // 4_294_967_195 ms
        let j1 = coord
            .submit_job(
                t0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(UploadImageSpec {
                    prefer_compression: false,
                    ..upload_spec(vec![0x44; 8], false)
                }),
            )
            .unwrap();
        let eff = coord.step_turn(t0, None, &mut auth).effects.into_vec();
        let (rid, g1) = find_connect(&eff);
        let h1 = ConnectionHandle(9401);
        let _ = coord
            .step_turn(
                t0 + 10,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        // Cancel j1 at t0 + 20 (retired inactivity deadline would have been t0 + 1010 = u32::MAX + 910).
        let c_eff = coord.cancel_job(t0 + 20, &caller, j1).unwrap();
        let tok = c_eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::BeginOrderedDrain { drain_token, .. } => Some(*drain_token),
                _ => None,
            })
            .unwrap();
        // Start j2 at t0 + 50 (still < u32::MAX) and cross u32::MAX + retired j1 deadline!
        let j2 = coord
            .submit_job(
                t0 + 50,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(UploadImageSpec {
                    prefer_compression: false,
                    ..upload_spec(vec![0x55; 8], false)
                }),
            )
            .unwrap();
        let d_eff = coord
            .step_turn(
                t0 + 60,
                Some(CoordinatorEvent::OrderedDrainCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    drain_token: tok,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let ws = d_eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        // Cross u32::MAX (`t0 + 100 == u32::MAX`) at t0 + 250!
        let _ = coord
            .step_turn(
                t0 + 250,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: ws,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff = coord
            .step_turn(
                t0 + 600,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let wd = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        // Cross j1's retired deadline (t0 + 1010) at t0 + 1020 -> j2 renewed at t0 + 600 so j2 stays alive!
        assert!(coord.poll_timers(t0 + 1_020).is_empty());
        let _ = coord
            .step_turn(
                t0 + 1_030,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: wd,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff = coord
            .step_turn(
                t0 + 1_100,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_DATA as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let we = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                t0 + 1_150,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: we,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                t0 + 1_200,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                t0 + 1_250,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: vec![
                        wire::RESP_ACK as u8,
                        wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
                    ],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(matches!(
            coord.lookup_result(t0 + 1_250, &caller, j2),
            ResultLookup::Completed(TerminalOutcome::Completed(_))
        ));
    }

    // --- Part 5 (§7.5): TimeoutPhase::{Auth, Write, Refresh} before/at checks and Cancelled { cleanup_completed: false } ---
    {
        let cfg = CoordinatorConfig {
            auth_timeout_ms: 40,
            write_timeout_ms: 40,
            refresh_timeout_ms: 40,
            cleanup_timeout_ms: 40,
            ..CoordinatorConfig::default()
        };
        let mut coord = Coordinator::new(cfg, MemoryStorage::default());
        let mut auth = FakeAuthenticator::deferred();
        let caller = CallerId::new("s7-5");
        let dev = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.19.5.1"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(HardwareKey::Serial("HW-S7-5".into())),
                    target_hint: None,
                    panel_hint: Some((296, 128)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        coord.set_transfer_capabilities(
            dev,
            TransferCapabilities {
                supports_pipe: false,
                supports_compression: false,
                supports_partial: false,
                is_1bpp: false,
            },
        );

        // 5a. TimeoutPhase::Auth before (49) vs at (50).
        let j_auth = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0x11; 8], true)),
            )
            .unwrap();
        let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
        let (rid, g1) = find_connect(&eff);
        let h1 = ConnectionHandle(9501);
        let _ = coord
            .step_turn(
                10,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(coord.poll_timers(49).is_empty());
        assert!(!coord.poll_timers(50).is_empty());
        let _ = coord
            .step_turn(
                51,
                Some(CoordinatorEvent::Disconnected {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(matches!(
            coord.lookup_result(51, &caller, j_auth),
            ResultLookup::Completed(TerminalOutcome::TimedOut {
                phase: TimeoutPhase::Auth,
                ..
            })
        ));

        // 5b. TimeoutPhase::Write before (99) vs at (100).
        let j_wr = coord
            .submit_job(
                55,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();
        let eff = coord.step_turn(55, None, &mut auth).effects.into_vec();
        let (_, g2) = find_connect(&eff);
        let h2 = ConnectionHandle(9502);
        let _ = coord
            .step_turn(
                60,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: h2,
                    generation: g2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(coord.poll_timers(99).is_empty());
        assert!(!coord.poll_timers(100).is_empty());
        let _ = coord
            .step_turn(
                101,
                Some(CoordinatorEvent::Disconnected {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(matches!(
            coord.lookup_result(101, &caller, j_wr),
            ResultLookup::Completed(TerminalOutcome::TimedOut {
                phase: TimeoutPhase::Write,
                ..
            })
        ));

        // 5c. Cancelled { cleanup_completed: false } when cleanup_timeout_ms expires without Disconnected.
        let j_canc = coord
            .submit_job(
                110,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();
        let eff = coord.step_turn(110, None, &mut auth).effects.into_vec();
        let (_, g3) = find_connect(&eff);
        let h3 = ConnectionHandle(9503);
        let _ = coord
            .step_turn(
                115,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: h3,
                    generation: g3,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord.cancel_job(120, &caller, j_canc).unwrap();
        assert_eq!(
            coord.lookup_result(159, &caller, j_canc),
            ResultLookup::Pending
        );
        let _ = coord.poll_timers(160); // 120 + 40 == 160 without Disconnected!
        assert!(matches!(
            coord.lookup_result(160, &caller, j_canc),
            ResultLookup::Completed(TerminalOutcome::Cancelled {
                cleanup_completed: false,
                ..
            })
        ));

        // 5d. TimeoutPhase::Refresh before (249) vs at (250) -> UnknownDeviceOutcome + reconciliation barrier.
        let j_ref = coord
            .submit_job(
                200,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(UploadImageSpec {
                    prefer_compression: false,
                    ..upload_spec(vec![0x77; 8], false)
                }),
            )
            .unwrap();
        let eff = coord.step_turn(200, None, &mut auth).effects.into_vec();
        let (_, g4) = find_connect(&eff);
        let h4 = ConnectionHandle(9504);
        let eff = coord
            .step_turn(
                201,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: h4,
                    generation: g4,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let ws = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                202,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h4,
                    generation: g4,
                    write_id: ws,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff = coord
            .step_turn(
                203,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h4,
                    generation: g4,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let wd = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                204,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h4,
                    generation: g4,
                    write_id: wd,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff = coord
            .step_turn(
                205,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h4,
                    generation: g4,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_DATA as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let we = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                206,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h4,
                    generation: g4,
                    write_id: we,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        // END ACK at t=210 enters refresh phase with refresh_timeout_ms = 40 -> deadline = 250.
        let _ = coord
            .step_turn(
                210,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h4,
                    generation: g4,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(coord.poll_timers(249).is_empty());
        assert!(!coord.poll_timers(250).is_empty());
        let _ = coord
            .step_turn(
                251,
                Some(CoordinatorEvent::Disconnected {
                    device_id: dev,
                    handle: h4,
                    generation: g4,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(matches!(
            coord.lookup_result(251, &caller, j_ref),
            ResultLookup::Completed(TerminalOutcome::UnknownDeviceOutcome { .. })
        ));
        assert!(
            coord.snapshot().devices[0].needs_reconciliation
                && coord.snapshot().devices[0].needs_display_baseline
        );
    }

    // --- Part 6 (§7.6): Async future Drop across await stages (queued, connecting, authenticating,
    //     awaiting ACK, awaiting refresh) with live SharedFakeClock ---
    {
        let clock = SharedFakeClock::new(0);
        let cfg = CoordinatorConfig {
            cleanup_timeout_ms: 100,
            max_global_retained_bytes: 32,
            ..CoordinatorConfig::default()
        };
        let drv = LocalCoordinatorDriver::new_with_clock(
            cfg,
            MemoryStorage::default(),
            FakeAuthenticator::deferred(),
            clock.clone(),
        );
        let caller = CallerId::new("s7-6");
        let dev = drv
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.19.6.1"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(HardwareKey::Serial("HW-S7-6".into())),
                    target_hint: None,
                    panel_hint: Some((296, 128)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        drv.with_coordinator(|c| {
            c.set_transfer_capabilities(
                dev,
                TransferCapabilities {
                    supports_pipe: false,
                    supports_compression: false,
                    supports_partial: false,
                    is_1bpp: false,
                },
            );
        });

        // Stage 1 & 2: connecting + queued drops with live clock advanced to 500.
        let h_conn = drv
            .submit(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0x01; 16], false)),
            )
            .unwrap();
        let h_queued = drv
            .submit(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0x02; 16], false)),
            )
            .unwrap();
        let _ = drv.poll_driver(0); // h_conn is Connecting, h_queued is Queued.
        clock.set(500);
        drop(h_queued);
        drop(h_conn);
        let _ = drv.drain_pending_effects();
        assert_eq!(drv.next_deadline(), Some(600));
        let _ = drv.poll_driver(600);
        assert!(drv.snapshot().devices[0].active_job.is_none());
        assert_eq!(drv.snapshot().devices[0].queued_jobs, 0);
        assert!(drv.next_deadline().is_none_or(|d| d > 10_000));

        // Stage 3: authenticating drop with live clock at 1_000 -> full 100ms cleanup budget (expires at 1_100).
        let h_auth = drv
            .submit(
                650,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0x03; 16], true)),
            )
            .unwrap();
        let eff = drv.poll_driver(650);
        let (rid, g_a) = find_connect(&eff);
        let _ = drv.handle_event(
            651,
            CoordinatorEvent::Connected {
                device_id: dev,
                route_id: rid,
                handle: ConnectionHandle(9601),
                generation: g_a,
            },
        );
        clock.set(1_000);
        drop(h_auth);
        let _ = drv.drain_pending_effects();
        assert_eq!(drv.next_deadline(), Some(1_100));
        let _ = drv.poll_driver(1_100);
        assert!(drv.snapshot().devices[0].active_job.is_none());
        assert_eq!(drv.snapshot().devices[0].queued_jobs, 0);
        assert!(drv.next_deadline().is_none_or(|d| d > 10_000));

        // Stage 4: awaiting ACK drop with live clock at 2_000.
        let h_ack = drv
            .submit(
                1_200,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();
        let eff = drv.poll_driver(1_200);
        let (_, g_k) = find_connect(&eff);
        let eff = drv.handle_event(
            1_201,
            CoordinatorEvent::Connected {
                device_id: dev,
                route_id: rid,
                handle: ConnectionHandle(9602),
                generation: g_k,
            },
        );
        let wk = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = drv.handle_event(
            1_202,
            CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: ConnectionHandle(9602),
                generation: g_k,
                write_id: wk,
            },
        );
        clock.set(2_000);
        drop(h_ack);
        let _ = drv.drain_pending_effects();
        assert_eq!(drv.next_deadline(), Some(2_100));
        let _ = drv.handle_event(
            2_010,
            CoordinatorEvent::Disconnected {
                device_id: dev,
                handle: ConnectionHandle(9602),
                generation: g_k,
            },
        );
        assert!(drv.snapshot().devices[0].active_job.is_none());
        assert_eq!(drv.snapshot().devices[0].queued_jobs, 0);
        assert!(drv.next_deadline().is_none_or(|d| d > 10_000));

        // Stage 5: awaiting refresh drop with live clock at 3_000 -> reconciliation + successor completion.
        let h_ref = drv
            .submit(
                2_200,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(UploadImageSpec {
                    prefer_compression: false,
                    ..upload_spec(vec![0x05; 8], false)
                }),
            )
            .unwrap();
        let eff = drv.poll_driver(2_200);
        let (_, g_r) = find_connect(&eff);
        let hr = ConnectionHandle(9603);
        let eff = drv.handle_event(
            2_201,
            CoordinatorEvent::Connected {
                device_id: dev,
                route_id: rid,
                handle: hr,
                generation: g_r,
            },
        );
        let ws = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = drv.handle_event(
            2_202,
            CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: hr,
                generation: g_r,
                write_id: ws,
            },
        );
        let eff = drv.handle_event(
            2_203,
            CoordinatorEvent::Notification {
                device_id: dev,
                handle: hr,
                generation: g_r,
                frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8],
            },
        );
        let wd = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = drv.handle_event(
            2_204,
            CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: hr,
                generation: g_r,
                write_id: wd,
            },
        );
        let eff = drv.handle_event(
            2_205,
            CoordinatorEvent::Notification {
                device_id: dev,
                handle: hr,
                generation: g_r,
                frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_DATA as u8],
            },
        );
        let we = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = drv.handle_event(
            2_206,
            CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: hr,
                generation: g_r,
                write_id: we,
            },
        );
        let _ = drv.handle_event(
            2_207,
            CoordinatorEvent::Notification {
                device_id: dev,
                handle: hr,
                generation: g_r,
                frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8],
            },
        );
        clock.set(3_000);
        drop(h_ref);
        let _ = drv.drain_pending_effects();
        assert_eq!(drv.next_deadline(), Some(3_100));
        let _ = drv.handle_event(
            3_010,
            CoordinatorEvent::Disconnected {
                device_id: dev,
                handle: hr,
                generation: g_r,
            },
        );
        assert!(drv.snapshot().devices[0].active_job.is_none());
        assert_eq!(drv.snapshot().devices[0].queued_jobs, 0);
        assert!(drv.next_deadline().is_none_or(|d| d > 10_000));

        // Successor ReconcileState completes cleanly!
        let mut h_succ = drv
            .submit(
                3_020,
                caller,
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReconcileState,
            )
            .unwrap();
        let eff = drv.poll_driver(3_020);
        let (_, g_s) = find_connect(&eff);
        let hs = ConnectionHandle(9604);
        let eff = drv.handle_event(
            3_021,
            CoordinatorEvent::Connected {
                device_id: dev,
                route_id: rid,
                handle: hs,
                generation: g_s,
            },
        );
        let w_succ = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = drv.handle_event(
            3_022,
            CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: hs,
                generation: g_s,
                write_id: w_succ,
            },
        );
        let _ = drv.handle_event(
            3_023,
            CoordinatorEvent::Notification {
                device_id: dev,
                handle: hs,
                generation: g_s,
                frame: valid_flex_config_chunk(),
            },
        );
        assert!(matches!(
            poll_once(&mut h_succ),
            std::task::Poll::Ready(TerminalOutcome::Completed(_))
        ));
    }

    // --- Part 7 (§7.7): Exact N and N + 1 capacity boundaries ---
    {
        let cfg = CoordinatorConfig {
            max_queued_jobs_per_device: 4,
            max_global_jobs: 2,
            max_retained_bytes_per_device: 20,
            max_global_retained_bytes: 30,
            ..CoordinatorConfig::default()
        };
        let mut coord = Coordinator::new(cfg, MemoryStorage::default());
        let caller = CallerId::new("s7-7");
        let d1 = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.19.7.1"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(HardwareKey::Serial("HW-S7-7A".into())),
                    target_hint: None,
                    panel_hint: Some((296, 128)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        let d2 = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.19.7.2"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(HardwareKey::Serial("HW-S7-7B".into())),
                    target_hint: None,
                    panel_hint: Some((296, 128)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();

        // DeviceBytesExceeded at N + 1 (21 > 20) while exact N (20 == 20) succeeds!
        assert_eq!(
            coord.submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                d1,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0xAA; 21], false)),
            ),
            Err(RejectReason::DeviceBytesExceeded)
        );
        let j_20 = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                d1,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0xAA; 20], false)),
            )
            .expect("exact N=20 device bytes must succeed");

        // GlobalBytesExceeded at N + 1 (20 + 11 = 31 > 30) while exact N (20 + 10 = 30) succeeds!
        assert_eq!(
            coord.submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                d2,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0xBB; 11], false)),
            ),
            Err(RejectReason::GlobalBytesExceeded)
        );
        let _j_10 = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                d2,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0xBB; 10], false)),
            )
            .expect("exact N=30 global bytes and N=2 global jobs must succeed");

        // GlobalQueueFull at N + 1 (3rd job > max_global_jobs=2) with 0 retained bytes!
        assert_eq!(
            coord.submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                d1,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            ),
            Err(RejectReason::GlobalQueueFull)
        );
        let _ = coord.cancel_job(1, &caller, j_20).unwrap();
    }
}

#[test]
fn pipe_window_negotiates_more_than_four_unacked_packets_when_tag_supports_it() {
    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let caller = CallerId::new("pipe-wide-window");
    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: lan_route("10.20.0.1"),
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("HW-WIDE-WIN".into())),
                target_hint: None,
                panel_hint: Some((296, 128)),
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    coord.set_transfer_capabilities(
        dev,
        TransferCapabilities {
            supports_pipe: true,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: false,
        },
    );

    let payload = vec![0x5A; 100];
    let job = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(payload, false)),
        )
        .unwrap();
    let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let (rid, g1) = find_connect(&eff);
    let h1 = ConnectionHandle(9901);
    let eff = coord
        .step_turn(
            1,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: rid,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let (w_start, start_frame) = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit {
                write_id, frame, ..
            } => Some((*write_id, frame.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(start_frame[1], wire::CMD_PIPE_WRITE_START as u8);
    assert_eq!(
        start_frame[4], 32,
        "default CoordinatorConfig must request 32-frame Pipe window"
    );
    let _ = coord
        .step_turn(
            2,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w_start,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    // Tag advertises max_window = 16, max_ack_every = 4, max_frame = 10 + PIPE_FRAME_OVERHEAD.
    let max_frame = 10 + wire::PIPE_FRAME_OVERHEAD as u16;
    let mut start_ack = vec![
        wire::RESP_ACK as u8,
        wire::CMD_PIPE_WRITE_START as u8,
        1,  // version
        16, // max_window
        4,  // max_ack_every
    ];
    start_ack.extend_from_slice(&max_frame.to_le_bytes());
    start_ack.push(wire::PIPE_RESP_FLAG_SELECTIVE_REPEAT as u8);

    let mut eff = coord
        .step_turn(
            3,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: start_ack,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    // Complete local writes in batches of 4 WITHOUT sending any SACKs:
    // all 10 DATA frames (seq 0..=9, > 4 unacked!) must be emitted before any SACK arrives.
    let mut sent_seqs = Vec::new();
    let mut t = 4;
    loop {
        let batch: Vec<_> = eff
            .iter()
            .filter_map(|e| match e {
                CoordinatorEffect::Transmit {
                    write_id, frame, ..
                } if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8)) => {
                    Some((*write_id, frame[2]))
                }
                _ => None,
            })
            .collect();
        if batch.is_empty() {
            break;
        }
        let mut next_eff = Vec::new();
        for (wid, seq) in batch {
            sent_seqs.push(seq);
            next_eff.extend(
                coord
                    .step_turn(
                        t,
                        Some(CoordinatorEvent::WriteCompleted {
                            device_id: dev,
                            handle: h1,
                            generation: g1,
                            write_id: wid,
                        }),
                        &mut auth,
                    )
                    .effects
                    .into_vec(),
            );
            t += 1;
        }
        eff = next_eff;
    }
    assert_eq!(
        sent_seqs,
        (0..10).collect::<Vec<u8>>(),
        "must send all 10 unacked packets (>4) within negotiated 16-packet window"
    );

    // Cumulative SACK(highest=9, mask=0x1ff) + automatic END ACK + REFRESH_SUCCESS completes upload.
    let _ = coord
        .step_turn(
            t,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: pipe_sack_le(9, 0x01ff),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let _ = coord
        .step_turn(
            t + 1,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: pipe_end_ack(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let _ = coord
        .step_turn(
            t + 2,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: pipe_refresh_complete(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord.lookup_result(t + 2, &caller, job),
        ResultLookup::Completed(TerminalOutcome::Completed(_))
    ));
}

#[test]
fn pipe_delayed_write_completion_after_slot_reuse_does_not_arm_retry() {
    let cfg = CoordinatorConfig {
        pipe_req_window: 32,
        pipe_req_ack_every: 1,
        ..CoordinatorConfig::default()
    };
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let caller = CallerId::new("pipe-slot-reuse");
    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: lan_route("10.20.0.2"),
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("HW-SLOT-REUSE".into())),
                target_hint: None,
                panel_hint: Some((296, 128)),
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    coord.set_transfer_capabilities(
        dev,
        TransferCapabilities {
            supports_pipe: true,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: false,
        },
    );

    // 330 bytes at 10 bytes/frame = 33 frames (0..=32), so frame 32 reuses slot 0.
    let payload = vec![0x3C; 330];
    let job = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(payload, false)),
        )
        .unwrap();
    let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let (rid, g1) = find_connect(&eff);
    let h1 = ConnectionHandle(9902);
    let eff = coord
        .step_turn(
            1,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: rid,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_start = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    let _ = coord
        .step_turn(
            2,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w_start,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    let max_frame = 10 + wire::PIPE_FRAME_OVERHEAD as u16;
    let mut start_ack = vec![
        wire::RESP_ACK as u8,
        wire::CMD_PIPE_WRITE_START as u8,
        1,
        32,
        1,
    ];
    start_ack.extend_from_slice(&max_frame.to_le_bytes());
    start_ack.push(wire::PIPE_RESP_FLAG_SELECTIVE_REPEAT as u8);

    let mut eff = coord
        .step_turn(
            3,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: start_ack,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    // Hold frame 0's local write pending; complete frames 1..=31.
    let mut held_w0 = None;
    let mut emitted_count = 0usize;
    let mut t = 4u64;
    loop {
        let batch: Vec<_> = eff
            .iter()
            .filter_map(|e| match e {
                CoordinatorEffect::Transmit {
                    write_id, frame, ..
                } if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8)) => {
                    Some((*write_id, frame[2]))
                }
                _ => None,
            })
            .collect();
        if batch.is_empty() {
            break;
        }
        let mut next_eff = Vec::new();
        for (wid, seq) in batch {
            emitted_count += 1;
            if seq == 0 && held_w0.is_none() {
                held_w0 = Some(wid);
                continue;
            }
            next_eff.extend(
                coord
                    .step_turn(
                        t,
                        Some(CoordinatorEvent::WriteCompleted {
                            device_id: dev,
                            handle: h1,
                            generation: g1,
                            write_id: wid,
                        }),
                        &mut auth,
                    )
                    .effects
                    .into_vec(),
            );
            t += 1;
        }
        eff = next_eff;
    }
    assert_eq!(emitted_count, 32);
    let w0 = held_w0.unwrap();

    // SACK(highest=31, mask=u32::MAX) retires 0..32 and emits frame 32 (reusing slot 0).
    let eff = coord
        .step_turn(
            t,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: pipe_sack_le(31, u32::MAX),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w32 = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit {
                write_id, frame, ..
            } if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8)) && frame[2] == 32 => {
                Some(*write_id)
            }
            _ => None,
        })
        .expect("frame 32 must be emitted after SACK advances window_base to 32");

    // Delayed completion of retired w0 arrives while w32 is pending in slot 0.
    let _ = coord
        .step_turn(
            t + 1,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w0,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    // Polling past ack_retry_timeout_ms (1_500) must NOT retransmit frame 32 because w32 is still pending.
    let poll_eff = coord
        .step_turn(t + 2_000, None, &mut auth)
        .effects
        .into_vec();
    assert!(
        !poll_eff.iter().any(|e| matches!(
            e,
            CoordinatorEffect::Transmit { frame, .. }
                if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8))
        )),
        "delayed completion of retired w0 must not arm retry deadline for reused slot 0 (frame 32)"
    );

    // Completing w32 + final SACK + END ACK + REFRESH_SUCCESS completes cleanly.
    let _ = coord
        .step_turn(
            t + 2_001,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w32,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let _ = coord
        .step_turn(
            t + 2_002,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: pipe_sack_le(32, u32::MAX),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let _ = coord
        .step_turn(
            t + 2_003,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: pipe_end_ack(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let _ = coord
        .step_turn(
            t + 2_004,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: pipe_refresh_complete(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord.lookup_result(t + 2_004, &caller, job),
        ResultLookup::Completed(TerminalOutcome::Completed(_))
    ));
}

#[test]
fn pipe_compressed_tail_probes_at_tail_flush_timeout_not_full_pto() {
    let cfg = CoordinatorConfig {
        pipe_req_window: 8,
        pipe_req_ack_every: 4,
        pipe_ack_retry_timeout_ms: 1_500,
        pipe_tail_flush_timeout_ms: 250,
        ..CoordinatorConfig::default()
    };
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let caller = CallerId::new("pipe-tail-flush");
    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: lan_route("10.20.0.3"),
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("HW-TAIL-FLUSH".into())),
                target_hint: None,
                panel_hint: Some((296, 128)),
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    coord.set_transfer_capabilities(
        dev,
        TransferCapabilities {
            supports_pipe: true,
            supports_compression: true,
            supports_partial: false,
            is_1bpp: true,
        },
    );

    // Random-ish 256B payload compresses to > 20B so at max_frame=24 (20B payload) it spans >= 2 frames (< ack_every=4).
    let payload: Vec<u8> = (0u8..=255)
        .map(|i| i.wrapping_mul(73).wrapping_add(19))
        .collect();
    let job = coord
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(payload, true)),
        )
        .unwrap();
    let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let (rid, g1) = find_connect(&eff);
    let h1 = ConnectionHandle(9903);
    let eff = coord
        .step_turn(
            1,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: rid,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_start = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    let _ = coord
        .step_turn(
            2,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w_start,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    // Peer accepts window=8, ack_every=4, max_frame=200 (compressed ~260B -> 2 DATA frames, < ack_every=4).
    let max_frame = 200u16;
    let mut start_ack = vec![
        wire::RESP_ACK as u8,
        wire::CMD_PIPE_WRITE_START as u8,
        0x01,
        8,
        4,
    ];
    start_ack.extend_from_slice(&max_frame.to_le_bytes());
    start_ack.push(0x00);
    let eff = coord
        .step_turn(
            10,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: start_ack,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let data_writes: Vec<_> = eff
        .iter()
        .filter_map(|e| match e {
            CoordinatorEffect::Transmit {
                write_id, frame, ..
            } if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8)) => Some(*write_id),
            _ => None,
        })
        .collect();
    assert_eq!(
        data_writes.len(),
        2,
        "expected 2 compressed DATA tail chunks"
    );

    for wid in data_writes {
        let _ = coord
            .step_turn(
                20,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: wid,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
    }

    // At 269ms (before 20 + 250 = 270ms), no tail probe yet.
    let eff_early = coord.poll_timers(269);
    assert!(
        !eff_early
            .iter()
            .any(|e| matches!(e, CoordinatorEffect::Transmit { .. })),
        "should not probe before tail_flush_timeout_ms"
    );

    // At 270ms (well before 20 + 1500 = 1520ms), tail probe fires!
    let eff_tail = coord.poll_timers(270);
    assert!(
        eff_tail.iter().any(|e| matches!(
            e,
            CoordinatorEffect::Transmit { frame, .. }
                if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_DATA as u8))
        )),
        "expected tail dup-probe at 250ms tail_flush_timeout_ms"
    );
    assert!(matches!(
        coord.lookup_result(270, &caller, job),
        ResultLookup::Pending
    ));
}

#[test]
fn coordinator_forward_compatible_config_and_ident_decode() {
    use od_host::coordinator::types::JobResult;
    use od_proto::config::encode_config;
    use od_proto::generated::tlv_schema::{DisplayConfig, PowerOption, SystemConfig};

    let mut auth = FakeAuthenticator::always_succeed(None);
    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let caller = CallerId::new("test-fwd");
    let dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("fwd-ble"),
            route_caps: RouteCapabilities {
                max_payload: 244,
                write_mode: WriteMode::WithResponse,
                supports_ordered_drain: true,
                supports_encryption: false,
                browser_caps: None,
            },
            display_name: None,
            hardware_key: Some(HardwareKey::Serial("FWD-1".into())),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();

    // 1. Build a config with post-2.11 SystemConfig sleep_hold_pins, PowerOption sleep_flags,
    //    DisplayConfig with future reserved transmission_modes bits, and an unknown 0xFE extended TLV.
    let mut pkts = [0u8; 160];
    let mut pos = 0usize;

    let mut sys = [0u8; SystemConfig::<()>::HEAD_LEN];
    sys[0] = 3;
    sys[2] = 1;
    sys[5] = 5;
    sys[6] = 12;
    sys[13] = 0x03;
    pkts[pos] = 0;
    pkts[pos + 1] = SystemConfig::<()>::ID;
    pkts[pos + 2..pos + 2 + sys.len()].copy_from_slice(&sys);
    pos += 2 + sys.len();

    let mut pwr = [0u8; PowerOption::<()>::HEAD_LEN];
    pwr[0] = 1;
    pwr[7] = 0x01;
    pkts[pos] = 1;
    pkts[pos + 1] = PowerOption::<()>::ID;
    pkts[pos + 2..pos + 2 + pwr.len()].copy_from_slice(&pwr);
    pos += 2 + pwr.len();

    let mut disp = [0u8; DisplayConfig::<()>::HEAD_LEN];
    disp[3..5].copy_from_slice(&800u16.to_le_bytes());
    disp[5..7].copy_from_slice(&480u16.to_le_bytes());
    disp[24] = 2;
    disp[25] = 0;
    disp[26] = 0x69; // future reserved bits 5..6 + Direct | StreamingDecompression
    pkts[pos] = 2;
    pkts[pos + 1] = DisplayConfig::<()>::ID;
    pkts[pos + 2..pos + 2 + disp.len()].copy_from_slice(&disp);
    pos += 2 + disp.len();

    // Unknown extended TLV (0xFE, length 4)
    pkts[pos] = 3;
    pkts[pos + 1] = 0xFE;
    pkts[pos + 2..pos + 4].copy_from_slice(&4u16.to_le_bytes());
    pkts[pos + 4..pos + 8].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    pos += 8;

    let mut flex = [0u8; 200];
    let flex_len = encode_config(&pkts[..pos], &mut flex).unwrap();
    let expected_raw = &flex[..flex_len];
    assert!(flex_len > 94);

    let j_cfg = coord
        .submit_job(
            1,
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let effects = coord.step_turn(1, None, &mut auth).effects.into_vec();
    let (route_id, gen) = find_connect(&effects);
    let handle = ConnectionHandle(1);
    let wid = coord
        .step_turn(
            2,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id,
                generation: gen,
                handle,
            }),
            &mut auth,
        )
        .effects
        .into_vec()
        .into_iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(write_id),
            _ => None,
        })
        .expect("expected ReadConfig Transmit");
    let _ = coord
        .step_turn(
            3,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen,
                write_id: wid,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    let mut chunk0 = vec![wire::RESP_ACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0];
    chunk0.extend_from_slice(&(flex_len as u16).to_le_bytes());
    chunk0.extend_from_slice(&expected_raw[..94]);
    let _ = coord
        .step_turn(
            4,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen,
                frame: chunk0,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let mut chunk1 = vec![wire::RESP_ACK as u8, wire::CMD_CONFIG_READ as u8, 1, 0];
    chunk1.extend_from_slice(&expected_raw[94..]);
    let eff = coord
        .step_turn(
            5,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen,
                frame: chunk1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(eff.iter().any(|e| matches!(
        e,
        CoordinatorEffect::JobTerminal {
            job_id,
            outcome: TerminalOutcome::Completed(JobResult { steps, .. })
        } if *job_id == j_cfg && steps.iter().any(|s| matches!(
            s,
            StepResult::ConfigRead { raw_config, .. } if raw_config.as_slice() == expected_raw
        ))
    )));

    // 2. READ_IDENT with unknown target, future tail flags, and trailing extra bytes.
    let j_id = coord
        .submit_job(
            6,
            caller,
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadIdent,
        )
        .unwrap();
    let eff_id = coord.step_turn(6, None, &mut auth).effects.into_vec();
    let wid_id = eff_id
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .expect("expected ReadIdent Transmit");
    let _ = coord
        .step_turn(
            7,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle,
                generation: gen,
                write_id: wid_id,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let ident_frame = vec![
        wire::RESP_ACK as u8,
        wire::CMD_READ_IDENT as u8,
        15,   // newer protocol_minor
        0x77, // unknown FirmwareTarget
        1,    // 1 display
        0x27,
        0x00, // panel_ic_type
        0x20,
        0x03, // 800
        0xe0,
        0x01, // 480
        0,    // mono
        0xF8, // future tail flags
        0x00,
        0x10, // max_config = 4096
        0x00,
        0x00, // max_seq_steps
        0x00, // escapes
        2,
        b'x',
        b'4',
        0xAA,
        0xBB, // trailing extra bytes from newer firmware
    ];
    let eff_done = coord
        .step_turn(
            8,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle,
                generation: gen,
                frame: ident_frame,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(eff_done.iter().any(|e| matches!(
        e,
        CoordinatorEffect::JobTerminal {
            job_id,
            outcome: TerminalOutcome::Completed(JobResult { steps, .. })
        } if *job_id == j_id && steps.iter().any(|s| matches!(
            s,
            StepResult::IdentRead {
                target: FirmwareTarget::Unknown(0x77),
                panel: Some((800, 480)),
                ..
            }
        ))
    )));
}
