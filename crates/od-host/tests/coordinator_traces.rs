//! OD-164: Deterministic coordinator decision traces across real entry points.
//!
//! Covers:
//! 1. Response arriving exactly at deadline (timer-first rule, single terminal).
//! 2. Early notification arriving before write completion (single response consumed).
//! 3. Cancellation during connect (emits CancelConnect + single terminal; late Connected ignored).
//! 4. Delayed disconnect after reconnect with reused ConnectionHandle (older generation ignored).
//! 5. Two devices where one stalls during connect (independent progress).
//! 6. Trace sensitivity (dropping a duplicate or sorting fails exact assertion).

#[path = "support/coord_trace.rs"]
mod coord_trace;

use coord_trace::{assert_effects_exact, CoordTraceHarness, RecordedEffect, TerminalTag};
use od_host::coordinator::types::{
    ConnectionGeneration, ConnectionHandle, CoordinatorConfig, CoordinatorEvent, JobId, WriteId,
};
use od_proto::generated::wire_constants as wire;

fn valid_read_ident_reply() -> Vec<u8> {
    // Independent 12-byte ACK + CMD_READ_IDENT (0x0046) wire fixture:
    // resp=0x00, cmd=0x46, minor=9, target=5 (Nrf52840), displays=1,
    // panel_ic_type=0x0027 (LE), width=800 (LE), height=480 (LE), color_scheme=0 (mono).
    vec![
        wire::RESP_ACK as u8,
        wire::CMD_READ_IDENT as u8,
        9,
        5,
        1,
        0x27,
        0x00,
        0x20,
        0x03,
        0xE0,
        0x01,
        0,
    ]
}

fn find_connect_gen(effects: &[RecordedEffect]) -> ConnectionGeneration {
    effects
        .iter()
        .find_map(|e| match e {
            RecordedEffect::Connect { generation, .. } => Some(*generation),
            _ => None,
        })
        .expect("expected Connect effect")
}

