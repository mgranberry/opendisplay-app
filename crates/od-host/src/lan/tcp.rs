//! Native framed TCP transport, system monotonic clock, and loopback peer for OD-32.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use od_proto::direct::TransferCapabilities;
use od_proto::direct_receiver::{DirectReceiveEvent, DirectReceiver, DirectReceiverConfig};
use od_proto::generated::wire_constants as wire;
use od_proto::inflate::BoundedZlibInflater;
use od_proto::pipe_receiver::{PipeReceiveEvent, PipeReceiver, PipeReceiverConfig};

use crate::coordinator::types::{
    ConnectFailureKind, ConnectionHandle, CoordinatorEffect, CoordinatorEvent, DeviceId,
};
use crate::report::{opcode_label, CommandTimingEvent, TransportMetrics};
use crate::update::{AsyncClock, AsyncTransport};

use super::framing::{encode_lan_frame, LanFrameDecoder};

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Default per-attempt TCP connect timeout for [`TcpTransport`], matching
/// [`crate::coordinator::types::CoordinatorConfig::default`].
pub const DEFAULT_TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Connects to `addr` with `timeout`, retrying transient `ConnectionRefused`
/// errors with capped backoff until `timeout` expires so back-to-back TCP
/// sessions against single-socket embedded servers (`embassy-net` `close()` ->
/// `accept()`, or Thread/WiFi idle poll turnover) succeed without premature
/// race failures.
pub fn connect_tcp_with_retry(addr: SocketAddr, timeout: Duration) -> std::io::Result<TcpStream> {
    let never_cancel = AtomicBool::new(false);
    connect_tcp_with_retry_cancellable(addr, timeout, &never_cancel)
}

/// Cancellable variant of [`connect_tcp_with_retry`] (`OD-183`).
///
/// Checks `cancel` before connecting and in short slices during
/// `ConnectionRefused` backoff so cancelling an in-flight connect returns
/// promptly without waiting for the full retry budget.
pub fn connect_tcp_with_retry_cancellable(
    addr: SocketAddr,
    timeout: Duration,
    cancel: &AtomicBool,
) -> std::io::Result<TcpStream> {
    const RETRY_DELAYS_MS: [u64; 5] = [50, 100, 150, 200, 250];
    const CANCEL_POLL_STEP: Duration = Duration::from_millis(20);
    let deadline = Instant::now() + timeout;
    let mut attempt = 0usize;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "TCP connect cancelled",
            ));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "TCP connect timed out",
            ));
        }
        match TcpStream::connect_timeout(&addr, remaining) {
            Ok(stream) => {
                if cancel.load(Ordering::Acquire) {
                    let _ = stream.shutdown(Shutdown::Both);
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "TCP connect cancelled",
                    ));
                }
                return Ok(stream);
            }
            Err(err) if err.kind() == std::io::ErrorKind::ConnectionRefused => {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(err);
                }
                let delay_ms = RETRY_DELAYS_MS[attempt.min(RETRY_DELAYS_MS.len() - 1)];
                let sleep_until = Instant::now() + Duration::from_millis(delay_ms).min(rem);
                while Instant::now() < sleep_until {
                    if cancel.load(Ordering::Acquire) {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::Interrupted,
                            "TCP connect cancelled",
                        ));
                    }
                    let step = sleep_until
                        .saturating_duration_since(Instant::now())
                        .min(CANCEL_POLL_STEP);
                    if !step.is_zero() {
                        thread::sleep(step);
                    }
                }
                attempt = attempt.saturating_add(1);
            }
            Err(err) => return Err(err),
        }
    }
}

/// Wall-clock [`AsyncClock`] implementation backed by `std::time::Instant`.
#[derive(Clone)]
pub struct SystemAsyncClock {
    origin: Instant,
}

impl SystemAsyncClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for SystemAsyncClock {
    fn default() -> Self {
        Self::new()
    }
}

