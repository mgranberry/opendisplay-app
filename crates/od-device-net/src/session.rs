//! Shared IP session runner (`serve_tcp_connection`), shared frame dispatcher
//! (`dispatch_frame`), and UDP single-peer ownership guard (`PeerOwnership`)
//! bridging OpenThread TCP/UDPv6 and Wi-Fi `embassy-net` directly into
//! [`od_device::SharedDevice`].

use embedded_io_async::{Read, Write};
use od_device::control::{
    config_read_chunk_count, encode_config_chunk, encode_fw_version_reply, encode_ident_reply,
    ControlCommitError, DeviceControl, MAX_CONFIG_CHUNK_FRAME_LEN, MAX_PROBE_REPLY_LEN,
};
use od_device::ota::{OtaAction, OtaReceiver, OtaSink};
use od_device::storage::{ConfigWriteReassembler, ConfigWriteStep};
use od_device::{DeviceError, DisplaySink, SharedDevice};
use od_proto::generated::wire_constants as wire;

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

/// Outcome of dispatching one OpenDisplay frame (over TCP or UDPv6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameOutcome {
    /// Keep session open.
    Continue,
    /// Close current connection cleanly (e.g., `CMD_POWER_OFF` accepted).
    Close,
    /// Close current connection cleanly and reboot the device (`CMD_REBOOT`,
    /// committed `CMD_CONFIG_WRITE`, or finished OTA).
    Reboot,
}

