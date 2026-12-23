//! OD-137 end-to-end loopback UDPv6/UDPv4 fault-injection integration tests for `od-host`:
//! - Real OS loopback UDPv6 Pipe image upload (`UdpTransport` + `Coordinator` + `Display`
//!   against `od_device_net::UdpSession`) with injected packet loss and reordering
//! - Busy-peer rejection over real loopback UDP
//! - Reliable unicast UDPv6 button & telemetry push (`UdpTelemetryReceiver` <-> `TelemetryPushState`)
//!   with dropped push datagrams and dropped ACKs verifying deduplication & retry convergence

use std::convert::Infallible;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use od_device::control::{ControlCommitError, DeviceControl, DeviceIdentConfig};
use od_device::ota::NoopOtaSink;
use od_device::storage::ConfigWriteReassembler;
use od_device::{
    DisplayConfiguration, DisplaySink, PartialRect, PipeLimits, RefreshMode, SharedDevice,
};
use od_device_net::cadence::{RadioCadence, RadioCadenceConfig};
use od_device_net::framing::StreamFrameError;
use od_device_net::session::{UdpSession, UDP_PEER_TIMEOUT_MS};
use od_device_net::telemetry_push::{
    decode_device_telemetry_control, encode_telemetry_subscribe, TelemetryDeviceControl,
    TelemetryPushConfig, TelemetryPushReason, TelemetryPushState, TELEMETRY_PUSH_FRAME_LEN,
    TELEMETRY_SUBSCRIBE_LEN,
};
use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::{FakeAuthenticator, MemoryStorage};
use od_host::coordinator::types::{
    CallerId, CoordinatorConfig, RouteCapabilities, RouteKind, WriteId,
};
use od_host::coordinator::Coordinator;
use od_host::lan::{SystemAsyncClock, UdpTelemetryReceiver, UdpTransport};
use od_host::update::{AsyncTransport, Display, IndexedFrame, UpdateKind, UpdateOptions};
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;

const W: u16 = 64;
const H: u16 = 32;
const FRAME_BYTES: usize = (W as usize * H as usize) / 8; // 256 B

fn bind_loopback_udp() -> UdpSocket {
    UdpSocket::bind("[::1]:0")
        .or_else(|_| UdpSocket::bind("127.0.0.1:0"))
        .expect("bind loopback udp")
}

struct LoopbackControl {
    display: DisplayConfiguration,
}

impl od_device::control::BoardCrypto for LoopbackControl {
    fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
        &od_crypto_rust::SoftwareAes128
    }
    fn p256_engine(&self) -> &dyn od_device::control::P256Provider {
        &od_crypto_rust::sec2::ecdh::SoftwareP256
    }
}

impl DeviceControl for LoopbackControl {
    type Crypto = Self;

    fn board_crypto(&self) -> &Self::Crypto {
        self
    }

    fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
        self
    }

    fn ident(&self) -> DeviceIdentConfig {
        DeviceIdentConfig {
            display: self.display,
            target: FirmwareTarget::Nrf52840,
            panel_ic_type: 0x0013,
            board: Some("od137-loopback"),
        }
    }

    fn current_config(&self) -> &[u8] {
        &[]
    }

    async fn commit_config(&mut self, _blob: &[u8]) -> Result<(), ControlCommitError> {
        Ok(())
    }

    fn reboot(&mut self) -> ! {
        unreachable!("reboot not expected")
    }
}

struct SharedRecordingSink {
    pixels: Arc<Mutex<Vec<u8>>>,
}

impl DisplaySink for SharedRecordingSink {
    type Error = Infallible;

    async fn begin_frame(
        &mut self,
        _display: DisplayConfiguration,
        _partial_rect: Option<PartialRect>,
    ) -> Result<(), Self::Error> {
        self.pixels.lock().unwrap().fill(0);
        Ok(())
    }

    async fn write_chunk(&mut self, offset: usize, packed: &[u8]) -> Result<(), Self::Error> {
        let mut guard = self.pixels.lock().unwrap();
        guard[offset..offset + packed.len()].copy_from_slice(packed);
        Ok(())
    }

