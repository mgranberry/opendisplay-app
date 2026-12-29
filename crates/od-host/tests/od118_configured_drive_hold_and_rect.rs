//! OD-118 end-to-end host integration tests:
//! 1. Disjoint widgets (`Regions`) + consecutive sparse diagonal (`Diff`) over a full-frame
//!    single-pass hold mode (`0x0085` `ETAG`, no `RECT`), decoding transmitted payload bytes
//!    and proving `DisplayDriver`'s baseline retains real composite pixels (never hold codes).
//! 2. Windowed `AREA` (`0x0085` `ETAG | RECT`) over a pipe-capable transport, proving pipelined
//!    `0x0085` `RECT` is rejected and routed to Direct `0x0085` + `0x0071` + `0x0072` with
//!    exact aligned `[x, y, w, h]` LE bytes.
//! 3. Uncertain mid-commit disconnect conservatively invalidating `baseline_frame` so the next
//!    partial refuses with `MissingBaseline` without sending bad hold pixels or an unsolicited
//!    full refresh.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::{FakeAuthenticator, MemoryStorage};
use od_host::coordinator::types::{
    CallerId, ConnectionHandle, CoordinatorConfig, DriveModeSummary, RouteCapabilities, RouteKind,
};
use od_host::coordinator::{Coordinator, CoordinatorEffect, CoordinatorEvent};
use od_host::update::{
    AsyncClock, AsyncTransport, Diff, Display, DisplayDriver, IndexedFrame, PartialRect, Region,
    Regions, UpdateError, UpdateOptions,
};
use od_imaging::{ColorScheme, FrameLayout};
use od_proto::direct_receiver::{
    DirectReceiveEvent, DirectReceiver, DirectReceiverConfig, NoInflater as DirectNoInflater,
};
use od_proto::drive_modes::PartialWireLayout;
use od_proto::generated::wire_constants as wire;
use od_proto::pipe_receiver::{
    PipeReceiveEvent, PipeReceivePhase, PipeReceiver, PipeReceiverConfig,
};
use od_proto::upload_policy::{CompressionPolicy, UpdateKind};

struct TransportState {
    next_handle: u64,
    disconnect_after_end: bool,
    tx_frames: Vec<Vec<u8>>,
    delivered_bytes: Vec<u8>,
    panel_width: u16,
    panel_height: u16,
    expected_bytes: u32,
    drive_modes: Vec<DriveModeSummary>,
    direct_rx: DirectReceiver,
    pipe_rx: PipeReceiver,
    pipe_reorder: Vec<u8>,
    pending_events: VecDeque<CoordinatorEvent>,
    event_waker: Option<Waker>,
}

#[derive(Clone)]
struct ScriptedDriveTransport {
    state: Arc<Mutex<TransportState>>,
}

impl ScriptedDriveTransport {
    fn new(
        width: u16,
        height: u16,
        expected_bytes: u32,
        drive_modes: Vec<DriveModeSummary>,
    ) -> Self {
        let direct_rx = DirectReceiver::new(DirectReceiverConfig {
            panel_width: width,
            panel_height: height,
            expected_frame_bytes: expected_bytes,
            supports_compression: false,
            supports_partial: true,
            is_1bpp: false,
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
            supports_partial: true,
            is_1bpp: false,
            initial_etag: None,
        })
        .unwrap();
        Self {
            state: Arc::new(Mutex::new(TransportState {
                next_handle: 100,
                disconnect_after_end: false,
                tx_frames: Vec::new(),
                delivered_bytes: Vec::new(),
                panel_width: width,
                panel_height: height,
                expected_bytes,
                drive_modes,
                direct_rx,
                pipe_rx,
                pipe_reorder: vec![0u8; 8 * 244],
                pending_events: VecDeque::new(),
                event_waker: None,
            })),
        }
    }

    fn take_tx_frames(&self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.state.lock().unwrap().tx_frames)
    }

    fn take_delivered_bytes(&self) -> Vec<u8> {
        std::mem::take(&mut self.state.lock().unwrap().delivered_bytes)
    }
}