fn find_transmit_write_id(effects: &[RecordedEffect]) -> WriteId {
    effects
        .iter()
        .find_map(|e| match e {
            RecordedEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .expect("expected Transmit effect")
}

#[test]
fn od164_response_exactly_at_deadline_timer_wins_once() {
    let cfg = CoordinatorConfig {
        connect_timeout_ms: 500,
        upload_inactivity_timeout_ms: 500,
        ..Default::default()
    };
    let mut h = CoordTraceHarness::new(cfg);
    let (dev, route) = h.register_ble_device([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01], "Tag-A");

    let job_id = h.submit_read_ident("studio", dev);
    let gen = find_connect_gen(&h.effects_only());
    let handle = ConnectionHandle(10);

    h.handle_event(
        "connected",
        CoordinatorEvent::Connected {
            device_id: dev,
            route_id: route,
            handle,
            generation: gen,
        },
    );
    let _ = h.poll_and_record();
    let deadline = h
        .next_deadline()
        .expect("deadline must be armed after Transmit");

    // Jump to EXACT deadline and deliver a matching ReadIdent notification.
    // Timer-first rule: expiry wins, emits Disconnect (entering CleaningUp),
    // and notification cannot complete the expired job.
    h.set_now(deadline);
    h.handle_event(
        "notification_at_exact_deadline",
        CoordinatorEvent::Notification {
            device_id: dev,
            handle,
            generation: gen,
            frame: valid_read_ident_reply(),
        },
    );
    h.poll_timers();
    assert!(
        h.effects_only()
            .iter()
            .any(|e| matches!(e, RecordedEffect::Disconnect { handle: h_id, generation: g, .. } if *h_id == handle && *g == gen)),
        "expiry at exact deadline must emit Disconnect before terminal"
    );
    // Completing physical teardown publishes the single TimedOut terminal.
    h.handle_event(
        "disconnect_after_timeout",
        CoordinatorEvent::Disconnected {
            device_id: dev,
            handle,
            generation: gen,
        },
    );

    let terminals: Vec<_> = h
        .effects_only()
        .into_iter()
        .filter_map(|e| match e {
            RecordedEffect::JobTerminal { job_id: j, outcome } => Some((j, outcome)),
            _ => None,
        })
        .collect();
    assert_eq!(
        terminals.len(),
        1,
        "expired job must terminate exactly once"
    );
    assert_eq!(terminals[0].0, job_id);
    assert!(
        matches!(terminals[0].1, TerminalTag::TimedOut { .. }),
        "expected TimedOut at exact deadline, got {:?}",
        terminals[0].1
    );
}

#[test]
fn od164_early_notification_before_write_completion_consumes_once() {
    let mut h = CoordTraceHarness::new(CoordinatorConfig::default());
    let (dev, route) = h.register_ble_device([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x02], "Tag-B");

    let job_id = h.submit_read_ident("cli", dev);
    let gen = find_connect_gen(&h.effects_only());
    let handle = ConnectionHandle(20);

    h.handle_event(
        "connected",
        CoordinatorEvent::Connected {
            device_id: dev,
            route_id: route,
            handle,
            generation: gen,
        },
    );
    let _ = h.poll_and_record();
    let write_id = find_transmit_write_id(&h.effects_only());

    // Early notification arrives BEFORE WriteCompleted for the active write_id.
    h.handle_event(
        "early_notification",
        CoordinatorEvent::Notification {
            device_id: dev,
            handle,
            generation: gen,
            frame: valid_read_ident_reply(),
        },
    );
    h.handle_event(
        "write_completed",
        CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle,
            generation: gen,
            write_id,
        },
    );
    let _ = h.poll_and_record();

    let terminals: Vec<_> = h
        .effects_only()
        .into_iter()
        .filter_map(|e| match e {
            RecordedEffect::JobTerminal { job_id: j, outcome } => Some((j, outcome)),
            _ => None,
        })
        .collect();
    assert_eq!(terminals.len(), 1);
    assert_eq!(terminals[0].0, job_id);
    assert_eq!(
        terminals[0].1,
        TerminalTag::Completed { step_count: 1 },
        "early notification + WriteCompleted must complete exactly once"
    );
}

#[test]
fn od164_cancel_during_connect_emits_cancel_connect_and_ignores_late_connected() {
    let mut h = CoordTraceHarness::new(CoordinatorConfig::default());
    let (dev, route) = h.register_ble_device([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x03], "Tag-C");

    let job_id = h.submit_read_ident("studio", dev);
    let gen = find_connect_gen(&h.effects_only());

    h.cancel("studio", job_id).expect("cancel succeeds");

    // Late Connected for the cancelled generation triggers RetireReceivePath +
    // Disconnect; only after physical teardown completes is JobTerminal(Cancelled)
    // emitted.
    let late_handle = ConnectionHandle(30);
    h.handle_event(
        "late_connected_after_cancel",
        CoordinatorEvent::Connected {
            device_id: dev,
            route_id: route,
            handle: late_handle,
            generation: gen,
        },
    );
    h.handle_event(
        "late_rx_retired",
        CoordinatorEvent::ReceivePathRetired {
            device_id: dev,
            handle: late_handle,
            generation: gen,
        },
    );
    h.handle_event(
        "late_disconnected",
        CoordinatorEvent::Disconnected {
            device_id: dev,
            handle: late_handle,
            generation: gen,
        },
    );

    assert_effects_exact(
        &h.effects_only(),
        &[
            RecordedEffect::Connect {
                device_id: dev,
                route_id: route,
                generation: gen,
                is_ble: true,
            },
            RecordedEffect::CancelConnect {
                device_id: dev,
                generation: gen,
            },
            RecordedEffect::RetireReceivePath {
                device_id: dev,
                handle: late_handle,
                generation: gen,
            },
            RecordedEffect::Disconnect {
                device_id: dev,
                handle: late_handle,
                generation: gen,
            },
            RecordedEffect::JobTerminal {
                job_id,
                outcome: TerminalTag::Cancelled { uncertain: false },
            },
        ],
    );
}

#[test]
fn od164_delayed_disconnect_after_reconnect_ignores_older_generation() {
    let mut h = CoordTraceHarness::new(CoordinatorConfig::default());
    let (dev, route) = h.register_ble_device([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x04], "Tag-D");
    let reused_handle = ConnectionHandle(40);

    // Job 1 connects on gen1, finishes, and disconnects.
    let job1 = h.submit_read_ident("cli", dev);
    let gen1 = find_connect_gen(&h.effects_only());
    h.handle_event(
        "conn1",
        CoordinatorEvent::Connected {
            device_id: dev,
            route_id: route,
            handle: reused_handle,
            generation: gen1,
        },
    );
    let _ = h.poll_and_record();
    let w1 = find_transmit_write_id(&h.effects_only());
    h.handle_event(
        "write1_ok",
        CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle: reused_handle,
            generation: gen1,
            write_id: w1,
        },
    );
    h.handle_event(
        "notif1",
        CoordinatorEvent::Notification {
            device_id: dev,
            handle: reused_handle,
            generation: gen1,
            frame: valid_read_ident_reply(),
        },
    );
    let _ = h.poll_and_record();
    h.handle_event(
        "disc1",
        CoordinatorEvent::Disconnected {
            device_id: dev,
            handle: reused_handle,
            generation: gen1,
        },
    );

    // Job 2 reconnects reusing the exact same ConnectionHandle with a NEW generation.
    let job2 = h.submit_read_ident("cli", dev);
    let gen2 = h
        .effects_only()
        .iter()
        .rev()
        .find_map(|e| match e {
            RecordedEffect::Connect { generation, .. } => Some(*generation),
            _ => None,
        })
        .expect("second Connect effect");
    assert_ne!(gen1, gen2);
    h.handle_event(
        "conn2",
        CoordinatorEvent::Connected {
            device_id: dev,
            route_id: route,
            handle: reused_handle,
            generation: gen2,
        },
    );
    let _ = h.poll_and_record();

    // Delayed duplicate Disconnected for gen1 MUST NOT disturb gen2!
    let before_stale = h.effects_only().len();
    h.handle_event(
        "stale_disc_gen1",
        CoordinatorEvent::Disconnected {
            device_id: dev,
            handle: reused_handle,
            generation: gen1,
        },
    );
    assert_eq!(h.effects_only().len(), before_stale);

    // Job 2 still completes normally on gen2.
    let w2 = h
        .effects_only()
        .iter()
        .rev()
        .find_map(|e| match e {
            RecordedEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .expect("second Transmit effect");
    h.handle_event(
        "write2_ok",
        CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle: reused_handle,
            generation: gen2,
            write_id: w2,
        },
    );
    h.handle_event(
        "notif2",
        CoordinatorEvent::Notification {
            device_id: dev,
            handle: reused_handle,
            generation: gen2,
            frame: valid_read_ident_reply(),
        },
    );
    let _ = h.poll_and_record();

    let terminals: Vec<_> = h
        .effects_only()
        .into_iter()
        .filter_map(|e| match e {
            RecordedEffect::JobTerminal { job_id, outcome } => Some((job_id, outcome)),
            _ => None,
        })
        .collect();
    assert_eq!(
        terminals,
        vec![
            (job1, TerminalTag::Completed { step_count: 1 }),
            (job2, TerminalTag::Completed { step_count: 1 }),
        ]
    );
}

#[test]
fn od164_two_devices_one_blocked_progress_independently() {
    let mut h = CoordTraceHarness::new(CoordinatorConfig::default());
    let (dev_a, _route_a) = h.register_ble_device([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x0A], "Tag-Slow");
    let (dev_b, route_b) = h.register_ble_device([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x0B], "Tag-Fast");

    let job_a = h.submit_read_ident("studio", dev_a);
    let job_b = h.submit_read_ident("studio", dev_b);
    let gen_b = h
        .effects_only()
        .iter()
        .find_map(|e| match e {
            RecordedEffect::Connect {
                device_id,
                generation,
                ..
            } if *device_id == dev_b => Some(*generation),
            _ => None,
        })
        .expect("dev_b Connect effect");

    // Device A never receives Connected; Device B connects and completes cleanly.
    let handle_b = ConnectionHandle(50);
    h.handle_event(
        "conn_b",
        CoordinatorEvent::Connected {
            device_id: dev_b,
            route_id: route_b,
            handle: handle_b,
            generation: gen_b,
        },
    );
    let _ = h.poll_and_record();
    let w_b = h
        .effects_only()
        .iter()
        .rev()
        .find_map(|e| match e {
            RecordedEffect::Transmit {
                device_id,
                write_id,
                ..
            } if *device_id == dev_b => Some(*write_id),
            _ => None,
        })
        .expect("dev_b Transmit effect");
    h.handle_event(
        "write_b",
        CoordinatorEvent::WriteCompleted {
            device_id: dev_b,
            handle: handle_b,
            generation: gen_b,
            write_id: w_b,
        },
    );
    h.handle_event(
        "notif_b",
        CoordinatorEvent::Notification {
            device_id: dev_b,
            handle: handle_b,
            generation: gen_b,
            frame: valid_read_ident_reply(),
        },
    );
    let _ = h.poll_and_record();

    let terminals: Vec<_> = h
        .effects_only()
        .into_iter()
        .filter_map(|e| match e {
            RecordedEffect::JobTerminal { job_id, outcome } => Some((job_id, outcome)),
            _ => None,
        })
        .collect();
    assert_eq!(
        terminals,
        vec![(job_b, TerminalTag::Completed { step_count: 1 })],
        "dev_b must finish while dev_a ({job_a:?}) stays pending"
    );
}

#[test]
fn od164_trace_sensitivity_detects_dropped_duplicate_and_reordered_effects() {
    let dev = od_host::coordinator::types::DeviceId(1);
    let handle = ConnectionHandle(1);
    let gen = ConnectionGeneration(1);
    let w = WriteId(1);
    let tx = RecordedEffect::Transmit {
        device_id: dev,
        handle,
        generation: gen,
        write_id: w,
        opcode_hi: Some(0x00),
        opcode_lo: Some(0x46),
        len: 2,
    };
    let cancel = RecordedEffect::JobTerminal {
        job_id: JobId(1),
        outcome: TerminalTag::Cancelled { uncertain: false },
    };

    let expected = vec![tx.clone(), cancel.clone(), tx.clone()];

    // Dropping the second identical Transmit MUST fail exact comparison.
    let dropped_dup = vec![tx.clone(), cancel.clone()];
    assert!(std::panic::catch_unwind(|| assert_effects_exact(&dropped_dup, &expected)).is_err());

    // Reordering (putting cancel before both Transmits) MUST fail exact comparison.
    let reordered = vec![cancel, tx.clone(), tx];
    assert!(std::panic::catch_unwind(|| assert_effects_exact(&reordered, &expected)).is_err());
}

#[test]
fn od164_equal_time_cancel_and_reply_terminates_once_without_double_commit() {
    let mut h = CoordTraceHarness::new(CoordinatorConfig::default());
    let (dev, route) = h.register_ble_device([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x05], "Tag-E");
    let handle = ConnectionHandle(60);

    let job_id = h.submit_read_ident("studio", dev);
    let gen = find_connect_gen(&h.effects_only());
    h.handle_event(
        "connected",
        CoordinatorEvent::Connected {
            device_id: dev,
            route_id: route,
            handle,
            generation: gen,
        },
    );
    let _ = h.poll_and_record();
    let w1 = find_transmit_write_id(&h.effects_only());

    // Cancel and matching reply arrive at the exact same timestamp.
    // Cancel wins first; late WriteCompleted + Notification cannot produce a second terminal.
    h.set_now(100);
    h.cancel("studio", job_id).expect("cancel accepted");
    h.handle_event(
        "reply_same_ms_after_cancel",
        CoordinatorEvent::Notification {
            device_id: dev,
            handle,
            generation: gen,
            frame: valid_read_ident_reply(),
        },
    );
    h.handle_event(
        "write_completed_same_ms_after_cancel",
        CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle,
            generation: gen,
            write_id: w1,
        },
    );
    // Complete physical teardown if Coordinator waits for cleanup.
    h.handle_event(
        "rx_retired",
        CoordinatorEvent::ReceivePathRetired {
            device_id: dev,
            handle,
            generation: gen,
        },
    );
    h.handle_event(
        "disconnected",
        CoordinatorEvent::Disconnected {
            device_id: dev,
            handle,
            generation: gen,
        },
    );

    let terminals: Vec<_> = h
        .effects_only()
        .into_iter()
        .filter_map(|e| match e {
            RecordedEffect::JobTerminal { job_id: j, outcome } => Some((j, outcome)),
            _ => None,
        })
        .collect();
    assert_eq!(
        terminals.len(),
        1,
        "cancel + reply at equal time must terminate once"
    );
    assert_eq!(terminals[0].0, job_id);
    assert!(matches!(terminals[0].1, TerminalTag::Cancelled { .. }));
}

