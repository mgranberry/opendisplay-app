use std::future::Future;
use std::io::Read;
use std::net::TcpListener;
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use std::thread;

use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::{FakeAuthenticator, MemoryStorage};
use od_host::coordinator::types::{CallerId, CoordinatorConfig, RouteCapabilities, RouteKind};
use od_host::coordinator::Coordinator;
use od_host::lan::{
    encode_lan_frame, parse_lan_service_record, validate_lan_records, LanDiscoveryError,
    LanFrameDecoder, LanFrameError, LoopbackLanServer, SystemAsyncClock, TcpTransport,
    LAN_MAX_FRAME, LAN_MAX_PAYLOAD,
};
use od_host::scripted::load_named_fixture;
use od_host::update::{Display, PartialRect, Region, UpdateError, UpdateKind, UpdateOptions};
use od_imaging::{ColorScheme, FrameLayout};
use od_proto::direct::TransferCapabilities;

fn block_on_pair<F: Future, D: Future>(driver_fut: D, client_fut: F) -> F::Output {
    let mut drv = pin!(driver_fut);
    let mut cli = pin!(client_fut);
    let mut cx = Context::from_waker(Waker::noop());
    let mut drv_done = false;
    loop {
        if let Poll::Ready(out) = cli.as_mut().poll(&mut cx) {
            return out;
        }
        if !drv_done && drv.as_mut().poll(&mut cx).is_ready() {
            drv_done = true;
        }
        if let Poll::Ready(out) = cli.as_mut().poll(&mut cx) {
            return out;
        }
        if drv_done {
            panic!("driver exited before client future");
        }
        thread::yield_now();
    }
}

#[test]
fn lan_framing_boundaries_fragmentation_coalescing_and_eof() {
    // 0 -> EmptyPayload
    assert_eq!(encode_lan_frame(&[]), Err(LanFrameError::EmptyPayload));
    let mut dec = LanFrameDecoder::new();
    assert_eq!(dec.push(&[0x00, 0x00]), Err(LanFrameError::EmptyPayload));

    // 1 and 4094 accepted (total frame <= 4096)
    let f1 = encode_lan_frame(&[0xAB]).unwrap();
    assert_eq!(f1, vec![0x01, 0x00, 0xAB]);
    let f_max = encode_lan_frame(&vec![0x5A; LAN_MAX_PAYLOAD]).unwrap();
    assert_eq!(f_max.len(), LAN_MAX_FRAME);

    // 4095 and 4096 rejected before body allocation
    assert_eq!(
        encode_lan_frame(&vec![0u8; 4095]),
        Err(LanFrameError::FrameTooLarge { declared: 4095 })
    );
    assert_eq!(
        encode_lan_frame(&vec![0u8; 4096]),
        Err(LanFrameError::FrameTooLarge { declared: 4096 })
    );
    let mut dec_big = LanFrameDecoder::new();
    assert_eq!(
        dec_big.push(&(4095u16).to_le_bytes()),
        Err(LanFrameError::FrameTooLarge { declared: 4095 })
    );
    let mut dec_big2 = LanFrameDecoder::new();
    assert_eq!(
        dec_big2.push(&(4096u16).to_le_bytes()),
        Err(LanFrameError::FrameTooLarge { declared: 4096 })
    );

    // Coalesced frames fed 1 byte at a time (fragmented headers & split payloads)
    let mut wire = Vec::new();
    wire.extend_from_slice(&f1);
    wire.extend_from_slice(&f_max);
    let mut dec_stream = LanFrameDecoder::new();
    let mut decoded = Vec::new();
    for b in wire.chunks(1) {
        decoded.extend(dec_stream.push(b).unwrap());
    }
    dec_stream.finish().unwrap();
    assert_eq!(decoded.len(), 2);
    assert_eq!(decoded[0], vec![0xAB]);
    assert_eq!(decoded[1], vec![0x5A; LAN_MAX_PAYLOAD]);

    // Truncated header & truncated payload at EOF
    let mut dec_hdr = LanFrameDecoder::new();
    assert!(dec_hdr.push(&[0x05]).unwrap().is_empty());
    assert_eq!(dec_hdr.finish(), Err(LanFrameError::TruncatedHeader));

    let mut dec_pay = LanFrameDecoder::new();
    assert!(dec_pay.push(&[0x04, 0x00, 0x11, 0x22]).unwrap().is_empty());
    assert_eq!(
        dec_pay.finish(),
        Err(LanFrameError::TruncatedPayload {
            expected: 4,
            actual: 2
        })
    );
}