/// Shared transport-neutral frame dispatcher for both framed TCP streams and
/// connectionless UDPv6 datagrams.
#[allow(clippy::too_many_arguments)]
pub async fn dispatch_frame<const CAPACITY: usize, D, C, O, IoErr, SendFn>(
    generation: u32,
    frame: &[u8],
    t_rx: u64,
    device: &mut SharedDevice<CAPACITY>,
    sink: &mut D,
    control: &mut C,
    ota_sink: &mut O,
    config_writer: &mut ConfigWriteReassembler,
    ota_rx: &mut OtaReceiver,
    cadence: &mut RadioCadence,
    chunk_buf: &mut [u8],
    config_scratch: &mut [u8],
    mut now_ms: impl FnMut() -> u64,
    mut send_reply: SendFn,
) -> Result<FrameOutcome, TcpSessionError<IoErr, D::Error>>
where
    D: DisplaySink,
    C: DeviceControl,
    O: OtaSink,
    SendFn: core::ops::AsyncFnMut(&[u8]) -> Result<(), StreamFrameError<IoErr>>,
{
    if frame.len() >= 2 && frame[0] == 0x00 {
        let cmd_lo = u32::from(frame[1]);
        if matches!(
            u16::from(frame[1]),
            od_ota::wire::CMD_OTA_START
                | od_ota::wire::CMD_OTA_DATA
                | od_ota::wire::CMD_OTA_FINISH
                | od_ota::wire::CMD_OTA_ABORT
        ) {
            let mut ota_reply = [0u8; 16];
            let action = match device.inflater_mut() {
                Some(inflater) => {
                    ota_rx
                        .handle_frame(
                            frame,
                            ota_sink,
                            inflater,
                            config_scratch,
                            control.allow_write(),
                            &mut ota_reply,
                        )
                        .await
                }
                None => {
                    ota_reply[0] = wire::RESP_NACK as u8;
                    ota_reply[1] = frame[1];
                    ota_reply[2] = od_ota::wire::OtaErrorCode::BadState as u8;
                    OtaAction::Reply(3)
                }
            };
            cadence.on_activity(t_rx, ota_rx.is_active());
            return match action {
                OtaAction::None => Ok(FrameOutcome::Continue),
                OtaAction::Reply(n) => {
                    send_reply(&ota_reply[..n])
                        .await
                        .map_err(TcpSessionError::Frame)?;
                    Ok(FrameOutcome::Continue)
                }
                OtaAction::RebootAfterReply(n) => {
                    send_reply(&ota_reply[..n])
                        .await
                        .map_err(TcpSessionError::Frame)?;
                    Ok(FrameOutcome::Reboot)
                }
            };
        }
        if frame.len() == 2 && cmd_lo == wire::CMD_READ_IDENT {
            let mut reply_buf = [0u8; MAX_PROBE_REPLY_LEN];
            let send = match encode_ident_reply(&control.ident(), &mut reply_buf) {
                Ok(n) => &reply_buf[..n],
                Err(_) => &[wire::RESP_NACK as u8, frame[1]],
            };
            send_reply(send).await.map_err(TcpSessionError::Frame)?;
            cadence.on_activity(t_rx, false);
            return Ok(FrameOutcome::Continue);
        }
        if frame.len() == 2 && cmd_lo == wire::CMD_FIRMWARE_VERSION {
            let mut reply_buf = [0u8; MAX_PROBE_REPLY_LEN];
            let send = match encode_fw_version_reply(&mut reply_buf) {
                Ok(n) => &reply_buf[..n],
                Err(_) => &[wire::RESP_NACK as u8, frame[1]],
            };
            send_reply(send).await.map_err(TcpSessionError::Frame)?;
            cadence.on_activity(t_rx, false);
            return Ok(FrameOutcome::Continue);
        }
        if frame.len() == 2 && cmd_lo == wire::CMD_CONFIG_READ {
            let blob = control.current_config();
            let chunks = config_read_chunk_count(blob.len());
            for idx in 0..chunks {
                let mut cbuf = [0u8; MAX_CONFIG_CHUNK_FRAME_LEN];
                let send = match encode_config_chunk(blob, idx, &mut cbuf) {
                    Ok(n) => &cbuf[..n],
                    Err(_) => &[wire::RESP_NACK as u8, frame[1]],
                };
                send_reply(send).await.map_err(TcpSessionError::Frame)?;
            }
            control.clear_reboot_flag();
            cadence.on_activity(t_rx, false);
            return Ok(FrameOutcome::Continue);
        }
        if cmd_lo == wire::CMD_CONFIG_WRITE || cmd_lo == wire::CMD_CONFIG_CHUNK {
            let mut nack_buf = [wire::RESP_NACK as u8, frame[1], 0];
            let mut reboot = false;
            let send: &[u8] = if device.is_upload_active() || ota_rx.is_active() {
                nack_buf[2] = wire::OD_ERR_CONFIG_WRITE_BUSY as u8;
                &nack_buf
            } else {
                match config_writer.push(frame, config_scratch) {
                    ConfigWriteStep::PendingAck => &[wire::RESP_ACK as u8, frame[1]],
                    ConfigWriteStep::Complete(blob) => {
                        if !control.allow_write() {
                            nack_buf[2] = wire::OD_ERR_CONFIG_WRITE_FAILED as u8;
                            &nack_buf
                        } else {
                            match control.commit_config(blob).await {
                                Ok(()) => {
                                    reboot = true;
                                    &[wire::RESP_ACK as u8, frame[1]]
                                }
                                Err(ControlCommitError::Busy) => {
                                    nack_buf[2] = wire::OD_ERR_CONFIG_WRITE_BUSY as u8;
                                    &nack_buf
                                }
                                Err(ControlCommitError::Failed) => {
                                    nack_buf[2] = wire::OD_ERR_CONFIG_WRITE_FAILED as u8;
                                    &nack_buf
                                }
                            }
                        }
                    }
                    ConfigWriteStep::Nack(code) => {
                        nack_buf[2] = code;
                        &nack_buf
                    }
                }
            };
            send_reply(send).await.map_err(TcpSessionError::Frame)?;
            cadence.on_activity(t_rx, false);
            return Ok(if reboot {
                FrameOutcome::Reboot
            } else {
                FrameOutcome::Continue
            });
        }
        if frame.len() == 2 && cmd_lo == wire::CMD_POWER_OFF {
            let accepted = control.power_off();
            let reply = if accepted {
                [wire::RESP_ACK as u8, frame[1]]
            } else {
                [wire::RESP_NACK as u8, frame[1]]
            };
            send_reply(&reply).await.map_err(TcpSessionError::Frame)?;
            return Ok(if accepted {
                FrameOutcome::Close
            } else {
                FrameOutcome::Continue
            });
        }
        if frame.len() == 2 && cmd_lo == wire::CMD_REBOOT {
            let ack = [wire::RESP_ACK as u8, frame[1]];
            send_reply(&ack).await.map_err(TcpSessionError::Frame)?;
            return Ok(FrameOutcome::Reboot);
        }
    }

    if ota_rx.is_active() {
        let nack = [wire::RESP_NACK as u8, frame.get(1).copied().unwrap_or(0)];
        send_reply(&nack).await.map_err(TcpSessionError::Frame)?;
        return Ok(FrameOutcome::Continue);
    }

    let reply = device
        .on_request_with_async_sink(generation, frame, chunk_buf, async |offset, chunk| {
            sink.write_chunk(offset as usize, chunk).await
        })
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
        send_reply(reply.response())
            .await
            .map_err(TcpSessionError::Frame)?;
    }

    if reply.refresh_pending {
        let ok = sink.refresh(reply.refresh_mode).await.is_ok();
        let done_reply = device
            .complete_refresh(generation, ok)
            .map_err(TcpSessionError::Device)?;
        if !done_reply.response().is_empty() {
            send_reply(done_reply.response())
                .await
                .map_err(TcpSessionError::Frame)?;
        }
        cadence.on_transfer_done(now_ms());
    }

    Ok(FrameOutcome::Continue)
}

