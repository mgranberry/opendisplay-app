//! `OD-116`: Route-independent `ImageUpload` verification matrix on host (`od-host`).
//!
//! `mod client_api` imports ONLY `od_host::update::*` — zero `Direct`, `Pipe`,
//! timer, SACK, or wire opcode imports — proving zero protocol-specific decisions
//! in ordinary client code.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::{FakeAuthenticator, MemoryStorage};
use od_host::coordinator::types::{
    AuthOutcome, CallerId, ConnectionHandle, CoordinatorConfig, CoordinatorEffect,
    CoordinatorEvent, RouteCapabilities, RouteKind,
};
use od_host::coordinator::Coordinator;
use od_host::scripted::DeterministicClock;
use od_host::update::{
    AsyncTransport, Display, DisplayDriver, IndexedFrame, PartialRect, UpdateError, UpdateKind,
};
use od_imaging::{ColorScheme, FrameLayout};
use od_proto::direct::TransferCapabilities;
use od_proto::direct_receiver::{DirectReceiveEvent, DirectReceiver, DirectReceiverConfig};
use od_proto::inflate::BoundedZlibInflater;
use od_proto::pipe_receiver::{PipeReceiveEvent, PipeReceiver, PipeReceiverConfig};

/// Ordinary application client code: imports ONLY `od_host::update::*`.
/// Zero `Direct`, `Pipe`, timer, SACK, or wire opcode imports or decisions.
mod client_api {
    use od_host::update::{
        Diff, Display, IndexedFrame, PartialRect, Region, Regions, UpdateError,
        UpdateKind::{Fast, Full, Partial},
        UpdateOptions, UpdateOutcome,
    };

    pub async fn submit_full(
        display: &Display,
        scene: &IndexedFrame,
    ) -> Result<UpdateOutcome, UpdateError> {
        display.update(Full, scene).await
    }

    pub async fn submit_fast(
        display: &Display,
        scene: &IndexedFrame,
    ) -> Result<UpdateOutcome, UpdateError> {
        display.update(Fast, scene).await
    }

    pub async fn submit_full_with_baseline(
        display: &Display,
        scene: &IndexedFrame,
    ) -> Result<UpdateOutcome, UpdateError> {
        display
            .update_with_options(
                Full,
                scene,
                UpdateOptions {
                    establish_baseline: true,
                    ..UpdateOptions::default()
                },
            )
            .await
    }

    pub async fn submit_diff(
        display: &Display,
        before: &IndexedFrame,
        after: &IndexedFrame,
    ) -> Result<UpdateOutcome, UpdateError> {
        let diff = Diff::between(before, after)?;
        display.update(Partial, diff).await
    }

    #[allow(dead_code)]
    pub async fn submit_region(
        display: &Display,
        rect: PartialRect,
        scene: &IndexedFrame,
    ) -> Result<UpdateOutcome, UpdateError> {
        let region = Region::new(rect, scene)?;
        display.update(Partial, region).await
    }

    pub async fn submit_regions(
        display: &Display,
        rects: &[PartialRect],
        scene: &IndexedFrame,
    ) -> Result<UpdateOutcome, UpdateError> {
        let regions = Regions::new(rects, scene)?;
        display.update(Partial, regions).await
    }

    pub async fn submit_auth_full(
        display: &Display,
        scene: &IndexedFrame,
    ) -> Result<UpdateOutcome, UpdateError> {
        display
            .update_with_options(
                Full,
                scene,
                UpdateOptions {
                    require_auth: true,
                    ..UpdateOptions::default()
                },
            )
            .await
    }

    pub async fn start_and_cancel_full(
        display: &Display,
        scene: &IndexedFrame,
    ) -> Result<UpdateOutcome, UpdateError> {
        let job = display
            .submit(Full, scene, UpdateOptions::default())
            .await?;
        let _ = display.cancel(job).await;
        display.wait_outcome(job).await
    }
}

#[derive(Clone, Debug)]
struct DeviceProfile {
    width: u16,
    height: u16,
    caps: TransferCapabilities,
    supports_fast_refresh: bool,
    max_payload: usize,
    pipe_max_window: u8,
    pipe_sr: bool,
    refuse_compression_once: bool,
    drop_pipe_data_indices: Vec<usize>,
    duplicate_last_during_refresh: bool,
    reverse_write_completions_once: bool,
    inject_stale_sack_once: bool,
    force_stale_etag: bool,
    disconnect_on_data_index: Option<usize>,
    disconnect_on_refresh: bool,
    hold_connect_once: bool,
    fail_auth: bool,
}