#[test]
fn lan_discovery_ports_txt_tls_and_identity_rules() {
    let valid_msd = "000102030405060708090a508010";
    // Non-default SRV port + valid TXT
    let rec = parse_lan_service_record(
        "tag-a._opendisplay._tcp.local.",
        "192.168.1.50",
        Some(3446),
        &[
            ("mac", "aa:bb:cc:dd:ee:01"),
            ("tls", "0"),
            ("msd", valid_msd),
        ],
    )
    .unwrap();
    assert_eq!(rec.port, 3446);
    assert!(!rec.tls);
    assert!(rec.msd.is_some());

    // Default port when SRV port omitted
    let rec_def = parse_lan_service_record(
        "tag-a._opendisplay._tcp.local.",
        "192.168.1.51",
        None,
        &[("mac", "aa:bb:cc:dd:ee:01")],
    )
    .unwrap();
    assert_eq!(rec_def.port, 2446);

    // Two addresses for one device are valid
    validate_lan_records(&[rec.clone(), rec_def]).unwrap();

    // Ambiguous identity (two distinct MACs on same host:port) rejected
    let rec_other_mac = parse_lan_service_record(
        "tag-b._opendisplay._tcp.local.",
        "192.168.1.50",
        Some(3446),
        &[("mac", "aa:bb:cc:dd:ee:02")],
    )
    .unwrap();
    assert!(matches!(
        validate_lan_records(&[rec, rec_other_mac]),
        Err(LanDiscoveryError::AmbiguousIdentity(_))
    ));

    // Malformed TXT fields
    assert_eq!(
        parse_lan_service_record("x", "127.0.0.1", Some(2446), &[]),
        Err(LanDiscoveryError::MissingMac)
    );
    assert_eq!(
        parse_lan_service_record("x", "127.0.0.1", Some(2446), &[("mac", "bad")]),
        Err(LanDiscoveryError::InvalidMac)
    );
    assert_eq!(
        parse_lan_service_record(
            "x",
            "127.0.0.1",
            Some(2446),
            &[("mac", "aa:bb:cc:dd:ee:01"), ("tls", "maybe")]
        ),
        Err(LanDiscoveryError::InvalidTlsFlag)
    );
    assert!(matches!(
        parse_lan_service_record(
            "x",
            "127.0.0.1",
            Some(2446),
            &[
                ("mac", "aa:bb:cc:dd:ee:01"),
                ("msd", "000102030405060708090A508010")
            ]
        ),
        Err(LanDiscoveryError::InvalidMsdHex(_))
    ));

    // TLS-PSK requested -> unsupported without plaintext downgrade
    assert_eq!(
        parse_lan_service_record(
            "x",
            "127.0.0.1",
            Some(2447),
            &[("mac", "aa:bb:cc:dd:ee:01"), ("tls", "1")]
        ),
        Err(LanDiscoveryError::TlsPskUnsupported)
    );
}

