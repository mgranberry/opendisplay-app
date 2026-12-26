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
        if let Some(pending) = self.pending_connect.lock().unwrap().take() {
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
        *self.attempt_origin_us.lock().unwrap() = self.clock.now_ms() * 1_000;
        let mut m = self.metrics.lock().unwrap();
        let trace = core::mem::take(&mut m.command_trace);
        *m = TransportMetrics {
            command_trace: trace,
            ..TransportMetrics::default()
        };
    }

    pub fn metrics_snapshot(&self) -> TransportMetrics {
        self.metrics.lock().unwrap().clone()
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
                    Ok(n) => match decoder.push(&buf[..n]) {
                        Ok(frames) => {
                            let rel_us =
                                (clock.now_ms() * 1_000).saturating_sub(*origin_us.lock().unwrap());
                            let mut q = queue.lock().unwrap();
                            for frame in frames {
                                let trace_us =
                                    (clock.now_ms() * 1_000).saturating_sub(trace_origin_us);
                                metrics.lock().unwrap().record_command(CommandTimingEvent {
                                    offset_us: trace_us,
                                    dir: "rx",
                                    label: opcode_label("rx", &frame),
                                    bytes: frame.len(),
                                });
                                if frame.len() >= 2 {
                                    let resp = u32::from(frame[0]);
                                    let op = u32::from(frame[1]);
                                    if resp == wire::RESP_ACK
                                        && matches!(
                                            op,
                                            wire::CMD_DIRECT_WRITE_END | wire::CMD_PIPE_WRITE_END
                                        )
                                    {
                                        metrics.lock().unwrap().end_ack_us = Some(rel_us);
                                    } else if matches!(op, wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS)
                                    {
                                        metrics.lock().unwrap().refresh_us = Some(rel_us);
                                    }
                                }
                                q.push(CoordinatorEvent::Notification {
                                    device_id,
                                    handle,
                                    generation,
                                    frame,
                                });
                            }
                        }
                        Err(_) => break,
                    },
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let _ = decoder.finish();
            queue.lock().unwrap().push(CoordinatorEvent::Disconnected {
                device_id,
                handle,
                generation,
            });
        })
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
                } => {
                    // Run TCP connect off `dispatch()` on a background thread (`OD-183`)
                    // so `CancelConnect` / external cancellation never stalls behind
                    // a 10 s blackholed SYN timeout.
                    let cancel = Arc::new(AtomicBool::new(false));
                    {
                        let mut slot = self.pending_connect.lock().unwrap();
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
                            .and_then(|mut it| {
                                it.next().ok_or_else(|| "no resolved address".into())
                            });
                        let connect_res = addr_res.and_then(|a| {
                            connect_tcp_with_retry_cancellable(a, connect_timeout, &cancel)
                                .map_err(|e| e.to_string())
                        });
                        match connect_res {
                            Ok(stream) => {
                                let still_active = {
                                    let mut slot = transport.pending_connect.lock().unwrap();
                                    let matches = slot.as_ref().is_some_and(|p| {
                                        p.device_id == device_id
                                            && p.generation == generation
                                            && Arc::ptr_eq(&p.cancel, &cancel)
                                            && !cancel.load(Ordering::Acquire)
                                    });
                                    if matches {
                                        *slot = None;
                                        true
                                    } else {
                                        false
                                    }
                                };
                                if !still_active {
                                    let _ = stream.shutdown(Shutdown::Both);
                                    return;
                                }
                                let _ = stream.set_nodelay(true);
                                let reader_stream = match stream.try_clone() {
                                    Ok(s) => s,
                                    Err(_) => {
                                        transport.queue.lock().unwrap().push(
                                            CoordinatorEvent::ConnectFailed {
                                                device_id,
                                                route_id,
                                                generation,
                                                kind: ConnectFailureKind::Transport,
                                                reason: "tcp try_clone failed".into(),
                                            },
                                        );
                                        return;
                                    }
                                };
                                let h = {
                                    let mut nh = transport.next_handle.lock().unwrap();
                                    let id = ConnectionHandle(*nh);
                                    *nh += 1;
                                    id
                                };
                                let reader =
                                    transport.spawn_reader(reader_stream, device_id, h, generation);
                                *transport.link.lock().unwrap() = Some(ActiveTcpLink {
                                    device_id,
                                    handle: h,
                                    generation,
                                    stream,
                                    reader: Some(reader),
                                });
                                transport
                                    .queue
                                    .lock()
                                    .unwrap()
                                    .push(CoordinatorEvent::Connected {
                                        device_id,
                                        route_id,
                                        handle: h,
                                        generation,
                                    });
                            }
                            Err(reason) => {
                                let should_emit = {
                                    let mut slot = transport.pending_connect.lock().unwrap();
                                    let matches = slot.as_ref().is_some_and(|p| {
                                        p.device_id == device_id
                                            && p.generation == generation
                                            && Arc::ptr_eq(&p.cancel, &cancel)
                                    });
                                    if matches {
                                        *slot = None;
                                    }
                                    matches && !cancel.load(Ordering::Acquire)
                                };
                                if should_emit {
                                    transport.queue.lock().unwrap().push(
                                        CoordinatorEvent::ConnectFailed {
                                            device_id,
                                            route_id,
                                            generation,
                                            kind: ConnectFailureKind::Transport,
                                            reason,
                                        },
                                    );
                                }
                            }
                        }
                    });
                }
                CoordinatorEffect::Disconnect {
                    device_id,
                    generation,
                    ..
                }
                | CoordinatorEffect::CancelConnect {
                    device_id,
                    generation,
                    ..
                } => {
                    {
                        let mut slot = self.pending_connect.lock().unwrap();
                        if let Some(pending) = slot.as_ref() {
                            if pending.device_id == device_id && pending.generation == generation {
                                pending.cancel.store(true, Ordering::Release);
                                *slot = None;
                            }
                        }
                    }
                    if let Some(mut active) = self.link.lock().unwrap().take() {
                        let _ = active.stream.shutdown(Shutdown::Both);
                        if let Some(jh) = active.reader.take() {
                            let _ = jh.join();
                        }
                    }
                }
                CoordinatorEffect::Transmit {
                    device_id,
                    handle,
                    generation,
                    write_id,
                    frame,
                    ..
                } => {
                    let rel_us =
                        (now_ms * 1_000).saturating_sub(*self.attempt_origin_us.lock().unwrap());
                    let trace_us = (now_ms * 1_000).saturating_sub(self.trace_origin_us);
                    self.metrics
                        .lock()
                        .unwrap()
                        .record_command(CommandTimingEvent {
                            offset_us: trace_us,
                            dir: "tx",
                            label: opcode_label("tx", &frame),
                            bytes: frame.len(),
                        });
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
                    if is_image {
                        let mut m = self.metrics.lock().unwrap();
                        m.image_writes += 1;
                        m.encoded_bytes += frame.len();
                        if m.first_write_us.is_none() {
                            m.first_write_us = Some(rel_us);
                        }
                        if matches!(op, wire::CMD_DIRECT_WRITE_DATA | wire::CMD_PIPE_WRITE_DATA) {
                            m.last_data_submit_us = Some(rel_us);
                        }
                    }

                    let encoded = match encode_lan_frame(&frame) {
                        Ok(b) => b,
                        Err(e) => {
                            self.queue
                                .lock()
                                .unwrap()
                                .push(CoordinatorEvent::WriteFailed {
                                    device_id,
                                    handle,
                                    generation,
                                    write_id,
                                    reason: e.to_string(),
                                });
                            continue;
                        }
                    };

                    let write_res = {
                        let mut guard = self.link.lock().unwrap();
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
                                    .saturating_sub(*self.attempt_origin_us.lock().unwrap());
                                self.metrics.lock().unwrap().last_local_complete_us = Some(done_us);
                            }
                            self.queue
                                .lock()
                                .unwrap()
                                .push(CoordinatorEvent::WriteCompleted {
                                    device_id,
                                    handle,
                                    generation,
                                    write_id,
                                });
                        }
                        Err(e) => {
                            self.queue
                                .lock()
                                .unwrap()
                                .push(CoordinatorEvent::WriteFailed {
                                    device_id,
                                    handle,
                                    generation,
                                    write_id,
                                    reason: e.to_string(),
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
            let mut q = self.queue.lock().unwrap();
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
        let delivered_bytes = Arc::new(Mutex::new(Vec::new()));
        let delivered_bg = Arc::clone(&delivered_bytes);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let accept_thread = thread::spawn(move || {
            let mut direct_rx = DirectReceiver::new(DirectReceiverConfig {
                panel_width,
                panel_height,
                expected_frame_bytes,
                supports_compression: caps.supports_compression,
                supports_partial: caps.supports_partial,
                is_1bpp: caps.is_1bpp,
                initial_etag: None,
            })
            .expect("valid loopback DirectReceiver");
            let mut pipe_rx = PipeReceiver::new(PipeReceiverConfig {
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
            .expect("valid loopback PipeReceiver");
            let mut reorder = vec![0u8; 8 * 244];
            let mut inflater = Box::new(BoundedZlibInflater::new());

            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
                        let mut decoder = LanFrameDecoder::new();
                        let mut staging_bytes = Vec::new();
                        let mut buf = [0u8; 4096];
                        while !stop_bg.load(Ordering::Acquire) {
                            match stream.read(&mut buf) {
                                Ok(0) => break,
                                Ok(n) => {
                                    let Ok(frames) = decoder.push(&buf[..n]) else {
                                        break;
                                    };
                                    for frame in frames {
                                        if frame.len() < 2 {
                                            continue;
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
                                        let mut reply = [0u8; 16];
                                        let mut sink = Vec::new();
                                        if op == wire::CMD_READ_IDENT {
                                            let displays = [od_proto::identity::DisplayIdentity {
                                                panel_ic_type: 0,
                                                pixel_width: panel_width,
                                                pixel_height: panel_height,
                                                color_scheme: if caps.is_1bpp {
                                                    wire::OD_COLOR_SCHEME_MONO as u8
                                                } else {
                                                    wire::OD_COLOR_SCHEME_BWR as u8
                                                },
                                            }];
                                            if let Ok(ident) =
                                                od_proto::identity::DeviceIdentity::new(
                                                    1,
                                                    od_proto::identity::FirmwareTarget::Esp32,
                                                    &displays,
                                                    None,
                                                )
                                            {
                                                let mut id_buf = [0u8; 64];
                                                if let Ok(n) =
                                                    od_proto::response::ResponseEncoder::encode_read_ident(
                                                        &ident, &mut id_buf,
                                                    )
                                                {
                                                    if let Ok(enc) = encode_lan_frame(&id_buf[..n])
                                                    {
                                                        let _ = stream.write_all(&enc);
                                                    }
                                                }
                                            }
                                        } else if op == wire::CMD_CONFIG_READ {
                                            let mut flex_buf = [0u8; 128];
                                            if let Ok(mut builder) =
                                                od_proto::config::FlexBuilder::new(&mut flex_buf)
                                            {
                                                let mut d =
                                                    od_proto::generated::tlv_schema::DisplayConfig::zeroed();
                                                d.set_instance_number(0);
                                                d.set_pixel_width(panel_width);
                                                d.set_pixel_height(panel_height);
                                                d.set_color_scheme(if caps.is_1bpp {
                                                    wire::OD_COLOR_SCHEME_MONO as u8
                                                } else {
                                                    wire::OD_COLOR_SCHEME_BWR as u8
                                                });
                                                d.set_partial_update_support(u8::from(
                                                    caps.supports_partial,
                                                ));
                                                let mut tx_modes = 0u8;
                                                if caps.supports_pipe {
                                                    tx_modes |=
                                                        wire::OD_TRANSMISSION_MODE_PIPE_WRITE as u8;
                                                }
                                                if caps.supports_compression {
                                                    tx_modes |=
                                                        wire::OD_TRANSMISSION_MODE_STREAMING_DECOMPRESSION
                                                            as u8;
                                                }
                                                d.set_transmission_modes(tx_modes);
                                                if builder.push(&d).is_ok() {
                                                    if let Ok(flex_bytes) = builder.finish() {
                                                        let mut chunk0 = vec![
                                                            wire::RESP_ACK as u8,
                                                            wire::CMD_CONFIG_READ as u8,
                                                            0,
                                                            0,
                                                        ];
                                                        chunk0.extend_from_slice(
                                                            &(flex_bytes.len() as u16)
                                                                .to_le_bytes(),
                                                        );
                                                        chunk0.extend_from_slice(flex_bytes);
                                                        if let Ok(enc) = encode_lan_frame(&chunk0) {
                                                            let _ = stream.write_all(&enc);
                                                        }
                                                    }
                                                }
                                            }
                                        } else if matches!(
                                            op,
                                            wire::CMD_DIRECT_WRITE_START
                                                | wire::CMD_PARTIAL_WRITE_START
                                                | wire::CMD_DIRECT_WRITE_DATA
                                                | wire::CMD_DIRECT_WRITE_END
                                        ) {
                                            if let Ok(res) = direct_rx.handle_frame(
                                                &frame,
                                                &mut *inflater,
                                                &mut reply,
                                                |_, d| {
                                                    sink.extend_from_slice(d);
                                                    Ok::<(), ()>(())
                                                },
                                            ) {
                                                if !sink.is_empty() {
                                                    staging_bytes.extend_from_slice(&sink);
                                                }
                                                if res.reply_len > 0 {
                                                    if let Ok(enc) =
                                                        encode_lan_frame(&reply[..res.reply_len])
                                                    {
                                                        let _ = stream.write_all(&enc);
                                                    }
                                                }
                                                if matches!(
                                                    res.event,
                                                    DirectReceiveEvent::RefreshRequested { .. }
                                                ) {
                                                    delivered_bg
                                                        .lock()
                                                        .unwrap()
                                                        .extend_from_slice(&staging_bytes);
                                                    staging_bytes.clear();
                                                    if let Ok(fin) =
                                                        direct_rx.complete_refresh(true, &mut reply)
                                                    {
                                                        if let Ok(enc) = encode_lan_frame(
                                                            &reply[..fin.reply_len],
                                                        ) {
                                                            let _ = stream.write_all(&enc);
                                                        }
                                                        direct_rx.reset();
                                                    }
                                                }
                                            }
                                        } else if matches!(
                                            op,
                                            wire::CMD_PIPE_WRITE_START
                                                | wire::CMD_PIPE_WRITE_DATA
                                                | wire::CMD_PIPE_WRITE_END
                                        ) {
                                            if let Ok(res) = pipe_rx.handle_frame(
                                                &frame,
                                                &mut *inflater,
                                                &mut reorder,
                                                &mut reply,
                                                |_, d| {
                                                    sink.extend_from_slice(d);
                                                    Ok::<(), ()>(())
                                                },
                                            ) {
                                                if !sink.is_empty() {
                                                    staging_bytes.extend_from_slice(&sink);
                                                }
                                                if res.reply_len > 0 {
                                                    if let Ok(enc) =
                                                        encode_lan_frame(&reply[..res.reply_len])
                                                    {
                                                        let _ = stream.write_all(&enc);
                                                    }
                                                }
                                                if matches!(
                                                    res.event,
                                                    PipeReceiveEvent::AutoCommitRefreshRequested
                                                        | PipeReceiveEvent::RefreshRequested { .. }
                                                ) {
                                                    delivered_bg
                                                        .lock()
                                                        .unwrap()
                                                        .extend_from_slice(&staging_bytes);
                                                    staging_bytes.clear();
                                                    if let Ok(fin) =
                                                        pipe_rx.complete_refresh(true, &mut reply)
                                                    {
                                                        if let Ok(enc) = encode_lan_frame(
                                                            &reply[..fin.reply_len],
                                                        ) {
                                                            let _ = stream.write_all(&enc);
                                                        }
                                                        pipe_rx.reset();
                                                    }
                                                }
                                            }
                                        }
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
                                    continue
                                }
                                Err(_) => break,
                            }
                        }
                        // Clean up any uncommitted in-flight transfer state on TCP disconnect (`OD-102`).
                        direct_rx.reset();
                        pipe_rx.reset();
                        *inflater = BoundedZlibInflater::new();
                    }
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
        self.delivered_bytes.lock().unwrap().clone()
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