#[test]
fn od164_equal_time_disconnect_and_reply_terminates_once() {
    let mut h = CoordTraceHarness::new(CoordinatorConfig::default());
    let (dev, route) = h.register_ble_device([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x06], "Tag-F");
    let handle = ConnectionHandle(70);

    let job_id = h.submit_read_ident("cli", dev);
    let gen = find_connect_gen(&h.effects_only());
    h.handle_event(
        "connected",
        CoordinatorEvent::Connected {
            device_id: dev,
            route_id: route,
            handle,
            generation: gen,
        },
    );
    let _ = h.poll_and_record();

    // Disconnect arrives at the exact same timestamp before a late reply.
    h.set_now(200);
    h.handle_event(
        "disconnected_same_ms",
        CoordinatorEvent::Disconnected {
            device_id: dev,
            handle,
            generation: gen,
        },
    );
    h.handle_event(
        "late_reply_same_ms_after_disconnect",
        CoordinatorEvent::Notification {
            device_id: dev,
            handle,
            generation: gen,
            frame: valid_read_ident_reply(),
        },
    );

    let terminals: Vec<_> = h
        .effects_only()
        .into_iter()
        .filter_map(|e| match e {
            RecordedEffect::JobTerminal { job_id: j, outcome } => Some((j, outcome)),
            _ => None,
        })
        .collect();
    assert_eq!(
        terminals.len(),
        1,
        "disconnect + reply at equal time must terminate once"
    );
    assert_eq!(terminals[0].0, job_id);
    assert!(matches!(terminals[0].1, TerminalTag::Disconnected { .. }));
}