    async fn refresh(&mut self, _mode: RefreshMode) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn abort(&mut self) {}
}

#[test]
fn loopback_udpv6_pipe_upload_survives_packet_loss_and_reordering() {
    let sock = bind_loopback_udp();
    let addr = sock.local_addr().unwrap();
    sock.set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let rendered = Arc::new(Mutex::new(vec![0u8; FRAME_BYTES]));
    let rendered_srv = Arc::clone(&rendered);
    let faults_injected = Arc::new(Mutex::new((0usize, 0usize))); // (dropped, reordered)
    let faults_srv = Arc::clone(&faults_injected);

    let srv_handle = thread::spawn(move || {
        let display = DisplayConfiguration {
            width: W,
            height: H,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: true,
        };
        let mut device = SharedDevice::<FRAME_BYTES>::new(display).unwrap();
        let mut sink = SharedRecordingSink {
            pixels: rendered_srv,
        };
        let mut control = LoopbackControl { display };
        let mut ota_sink = NoopOtaSink;
        let mut cfg_writer = ConfigWriteReassembler::new();
        let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
        let mut chunk_buf = [0u8; 512];
        let mut cfg_scratch = [0u8; 512];
        let mut session = UdpSession::<SocketAddr>::new(
            UDP_PEER_TIMEOUT_MS,
            PipeLimits {
                max_window: 4,
                max_ack_every: 2,
                max_frame: 67, // 3-byte header + 64-byte payload -> 4 data frames
            },
        );
        let t0 = Instant::now();
        let mut buf = [0u8; 1024];
        let mut dropped_seq1 = false;
        let mut held_for_reorder: Option<(SocketAddr, Vec<u8>)> = None;

        while !stop_srv.load(Ordering::Acquire) {
            let (n, peer) = match sock.recv_from(&mut buf) {
                Ok(pair) => pair,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => break,
            };
            let frame = buf[..n].to_vec();
            let is_pipe_data =
                frame.len() >= 3 && frame[0] == 0x00 && frame[1] == wire::CMD_PIPE_WRITE_DATA as u8;

            // Fault 1: Drop the first arrival of Pipe DATA seq 1.
            if is_pipe_data && frame[2] == 1 && !dropped_seq1 {
                dropped_seq1 = true;
                faults_srv.lock().unwrap().0 += 1;
                continue;
            }
            // Fault 2: Hold seq 2 until seq 3 arrives, then deliver seq 3 BEFORE seq 2.
            if is_pipe_data
                && frame[2] == 2
                && held_for_reorder.is_none()
                && faults_srv.lock().unwrap().1 == 0
            {
                held_for_reorder = Some((peer, frame));
                continue;
            }

            let mut deliver_list = vec![(peer, frame)];
            if is_pipe_data && deliver_list[0].1[2] == 3 {
                if let Some(held) = held_for_reorder.take() {
                    faults_srv.lock().unwrap().1 += 1;
                    deliver_list.push(held);
                }
            }

            for (src, pkt) in deliver_list {
                let now_ms = t0.elapsed().as_millis() as u64;
                let _ = futures::executor::block_on(session.handle_datagram(
                    src,
                    &pkt,
                    now_ms,
                    &mut device,
                    &mut sink,
                    &mut control,
                    &mut ota_sink,
                    &mut cfg_writer,
                    &mut cadence,
                    &mut chunk_buf,
                    &mut cfg_scratch,
                    || t0.elapsed().as_millis() as u64,
                    async |reply| -> Result<(), StreamFrameError<()>> {
                        sock.send_to(reply, src)
                            .map(|_| ())
                            .map_err(|_| StreamFrameError::Io(()))
                    },
                ));
            }
        }
    });

    let clock = SystemAsyncClock::new();
    let transport = UdpTransport::with_pace_delay(addr.to_string(), clock.clone(), Duration::ZERO);
    let metrics_handle = transport.clone();

    let cfg = CoordinatorConfig {
        connect_timeout_ms: 3_000,
        write_timeout_ms: 3_000,
        refresh_timeout_ms: 5_000,
        upload_inactivity_timeout_ms: 5_000,
        pipe_ack_retry_timeout_ms: 150,
        ..CoordinatorConfig::default()
    };
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: RouteKind::Lan {
                    host: addr.ip().to_string(),
                    port: addr.port(),
                },
                route_caps: RouteCapabilities {
                    max_payload: 67,
                    ..RouteCapabilities::default()
                },
                display_name: Some("od137-udp".into()),
                hardware_key: Some(HardwareKey::Serial("od137-udp".into())),
                target_hint: None,
                panel_hint: Some((W, H)),
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();

    // Build a deterministic 1bpp checkerboard image.
    let mut pixels = vec![0u8; (W as usize) * (H as usize)];
    for y in 0..H as usize {
        for x in 0..W as usize {
            pixels[y * W as usize + x] = u8::from(((x / 4) + (y / 4)) % 2 == 0);
        }
    }
    let frame = IndexedFrame {
        width: W,
        height: H,
        scheme: od_imaging::ColorScheme::Mono1Bpp,
        layout: od_imaging::FrameLayout::default(),
        pixels,
    };

    let (display, driver) = Display::new(
        dev,
        CallerId::new("od137-test"),
        coord,
        FakeAuthenticator::always_succeed(None),
        transport,
        clock,
    );

    let outcome = futures::executor::block_on(async {
        let client_fut = async {
            let opts = UpdateOptions {
                compression: od_proto::upload_policy::CompressionPolicy::ForceUncompressed,
                ..UpdateOptions::default()
            };
            display
                .update_with_options(UpdateKind::Full, frame, opts)
                .await
        };
        futures::pin_mut!(client_fut);
        let drv_fut = driver.run();
        futures::pin_mut!(drv_fut);
        match futures::future::select(client_fut, drv_fut).await {
            futures::future::Either::Left((res, _)) => res,
            futures::future::Either::Right(((), _)) => {
                panic!("driver exited before upload finished")
            }
        }
    });

    stop.store(true, Ordering::Release);
    srv_handle.join().unwrap();

    let _ = outcome.expect("UDPv6 Pipe upload must recover from packet loss and reordering");
    let (dropped, reordered) = *faults_injected.lock().unwrap();
    assert_eq!(dropped, 1, "expected 1 injected packet drop");
    assert_eq!(reordered, 1, "expected 1 injected packet reorder");

    let metrics = metrics_handle.metrics_snapshot();
    assert!(
        metrics.image_writes >= 7,
        "expected retransmissions in image_writes, got {}",
        metrics.image_writes
    );
    assert!(metrics.end_ack_us.is_some(), "expected END ACK timestamp");
    assert!(metrics.refresh_us.is_some(), "expected refresh timestamp");

    let device_pixels = rendered.lock().unwrap();
    assert!(
        device_pixels.iter().any(|&b| b != 0),
        "device framebuffer must contain rendered checkerboard pixels"
    );
}

