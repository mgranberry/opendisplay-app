//! Shared IP session runner (`serve_tcp_connection`) and UDP single-peer
//! ownership guard (`PeerOwnership`) bridging OpenThread `TCPlp`/UDPv6 and
//! Wi-Fi `embassy-net` TCP directly into [`od_device::SharedDevice`].

use embedded_io_async::{Read, Write};
use od_device::{DeviceError, DisplaySink, SharedDevice};

use crate::cadence::RadioCadence;
use crate::framing::{read_frame, write_frame, StreamFrameError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerDecision {
    /// Same active peer (or newly claimed vacant slot); caller may process frame.
    Admitted,
    /// Another peer currently owns the device; caller must reply with busy NACK.
    Busy,
}

/// Allocation-free single-active-peer ownership lock with inactivity timeout
/// for connectionless UDPv6 sessions (`OD-137`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerOwnership<P: Copy + Eq> {
    active_peer: Option<P>,
    last_activity_ms: u64,
    inactivity_timeout_ms: u64,
}

impl<P: Copy + Eq> PeerOwnership<P> {
    pub const fn new(inactivity_timeout_ms: u64) -> Self {
        Self {
            active_peer: None,
            last_activity_ms: 0,
            inactivity_timeout_ms,
        }
    }

    pub const fn active_peer(&self) -> Option<P> {
        self.active_peer
    }

    /// Checks whether `peer` may send a frame at `now_ms`. Releases any expired
    /// peer before admitting a new one.
    pub fn admit(&mut self, peer: P, now_ms: u64) -> PeerDecision {
        if let Some(current) = self.active_peer {
            if current == peer {
                self.last_activity_ms = now_ms;
                return PeerDecision::Admitted;
            }
            if now_ms.saturating_sub(self.last_activity_ms) < self.inactivity_timeout_ms {
                return PeerDecision::Busy;
            }
        }
        self.active_peer = Some(peer);
        self.last_activity_ms = now_ms;
        PeerDecision::Admitted
    }

    /// Explicitly releases ownership iff currently held by `peer`.
    pub fn release(&mut self, peer: P) -> bool {
        if self.active_peer == Some(peer) {
            self.active_peer = None;
            true
        } else {
            false
        }
    }

    /// Expires ownership if `now_ms - last_activity_ms >= inactivity_timeout_ms`.
    pub fn poll_expire(&mut self, now_ms: u64) -> bool {
        if self.active_peer.is_some()
            && now_ms.saturating_sub(self.last_activity_ms) >= self.inactivity_timeout_ms
        {
            self.active_peer = None;
            true
        } else {
            false
        }
    }
}

#[derive(Debug)]
pub enum TcpSessionError<IoErr, SinkErr> {
    Frame(StreamFrameError<IoErr>),
    Device(DeviceError),
    Sink(SinkErr),
}

/// Runs one OpenDisplay-over-TCP connection (`TCPlp` on Thread or `embassy-net`
/// on Wi-Fi) to clean EOF or error using caller-supplied fixed scratch buffers.
///
/// Updates `cadence` on every frame, refresh completion, and disconnect so
/// Thread SED poll periods stay fast during active transfers and relax cleanly.
/// Always disconnects `generation` from `device` and aborts `sink` if an active
/// upload was interrupted.
#[allow(clippy::too_many_arguments)]
pub async fn serve_tcp_connection<const CAPACITY: usize, S, D, ClockFn>(
    stream: &mut S,
    device: &mut SharedDevice<CAPACITY>,
    sink: &mut D,
    cadence: &mut RadioCadence,
    rx_buf: &mut [u8],
    chunk_buf: &mut [u8],
    mut now_ms: ClockFn,
) -> Result<(), TcpSessionError<S::Error, D::Error>>
where
    S: Read + Write,
    D: DisplaySink,
    ClockFn: FnMut() -> u64,
{
    let generation = device.connect().map_err(TcpSessionError::Device)?;

    let outcome: Result<(), TcpSessionError<S::Error, D::Error>> = async {
        loop {
            let Some(len) = read_frame(stream, rx_buf)
                .await
                .map_err(TcpSessionError::Frame)?
            else {
                return Ok(());
            };

            let t_rx = now_ms();
            let reply = device
                .on_request_with_async_sink(
                    generation,
                    &rx_buf[..len],
                    chunk_buf,
                    async |offset, chunk| sink.write_chunk(offset as usize, chunk).await,
                )
                .await
                .map_err(TcpSessionError::Device)?;

            cadence.on_activity(t_rx, device.is_upload_active());

            if reply.abort_pending {
                sink.abort().await;
            }
            if reply.begin_frame_pending {
                if let Some(display) = reply.active_display {
                    sink.select_drive_mode(reply.drive_mode);
                    sink.begin_frame(display, reply.partial_rect)
                        .await
                        .map_err(TcpSessionError::Sink)?;
                }
            }

            if !reply.response().is_empty() {
                write_frame(stream, reply.response())
                    .await
                    .map_err(TcpSessionError::Frame)?;
            }

            if reply.refresh_pending {
                let ok = sink.refresh(reply.refresh_mode).await.is_ok();
                let done_reply = device
                    .complete_refresh(generation, ok)
                    .map_err(TcpSessionError::Device)?;
                if !done_reply.response().is_empty() {
                    write_frame(stream, done_reply.response())
                        .await
                        .map_err(TcpSessionError::Frame)?;
                }
                cadence.on_transfer_done(now_ms());
            }
        }
    }
    .await;

    if device.disconnect(generation) {
        sink.abort().await;
    }
    cadence.on_disconnect();
    outcome
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn proof_peer_ownership_mutual_exclusion_and_timeout() {
        let timeout: u64 = kani::any();
        kani::assume(timeout > 0 && timeout <= 60_000);
        let peer_a: u16 = kani::any();
        let peer_b: u16 = kani::any();
        kani::assume(peer_a != peer_b);
        let t0: u64 = kani::any();
        kani::assume(t0 <= u64::MAX - timeout);

        let mut own = PeerOwnership::new(timeout);
        assert!(own.admit(peer_a, t0) == PeerDecision::Admitted);
        assert!(own.active_peer() == Some(peer_a));

        // Competing peer is rejected before timeout expires.
        let before = t0 + timeout - 1;
        assert!(own.admit(peer_b, before) == PeerDecision::Busy);
        assert!(own.active_peer() == Some(peer_a));

        // Wrong peer cannot release.
        assert!(!own.release(peer_b));
        assert!(own.active_peer() == Some(peer_a));

        // After timeout elapses, competing peer is admitted cleanly.
        let after = t0 + timeout;
        assert!(own.admit(peer_b, after) == PeerDecision::Admitted);
        assert!(own.active_peer() == Some(peer_b));
        assert!(own.release(peer_b));
        assert!(own.active_peer().is_none());
        kani::cover!(true);
    }
}
