//! OD-203 (`R01`, `§5.1`, `R12`, `G19`) host regression suite:
//!
//! 1. `G19` / `R01`: Two independent default `Display::new(...)` drivers using
//!    `OsRandomEtagSource` upload distinct images `A` and `B` to one simulated
//!    device; Driver A's subsequent partial update `A -> A'` is rejected with
//!    exact wire `ETAG_MISMATCH` (`FF 76 01` / `FF 85 09 <mode>`) and **zero**
//!    panel writes.
//! 2. `R01`: `seed_verified_baseline` never derives future ETags from the
//!    restored value, and `etag == 0` invalidates any existing baseline.
//! 3. `§5.1`: `ConfirmedBaseline` is invalidated immediately when a destructive
//!    `START` is transmitted, remains cleared on uncertain failure/disconnect,
//!    and is installed atomically with patched composite pixels only after
//!    refresh completion is confirmed.
//! 4. `R12`: Configured-drive `0x0085` uploads default to Direct (`PIPELINED=0`)
//!    unless peer configured-drive Pipe support is positively confirmed, and
//!    revoke confirmation immediately upon `OD_ERR_DRIVE_UNSUPPORTED`.

use core::num::NonZeroU32;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::{pin, Pin};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::{FakeAuthenticator, MemoryStorage};
use od_host::coordinator::types::{
    CallerId, CallerPermissions, ConnectionHandle, CoordinatorConfig, CoordinatorEffect,
    CoordinatorEvent, DeviceId, DeviceSnapshot, DriveModeSummary, FailureReason, JobSpec,
    ResultLookup, RouteCapabilities, RouteId, RouteKind, RouteSelection, TerminalOutcome,
    UploadImageSpec, UploadRefreshMode,
};
use od_host::coordinator::Coordinator;
use od_host::update::{
    AsyncClock, AsyncTransport, Diff, Display, DisplayDriver, EtagSource, IndexedFrame,
    OsRandomEtagSource, SequenceEtagSource, UpdateError, UpdateKind, UpdateOptions,
};
use od_imaging::{ColorScheme, FrameLayout};
use od_proto::direct::{DirectSecurity, TransferCapabilities};
use od_proto::direct_receiver::{
    DirectReceiveEvent, DirectReceiver, DirectReceiverConfig, NoInflater as DirectNoInflater,
};
use od_proto::drive_modes::{DriveModeCapabilities, PartialRect};
use od_proto::generated::wire_constants as wire;
use od_proto::pipe_receiver::{
    PipeReceiveEvent, PipeReceivePhase, PipeReceiver, PipeReceiverConfig,
};

fn noop_waker() -> Waker {
    fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(core::ptr::null(), &VTABLE)
    }
    fn wake(_: *const ()) {}
    fn wake_by_ref(_: *const ()) {}
    fn drop(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, wake, wake_by_ref, drop);
    // SAFETY: vtable functions are pure no-ops that never dereference the null pointer.
    unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) }
}

fn drive_until<T, F, D>(client_fut: F, driver_fut: D) -> T
where
    F: Future<Output = T>,
    D: Future<Output = ()>,
{
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    let mut client = pin!(client_fut);
    let mut driver = pin!(driver_fut);
    for _ in 0..8_000 {
        if let Poll::Ready(val) = client.as_mut().poll(&mut cx) {
            return val;
        }
        let _ = driver.as_mut().poll(&mut cx);
    }
    panic!("drive_until exceeded iteration budget without resolving");
}

#[derive(Clone, Default)]
struct ManualClock {
    now_ms: Arc<Mutex<u64>>,
}

impl ManualClock {
    fn new() -> Self {
        Self::default()
    }
}

impl AsyncClock for ManualClock {
    fn now_ms(&self) -> u64 {
        *self.now_ms.lock().unwrap()
    }

    fn sleep_until(&mut self, _deadline_ms: u64) -> impl Future<Output = ()> {
        core::future::pending::<()>()
    }
}

struct SharedDeviceState {
    direct_rx: DirectReceiver,
    pipe_rx: PipeReceiver,
    pipe_reorder: Vec<u8>,
    width: u16,
    height: u16,
    expected_bytes: u32,
    panel_write_count: usize,
    refresh_count: usize,
    sent_frames: Vec<Vec<u8>>,
    replies: Vec<Vec<u8>>,
    disconnect_after_start: bool,
    next_handle: u64,
}

impl SharedDeviceState {
    fn new(width: u16, height: u16, expected_bytes: u32) -> Self {
        let direct_rx = DirectReceiver::new(DirectReceiverConfig {
            panel_width: width,
            panel_height: height,
            expected_frame_bytes: expected_bytes,
            supports_compression: false,
            supports_partial: true,
            is_1bpp: true,
            initial_etag: None,
        })
        .unwrap();
        let pipe_rx = PipeReceiver::new(PipeReceiverConfig {
            panel_width: width,
            panel_height: height,
            expected_frame_bytes: expected_bytes,
            supports_compression: false,
            supports_partial: true,
            is_1bpp: true,
            max_window: 16,
            max_ack_every: 4,
            max_frame: 244,
            supports_selective_repeat: false,
            initial_etag: None,
        })
        .unwrap();
        Self {
            direct_rx,
            pipe_rx,
            pipe_reorder: vec![0u8; 4096],
            width,
            height,
            expected_bytes,
            panel_write_count: 0,
            refresh_count: 0,
            sent_frames: Vec::new(),
            replies: Vec::new(),
            disconnect_after_start: false,
            next_handle: 1,
        }
    }

