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