#[test]
fn lan_tcp_loopback_full_partial_and_cancel_during_pending_read() {
    let caps = TransferCapabilities {
        supports_pipe: false,
        supports_compression: false,
        supports_partial: true,
        is_1bpp: true,
    };
    let srv = LoopbackLanServer::start(24, 8, 24, caps).unwrap();
    let endpoint = srv.endpoint();

    let cfg = CoordinatorConfig {
        refresh_timeout_ms: 1_000,
        upload_inactivity_timeout_ms: 1_000,
        ..CoordinatorConfig::default()
    };
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: RouteKind::Lan {
                    host: "127.0.0.1".into(),
                    port: 2446,
                },
                route_caps: RouteCapabilities {
                    max_payload: LAN_MAX_PAYLOAD,
                    supports_encryption: false,
                    ..RouteCapabilities::default()
                },
                display_name: Some("Loopback".into()),
                hardware_key: Some(HardwareKey::Serial("LOOP-1".into())),
                target_hint: None,
                panel_hint: Some((24, 8)),
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    coord.set_transfer_capabilities(dev, caps);
    coord.set_fast_refresh_supported(dev, true);

    let clock = SystemAsyncClock::new();
    let transport = TcpTransport::new(&endpoint, clock.clone());
    let (display, driver) = Display::new(
        dev,
        CallerId::new("lan-test"),
        coord,
        FakeAuthenticator::always_succeed(None),
        transport,
        clock,
    );

    let zero = load_named_fixture("aligned_24x8_zero").unwrap();
    let changed = load_named_fixture("aligned_24x8_changed").unwrap();
    block_on_pair(driver.run(), async {
        let full_out = display
            .update_with_options(
                UpdateKind::Full,
                &zero,
                UpdateOptions {
                    establish_baseline: true,
                    ..UpdateOptions::default()
                },
            )
            .await
            .unwrap();
        assert!(full_out.committed_etag.is_some());

        let part_out = display
            .update(
                UpdateKind::Partial,
                Region::new(
                    PartialRect {
                        x: 8,
                        y: 0,
                        w: 8,
                        h: 1,
                    },
                    &changed,
                )
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(part_out.confirmed_kind, UpdateKind::Partial);
    });
    assert_eq!(srv.delivered_bytes().len(), 26); // 24 full + 2 partial

    // Cancellation during a pending TCP read (peer accepts & reads START without replying).
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let silent_addr = listener.local_addr().unwrap();
    let accepted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let accepted_bg = std::sync::Arc::clone(&accepted);
    let peer = thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            match listener.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let mut buf = [0u8; 64];
                    let _ = s.read(&mut buf);
                    accepted_bg.store(true, std::sync::atomic::Ordering::Release);
                    thread::sleep(std::time::Duration::from_millis(150));
                    return;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(_) => return,
            }
        }
    });

    let mut coord2 = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let dev2 = coord2
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: RouteKind::Lan {
                    host: "127.0.0.1".into(),
                    port: silent_addr.port(),
                },
                route_caps: RouteCapabilities {
                    max_payload: LAN_MAX_PAYLOAD,
                    ..RouteCapabilities::default()
                },
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("SILENT-1".into())),
                target_hint: None,
                panel_hint: Some((9, 3)),
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    let clock2 = SystemAsyncClock::new();
    let transport2 = TcpTransport::new(silent_addr.to_string(), clock2.clone());
    let (d2, drv2) = Display::new(
        dev2,
        CallerId::new("lan-cancel"),
        coord2,
        FakeAuthenticator::always_succeed(None),
        transport2,
        clock2,
    );
    let small = od_host::update::IndexedFrame {
        width: 9,
        height: 3,
        scheme: ColorScheme::Mono1Bpp,
        layout: FrameLayout::default(),
        pixels: vec![0; 27],
    };
    block_on_pair(drv2.run(), async {
        let job = d2
            .submit(UpdateKind::Full, &small, UpdateOptions::default())
            .await
            .unwrap();
        // Wait until the peer has accepted and received START, so TcpTransport is in a pending read.
        std::future::poll_fn(|cx| {
            if accepted.load(std::sync::atomic::Ordering::Acquire) {
                Poll::Ready(())
            } else {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        })
        .await;
        d2.cancel(job).await.unwrap();
        let res = d2.wait_outcome(job).await;
        assert_eq!(res, Err(UpdateError::Cancelled));
    });
    let _ = peer.join();
}