impl DeviceProfile {
    fn base(width: u16, height: u16) -> Self {
        Self {
            width,
            height,
            caps: TransferCapabilities {
                supports_pipe: false,
                supports_compression: false,
                supports_partial: false,
                is_1bpp: true,
            },
            supports_fast_refresh: false,
            max_payload: 244,
            pipe_max_window: 4,
            pipe_sr: true,
            refuse_compression_once: false,
            drop_pipe_data_indices: Vec::new(),
            duplicate_last_during_refresh: false,
            reverse_write_completions_once: false,
            inject_stale_sack_once: false,
            force_stale_etag: false,
            disconnect_on_data_index: None,
            disconnect_on_refresh: false,
            hold_connect_once: false,
            fail_auth: false,
        }
    }
}

struct MatrixDeviceState {
    profile: DeviceProfile,
    direct: DirectReceiver,
    pipe: PipeReceiver,
    inflater: BoundedZlibInflater,
    reorder: Vec<u8>,
    sink: Vec<u8>,
    tx_bytes: Vec<u8>,
    refresh_count: usize,
    image_writes_emitted: usize,
    pipe_data_seen: usize,
    refused_compression: bool,
    reversed_writes_done: bool,
    delayed_write_complete: Option<CoordinatorEvent>,
    injected_stale_sack: bool,
    pending_events: VecDeque<CoordinatorEvent>,
    waker: Option<Waker>,
}

fn commit_tx_bytes_to_panel(
    panel: &mut [u8],
    panel_width: u16,
    tx_bytes: &[u8],
    partial_rect: Option<PartialRect>,
) {
    if let Some(rect) = partial_rect {
        let row_bytes = usize::from(rect.w).div_ceil(8);
        let plane_bytes = row_bytes * usize::from(rect.h);
        assert_eq!(
            tx_bytes.len(),
            plane_bytes * 2,
            "1bpp partial upload must carry OLD || NEW ({} bytes), got {}",
            plane_bytes * 2,
            tx_bytes.len()
        );
        let old_plane = &tx_bytes[..plane_bytes];
        let new_plane = &tx_bytes[plane_bytes..];
        let panel_row_bytes = usize::from(panel_width).div_ceil(8);
        let x_byte = usize::from(rect.x) / 8;
        for row in 0..usize::from(rect.h) {
            let panel_off = (usize::from(rect.y) + row) * panel_row_bytes + x_byte;
            let rect_off = row * row_bytes;
            assert_eq!(
                &panel[panel_off..panel_off + row_bytes],
                &old_plane[rect_off..rect_off + row_bytes],
                "partial OLD plane mismatch at row {row}"
            );
            panel[panel_off..panel_off + row_bytes]
                .copy_from_slice(&new_plane[rect_off..rect_off + row_bytes]);
        }
    } else {
        assert_eq!(tx_bytes.len(), panel.len());
        panel.copy_from_slice(tx_bytes);
    }
}

impl MatrixDeviceState {
    fn new(profile: DeviceProfile) -> Self {
        let expected_bytes =
            (usize::from(profile.width).div_ceil(8) * usize::from(profile.height)) as u32;
        let direct = DirectReceiver::new(DirectReceiverConfig {
            panel_width: profile.width,
            panel_height: profile.height,
            expected_frame_bytes: expected_bytes,
            supports_compression: profile.caps.supports_compression,
            supports_partial: profile.caps.supports_partial,
            is_1bpp: profile.caps.is_1bpp,
            initial_etag: None,
        })
        .unwrap();
        let pipe = PipeReceiver::new(PipeReceiverConfig {
            panel_width: profile.width,
            panel_height: profile.height,
            expected_frame_bytes: expected_bytes,
            max_window: profile.pipe_max_window,
            max_ack_every: profile.pipe_max_window.min(2),
            max_frame: profile.max_payload as u16,
            supports_selective_repeat: profile.pipe_sr,
            supports_compression: profile.caps.supports_compression,
            supports_partial: profile.caps.supports_partial,
            is_1bpp: profile.caps.is_1bpp,
            initial_etag: None,
        })
        .unwrap();
        Self {
            profile,
            direct,
            pipe,
            inflater: BoundedZlibInflater::new(),
            reorder: vec![0u8; 4096],
            sink: vec![0u8; expected_bytes as usize],
            tx_bytes: Vec::new(),
            refresh_count: 0,
            image_writes_emitted: 0,
            pipe_data_seen: 0,
            refused_compression: false,
            reversed_writes_done: false,
            delayed_write_complete: None,
            injected_stale_sack: false,
            pending_events: VecDeque::new(),
            waker: None,
        }
    }

    fn push_event(&mut self, ev: CoordinatorEvent) {
        self.pending_events.push_back(ev);
        if let Some(w) = self.waker.take() {
            w.wake();
        }
    }
}