impl AsyncClock for SystemAsyncClock {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    async fn sleep_until(&mut self, deadline_ms: u64) {
        let now = self.now_ms();
        if now >= deadline_ms {
            return;
        }
        let wait = Duration::from_millis(deadline_ms - now);
        let ready = Arc::new(AtomicBool::new(false));
        let waker_slot: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));
        let ready_bg = Arc::clone(&ready);
        let waker_bg = Arc::clone(&waker_slot);
        thread::spawn(move || {
            thread::sleep(wait);
            ready_bg.store(true, Ordering::Release);
            if let Some(w) = waker_bg.lock().unwrap_or_else(|e| e.into_inner()).take() {
                w.wake();
            }
        });
        std::future::poll_fn(|cx| {
            if ready.load(Ordering::Acquire) {
                return Poll::Ready(());
            }
            *waker_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(cx.waker().clone());
            if ready.load(Ordering::Acquire) {
                return Poll::Ready(());
            }
            Poll::Pending
        })
        .await;
    }
}

struct TcpEventQueue {
    events: VecDeque<CoordinatorEvent>,
    waker: Option<Waker>,
    closed: bool,
}

impl TcpEventQueue {
    fn push(&mut self, ev: CoordinatorEvent) {
        self.events.push_back(ev);
        if let Some(w) = self.waker.take() {
            w.wake();
        }
    }
}

struct ActiveTcpLink {
    device_id: DeviceId,
    handle: ConnectionHandle,
    generation: crate::coordinator::types::ConnectionGeneration,
    stream: TcpStream,
    reader: Option<JoinHandle<()>>,
}

impl Drop for ActiveTcpLink {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

struct PendingTcpConnect {
    device_id: DeviceId,
    generation: crate::coordinator::types::ConnectionGeneration,
    cancel: Arc<AtomicBool>,
}

/// Framed TCP [`AsyncTransport`] connecting to a `<host>:<port>` OpenDisplay endpoint.
#[derive(Clone)]
pub struct TcpTransport {
    endpoint: String,
    connect_timeout: Duration,
    queue: Arc<Mutex<TcpEventQueue>>,
    link: Arc<Mutex<Option<ActiveTcpLink>>>,
    pending_connect: Arc<Mutex<Option<PendingTcpConnect>>>,
    next_handle: Arc<Mutex<u64>>,
    clock: SystemAsyncClock,
    trace_origin_us: u64,
    attempt_origin_us: Arc<Mutex<u64>>,
    metrics: Arc<Mutex<TransportMetrics>>,
}

impl TcpTransport {
    pub fn new(endpoint: impl Into<String>, clock: SystemAsyncClock) -> Self {
        let trace_origin_us = clock.now_ms() * 1_000;
        Self {
            endpoint: endpoint.into(),
            connect_timeout: DEFAULT_TCP_CONNECT_TIMEOUT,
            queue: Arc::new(Mutex::new(TcpEventQueue {
                events: VecDeque::new(),
                waker: None,
                closed: false,
            })),
            link: Arc::new(Mutex::new(None)),
            pending_connect: Arc::new(Mutex::new(None)),
            next_handle: Arc::new(Mutex::new(1)),
            clock,
            trace_origin_us,
            attempt_origin_us: Arc::new(Mutex::new(trace_origin_us)),
            metrics: Arc::new(Mutex::new(TransportMetrics::default())),
        }
    }

    /// Cancels any in-flight background TCP connect attempt so stale sockets
    /// are closed and dropped instead of emitting `Connected` (`OD-183`).
    pub fn cancel_pending_connect(&self) {
        if let Some(pending) = lock_unpoisoned(&self.pending_connect).take() {
            pending.cancel.store(true, Ordering::Release);
        }
    }

    /// Sets the TCP connect timeout (including `ConnectionRefused` retry budget).
    #[must_use]
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout.max(Duration::from_millis(1));
        self
    }

    pub fn reset_attempt_metrics(&self) {
        *lock_unpoisoned(&self.attempt_origin_us) = self.clock.now_ms() * 1_000;
        let mut m = lock_unpoisoned(&self.metrics);
        let trace = core::mem::take(&mut m.command_trace);
        *m = TransportMetrics {
            command_trace: trace,
            ..TransportMetrics::default()
        };
    }

    pub fn metrics_snapshot(&self) -> TransportMetrics {
        lock_unpoisoned(&self.metrics).clone()
    }