#[test]
fn od164_shared_physical_alias_resolves_to_single_device_owner() {
    use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
    use od_host::coordinator::types::{RouteCapabilities, RouteKind};

    let mut h = CoordTraceHarness::new(CoordinatorConfig::default());
    let mac = [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x07];

    let obs1 = DiscoveryObservation {
        route_kind: RouteKind::Ble {
            address: Some(mac),
            peripheral_id: "alias-1".to_owned(),
        },
        route_caps: RouteCapabilities::default(),
        display_name: Some("Office-Old".to_owned()),
        hardware_key: Some(HardwareKey::MacAddress(mac)),
        target_hint: None,
        panel_hint: None,
        payload: DiscoveryPayload::None,
    };
    let obs2 = DiscoveryObservation {
        route_kind: RouteKind::Ble {
            address: Some(mac),
            peripheral_id: "alias-2".to_owned(),
        },
        route_caps: RouteCapabilities::default(),
        display_name: Some("Office-New".to_owned()),
        hardware_key: Some(HardwareKey::MacAddress(mac)),
        target_hint: None,
        panel_hint: None,
        payload: DiscoveryPayload::None,
    };
    let dev1 = h.coord.ingest_discovery_at(0, obs1);
    let dev2 = h.coord.ingest_discovery_at(10, obs2);
    assert_eq!(
        dev1, dev2,
        "shared physical MAC alias must share one DeviceId"
    );
    assert_eq!(
        h.coord.snapshot().devices.len(),
        1,
        "shared physical alias must not create a second device owner"
    );
}