/// Runs one OpenDisplay-over-TCP connection (`TCPlp` on Thread or `embassy-net`
/// on Wi-Fi) to clean EOF or error using caller-supplied fixed scratch buffers.
#[allow(clippy::too_many_arguments)]
pub async fn serve_tcp_connection<const CAPACITY: usize, S, D, C, O, ClockFn>(
    stream: &mut S,
    device: &mut SharedDevice<CAPACITY>,
    sink: &mut D,
    control: &mut C,
    ota_sink: &mut O,
    cadence: &mut RadioCadence,
    rx_buf: &mut [u8],
    chunk_buf: &mut [u8],
    config_scratch: &mut [u8],
    mut now_ms: ClockFn,
) -> Result<(), TcpSessionError<S::Error, D::Error>>
where
    S: Read + Write,
    D: DisplaySink,
    C: DeviceControl,
    O: OtaSink,
    ClockFn: FnMut() -> u64,
{
    let generation = device.connect().map_err(TcpSessionError::Device)?;
    let mut config_writer = ConfigWriteReassembler::new();
    let mut ota_rx = OtaReceiver::default();
    let mut pending_reboot = false;

    let outcome: Result<(), TcpSessionError<S::Error, D::Error>> = async {
        loop {
            let Some(len) = read_frame(stream, rx_buf)
                .await
                .map_err(TcpSessionError::Frame)?
            else {
                return Ok(());
            };

            let t_rx = now_ms();
            let step = dispatch_frame(
                generation,
                &rx_buf[..len],
                t_rx,
                device,
                sink,
                control,
                ota_sink,
                &mut config_writer,
                &mut ota_rx,
                cadence,
                chunk_buf,
                config_scratch,
                &mut now_ms,
                async |reply| write_frame(stream, reply).await,
            )
            .await?;

            match step {
                FrameOutcome::Continue => {}
                FrameOutcome::Close => return Ok(()),
                FrameOutcome::Reboot => {
                    pending_reboot = true;
                    return Ok(());
                }
            }
        }
    }
    .await;

    ota_rx.abort_if_active(ota_sink).await;
    if device.disconnect(generation) {
        sink.abort().await;
    }
    cadence.on_disconnect();
    if pending_reboot {
        control.reboot();
    }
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
