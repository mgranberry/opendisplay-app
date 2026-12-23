//! Native raw-datagram UDP [`AsyncTransport`] for OpenDisplay-over-Thread (`_opendisplay._udp`).
//!
//! Each UDP datagram carries exactly one plaintext OpenDisplay command/response frame
//! with no length prefix. Defaults are tuned from live Bedroom Mono Thread sweeps:
//! - `max_payload = 244` (`wire::PIPE_MAX_FRAME`), selecting `Pipe` over stop-and-wait `Direct`
//!   and fitting each datagram cleanly into 3 6LoWPAN fragments.
//! - `pace_delay = 10 ms` between consecutive `CMD_PIPE_WRITE_DATA` datagrams (`6.18 KB/s`,
//!   0 retransmissions vs `5.49 KB/s` unpaced).
//! - Device firmware enforces `THREAD_UDP_PIPE_LIMITS` (`window=6, ack_every=3, max_frame=244`)
//!   during `CMD_PIPE_WRITE_START` negotiation.

use std::collections::{HashMap, VecDeque};
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use od_proto::generated::wire_constants as wire;
use od_proto::identity::ManufacturerData;

use crate::coordinator::types::{
    ConnectFailureKind, ConnectionGeneration, ConnectionHandle, CoordinatorEffect,
    CoordinatorEvent, DeviceId,
};
use crate::report::{opcode_label, CommandTimingEvent, TransportMetrics};
use crate::update::{AsyncClock, AsyncTransport};

use super::tcp::SystemAsyncClock;

/// Default maximum raw OpenDisplay frame payload for Thread UDPv6 Pipe (`wire::PIPE_MAX_FRAME = 244`).
///
/// Older/stock firmware rejects `client_max_frame > 244` with `BadHeader` (`ff800100`) instead of
/// clamping down during negotiation. Keep the default at `244 B` until the display advertises a
/// higher `PIPE_MAX_FRAME_IP` capability (up to `540–600 B`, which measured `7,860 ms / 5.96 KB/s`
/// on Office vs `8,715 ms / 5.38 KB/s` at `244 B`).
pub const UDP_THREAD_MAX_PAYLOAD: usize = wire::PIPE_MAX_FRAME as usize;

/// Rodie wire extension (`0x00A6`): 2-byte upload abort datagram sent
/// best-effort before closing a cancelled UDP session so the device releases
/// its display lease immediately (`docs/specs/protocol-extensions.md`).
pub const CMD_UPLOAD_ABORT: u8 = 0xA6;

/// Inter-datagram pacing delay between consecutive `CMD_PIPE_WRITE_DATA` sends.
/// Measured on Bedroom Mono (48 KB random, `(6,3,244)`): 10 ms reached 6.18 KB/s with
/// 0 retransmissions vs 5.49 KB/s unpaced.
pub const UDP_THREAD_PACE_DELAY: Duration = Duration::from_millis(10);

struct UdpEventQueue {
    events: VecDeque<CoordinatorEvent>,
    waker: Option<Waker>,
    closed: bool,
}

impl UdpEventQueue {
    fn push(&mut self, ev: CoordinatorEvent) {
        self.events.push_back(ev);
        if let Some(w) = self.waker.take() {
            w.wake();
        }
    }
}

struct ActiveUdpLink {
    device_id: DeviceId,
    handle: ConnectionHandle,
    generation: ConnectionGeneration,
    socket: UdpSocket,
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
    last_data_tx: Option<Instant>,
}

impl Drop for ActiveUdpLink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// Raw-datagram UDP [`AsyncTransport`] connecting to a `<host>:<port>` OpenDisplay endpoint.
#[derive(Clone)]
pub struct UdpTransport {
    endpoint: String,
    pace_delay: Duration,
    queue: Arc<Mutex<UdpEventQueue>>,
    link: Arc<Mutex<Option<ActiveUdpLink>>>,
    next_handle: Arc<Mutex<u64>>,
    clock: SystemAsyncClock,
    trace_origin_us: u64,
    attempt_origin_us: Arc<Mutex<u64>>,
    metrics: Arc<Mutex<TransportMetrics>>,
}

impl UdpTransport {
    pub fn new(endpoint: impl Into<String>, clock: SystemAsyncClock) -> Self {
        Self::with_pace_delay(endpoint, clock, UDP_THREAD_PACE_DELAY)
    }