    fn sync_etags(&mut self, etag: Option<u32>) {
        self.direct_rx = DirectReceiver::new(DirectReceiverConfig {
            panel_width: self.width,
            panel_height: self.height,
            expected_frame_bytes: self.expected_bytes,
            supports_compression: false,
            supports_partial: true,
            is_1bpp: true,
            initial_etag: etag,
        })
        .unwrap();
        self.pipe_rx = PipeReceiver::new(PipeReceiverConfig {
            panel_width: self.width,
            panel_height: self.height,
            expected_frame_bytes: self.expected_bytes,
            supports_compression: false,
            supports_partial: true,
            is_1bpp: true,
            max_window: 16,
            max_ack_every: 4,
            max_frame: 244,
            supports_selective_repeat: false,
            initial_etag: etag,
        })
        .unwrap();
    }
}

/// Transport adapter connecting one `DisplayDriver` to a shared simulated device.
/// Each driver has its own `local_events` queue while sharing the physical
/// device receivers and panel counters.
#[derive(Clone)]
struct SharedDeviceTransport {
    device: Arc<Mutex<SharedDeviceState>>,
    local_events: Arc<Mutex<VecDeque<CoordinatorEvent>>>,
}

impl SharedDeviceTransport {
    fn attach(device: Arc<Mutex<SharedDeviceState>>) -> Self {
        Self {
            device,
            local_events: Arc::new(Mutex::new(VecDeque::new())),
        }
    }
}

