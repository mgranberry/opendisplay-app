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