impl AsyncTransport for ScriptedDriveTransport {
    async fn dispatch(&mut self, effects: Vec<CoordinatorEffect>, _now_ms: u64) {
        let mut st = self.state.lock().unwrap();
        for effect in effects {
            match effect {
                CoordinatorEffect::Connect {
                    device_id,
                    route_id,
                    generation,
                    ..
                } => {
                    let handle = ConnectionHandle(st.next_handle);
                    st.next_handle += 1;
                    st.pending_events.push_back(CoordinatorEvent::Connected {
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
                } => {
                    st.tx_frames.push(frame.clone());
                    st.pending_events
                        .push_back(CoordinatorEvent::WriteCompleted {
                            device_id,
                            handle,
                            generation,
                            write_id,
                        });
                    let op = u32::from(u16::from_be_bytes([frame[0], frame[1]]));
                    let mut inf = DirectNoInflater;
                    let mut reply = [0u8; 64];
                    let is_pipe_drive_start = op == wire::CMD_DRIVE_WRITE_START
                        && frame.len() >= 5
                        && (frame[4] & wire::DRIVE_WRITE_FLAG_PIPELINED as u8) != 0;
                    let is_pipe_frame = is_pipe_drive_start
                        || matches!(
                            op,
                            wire::CMD_PIPE_WRITE_START
                                | wire::CMD_PIPE_WRITE_DATA
                                | wire::CMD_PIPE_WRITE_END
                        )
                        || (op == wire::CMD_DIRECT_WRITE_END
                            && st.pipe_rx.phase() != PipeReceivePhase::Idle);

                    if is_pipe_drive_start {
                        let od_proto::command::Command::DriveWriteStart { config: cfg, .. } =
                            od_proto::command::CommandDecoder::decode(&frame).unwrap()
                        else {
                            panic!("expected DriveWriteStart");
                        };
                        let expected = st.expected_bytes;
                        let res = st
                            .pipe_rx
                            .begin_drive_pipelined(cfg, 1, expected, 23, &mut inf, &mut reply)
                            .unwrap();
                        if res.reply_len > 0 {
                            st.pending_events.push_back(CoordinatorEvent::Notification {
                                device_id,
                                handle,
                                generation,
                                frame: reply[..res.reply_len].to_vec(),
                            });
                        }
                    } else if is_pipe_frame {
                        let mut delivered = Vec::new();
                        let mut reorder = std::mem::take(&mut st.pipe_reorder);
                        let res = st
                            .pipe_rx
                            .handle_frame(&frame, &mut inf, &mut reorder, &mut reply, |_, chunk| {
                                delivered.extend_from_slice(chunk);
                                Ok::<(), ()>(())
                            })
                            .unwrap();
                        st.pipe_reorder = reorder;
                        st.delivered_bytes.extend_from_slice(&delivered);
                        if res.reply_len > 0 {
                            st.pending_events.push_back(CoordinatorEvent::Notification {
                                device_id,
                                handle,
                                generation,
                                frame: reply[..res.reply_len].to_vec(),
                            });
                        }
                        if matches!(res.event, PipeReceiveEvent::RefreshRequested { .. }) {
                            if st.disconnect_after_end {
                                st.pending_events.push_back(CoordinatorEvent::Disconnected {
                                    device_id,
                                    handle,
                                    generation,
                                });
                                st.pipe_rx.reset();
                            } else {
                                let fin = st.pipe_rx.complete_refresh(true, &mut reply).unwrap();
                                let committed = st.pipe_rx.committed_etag();
                                st.pipe_rx.reset();
                                st.direct_rx = DirectReceiver::new(DirectReceiverConfig {
                                    panel_width: st.panel_width,
                                    panel_height: st.panel_height,
                                    expected_frame_bytes: st.expected_bytes,
                                    supports_compression: false,
                                    supports_partial: true,
                                    is_1bpp: false,
                                    initial_etag: committed,
                                })
                                .unwrap();
                                st.pending_events.push_back(CoordinatorEvent::Notification {
                                    device_id,
                                    handle,
                                    generation,
                                    frame: reply[..fin.reply_len].to_vec(),
                                });
                            }
                        }
                    } else if op == wire::CMD_DRIVE_WRITE_START {
                        let od_proto::command::Command::DriveWriteStart { config: cfg, .. } =
                            od_proto::command::CommandDecoder::decode(&frame).unwrap()
                        else {
                            panic!("expected DriveWriteStart");
                        };
                        let expected = match cfg.rect {
                            Some(r) => {
                                let mode = st
                                    .drive_modes
                                    .iter()
                                    .find(|m| m.mode_index == cfg.mode)
                                    .expect("configured drive mode present");
                                PartialWireLayout::from_wire_scheme(
                                    mode.color_scheme,
                                    mode.requires_old_and_new_planes,
                                )
                                .expect("valid wire layout")
                                .expected_bytes(r)
                                .expect("expected partial bytes")
                            }
                            None => st.expected_bytes,
                        };
                        let res = st
                            .direct_rx
                            .begin_drive_write(cfg, 1, expected, 23, &mut inf, &mut reply)
                            .unwrap();
                        if res.reply_len > 0 {
                            st.pending_events.push_back(CoordinatorEvent::Notification {
                                device_id,
                                handle,
                                generation,
                                frame: reply[..res.reply_len].to_vec(),
                            });
                        }
                    } else {
                        let mut delivered = Vec::new();
                        let res = st
                            .direct_rx
                            .handle_frame(&frame, &mut inf, &mut reply, |_, chunk| {
                                delivered.extend_from_slice(chunk);
                                Ok::<(), ()>(())
                            })
                            .unwrap();
                        st.delivered_bytes.extend_from_slice(&delivered);
                        if res.reply_len > 0 {
                            st.pending_events.push_back(CoordinatorEvent::Notification {
                                device_id,
                                handle,
                                generation,
                                frame: reply[..res.reply_len].to_vec(),
                            });
                        }
                        if matches!(res.event, DirectReceiveEvent::RefreshRequested { .. }) {
                            if st.disconnect_after_end {
                                st.pending_events.push_back(CoordinatorEvent::Disconnected {
                                    device_id,
                                    handle,
                                    generation,
                                });
                                st.direct_rx.reset();
                            } else {
                                let fin = st.direct_rx.complete_refresh(true, &mut reply).unwrap();
                                let committed = st.direct_rx.committed_etag();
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
                                    supports_partial: true,
                                    is_1bpp: false,
                                    initial_etag: committed,
                                })
                                .unwrap();
                                st.pending_events.push_back(CoordinatorEvent::Notification {
                                    device_id,
                                    handle,
                                    generation,
                                    frame: reply[..fin.reply_len].to_vec(),
                                });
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

#[derive(Clone)]
struct ManualClock {
    now_ms: Arc<Mutex<u64>>,
}

impl ManualClock {
    fn new() -> Self {
        Self {
            now_ms: Arc::new(Mutex::new(1_000)),
        }
    }
}

impl AsyncClock for ManualClock {
    fn now_ms(&self) -> u64 {
        *self.now_ms.lock().unwrap()
    }

    async fn sleep_until(&mut self, deadline_ms: u64) {
        let mut now = self.now_ms.lock().unwrap();
        if *now < deadline_ms {
            *now = deadline_ms;
        }
    }
}

fn drive_until_ready<F, D>(fut: F, driver: D) -> F::Output
where
    F: Future,
    D: Future<Output = ()>,
{
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut fut = pin!(fut);
    let mut driver = pin!(driver);
    for _ in 0..5_000 {
        let _ = driver.as_mut().poll(&mut cx);
        if let Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
            return out;
        }
    }
    panic!("future did not complete within 5000 polls");
}

fn decode_2bpp_msb(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() * 4);
    for &b in bytes {
        out.push((b >> 6) & 0x03);
        out.push((b >> 4) & 0x03);
        out.push((b >> 2) & 0x03);
        out.push(b & 0x03);
    }
    out
}

type TestDriver =
    DisplayDriver<ScriptedDriveTransport, ManualClock, FakeAuthenticator, MemoryStorage>;

fn setup_display(
    width: u16,
    height: u16,
    drive_modes: Vec<DriveModeSummary>,
) -> (Display, TestDriver, ScriptedDriveTransport) {
    let expected_bytes = drive_modes
        .first()
        .and_then(|m| {
            PartialWireLayout::from_wire_scheme(m.color_scheme, m.requires_old_and_new_planes)
        })
        .and_then(|layout| {
            layout.expected_bytes(PartialRect {
                x: 0,
                y: 0,
                w: width,
                h: height,
            })
        })
        .unwrap_or_else(|| (u32::from(width) * u32::from(height)) / 4);
    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let device_id = coord
        .ingest_discovery_at(
            1_000,
            DiscoveryObservation {
                route_kind: RouteKind::Lan {
                    host: "127.0.0.1".into(),
                    port: 2446,
                },
                route_caps: RouteCapabilities {
                    max_payload: 244,
                    supports_encryption: false,
                    ..RouteCapabilities::default()
                },
                display_name: Some("OD118-Tag".into()),
                hardware_key: Some(HardwareKey::Serial("OD118-01".into())),
                target_hint: None,
                panel_hint: Some((width, height)),
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    let mut snap = coord
        .snapshot()
        .devices
        .into_iter()
        .find(|d| d.device_id == device_id)
        .unwrap();
    snap.panel = Some((width, height));
    snap.drive_modes = drive_modes.clone();
    coord.seed_cached_snapshot(device_id, &snap);
    coord.set_transfer_capabilities(
        device_id,
        od_proto::direct::TransferCapabilities {
            supports_pipe: true,
            supports_compression: false,
            supports_partial: true,
            is_1bpp: false,
        },
    );
    let transport = ScriptedDriveTransport::new(width, height, expected_bytes, drive_modes);
    let clock = ManualClock::new();
    let (display, driver) = Display::new(
        device_id,
        CallerId::new("od118-test"),
        coord,
        FakeAuthenticator::always_succeed(None),
        transport.clone(),
        clock,
    );
    (display, driver, transport)
}

fn make_bwry_frame(width: u16, height: u16, pixels: Vec<u8>) -> IndexedFrame {
    IndexedFrame {
        width,
        height,
        scheme: ColorScheme::Bwry2Bpp,
        layout: FrameLayout::default(),
        pixels,
    }
}

#[test]
fn disjoint_widgets_and_consecutive_sparse_diagonal_hold_mode_keeps_real_baseline() {
    let (w, h) = (16u16, 8u16);
    let modes = vec![
        DriveModeSummary {
            mode_index: 0,
            name: "bwry_full".into(),
            color_scheme: wire::ColorScheme::Bwry as u8,
            passes: 1,
            requires_old_and_new_planes: false,
            supports_rectangle: false,
            rectangle_requires_full_frame: true,
            rectangle_alignment: 8,
            ..Default::default()
        },
        DriveModeSummary {
            mode_index: 1,
            name: "bwry_hold".into(),
            color_scheme: wire::ColorScheme::Bwry as u8,
            passes: 1,
            requires_old_and_new_planes: false,
            supports_rectangle: false,
            rectangle_requires_full_frame: true,
            rectangle_alignment: 8,
            hold_code_mask: Some(0x08), // bit 3 -> hold_code 3
            held_k_code: Some(0x02),    // held black -> code 2
            single_pass_hold_code: Some(3),
            single_pass_held_k_code: Some(2),
        },
    ];
    let (display, driver, transport) = setup_display(w, h, modes);

    // Base frame: top 4 rows black (0), bottom 4 rows white (1)
    let mut base_px = vec![1u8; usize::from(w) * usize::from(h)];
    for y in 0..4usize {
        for x in 0..usize::from(w) {
            base_px[y * usize::from(w) + x] = 0;
        }
    }
    let base_frame = make_bwry_frame(w, h, base_px.clone());

    // Update 1: disjoint widgets via Regions
    let mut after1_px = base_px.clone();
    // Widget A: (0..8, 0..2) -> red (2)
    for y in 0..2usize {
        for x in 0..8usize {
            after1_px[y * usize::from(w) + x] = 2;
        }
    }
    // Widget B: (8..16, 6..8) -> yellow (3)
    for y in 6..8usize {
        for x in 8..16usize {
            after1_px[y * usize::from(w) + x] = 3;
        }
    }
    let after1_frame = make_bwry_frame(w, h, after1_px.clone());

    // Update 2: sparse diagonal via Diff against real composite `after1_frame`
    let mut after2_px = after1_px.clone();
    for d in 0..8usize {
        after2_px[d * usize::from(w) + d] = 1; // white diagonal
    }
    let after2_frame = make_bwry_frame(w, h, after2_px.clone());

    drive_until_ready(
        async {
            // Step 0: Establish baseline with full refresh
            let full_opts = UpdateOptions {
                establish_baseline: true,
                compression: CompressionPolicy::ForceUncompressed,
                drive_mode: Some(0),
                ..UpdateOptions::default()
            };
            let out0 = display
                .update_with_options(UpdateKind::Full, &base_frame, full_opts)
                .await
                .expect("full baseline");
            assert!(out0.committed_etag.is_some());
            transport.take_tx_frames();
            transport.take_delivered_bytes();

            // Step 1: Disjoint widgets over full-frame hold mode (mode 1)
            let hold_opts = UpdateOptions {
                compression: CompressionPolicy::ForceUncompressed,
                drive_mode: Some(1),
                ..UpdateOptions::default()
            };
            let w1 = PartialRect {
                x: 0,
                y: 0,
                w: 8,
                h: 2,
            };
            let w2 = PartialRect {
                x: 8,
                y: 6,
                w: 8,
                h: 2,
            };
            let regions = Regions::new(&[w1, w2], &after1_frame).expect("regions");
            let out1 = display
                .update_with_options(UpdateKind::Partial, regions, hold_opts.clone())
                .await
                .expect("disjoint widgets hold update");
            assert!(out1.committed_etag.is_some());

            let frames1 = transport.take_tx_frames();
            let start1 = frames1
                .iter()
                .find(|f| u16::from_be_bytes([f[0], f[1]]) == wire::CMD_DRIVE_WRITE_START as u16)
                .expect("0x0085 START");
            assert_eq!(start1[2], 1, "mode_index must be 1");
            assert_ne!(start1[4] & wire::DRIVE_WRITE_FLAG_ETAG as u8, 0);
            assert_eq!(
                start1[4] & wire::DRIVE_WRITE_FLAG_RECT as u8,
                0,
                "full-frame hold mode must NOT set DRIVE_WRITE_FLAG_RECT"
            );

            let decoded1 = decode_2bpp_msb(&transport.take_delivered_bytes());
            assert_eq!(decoded1.len(), usize::from(w) * usize::from(h));
            for i in 0..decoded1.len() {
                let expected = if base_px[i] != after1_px[i] {
                    after1_px[i]
                } else if base_px[i] == 0 {
                    2 // held_k_code
                } else {
                    3 // hold_code
                };
                assert_eq!(decoded1[i], expected, "step1 pixel {i}");
            }

            // Step 2: Consecutive sparse diagonal Diff against `after1_frame`
            // Proves DisplayDriver's baseline retained real composite pixels, NOT hold codes!
            let diff = Diff::between(&after1_frame, &after2_frame).expect("diff");
            let out2 = display
                .update_with_options(UpdateKind::Partial, diff, hold_opts)
                .await
                .expect("consecutive sparse diagonal hold update");
            assert!(out2.committed_etag.is_some());

            let decoded2 = decode_2bpp_msb(&transport.take_delivered_bytes());
            assert_eq!(decoded2.len(), usize::from(w) * usize::from(h));
            for i in 0..decoded2.len() {
                let expected = if after1_px[i] != after2_px[i] {
                    after2_px[i]
                } else if after1_px[i] == 0 {
                    2 // held_k_code
                } else {
                    3 // hold_code
                };
                assert_eq!(decoded2[i], expected, "step2 pixel {i}");
            }
        },
        driver.run(),
    );
}

#[test]
fn windowed_area_rejects_pipelined_rect_and_streams_direct_0x0085() {
    let (w, h) = (16u16, 8u16);
    let modes = vec![
        DriveModeSummary {
            mode_index: 0,
            name: "bwry_full".into(),
            color_scheme: wire::ColorScheme::Bwry as u8,
            passes: 1,
            ..Default::default()
        },
        DriveModeSummary {
            mode_index: 2,
            name: "bwry_area".into(),
            color_scheme: wire::ColorScheme::Bwry as u8,
            passes: 1,
            requires_old_and_new_planes: false,
            supports_rectangle: true,
            rectangle_requires_full_frame: false,
            rectangle_alignment: 8,
            ..Default::default()
        },
    ];
    let (display, driver, transport) = setup_display(w, h, modes);
    let base = make_bwry_frame(w, h, vec![1u8; 128]);
    let mut after_px = vec![1u8; 128];
    for y in 2..6usize {
        for x in 8..16usize {
            after_px[y * 16 + x] = 2; // red sub-rect
        }
    }
    let after = make_bwry_frame(w, h, after_px);

    drive_until_ready(
        async {
            let full_opts = UpdateOptions {
                establish_baseline: true,
                compression: CompressionPolicy::ForceUncompressed,
                drive_mode: Some(0),
                ..UpdateOptions::default()
            };
            display
                .update_with_options(UpdateKind::Full, &base, full_opts)
                .await
                .expect("full");
            transport.take_tx_frames();
            transport.take_delivered_bytes();

            let rect = PartialRect {
                x: 8,
                y: 2,
                w: 8,
                h: 4,
            };
            let area_opts = UpdateOptions {
                compression: CompressionPolicy::ForceUncompressed,
                drive_mode: Some(2),
                ..UpdateOptions::default()
            };
            display
                .update_with_options(
                    UpdateKind::Partial,
                    Region::new(rect, &after).unwrap(),
                    area_opts,
                )
                .await
                .expect("area rect");

            let frames = transport.take_tx_frames();
            let start = frames
                .iter()
                .find(|f| u16::from_be_bytes([f[0], f[1]]) == wire::CMD_DRIVE_WRITE_START as u16)
                .expect("0x0085 START");
            assert_eq!(start[2], 2);
            assert_ne!(start[4] & wire::DRIVE_WRITE_FLAG_ETAG as u8, 0);
            assert_ne!(start[4] & wire::DRIVE_WRITE_FLAG_RECT as u8, 0);
            assert_eq!(
                start[4] & wire::DRIVE_WRITE_FLAG_PIPELINED as u8,
                0,
                "pipelined 0x0085 RECT must be rejected and routed to Direct"
            );
            // Wire layout: [op(2), mode(1), refresh(1), flags(1), reserved(2), old_etag(4), x(2), y(2), w(2), h(2)]
            assert_eq!(&start[11..13], &8u16.to_le_bytes());
            assert_eq!(&start[13..15], &2u16.to_le_bytes());
            assert_eq!(&start[15..17], &8u16.to_le_bytes());
            assert_eq!(&start[17..19], &4u16.to_le_bytes());
            assert!(
                frames
                    .iter()
                    .any(|f| u16::from_be_bytes([f[0], f[1]]) == wire::CMD_DIRECT_WRITE_DATA as u16),
                "must use Direct 0x0071 DATA"
            );
            assert!(
                frames
                    .iter()
                    .any(|f| u16::from_be_bytes([f[0], f[1]]) == wire::CMD_DIRECT_WRITE_END as u16),
                "must use Direct 0x0072 END"
            );

            // Single-plane new-only 8x4 @ 2bpp = 8 bytes, all red (0b10_10_10_10 = 0xAA)
            let delivered = transport.take_delivered_bytes();
            assert_eq!(delivered, vec![0xAA; 8]);
        },
        driver.run(),
    );
}

#[test]
fn uncertain_disconnect_invalidates_baseline_conservatively() {
    let (w, h) = (16u16, 8u16);
    let modes = vec![
        DriveModeSummary {
            mode_index: 0,
            name: "bwry_full".into(),
            color_scheme: wire::ColorScheme::Bwry as u8,
            passes: 1,
            ..Default::default()
        },
        DriveModeSummary {
            mode_index: 1,
            name: "bwry_hold".into(),
            color_scheme: wire::ColorScheme::Bwry as u8,
            passes: 1,
            rectangle_requires_full_frame: true,
            rectangle_alignment: 8,
            hold_code_mask: Some(0x08),
            single_pass_hold_code: Some(3),
            ..Default::default()
        },
    ];
    let (display, driver, transport) = setup_display(w, h, modes);
    let base = make_bwry_frame(w, h, vec![1u8; 128]);
    let after = make_bwry_frame(w, h, vec![2u8; 128]);

    drive_until_ready(
        async {
            let full_opts = UpdateOptions {
                establish_baseline: true,
                compression: CompressionPolicy::ForceUncompressed,
                drive_mode: Some(0),
                ..UpdateOptions::default()
            };
            display
                .update_with_options(UpdateKind::Full, &base, full_opts)
                .await
                .expect("full");

            // Inject disconnect right after END -> UncertainOutcome
            transport.state.lock().unwrap().disconnect_after_end = true;
            let hold_opts = UpdateOptions {
                compression: CompressionPolicy::ForceUncompressed,
                drive_mode: Some(1),
                ..UpdateOptions::default()
            };
            let rect = PartialRect {
                x: 0,
                y: 0,
                w: 8,
                h: 4,
            };
            let err1 = display
                .update_with_options(
                    UpdateKind::Partial,
                    Region::new(rect, &after).unwrap(),
                    hold_opts.clone(),
                )
                .await
                .expect_err("must fail with uncertain outcome");
            assert!(matches!(err1, UpdateError::UncertainOutcome(_)));
            transport.take_tx_frames();

            // Next partial must refuse cleanly without sending any frame or unsolicited full refresh
            let err2 = display
                .update_with_options(
                    UpdateKind::Partial,
                    Region::new(rect, &after).unwrap(),
                    hold_opts,
                )
                .await
                .expect_err("must refuse after uncertain baseline invalidation");
            assert!(matches!(err2, UpdateError::MissingBaseline));
            assert!(
                transport.take_tx_frames().is_empty(),
                "must not transmit any frame on MissingBaseline"
            );
        },
        driver.run(),
    );
}

fn make_gray16_frame(width: u16, height: u16, pixels: Vec<u8>) -> IndexedFrame {
    IndexedFrame {
        width,
        height,
        scheme: ColorScheme::Gray16Bpp4,
        layout: FrameLayout::default(),
        pixels,
    }
}

#[test]
fn gray16_4bpp_rect_streams_exact_16_byte_wire_payload() {
    let (w, h) = (16u16, 8u16);
    let modes = vec![
        DriveModeSummary {
            mode_index: 0,
            name: "gray16_full".into(),
            color_scheme: wire::ColorScheme::Gray16 as u8,
            passes: 1,
            ..Default::default()
        },
        DriveModeSummary {
            mode_index: 2,
            name: "gray16_rect".into(),
            color_scheme: wire::ColorScheme::Gray16 as u8,
            passes: 1,
            requires_old_and_new_planes: false,
            supports_rectangle: true,
            rectangle_requires_full_frame: false,
            rectangle_alignment: 8,
            ..Default::default()
        },
    ];
    let (display, driver, transport) = setup_display(w, h, modes);
    let base = make_gray16_frame(w, h, vec![15u8; usize::from(w) * usize::from(h)]);
    let mut after_px = vec![15u8; usize::from(w) * usize::from(h)];
    for y in 2..6usize {
        for x in 8..16usize {
            after_px[y * usize::from(w) + x] = 0x0A; // Gray16 code 10
        }
    }
    let after = make_gray16_frame(w, h, after_px);

    drive_until_ready(
        async {
            let full_opts = UpdateOptions {
                establish_baseline: true,
                compression: CompressionPolicy::ForceUncompressed,
                drive_mode: Some(0),
                ..UpdateOptions::default()
            };
            display
                .update_with_options(UpdateKind::Full, &base, full_opts)
                .await
                .expect("gray16 full");
            transport.take_tx_frames();
            transport.take_delivered_bytes();

            let rect = PartialRect {
                x: 8,
                y: 2,
                w: 8,
                h: 4,
            };
            let rect_opts = UpdateOptions {
                compression: CompressionPolicy::ForceUncompressed,
                drive_mode: Some(2),
                ..UpdateOptions::default()
            };
            let outcome = display
                .update_with_options(
                    UpdateKind::Partial,
                    Region::new(rect, &after).unwrap(),
                    rect_opts,
                )
                .await
                .expect("gray16 4bpp 8x4 RECT must succeed with 16-byte payload");
            assert!(outcome.committed_etag.is_some());

            // 8x4 @ 4bpp single-plane = 16 bytes, each byte packing two 0xA nibbles (0xAA).
            let delivered = transport.take_delivered_bytes();
            assert_eq!(delivered, vec![0xAA; 16]);
        },
        driver.run(),
    );
}

#[test]
fn scheme_mismatch_rejected_before_transmit() {
    let (w, h) = (16u16, 8u16);
    let modes = vec![
        DriveModeSummary {
            mode_index: 0,
            name: "gray16_full".into(),
            color_scheme: wire::ColorScheme::Gray16 as u8,
            passes: 1,
            ..Default::default()
        },
        DriveModeSummary {
            mode_index: 2,
            name: "gray16_rect".into(),
            color_scheme: wire::ColorScheme::Gray16 as u8,
            passes: 1,
            requires_old_and_new_planes: false,
            supports_rectangle: true,
            rectangle_requires_full_frame: false,
            rectangle_alignment: 8,
            ..Default::default()
        },
    ];
    let (display, driver, transport) = setup_display(w, h, modes);
    let gray_base = make_gray16_frame(w, h, vec![15u8; usize::from(w) * usize::from(h)]);
    let bwry_wrong = make_bwry_frame(w, h, vec![2u8; usize::from(w) * usize::from(h)]);

    drive_until_ready(
        async {
            // 1. BWRY frame submitted to Gray16 Full mode -> rejected before any TX.
            let full_opts = UpdateOptions {
                establish_baseline: true,
                compression: CompressionPolicy::ForceUncompressed,
                drive_mode: Some(0),
                ..UpdateOptions::default()
            };
            let err_full = display
                .update_with_options(UpdateKind::Full, &bwry_wrong, full_opts.clone())
                .await
                .expect_err("BWRY frame on Gray16 full mode must fail closed");
            assert!(matches!(err_full, UpdateError::InvalidSource(_)));
            assert!(
                transport.take_tx_frames().is_empty(),
                "must not transmit on full scheme mismatch"
            );

            // Establish valid Gray16 baseline.
            display
                .update_with_options(UpdateKind::Full, &gray_base, full_opts)
                .await
                .expect("gray16 full baseline");
            transport.take_tx_frames();
            transport.take_delivered_bytes();

            // 2. BWRY frame submitted to Gray16 RECT mode -> rejected before any TX.
            let rect = PartialRect {
                x: 8,
                y: 2,
                w: 8,
                h: 4,
            };
            let rect_opts = UpdateOptions {
                compression: CompressionPolicy::ForceUncompressed,
                drive_mode: Some(2),
                ..UpdateOptions::default()
            };
            let err_rect = display
                .update_with_options(
                    UpdateKind::Partial,
                    Region::new(rect, &bwry_wrong).unwrap(),
                    rect_opts,
                )
                .await
                .expect_err("BWRY frame on Gray16 RECT mode must fail closed");
            assert!(matches!(err_rect, UpdateError::InvalidSource(_)));
            assert!(
                transport.take_tx_frames().is_empty(),
                "must not transmit on partial scheme mismatch"
            );
        },
        driver.run(),
    );
}

#[test]
fn non_default_16px_alignment_rejects_8px_rect_for_hold_and_single_plane_modes() {
    let (w, h) = (32u16, 8u16);
    let modes = vec![
        DriveModeSummary {
            mode_index: 0,
            name: "bwry_full".into(),
            color_scheme: wire::ColorScheme::Bwry as u8,
            passes: 1,
            ..Default::default()
        },
        DriveModeSummary {
            mode_index: 1,
            name: "bwry_hold_rect_16px".into(),
            color_scheme: wire::ColorScheme::Bwry as u8,
            passes: 1,
            requires_old_and_new_planes: false,
            supports_rectangle: true,
            rectangle_requires_full_frame: false,
            rectangle_alignment: 16,
            hold_code_mask: Some(0x08),
            held_k_code: Some(0x02),
            single_pass_hold_code: Some(3),
            single_pass_held_k_code: Some(2),
        },
        DriveModeSummary {
            mode_index: 2,
            name: "bwry_area_16px".into(),
            color_scheme: wire::ColorScheme::Bwry as u8,
            passes: 1,
            requires_old_and_new_planes: false,
            supports_rectangle: true,
            rectangle_requires_full_frame: false,
            rectangle_alignment: 16,
            ..Default::default()
        },
    ];
    let (display, driver, transport) = setup_display(w, h, modes);
    let base = make_bwry_frame(w, h, vec![1u8; usize::from(w) * usize::from(h)]);
    let mut after_px = vec![1u8; usize::from(w) * usize::from(h)];
    for y in 2..6usize {
        for x in 16..32usize {
            after_px[y * usize::from(w) + x] = 2;
        }
    }
    let after = make_bwry_frame(w, h, after_px);

    drive_until_ready(
        async {
            let full_opts = UpdateOptions {
                establish_baseline: true,
                compression: CompressionPolicy::ForceUncompressed,
                drive_mode: Some(0),
                ..UpdateOptions::default()
            };
            display
                .update_with_options(UpdateKind::Full, &base, full_opts)
                .await
                .expect("full baseline");
            transport.take_tx_frames();
            transport.take_delivered_bytes();

            let unaligned_w8 = PartialRect {
                x: 0,
                y: 0,
                w: 8,
                h: 4,
            };
            let unaligned_x8 = PartialRect {
                x: 8,
                y: 0,
                w: 16,
                h: 4,
            };

            // Hold-code RECT mode with 16-px alignment must reject 8-px width and 8-px x.
            let hold_opts = UpdateOptions {
                compression: CompressionPolicy::ForceUncompressed,
                drive_mode: Some(1),
                ..UpdateOptions::default()
            };
            for bad_rect in [unaligned_w8, unaligned_x8] {
                let err = display
                    .update_with_options(
                        UpdateKind::Partial,
                        Region::new(bad_rect, &after).unwrap(),
                        hold_opts.clone(),
                    )
                    .await
                    .expect_err("16-px hold RECT mode must reject 8-px rect");
                assert!(matches!(err, UpdateError::InvalidRect(_)));
                assert!(
                    transport.take_tx_frames().is_empty(),
                    "must not transmit on 16-px alignment rejection"
                );
            }

            // Single-plane RECT mode with 16-px alignment must also reject 8-px width and 8-px x.
            let area_opts = UpdateOptions {
                compression: CompressionPolicy::ForceUncompressed,
                drive_mode: Some(2),
                ..UpdateOptions::default()
            };
            for bad_rect in [unaligned_w8, unaligned_x8] {
                let err = display
                    .update_with_options(
                        UpdateKind::Partial,
                        Region::new(bad_rect, &after).unwrap(),
                        area_opts.clone(),
                    )
                    .await
                    .expect_err("16-px single-plane RECT mode must reject 8-px rect");
                assert!(matches!(err, UpdateError::InvalidRect(_)));
                assert!(
                    transport.take_tx_frames().is_empty(),
                    "must not transmit on 16-px alignment rejection"
                );
            }

            // Valid 16-px aligned RECT (x=16, w=16, h=4) succeeds on hold-code mode (16*4/4 = 16 B).
            let aligned_rect = PartialRect {
                x: 16,
                y: 2,
                w: 16,
                h: 4,
            };
            let ok = display
                .update_with_options(
                    UpdateKind::Partial,
                    Region::new(aligned_rect, &after).unwrap(),
                    hold_opts,
                )
                .await
                .expect("16-px aligned RECT must succeed");
            assert!(ok.committed_etag.is_some());
            assert_eq!(transport.take_delivered_bytes(), vec![0xAA; 16]);
        },
        driver.run(),
    );
}