impl AsyncTransport for SharedDeviceTransport {
    async fn dispatch(&mut self, effects: Vec<CoordinatorEffect>, _now_ms: u64) {
        let mut st = self.device.lock().unwrap();
        let mut evs = self.local_events.lock().unwrap();
        for eff in effects {
            match eff {
                CoordinatorEffect::Connect {
                    device_id,
                    route_id,
                    generation,
                    ..
                } => {
                    let handle = ConnectionHandle(st.next_handle);
                    st.next_handle += 1;
                    evs.push_back(CoordinatorEvent::Connected {
                        device_id,
                        route_id,
                        handle,
                        generation,
                    });
                }
                CoordinatorEffect::Disconnect {
                    device_id,
                    handle,
                    generation,
                } => {
                    evs.push_back(CoordinatorEvent::Disconnected {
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
                } => {
                    st.sent_frames.push(frame.clone());
                    evs.push_back(CoordinatorEvent::WriteCompleted {
                        device_id,
                        handle,
                        generation,
                        write_id,
                    });

                    let op = if frame.len() >= 2 {
                        u32::from(u16::from_be_bytes([frame[0], frame[1]]))
                    } else {
                        0
                    };
                    if st.disconnect_after_start
                        && matches!(
                            op,
                            wire::CMD_DIRECT_WRITE_START
                                | wire::CMD_PARTIAL_WRITE_START
                                | wire::CMD_PIPE_WRITE_START
                                | wire::CMD_DRIVE_WRITE_START
                        )
                    {
                        st.disconnect_after_start = false;
                        st.direct_rx.reset();
                        st.pipe_rx.reset();
                        evs.push_back(CoordinatorEvent::Disconnected {
                            device_id,
                            handle,
                            generation,
                        });
                        continue;
                    }

                    let is_pipe_frame = matches!(
                        op,
                        wire::CMD_PIPE_WRITE_START
                            | wire::CMD_PIPE_WRITE_DATA
                            | wire::CMD_PIPE_WRITE_END
                    ) || (op == wire::CMD_DIRECT_WRITE_END
                        && st.pipe_rx.phase() != PipeReceivePhase::Idle);

                    let mut inf = DirectNoInflater;
                    let mut reply = [0u8; 64];

                    if is_pipe_frame {
                        let mut reorder = core::mem::take(&mut st.pipe_reorder);
                        let mut writes = 0usize;
                        let r = st
                            .pipe_rx
                            .handle_frame(&frame, &mut inf, &mut reorder, &mut reply, |_, chunk| {
                                if !chunk.is_empty() {
                                    writes += 1;
                                }
                                Ok::<(), ()>(())
                            })
                            .unwrap();
                        st.pipe_reorder = reorder;
                        st.panel_write_count += writes;
                        if r.reply_len > 0 {
                            let bytes = reply[..r.reply_len].to_vec();
                            st.replies.push(bytes.clone());
                            evs.push_back(CoordinatorEvent::Notification {
                                device_id,
                                handle,
                                generation,
                                frame: bytes,
                            });
                        }
                        if matches!(r.event, PipeReceiveEvent::RefreshRequested { .. }) {
                            st.refresh_count += 1;
                            let fin = st.pipe_rx.complete_refresh(true, &mut reply).unwrap();
                            let committed = st.pipe_rx.committed_etag();
                            if fin.reply_len > 0 {
                                let bytes = reply[..fin.reply_len].to_vec();
                                st.replies.push(bytes.clone());
                                evs.push_back(CoordinatorEvent::Notification {
                                    device_id,
                                    handle,
                                    generation,
                                    frame: bytes,
                                });
                            }
                            st.sync_etags(committed);
                        }
                    } else if op == wire::CMD_DRIVE_WRITE_START {
                        let od_proto::command::Command::DriveWriteStart { config: cfg, .. } =
                            od_proto::command::CommandDecoder::decode(&frame).unwrap()
                        else {
                            panic!("expected DriveWriteStart");
                        };
                        let expected = if let Some(rect) = cfg.rect {
                            u32::from(rect.w / 8) * u32::from(rect.h) * 2
                        } else {
                            st.expected_bytes
                        };
                        let res = st
                            .direct_rx
                            .begin_drive_write(cfg, 1, expected, 23, &mut inf, &mut reply)
                            .unwrap();
                        if res.reply_len > 0 {
                            let bytes = reply[..res.reply_len].to_vec();
                            st.replies.push(bytes.clone());
                            evs.push_back(CoordinatorEvent::Notification {
                                device_id,
                                handle,
                                generation,
                                frame: bytes,
                            });
                        }
                    } else {
                        let mut writes = 0usize;
                        let res = st
                            .direct_rx
                            .handle_frame(&frame, &mut inf, &mut reply, |_, chunk| {
                                if !chunk.is_empty() {
                                    writes += 1;
                                }
                                Ok::<(), ()>(())
                            })
                            .unwrap();
                        st.panel_write_count += writes;
                        if res.reply_len > 0 {
                            let bytes = reply[..res.reply_len].to_vec();
                            st.replies.push(bytes.clone());
                            evs.push_back(CoordinatorEvent::Notification {
                                device_id,
                                handle,
                                generation,
                                frame: bytes,
                            });
                        }
                        if matches!(res.event, DirectReceiveEvent::RefreshRequested { .. }) {
                            st.refresh_count += 1;
                            let fin = st.direct_rx.complete_refresh(true, &mut reply).unwrap();
                            let committed = st.direct_rx.committed_etag();
                            if fin.reply_len > 0 {
                                let bytes = reply[..fin.reply_len].to_vec();
                                st.replies.push(bytes.clone());
                                evs.push_back(CoordinatorEvent::Notification {
                                    device_id,
                                    handle,
                                    generation,
                                    frame: bytes,
                                });
                            }
                            st.sync_etags(committed);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn next_event(&mut self) -> impl Future<Output = Option<CoordinatorEvent>> {
        let local_events = Arc::clone(&self.local_events);
        struct NextEv(Arc<Mutex<VecDeque<CoordinatorEvent>>>);
        impl Future for NextEv {
            type Output = Option<CoordinatorEvent>;
            fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
                if let Some(ev) = self.0.lock().unwrap().pop_front() {
                    Poll::Ready(Some(ev))
                } else {
                    Poll::Pending
                }
            }
        }
        NextEv(local_events)
    }
}

fn make_mono_coord(
    width: u16,
    height: u16,
    supports_pipe: bool,
    drive_modes: Vec<DriveModeSummary>,
) -> (Coordinator<MemoryStorage>, DeviceId, RouteId) {
    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: RouteKind::Ble {
                    peripheral_id: "od203-tag".into(),
                    address: Some([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01]),
                },
                route_caps: RouteCapabilities {
                    max_payload: 244,
                    supports_encryption: false,
                    ..RouteCapabilities::default()
                },
                display_name: Some("OD203-Tag".into()),
                hardware_key: Some(HardwareKey::MacAddress([
                    0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01,
                ])),
                target_hint: None,
                panel_hint: Some((width, height)),
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    let mut snap: DeviceSnapshot = coord
        .snapshot()
        .devices
        .into_iter()
        .find(|d| d.device_id == dev)
        .unwrap();
    let route = snap.routes[0].route_id;
    snap.panel = Some((width, height));
    snap.drive_modes = drive_modes;
    snap.drive_capabilities = Some(DriveModeCapabilities::from_parts(
        false, false, true, false, true, false, 0, width, height, false,
    ));
    snap.transfer_capabilities = TransferCapabilities {
        supports_pipe,
        supports_compression: false,
        supports_partial: true,
        is_1bpp: true,
    };
    coord.seed_cached_snapshot(dev, &snap);
    (coord, dev, route)
}

fn mono_frame(width: u16, height: u16, fill: u8) -> IndexedFrame {
    IndexedFrame {
        width,
        height,
        scheme: ColorScheme::Mono1Bpp,
        layout: FrameLayout::default(),
        pixels: vec![fill; usize::from(width) * usize::from(height)],
    }
}

fn configured_mono_modes() -> Vec<DriveModeSummary> {
    vec![
        DriveModeSummary {
            mode_index: 0,
            name: "mono_full".into(),
            color_scheme: wire::ColorScheme::Mono as u8,
            passes: 1,
            requires_old_and_new_planes: false,
            supports_rectangle: false,
            rectangle_requires_full_frame: true,
            rectangle_alignment: 8,
            ..Default::default()
        },
        DriveModeSummary {
            mode_index: 1,
            name: "mono_rect".into(),
            color_scheme: wire::ColorScheme::Mono as u8,
            passes: 1,
            requires_old_and_new_planes: true,
            supports_rectangle: true,
            rectangle_requires_full_frame: false,
            rectangle_alignment: 8,
            ..Default::default()
        },
    ]
}

/// `G19` / `R01`: Two independent default `Display::new(...)` drivers upload distinct
/// images `A` and `B` to one simulated device; Driver A's subsequent partial update
/// `A -> A'` is rejected with exact `ETAG_MISMATCH` (`FF 76 01` for legacy `0x0076`
/// and `FF 85 09 01` for configured-drive `0x0085` RECT) and **zero** panel writes.
#[test]
fn g19_independent_default_drivers_reject_stale_partial_with_zero_panel_writes() {
    let (w, h) = (16u16, 8u16);
    let expected_bytes = u32::from(w / 8) * u32::from(h);
    let frame_a = mono_frame(w, h, 0);
    let mut frame_a_prime = frame_a.clone();
    frame_a_prime.pixels[0] = 1;
    let frame_b = mono_frame(w, h, 1);

    // --- Case 1: Legacy 0x0076 partial path ---
    {
        let device = Arc::new(Mutex::new(SharedDeviceState::new(w, h, expected_bytes)));

        let (coord_a, dev_a, _) = make_mono_coord(w, h, false, Vec::new());
        let (disp_a, drv_a) = Display::new(
            dev_a,
            CallerId::new("host-a"),
            coord_a,
            FakeAuthenticator::always_succeed(None),
            SharedDeviceTransport::attach(Arc::clone(&device)),
            ManualClock::new(),
        );

        let (coord_b, dev_b, _) = make_mono_coord(w, h, false, Vec::new());
        let (disp_b, drv_b) = Display::new(
            dev_b,
            CallerId::new("host-b"),
            coord_b,
            FakeAuthenticator::always_succeed(None),
            SharedDeviceTransport::attach(Arc::clone(&device)),
            ManualClock::new(),
        );

        let (out_a, out_b, err_a_partial) = drive_until(
            async {
                let out_a = disp_a
                    .update_with_options(
                        UpdateKind::Full,
                        &frame_a,
                        UpdateOptions {
                            establish_baseline: true,
                            ..UpdateOptions::default()
                        },
                    )
                    .await
                    .expect("Driver A full upload succeeds");

                let out_b = disp_b
                    .update_with_options(
                        UpdateKind::Full,
                        &frame_b,
                        UpdateOptions {
                            establish_baseline: true,
                            ..UpdateOptions::default()
                        },
                    )
                    .await
                    .expect("Driver B full upload succeeds");

                let (writes_before, refreshes_before) = {
                    let st = device.lock().unwrap();
                    (st.panel_write_count, st.refresh_count)
                };

                let diff = Diff::between(&frame_a, &frame_a_prime).unwrap();
                let err = disp_a
                    .update(UpdateKind::Partial, diff)
                    .await
                    .expect_err("Driver A stale partial must be rejected");

                let (writes_after, refreshes_after, last_reply) = {
                    let st = device.lock().unwrap();
                    (
                        st.panel_write_count,
                        st.refresh_count,
                        st.replies.last().cloned().unwrap_or_default(),
                    )
                };
                assert_eq!(
                    writes_after, writes_before,
                    "rejected partial must perform zero panel writes"
                );
                assert_eq!(
                    refreshes_after, refreshes_before,
                    "rejected partial must perform zero refreshes"
                );
                // Independent pinned wire literal: FF 76 01 (RESP_NACK, CMD_PARTIAL_WRITE_START, ETAG_MISMATCH).
                assert_eq!(
                    last_reply,
                    vec![0xFF, 0x76, 0x01],
                    "legacy 0x0076 stale partial must emit exact FF 76 01 ETAG_MISMATCH"
                );
                (out_a, out_b, err)
            },
            async {
                let mut da = pin!(drv_a.run());
                let mut db = pin!(drv_b.run());
                core::future::poll_fn(|cx| {
                    let _ = da.as_mut().poll(cx);
                    let _ = db.as_mut().poll(cx);
                    Poll::<()>::Pending
                })
                .await;
            },
        );

        let etag_a = out_a.committed_etag.expect("Driver A committed ETag");
        let etag_b = out_b.committed_etag.expect("Driver B committed ETag");
        assert_ne!(etag_a, 0);
        assert_ne!(etag_b, 0);
        assert_ne!(
            etag_a, etag_b,
            "independent default drivers must not deterministically collide on ETag"
        );
        assert_eq!(err_a_partial, UpdateError::StaleBaseline);
    }

    // --- Case 2: Configured-drive 0x0085 RECT path ---
    {
        let device = Arc::new(Mutex::new(SharedDeviceState::new(w, h, expected_bytes)));

        let (coord_a, dev_a, _) = make_mono_coord(w, h, false, configured_mono_modes());
        let (disp_a, drv_a) = Display::new(
            dev_a,
            CallerId::new("host-a-drive"),
            coord_a,
            FakeAuthenticator::always_succeed(None),
            SharedDeviceTransport::attach(Arc::clone(&device)),
            ManualClock::new(),
        );

        let (coord_b, dev_b, _) = make_mono_coord(w, h, false, configured_mono_modes());
        let (disp_b, drv_b) = Display::new(
            dev_b,
            CallerId::new("host-b-drive"),
            coord_b,
            FakeAuthenticator::always_succeed(None),
            SharedDeviceTransport::attach(Arc::clone(&device)),
            ManualClock::new(),
        );

        let (out_a, out_b, err_a_partial) = drive_until(
            async {
                let out_a = disp_a
                    .update_with_options(
                        UpdateKind::Full,
                        &frame_a,
                        UpdateOptions {
                            establish_baseline: true,
                            drive_mode: Some(0),
                            ..UpdateOptions::default()
                        },
                    )
                    .await
                    .expect("Driver A configured-drive full upload succeeds");

                let out_b = disp_b
                    .update_with_options(
                        UpdateKind::Full,
                        &frame_b,
                        UpdateOptions {
                            establish_baseline: true,
                            drive_mode: Some(0),
                            ..UpdateOptions::default()
                        },
                    )
                    .await
                    .expect("Driver B configured-drive full upload succeeds");

                let (writes_before, refreshes_before) = {
                    let st = device.lock().unwrap();
                    (st.panel_write_count, st.refresh_count)
                };

                let diff = Diff::between(&frame_a, &frame_a_prime).unwrap();
                let err = disp_a
                    .update_with_options(
                        UpdateKind::Partial,
                        diff,
                        UpdateOptions {
                            drive_mode: Some(1),
                            ..UpdateOptions::default()
                        },
                    )
                    .await
                    .expect_err("Driver A stale 0x0085 RECT must be rejected");

                let (writes_after, refreshes_after, last_reply) = {
                    let st = device.lock().unwrap();
                    (
                        st.panel_write_count,
                        st.refresh_count,
                        st.replies.last().cloned().unwrap_or_default(),
                    )
                };
                assert_eq!(
                    writes_after, writes_before,
                    "rejected 0x0085 RECT must perform zero panel writes"
                );
                assert_eq!(
                    refreshes_after, refreshes_before,
                    "rejected 0x0085 RECT must perform zero refreshes"
                );
                // Independent pinned wire literal: FF 85 09 01 (RESP_NACK, CMD_DRIVE_WRITE_START, ETAG_MISMATCH, mode=1).
                assert_eq!(
                    last_reply,
                    vec![0xFF, 0x85, 0x09, 0x01],
                    "configured-drive 0x0085 stale partial must emit exact FF 85 09 01"
                );
                (out_a, out_b, err)
            },
            async {
                let mut da = pin!(drv_a.run());
                let mut db = pin!(drv_b.run());
                core::future::poll_fn(|cx| {
                    let _ = da.as_mut().poll(cx);
                    let _ = db.as_mut().poll(cx);
                    Poll::<()>::Pending
                })
                .await;
            },
        );

        let etag_a = out_a.committed_etag.expect("Driver A committed ETag");
        let etag_b = out_b.committed_etag.expect("Driver B committed ETag");
        assert_ne!(etag_a, etag_b);
        assert_eq!(err_a_partial, UpdateError::StaleBaseline);
    }
}

/// `R01`: `OsRandomEtagSource` produces nonzero non-sequential ETags;
/// `seed_verified_baseline` never derives future ETags from the seeded ETag,
/// and `etag == 0` atomically invalidates any existing `ConfirmedBaseline`.
#[test]
fn r01_etag_sources_and_seed_verified_baseline_invariants() {
    let mut rng = OsRandomEtagSource;
    let samples: Vec<u32> = (0..16).map(|_| rng.next_etag().get()).collect();
    assert!(samples.iter().all(|&t| t != 0));
    assert!(
        samples.windows(2).any(|w| w[1] != w[0].wrapping_add(1)),
        "OS CSPRNG ETags must not be a sequential counter"
    );

    let (w, h) = (16u16, 8u16);
    let expected_bytes = u32::from(w / 8) * u32::from(h);
    let device = Arc::new(Mutex::new(SharedDeviceState::new(w, h, expected_bytes)));
    let (coord, dev, _) = make_mono_coord(w, h, false, Vec::new());

    let seq_etag = NonZeroU32::new(0x7777_8888).unwrap();
    let (_disp, mut drv): (
        Display,
        DisplayDriver<
            SharedDeviceTransport,
            ManualClock,
            FakeAuthenticator,
            MemoryStorage,
            SequenceEtagSource,
        >,
    ) = Display::new_with_etag_source(
        dev,
        CallerId::new("seed-test"),
        coord,
        FakeAuthenticator::always_succeed(None),
        SharedDeviceTransport::attach(device),
        ManualClock::new(),
        SequenceEtagSource::new([seq_etag]),
    );

    let frame = mono_frame(w, h, 0);
    drv.seed_verified_baseline(0xCAFE_BABE, frame.clone());
    assert_eq!(
        drv.confirmed_baseline().map(|b| b.etag().get()),
        Some(0xCAFE_BABE)
    );
    assert_eq!(
        drv.coordinator_mut()
            .partial_state(dev)
            .and_then(|p| p.displayed_etag()),
        Some(0xCAFE_BABE)
    );

    // Seeding 0 must atomically invalidate both ConfirmedBaseline and Coordinator PartialState.
    drv.seed_verified_baseline(0, frame);
    assert!(drv.confirmed_baseline().is_none());
    assert_eq!(
        drv.coordinator_mut()
            .partial_state(dev)
            .and_then(|p| p.displayed_etag()),
        None
    );
}

/// `§5.1`: `ConfirmedBaseline` is invalidated immediately once a destructive
/// `START` is transmitted; an interrupted/disconnected transfer leaves no stale
/// baseline behind so subsequent partial updates fail closed with `MissingBaseline`
/// and zero transmitted frames. On confirmed partial completion, `ConfirmedBaseline`
/// is atomically updated with the patched composite pixels and new nonzero ETag.
#[test]
fn confirmed_baseline_invalidated_on_start_and_updated_atomically_on_confirm() {
    let (w, h) = (16u16, 8u16);
    let expected_bytes = u32::from(w / 8) * u32::from(h);
    let device = Arc::new(Mutex::new(SharedDeviceState::new(w, h, expected_bytes)));
    let (coord, dev, _) = make_mono_coord(w, h, false, Vec::new());

    let e1 = NonZeroU32::new(0x1111_2222).unwrap();
    let e2 = NonZeroU32::new(0x3333_4444).unwrap();
    let e3 = NonZeroU32::new(0x5555_6666).unwrap();

    let (disp, drv) = Display::new_with_etag_source(
        dev,
        CallerId::new("baseline-lifecycle"),
        coord,
        FakeAuthenticator::always_succeed(None),
        SharedDeviceTransport::attach(Arc::clone(&device)),
        ManualClock::new(),
        SequenceEtagSource::new([e1, e2, e3]),
    );

    let frame_a = mono_frame(w, h, 0);
    let mut frame_b = frame_a.clone();
    frame_b.pixels[0] = 1;
    let mut frame_c = frame_b.clone();
    frame_c.pixels[8] = 1;

    drive_until(
        async {
            // 1. Establish baseline A with E1.
            let out1 = disp
                .update_with_options(
                    UpdateKind::Full,
                    &frame_a,
                    UpdateOptions {
                        establish_baseline: true,
                        ..UpdateOptions::default()
                    },
                )
                .await
                .expect("full A succeeds");
            assert_eq!(out1.committed_etag, Some(e1.get()));

            // 2. Confirmed partial A -> B atomically installs (E2, B).
            let out2 = disp
                .update(
                    UpdateKind::Partial,
                    Diff::between(&frame_a, &frame_b).unwrap(),
                )
                .await
                .expect("partial A->B succeeds");
            assert_eq!(out2.committed_etag, Some(e2.get()));

            // 3. Partial B -> C disconnects right after START is transmitted.
            device.lock().unwrap().disconnect_after_start = true;
            let err = disp
                .update(
                    UpdateKind::Partial,
                    Diff::between(&frame_b, &frame_c).unwrap(),
                )
                .await
                .expect_err("disconnect after START must fail");
            assert!(
                matches!(
                    err,
                    UpdateError::Transport(_) | UpdateError::UncertainOutcome(_)
                ),
                "unexpected error after disconnect: {err:?}"
            );

            // 4. Subsequent partial must fail closed with MissingBaseline and zero TX frames.
            let tx_before = device.lock().unwrap().sent_frames.len();
            let err2 = disp
                .update(
                    UpdateKind::Partial,
                    Diff::between(&frame_b, &frame_c).unwrap(),
                )
                .await
                .expect_err("stale baseline after interrupted START must be rejected");
            assert_eq!(err2, UpdateError::MissingBaseline);
            assert_eq!(
                device.lock().unwrap().sent_frames.len(),
                tx_before,
                "MissingBaseline must not transmit any wire frame"
            );
        },
        drv.run(),
    );
}

/// `R12`: Configured-drive `0x0085` uploads default to Direct (`DRIVE_WRITE_FLAG_PIPELINED == 0`)
/// unless peer compatibility is positively confirmed via `set_drive_pipe_confirmed(dev, true)`.
#[test]
fn r12_configured_drive_defaults_to_direct_unless_positively_confirmed() {
    let mut auth = FakeAuthenticator::always_succeed(None);
    let mut modes = configured_mono_modes();
    modes.push(DriveModeSummary {
        mode_index: 2,
        name: "mono_hold".into(),
        color_scheme: wire::ColorScheme::Mono as u8,
        passes: 1,
        requires_old_and_new_planes: false,
        supports_rectangle: false,
        rectangle_requires_full_frame: true,
        rectangle_alignment: 8,
        hold_code_mask: Some(0x02),
        held_k_code: None,
        single_pass_hold_code: Some(1),
        single_pass_held_k_code: None,
    });
    let (mut coord, dev, route) = make_mono_coord(16, 8, true, modes);
    let caller = CallerId::new("r12-test");
    let perms = CallerPermissions {
        allow_ble: true,
        allow_lan: true,
        allow_mutate: true,
        require_auth: false,
    };

    let make_spec = || {
        JobSpec::UploadImage(UploadImageSpec {
            frame_bytes: vec![0xAA; 16],
            width: 16,
            height: 8,
            want_partial: false,
            partial_rect: None,
            new_etag: None,
            refresh_mode: UploadRefreshMode::Full,
            prefer_compression: false,
            require_auth: false,
            security: DirectSecurity::Plaintext,
            drive_mode: Some(0),
        })
    };

    // 1. Default unconfirmed peer -> MUST emit Direct 0x0085 (PIPELINED bit clear).
    let _job1 = coord
        .submit_job(
            0,
            caller.clone(),
            perms,
            dev,
            RouteSelection::Automatic,
            make_spec(),
        )
        .expect("submit default drive upload");
    let eff1 = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let gen1 = eff1
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Connect { generation, .. } => Some(*generation),
            _ => None,
        })
        .expect("Connect effect");
    let handle1 = ConnectionHandle(10);
    let turn_conn1 = coord.step_turn(
        10,
        Some(CoordinatorEvent::Connected {
            device_id: dev,
            route_id: route,
            handle: handle1,
            generation: gen1,
        }),
        &mut auth,
    );
    let tx1: Vec<Vec<u8>> = turn_conn1
        .effects
        .into_vec()
        .into_iter()
        .filter_map(|e| match e {
            CoordinatorEffect::Transmit { frame, .. } => Some(frame),
            _ => None,
        })
        .collect();
    assert_eq!(tx1.len(), 1);
    assert_eq!(&tx1[0][..2], &[0x00, 0x85]);
    assert_eq!(
        tx1[0][4] & 0x02,
        0,
        "unconfirmed peer must default to Direct 0x0085 (PIPELINED=0)"
    );

    // Disconnect job 1 cleanly, then positively confirm DrivePipe support.
    let _ = coord.step_turn(
        20,
        Some(CoordinatorEvent::Disconnected {
            device_id: dev,
            handle: handle1,
            generation: gen1,
        }),
        &mut auth,
    );
    coord.set_drive_pipe_confirmed(dev, true);

    // 2. Positively confirmed peer -> emits pipelined 0x0085 (PIPELINED bit set).
    let _job2 = coord
        .submit_job(
            30,
            caller,
            perms,
            dev,
            RouteSelection::Automatic,
            make_spec(),
        )
        .expect("submit confirmed drive-pipe upload");
    let eff2 = coord.step_turn(30, None, &mut auth).effects.into_vec();
    let gen2 = eff2
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Connect { generation, .. } => Some(*generation),
            _ => None,
        })
        .expect("Connect effect 2");
    let handle2 = ConnectionHandle(11);
    let turn_conn2 = coord.step_turn(
        40,
        Some(CoordinatorEvent::Connected {
            device_id: dev,
            route_id: route,
            handle: handle2,
            generation: gen2,
        }),
        &mut auth,
    );
    let tx2: Vec<Vec<u8>> = turn_conn2
        .effects
        .into_vec()
        .into_iter()
        .filter_map(|e| match e {
            CoordinatorEffect::Transmit { frame, .. } => Some(frame),
            _ => None,
        })
        .collect();
    assert_eq!(tx2.len(), 1);
    assert_eq!(&tx2[0][..2], &[0x00, 0x85]);
    assert_ne!(
        tx2[0][4] & 0x02,
        0,
        "positively confirmed peer may emit pipelined 0x0085 (PIPELINED=1)"
    );
}

/// Sibling `DrivePipe` (`0x0085` + `PIPELINED`) NACK `FF 85 09 <mode>`
/// (`OD_ERR_DRIVE_ETAG_MISMATCH`) must classify as `FailureReason::StaleEtag`
/// (matching the Direct `0x0085` path), and `DrivePipe -> OD_ERR_DRIVE_UNSUPPORTED
/// -> FallbackToDirect` must preserve a pre-seeded `Full` `displayed_etag` (`E1`)
/// on the fallback Direct `0x0085` `START` (`DRIVE_WRITE_FLAG_ETAG` + `E1`).
#[test]
fn drive_pipe_etag_mismatch_classifies_stale_and_fallback_preserves_prior_etag() {
    let mut auth = FakeAuthenticator::always_succeed(None);
    let mut modes = configured_mono_modes();
    modes.push(DriveModeSummary {
        mode_index: 2,
        name: "mono_hold".into(),
        color_scheme: wire::ColorScheme::Mono as u8,
        passes: 1,
        requires_old_and_new_planes: false,
        supports_rectangle: false,
        rectangle_requires_full_frame: true,
        rectangle_alignment: 8,
        hold_code_mask: Some(0x02),
        held_k_code: None,
        single_pass_hold_code: Some(1),
        single_pass_held_k_code: None,
    });
    let (mut coord, dev, route) = make_mono_coord(16, 8, true, modes);
    let caller = CallerId::new("drive-pipe-arch-checks");
    let perms = CallerPermissions {
        allow_ble: true,
        allow_lan: true,
        allow_mutate: true,
        require_auth: false,
    };

    let make_spec = || {
        JobSpec::UploadImage(UploadImageSpec {
            frame_bytes: vec![0x55; 16],
            width: 16,
            height: 8,
            want_partial: true,
            partial_rect: Some(PartialRect {
                x: 0,
                y: 0,
                w: 16,
                h: 8,
            }),
            new_etag: Some(0x2222_3333),
            refresh_mode: UploadRefreshMode::Partial,
            prefer_compression: false,
            require_auth: false,
            security: DirectSecurity::Plaintext,
            drive_mode: Some(2),
        })
    };

    // --- Part A: DrivePipe -> OD_ERR_DRIVE_UNSUPPORTED -> FallbackToDirect preserves prior ETag ---
    let seeded_etag: u32 = 0xCAFE_1234;
    coord.seed_verified_etag(dev, seeded_etag);
    coord.set_drive_pipe_confirmed(dev, true);

    let _job_fb = coord
        .submit_job(
            0,
            caller.clone(),
            perms,
            dev,
            RouteSelection::Automatic,
            make_spec(),
        )
        .expect("submit drive-pipe fallback job");
    let eff0 = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let gen0 = eff0
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Connect { generation, .. } => Some(*generation),
            _ => None,
        })
        .expect("Connect effect");
    let handle0 = ConnectionHandle(20);
    let turn_conn = coord.step_turn(
        10,
        Some(CoordinatorEvent::Connected {
            device_id: dev,
            route_id: route,
            handle: handle0,
            generation: gen0,
        }),
        &mut auth,
    );
    let tx0: Vec<_> = turn_conn
        .effects
        .into_vec()
        .into_iter()
        .filter_map(|e| match e {
            CoordinatorEffect::Transmit {
                write_id, frame, ..
            } => Some((write_id, frame)),
            _ => None,
        })
        .collect();
    assert_eq!(tx0.len(), 1);
    assert_eq!(&tx0[0].1[..2], &[0x00, 0x85]);
    assert_ne!(tx0[0].1[4] & 0x02, 0, "initial START must be pipelined");
    assert_ne!(tx0[0].1[4] & 0x08, 0, "initial START must carry ETAG flag");
    assert_eq!(
        &tx0[0].1[7..11],
        &seeded_etag.to_be_bytes(),
        "initial START must carry seeded ETag"
    );
    // Coordinator invalidated partial_state when START transmitted.
    assert_eq!(
        coord.partial_state(dev).and_then(|p| p.displayed_etag()),
        None
    );

    let _ = coord.step_turn(
        15,
        Some(CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle: handle0,
            generation: gen0,
            write_id: tx0[0].0,
        }),
        &mut auth,
    );

