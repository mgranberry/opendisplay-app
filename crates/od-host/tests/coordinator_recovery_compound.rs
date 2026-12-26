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