struct MatrixTransport {
    state: Arc<Mutex<MatrixDeviceState>>,
}

impl AsyncTransport for MatrixTransport {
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
                    if st.profile.hold_connect_once {
                        st.profile.hold_connect_once = false;
                        continue;
                    }
                    let handle = ConnectionHandle(generation.0);
                    st.push_event(CoordinatorEvent::Connected {
                        device_id,
                        route_id,
                        generation,
                        handle,
                    });
                }
                CoordinatorEffect::Disconnect {
                    device_id,
                    generation,
                    handle,
                    ..
                } => {
                    st.push_event(CoordinatorEvent::Disconnected {
                        device_id,
                        generation,
                        handle,
                    });
                }
                CoordinatorEffect::Transmit {
                    device_id,
                    generation,
                    handle,
                    write_id,
                    frame,
                    ..
                } => {
                    st.image_writes_emitted += 1;
                    let opcode = if frame.len() >= 2 {
                        u16::from_be_bytes([frame[0], frame[1]])
                    } else {
                        0
                    };

                    // Optional compression refusal (0xFF) on first compressed Direct start.
                    if st.profile.refuse_compression_once
                        && !st.refused_compression
                        && opcode == 0x0064
                    {
                        st.refused_compression = true;
                        st.push_event(CoordinatorEvent::WriteCompleted {
                            device_id,
                            generation,
                            handle,
                            write_id,
                        });
                        st.push_event(CoordinatorEvent::Notification {
                            device_id,
                            generation,
                            handle,
                            frame: vec![0x00, 0xFF],
                        });
                        continue;
                    }

                    // Optional stale ETag: desync receiver's committed ETag so production
                    // DirectReceiver/PipeReceiver emits the real stale-ETag NACK.
                    if st.profile.force_stale_etag && (opcode == 0x0076 || opcode == 0x0080) {
                        let p = st.profile.clone();
                        let expected =
                            (usize::from(p.width).div_ceil(8) * usize::from(p.height)) as u32;
                        st.direct = DirectReceiver::new(DirectReceiverConfig {
                            panel_width: p.width,
                            panel_height: p.height,
                            expected_frame_bytes: expected,
                            supports_compression: p.caps.supports_compression,
                            supports_partial: p.caps.supports_partial,
                            is_1bpp: p.caps.is_1bpp,
                            initial_etag: Some(0xDEAD_BEEF),
                        })
                        .unwrap();
                        st.pipe = PipeReceiver::new(PipeReceiverConfig {
                            panel_width: p.width,
                            panel_height: p.height,
                            expected_frame_bytes: expected,
                            max_window: p.pipe_max_window,
                            max_ack_every: p.pipe_max_window.min(2),
                            max_frame: p.max_payload as u16,
                            supports_selective_repeat: p.pipe_sr,
                            supports_compression: p.caps.supports_compression,
                            supports_partial: p.caps.supports_partial,
                            is_1bpp: p.caps.is_1bpp,
                            initial_etag: Some(0xDEAD_BEEF),
                        })
                        .unwrap();
                    }

                    // Track start of new Direct/Pipe transfer for exact partial OLD||NEW verification.
                    if matches!(opcode, 0x0064 | 0x0070 | 0x0076 | 0x0080) {
                        st.tx_bytes.clear();
                    }

                    let is_pipe = matches!(opcode, 0x0080..=0x0085);
                    if is_pipe && opcode == 0x0081 {
                        let idx = st.pipe_data_seen;
                        st.pipe_data_seen += 1;
                        if st.profile.disconnect_on_data_index == Some(idx) {
                            st.push_event(CoordinatorEvent::Disconnected {
                                device_id,
                                generation,
                                handle,
                            });
                            continue;
                        }
                        if st.profile.drop_pipe_data_indices.contains(&idx) {
                            st.push_event(CoordinatorEvent::WriteCompleted {
                                device_id,
                                generation,
                                handle,
                                write_id,
                            });
                            continue;
                        }
                    }

                    // Optional out-of-order WriteCompleted delivery on Pipe DATA.
                    let wc_ev = CoordinatorEvent::WriteCompleted {
                        device_id,
                        generation,
                        handle,
                        write_id,
                    };
                    if st.profile.reverse_write_completions_once
                        && !st.reversed_writes_done
                        && is_pipe
                        && opcode == 0x0081
                    {
                        if let Some(prev) = st.delayed_write_complete.take() {
                            st.reversed_writes_done = true;
                            st.push_event(wc_ev);
                            st.push_event(prev);
                        } else {
                            st.delayed_write_complete = Some(wc_ev);
                        }
                    } else {
                        if let Some(prev) = st.delayed_write_complete.take() {
                            st.push_event(prev);
                        }
                        st.push_event(wc_ev);
                    }

                    let mut reply = [0u8; 64];
                    if is_pipe {
                        let MatrixDeviceState {
                            pipe,
                            inflater,
                            reorder,
                            tx_bytes,
                            ..
                        } = &mut *st;
                        let res = pipe
                            .handle_frame(&frame, inflater, reorder, &mut reply, |off, chunk| {
                                let s = off as usize;
                                let end = s + chunk.len();
                                if end > tx_bytes.len() {
                                    tx_bytes.resize(end, 0);
                                }
                                tx_bytes[s..end].copy_from_slice(chunk);
                                Ok::<(), ()>(())
                            })
                            .unwrap();
                        if res.reply_len > 0 {
                            let rep = reply[..res.reply_len].to_vec();
                            st.push_event(CoordinatorEvent::Notification {
                                device_id,
                                generation,
                                handle,
                                frame: rep.clone(),
                            });
                            if st.profile.inject_stale_sack_once
                                && !st.injected_stale_sack
                                && matches!(
                                    res.event,
                                    PipeReceiveEvent::DataAccepted {
                                        sack_emitted: true,
                                        ..
                                    }
                                )
                            {
                                st.injected_stale_sack = true;
                                st.push_event(CoordinatorEvent::Notification {
                                    device_id,
                                    generation,
                                    handle,
                                    frame: rep,
                                });
                            }
                        }
                        if matches!(
                            res.event,
                            PipeReceiveEvent::RefreshRequested { .. }
                                | PipeReceiveEvent::AutoCommitRefreshRequested
                        ) {
                            st.refresh_count += 1;
                            if st.profile.disconnect_on_refresh {
                                st.push_event(CoordinatorEvent::Disconnected {
                                    device_id,
                                    generation,
                                    handle,
                                });
                                continue;
                            }
                            let width = st.profile.width;
                            let partial_rect = st.pipe.active_partial_rect();
                            let tx = core::mem::take(&mut st.tx_bytes);
                            commit_tx_bytes_to_panel(&mut st.sink, width, &tx, partial_rect);
                            if st.profile.duplicate_last_during_refresh {
                                let MatrixDeviceState {
                                    pipe,
                                    inflater,
                                    reorder,
                                    ..
                                } = &mut *st;
                                let mut dup_reply = [0u8; 32];
                                let _ = pipe.handle_frame(
                                    &frame,
                                    inflater,
                                    reorder,
                                    &mut dup_reply,
                                    |_, _| Ok::<(), ()>(()),
                                );
                            }
                            let mut ref_reply = [0u8; 16];
                            let ref_res = st.pipe.complete_refresh(true, &mut ref_reply).unwrap();
                            let etag = st.pipe.committed_etag();
                            st.pipe.reset();
                            let p = st.profile.clone();
                            let expected =
                                (usize::from(p.width).div_ceil(8) * usize::from(p.height)) as u32;
                            st.direct = DirectReceiver::new(DirectReceiverConfig {
                                panel_width: p.width,
                                panel_height: p.height,
                                expected_frame_bytes: expected,
                                supports_compression: p.caps.supports_compression,
                                supports_partial: p.caps.supports_partial,
                                is_1bpp: p.caps.is_1bpp,
                                initial_etag: etag,
                            })
                            .unwrap();
                            st.push_event(CoordinatorEvent::Notification {
                                device_id,
                                generation,
                                handle,
                                frame: ref_reply[..ref_res.reply_len].to_vec(),
                            });
                        }
                    } else {
                        let MatrixDeviceState {
                            direct,
                            inflater,
                            tx_bytes,
                            ..
                        } = &mut *st;
                        let res = direct
                            .handle_frame(&frame, inflater, &mut reply, |off, chunk| {
                                let s = off as usize;
                                let end = s + chunk.len();
                                if end > tx_bytes.len() {
                                    tx_bytes.resize(end, 0);
                                }
                                tx_bytes[s..end].copy_from_slice(chunk);
                                Ok::<(), ()>(())
                            })
                            .unwrap();
                        if res.reply_len > 0 {
                            st.push_event(CoordinatorEvent::Notification {
                                device_id,
                                generation,
                                handle,
                                frame: reply[..res.reply_len].to_vec(),
                            });
                        }
                        if matches!(res.event, DirectReceiveEvent::RefreshRequested { .. }) {
                            st.refresh_count += 1;
                            if st.profile.disconnect_on_refresh {
                                st.push_event(CoordinatorEvent::Disconnected {
                                    device_id,
                                    generation,
                                    handle,
                                });
                                continue;
                            }
                            let width = st.profile.width;
                            let partial_rect = st.direct.active_partial_rect();
                            let tx = core::mem::take(&mut st.tx_bytes);
                            commit_tx_bytes_to_panel(&mut st.sink, width, &tx, partial_rect);
                            let mut ref_reply = [0u8; 16];
                            let ref_res = st.direct.complete_refresh(true, &mut ref_reply).unwrap();
                            let etag = st.direct.committed_etag();
                            st.direct.reset();
                            let p = st.profile.clone();
                            let expected =
                                (usize::from(p.width).div_ceil(8) * usize::from(p.height)) as u32;
                            st.pipe = PipeReceiver::new(PipeReceiverConfig {
                                panel_width: p.width,
                                panel_height: p.height,
                                expected_frame_bytes: expected,
                                max_window: p.pipe_max_window,
                                max_ack_every: p.pipe_max_window.min(2),
                                max_frame: p.max_payload as u16,
                                supports_selective_repeat: p.pipe_sr,
                                supports_compression: p.caps.supports_compression,
                                supports_partial: p.caps.supports_partial,
                                is_1bpp: p.caps.is_1bpp,
                                initial_etag: etag,
                            })
                            .unwrap();
                            st.push_event(CoordinatorEvent::Notification {
                                device_id,
                                generation,
                                handle,
                                frame: ref_reply[..ref_res.reply_len].to_vec(),
                            });
                        }
                    }
                }
                _ => {}
            }
        }
    }

    async fn next_event(&mut self) -> Option<CoordinatorEvent> {
        std::future::poll_fn(|cx| {
            let mut st = self.state.lock().unwrap();
            if let Some(ev) = st.pending_events.pop_front() {
                return Poll::Ready(Some(ev));
            }
            st.waker = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }
}

type MatrixDriver =
    DisplayDriver<MatrixTransport, DeterministicClock, FakeAuthenticator, MemoryStorage>;

fn build_matrix_display(
    profile: DeviceProfile,
) -> (
    Display,
    MatrixDriver,
    Arc<Mutex<MatrixDeviceState>>,
    DeterministicClock,
) {
    let clock = DeterministicClock::new();
    let cfg = CoordinatorConfig {
        refresh_timeout_ms: 2_000,
        upload_inactivity_timeout_ms: 5_000,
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
                    max_payload: profile.max_payload,
                    supports_encryption: true,
                    ..RouteCapabilities::default()
                },
                display_name: Some("Matrix Display".into()),
                hardware_key: Some(HardwareKey::Serial("MATRIX-116".into())),
                target_hint: None,
                panel_hint: Some((profile.width, profile.height)),
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    coord.set_transfer_capabilities(dev, profile.caps);
    coord.set_fast_refresh_supported(dev, profile.supports_fast_refresh);

    let auth = if profile.fail_auth {
        FakeAuthenticator {
            immediate_outcome: Some(AuthOutcome::Failed("rejected key".into())),
            started_requests: Vec::new(),
        }
    } else {
        FakeAuthenticator::always_succeed(None)
    };
    let state = Arc::new(Mutex::new(MatrixDeviceState::new(profile)));
    let transport = MatrixTransport {
        state: Arc::clone(&state),
    };
    let (display, driver) = Display::new(
        dev,
        CallerId::new("od116-client"),
        coord,
        auth,
        transport,
        clock.clone(),
    );
    (display, driver, state, clock)
}

fn drive_with<F: Future>(driver: MatrixDriver, clock: &DeterministicClock, fut: F) -> F::Output {
    let mut driver = pin!(driver.run());
    let mut fut = pin!(fut);
    let mut cx = Context::from_waker(Waker::noop());
    let mut driver_done = false;

    for _ in 0..10_000 {
        if let Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
            return out;
        }
        if !driver_done && driver.as_mut().poll(&mut cx).is_ready() {
            driver_done = true;
        }
        if let Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
            return out;
        }
        clock.advance_by(5);
    }
    panic!("matrix driver did not complete within 10_000 polls");
}