    // Peer replies side-effect-free FF 85 05 00 (OD_ERR_DRIVE_UNSUPPORTED).
    let turn_fb = coord.step_turn(
        20,
        Some(CoordinatorEvent::Notification {
            device_id: dev,
            handle: handle0,
            generation: gen0,
            frame: vec![0xFF, 0x85, 0x05, 0x02],
        }),
        &mut auth,
    );
    let fb_txs: Vec<Vec<u8>> = turn_fb
        .effects
        .into_vec()
        .into_iter()
        .filter_map(|e| match e {
            CoordinatorEffect::Transmit { frame, .. } => Some(frame),
            _ => None,
        })
        .collect();
    assert_eq!(fb_txs.len(), 1, "fallback must emit Direct 0x0085 START");
    assert_eq!(&fb_txs[0][..2], &[0x00, 0x85]);
    assert_eq!(fb_txs[0][4] & 0x02, 0, "fallback START must be Direct");
    assert_ne!(
        fb_txs[0][4] & 0x08,
        0,
        "fallback Direct 0x0085 START must preserve DRIVE_WRITE_FLAG_ETAG"
    );
    assert_eq!(
        &fb_txs[0][7..11],
        &seeded_etag.to_be_bytes(),
        "fallback Direct 0x0085 START must preserve prior displayed ETag"
    );

