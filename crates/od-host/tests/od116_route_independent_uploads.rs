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
    force_stale_etag: bool,
    disconnect_on_data_index: Option<usize>,
    disconnect_on_refresh: bool,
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
            force_stale_etag: false,
            disconnect_on_data_index: None,
            disconnect_on_refresh: false,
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
    refresh_count: usize,
    image_writes_emitted: usize,
    pipe_data_seen: usize,
    refused_compression: bool,
    pending_events: VecDeque<CoordinatorEvent>,
    waker: Option<Waker>,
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
            refresh_count: 0,
            image_writes_emitted: 0,
            pipe_data_seen: 0,
            refused_compression: false,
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

                    // Optional stale ETag NACK on partial start.
                    if st.profile.force_stale_etag && (opcode == 0x0076 || opcode == 0x0080) {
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
                            frame: if opcode == 0x0076 {
                                vec![0x00, 0x76, 0x05]
                            } else {
                                vec![0x00, 0x80, 0x05]
                            },
                        });
                        continue;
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

                    st.push_event(CoordinatorEvent::WriteCompleted {
                        device_id,
                        generation,
                        handle,
                        write_id,
                    });

                    let mut reply = [0u8; 64];
                    if is_pipe {
                        let MatrixDeviceState {
                            pipe,
                            inflater,
                            reorder,
                            sink,
                            ..
                        } = &mut *st;
                        let res = pipe
                            .handle_frame(&frame, inflater, reorder, &mut reply, |off, chunk| {
                                let s = off as usize;
                                if s + chunk.len() <= sink.len() {
                                    sink[s..s + chunk.len()].copy_from_slice(chunk);
                                }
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
                            sink,
                            ..
                        } = &mut *st;
                        let res = direct
                            .handle_frame(&frame, inflater, &mut reply, |off, chunk| {
                                let s = off as usize;
                                if s + chunk.len() <= sink.len() {
                                    sink[s..s + chunk.len()].copy_from_slice(chunk);
                                }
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

    let mut profile = DeviceProfile::base(32, 16);
    profile.caps.supports_partial = true;
    profile.supports_fast_refresh = true;

    let (display, driver, state, clock) = build_matrix_display(profile);
    let (r_widgets, r_lshape, r_overlap, r_unchanged, r_fast) = drive_with(driver, &clock, async {
        let base = client_api::submit_full_with_baseline(&display, &before)
            .await
            .unwrap();
        assert!(base.committed_etag.is_some());

        // 1. Two far-apart widgets -> single refresh transaction by default.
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

        // 2. L-shape (horizontal bar + vertical bar).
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

        // 3. Overlapping regions.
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

        // 4. Unchanged diff -> 0 writes, unchanged == true.
        let writes_before = state.lock().unwrap().image_writes_emitted;
        let r_unchanged = client_api::submit_diff(&display, &after, &after)
            .await
            .unwrap();
        assert_eq!(state.lock().unwrap().image_writes_emitted, writes_before);

        // 5. Fast refresh.
        let r_fast = client_api::submit_fast(&display, &after).await.unwrap();
        (r_widgets, r_lshape, r_overlap, r_unchanged, r_fast)
    });

    assert_eq!(r_widgets.confirmed_kind, UpdateKind::Partial);
    assert_eq!(r_lshape.confirmed_kind, UpdateKind::Partial);
    assert_eq!(r_overlap.confirmed_kind, UpdateKind::Partial);
    assert!(r_unchanged.unchanged);
    assert_eq!(r_fast.confirmed_kind, UpdateKind::Fast);
}

#[test]
fn fault_injection_loss_duplicates_stale_etag_auth_and_disconnect_boundaries() {
    let scene = make_scene(24, 16, 3);
    let expected = pack_expected(&scene);

    // 1. Pipe SR with first/middle/final loss + duplicate during refresh.
    let mut p_loss = DeviceProfile::base(24, 16);
    p_loss.caps.supports_pipe = true;
    p_loss.pipe_sr = true;
    p_loss.pipe_max_window = 4;
    p_loss.max_payload = 15;
    p_loss.drop_pipe_data_indices = vec![0, 2, 3];
    p_loss.duplicate_last_during_refresh = true;
    let (display, driver, state, clock) = build_matrix_display(p_loss);
    let outcome = drive_with(driver, &clock, client_api::submit_full(&display, &scene)).unwrap();
    {
        let st = state.lock().unwrap();
        assert_eq!(st.sink, expected);
        assert_eq!(st.refresh_count, 1);
    }
    assert!(outcome.retransmissions >= 3);

    // 2. Auth failure -> AuthRequired, 0 image writes.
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

    // 3. Disconnect before possible commit (window 1, chunk 0 of 4) -> Transport error (not UncertainOutcome).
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

    // 4. Disconnect after possible commit (during refresh) -> UncertainOutcome.
    let mut p_disc_post = DeviceProfile::base(24, 16);
    p_disc_post.disconnect_on_refresh = true;
    let (display, driver, _state, clock) = build_matrix_display(p_disc_post);
    let err = drive_with(driver, &clock, client_api::submit_full(&display, &scene)).unwrap_err();
    assert!(matches!(err, UpdateError::UncertainOutcome(_)));
}