fn make_scene(width: u16, height: u16, seed: usize) -> IndexedFrame {
    let mut pixels = vec![0u8; usize::from(width) * usize::from(height)];
    for y in 0..usize::from(height) {
        for x in 0..usize::from(width) {
            pixels[y * usize::from(width) + x] = u8::from(((x * 3 + y * 5 + seed) % 7) < 2);
        }
    }
    IndexedFrame {
        width,
        height,
        scheme: ColorScheme::Mono1Bpp,
        layout: FrameLayout::default(),
        pixels,
    }
}

fn pack_expected(frame: &IndexedFrame) -> Vec<u8> {
    let row_bytes = usize::from(frame.width).div_ceil(8);
    let mut fb_bytes = vec![0u8; row_bytes * usize::from(frame.height)];
    let mut out = vec![0u8; fb_bytes.len()];
    let mut fb =
        od_imaging::Framebuffer::new(&mut fb_bytes, frame.width, frame.height, frame.scheme)
            .unwrap();
    for y in 0..frame.height {
        for x in 0..frame.width {
            let px = frame.pixels[usize::from(y) * usize::from(frame.width) + usize::from(x)];
            fb.set_pixel(x, y, px).unwrap();
        }
    }
    fb.pack_layout(frame.layout, &mut out).unwrap();
    out
}

