//! OD-31 Milestone 2 verification:
//! 1. CLI `SIGINT` mid-upload routes through `Coordinator::cancel_job` + clean link teardown
//!    (`EXIT_CANCELLED = 6`, `"outcome":"cancelled"`), and a subsequent upload succeeds.
//! 2. Scripted BLE mid-upload cancellation retires the GATT generation, rejects stale
//!    replies from the retired generation, reconnects cleanly for a second compressed Pipe
//!    upload, and isolates a stalled BLE tag from blocking a healthy tag on the same `Coordinator`.

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use od_host::ble::{BleFaultScript, BleMtuLimits, ScriptedBleTransport};
use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::{FakeAuthenticator, MemoryStorage};
use od_host::coordinator::types::{
    CallerId, CallerPermissions, ConnectionGeneration, ConnectionHandle, CoordinatorConfig,
    CoordinatorEffect, CoordinatorEvent, JobSpec, ResultLookup, RouteCapabilities, RouteKind,
    RouteSelection, StepResult, TerminalOutcome, UploadImageSpec, UploadRefreshMode,
};
use od_host::coordinator::Coordinator;
use od_host::scripted::{load_named_fixture, DeterministicClock};
use od_host::update::{
    AsyncClock, AsyncTransport, CompressionPolicy, Display, UpdateError, UpdateKind, UpdateOptions,
};
use od_proto::direct::{DirectSecurity, TransferCapabilities};
use od_proto::generated::wire_constants as wire;