    fn record_rx_frame_metrics(
        metrics: &Arc<Mutex<TransportMetrics>>,
        clock: &SystemAsyncClock,
        trace_origin_us: u64,
        rel_us: u64,
        frame: &[u8],
    ) {
        let trace_us = (clock.now_ms() * 1_000).saturating_sub(trace_origin_us);
        let mut m = lock_unpoisoned(metrics);
        m.record_command(CommandTimingEvent {
            offset_us: trace_us,
            dir: "rx",
            label: opcode_label("rx", frame),
            bytes: frame.len(),
        });
        if frame.len() < 2 {
            return;
        }
        let resp = u32::from(frame[0]);
        let op = u32::from(frame[1]);
        if resp == wire::RESP_ACK
            && matches!(op, wire::CMD_DIRECT_WRITE_END | wire::CMD_PIPE_WRITE_END)
        {
            m.end_ack_us = Some(rel_us);
        } else if matches!(op, wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS) {
            m.refresh_us = Some(rel_us);
        }
    }

    fn spawn_reader(
        &self,
        mut stream: TcpStream,
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: crate::coordinator::types::ConnectionGeneration,
    ) -> JoinHandle<()> {
        let queue = Arc::clone(&self.queue);
        let metrics = Arc::clone(&self.metrics);
        let origin_us = Arc::clone(&self.attempt_origin_us);
        let trace_origin_us = self.trace_origin_us;
        let clock = self.clock.clone();
        thread::spawn(move || {
            let mut decoder = LanFrameDecoder::new();
            let mut buf = [0u8; 4096];
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let Ok(frames) = decoder.push(&buf[..n]) else {
                            break;
                        };
                        let rel_us = (clock.now_ms() * 1_000)
                            .saturating_sub(*lock_unpoisoned(&origin_us));
                        let mut q = lock_unpoisoned(&queue);
                        for frame in frames {
                            Self::record_rx_frame_metrics(
                                &metrics,
                                &clock,
                                trace_origin_us,
                                rel_us,
                                &frame,
                            );
                            q.push(CoordinatorEvent::Notification {
                                device_id,
                                handle,
                                generation,
                                frame,
                            });
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let _ = decoder.finish();
            lock_unpoisoned(&queue).push(CoordinatorEvent::Disconnected {
                device_id,
                handle,
                generation,
            });
        })
    }

    fn take_matching_pending_connect(
        &self,
        device_id: DeviceId,
        generation: crate::coordinator::types::ConnectionGeneration,
        cancel: &Arc<AtomicBool>,
    ) -> bool {
        let mut slot = lock_unpoisoned(&self.pending_connect);
        let matches = slot.as_ref().is_some_and(|p| {
            p.device_id == device_id
                && p.generation == generation
                && Arc::ptr_eq(&p.cancel, cancel)
        });
        if matches {
            *slot = None;
        }
        matches
    }

    fn finish_connect_ok(
        &self,
        stream: TcpStream,
        device_id: DeviceId,
        route_id: crate::coordinator::types::RouteId,
        generation: crate::coordinator::types::ConnectionGeneration,
        cancel: &Arc<AtomicBool>,
    ) {
        let still_active = self.take_matching_pending_connect(device_id, generation, cancel)
            && !cancel.load(Ordering::Acquire);
        if !still_active {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
        let _ = stream.set_nodelay(true);
        let Ok(reader_stream) = stream.try_clone() else {
            lock_unpoisoned(&self.queue).push(CoordinatorEvent::ConnectFailed {
                device_id,
                route_id,
                generation,
                kind: ConnectFailureKind::Transport,
                reason: "tcp try_clone failed".into(),
            });
            return;
        };
        let handle = {
            let mut nh = lock_unpoisoned(&self.next_handle);
            let id = ConnectionHandle(*nh);
            *nh += 1;
            id
        };
        let reader = self.spawn_reader(reader_stream, device_id, handle, generation);
        *lock_unpoisoned(&self.link) = Some(ActiveTcpLink {
            device_id,
            handle,
            generation,
            stream,
            reader: Some(reader),
        });
        lock_unpoisoned(&self.queue).push(CoordinatorEvent::Connected {
            device_id,
            route_id,
            handle,
            generation,
        });
    }

    fn dispatch_connect(
        &self,
        device_id: DeviceId,
        route_id: crate::coordinator::types::RouteId,
        generation: crate::coordinator::types::ConnectionGeneration,
    ) {
        // Run TCP connect off `dispatch()` on a background thread (`OD-183`)
        // so `CancelConnect` / external cancellation never stalls behind
        // a 10 s blackholed SYN timeout.
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut slot = lock_unpoisoned(&self.pending_connect);
            if let Some(prev) = slot.replace(PendingTcpConnect {
                device_id,
                generation,
                cancel: Arc::clone(&cancel),
            }) {
                prev.cancel.store(true, Ordering::Release);
            }
        }
        let transport = self.clone();
        let endpoint = self.endpoint.clone();
        let connect_timeout = self.connect_timeout;
        thread::spawn(move || {
            if cancel.load(Ordering::Acquire) {
                return;
            }
            let addr_res: Result<SocketAddr, String> = endpoint
                .to_socket_addrs()
                .map_err(|e| e.to_string())
                .and_then(|mut it| it.next().ok_or_else(|| "no resolved address".into()));
            let connect_res = addr_res.and_then(|a| {
                connect_tcp_with_retry_cancellable(a, connect_timeout, &cancel)
                    .map_err(|e| e.to_string())
            });
            match connect_res {
                Ok(stream) => {
                    transport.finish_connect_ok(stream, device_id, route_id, generation, &cancel);
                }
                Err(reason) => {
                    let matched =
                        transport.take_matching_pending_connect(device_id, generation, &cancel);
                    if matched && !cancel.load(Ordering::Acquire) {
                        lock_unpoisoned(&transport.queue).push(CoordinatorEvent::ConnectFailed {
                            device_id,
                            route_id,
                            generation,
                            kind: ConnectFailureKind::Transport,
                            reason,
                        });
                    }
                }
            }
        });
    }

    fn dispatch_disconnect(
        &self,
        device_id: DeviceId,
        generation: crate::coordinator::types::ConnectionGeneration,
    ) {
        {
            let mut slot = lock_unpoisoned(&self.pending_connect);
            if let Some(pending) = slot.as_ref() {
                if pending.device_id == device_id && pending.generation == generation {
                    pending.cancel.store(true, Ordering::Release);
                    *slot = None;
                }
            }
        }
        if let Some(mut active) = lock_unpoisoned(&self.link).take() {
            let _ = active.stream.shutdown(Shutdown::Both);
            if let Some(jh) = active.reader.take() {
                let _ = jh.join();
            }
        }
    }

    fn record_tx_image_metrics(&self, frame: &[u8], now_ms: u64) -> bool {
        let rel_us =
            (now_ms * 1_000).saturating_sub(*lock_unpoisoned(&self.attempt_origin_us));
        let trace_us = (now_ms * 1_000).saturating_sub(self.trace_origin_us);
        let op = frame.get(1).copied().map(u32::from).unwrap_or(0);
        let is_image = matches!(
            op,
            wire::CMD_DIRECT_WRITE_START
                | wire::CMD_PARTIAL_WRITE_START
                | wire::CMD_DIRECT_WRITE_DATA
                | wire::CMD_DIRECT_WRITE_END
                | wire::CMD_PIPE_WRITE_START
                | wire::CMD_PIPE_WRITE_DATA
                | wire::CMD_PIPE_WRITE_END
        );
        let mut m = lock_unpoisoned(&self.metrics);
        m.record_command(CommandTimingEvent {
            offset_us: trace_us,
            dir: "tx",
            label: opcode_label("tx", frame),
            bytes: frame.len(),
        });
        if is_image {
            m.image_writes += 1;
            m.encoded_bytes += frame.len();
            if m.first_write_us.is_none() {
                m.first_write_us = Some(rel_us);
            }
            if matches!(op, wire::CMD_DIRECT_WRITE_DATA | wire::CMD_PIPE_WRITE_DATA) {
                m.last_data_submit_us = Some(rel_us);
            }
        }
        is_image
    }

    fn dispatch_transmit(
        &self,
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: crate::coordinator::types::ConnectionGeneration,
        write_id: crate::coordinator::types::WriteId,
        frame: &[u8],
        now_ms: u64,
    ) {
        let is_image = self.record_tx_image_metrics(frame, now_ms);
        let encoded = match encode_lan_frame(frame) {
            Ok(b) => b,
            Err(e) => {
                lock_unpoisoned(&self.queue).push(CoordinatorEvent::WriteFailed {
                    device_id,
                    handle,
                    generation,
                    write_id,
                    reason: e.to_string(),
                });
                return;
            }
        };

        let write_res = {
            let mut guard = lock_unpoisoned(&self.link);
            match guard.as_mut() {
                Some(active)
                    if active.device_id == device_id
                        && active.handle == handle
                        && active.generation == generation =>
                {
                    active
                        .stream
                        .write_all(&encoded)
                        .and_then(|()| active.stream.flush())
                }
                _ => Err(std::io::Error::new(
                    std::io::ErrorKind::NotConnected,
                    "no matching active tcp link",
                )),
            }
        };
        match write_res {
            Ok(()) => {
                if is_image {
                    let done_us = (self.clock.now_ms() * 1_000)
                        .saturating_sub(*lock_unpoisoned(&self.attempt_origin_us));
                    lock_unpoisoned(&self.metrics).last_local_complete_us = Some(done_us);
                }
                lock_unpoisoned(&self.queue).push(CoordinatorEvent::WriteCompleted {
                    device_id,
                    handle,
                    generation,
                    write_id,
                });
            }
            Err(e) => {
                lock_unpoisoned(&self.queue).push(CoordinatorEvent::WriteFailed {
                    device_id,
                    handle,
                    generation,
                    write_id,
                    reason: e.to_string(),
                });
            }
        }
    }
}

impl AsyncTransport for TcpTransport {
    async fn dispatch(&mut self, effects: Vec<CoordinatorEffect>, now_ms: u64) {
        for eff in effects {
            match eff {
                CoordinatorEffect::Connect {
                    device_id,
                    route_id,
                    generation,
                    ..
                } => self.dispatch_connect(device_id, route_id, generation),
                CoordinatorEffect::Disconnect {
                    device_id,
                    generation,
                    ..
                }
                | CoordinatorEffect::CancelConnect {
                    device_id,
                    generation,
                    ..
                } => self.dispatch_disconnect(device_id, generation),
                CoordinatorEffect::Transmit {
                    device_id,
                    handle,
                    generation,
                    write_id,
                    frame,
                    ..
                } => self.dispatch_transmit(device_id, handle, generation, write_id, &frame, now_ms),
                _ => {}
            }
        }
    }

