//! Scripted display targets, deterministic fixture loaders, and instrumented
//! simulated transport for CLI (`od`) and integration verification.

use std::collections::VecDeque;
use std::future::Future;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use od_imaging::{ColorScheme, FrameLayout};
use od_proto::direct::TransferCapabilities;
use od_proto::direct_receiver::{DirectReceiveEvent, DirectReceiver, DirectReceiverConfig};
use od_proto::generated::wire_constants as wire;
use od_proto::inflate::BoundedZlibInflater;
use od_proto::pipe_receiver::{PipeReceiveEvent, PipeReceiver, PipeReceiverConfig};

use crate::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use crate::coordinator::ports::{FakeAuthenticator, MemoryStorage};
use crate::coordinator::types::{
    CallerId, ConnectionHandle, CoordinatorConfig, CoordinatorEffect, CoordinatorEvent,
    RouteCapabilities, RouteKind,
};
use crate::coordinator::Coordinator;
use crate::report::TransportMetrics;
use crate::update::{AsyncClock, AsyncTransport, Display, DisplayDriver, IndexedFrame};

/// Static profile describing one deterministic scripted display target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScriptedDeviceProfile {
    pub id: &'static str,
    pub display_name: &'static str,
    pub width: u16,
    pub height: u16,
    pub expected_frame_bytes: u32,
    pub caps: TransferCapabilities,
    pub supports_fast_refresh: bool,
    pub max_payload: usize,
    pub refresh_timeout_ms: u64,
    pub drop_refresh: bool,
}

const SCRIPTED_DEVICES: &[ScriptedDeviceProfile] = &[
    ScriptedDeviceProfile {
        id: "scripted-mono-odd",
        display_name: "Scripted Mono Odd (9x3 Direct)",
        width: 9,
        height: 3,
        expected_frame_bytes: 6,
        caps: TransferCapabilities {
            supports_pipe: false,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: true,
        },
        supports_fast_refresh: false,
        max_payload: 244,
        refresh_timeout_ms: 50,
        drop_refresh: false,
    },
    ScriptedDeviceProfile {
        id: "scripted-mono-24x8",
        display_name: "Scripted Mono 24x8 (Direct Partial+Fast)",
        width: 24,
        height: 8,
        expected_frame_bytes: 24,
        caps: TransferCapabilities {
            supports_pipe: false,
            supports_compression: false,
            supports_partial: true,
            is_1bpp: true,
        },
        supports_fast_refresh: true,
        max_payload: 244,
        refresh_timeout_ms: 50,
        drop_refresh: false,
    },
    ScriptedDeviceProfile {
        id: "scripted-pipe-24x8",
        display_name: "Scripted Pipe 24x8 (Pipe+Direct Partial+Fast)",
        width: 24,
        height: 8,
        expected_frame_bytes: 24,
        caps: TransferCapabilities {
            supports_pipe: true,
            supports_compression: false,
            supports_partial: true,
            is_1bpp: true,
        },
        supports_fast_refresh: true,
        max_payload: 244,
        refresh_timeout_ms: 50,
        drop_refresh: false,
    },
    ScriptedDeviceProfile {
        id: "scripted-timeout",
        display_name: "Scripted Timeout (9x3 Drops Refresh)",
        width: 9,
        height: 3,
        expected_frame_bytes: 6,
        caps: TransferCapabilities {
            supports_pipe: false,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: true,
        },
        supports_fast_refresh: false,
        max_payload: 244,
        refresh_timeout_ms: 50,
        drop_refresh: true,
    },
];

pub fn scripted_devices() -> &'static [ScriptedDeviceProfile] {
    SCRIPTED_DEVICES
}

pub fn find_scripted_device(id: &str) -> Option<ScriptedDeviceProfile> {
    SCRIPTED_DEVICES.iter().copied().find(|d| d.id == id)
}