#[test]
fn route_independent_same_client_full_and_partial_across_all_device_profiles() {
    let scene = make_scene(32, 16, 1);
    let expected = pack_expected(&scene);

    let profiles = [
        ("direct-raw", DeviceProfile::base(32, 16)),
        ("direct-compressed", {
            let mut p = DeviceProfile::base(32, 16);
            p.caps.supports_compression = true;
            p
        }),
        ("direct-refuse-compression-fallback", {
            let mut p = DeviceProfile::base(32, 16);
            p.caps.supports_compression = true;
            p.refuse_compression_once = true;
            p
        }),
        ("pipe-gbn-w1", {
            let mut p = DeviceProfile::base(32, 16);
            p.caps.supports_pipe = true;
            p.pipe_sr = false;
            p.pipe_max_window = 1;
            p.max_payload = 20;
            p
        }),
        ("pipe-gbn-w4", {
            let mut p = DeviceProfile::base(32, 16);
            p.caps.supports_pipe = true;
            p.pipe_sr = false;
            p.pipe_max_window = 4;
            p.max_payload = 20;
            p
        }),
        ("pipe-sr-w16", {
            let mut p = DeviceProfile::base(32, 16);
            p.caps.supports_pipe = true;
            p.pipe_sr = true;
            p.pipe_max_window = 16;
            p.max_payload = 20;
            p
        }),
        ("pipe-sr-w32", {
            let mut p = DeviceProfile::base(32, 16);
            p.caps.supports_pipe = true;
            p.pipe_sr = true;
            p.pipe_max_window = 32;
            p.max_payload = 20;
            p
        }),
    ];

    for (name, profile) in profiles {
        let (display, driver, state, clock) = build_matrix_display(profile);
        let outcome = drive_with(driver, &clock, client_api::submit_full(&display, &scene))
            .unwrap_or_else(|e| panic!("profile {name} failed: {e:?}"));
        let st = state.lock().unwrap();
        assert_eq!(st.sink, expected, "profile {name} sink bytes mismatch");
        assert_eq!(st.refresh_count, 1, "profile {name} refresh count");
        assert_eq!(outcome.confirmed_kind, UpdateKind::Full);
        assert!(!outcome.unchanged);
    }
}