#[test]
fn loopback_udp_busy_peer_rejection() {
    let sock = bind_loopback_udp();
    let addr = sock.local_addr().unwrap();
    sock.set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);

    let srv_handle = thread::spawn(move || {
        let display = DisplayConfiguration {
            width: W,
            height: H,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: true,
        };
        let mut device = SharedDevice::<FRAME_BYTES>::new(display).unwrap();
        let mut sink = SharedRecordingSink {
            pixels: Arc::new(Mutex::new(vec![0u8; FRAME_BYTES])),
        };
        let mut control = LoopbackControl { display };
        let mut ota_sink = NoopOtaSink;
        let mut cfg_writer = ConfigWriteReassembler::new();
        let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
        let mut chunk_buf = [0u8; 512];
        let mut cfg_scratch = [0u8; 512];
        let mut session = UdpSession::<SocketAddr>::new(
            UDP_PEER_TIMEOUT_MS,
            PipeLimits {
                max_window: 4,
                max_ack_every: 2,
                max_frame: 67,
            },
        );
        let t0 = Instant::now();
        let mut buf = [0u8; 512];
        while !stop_srv.load(Ordering::Acquire) {
            let (n, peer) = match sock.recv_from(&mut buf) {
                Ok(pair) => pair,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => break,
            };
            let now_ms = t0.elapsed().as_millis() as u64;
            let _ = futures::executor::block_on(session.handle_datagram(
                peer,
                &buf[..n],
                now_ms,
                &mut device,
                &mut sink,
                &mut control,
                &mut ota_sink,
                &mut cfg_writer,
                &mut cadence,
                &mut chunk_buf,
                &mut cfg_scratch,
                || t0.elapsed().as_millis() as u64,
                async |reply| -> Result<(), StreamFrameError<()>> {
                    sock.send_to(reply, peer)
                        .map(|_| ())
                        .map_err(|_| StreamFrameError::Io(()))
                },
            ));
        }
    });

    // Peer A opens a Direct Write upload and holds ownership.
    let peer_a = bind_loopback_udp();
    peer_a.connect(addr).unwrap();
    peer_a
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let direct_start = [0x00, wire::CMD_DIRECT_WRITE_START as u8];
    peer_a.send(&direct_start).unwrap();
    let mut ack_a = [0u8; 16];
    let n_a = peer_a.recv(&mut ack_a).unwrap();
    assert_eq!(&ack_a[..n_a], &[0x00, wire::CMD_DIRECT_WRITE_START as u8]);

    // Peer B (`UdpTransport`) sends CMD_READ_FW_VERSION and must receive exact busy NACK.
    let clock = SystemAsyncClock::new();
    let mut peer_b = UdpTransport::with_pace_delay(addr.to_string(), clock, Duration::ZERO);
    let dev_id = od_host::coordinator::types::DeviceId(1);
    let route_id = od_host::coordinator::types::RouteId(1);
    let gen = od_host::coordinator::types::ConnectionGeneration(1);

    let reply_b = futures::executor::block_on(async {
        peer_b
            .dispatch(
                vec![od_host::coordinator::types::CoordinatorEffect::Connect {
                    device_id: dev_id,
                    route_id,
                    generation: gen,
                    route_kind: RouteKind::Lan {
                        host: addr.ip().to_string(),
                        port: addr.port(),
                    },
                }],
                0,
            )
            .await;
        let handle = match peer_b.next_event().await.unwrap() {
            od_host::coordinator::types::CoordinatorEvent::Connected { handle, .. } => handle,
            other => panic!("expected Connected, got {other:?}"),
        };
        peer_b
            .dispatch(
                vec![od_host::coordinator::types::CoordinatorEffect::Transmit {
                    device_id: dev_id,
                    handle,
                    generation: gen,
                    write_id: WriteId(1),
                    frame: (wire::CMD_FIRMWARE_VERSION as u16).to_be_bytes().to_vec(),
                }],
                1,
            )
            .await;
        let _ = peer_b.next_event().await.unwrap(); // WriteCompleted
        let notif = match peer_b.next_event().await.unwrap() {
            od_host::coordinator::types::CoordinatorEvent::Notification { frame, .. } => frame,
            other => panic!("expected Notification, got {other:?}"),
        };
        peer_b
            .dispatch(
                vec![od_host::coordinator::types::CoordinatorEffect::Disconnect {
                    device_id: dev_id,
                    handle,
                    generation: gen,
                }],
                2,
            )
            .await;
        notif
    });

    assert_eq!(
        reply_b,
        vec![wire::RESP_NACK as u8, wire::CMD_FIRMWARE_VERSION as u8]
    );
    stop.store(true, Ordering::Release);
    srv_handle.join().unwrap();
}