    async fn next_event(&mut self) -> Option<CoordinatorEvent> {
        std::future::poll_fn(|cx| {
            let mut q = lock_unpoisoned(&self.queue);
            if let Some(ev) = q.events.pop_front() {
                return Poll::Ready(Some(ev));
            }
            if q.closed {
                return Poll::Ready(None);
            }
            q.waker = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }
}

struct LoopbackPeerState {
    panel_width: u16,
    panel_height: u16,
    caps: TransferCapabilities,
    direct_rx: DirectReceiver,
    pipe_rx: PipeReceiver,
    reorder: Vec<u8>,
    inflater: Box<BoundedZlibInflater>,
    delivered_bytes: Arc<Mutex<Vec<u8>>>,
}

impl LoopbackPeerState {
    fn write_framed(stream: &mut TcpStream, payload: &[u8]) {
        if let Ok(enc) = encode_lan_frame(payload) {
            let _ = stream.write_all(&enc);
        }
    }

    fn handle_read_ident(&self, stream: &mut TcpStream) {
        let displays = [od_proto::identity::DisplayIdentity {
            panel_ic_type: 0,
            pixel_width: self.panel_width,
            pixel_height: self.panel_height,
            color_scheme: if self.caps.is_1bpp {
                wire::OD_COLOR_SCHEME_MONO as u8
            } else {
                wire::OD_COLOR_SCHEME_BWR as u8
            },
        }];
        let Ok(ident) = od_proto::identity::DeviceIdentity::new(
            1,
            od_proto::identity::FirmwareTarget::Esp32,
            &displays,
            None,
        ) else {
            return;
        };
        let mut id_buf = [0u8; 64];
        if let Ok(n) = od_proto::response::ResponseEncoder::encode_read_ident(&ident, &mut id_buf) {
            Self::write_framed(stream, &id_buf[..n]);
        }
    }

    fn handle_config_read(&self, stream: &mut TcpStream) {
        let mut flex_buf = [0u8; 128];
        let Ok(mut builder) = od_proto::config::FlexBuilder::new(&mut flex_buf) else {
            return;
        };
        let mut d = od_proto::generated::tlv_schema::DisplayConfig::zeroed();
        d.set_instance_number(0);
        d.set_pixel_width(self.panel_width);
        d.set_pixel_height(self.panel_height);
        d.set_color_scheme(if self.caps.is_1bpp {
            wire::OD_COLOR_SCHEME_MONO as u8
        } else {
            wire::OD_COLOR_SCHEME_BWR as u8
        });
        d.set_partial_update_support(u8::from(self.caps.supports_partial));
        let mut tx_modes = 0u8;
        if self.caps.supports_pipe {
            tx_modes |= wire::OD_TRANSMISSION_MODE_PIPE_WRITE as u8;
        }
        if self.caps.supports_compression {
            tx_modes |= wire::OD_TRANSMISSION_MODE_STREAMING_DECOMPRESSION as u8;
        }
        d.set_transmission_modes(tx_modes);
        if builder.push(&d).is_err() {
            return;
        }
        let Ok(flex_bytes) = builder.finish() else {
            return;
        };
        let mut chunk0 = vec![wire::RESP_ACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0];
        chunk0.extend_from_slice(&(flex_bytes.len() as u16).to_le_bytes());
        chunk0.extend_from_slice(flex_bytes);
        Self::write_framed(stream, &chunk0);
    }

    fn handle_direct_frame(
        &mut self,
        stream: &mut TcpStream,
        frame: &[u8],
        staging_bytes: &mut Vec<u8>,
    ) {
        let mut reply = [0u8; 16];
        let mut sink = Vec::new();
        let Ok(res) =
            self.direct_rx
                .handle_frame(frame, &mut *self.inflater, &mut reply, |_, d| {
                    sink.extend_from_slice(d);
                    Ok::<(), ()>(())
                })
        else {
            return;
        };
        if !sink.is_empty() {
            staging_bytes.extend_from_slice(&sink);
        }
        if res.reply_len > 0 {
            Self::write_framed(stream, &reply[..res.reply_len]);
        }
        if !matches!(res.event, DirectReceiveEvent::RefreshRequested { .. }) {
            return;
        }
        lock_unpoisoned(&self.delivered_bytes).extend_from_slice(staging_bytes);
        staging_bytes.clear();
        if let Ok(fin) = self.direct_rx.complete_refresh(true, &mut reply) {
            Self::write_framed(stream, &reply[..fin.reply_len]);
            self.direct_rx.reset();
        }
    }

    fn handle_pipe_frame(
        &mut self,
        stream: &mut TcpStream,
        frame: &[u8],
        staging_bytes: &mut Vec<u8>,
    ) {
        let mut reply = [0u8; 16];
        let mut sink = Vec::new();
        let Ok(res) = self.pipe_rx.handle_frame(
            frame,
            &mut *self.inflater,
            &mut self.reorder,
            &mut reply,
            |_, d| {
                sink.extend_from_slice(d);
                Ok::<(), ()>(())
            },
        ) else {
            return;
        };
        if !sink.is_empty() {
            staging_bytes.extend_from_slice(&sink);
        }
        if res.reply_len > 0 {
            Self::write_framed(stream, &reply[..res.reply_len]);
        }
        if !matches!(
            res.event,
            PipeReceiveEvent::AutoCommitRefreshRequested | PipeReceiveEvent::RefreshRequested { .. }
        ) {
            return;
        }
        lock_unpoisoned(&self.delivered_bytes).extend_from_slice(staging_bytes);
        staging_bytes.clear();
        if let Ok(fin) = self.pipe_rx.complete_refresh(true, &mut reply) {
            Self::write_framed(stream, &reply[..fin.reply_len]);
            self.pipe_rx.reset();
        }
    }

    fn handle_frame(
        &mut self,
        stream: &mut TcpStream,
        frame: &[u8],
        staging_bytes: &mut Vec<u8>,
    ) {
        if frame.len() < 2 {
            return;
        }
        let op = u32::from(frame[1]);
        if matches!(
            op,
            wire::CMD_DIRECT_WRITE_START
                | wire::CMD_PARTIAL_WRITE_START
                | wire::CMD_PIPE_WRITE_START
        ) {
            staging_bytes.clear();
        }
        match op {
            wire::CMD_READ_IDENT => self.handle_read_ident(stream),
            wire::CMD_CONFIG_READ => self.handle_config_read(stream),
            wire::CMD_DIRECT_WRITE_START
            | wire::CMD_PARTIAL_WRITE_START
            | wire::CMD_DIRECT_WRITE_DATA
            | wire::CMD_DIRECT_WRITE_END => {
                self.handle_direct_frame(stream, frame, staging_bytes);
            }
            wire::CMD_PIPE_WRITE_START | wire::CMD_PIPE_WRITE_DATA | wire::CMD_PIPE_WRITE_END => {
                self.handle_pipe_frame(stream, frame, staging_bytes);
            }
            _ => {}
        }
    }

    fn serve_connection(&mut self, stream: &mut TcpStream, stop: &AtomicBool) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
        let mut decoder = LanFrameDecoder::new();
        let mut staging_bytes = Vec::new();
        let mut buf = [0u8; 4096];
        while !stop.load(Ordering::Acquire) {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let Ok(frames) = decoder.push(&buf[..n]) else {
                        break;
                    };
                    for frame in frames {
                        self.handle_frame(stream, &frame, &mut staging_bytes);
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::Interrupted
                            | std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => break,
            }
        }
        // Clean up any uncommitted in-flight transfer state on TCP disconnect (`OD-102`).
        self.direct_rx.reset();
        self.pipe_rx.reset();
        *self.inflater = BoundedZlibInflater::new();
    }
}

/// Real `127.0.0.1` TCP loopback server backed by [`DirectReceiver`] and [`PipeReceiver`].
pub struct LoopbackLanServer {
    addr: SocketAddr,
    delivered_bytes: Arc<Mutex<Vec<u8>>>,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl LoopbackLanServer {
    pub fn start(
        panel_width: u16,
        panel_height: u16,
        expected_frame_bytes: u32,
        caps: TransferCapabilities,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let direct_rx = DirectReceiver::new(DirectReceiverConfig {
            panel_width,
            panel_height,
            expected_frame_bytes,
            supports_compression: caps.supports_compression,
            supports_partial: caps.supports_partial,
            is_1bpp: caps.is_1bpp,
            initial_etag: None,
        })
        .map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("invalid loopback DirectReceiver config: {e:?}"),
            )
        })?;
        let pipe_rx = PipeReceiver::new(PipeReceiverConfig {
            panel_width,
            panel_height,
            expected_frame_bytes,
            max_window: 8,
            max_ack_every: 1,
            max_frame: 244,
            supports_selective_repeat: true,
            supports_compression: caps.supports_compression,
            supports_partial: caps.supports_partial,
            is_1bpp: caps.is_1bpp,
            initial_etag: None,
        })
        .map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("invalid loopback PipeReceiver config: {e:?}"),
            )
        })?;
        let delivered_bytes = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let mut peer = LoopbackPeerState {
            panel_width,
            panel_height,
            caps,
            direct_rx,
            pipe_rx,
            reorder: vec![0u8; 8 * 244],
            inflater: Box::new(BoundedZlibInflater::new()),
            delivered_bytes: Arc::clone(&delivered_bytes),
        };

        let accept_thread = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => peer.serve_connection(&mut stream, &stop_bg),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(Self {
            addr,
            delivered_bytes,
            stop,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn endpoint(&self) -> String {
        self.addr.to_string()
    }

    pub fn delivered_bytes(&self) -> Vec<u8> {
        lock_unpoisoned(&self.delivered_bytes).clone()
    }
}

impl Drop for LoopbackLanServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(50));
        if let Some(jh) = self.accept_thread.take() {
            let _ = jh.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_tcp_with_retry_recovers_from_transient_connection_refused() {
        // Reserve an ephemeral port, drop it so initial connect sees ECONNREFUSED,
        // then re-bind after 80 ms on a background thread.
        let probe = TcpListener::bind("127.0.0.1:0").expect("bind probe");
        let addr = probe.local_addr().expect("probe addr");
        drop(probe);

        let server = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            let listener = TcpListener::bind(addr).expect("rebind listener");
            let (_stream, _) = listener.accept().expect("accept client");
        });

        let stream = connect_tcp_with_retry(addr, Duration::from_secs(2))
            .expect("retry should connect once listener binds");
        drop(stream);
        server.join().expect("server thread");
    }

    #[test]
    fn connect_tcp_with_retry_keeps_retrying_beyond_750ms_until_timeout() {
        // Reserve an ephemeral port, drop it so connect sees ECONNREFUSED past the old
        // 5-attempt (750 ms) cap, then re-bind after 900 ms within a 2.5 s budget.
        let probe = TcpListener::bind("127.0.0.1:0").expect("bind probe");
        let addr = probe.local_addr().expect("probe local_addr");
        drop(probe);

        let server = thread::spawn(move || {
            thread::sleep(Duration::from_millis(900));
            let listener = TcpListener::bind(addr).expect("re-bind listener");
            let (_stream, _) = listener.accept().expect("accept client");
        });

        let stream = connect_tcp_with_retry(addr, Duration::from_millis(2_500))
            .expect("retry should keep polling until budget expires");
        drop(stream);
        server.join().expect("server thread");
    }

    #[test]
    fn connect_tcp_with_retry_cancellable_aborts_promptly_when_cancelled() {
        let probe = TcpListener::bind("127.0.0.1:0").expect("bind probe");
        let addr = probe.local_addr().expect("probe addr");
        drop(probe);

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let trigger = thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            cancel_bg.store(true, Ordering::Release);
        });

        let started = Instant::now();
        let err = connect_tcp_with_retry_cancellable(addr, Duration::from_secs(10), &cancel)
            .expect_err("cancelled connect must return error");
        let elapsed = started.elapsed();
        trigger.join().expect("trigger thread");
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
        assert!(
            elapsed < Duration::from_millis(500),
            "cancellable connect took too long: {elapsed:?}"
        );
    }

    #[test]
    fn dispatch_connect_runs_off_dispatch_and_cancel_connect_returns_promptly() {
        use std::future::Future;

        use crate::coordinator::types::{ConnectionGeneration, RouteId, RouteKind};

        // 192.0.2.1 (RFC 5737 TEST-NET-1) simulates a blackholed LAN endpoint.
        let mut transport = TcpTransport::new("192.0.2.1:2446", SystemAsyncClock::new())
            .with_connect_timeout(Duration::from_secs(10));
        let dev = DeviceId(1);
        let route_id = RouteId(1);
        let generation = ConnectionGeneration(1);

        let started = Instant::now();
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        {
            let fut = transport.dispatch(
                vec![CoordinatorEffect::Connect {
                    device_id: dev,
                    route_id,
                    route_kind: RouteKind::Lan {
                        host: "192.0.2.1".into(),
                        port: 2446,
                    },
                    generation,
                }],
                0,
            );
            // Poll synchronously with noop waker; dispatch must return immediately.
            let mut pinned = Box::pin(fut);
            assert!(matches!(pinned.as_mut().poll(&mut cx), Poll::Ready(())));
        }
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "dispatch(Connect) blocked for {:?}",
            started.elapsed()
        );

        let cancel_started = Instant::now();
        {
            let cancel_fut = transport.dispatch(
                vec![CoordinatorEffect::CancelConnect {
                    device_id: dev,
                    generation,
                }],
                10,
            );
            let mut pinned_cancel = Box::pin(cancel_fut);
            assert!(matches!(
                pinned_cancel.as_mut().poll(&mut cx),
                Poll::Ready(())
            ));
        }
        assert!(
            cancel_started.elapsed() < Duration::from_millis(200),
            "dispatch(CancelConnect) blocked for {:?}",
            cancel_started.elapsed()
        );
        assert!(transport.pending_connect.lock().unwrap().is_none());
    }
}