#[test]
fn partial_geometry_far_apart_widgets_l_shape_overlapping_and_two_revision_sequence() {
    let before = make_scene(32, 16, 0);
    let mut after = before.clone();
    // Two far-apart widgets: top-left (0..8, 0..4) and bottom-right (24..32, 12..16).
    for y in 0..4 {
        for x in 0..8 {
            after.pixels[y * 32 + x] = 1;
        }
    }
    for y in 12..16 {
        for x in 24..32 {
            after.pixels[y * 32 + x] = 1;
        }
    }

    // Mutate an UNREQUESTED gap pixel (12, 6) in `after` (outside w1 and w2).
    // Partial Regions(&[w1, w2], &after) MUST leave (12, 6) equal to `before`!
    let gap_idx = 6 * 32 + 12;
    after.pixels[gap_idx] = before.pixels[gap_idx] ^ 1;

    // Expected panel after Regions(&[w1, w2], &after): w1 + w2 from `after`, gap from `before`.
    let mut expected_after_widgets = before.clone();
    for y in 0..4 {
        for x in 0..8 {
            expected_after_widgets.pixels[y * 32 + x] = after.pixels[y * 32 + x];
        }
    }
    for y in 12..16 {
        for x in 24..32 {
            expected_after_widgets.pixels[y * 32 + x] = after.pixels[y * 32 + x];
        }
    }
    let expected_widgets_bytes = pack_expected(&expected_after_widgets);

    // 0. Unsupported Fast refresh -> UpdateError::Unsupported with 0 image writes.
    let mut p_no_fast = DeviceProfile::base(32, 16);
    p_no_fast.supports_fast_refresh = false;
    let (display, driver, state, clock) = build_matrix_display(p_no_fast);
    let fast_err =
        drive_with(driver, &clock, client_api::submit_fast(&display, &before)).unwrap_err();
    assert!(matches!(fast_err, UpdateError::Unsupported(_)));
    assert_eq!(state.lock().unwrap().image_writes_emitted, 0);

    // 1. Missing baseline -> UpdateError::MissingBaseline with 0 image writes.
    let mut p_missing_base = DeviceProfile::base(32, 16);
    p_missing_base.caps.supports_partial = true;
    let (display, driver, state, clock) = build_matrix_display(p_missing_base);
    let base_err = drive_with(
        driver,
        &clock,
        client_api::submit_diff(&display, &before, &after),
    )
    .unwrap_err();
    assert_eq!(base_err, UpdateError::MissingBaseline);
    assert_eq!(state.lock().unwrap().image_writes_emitted, 0);

    // 2. Run the full partial geometry matrix across BOTH partial paths:
    //    - Direct partial (0x0076, supports_pipe = false)
    //    - Pipe partial (0x0080, supports_pipe = true)
    for (path_name, supports_pipe) in [("direct-0x0076", false), ("pipe-0x0080", true)] {
        let mut profile = DeviceProfile::base(32, 16);
        profile.caps.supports_pipe = supports_pipe;
        profile.caps.supports_partial = true;
        profile.supports_fast_refresh = true;
        if supports_pipe {
            profile.max_payload = 64;
            profile.pipe_max_window = 4;
        }

        let (display, driver, state, clock) = build_matrix_display(profile);
        let (r_widgets, r_lshape, r_overlap, r_unchanged, r_fast) =
            drive_with(driver, &clock, async {
                let base = client_api::submit_full_with_baseline(&display, &before)
                    .await
                    .unwrap();
                assert!(base.committed_etag.is_some());
                assert_eq!(state.lock().unwrap().refresh_count, 1);

                // Two far-apart widgets -> single refresh transaction by default, untouched gap pixel (12, 6).
                let w1 = PartialRect {
                    x: 0,
                    y: 0,
                    w: 8,
                    h: 4,
                };
                let w2 = PartialRect {
                    x: 24,
                    y: 12,
                    w: 8,
                    h: 4,
                };
                let r_widgets = client_api::submit_regions(&display, &[w1, w2], &after)
                    .await
                    .unwrap();
                {
                    let st = state.lock().unwrap();
                    assert_eq!(st.refresh_count, 2, "{path_name}: 1 refresh for widgets");
                    assert_eq!(
                        st.sink, expected_widgets_bytes,
                        "{path_name}: untouched gap pixel (12,6) must remain equal to `before`"
                    );
                }

                // L-shape (horizontal bar + vertical bar).
                let horiz = PartialRect {
                    x: 0,
                    y: 0,
                    w: 16,
                    h: 4,
                };
                let vert = PartialRect {
                    x: 0,
                    y: 4,
                    w: 8,
                    h: 8,
                };
                let r_lshape = client_api::submit_regions(&display, &[horiz, vert], &after)
                    .await
                    .unwrap();
                assert_eq!(state.lock().unwrap().refresh_count, 3);

                // Overlapping regions.
                let o1 = PartialRect {
                    x: 8,
                    y: 4,
                    w: 16,
                    h: 6,
                };
                let o2 = PartialRect {
                    x: 16,
                    y: 6,
                    w: 16,
                    h: 6,
                };
                let r_overlap = client_api::submit_regions(&display, &[o1, o2], &after)
                    .await
                    .unwrap();
                assert_eq!(state.lock().unwrap().refresh_count, 4);

                // Unchanged diff -> 0 writes, unchanged == true.
                let writes_before = state.lock().unwrap().image_writes_emitted;
                let r_unchanged = client_api::submit_diff(&display, &after, &after)
                    .await
                    .unwrap();
                assert_eq!(state.lock().unwrap().image_writes_emitted, writes_before);
                assert_eq!(state.lock().unwrap().refresh_count, 4);

                // Fast refresh.
                let r_fast = client_api::submit_fast(&display, &after).await.unwrap();
                assert_eq!(state.lock().unwrap().refresh_count, 5);
                (r_widgets, r_lshape, r_overlap, r_unchanged, r_fast)
            });

        assert_eq!(r_widgets.confirmed_kind, UpdateKind::Partial);
        assert!(r_widgets.affected_bounds.is_some());
        assert_eq!(r_lshape.confirmed_kind, UpdateKind::Partial);
        assert!(r_lshape.affected_bounds.is_some());
        assert_eq!(r_overlap.confirmed_kind, UpdateKind::Partial);
        assert!(r_overlap.affected_bounds.is_some());
        assert!(r_unchanged.unchanged);
        assert_eq!(r_fast.confirmed_kind, UpdateKind::Fast);
    }
}