/// Loads a named deterministic indexed fixture (`mono_odd` from the OD-26 Python TSV,
/// or built-in `aligned_24x8_zero`, `aligned_24x8_changed`, `aligned_24x8_ones`).
pub fn load_named_fixture(name: &str) -> Result<IndexedFrame, String> {
    match name {
        "mono_odd" => load_mono_odd_from_tsv(),
        "aligned_24x8_zero" => Ok(IndexedFrame {
            width: 24,
            height: 8,
            scheme: ColorScheme::Mono1Bpp,
            layout: FrameLayout::default(),
            pixels: vec![0; 24 * 8],
        }),
        "aligned_24x8_changed" => {
            let mut pixels = vec![0; 24 * 8];
            pixels[10] = 1;
            Ok(IndexedFrame {
                width: 24,
                height: 8,
                scheme: ColorScheme::Mono1Bpp,
                layout: FrameLayout::default(),
                pixels,
            })
        }
        "aligned_24x8_ones" => Ok(IndexedFrame {
            width: 24,
            height: 8,
            scheme: ColorScheme::Mono1Bpp,
            layout: FrameLayout::default(),
            pixels: vec![1; 24 * 8],
        }),
        other => Err(format!("unknown fixture '{other}'")),
    }
}

fn resolve_repo_file(rel_from_workspace: &str, rel_from_od_host: &str) -> Option<PathBuf> {
    let p1 = PathBuf::from(rel_from_workspace);
    if p1.is_file() {
        return Some(p1);
    }
    let p2 = PathBuf::from(rel_from_od_host);
    if p2.is_file() {
        return Some(p2);
    }
    let manifest_rel = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel_from_od_host);
    if manifest_rel.is_file() {
        return Some(manifest_rel);
    }
    None
}

fn load_mono_odd_from_tsv() -> Result<IndexedFrame, String> {
    let batch_path = resolve_repo_file(
        "crates/od-host/fixtures/od26/batch.tsv",
        "fixtures/od26/batch.tsv",
    )
    .ok_or_else(|| "unable to locate fixtures/od26/batch.tsv".to_string())?;
    let batch = std::fs::read_to_string(&batch_path)
        .map_err(|e| format!("read {}: {e}", batch_path.display()))?;
    if !batch
        .lines()
        .any(|l| l.starts_with("mono_odd\t") || l.starts_with("mono_odd "))
    {
        return Err("mono_odd missing from batch.tsv".into());
    }

    let tsv_path = resolve_repo_file(
        "crates/od-imaging/tests/fixtures/python_layout.tsv",
        "../od-imaging/tests/fixtures/python_layout.tsv",
    )
    .ok_or_else(|| "unable to locate python_layout.tsv".to_string())?;
    let tsv = std::fs::read_to_string(&tsv_path)
        .map_err(|e| format!("read {}: {e}", tsv_path.display()))?;
    let line = tsv
        .lines()
        .find(|l| l.starts_with("mono_odd\t"))
        .ok_or_else(|| "mono_odd row missing from python_layout.tsv".to_string())?;
    let cols: Vec<&str> = line.split('\t').collect();
    if cols.len() < 6 {
        return Err("malformed mono_odd row in python_layout.tsv".into());
    }
    let width: u16 = cols[2]
        .parse()
        .map_err(|e| format!("invalid mono_odd width: {e}"))?;
    let height: u16 = cols[3]
        .parse()
        .map_err(|e| format!("invalid mono_odd height: {e}"))?;
    let pixels = decode_hex_bytes(cols[5])?;
    Ok(IndexedFrame {
        width,
        height,
        scheme: ColorScheme::Mono1Bpp,
        layout: FrameLayout::default(),
        pixels,
    })
}

fn decode_hex_bytes(hex: &str) -> Result<Vec<u8>, String> {
    if !hex.len().is_multiple_of(2) {
        return Err("odd hex byte length".into());
    }
    hex.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let s = core::str::from_utf8(pair).map_err(|e| format!("utf8 hex: {e}"))?;
            u8::from_str_radix(s, 16).map_err(|e| format!("hex byte: {e}"))
        })
        .collect()
}

struct ClockState {
    now_ms: u64,
    pending_deadline: Option<u64>,
    waker: Option<Waker>,
}

/// Deterministic virtual millisecond clock for repeatable timing reports.
#[derive(Clone)]
pub struct DeterministicClock {
    state: Arc<Mutex<ClockState>>,
}