#[test]
fn loopback_udpv6_telemetry_push_with_loss_and_dedup() {
    let dev_sock = bind_loopback_udp();
    let dev_addr = dev_sock.local_addr().unwrap();
    dev_sock
        .set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();

    let bind_rx = match dev_addr {
        SocketAddr::V6(_) => "[::1]:0".parse().unwrap(),
        SocketAddr::V4(_) => "127.0.0.1:0".parse().unwrap(),
    };
    let mut rx = UdpTelemetryReceiver::bind(bind_rx).unwrap();
    let mac = [0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02];
    let msd = [
        0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80, 0x90, 0xA0, 0xB0, 0xC0, 0xD0, 0xE0,
    ];

    // 1. Host sends subscribe control datagram to device.
    rx.send_subscribe(dev_addr, true).unwrap();
    let mut buf = [0u8; 64];
    let (n, host_peer) = dev_sock.recv_from(&mut buf).unwrap();
    assert_eq!(
        decode_device_telemetry_control(&buf[..n]),
        Ok(Some(TelemetryDeviceControl::Subscribe))
    );
    let mut sub_ack = [0u8; TELEMETRY_SUBSCRIBE_LEN];
    encode_telemetry_subscribe(true, &mut sub_ack).unwrap();
    dev_sock.send_to(&sub_ack, host_peer).unwrap();

    let mut push = TelemetryPushState::<SocketAddr>::new(TelemetryPushConfig {
        max_attempts: 4,
        initial_retry_ms: 100,
        max_retry_ms: 400,
        battery_delta_mv: 100,
        temp_delta_half_c: 4,
    });
    push.set_subscriber(Some(host_peer));
    assert!(push.on_telemetry_sample(1_000, true, 3_800, 44, msd));

    // 2. Attempt 1 is simulated as LOST in flight (not sent to `dev_sock`).
    let mut tx_buf = [0u8; TELEMETRY_PUSH_FRAME_LEN];
    let (dst1, n1) = push.poll_tx(1_000, mac, &mut tx_buf).unwrap();
    assert_eq!((dst1, n1), (host_peer, TELEMETRY_PUSH_FRAME_LEN));

    // 3. Attempt 2 arrives at `UdpTelemetryReceiver`, which sends ACK, but we DROP the ACK!
    let (dst2, n2) = push.poll_tx(1_100, mac, &mut tx_buf).unwrap();
    dev_sock.send_to(&tx_buf[..n2], dst2).unwrap();
    let ev2 = rx
        .recv_event(Duration::from_secs(1))
        .unwrap()
        .expect("attempt 2 must be received");
    assert_eq!(ev2.seq, 1);
    assert_eq!(ev2.mac, mac);
    assert_eq!(ev2.reason, TelemetryPushReason::BUTTON_EDGE);
    assert_eq!(ev2.msd_raw, msd);
    assert!(!ev2.duplicate);
    // Drain and discard the ACK from `dev_sock` to simulate lost ACK on return path.
    let (ack_n, _) = dev_sock.recv_from(&mut buf).unwrap();
    assert_eq!(
        decode_device_telemetry_control(&buf[..ack_n]),
        Ok(Some(TelemetryDeviceControl::Ack { seq: 1 }))
    );
    assert!(
        push.has_in_flight(),
        "device must still retry when ACK was lost"
    );

    // 4. Attempt 3 arrives at `UdpTelemetryReceiver` -> flagged `duplicate == true` AND re-ACKed!
    let (dst3, n3) = push.poll_tx(1_300, mac, &mut tx_buf).unwrap();
    dev_sock.send_to(&tx_buf[..n3], dst3).unwrap();
    let ev3 = rx
        .recv_event(Duration::from_secs(1))
        .unwrap()
        .expect("attempt 3 must be received");
    assert_eq!(ev3.seq, 1);
    assert!(
        ev3.duplicate,
        "retransmitted seq 1 must be flagged duplicate"
    );

    // 5. Device receives the re-ACK and clears in-flight, restoring deep sleep.
    let (ack_n2, ack_peer) = dev_sock.recv_from(&mut buf).unwrap();
    match decode_device_telemetry_control(&buf[..ack_n2]) {
        Ok(Some(TelemetryDeviceControl::Ack { seq })) => {
            assert!(push.on_ack(ack_peer, seq));
        }
        other => panic!("expected telemetry Ack, got {other:?}"),
    }
    assert!(!push.has_in_flight());
    assert_eq!(push.next_deadline_ms(), None);
}