    pub fn with_pace_delay(
        endpoint: impl Into<String>,
        clock: SystemAsyncClock,
        pace_delay: Duration,
    ) -> Self {
        let trace_origin_us = clock.now_ms() * 1_000;
        Self {
            endpoint: endpoint.into(),
            pace_delay,
            queue: Arc::new(Mutex::new(UdpEventQueue {
                events: VecDeque::new(),
                waker: None,
                closed: false,
            })),
            link: Arc::new(Mutex::new(None)),
            next_handle: Arc::new(Mutex::new(1)),
            clock,
            trace_origin_us,
            attempt_origin_us: Arc::new(Mutex::new(trace_origin_us)),
            metrics: Arc::new(Mutex::new(TransportMetrics::default())),
        }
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
        socket: UdpSocket,
        stop: Arc<AtomicBool>,
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
    ) -> JoinHandle<()> {
        let queue = Arc::clone(&self.queue);
        let metrics = Arc::clone(&self.metrics);
        let origin_us = Arc::clone(&self.attempt_origin_us);
        let trace_origin_us = self.trace_origin_us;
        let clock = self.clock.clone();
        let _ = socket.set_read_timeout(Some(Duration::from_millis(50)));
        thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while !stop.load(Ordering::Acquire) {
                match socket.recv(&mut buf) {
                    Ok(0) => continue,
                    Ok(n) => {
                        let frame = buf[..n].to_vec();
                        let rel_us =
                            (clock.now_ms() * 1_000).saturating_sub(*origin_us.lock().unwrap());
                        let trace_us = (clock.now_ms() * 1_000).saturating_sub(trace_origin_us);
                        {
                            let mut m = metrics.lock().unwrap();
                            m.record_command(CommandTimingEvent {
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
                                    m.end_ack_us = Some(rel_us);
                                } else if matches!(op, wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS) {
                                    m.refresh_us = Some(rel_us);
                                }
                            }
                        }
                        queue.lock().unwrap().push(CoordinatorEvent::Notification {
                            device_id,
                            handle,
                            generation,
                            frame,
                        });
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::TimedOut
                                | std::io::ErrorKind::Interrupted
                        ) =>
                    {
                        continue;
                    }
                    Err(_) => break,
                }
            }
            if !stop.load(Ordering::Acquire) {
                queue.lock().unwrap().push(CoordinatorEvent::Disconnected {
                    device_id,
                    handle,
                    generation,
                });
            }
        })
    }

    /// Best-effort wire abort for a cancelled UDP session: sends
    /// `[0x00, CMD_UPLOAD_ABORT]` twice (15 ms apart) from the active bound
    /// socket so the device immediately releases its display lease instead of
    /// waiting for the UDP inactivity timeout, then stops the reader thread.
    pub fn send_abort_and_close(&self) {
        if let Some(mut active) = self.link.lock().unwrap().take() {
            let abort_frame = [0x00u8, CMD_UPLOAD_ABORT];
            let _ = active.socket.send(&abort_frame);
            thread::sleep(Duration::from_millis(15));
            let _ = active.socket.send(&abort_frame);
            active.stop.store(true, Ordering::Release);
            if let Some(jh) = active.reader.take() {
                let _ = jh.join();
            }
        }
    }
}

fn connect_udp(addr: SocketAddr) -> std::io::Result<UdpSocket> {
    let bind_addr = match addr {
        SocketAddr::V4(_) => "0.0.0.0:0",
        SocketAddr::V6(_) => "[::]:0",
    };
    let sock = UdpSocket::bind(bind_addr)?;
    sock.connect(addr)?;
    Ok(sock)
}