#[cfg(unix)]
#[test]
fn cli_sigint_mid_upload_cancels_via_coordinator_and_next_upload_succeeds() {
    use od_host::lan::{encode_lan_frame, LanFrameDecoder};
    use od_proto::direct_receiver::{DirectReceiveEvent, DirectReceiver, DirectReceiverConfig};
    use od_proto::inflate::BoundedZlibInflater;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback TCP listener");
    let endpoint = listener.local_addr().expect("local addr").to_string();

    let upload_started = Arc::new(AtomicBool::new(false));
    let client_closed_cleanly = Arc::new(AtomicBool::new(false));
    let second_delivered = Arc::new(Mutex::new(Vec::<u8>::new()));

    let started_srv = Arc::clone(&upload_started);
    let closed_srv = Arc::clone(&client_closed_cleanly);
    let delivered_srv = Arc::clone(&second_delivered);

    let encode_probe_ident = || -> Vec<u8> {
        let displays = [od_proto::identity::DisplayIdentity {
            panel_ic_type: 0,
            pixel_width: 24,
            pixel_height: 8,
            color_scheme: wire::OD_COLOR_SCHEME_MONO as u8,
        }];
        let ident = od_proto::identity::DeviceIdentity::new(
            1,
            od_proto::identity::FirmwareTarget::Esp32,
            &displays,
            None,
        )
        .expect("ident");
        let mut buf = [0u8; 64];
        let n = od_proto::response::ResponseEncoder::encode_read_ident(&ident, &mut buf)
            .expect("encode ident");
        encode_lan_frame(&buf[..n]).expect("lan frame")
    };

    let encode_probe_config = || -> Vec<u8> {
        let mut flex_buf = [0u8; 128];
        let mut builder = od_proto::config::FlexBuilder::new(&mut flex_buf).expect("flex");
        let mut d = od_proto::generated::tlv_schema::DisplayConfig::zeroed();
        d.set_instance_number(0);
        d.set_pixel_width(24);
        d.set_pixel_height(8);
        d.set_color_scheme(wire::OD_COLOR_SCHEME_MONO as u8);
        d.set_partial_update_support(1);
        builder.push(&d).expect("push display config");
        let flex_bytes = builder.finish().expect("finish flex");
        let mut chunk0 = vec![wire::RESP_ACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0];
        chunk0.extend_from_slice(&(flex_bytes.len() as u16).to_le_bytes());
        chunk0.extend_from_slice(flex_bytes);
        encode_lan_frame(&chunk0).expect("lan frame")
    };

    let server_thread = std::thread::spawn(move || {
        // Connection 1: answer probe, stall on first image write, wait for clean client EOF on SIGINT.
        {
            let (mut stream, _) = listener.accept().expect("accept first client");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("set_read_timeout");
            let mut dec = LanFrameDecoder::new();
            let mut buf = [0u8; 1024];
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => {
                        closed_srv.store(true, Ordering::Release);
                        break;
                    }
                    Ok(n) => {
                        let frames = dec.push(&buf[..n]).expect("valid lan frames");
                        for frame in frames {
                            if frame.len() < 2 {
                                continue;
                            }
                            let op = u32::from(frame[1]);
                            if op == wire::CMD_READ_IDENT {
                                stream
                                    .write_all(&encode_probe_ident())
                                    .expect("write ident");
                            } else if op == wire::CMD_CONFIG_READ {
                                stream
                                    .write_all(&encode_probe_config())
                                    .expect("write config");
                            } else if op == wire::CMD_DIRECT_WRITE_START {
                                // Upload has started; hold ACK so the client is actively mid-upload.
                                started_srv.store(true, Ordering::Release);
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        }

        // Connection 2: complete full upload and capture delivered framebuffer bytes.
        {
            let (mut stream, _) = listener.accept().expect("accept second client");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("set_read_timeout");
            let mut dec = LanFrameDecoder::new();
            let mut rx = DirectReceiver::new(DirectReceiverConfig {
                panel_width: 24,
                panel_height: 8,
                expected_frame_bytes: 24,
                supports_compression: false,
                supports_partial: true,
                is_1bpp: true,
                initial_etag: None,
            })
            .expect("direct_rx");
            let mut inf = BoundedZlibInflater::new();
            let mut staging = Vec::new();
            let mut buf = [0u8; 1024];
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let frames = dec.push(&buf[..n]).expect("valid lan frames");
                        for frame in frames {
                            if frame.len() < 2 {
                                continue;
                            }
                            let op = u32::from(frame[1]);
                            if op == wire::CMD_READ_IDENT {
                                stream
                                    .write_all(&encode_probe_ident())
                                    .expect("write ident");
                            } else if op == wire::CMD_CONFIG_READ {
                                stream
                                    .write_all(&encode_probe_config())
                                    .expect("write config");
                            } else {
                                let mut reply = [0u8; 16];
                                let res = rx
                                    .handle_frame(&frame, &mut inf, &mut reply, |_, d| {
                                        staging.extend_from_slice(d);
                                        Ok::<(), ()>(())
                                    })
                                    .expect("direct frame");
                                if res.reply_len > 0 {
                                    stream
                                        .write_all(
                                            &encode_lan_frame(&reply[..res.reply_len]).unwrap(),
                                        )
                                        .expect("write ack");
                                }
                                if matches!(res.event, DirectReceiveEvent::RefreshRequested { .. })
                                {
                                    *delivered_srv.lock().unwrap() = core::mem::take(&mut staging);
                                    let fin =
                                        rx.complete_refresh(true, &mut reply).expect("refresh");
                                    stream
                                        .write_all(
                                            &encode_lan_frame(&reply[..fin.reply_len]).unwrap(),
                                        )
                                        .expect("write refresh");
                                    rx.reset();
                                }
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    });

    let od = env!("CARGO_BIN_EXE_od");
    let child = Command::new(od)
        .args([
            "upload",
            "--transport",
            "tcp",
            "--device",
            &endpoint,
            "aligned_24x8_changed",
            "--refresh-mode",
            "full",
            "--timeout-ms",
            "15000",
            "--jsonl",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn od upload");

    let pid = child.id();
    let wait_deadline = Instant::now() + Duration::from_secs(5);
    while !upload_started.load(Ordering::Acquire) {
        assert!(
            Instant::now() < wait_deadline,
            "timed out waiting for od upload to send DIRECT_WRITE_START"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    // Deliver real POSIX SIGINT to the running `od` CLI process.
    let kill_status = Command::new("kill")
        .args(["-s", "INT", &pid.to_string()])
        .status()
        .expect("send SIGINT via kill");
    assert!(kill_status.success());

    let out1 = child.wait_with_output().expect("wait for cancelled od");
    assert_eq!(
        out1.status.code(),
        Some(6),
        "expected EXIT_CANCELLED (6), got status={:?}, stdout={}, stderr={}",
        out1.status,
        String::from_utf8_lossy(&out1.stdout),
        String::from_utf8_lossy(&out1.stderr)
    );
    assert!(
        client_closed_cleanly.load(Ordering::Acquire),
        "Coordinator retirement must disconnect the active TCP socket cleanly before exit"
    );
    let stdout1 = String::from_utf8(out1.stdout).expect("utf8 stdout");
    let line1 = stdout1.trim();
    assert!(
        line1.contains("\"outcome\":\"cancelled\""),
        "expected cancelled report outcome: {line1}"
    );
    assert!(
        line1.contains("\"error_code\":\"cancelled\""),
        "expected cancelled error_code: {line1}"
    );

    // Immediately verify a second upload reconnects cleanly and delivers exact packed bytes.
    let out2 = Command::new(od)
        .args([
            "upload",
            "--transport",
            "tcp",
            "--device",
            &endpoint,
            "aligned_24x8_ones",
            "--refresh-mode",
            "full",
            "--jsonl",
        ])
        .output()
        .expect("run second od upload");
    server_thread.join().expect("server thread join");
    assert_eq!(
        out2.status.code(),
        Some(0),
        "second upload stderr: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let stdout2 = String::from_utf8(out2.stdout).expect("utf8 stdout");
    assert!(
        stdout2.contains("\"outcome\":\"completed\""),
        "expected completed outcome: {stdout2}"
    );
    let expected_ones = load_named_fixture("aligned_24x8_ones")
        .unwrap()
        .pack_full()
        .unwrap();
    assert_eq!(*second_delivered.lock().unwrap(), expected_ones);
}

#[test]
fn ble_mid_upload_cancel_rejects_stale_replies_reconnects_and_checks_multi_tag_stall_isolation() {
    let caps = TransferCapabilities {
        supports_pipe: true,
        supports_compression: true,
        supports_partial: true,
        is_1bpp: true,
    };
    let limits = BleMtuLimits::from_att_mtu(Some(247), Some(244), Some(244));

    // Part A: Mid-upload cancellation on BLE Pipe + stale generation reply rejection + reconnect completion.
    {
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let dev = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: RouteKind::Ble {
                        peripheral_id: "ble-cancel-01".into(),
                        address: None,
                    },
                    route_caps: RouteCapabilities {
                        max_payload: 244,
                        supports_encryption: true,
                        ..RouteCapabilities::default()
                    },
                    display_name: Some("BLE Cancel Tag".into()),
                    hardware_key: Some(HardwareKey::MacAddress([
                        0xDF, 0xB0, 0x9C, 0x00, 0x01, 0x01,
                    ])),
                    target_hint: None,
                    panel_hint: Some((24, 8)),
                    payload: DiscoveryPayload::None,
                },
            )
            .expect("ingest BLE tag");
        coord.set_transfer_capabilities(dev, caps);

        let clock = DeterministicClock::new();
        // Stall after image write #2 (PIPE_START + PIPE_DATA sent, before PIPE_END).
        let transport = ScriptedBleTransport::new(
            24,
            8,
            24,
            caps,
            limits,
            BleFaultScript::StallAfterImageWrites(2),
        );
        let (display, driver) = Display::new(
            dev,
            CallerId::new("od-cli"),
            coord,
            FakeAuthenticator::always_succeed(None),
            transport.clone(),
            clock.clone(),
        );

        let changed = load_named_fixture("aligned_24x8_changed").unwrap();
        let ones = load_named_fixture("aligned_24x8_ones").unwrap();
        let expected_ones = ones.pack_full().unwrap();

        let mut drv = pin!(driver.run());
        let mut cx = Context::from_waker(Waker::noop());

        // 1. Submit upload #1 and pump until it stalls mid-upload at image write #2.
        let job1 = {
            let mut sub = pin!(display.submit(
                UpdateKind::Full,
                &changed,
                UpdateOptions {
                    compression: CompressionPolicy::PreferCompressed,
                    ..UpdateOptions::default()
                },
            ));
            loop {
                if let Poll::Ready(res) = sub.as_mut().poll(&mut cx) {
                    break res.expect("submit job1");
                }
                let _ = drv.as_mut().poll(&mut cx);
                let _ = clock.advance_to_pending_deadline();
            }
        };
        for _ in 0..50 {
            let _ = drv.as_mut().poll(&mut cx);
            if transport.observed_image_writes() >= 2 {
                break;
            }
            let _ = clock.advance_to_pending_deadline();
        }
        assert!(
            transport.observed_image_writes() >= 2,
            "upload #1 must reach mid-upload write before cancellation"
        );
        assert!(
            transport.delivered_bytes().is_empty(),
            "uncommitted mid-upload bytes must not be committed before END"
        );

        // 2. Cancel upload #1 cooperatively (as CLI SIGINT handler does) and verify clean retirement.
        {
            let mut cancel_fut = pin!(display.cancel(job1));
            for _ in 0..50 {
                let _ = drv.as_mut().poll(&mut cx);
                if let Poll::Ready(res) = cancel_fut.as_mut().poll(&mut cx) {
                    res.expect("cooperative cancel");
                    break;
                }
            }
            let mut wait_fut = pin!(display.wait_outcome(job1));
            let outcome1 = loop {
                let _ = drv.as_mut().poll(&mut cx);
                if let Poll::Ready(res) = wait_fut.as_mut().poll(&mut cx) {
                    break res;
                }
                let _ = clock.advance_to_pending_deadline();
            };
            assert_eq!(outcome1, Err(UpdateError::Cancelled));
        }

        // 3. Inject stale notifications from retired generation 1 (PIPE_END_ACK + REFRESH_SUCCESS).
        transport.inject_event(CoordinatorEvent::Notification {
            device_id: dev,
            handle: ConnectionHandle(1),
            generation: ConnectionGeneration(1),
            frame: vec![wire::RESP_ACK as u8, wire::CMD_PIPE_WRITE_END as u8],
        });
        transport.inject_event(CoordinatorEvent::Notification {
            device_id: dev,
            handle: ConnectionHandle(1),
            generation: ConnectionGeneration(1),
            frame: vec![
                wire::RESP_ACK as u8,
                wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
            ],
        });
        for _ in 0..10 {
            let _ = drv.as_mut().poll(&mut cx);
        }

        // 4. Clear stall fault and run upload #2 over BLE reconnect (generation 2).
        transport.set_fault(BleFaultScript::None);
        let outcome2 = {
            let mut up2 = pin!(display.update_with_options(
                UpdateKind::Full,
                &ones,
                UpdateOptions {
                    compression: CompressionPolicy::PreferCompressed,
                    ..UpdateOptions::default()
                },
            ));
            loop {
                let _ = drv.as_mut().poll(&mut cx);
                if let Poll::Ready(res) = up2.as_mut().poll(&mut cx) {
                    break res.expect("second BLE upload after reconnect must succeed");
                }
                let _ = clock.advance_to_pending_deadline();
            }
        };
        assert_eq!(outcome2.confirmed_kind, UpdateKind::Full);
        assert_eq!(transport.delivered_bytes(), expected_ones);
    }

    // Part B: Multi-tag isolation on a shared Coordinator — a stalled BLE tag A never blocks
    // healthy BLE tag B from probing ReadIdent/ReadConfig and completing a compressed upload.
    {
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let dev_stalled = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: RouteKind::Ble {
                        peripheral_id: "ble-stalled".into(),
                        address: None,
                    },
                    route_caps: RouteCapabilities {
                        max_payload: 244,
                        supports_encryption: true,
                        ..RouteCapabilities::default()
                    },
                    display_name: Some("Stalled Tag".into()),
                    hardware_key: Some(HardwareKey::MacAddress([0xAA, 0, 0, 0, 0, 1])),
                    target_hint: None,
                    panel_hint: Some((24, 8)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        let dev_healthy = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: RouteKind::Ble {
                        peripheral_id: "ble-healthy".into(),
                        address: None,
                    },
                    route_caps: RouteCapabilities {
                        max_payload: 244,
                        supports_encryption: true,
                        ..RouteCapabilities::default()
                    },
                    display_name: Some("Healthy Tag".into()),
                    hardware_key: Some(HardwareKey::MacAddress([0xAA, 0, 0, 0, 0, 2])),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        coord.set_transfer_capabilities(dev_stalled, caps);

        let mut ble_stalled = ScriptedBleTransport::new(
            24,
            8,
            24,
            caps,
            limits,
            BleFaultScript::StallAfterImageWrites(1),
        );
        let mut ble_healthy =
            ScriptedBleTransport::new(24, 8, 24, caps, limits, BleFaultScript::None);
        let clock = DeterministicClock::new();
        let mut auth = FakeAuthenticator::always_succeed(None);
        let caller = CallerId::new("multi-ble");

        let frame_bytes = load_named_fixture("aligned_24x8_changed")
            .unwrap()
            .pack_full()
            .unwrap();
        let job_stalled = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev_stalled,
                RouteSelection::Automatic,
                JobSpec::UploadImage(UploadImageSpec {
                    frame_bytes: frame_bytes.clone(),
                    width: 24,
                    height: 8,
                    want_partial: false,
                    partial_rect: None,
                    new_etag: None,
                    refresh_mode: UploadRefreshMode::Full,
                    prefer_compression: true,
                    require_auth: false,
                    security: DirectSecurity::Plaintext,
                    drive_mode: None,
                }),
            )
            .expect("submit stalled job");

        // Healthy tag executes ReadIdent, ReadConfig, and compressed UploadImage while stalled tag hangs.
        let job_ident = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev_healthy,
                RouteSelection::Automatic,
                JobSpec::ReadIdent,
            )
            .unwrap();
        let job_cfg = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev_healthy,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();
        let job_upload = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev_healthy,
                RouteSelection::Automatic,
                JobSpec::UploadImage(UploadImageSpec {
                    frame_bytes: frame_bytes.clone(),
                    width: 24,
                    height: 8,
                    want_partial: false,
                    partial_rect: None,
                    new_etag: None,
                    refresh_mode: UploadRefreshMode::Full,
                    prefer_compression: true,
                    require_auth: false,
                    security: DirectSecurity::Plaintext,
                    drive_mode: None,
                }),
            )
            .unwrap();

        let mut cx = Context::from_waker(Waker::noop());
        let mut pending: Option<CoordinatorEvent> = None;
        for _ in 0..200 {
            let now = clock.now_ms();
            let turn = coord.step_turn(now, pending.take(), &mut auth);
            let mut eff_stalled = Vec::new();
            let mut eff_healthy = Vec::new();
            for e in turn.effects.into_vec() {
                let target_dev = match &e {
                    CoordinatorEffect::Connect { device_id, .. }
                    | CoordinatorEffect::CancelConnect { device_id, .. }
                    | CoordinatorEffect::Disconnect { device_id, .. }
                    | CoordinatorEffect::Transmit { device_id, .. }
                    | CoordinatorEffect::RetireReceivePath { device_id, .. }
                    | CoordinatorEffect::BeginOrderedDrain { device_id, .. }
                    | CoordinatorEffect::StartAuth { device_id, .. } => Some(*device_id),
                    _ => None,
                };
                if target_dev == Some(dev_stalled) {
                    eff_stalled.push(e);
                } else if target_dev == Some(dev_healthy) {
                    eff_healthy.push(e);
                }
            }
            if !eff_stalled.is_empty() {
                let _ = pin!(ble_stalled.dispatch(eff_stalled, now)).poll(&mut cx);
            }
            if !eff_healthy.is_empty() {
                let _ = pin!(ble_healthy.dispatch(eff_healthy, now)).poll(&mut cx);
            }
            if let ResultLookup::Completed(out) = coord.lookup_result(now, &caller, job_upload) {
                assert!(
                    matches!(
                        out,
                        TerminalOutcome::Completed(ref res)
                            if res.steps.iter().any(|s| matches!(s, StepResult::ImageUploaded { .. }))
                    ),
                    "healthy tag upload must complete: {out:?}"
                );
                break;
            }
            if let Poll::Ready(Some(ev)) = pin!(ble_healthy.next_event()).poll(&mut cx) {
                pending = Some(ev);
                continue;
            }
            if let Poll::Ready(Some(ev)) = pin!(ble_stalled.next_event()).poll(&mut cx) {
                pending = Some(ev);
                continue;
            }
        }

        assert!(matches!(
            coord.lookup_result(clock.now_ms(), &caller, job_ident),
            ResultLookup::Completed(TerminalOutcome::Completed(_))
        ));
        assert!(matches!(
            coord.lookup_result(clock.now_ms(), &caller, job_cfg),
            ResultLookup::Completed(TerminalOutcome::Completed(_))
        ));
        assert_eq!(ble_healthy.delivered_bytes(), frame_bytes);
        // Meanwhile, stalled tag A is still pending (did not block B).
        assert_eq!(
            coord.lookup_result(clock.now_ms(), &caller, job_stalled),
            ResultLookup::Pending
        );
    }
}