    let _ = coord.step_turn(
        25,
        Some(CoordinatorEvent::Disconnected {
            device_id: dev,
            handle: handle0,
            generation: gen0,
        }),
        &mut auth,
    );

    // --- Part B: DrivePipe FF 85 09 00 (OD_ERR_DRIVE_ETAG_MISMATCH) -> FailureReason::StaleEtag ---
    coord.seed_verified_etag(dev, seeded_etag);
    coord.set_drive_pipe_confirmed(dev, true);
    let job_stale = coord
        .submit_job(
            30,
            caller.clone(),
            perms,
            dev,
            RouteSelection::Automatic,
            make_spec(),
        )
        .expect("submit drive-pipe stale job");
    let eff1 = coord.step_turn(30, None, &mut auth).effects.into_vec();
    let gen1 = eff1
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Connect { generation, .. } => Some(*generation),
            _ => None,
        })
        .expect("Connect effect 1");
    let handle1 = ConnectionHandle(21);
    let turn_conn1 = coord.step_turn(
        40,
        Some(CoordinatorEvent::Connected {
            device_id: dev,
            route_id: route,
            handle: handle1,
            generation: gen1,
        }),
        &mut auth,
    );
    let tx1_id = turn_conn1
        .effects
        .into_vec()
        .into_iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(write_id),
            _ => None,
        })
        .expect("DrivePipe START write");
    let _ = coord.step_turn(
        45,
        Some(CoordinatorEvent::WriteCompleted {
            device_id: dev,
            handle: handle1,
            generation: gen1,
            write_id: tx1_id,
        }),
        &mut auth,
    );
    let _ = coord.step_turn(
        50,
        Some(CoordinatorEvent::Notification {
            device_id: dev,
            handle: handle1,
            generation: gen1,
            frame: vec![0xFF, 0x85, 0x09, 0x02],
        }),
        &mut auth,
    );
    let _ = coord.step_turn(
        55,
        Some(CoordinatorEvent::Disconnected {
            device_id: dev,
            handle: handle1,
            generation: gen1,
        }),
        &mut auth,
    );
    match coord.lookup_result(60, &caller, job_stale) {
        ResultLookup::Completed(TerminalOutcome::Failed { reason, .. }) => {
            assert_eq!(
                reason,
                FailureReason::StaleEtag,
                "DrivePipe FF 85 09 00 must classify as FailureReason::StaleEtag"
            );
        }
        other => panic!("expected Failed(StaleEtag), got {other:?}"),
    }
}
