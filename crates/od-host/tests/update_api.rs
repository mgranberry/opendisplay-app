mod scripted_device {
    use std::collections::VecDeque;
    use std::future::Future;
    use std::pin::pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};

    use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
    use od_host::coordinator::ports::{FakeAuthenticator, MemoryStorage};
    use od_host::coordinator::types::{
        CallerId, ConnectionHandle, CoordinatorConfig, RouteCapabilities, RouteKind,
    };
    use od_host::coordinator::{Coordinator, CoordinatorEffect, CoordinatorEvent};
    use od_host::update::{AsyncClock, AsyncTransport, Display, DisplayDriver};
    use od_imaging::{ColorScheme, FrameLayout};
    use od_proto::direct::TransferCapabilities;
    use od_proto::direct_receiver::{
        DirectReceiveEvent, DirectReceiver, DirectReceiverConfig, NoInflater as DirectNoInflater,
    };
    use od_proto::generated::wire_constants as wire;
    use od_proto::pipe_receiver::{PipeReceiveEvent, PipeReceiver, PipeReceiverConfig};

    pub struct TransportState {
        pub next_handle: u64,
        pub drop_refresh: bool,
        pub hold_acks: bool,
        pub force_stale_etag: bool,
        pub image_writes_emitted: usize,
        pub delivered_bytes: Vec<u8>,
        panel_width: u16,
        panel_height: u16,
        expected_bytes: u32,
        supports_partial: bool,
        is_1bpp: bool,
        direct_rx: DirectReceiver,
        pipe_rx: PipeReceiver,
        pipe_reorder: Vec<u8>,
        pending_events: VecDeque<CoordinatorEvent>,
        event_waker: Option<Waker>,
    }

    #[derive(Clone)]
    pub struct ScriptedAsyncTransport {
        pub state: Arc<Mutex<TransportState>>,
    }

    impl ScriptedAsyncTransport {
        pub fn new(
            width: u16,
            height: u16,
            expected_bytes: u32,
            supports_partial: bool,
            is_1bpp: bool,
        ) -> Self {
            let direct_rx = DirectReceiver::new(DirectReceiverConfig {
                panel_width: width,
                panel_height: height,
                expected_frame_bytes: expected_bytes,
                supports_compression: false,
                supports_partial,
                is_1bpp,
                initial_etag: None,
            })
            .unwrap();
            let pipe_rx = PipeReceiver::new(PipeReceiverConfig {
                panel_width: width,
                panel_height: height,
                expected_frame_bytes: expected_bytes,
                max_window: 8,
                max_ack_every: 1,
                max_frame: 244,
                supports_selective_repeat: true,
                supports_compression: false,
                supports_partial,
                is_1bpp,
                initial_etag: None,
            })
            .unwrap();
            Self {
                state: Arc::new(Mutex::new(TransportState {
                    next_handle: 100,
                    drop_refresh: false,
                    hold_acks: false,
                    force_stale_etag: false,
                    image_writes_emitted: 0,
                    delivered_bytes: Vec::new(),
                    panel_width: width,
                    panel_height: height,
                    expected_bytes,
                    supports_partial,
                    is_1bpp,
                    direct_rx,
                    pipe_rx,
                    pipe_reorder: vec![0u8; 8 * 244],
                    pending_events: VecDeque::new(),
                    event_waker: None,
                })),
            }
        }
    }

    impl AsyncTransport for ScriptedAsyncTransport {
        async fn dispatch(&mut self, effects: Vec<CoordinatorEffect>, _now_ms: u64) {
            let mut st = self.state.lock().unwrap();
            for eff in effects {
                match eff {
                    CoordinatorEffect::Connect {
                        device_id,
                        route_id,
                        generation,
                        ..
                    } => {
                        let h = ConnectionHandle(st.next_handle);
                        st.next_handle += 1;
                        st.pending_events.push_back(CoordinatorEvent::Connected {
                            device_id,
                            route_id,
                            handle: h,
                            generation,
                        });
                    }
                    CoordinatorEffect::Disconnect {
                        device_id,
                        handle,
                        generation,
                    } => {
                        st.direct_rx.reset();
                        st.pipe_rx.reset();
                        st.pending_events.push_back(CoordinatorEvent::Disconnected {
                            device_id,
                            handle,
                            generation,
                        });
                    }
                    CoordinatorEffect::Transmit {
                        device_id,
                        handle,
                        generation,
                        write_id,
                        frame,
                        ..
                    } => {
                        st.pending_events
                            .push_back(CoordinatorEvent::WriteCompleted {
                                device_id,
                                handle,
                                generation,
                                write_id,
                            });
                        if frame.len() < 2 {
                            continue;
                        }
                        let op = u32::from(frame[1]);
                        if matches!(
                            op,
                            wire::CMD_DIRECT_WRITE_START
                                | wire::CMD_PARTIAL_WRITE_START
                                | wire::CMD_DIRECT_WRITE_DATA
                                | wire::CMD_DIRECT_WRITE_END
                        ) {
                            st.image_writes_emitted += 1;
                            if st.hold_acks {
                                continue;
                            }
                            if st.force_stale_etag && op == wire::CMD_PARTIAL_WRITE_START {
                                st.pending_events.push_back(CoordinatorEvent::Notification {
                                    device_id,
                                    handle,
                                    generation,
                                    frame: vec![
                                        wire::RESP_NACK as u8,
                                        wire::CMD_PARTIAL_WRITE_START as u8,
                                        wire::OD_ERR_PARTIAL_ETAG_MISMATCH as u8,
                                    ],
                                });
                                continue;
                            }
                            let mut inf = DirectNoInflater;
                            let mut reply = [0u8; 16];
                            let mut sink = Vec::new();
                            let drop_refresh = st.drop_refresh;
                            let res = st
                                .direct_rx
                                .handle_frame(&frame, &mut inf, &mut reply, |_, d| {
                                    sink.extend_from_slice(d);
                                    Ok::<(), ()>(())
                                })
                                .unwrap_or_else(|e| {
                                    panic!("direct_rx.handle_frame failed for op {op:#x}: {e:?}")
                                });
                            if !sink.is_empty() {
                                st.delivered_bytes.extend_from_slice(&sink);
                            }
                            if res.reply_len > 0 {
                                st.pending_events.push_back(CoordinatorEvent::Notification {
                                    device_id,
                                    handle,
                                    generation,
                                    frame: reply[..res.reply_len].to_vec(),
                                });
                            }
                            if matches!(res.event, DirectReceiveEvent::RefreshRequested { .. })
                                && !drop_refresh
                            {
                                if let Ok(fin) = st.direct_rx.complete_refresh(true, &mut reply) {
                                    st.pending_events.push_back(CoordinatorEvent::Notification {
                                        device_id,
                                        handle,
                                        generation,
                                        frame: reply[..fin.reply_len].to_vec(),
                                    });
                                    st.direct_rx.reset();
                                    st.pipe_rx = PipeReceiver::new(PipeReceiverConfig {
                                        panel_width: st.panel_width,
                                        panel_height: st.panel_height,
                                        expected_frame_bytes: st.expected_bytes,
                                        max_window: 8,
                                        max_ack_every: 1,
                                        max_frame: 244,
                                        supports_selective_repeat: true,
                                        supports_compression: false,
                                        supports_partial: st.supports_partial,
                                        is_1bpp: st.is_1bpp,
                                        initial_etag: st.direct_rx.committed_etag(),
                                    })
                                    .unwrap();
                                }
                            }
                        } else if matches!(
                            op,
                            wire::CMD_PIPE_WRITE_START
                                | wire::CMD_PIPE_WRITE_DATA
                                | wire::CMD_PIPE_WRITE_END
                        ) {
                            st.image_writes_emitted += 1;
                            let mut inf = DirectNoInflater;
                            let mut reply = [0u8; 16];
                            let mut sink = Vec::new();
                            let mut reorder = std::mem::take(&mut st.pipe_reorder);
                            let res = st
                                .pipe_rx
                                .handle_frame(&frame, &mut inf, &mut reorder, &mut reply, |_, d| {
                                    sink.extend_from_slice(d);
                                    Ok::<(), ()>(())
                                })
                                .unwrap_or_else(|e| {
                                    panic!("pipe_rx.handle_frame failed for op {op:#x}: {e:?}")
                                });
                            st.pipe_reorder = reorder;
                            if !sink.is_empty() {
                                st.delivered_bytes.extend_from_slice(&sink);
                            }
                            if res.reply_len > 0 {
                                st.pending_events.push_back(CoordinatorEvent::Notification {
                                    device_id,
                                    handle,
                                    generation,
                                    frame: reply[..res.reply_len].to_vec(),
                                });
                            }
                            if matches!(
                                res.event,
                                PipeReceiveEvent::AutoCommitRefreshRequested
                                    | PipeReceiveEvent::RefreshRequested { .. }
                            ) && !st.drop_refresh
                            {
                                if let Ok(fin) = st.pipe_rx.complete_refresh(true, &mut reply) {
                                    st.pending_events.push_back(CoordinatorEvent::Notification {
                                        device_id,
                                        handle,
                                        generation,
                                        frame: reply[..fin.reply_len].to_vec(),
                                    });
                                    st.pipe_rx.reset();
                                    st.direct_rx = DirectReceiver::new(DirectReceiverConfig {
                                        panel_width: st.panel_width,
                                        panel_height: st.panel_height,
                                        expected_frame_bytes: st.expected_bytes,
                                        supports_compression: false,
                                        supports_partial: st.supports_partial,
                                        is_1bpp: st.is_1bpp,
                                        initial_etag: st.pipe_rx.committed_etag(),
                                    })
                                    .unwrap();
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            if !st.pending_events.is_empty() {
                if let Some(w) = st.event_waker.take() {
                    w.wake();
                }
            }
        }

        async fn next_event(&mut self) -> Option<CoordinatorEvent> {
            std::future::poll_fn(|cx| {
                let mut st = self.state.lock().unwrap();
                if let Some(ev) = st.pending_events.pop_front() {
                    return Poll::Ready(Some(ev));
                }
                st.event_waker = Some(cx.waker().clone());
                Poll::Pending
            })
            .await
        }
    }

    struct ClockState {
        now_ms: u64,
        pending_deadline: Option<u64>,
        waker: Option<Waker>,
    }

    #[derive(Clone)]
    pub struct VirtualClock {
        state: Arc<Mutex<ClockState>>,
    }

    impl VirtualClock {
        pub fn new() -> Self {
            Self {
                state: Arc::new(Mutex::new(ClockState {
                    now_ms: 0,
                    pending_deadline: None,
                    waker: None,
                })),
            }
        }

        pub fn advance_to_pending_deadline(&self) -> bool {
            let mut st = self.state.lock().unwrap();
            let Some(deadline) = st.pending_deadline.take() else {
                return false;
            };
            st.now_ms = st.now_ms.max(deadline);
            if let Some(w) = st.waker.take() {
                w.wake();
            }
            true
        }
    }

    impl AsyncClock for VirtualClock {
        fn now_ms(&self) -> u64 {
            self.state.lock().unwrap().now_ms
        }

        async fn sleep_until(&mut self, deadline_ms: u64) {
            std::future::poll_fn(|cx| {
                let mut st = self.state.lock().unwrap();
                if st.now_ms >= deadline_ms {
                    st.pending_deadline = None;
                    return Poll::Ready(());
                }
                st.pending_deadline = Some(deadline_ms);
                st.waker = Some(cx.waker().clone());
                Poll::Pending
            })
            .await
        }
    }

    pub type TestDriver =
        DisplayDriver<ScriptedAsyncTransport, VirtualClock, FakeAuthenticator, MemoryStorage>;

    pub fn build_display_with_opt_caps(
        width: u16,
        height: u16,
        expected_bytes: u32,
        caps: Option<TransferCapabilities>,
        max_payload: usize,
        refresh_timeout_ms: u64,
    ) -> (
        Display,
        TestDriver,
        Arc<Mutex<TransportState>>,
        VirtualClock,
        od_host::coordinator::types::DeviceId,
    ) {
        build_display_with_sub_limit(
            width,
            height,
            expected_bytes,
            caps,
            max_payload,
            refresh_timeout_ms,
            CoordinatorConfig::default().max_progress_subscriptions,
        )
    }

    pub fn build_display_with_sub_limit(
        width: u16,
        height: u16,
        expected_bytes: u32,
        caps: Option<TransferCapabilities>,
        max_payload: usize,
        refresh_timeout_ms: u64,
        max_progress_subscriptions: usize,
    ) -> (
        Display,
        TestDriver,
        Arc<Mutex<TransportState>>,
        VirtualClock,
        od_host::coordinator::types::DeviceId,
    ) {
        let cfg = CoordinatorConfig {
            refresh_timeout_ms,
            upload_inactivity_timeout_ms: 100,
            max_progress_subscriptions,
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
                        max_payload,
                        supports_encryption: true,
                        ..RouteCapabilities::default()
                    },
                    display_name: Some("ScriptedDisplay".into()),
                    hardware_key: Some(HardwareKey::Serial("SCRIPT-01".into())),
                    target_hint: None,
                    panel_hint: Some((width, height)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        if let Some(c) = caps {
            coord.set_transfer_capabilities(dev, c);
        }
        let transport = ScriptedAsyncTransport::new(
            width,
            height,
            expected_bytes,
            caps.is_some_and(|c| c.supports_partial),
            caps.is_some_and(|c| c.is_1bpp),
        );
        let state = Arc::clone(&transport.state);
        let clock = VirtualClock::new();
        let (display, driver) = Display::new(
            dev,
            CallerId::new("app-client"),
            coord,
            FakeAuthenticator::always_succeed(None),
            transport,
            clock.clone(),
        );
        (display, driver, state, clock, dev)
    }

    pub fn build_display(
        width: u16,
        height: u16,
        expected_bytes: u32,
        caps: TransferCapabilities,
        max_payload: usize,
        refresh_timeout_ms: u64,
    ) -> (
        Display,
        TestDriver,
        Arc<Mutex<TransportState>>,
        VirtualClock,
    ) {
        let (display, driver, state, clock, _) = build_display_with_opt_caps(
            width,
            height,
            expected_bytes,
            Some(caps),
            max_payload,
            refresh_timeout_ms,
        );
        (display, driver, state, clock)
    }

    /// Cooperative local executor that drives `driver_fut` and `client_fut` concurrently
    /// until `client_fut` resolves, advancing `VirtualClock` when both tasks yield on a timer.
    pub fn drive_with<F: Future>(
        driver: TestDriver,
        clock: &VirtualClock,
        client_fut: F,
    ) -> F::Output {
        let mut driver_fut = pin!(driver.run());
        let mut client_fut = pin!(client_fut);
        let mut cx = Context::from_waker(Waker::noop());
        let mut driver_done = false;

        for _ in 0..10_000 {
            if let Poll::Ready(out) = client_fut.as_mut().poll(&mut cx) {
                return out;
            }
            if !driver_done && driver_fut.as_mut().poll(&mut cx).is_ready() {
                driver_done = true;
            }
            if let Poll::Ready(out) = client_fut.as_mut().poll(&mut cx) {
                return out;
            }
            if !driver_done {
                let _ = clock.advance_to_pending_deadline();
            } else {
                panic!("display driver exited before client future resolved");
            }
        }
        panic!("drive_with exceeded poll limit");
    }

    pub fn load_mono_odd_fixture() -> (od_host::update::IndexedFrame, Vec<u8>) {
        let batch = std::fs::read_to_string("fixtures/od26/batch.tsv").unwrap();
        assert!(batch
            .lines()
            .any(|l| l.starts_with("mono_odd\t") || l.starts_with("mono_odd ")));
        let tsv =
            std::fs::read_to_string("../od-imaging/tests/fixtures/python_layout.tsv").unwrap();
        let line = tsv
            .lines()
            .find(|l| l.starts_with("mono_odd\t"))
            .expect("mono_odd fixture");
        let cols: Vec<&str> = line.split('\t').collect();
        let width: u16 = cols[2].parse().unwrap();
        let height: u16 = cols[3].parse().unwrap();
        let pixels: Vec<u8> = cols[5]
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| {
                let s = std::str::from_utf8(c).unwrap();
                u8::from_str_radix(s, 16).unwrap()
            })
            .collect();
        let expected_packed: Vec<u8> = cols[6]
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| {
                let s = std::str::from_utf8(c).unwrap();
                u8::from_str_radix(s, 16).unwrap()
            })
            .collect();
        (
            od_host::update::IndexedFrame {
                width,
                height,
                scheme: ColorScheme::Mono1Bpp,
                layout: FrameLayout::default(),
                pixels,
            },
            expected_packed,
        )
    }
}

/// Pure application-client module importing ONLY `od_host::update::*` (no route/protocol imports).
mod client_api {
    use od_host::update::{
        CompressionPolicy, Diff, Display, IndexedFrame, PartialRect, Region, Regions, UpdateError,
        UpdateEventKind,
        UpdateKind::{Fast, Full, Partial},
        UpdateOptions, UpdateOutcome,
    };

    pub async fn run_a1_full(
        display: &Display,
        frame: &IndexedFrame,
        fixture_id: &str,
    ) -> Result<UpdateOutcome, UpdateError> {
        display
            .update_with_options(
                Full,
                frame,
                UpdateOptions {
                    fixture_id: Some(fixture_id.into()),
                    compression: CompressionPolicy::ForceUncompressed,
                    require_auth: false,
                    establish_baseline: false,
                    ..UpdateOptions::default()
                },
            )
            .await
    }

    pub async fn run_a1_cancel_in_flight(display: &Display, frame: &IndexedFrame) {
        let job = display
            .submit(Full, frame, UpdateOptions::default())
            .await
            .unwrap();
        display.cancel(job).await.unwrap();
        let res = display.wait_outcome(job).await;
        assert_eq!(res, Err(UpdateError::Cancelled));
    }

    pub async fn run_a1_retry(display: &Display, frame: &IndexedFrame) {
        let ok = display.update(Full, frame).await.unwrap();
        assert_eq!(ok.confirmed_kind, Full);
        assert!(!ok.unchanged);
    }

    pub async fn establish_baseline(display: &Display, frame: &IndexedFrame) {
        let ok = display
            .update_with_options(
                Full,
                frame,
                UpdateOptions {
                    establish_baseline: true,
                    compression: CompressionPolicy::ForceUncompressed,
                    ..UpdateOptions::default()
                },
            )
            .await
            .unwrap();
        assert!(ok.committed_etag.is_some());
    }

    pub async fn run_a2_full_then_partial_and_fast(
        display: &Display,
        before: &IndexedFrame,
        after: &IndexedFrame,
    ) {
        let full_ok = display
            .update_with_options(
                Full,
                before,
                UpdateOptions {
                    establish_baseline: true,
                    compression: CompressionPolicy::ForceUncompressed,
                    ..UpdateOptions::default()
                },
            )
            .await
            .unwrap();
        assert!(full_ok.committed_etag.is_some());

        let r_ok = display
            .update(
                Partial,
                Region::new(
                    PartialRect {
                        x: 8,
                        y: 0,
                        w: 8,
                        h: 4,
                    },
                    after,
                )
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_ok.confirmed_kind, Partial);
        assert_eq!(
            r_ok.affected_bounds,
            Some(PartialRect {
                x: 8,
                y: 0,
                w: 8,
                h: 4
            })
        );
        assert_ne!(r_ok.committed_etag, full_ok.committed_etag);

        let mut after2 = after.clone();
        after2.pixels[0] = 1;
        let d_ok = display
            .update(Partial, Diff::between(after, &after2).unwrap())
            .await
            .unwrap();
        assert_eq!(d_ok.confirmed_kind, Partial);
        assert!(d_ok.affected_bounds.is_some());

        let rs_ok = display
            .update(
                Partial,
                Regions::new(
                    &[
                        PartialRect {
                            x: 0,
                            y: 0,
                            w: 4,
                            h: 2,
                        },
                        PartialRect {
                            x: 10,
                            y: 4,
                            w: 4,
                            h: 2,
                        },
                    ],
                    &after2,
                )
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            rs_ok.affected_bounds,
            Some(PartialRect {
                x: 0,
                y: 0,
                w: 16,
                h: 6
            })
        );

        let fast_ok = display.update(Fast, &after2).await.unwrap();
        assert_eq!(fast_ok.confirmed_kind, Fast);

        assert!(display
            .events()
            .iter()
            .any(|e| matches!(e.kind, UpdateEventKind::Completed(_))));
    }

    pub async fn run_a2_unchanged_diff(display: &Display, frame: &IndexedFrame) -> UpdateOutcome {
        display
            .update(Partial, Diff::between(frame, frame).unwrap())
            .await
            .unwrap()
    }

    pub async fn assert_partial_rejected(display: &Display, scene: &IndexedFrame) -> UpdateError {
        display
            .update(
                Partial,
                Region::new(
                    PartialRect {
                        x: 0,
                        y: 0,
                        w: 8,
                        h: 4,
                    },
                    scene,
                )
                .unwrap(),
            )
            .await
            .unwrap_err()
    }
}

#[test]
fn a1_public_api_full_mono_odd_cancel_drop_and_retry() {
    let (frame, expected_packed) = scripted_device::load_mono_odd_fixture();
    let caps = od_proto::direct::TransferCapabilities {
        supports_pipe: false,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: true,
    };

    // 1. Success path: mono_odd Full upload with stable run_id, fixture_id, monotonic offsets.
    let (display, driver, state, clock) =
        scripted_device::build_display(9, 3, expected_packed.len() as u32, caps, 244, 50);
    let outcome = scripted_device::drive_with(
        driver,
        &clock,
        client_api::run_a1_full(&display, &frame, "mono_odd"),
    )
    .unwrap();
    assert_eq!(outcome.confirmed_kind, od_host::update::UpdateKind::Full);
    assert!(!outcome.unchanged);
    assert_eq!(state.lock().unwrap().delivered_bytes, expected_packed);
    let events = display.events();
    assert!(events.iter().all(|e| e.run_id == outcome.run_id));
    assert!(events
        .iter()
        .all(|e| e.fixture_id.as_deref() == Some("mono_odd")));
    assert!(events.windows(2).all(|w| w[0].offset_us <= w[1].offset_us));

    // 2. Explicit in-flight cancel, drop-to-cancel, and retry.
    let (display2, driver2, state2, clock2) =
        scripted_device::build_display(9, 3, expected_packed.len() as u32, caps, 244, 50);
    state2.lock().unwrap().hold_acks = true;
    scripted_device::drive_with(driver2, &clock2, async {
        client_api::run_a1_cancel_in_flight(&display2, &frame).await;

        // Dropping an in-flight update() future cancels it cleanly without wedging the display.
        {
            use std::future::Future;
            use std::pin::pin;
            use std::task::{Context, Waker};
            let mut in_flight = pin!(display2.update(od_host::update::UpdateKind::Full, &frame));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(in_flight.as_mut().poll(&mut cx).is_pending());
        }

        state2.lock().unwrap().hold_acks = false;
        client_api::run_a1_retry(&display2, &frame).await;
    });
    assert!(state2
        .lock()
        .unwrap()
        .delivered_bytes
        .ends_with(&expected_packed));
}

#[test]
fn a1_missing_refresh_returns_timeout() {
    let (frame, expected_packed) = scripted_device::load_mono_odd_fixture();
    let caps = od_proto::direct::TransferCapabilities {
        supports_pipe: false,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: true,
    };
    let (display, driver, state, clock) =
        scripted_device::build_display(9, 3, expected_packed.len() as u32, caps, 244, 10);
    state.lock().unwrap().drop_refresh = true;
    let err = scripted_device::drive_with(
        driver,
        &clock,
        client_api::run_a1_full(&display, &frame, "mono_odd"),
    )
    .unwrap_err();
    assert!(matches!(
        err,
        od_host::update::UpdateError::Timeout | od_host::update::UpdateError::UncertainOutcome(_)
    ));
}

#[test]
fn a2_fast_partial_unchanged_and_baseline_rejections() {
    let before = od_host::update::IndexedFrame {
        width: 16,
        height: 8,
        scheme: od_imaging::ColorScheme::Mono1Bpp,
        layout: od_imaging::FrameLayout::default(),
        pixels: vec![0u8; 16 * 8],
    };
    let mut after = before.clone();
    after.pixels[10] = 1; // inside x=8..16, y=0..1

    let direct_partial_caps = od_proto::direct::TransferCapabilities {
        supports_pipe: false,
        supports_compression: false,
        supports_partial: true,
        is_1bpp: true,
    };
    let (display, driver, state, clock) =
        scripted_device::build_display(16, 8, 16, direct_partial_caps, 244, 50);
    let same = scripted_device::drive_with(driver, &clock, async {
        client_api::run_a2_full_then_partial_and_fast(&display, &before, &after).await;
        client_api::establish_baseline(&display, &after).await;
        let writes_before = state.lock().unwrap().image_writes_emitted;
        let same = client_api::run_a2_unchanged_diff(&display, &after).await;
        assert_eq!(state.lock().unwrap().image_writes_emitted, writes_before);
        same
    });
    assert!(same.unchanged);

    // Unavailable baseline fails before any image writes.
    let (no_base, no_base_drv, no_base_st, no_base_clk) =
        scripted_device::build_display(16, 8, 16, direct_partial_caps, 244, 50);
    let err = scripted_device::drive_with(
        no_base_drv,
        &no_base_clk,
        client_api::assert_partial_rejected(&no_base, &after),
    );
    assert_eq!(err, od_host::update::UpdateError::MissingBaseline);
    assert_eq!(no_base_st.lock().unwrap().image_writes_emitted, 0);

    // Unsupported partial fails before any image writes.
    let no_partial_caps = od_proto::direct::TransferCapabilities {
        supports_pipe: false,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: true,
    };
    let (no_part, no_part_drv, no_part_st, no_part_clk) =
        scripted_device::build_display(16, 8, 16, no_partial_caps, 244, 50);
    let err = scripted_device::drive_with(
        no_part_drv,
        &no_part_clk,
        client_api::assert_partial_rejected(&no_part, &after),
    );
    assert!(matches!(err, od_host::update::UpdateError::Unsupported(_)));
    assert_eq!(no_part_st.lock().unwrap().image_writes_emitted, 0);

    // Stale baseline ETag NACK maps to UpdateError::StaleBaseline.
    let (stale, stale_drv, stale_st, stale_clk) =
        scripted_device::build_display(16, 8, 16, direct_partial_caps, 244, 50);
    let err = scripted_device::drive_with(stale_drv, &stale_clk, async {
        client_api::establish_baseline(&stale, &before).await;
        stale_st.lock().unwrap().force_stale_etag = true;
        client_api::assert_partial_rejected(&stale, &after).await
    });
    assert_eq!(err, od_host::update::UpdateError::StaleBaseline);
}

#[cfg(test)]
mod review_regressions {
    use super::scripted_device::*;
    use od_host::update::*;
    use od_proto::direct::TransferCapabilities;
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Waker};

    fn frame() -> IndexedFrame {
        IndexedFrame {
            width: 24,
            height: 1,
            scheme: od_imaging::ColorScheme::Mono1Bpp,
            layout: Default::default(),
            pixels: vec![0; 24],
        }
    }

    fn caps(pipe: bool) -> TransferCapabilities {
        TransferCapabilities {
            supports_pipe: pipe,
            supports_partial: true,
            supports_compression: false,
            is_1bpp: true,
        }
    }

    fn opts() -> UpdateOptions {
        UpdateOptions {
            establish_baseline: true,
            ..Default::default()
        }
    }

    fn rect(x: u16) -> PartialRect {
        PartialRect {
            x,
            y: 0,
            w: 8,
            h: 1,
        }
    }

    #[test]
    fn review_1_cancel_drop_before_ack_completes_only_retry() {
        let (d, driver, st, c) = build_display(24, 1, 3, caps(false), 244, 50);
        let f = frame();
        drive_with(driver, &c, async {
            {
                let mut u = pin!(d.update(UpdateKind::Full, &f));
                assert!(u
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending());
            }
            d.update(UpdateKind::Full, &f).await.unwrap();
            assert_eq!(st.lock().unwrap().delivered_bytes.len(), 3);
        });
    }

    #[test]
    fn review_2_closed_driver_fails_immediately_and_handle_drop_finishes_active_job() {
        let (d, driver, _, _) = build_display(24, 1, 3, caps(false), 244, 50);
        drop(driver);
        let f = frame();
        let mut fut = pin!(d.update(UpdateKind::Full, &f));
        let poll = fut.as_mut().poll(&mut Context::from_waker(Waker::noop()));
        assert!(matches!(
            poll,
            std::task::Poll::Ready(Err(UpdateError::Transport(_)))
        ));

        // Dropping the last Display handle while a job is active still lets the driver finish cleanly.
        let (d2, driver2, st2, c2) = build_display(24, 1, 3, caps(false), 244, 50);
        let mut drv_fut = pin!(driver2.run());
        let mut cx = Context::from_waker(Waker::noop());
        {
            let mut sub_fut = pin!(d2.submit(UpdateKind::Full, &f, UpdateOptions::default()));
            assert!(sub_fut.as_mut().poll(&mut cx).is_pending());
            assert!(drv_fut.as_mut().poll(&mut cx).is_pending());
            let _job = match sub_fut.as_mut().poll(&mut cx) {
                std::task::Poll::Ready(Ok(j)) => j,
                other => panic!("expected submitted job, got {other:?}"),
            };
        }
        drop(d2);
        for _ in 0..1000 {
            if drv_fut.as_mut().poll(&mut cx).is_ready() {
                break;
            }
            let _ = c2.advance_to_pending_deadline();
        }
        assert_eq!(st2.lock().unwrap().delivered_bytes.len(), 3);
    }

    #[test]
    fn review_3_uncompressed_pipe_establish_baseline_then_partial_succeeds() {
        let (d, driver, _, c) = build_display(24, 1, 3, caps(true), 244, 50);
        let f = frame();
        drive_with(driver, &c, async {
            let out = d
                .update_with_options(UpdateKind::Full, &f, opts())
                .await
                .unwrap();
            assert!(out.committed_etag.is_some());
            let mut a = f.clone();
            a.pixels[0] = 1;
            let p_out = d
                .update(UpdateKind::Partial, Region::new(rect(0), &a).unwrap())
                .await
                .unwrap();
            assert!(p_out.committed_etag.is_some());
            assert_ne!(p_out.committed_etag, out.committed_etag);
        });
    }

    #[test]
    fn review_4_regions_preserves_gap_pixels_from_baseline() {
        let (d, driver, st, c) = build_display(24, 1, 3, caps(false), 244, 50);
        let f = frame();
        let mut a = f.clone();
        a.pixels.fill(1);
        drive_with(driver, &c, async {
            d.update_with_options(UpdateKind::Full, &f, opts())
                .await
                .unwrap();
            d.update(
                UpdateKind::Partial,
                Regions::new(&[rect(0), rect(16)], &a).unwrap(),
            )
            .await
            .unwrap();
            let s = st.lock().unwrap();
            // Full (3 bytes: 00 00 00) + Partial old (00 00 00) + Partial new (FF 00 FF)
            assert_eq!(
                &s.delivered_bytes[3..9],
                &[0x00, 0x00, 0x00, 0xFF, 0x00, 0xFF]
            );
        });
    }

    #[test]
    fn review_5_disjoint_partial_regions_preserve_composite_baseline() {
        let (d, driver, st, c) = build_display(24, 1, 3, caps(false), 244, 50);
        let f = frame();
        let mut a = f.clone();
        a.pixels.fill(1);
        drive_with(driver, &c, async {
            d.update_with_options(UpdateKind::Full, &f, opts())
                .await
                .unwrap();
            for x in [0, 16] {
                d.update(UpdateKind::Partial, Region::new(rect(x), &a).unwrap())
                    .await
                    .unwrap();
            }
            let s = st.lock().unwrap();
            // Full (00 00 00) + Region0 (old=00, new=FF) + Region16 (old=00, new=FF)
            assert_eq!(&s.delivered_bytes[5..7], &[0x00, 0xFF]);
        });
    }

    #[test]
    fn review_6_unverified_diff_rejects_stale_prior_instead_of_unchanged() {
        let (d, driver, st, c) = build_display(24, 1, 3, caps(false), 244, 50);
        let f = frame();
        let mut a = f.clone();
        a.pixels.fill(1);
        drive_with(driver, &c, async {
            d.update_with_options(UpdateKind::Full, &f, opts())
                .await
                .unwrap();
            let writes_before = st.lock().unwrap().image_writes_emitted;
            let res = d
                .update(UpdateKind::Partial, Diff::between(&a, &a).unwrap())
                .await;
            assert_eq!(res, Err(UpdateError::StaleBaseline));
            assert_eq!(st.lock().unwrap().image_writes_emitted, writes_before);
        });
    }

    #[test]
    fn unsupported_fast_default_caps_and_submit_unchanged_diff() {
        let (d, mut driver, st, c, dev) =
            build_display_with_opt_caps(24, 1, 3, Some(caps(false)), 244, 50);
        driver
            .coordinator_mut()
            .set_fast_refresh_supported(dev, false);
        let f = frame();
        drive_with(driver, &c, async {
            let err = d.update(UpdateKind::Fast, &f).await.unwrap_err();
            assert!(matches!(err, UpdateError::Unsupported(_)));
            assert_eq!(st.lock().unwrap().image_writes_emitted, 0);

            d.update_with_options(UpdateKind::Full, &f, opts())
                .await
                .unwrap();
            let job = d
                .submit(
                    UpdateKind::Partial,
                    Diff::between(&f, &f).unwrap(),
                    UpdateOptions::default(),
                )
                .await
                .unwrap();
            let out = d.wait_outcome(job).await.unwrap();
            assert!(out.unchanged);
        });

        // Default/unverified capabilities (no set_transfer_capabilities): Fast & Partial rejected with 0 writes.
        let (du, drvu, stu, cu, _) = build_display_with_opt_caps(24, 1, 3, None, 244, 50);
        drive_with(drvu, &cu, async {
            let err_fast = du.update(UpdateKind::Fast, &f).await.unwrap_err();
            assert!(matches!(err_fast, UpdateError::Unsupported(_)));
            let err_part = du
                .update(UpdateKind::Partial, Region::new(rect(0), &f).unwrap())
                .await
                .unwrap_err();
            assert!(matches!(err_part, UpdateError::Unsupported(_)));
            assert_eq!(stu.lock().unwrap().image_writes_emitted, 0);
        });
    }
}

#[cfg(test)]
mod review_more {
    use super::scripted_device::*;
    use od_host::update::*;
    use od_proto::direct::TransferCapabilities;

    fn frame(w: u16) -> IndexedFrame {
        IndexedFrame {
            width: w,
            height: 1,
            scheme: od_imaging::ColorScheme::Mono1Bpp,
            layout: Default::default(),
            pixels: vec![0; w as usize],
        }
    }

    fn caps() -> TransferCapabilities {
        TransferCapabilities {
            supports_pipe: false,
            supports_partial: true,
            supports_compression: false,
            is_1bpp: true,
        }
    }

    fn opts() -> UpdateOptions {
        UpdateOptions {
            establish_baseline: true,
            ..Default::default()
        }
    }

    fn rect(x: u16, w: u16) -> PartialRect {
        PartialRect { x, y: 0, w, h: 1 }
    }

    #[test]
    fn review_r2_single_unaligned_region_preserves_padding_bits() {
        let (d, driver, st, c) = build_display(24, 1, 3, caps(), 244, 50);
        let f = frame(24);
        let mut a = f.clone();
        a.pixels.fill(1);
        drive_with(driver, &c, async {
            d.update_with_options(UpdateKind::Full, &f, opts())
                .await
                .unwrap();
            d.update(
                UpdateKind::Partial,
                Regions::new(&[rect(1, 1)], &a).unwrap(),
            )
            .await
            .unwrap();
            let s = st.lock().unwrap();
            assert_eq!(s.delivered_bytes[4].count_ones(), 1);
        });
    }

    #[test]
    fn review_r2_mismatched_baseline_dimensions_returns_error_not_panic() {
        let (d, driver, _, c) = build_display(24, 1, 3, caps(), 244, 50);
        drive_with(driver, &c, async {
            d.update_with_options(UpdateKind::Full, &frame(24), opts())
                .await
                .unwrap();
            assert!(d
                .update(
                    UpdateKind::Partial,
                    Regions::new(&[rect(0, 8), rect(24, 8)], &frame(32)).unwrap()
                )
                .await
                .is_err());
        });
    }

    #[test]
    fn review_r2_right_edge_width_overflow_returns_invalid_rect() {
        assert!(Regions::new(&[rect(65534, 1)], &frame(65535)).is_err());
    }

    #[test]
    fn review_r2_cancellation_survives_saturated_command_queue() {
        use std::{
            future::Future,
            task::{Context, Waker},
        };
        let (d, driver, st, c) = build_display(24, 1, 3, caps(), 244, 50);
        st.lock().unwrap().hold_acks = true;
        let mut drv = Box::pin(driver.run());
        let mut cx = Context::from_waker(Waker::noop());
        let f = frame(24);
        let mut u = Box::pin(d.update(UpdateKind::Full, &f));
        assert!(u.as_mut().poll(&mut cx).is_pending());
        assert!(drv.as_mut().poll(&mut cx).is_pending());
        assert!(u.as_mut().poll(&mut cx).is_pending());
        assert!(drv.as_mut().poll(&mut cx).is_pending());
        for _ in 0..64 {
            let mut sub = Box::pin(d.submit(UpdateKind::Full, &f, Default::default()));
            assert!(sub.as_mut().poll(&mut cx).is_pending());
        }
        drop(u);
        for _ in 0..10 {
            let _ = drv.as_mut().poll(&mut cx);
            let _ = c.advance_to_pending_deadline();
        }
        assert!(d
            .events()
            .iter()
            .any(|ev| matches!(ev.kind, UpdateEventKind::Cancelled)));
    }

    #[test]
    fn review_r2_small_payload_honors_planned_uncompressed_direct() {
        let mut cap = caps();
        cap.supports_compression = true;
        let (d, driver, _, c) = build_display(24, 1, 3, cap, 5, 50);
        drive_with(driver, &c, async {
            d.update(UpdateKind::Full, &frame(24)).await.unwrap();
        });
    }

    #[test]
    fn review_r2_subscription_failure_still_tracks_admitted_upload() {
        let (d, driver, st, c, _) =
            build_display_with_sub_limit(24, 1, 3, Some(caps()), 244, 50, 0);
        drive_with(driver, &c, async {
            let result = d.update(UpdateKind::Full, &frame(24)).await;
            let state = st.lock().unwrap();
            assert!(result.is_ok() || state.image_writes_emitted == 0);
        });
    }
}

#[cfg(test)]
mod review_ack {
    use super::scripted_device::*;
    use od_host::update::*;
    use od_proto::direct::TransferCapabilities;

    fn frame(w: u16) -> IndexedFrame {
        IndexedFrame {
            width: w,
            height: 1,
            scheme: od_imaging::ColorScheme::Mono1Bpp,
            layout: Default::default(),
            pixels: vec![0; w as usize],
        }
    }

    fn caps() -> TransferCapabilities {
        TransferCapabilities {
            supports_pipe: false,
            supports_partial: true,
            supports_compression: false,
            is_1bpp: true,
        }
    }

    #[test]
    fn review_r3_queue_full_after_ack_still_returns_completed_outcome() {
        use std::{
            future::Future,
            task::{Context, Poll, Waker},
        };
        let (d, driver, st, _) = build_display(24, 1, 3, caps(), 244, 50);
        let f = frame(24);
        let mut cx = Context::from_waker(Waker::noop());
        let mut drv = Box::pin(driver.run());
        let mut u = Box::pin(d.update(UpdateKind::Full, &f));
        assert!(u.as_mut().poll(&mut cx).is_pending());
        assert!(drv.as_mut().poll(&mut cx).is_pending());
        for _ in 0..64 {
            let mut sub = Box::pin(d.submit(UpdateKind::Full, &f, Default::default()));
            assert!(sub.as_mut().poll(&mut cx).is_pending());
        }
        let outcome = u.as_mut().poll(&mut cx);
        assert!(matches!(outcome, Poll::Ready(Ok(_))));
        assert_eq!(st.lock().unwrap().delivered_bytes.len(), 3);
    }

    #[test]
    fn review_r3_driver_shutdown_after_success_still_returns_completed_outcome() {
        use std::{
            future::Future,
            task::{Context, Poll, Waker},
        };
        let (d, driver, _, _) = build_display(24, 1, 3, caps(), 244, 50);
        let f = frame(24);
        let mut cx = Context::from_waker(Waker::noop());
        let mut drv = Box::pin(driver.run());
        let mut u = Box::pin(d.update(UpdateKind::Full, &f));
        assert!(u.as_mut().poll(&mut cx).is_pending());
        assert!(drv.as_mut().poll(&mut cx).is_pending());
        assert!(matches!(
            d.events().last().unwrap().kind,
            UpdateEventKind::Completed(_)
        ));
        drop(drv);
        let out = u.as_mut().poll(&mut cx);
        assert!(matches!(out, Poll::Ready(Ok(_))));
    }

    #[test]
    fn review_r3_wrong_display_handle_rejected_for_wait_and_cancel() {
        use std::{
            future::Future,
            task::{Context, Poll, Waker},
        };
        let f = frame(24);
        let mut cx = Context::from_waker(Waker::noop());
        let (d1, drv1, _, _) = build_display(24, 1, 3, caps(), 244, 50);
        let (d2, drv2, _, _) = build_display(24, 1, 3, caps(), 244, 50);
        let mut x = Box::pin(drv1.run());
        let mut y = Box::pin(drv2.run());
        let mut a = Box::pin(d1.submit(UpdateKind::Full, &f, Default::default()));
        let mut b = Box::pin(d2.submit(UpdateKind::Fast, &f, Default::default()));
        assert!(a.as_mut().poll(&mut cx).is_pending());
        assert!(b.as_mut().poll(&mut cx).is_pending());
        assert!(x.as_mut().poll(&mut cx).is_pending());
        assert!(y.as_mut().poll(&mut cx).is_pending());
        let Poll::Ready(Ok(first)) = a.as_mut().poll(&mut cx) else {
            panic!()
        };
        let Poll::Ready(Ok(_second)) = b.as_mut().poll(&mut cx) else {
            panic!()
        };
        let mut w = Box::pin(d2.wait_outcome(first));
        let out = w.as_mut().poll(&mut cx);
        assert!(matches!(
            out,
            Poll::Ready(Err(UpdateError::InvalidSource(_)))
        ));

        let mut c_fut = Box::pin(d2.cancel(first));
        let c_out = c_fut.as_mut().poll(&mut cx);
        assert!(matches!(
            c_out,
            Poll::Ready(Err(UpdateError::InvalidSource(_)))
        ));
    }

    #[test]
    fn review_r4_cancel_in_progress_when_driver_drops() {
        use std::{
            future::Future,
            task::{Context, Poll, Waker},
        };
        let (f, expected) = load_mono_odd_fixture();
        let caps = od_proto::direct::TransferCapabilities {
            supports_pipe: false,
            supports_partial: false,
            supports_compression: false,
            is_1bpp: true,
        };
        let (d, driver, st, _) = build_display(9, 3, expected.len() as u32, caps, 244, 50);
        st.lock().unwrap().hold_acks = true;
        let mut cx = Context::from_waker(Waker::noop());
        let mut drv = Box::pin(driver.run());
        let mut s = Box::pin(d.submit(UpdateKind::Full, &f, Default::default()));
        assert!(s.as_mut().poll(&mut cx).is_pending());
        assert!(drv.as_mut().poll(&mut cx).is_pending());
        let Poll::Ready(Ok(job)) = s.as_mut().poll(&mut cx) else {
            panic!()
        };
        let mut c = Box::pin(d.cancel(job));
        assert!(c.as_mut().poll(&mut cx).is_pending());
        drop(drv);
        let out = c.as_mut().poll(&mut cx);
        assert!(
            matches!(out, Poll::Ready(Err(_))),
            "after driver drop: {out:?}"
        );
    }
}