impl DeterministicClock {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(ClockState {
                now_ms: 0,
                pending_deadline: None,
                waker: None,
            })),
        }
    }

    pub fn advance_by(&self, delta_ms: u64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.now_ms = st.now_ms.saturating_add(delta_ms);
        if let Some(deadline) = st.pending_deadline {
            if st.now_ms >= deadline {
                st.pending_deadline = None;
                if let Some(w) = st.waker.take() {
                    w.wake();
                }
            }
        }
    }

    pub fn advance_to_pending_deadline(&self) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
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

impl Default for DeterministicClock {
    fn default() -> Self {
        Self::new()
    }
}

impl AsyncClock for DeterministicClock {
    fn now_ms(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).now_ms
    }

    async fn sleep_until(&mut self, deadline_ms: u64) {
        std::future::poll_fn(|cx| {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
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

pub struct ScriptedTransportState {
    next_handle: u64,
    profile: ScriptedDeviceProfile,
    inflater: Option<Box<BoundedZlibInflater>>,
    direct_rx: DirectReceiver,
    pipe_rx: PipeReceiver,
    pipe_reorder: Vec<u8>,
    pending_events: VecDeque<CoordinatorEvent>,
    event_waker: Option<Waker>,
    clock: DeterministicClock,
    attempt_origin_us: u64,
    metrics: TransportMetrics,
}

/// Instrumented simulated transport backed by [`DirectReceiver`] and [`PipeReceiver`].
#[derive(Clone)]
pub struct ScriptedTransport {
    state: Arc<Mutex<ScriptedTransportState>>,
}

impl ScriptedTransport {
    pub fn new(profile: ScriptedDeviceProfile, clock: DeterministicClock) -> Self {
        let direct_rx = DirectReceiver::new(DirectReceiverConfig {
            panel_width: profile.width,
            panel_height: profile.height,
            expected_frame_bytes: profile.expected_frame_bytes,
            supports_compression: profile.caps.supports_compression,
            supports_partial: profile.caps.supports_partial,
            is_1bpp: profile.caps.is_1bpp,
            initial_etag: None,
        })
        .expect("valid scripted DirectReceiverConfig");
        let pipe_rx = PipeReceiver::new(PipeReceiverConfig {
            panel_width: profile.width,
            panel_height: profile.height,
            expected_frame_bytes: profile.expected_frame_bytes,
            max_window: 8,
            max_ack_every: 1,
            max_frame: u16::try_from(profile.max_payload).unwrap_or(u16::MAX),
            supports_selective_repeat: true,
            supports_compression: profile.caps.supports_compression,
            supports_partial: profile.caps.supports_partial,
            is_1bpp: profile.caps.is_1bpp,
            initial_etag: None,
        })
        .expect("valid scripted PipeReceiverConfig");
        Self {
            state: Arc::new(Mutex::new(ScriptedTransportState {
                next_handle: 100,
                profile,
                inflater: Some(Box::new(BoundedZlibInflater::new())),
                direct_rx,
                pipe_rx,
                pipe_reorder: vec![0u8; 8 * profile.max_payload],
                pending_events: VecDeque::new(),
                event_waker: None,
                clock,
                attempt_origin_us: 0,
                metrics: TransportMetrics::default(),
            })),
        }
    }

    /// Resets per-attempt timing and write counters while preserving device ETag state.
    pub fn reset_attempt_metrics(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.attempt_origin_us = st.clock.now_ms() * 1_000;
        st.metrics = TransportMetrics::default();
    }

    pub fn metrics_snapshot(&self) -> TransportMetrics {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .metrics
            .clone()
    }
}

impl AsyncTransport for ScriptedTransport {
    async fn dispatch(&mut self, effects: Vec<CoordinatorEffect>, now_ms: u64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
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
                    if let Some(inf) = st.inflater.as_mut() {
                        **inf = BoundedZlibInflater::new();
                    }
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
                    let rel_us = (now_ms * 1_000).saturating_sub(st.attempt_origin_us);
                    let op = frame.get(1).copied().map(u32::from).unwrap_or(0);
                    let is_direct = matches!(
                        op,
                        wire::CMD_DIRECT_WRITE_START
                            | wire::CMD_PARTIAL_WRITE_START
                            | wire::CMD_DIRECT_WRITE_DATA
                            | wire::CMD_DIRECT_WRITE_END
                    );
                    let is_pipe = matches!(
                        op,
                        wire::CMD_PIPE_WRITE_START
                            | wire::CMD_PIPE_WRITE_DATA
                            | wire::CMD_PIPE_WRITE_END
                    );
                    if is_direct || is_pipe {
                        st.metrics.image_writes += 1;
                        st.metrics.encoded_bytes += frame.len();
                        if st.metrics.first_write_us.is_none() {
                            st.metrics.first_write_us = Some(rel_us);
                        }
                        if matches!(op, wire::CMD_DIRECT_WRITE_DATA | wire::CMD_PIPE_WRITE_DATA) {
                            st.metrics.last_data_submit_us = Some(rel_us);
                        }
                        st.metrics.last_local_complete_us = Some(rel_us.saturating_add(500));
                    }

                    st.pending_events
                        .push_back(CoordinatorEvent::WriteCompleted {
                            device_id,
                            handle,
                            generation,
                            write_id,
                        });

                    if is_direct {
                        let mut inf = st
                            .inflater
                            .take()
                            .unwrap_or_else(|| Box::new(BoundedZlibInflater::new()));
                        let mut reply = [0u8; 16];
                        let mut sink = Vec::new();
                        let handle_res =
                            st.direct_rx
                                .handle_frame(&frame, &mut *inf, &mut reply, |_, d| {
                                    sink.extend_from_slice(d);
                                    Ok::<(), ()>(())
                                });
                        st.inflater = Some(inf);
                        if let Ok(res) = handle_res {
                            if !sink.is_empty() {
                                st.metrics.delivered_bytes.extend_from_slice(&sink);
                            }
                            if res.reply_len > 0 {
                                if matches!(res.event, DirectReceiveEvent::RefreshRequested { .. })
                                {
                                    st.metrics.end_ack_us = Some(rel_us.saturating_add(1_000));
                                }
                                st.pending_events.push_back(CoordinatorEvent::Notification {
                                    device_id,
                                    handle,
                                    generation,
                                    frame: reply[..res.reply_len].to_vec(),
                                });
                            }
                            if matches!(res.event, DirectReceiveEvent::RefreshRequested { .. })
                                && !st.profile.drop_refresh
                            {
                                if let Ok(fin) = st.direct_rx.complete_refresh(true, &mut reply) {
                                    st.metrics.refresh_us = Some(rel_us.saturating_add(2_000));
                                    st.pending_events.push_back(CoordinatorEvent::Notification {
                                        device_id,
                                        handle,
                                        generation,
                                        frame: reply[..fin.reply_len].to_vec(),
                                    });
                                    let etag = st.direct_rx.committed_etag();
                                    st.direct_rx.reset();
                                    sync_pipe_etag(&mut st, etag);
                                }
                            }
                        }
                    } else if is_pipe {
                        let mut inf = st
                            .inflater
                            .take()
                            .unwrap_or_else(|| Box::new(BoundedZlibInflater::new()));
                        let mut reply = [0u8; 16];
                        let mut sink = Vec::new();
                        let mut reorder = core::mem::take(&mut st.pipe_reorder);
                        let pipe_res = st.pipe_rx.handle_frame(
                            &frame,
                            &mut *inf,
                            &mut reorder,
                            &mut reply,
                            |_, d| {
                                sink.extend_from_slice(d);
                                Ok::<(), ()>(())
                            },
                        );
                        st.inflater = Some(inf);
                        st.pipe_reorder = reorder;
                        if let Ok(res) = pipe_res {
                            if !sink.is_empty() {
                                st.metrics.delivered_bytes.extend_from_slice(&sink);
                            }
                            if res.reply_len > 0 {
                                if matches!(
                                    res.event,
                                    PipeReceiveEvent::AutoCommitRefreshRequested
                                        | PipeReceiveEvent::RefreshRequested { .. }
                                ) {
                                    st.metrics.end_ack_us = Some(rel_us.saturating_add(1_000));
                                }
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
                            ) && !st.profile.drop_refresh
                            {
                                if let Ok(fin) = st.pipe_rx.complete_refresh(true, &mut reply) {
                                    st.metrics.refresh_us = Some(rel_us.saturating_add(2_000));
                                    st.pending_events.push_back(CoordinatorEvent::Notification {
                                        device_id,
                                        handle,
                                        generation,
                                        frame: reply[..fin.reply_len].to_vec(),
                                    });
                                    let etag = st.pipe_rx.committed_etag();
                                    st.pipe_rx.reset();
                                    sync_direct_etag(&mut st, etag);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        st.clock.advance_by(1);
        if !st.pending_events.is_empty() {
            if let Some(w) = st.event_waker.take() {
                w.wake();
            }
        }
    }

    async fn next_event(&mut self) -> Option<CoordinatorEvent> {
        std::future::poll_fn(|cx| {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ev) = st.pending_events.pop_front() {
                return Poll::Ready(Some(ev));
            }
            st.event_waker = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }
}

fn sync_pipe_etag(st: &mut ScriptedTransportState, etag: Option<u32>) {
    st.pipe_rx = PipeReceiver::new(PipeReceiverConfig {
        panel_width: st.profile.width,
        panel_height: st.profile.height,
        expected_frame_bytes: st.profile.expected_frame_bytes,
        max_window: 8,
        max_ack_every: 1,
        max_frame: u16::try_from(st.profile.max_payload).unwrap_or(u16::MAX),
        supports_selective_repeat: true,
        supports_compression: st.profile.caps.supports_compression,
        supports_partial: st.profile.caps.supports_partial,
        is_1bpp: st.profile.caps.is_1bpp,
        initial_etag: etag,
    })
    .expect("valid scripted PipeReceiverConfig");
}

fn sync_direct_etag(st: &mut ScriptedTransportState, etag: Option<u32>) {
    st.direct_rx = DirectReceiver::new(DirectReceiverConfig {
        panel_width: st.profile.width,
        panel_height: st.profile.height,
        expected_frame_bytes: st.profile.expected_frame_bytes,
        supports_compression: st.profile.caps.supports_compression,
        supports_partial: st.profile.caps.supports_partial,
        is_1bpp: st.profile.caps.is_1bpp,
        initial_etag: etag,
    })
    .expect("valid scripted DirectReceiverConfig");
}

pub type ScriptedDisplayDriver =
    DisplayDriver<ScriptedTransport, DeterministicClock, FakeAuthenticator, MemoryStorage>;

/// Constructs an instrumented `(Display, DisplayDriver, ScriptedTransport, DeterministicClock)`
/// for a [`ScriptedDeviceProfile`].
pub fn build_scripted_display(
    profile: ScriptedDeviceProfile,
    timeout_ms_override: Option<u64>,
) -> (
    Display,
    ScriptedDisplayDriver,
    ScriptedTransport,
    DeterministicClock,
) {
    let cfg = CoordinatorConfig {
        refresh_timeout_ms: timeout_ms_override.unwrap_or(profile.refresh_timeout_ms),
        upload_inactivity_timeout_ms: timeout_ms_override.unwrap_or(100),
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
                display_name: Some(profile.display_name.into()),
                hardware_key: Some(HardwareKey::Serial(profile.id.into())),
                target_hint: None,
                panel_hint: Some((profile.width, profile.height)),
                payload: DiscoveryPayload::None,
            },
        )
        .expect("scripted discovery");
    coord.set_transfer_capabilities(dev, profile.caps);
    coord.set_fast_refresh_supported(dev, profile.supports_fast_refresh);
    let clock = DeterministicClock::new();
    let transport = ScriptedTransport::new(profile, clock.clone());
    let (display, driver) = Display::new(
        dev,
        CallerId::new("od-cli"),
        coord,
        FakeAuthenticator::always_succeed(None),
        transport.clone(),
        clock.clone(),
    );
    (display, driver, transport, clock)
}

/// Cooperatively drives `driver.run()` and `client_fut` on one thread using `DeterministicClock`.
pub fn drive_with_clock<F: Future>(
    driver: ScriptedDisplayDriver,
    clock: &DeterministicClock,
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
            panic!("scripted display driver exited before client future resolved");
        }
    }
    panic!("drive_with_clock exceeded poll limit");
}