impl AsyncTransport for UdpTransport {
    async fn dispatch(&mut self, effects: Vec<CoordinatorEffect>, now_ms: u64) {
        for eff in effects {
            match eff {
                CoordinatorEffect::Connect {
                    device_id,
                    route_id,
                    generation,
                    ..
                } => {
                    let addr_res: Result<SocketAddr, String> = self
                        .endpoint
                        .to_socket_addrs()
                        .map_err(|e| e.to_string())
                        .and_then(|mut it| it.next().ok_or_else(|| "no resolved address".into()));
                    match addr_res.and_then(|a| connect_udp(a).map_err(|e| e.to_string())) {
                        Ok(socket) => {
                            let reader_sock = match socket.try_clone() {
                                Ok(s) => s,
                                Err(_) => {
                                    self.queue.lock().unwrap().push(
                                        CoordinatorEvent::ConnectFailed {
                                            device_id,
                                            route_id,
                                            generation,
                                            kind: ConnectFailureKind::Transport,
                                            reason: "udp try_clone failed".into(),
                                        },
                                    );
                                    continue;
                                }
                            };
                            let h = {
                                let mut nh = self.next_handle.lock().unwrap();
                                let id = ConnectionHandle(*nh);
                                *nh += 1;
                                id
                            };
                            let stop = Arc::new(AtomicBool::new(false));
                            let reader = self.spawn_reader(
                                reader_sock,
                                Arc::clone(&stop),
                                device_id,
                                h,
                                generation,
                            );
                            *self.link.lock().unwrap() = Some(ActiveUdpLink {
                                device_id,
                                handle: h,
                                generation,
                                socket,
                                stop,
                                reader: Some(reader),
                                last_data_tx: None,
                            });
                            self.queue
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
                            self.queue
                                .lock()
                                .unwrap()
                                .push(CoordinatorEvent::ConnectFailed {
                                    device_id,
                                    route_id,
                                    generation,
                                    kind: ConnectFailureKind::Transport,
                                    reason,
                                });
                        }
                    }
                }
                CoordinatorEffect::Disconnect { .. } | CoordinatorEffect::CancelConnect { .. } => {
                    if let Some(mut active) = self.link.lock().unwrap().take() {
                        active.stop.store(true, Ordering::Release);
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
                    let is_pipe_data = op == wire::CMD_PIPE_WRITE_DATA;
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

                    // Gentle inter-datagram pacing for Pipe DATA avoids 6LoWPAN/MAC contention.
                    if is_pipe_data && !self.pace_delay.is_zero() {
                        let wait = {
                            let guard = self.link.lock().unwrap();
                            guard.as_ref().and_then(|active| {
                                active
                                    .last_data_tx
                                    .and_then(|prev| self.pace_delay.checked_sub(prev.elapsed()))
                            })
                        };
                        if let Some(d) = wait {
                            if !d.is_zero() {
                                thread::sleep(d);
                            }
                        }
                    }

                    let write_res = {
                        let mut guard = self.link.lock().unwrap();
                        match guard.as_mut() {
                            Some(active)
                                if active.device_id == device_id
                                    && active.handle == handle
                                    && active.generation == generation =>
                            {
                                let res = active.socket.send(&frame).map(|_| ());
                                if res.is_ok() && is_pipe_data {
                                    active.last_data_tx = Some(Instant::now());
                                }
                                res
                            }
                            _ => Err(std::io::Error::new(
                                std::io::ErrorKind::NotConnected,
                                "no matching active udp link",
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

/// Rodie private opcode low byte (`0x00A5`) for unicast UDP button/telemetry push.
pub const CMD_TELEMETRY_PUSH: u8 = 0xA5;
pub const TELEMETRY_PUSH_VERSION: u8 = 1;
pub const TELEMETRY_PUSH_FRAME_LEN: usize = 26;
pub const TELEMETRY_PUSH_ACK_LEN: usize = 4;
pub const TELEMETRY_SUBSCRIBE_LEN: usize = 3;

/// Decoded unicast UDP button/telemetry event received from a Thread SED (`0x00A5`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReceivedTelemetryEvent {
    pub peer: SocketAddr,
    pub seq: u16,
    pub reason: u8,
    pub mac: [u8; 6],
    pub msd_raw: [u8; 14],
    pub msd: Option<ManufacturerData>,
    /// `true` when this `(mac, seq)` was already seen (retransmission after lost ACK);
    /// the receiver still re-ACKs so the device stops retrying.
    pub duplicate: bool,
}

/// Host-side UDPv4/UDPv6 receiver for reliable unicast button & telemetry pushes
/// (`0x00A5`, `OD-137`). Automatically sends `[0x00, 0xA5, seq_lo, seq_hi]` ACKs
/// and deduplicates retransmissions per device MAC.
pub struct UdpTelemetryReceiver {
    socket: UdpSocket,
    last_seq_by_mac: HashMap<[u8; 6], u16>,
}

impl UdpTelemetryReceiver {
    pub fn bind(addr: SocketAddr) -> std::io::Result<Self> {
        let socket = UdpSocket::bind(addr)?;
        Ok(Self {
            socket,
            last_seq_by_mac: HashMap::new(),
        })
    }

    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// Sends a 3-byte subscribe (`true`) or unsubscribe (`false`) control datagram
    /// to a Thread device's UDP endpoint (`[0x00, 0xA5, 1|0]`).
    pub fn send_subscribe(&self, device_addr: SocketAddr, subscribe: bool) -> std::io::Result<()> {
        let action = u8::from(subscribe);
        let frame = [0x00, CMD_TELEMETRY_PUSH, action];
        self.socket.send_to(&frame, device_addr)?;
        Ok(())
    }

    /// Waits up to `timeout` for the next valid `0x00A5` telemetry push datagram,
    /// immediately sends the 4-byte ACK back to the device, and returns the decoded event.
    ///
    /// Returns `Ok(None)` on read timeout; skips malformed or control-echo datagrams.
    pub fn recv_event(
        &mut self,
        timeout: Duration,
    ) -> std::io::Result<Option<ReceivedTelemetryEvent>> {
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; 128];
        loop {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Ok(None);
            };
            self.socket.set_read_timeout(Some(remaining))?;
            let (n, peer) = match self.socket.recv_from(&mut buf) {
                Ok(pair) => pair,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(None);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if n != TELEMETRY_PUSH_FRAME_LEN
                || buf[0] != 0x00
                || buf[1] != CMD_TELEMETRY_PUSH
                || buf[2] != TELEMETRY_PUSH_VERSION
            {
                continue;
            }
            let seq = u16::from_le_bytes([buf[3], buf[4]]);
            let reason = buf[5];
            let mut mac = [0u8; 6];
            let mut msd_raw = [0u8; 14];
            mac.copy_from_slice(&buf[6..12]);
            msd_raw.copy_from_slice(&buf[12..26]);

            // Always ACK valid push datagrams (including duplicates from lost ACKs).
            let ack = [0x00, CMD_TELEMETRY_PUSH, buf[3], buf[4]];
            let _ = self.socket.send_to(&ack, peer);

            let duplicate = self.last_seq_by_mac.insert(mac, seq) == Some(seq);
            let msd = ManufacturerData::decode(od_proto::identity::MANUFACTURER_ID, &msd_raw).ok();
            return Ok(Some(ReceivedTelemetryEvent {
                peer,
                seq,
                reason,
                mac,
                msd_raw,
                msd,
                duplicate,
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinator::types::{RouteId, RouteKind};

    #[test]
    fn udp_transport_roundtrip_over_loopback() {
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap();
        let echo_handle = thread::spawn(move || {
            let mut buf = [0u8; 512];
            let (n, peer) = server.recv_from(&mut buf).unwrap();
            assert_eq!(&buf[..n], &[0x00, 0x80, 0x01]);
            server
                .send_to(&[0x00, 0x80, 0x01, 0x06, 0x03], peer)
                .unwrap();
        });

        let clock = SystemAsyncClock::new();
        let mut tx = UdpTransport::with_pace_delay(addr.to_string(), clock, Duration::ZERO);
        let device_id = DeviceId(1);
        let route_id = RouteId(1);
        let generation = ConnectionGeneration(1);

        futures::executor::block_on(async {
            tx.dispatch(
                vec![CoordinatorEffect::Connect {
                    device_id,
                    route_id,
                    generation,
                    route_kind: RouteKind::Lan {
                        host: addr.ip().to_string(),
                        port: addr.port(),
                    },
                }],
                0,
            )
            .await;

            let handle = match tx.next_event().await.unwrap() {
                CoordinatorEvent::Connected { handle, .. } => handle,
                other => panic!("expected Connected, got {other:?}"),
            };

            tx.dispatch(
                vec![CoordinatorEffect::Transmit {
                    device_id,
                    handle,
                    generation,
                    write_id: crate::coordinator::types::WriteId(1),
                    frame: vec![0x00, 0x80, 0x01],
                }],
                1,
            )
            .await;

            match tx.next_event().await.unwrap() {
                CoordinatorEvent::WriteCompleted { .. } => {}
                other => panic!("expected WriteCompleted, got {other:?}"),
            }
            match tx.next_event().await.unwrap() {
                CoordinatorEvent::Notification { frame, .. } => {
                    assert_eq!(frame, vec![0x00, 0x80, 0x01, 0x06, 0x03]);
                }
                other => panic!("expected Notification, got {other:?}"),
            }

            tx.dispatch(
                vec![CoordinatorEffect::Disconnect {
                    device_id,
                    handle,
                    generation,
                }],
                2,
            )
            .await;
        });

        echo_handle.join().unwrap();
    }
}