#[test]
fn fault_injection_loss_duplicates_stale_etag_auth_and_disconnect_boundaries() {
    let scene = make_scene(24, 16, 3);
    let expected = pack_expected(&scene);

    // 1. Pipe SR with first/middle/final loss + duplicate during refresh +
    //    out-of-order WriteCompleted + stale/duplicate SACK.
    let mut p_loss = DeviceProfile::base(24, 16);
    p_loss.caps.supports_pipe = true;
    p_loss.pipe_sr = true;
    p_loss.pipe_max_window = 4;
    p_loss.max_payload = 15;
    p_loss.drop_pipe_data_indices = vec![0, 2, 3];
    p_loss.duplicate_last_during_refresh = true;
    p_loss.reverse_write_completions_once = true;
    p_loss.inject_stale_sack_once = true;
    let (display, driver, state, clock) = build_matrix_display(p_loss);
    let outcome = drive_with(driver, &clock, client_api::submit_full(&display, &scene)).unwrap();
    {
        let st = state.lock().unwrap();
        assert_eq!(st.sink, expected);
        assert_eq!(st.refresh_count, 1);
        assert!(
            st.reversed_writes_done,
            "out-of-order WriteCompleted must execute"
        );
        assert!(st.injected_stale_sack, "stale/duplicate SACK must execute");
    }
    assert!(outcome.retransmissions >= 3);

    // 2. Stale ETag on partial -> StaleBaseline, then clean recovery via full baseline.
    let mut p_stale = DeviceProfile::base(24, 16);
    p_stale.caps.supports_partial = true;
    let (display, driver, state, clock) = build_matrix_display(p_stale);
    let mut changed = scene.clone();
    changed.pixels[0] ^= 1;
    let (stale_err, recovered) = drive_with(driver, &clock, async {
        client_api::submit_full_with_baseline(&display, &scene)
            .await
            .unwrap();
        state.lock().unwrap().profile.force_stale_etag = true;
        let stale_err = client_api::submit_diff(&display, &scene, &changed)
            .await
            .unwrap_err();
        state.lock().unwrap().profile.force_stale_etag = false;
        let recovered = client_api::submit_full_with_baseline(&display, &changed)
            .await
            .unwrap();
        (stale_err, recovered)
    });
    assert_eq!(stale_err, UpdateError::StaleBaseline);
    assert_eq!(recovered.confirmed_kind, UpdateKind::Full);
    assert_eq!(state.lock().unwrap().sink, pack_expected(&changed));

    // 3. Explicit cancellation -> Cancelled, followed by clean retry.
    let mut p_cancel = DeviceProfile::base(24, 16);
    p_cancel.hold_connect_once = true;
    let (display, driver, state, clock) = build_matrix_display(p_cancel);
    let (cancel_res, retry_res) = drive_with(driver, &clock, async {
        let cancel_res = client_api::start_and_cancel_full(&display, &scene).await;
        let retry_res = client_api::submit_full(&display, &scene).await;
        (cancel_res, retry_res)
    });
    assert_eq!(cancel_res.unwrap_err(), UpdateError::Cancelled);
    assert_eq!(retry_res.unwrap().confirmed_kind, UpdateKind::Full);
    assert_eq!(state.lock().unwrap().sink, expected);

    // 4. Auth failure -> AuthRequired, 0 image writes.
    let mut p_auth = DeviceProfile::base(24, 16);
    p_auth.fail_auth = true;
    let (display, driver, state, clock) = build_matrix_display(p_auth);
    let err = drive_with(
        driver,
        &clock,
        client_api::submit_auth_full(&display, &scene),
    )
    .unwrap_err();
    assert!(matches!(err, UpdateError::AuthRequired(_)));
    assert_eq!(state.lock().unwrap().image_writes_emitted, 0);

    // 5. Disconnect before possible commit (window 1, chunk 0 of 4) -> Transport error (not UncertainOutcome).
    let mut p_disc_pre = DeviceProfile::base(24, 16);
    p_disc_pre.caps.supports_pipe = true;
    p_disc_pre.pipe_max_window = 1;
    p_disc_pre.max_payload = 15;
    p_disc_pre.disconnect_on_data_index = Some(0);
    let (display, driver, _state, clock) = build_matrix_display(p_disc_pre);
    let err = drive_with(driver, &clock, client_api::submit_full(&display, &scene)).unwrap_err();
    assert!(
        matches!(err, UpdateError::Transport(_)),
        "expected Transport on pre-commit disconnect, got {err:?}"
    );

    // 6. Disconnect after possible commit (during refresh) -> UncertainOutcome.
    let mut p_disc_post = DeviceProfile::base(24, 16);
    p_disc_post.disconnect_on_refresh = true;
    let (display, driver, _state, clock) = build_matrix_display(p_disc_post);
    let err = drive_with(driver, &clock, client_api::submit_full(&display, &scene)).unwrap_err();
    assert!(matches!(err, UpdateError::UncertainOutcome(_)));
}
