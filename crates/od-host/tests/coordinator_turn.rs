//! Focused integration tests for `Coordinator::step_turn` (`OD-166`).

use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload};
use od_host::coordinator::ports::{FakeAuthenticator, MemoryStorage};
use od_host::coordinator::types::{
    CallerId, CallerPermissions, ConnectionHandle, CoordinatorConfig, JobSpec, RouteCapabilities,
    RouteKind, RouteSelection, TerminalOutcome, TimeoutPhase,
};
use od_host::coordinator::{Coordinator, CoordinatorEffect, CoordinatorEvent, WakePlan};

fn register_lan(
    coord: &mut Coordinator<MemoryStorage>,
    ip: &str,
    port: u16,
) -> (
    od_host::coordinator::types::DeviceId,
    od_host::coordinator::types::RouteId,
) {
    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: RouteKind::Lan {
                    host: ip.into(),
                    port,
                },
                route_caps: RouteCapabilities::default(),
                display_name: Some(format!("LAN-{port}")),
                hardware_key: None,
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        )
        .expect("ingest_discovery_at");
    let route = coord
        .snapshot()
        .devices
        .into_iter()
        .find(|d| d.device_id == dev)
        .expect("device snapshot")
        .routes[0]
        .route_id;
    (dev, route)
}

#[test]
fn od166_step_turn_exact_deadline_prefers_timer_over_late_connected() {
    let cfg = CoordinatorConfig {
        connect_timeout_ms: 500,
        ..Default::default()
    };
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let (dev, route) = register_lan(&mut coord, "127.0.0.1", 4000);

    let job_id = coord
        .submit_job(
            100,
            CallerId("probe".into()),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadIdent,
        )
        .expect("submit");

    // First turn emits Connect and waits until exact connect timeout deadline (100 + 500 = 600).
    let t1 = coord.step_turn(100, None, &mut auth);
    let eff1 = t1.effects.into_vec();
    let gen = eff1
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Connect { generation, .. } => Some(*generation),
            _ => None,
        })
        .expect("Connect effect");
    assert_eq!(t1.next_wake, WakePlan::WaitUntil(600));

    // At now == deadline (600), supply a competing Connected event.
    // Timer-first precedence must cancel/time out the connect and never transmit ReadIdent.
    let t2 = coord.step_turn(
        600,
        Some(CoordinatorEvent::Connected {
            device_id: dev,
            route_id: route,
            handle: ConnectionHandle(1),
            generation: gen,
        }),
        &mut auth,
    );
    let eff2 = t2.effects.into_vec();
    assert!(
        !eff2
            .iter()
            .any(|e| matches!(e, CoordinatorEffect::Transmit { .. })),
        "expired connect must not transmit after late Connected: {eff2:?}"
    );
    assert!(
        eff2.iter().any(|e| matches!(
            e,
            CoordinatorEffect::JobTerminal {
                job_id: id,
                outcome: TerminalOutcome::TimedOut {
                    phase: TimeoutPhase::Connect,
                    ..
                }
            } if *id == job_id
        )),
        "expected Connect TimedOut for job {job_id:?}, got {eff2:?}"
    );
    assert!(
        eff2.iter().any(|e| matches!(
            e,
            CoordinatorEffect::CancelConnect {
                device_id: d,
                generation: g,
                ..
            } if *d == dev && *g == gen
        )),
        "expected CancelConnect, got {eff2:?}"
    );
}

#[test]
fn od166_step_turn_two_devices_bounded_polls_and_no_busy_loop() {
    let cfg = CoordinatorConfig {
        connect_timeout_ms: 1_000,
        ..Default::default()
    };
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let (dev_a, _route_a) = register_lan(&mut coord, "127.0.0.1", 4001);
    let (dev_b, route_b) = register_lan(&mut coord, "127.0.0.1", 4002);

    let _job_a = coord
        .submit_job(
            0,
            CallerId("probe-a".into()),
            CallerPermissions::default(),
            dev_a,
            RouteSelection::Automatic,
            JobSpec::ReadIdent,
        )
        .expect("submit a");
    let _job_b = coord
        .submit_job(
            0,
            CallerId("probe-b".into()),
            CallerPermissions::default(),
            dev_b,
            RouteSelection::Automatic,
            JobSpec::ReadIdent,
        )
        .expect("submit b");

    // Bounded fake-executor poll loop: must yield WaitUntil (not spin on Ready).
    let mut polls = 0usize;
    let mut gen_b = None;
    let mut wake = WakePlan::Ready;
    while wake == WakePlan::Ready {
        polls += 1;
        assert!(polls <= 4, "busy loop detected after {polls} polls");
        let turn = coord.step_turn(0, None, &mut auth);
        for eff in turn.effects.into_vec() {
            if let CoordinatorEffect::Connect {
                device_id,
                generation,
                ..
            } = eff
            {
                if device_id == dev_b {
                    gen_b = Some(generation);
                }
            }
        }
        wake = turn.next_wake;
    }
    assert_eq!(wake, WakePlan::WaitUntil(1_000));
    let gen_b = gen_b.expect("dev_b Connect generation");

    // While dev_a remains stalled waiting for connect, dev_b receives Connected and transmits immediately.
    let t_b = coord.step_turn(
        50,
        Some(CoordinatorEvent::Connected {
            device_id: dev_b,
            route_id: route_b,
            handle: ConnectionHandle(2),
            generation: gen_b,
        }),
        &mut auth,
    );
    let eff_b = t_b.effects.into_vec();
    assert!(
        eff_b.iter().any(
            |e| matches!(e, CoordinatorEffect::Transmit { device_id, .. } if *device_id == dev_b)
        ),
        "dev_b must make progress while dev_a is blocked: {eff_b:?}"
    );
}
