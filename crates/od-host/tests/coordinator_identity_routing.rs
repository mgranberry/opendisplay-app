#![forbid(unsafe_code)]
#![allow(unused_imports)]

mod coordinator_support;
use coordinator_support::*;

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
