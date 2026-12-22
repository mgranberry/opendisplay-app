//! Shared IP session runner (`serve_tcp_connection`), shared frame dispatcher
//! (`dispatch_frame`), and UDP single-peer ownership guard (`PeerOwnership`)
//! bridging OpenThread TCP/UDPv6 and Wi-Fi `embassy-net` directly into
//! [`od_device::SharedDevice`].

use embedded_io_async::{Read, Write};
use od_device::control::{
    dispatch_control_frame, ControlDispatchOutcome, DeviceControl, TransferTimings,
    TransferTransport,
};
use od_device::ota::{OtaAction, OtaReceiver, OtaSink};
use od_device::security::{
    seal_v1_reply_session, stream_encrypted_config_read, try_open_v1_command_session,
    DeviceAuthSession, DeviceSecurityConfig, EncryptedConfigReadError, V1UnwrapOutcome,
};
use od_device::storage::ConfigWriteReassembler;
use od_device::{DeviceError, DisplaySink, PipeLimits, SharedDevice};
use od_proto::generated::wire_constants as wire;

/// Default pipe negotiation ceilings for IP TCP sessions (`TCP_RX_BUF_LEN = 4096`),
/// shared by Thread TCPv6 and Wi-Fi TCPv4/v6 boards.
pub const DEFAULT_TCP_PIPE_LIMITS: PipeLimits = PipeLimits {
    max_window: 8,
    max_ack_every: 4,
    max_frame: wire::PIPE_MAX_FRAME as u16,
};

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

/// Per-upload timing accumulator for IP (Thread/Wi-Fi TCP & UDP) sessions,
/// reporting through the same [`TransferTimings`] / [`DeviceControl::on_transfer_timings`]
/// path as BLE.
#[derive(Clone, Copy, Debug)]
pub struct NetTransferTracker {
    transport: TransferTransport,
    active: bool,
    start_ms: u64,
    timings: TransferTimings,
}

impl NetTransferTracker {
    pub fn new(transport: TransferTransport) -> Self {
        Self {
            transport,
            active: false,
            start_ms: 0,
            timings: TransferTimings {
                transport,
                ..TransferTimings::default()
            },
        }
    }

    fn on_start(&mut self, start_ms: u64, init_ms: u64, frame_len: usize) {
        self.timings.reset();
        self.timings.transport = self.transport;
        self.timings.frames_rx = 1;
        self.timings.bytes_rx = frame_len.min(u32::MAX as usize) as u32;
        self.timings.begin_frame_us = init_ms.saturating_mul(1000);
        self.start_ms = start_ms;
        self.active = true;
    }

    fn on_frame(&mut self, frame_len: usize, reply: &[u8]) {
        if !self.active {
            return;
        }
        self.timings.frames_rx = self.timings.frames_rx.saturating_add(1);
        self.timings.bytes_rx = self
            .timings
            .bytes_rx
            .saturating_add(frame_len.min(u32::MAX as usize) as u32);
        if reply.len() >= 2 && reply[1] == wire::CMD_PIPE_WRITE_DATA as u8 {
            self.timings.sacks_tx = self.timings.sacks_tx.saturating_add(1);
        }
    }

    fn on_refresh<C: DeviceControl>(
        &mut self,
        before_refresh_ms: u64,
        after_refresh_ms: u64,
        ok: bool,
        control: &mut C,
    ) {
        if !self.active {
            return;
        }
        self.timings.transfer_us = before_refresh_ms
            .saturating_sub(self.start_ms)
            .saturating_mul(1000);
        self.timings.refresh_us = after_refresh_ms
            .saturating_sub(before_refresh_ms)
            .saturating_mul(1000);
        self.timings.total_us = after_refresh_ms
            .saturating_sub(self.start_ms)
            .saturating_mul(1000);
        self.timings.completed = ok;
        self.active = false;
        control.on_transfer_timings(&self.timings);
    }

    pub fn on_abort<C: DeviceControl>(&mut self, now_ms: u64, control: &mut C) {
        if !self.active {
            return;
        }
        self.timings.transfer_us = now_ms.saturating_sub(self.start_ms).saturating_mul(1000);
        self.timings.total_us = self.timings.transfer_us;
        self.timings.completed = false;
        self.active = false;
        control.on_transfer_timings(&self.timings);
    }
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
    auth: &mut DeviceAuthSession,
    cadence: &mut RadioCadence,
    tracker: &mut NetTransferTracker,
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
    let mut auth_buf = [0u8; 23];
    if let Some(n) = auth.dispatch_auth_frame(
        frame,
        t_rx,
        |dest| control.fill_auth_random(dest),
        &mut auth_buf,
    ) {
        send_reply(&auth_buf[..n])
            .await
            .map_err(TcpSessionError::Frame)?;
        return Ok(FrameOutcome::Continue);
    }
    let mut enc_plain = [0u8; 256];
    let mut enc_err = [0u8; 3];
    let mut encrypted_opcode: Option<u16> = None;
    let frame: &[u8] = match try_open_v1_command_session(
        auth,
        control.aes_engine(),
        frame,
        t_rx,
        &mut enc_plain,
        &mut enc_err,
    ) {
        V1UnwrapOutcome::Plaintext => frame,
        V1UnwrapOutcome::Decrypted { opcode, plain_len } => {
            encrypted_opcode = Some(opcode);
            &enc_plain[..plain_len]
        }
        V1UnwrapOutcome::Rejected { reply_len } => {
            send_reply(&enc_err[..reply_len])
                .await
                .map_err(TcpSessionError::Frame)?;
            return Ok(FrameOutcome::Continue);
        }
    };

    if encrypted_opcode.is_none() {
        let mut auth_reply = [0u8; 2];
        if let Some(n) = auth.check_frame_plaintext(frame, t_rx, &mut auth_reply) {
            send_reply(&auth_reply[..n])
                .await
                .map_err(TcpSessionError::Frame)?;
            return Ok(FrameOutcome::Continue);
        }
    }

    let mut sealed_reply = [0u8; 288];
    let mut deferred_plain = [0u8; 256];
    let mut deferred_len: Option<usize> = None;
    let flush_deferred = async |auth: &mut DeviceAuthSession,
                                control: &C,
                                deferred_len: &mut Option<usize>,
                                deferred_plain: &[u8; 256],
                                sealed_reply: &mut [u8; 288],
                                send_reply: &mut SendFn|
           -> Result<(), TcpSessionError<IoErr, D::Error>> {
        if let (Some(op), Some(len)) = (encrypted_opcode, deferred_len.take()) {
            let Some(n) = seal_v1_reply_session(
                auth,
                control.aes_engine(),
                op,
                &deferred_plain[..len],
                t_rx,
                sealed_reply,
            ) else {
                // Never fall back to unprotected plaintext for a protected request (A8).
                return Err(TcpSessionError::Device(DeviceError::FrameTooLarge));
            };
            return send_reply(&sealed_reply[..n])
                .await
                .map_err(TcpSessionError::Frame);
        }
        Ok(())
    };
    let stage_reply = async |reply: &[u8],
                             deferred_len: &mut Option<usize>,
                             deferred_plain: &mut [u8; 256],
                             send_reply: &mut SendFn|
           -> Result<(), TcpSessionError<IoErr, D::Error>> {
        if encrypted_opcode.is_some() {
            if reply.len() > deferred_plain.len() {
                // Never fall back to unprotected plaintext on overflow (A8).
                return Err(TcpSessionError::Device(DeviceError::FrameTooLarge));
            }
            deferred_plain[..reply.len()].copy_from_slice(reply);
            *deferred_len = Some(reply.len());
            return Ok(());
        }
        send_reply(reply).await.map_err(TcpSessionError::Frame)
    };

    // Stream encrypted multi-chunk CMD_CONFIG_READ replies chunk-by-chunk before
    // clearing the reboot flag (A9), via the shared transport-neutral helper.
    if let Some(op) = encrypted_opcode {
        if frame.len() == 2 && frame[0] == 0 && u32::from(frame[1]) == wire::CMD_CONFIG_READ {
            stream_encrypted_config_read(
                auth,
                control.aes_engine(),
                op,
                control.current_config(),
                usize::MAX,
                t_rx,
                &mut send_reply,
            )
            .await
            .map_err(|err| match err {
                EncryptedConfigReadError::CapacityOrSeal => {
                    TcpSessionError::Device(DeviceError::FrameTooLarge)
                }
                EncryptedConfigReadError::Send(io) => TcpSessionError::Frame(io),
            })?;
            control.clear_reboot_flag();
            cadence.on_activity(t_rx, false);
            return Ok(FrameOutcome::Continue);
        }
    }

    let mut ota_reply = [0u8; 32];
    if let Some(action) = od_device::ota::dispatch_ota_frame(
        frame,
        device,
        ota_rx,
        ota_sink,
        config_writer,
        config_scratch,
        control.allow_write(),
        &mut ota_reply,
    )
    .await
    {
        cadence.on_activity(t_rx, ota_rx.is_active());
        return match action {
            OtaAction::None => Ok(FrameOutcome::Continue),
            OtaAction::Reply(n) => {
                stage_reply(
                    &ota_reply[..n],
                    &mut deferred_len,
                    &mut deferred_plain,
                    &mut send_reply,
                )
                .await?;
                flush_deferred(
                    auth,
                    control,
                    &mut deferred_len,
                    &deferred_plain,
                    &mut sealed_reply,
                    &mut send_reply,
                )
                .await?;
                Ok(FrameOutcome::Continue)
            }
            OtaAction::RebootAfterReply(n) => {
                // Once staging succeeds and the DFU slot is marked updated, preserve
                // the reboot decision even if delivering the final IP reply fails (`T14`).
                let _ = stage_reply(
                    &ota_reply[..n],
                    &mut deferred_len,
                    &mut deferred_plain,
                    &mut send_reply,
                )
                .await;
                let _ = flush_deferred(
                    auth,
                    control,
                    &mut deferred_len,
                    &deferred_plain,
                    &mut sealed_reply,
                    &mut send_reply,
                )
                .await;
                Ok(FrameOutcome::Reboot)
            }
        };
    }

    struct SinkValidatedControl<'a, C, D> {
        control: &'a mut C,
        sink: &'a mut D,
    }
    impl<C: DeviceControl, D: DisplaySink> DeviceControl for SinkValidatedControl<'_, C, D> {
        fn ident(&self) -> od_device::control::DeviceIdentConfig {
            self.control.ident()
        }
        fn current_config(&self) -> &[u8] {
            self.control.current_config()
        }
        async fn commit_config(
            &mut self,
            blob: &[u8],
        ) -> Result<(), od_device::control::ControlCommitError> {
            if !self.sink.validate_config_commit(blob) {
                return Err(od_device::control::ControlCommitError::Failed);
            }
            self.control.commit_config(blob).await
        }
        fn allow_write(&self) -> bool {
            self.control.allow_write()
        }
        fn clear_reboot_flag(&mut self) {
            self.control.clear_reboot_flag();
        }
        fn msd_payload(&self) -> Option<[u8; 14]> {
            self.control.msd_payload()
        }
        fn temperature_c(&self) -> i8 {
            self.control.temperature_c()
        }
        fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
            self.control.fill_auth_random(dest)
        }
        fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
            self.control.aes_engine()
        }
        fn power_off(&mut self) -> bool {
            self.control.power_off()
        }
        fn reboot(&mut self) -> ! {
            self.control.reboot()
        }
    }
    let ctrl_outcome = {
        let mut validated_control = SinkValidatedControl { control, sink };
        dispatch_control_frame(
            frame,
            device.is_upload_active() || ota_rx.is_active(),
            &mut validated_control,
            config_writer,
            config_scratch,
            async |reply| {
                stage_reply(
                    reply,
                    &mut deferred_len,
                    &mut deferred_plain,
                    &mut send_reply,
                )
                .await
            },
        )
        .await?
    };
    flush_deferred(
        auth,
        control,
        &mut deferred_len,
        &deferred_plain,
        &mut sealed_reply,
        &mut send_reply,
    )
    .await?;

    match ctrl_outcome {
        ControlDispatchOutcome::Handled => {
            cadence.on_activity(t_rx, false);
            return Ok(FrameOutcome::Continue);
        }
        ControlDispatchOutcome::Close => return Ok(FrameOutcome::Close),
        ControlDispatchOutcome::Reboot => return Ok(FrameOutcome::Reboot),
        ControlDispatchOutcome::Unhandled => {}
    }

    if ota_rx.is_active() || (od_device::is_upload_start_frame(frame) && !control.allow_write()) {
        let nack = [wire::RESP_NACK as u8, frame.get(1).copied().unwrap_or(0)];
        stage_reply(
            &nack,
            &mut deferred_len,
            &mut deferred_plain,
            &mut send_reply,
        )
        .await?;
        flush_deferred(
            auth,
            control,
            &mut deferred_len,
            &deferred_plain,
            &mut sealed_reply,
            &mut send_reply,
        )
        .await?;
        return Ok(FrameOutcome::Continue);
    }

    if let Some(outcome) = device
        .dispatch_upload_start_with_sink(
            generation,
            frame,
            control.current_config(),
            control.temperature_c(),
            control.ident().display,
            false,
            config_scratch,
            chunk_buf,
            sink,
        )
        .await
        .map_err(TcpSessionError::Device)?
    {
        config_writer.reset();
        let active = device.is_upload_active();
        cadence.on_activity(t_rx, active);
        if active {
            let init_ms = now_ms().saturating_sub(t_rx);
            tracker.on_start(t_rx, init_ms, frame.len());
        }
        if !outcome.reply.response().is_empty() {
            stage_reply(
                outcome.reply.response(),
                &mut deferred_len,
                &mut deferred_plain,
                &mut send_reply,
            )
            .await?;
            flush_deferred(
                auth,
                control,
                &mut deferred_len,
                &deferred_plain,
                &mut sealed_reply,
                &mut send_reply,
            )
            .await?;
        }
        return Ok(FrameOutcome::Continue);
    }

    let reply = device
        .on_request_with_display_sink(generation, frame, chunk_buf, sink)
        .await
        .map_err(TcpSessionError::Device)?;

    cadence.on_activity(t_rx, device.is_upload_active());

    if reply.abort_pending {
        sink.abort().await;
        tracker.on_abort(now_ms(), control);
    }
    if reply.begin_frame_pending {
        let display = reply.active_display.unwrap_or(control.ident().display);
        let t_init0 = now_ms();
        sink.select_drive_mode(reply.drive_mode);
        sink.begin_frame(display, reply.partial_rect)
            .await
            .map_err(TcpSessionError::Sink)?;
        tracker.on_start(t_rx, now_ms().saturating_sub(t_init0), frame.len());
    } else if !reply.abort_pending {
        tracker.on_frame(frame.len(), reply.response());
    }

    if !reply.response().is_empty() {
        stage_reply(
            reply.response(),
            &mut deferred_len,
            &mut deferred_plain,
            &mut send_reply,
        )
        .await?;
        flush_deferred(
            auth,
            control,
            &mut deferred_len,
            &deferred_plain,
            &mut sealed_reply,
            &mut send_reply,
        )
        .await?;
    }

    if reply.refresh_pending {
        let t_before_refresh = now_ms();
        let ok = sink.refresh(reply.refresh_mode).await.is_ok();
        let t_after_refresh = now_ms();
        let done_reply = device
            .complete_refresh(generation, ok)
            .map_err(TcpSessionError::Device)?;
        if !done_reply.response().is_empty() {
            stage_reply(
                done_reply.response(),
                &mut deferred_len,
                &mut deferred_plain,
                &mut send_reply,
            )
            .await?;
            flush_deferred(
                auth,
                control,
                &mut deferred_len,
                &deferred_plain,
                &mut sealed_reply,
                &mut send_reply,
            )
            .await?;
        }
        tracker.on_refresh(t_before_refresh, t_after_refresh, ok, control);
        cadence.on_transfer_done(t_after_refresh);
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
    let mut auth =
        DeviceAuthSession::new(DeviceSecurityConfig::from_blob(control.current_config()));
    #[cfg(feature = "sec2-ecdh")]
    let mut sec2 = od_device::security::LiveSec2Session::new_from_control(control, 98);
    let mut tracker = NetTransferTracker::new(TransferTransport::Tcp);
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
            #[cfg(feature = "sec2-ecdh")]
            if od_device::security::is_sec2_frame(&rx_buf[..len]) {
                let busy =
                    device.is_upload_active() || ota_rx.is_active() || config_writer.is_active();
                let sec2_out = od_device::security::dispatch_sec2_transport_frame(
                    &mut sec2,
                    &rx_buf[..len],
                    100,
                    busy,
                    control,
                    config_scratch,
                    async |reply| write_frame(stream, reply).await,
                )
                .await
                .map_err(TcpSessionError::Frame)?;
                if matches!(
                    sec2_out,
                    od_device::security::LiveSec2Outcome::Claimed { .. }
                        | od_device::security::LiveSec2Outcome::Authenticated { .. }
                ) {
                    auth.mark_sec2_authenticated(t_rx);
                }
                cadence.on_activity(t_rx, false);
                continue;
            }
            #[cfg(feature = "sec2-ecdh")]
            let mut sec2_plain = [0u8; 256];
            #[cfg(feature = "sec2-ecdh")]
            let (dispatch_slice, sec2_sealed_mode) = if sec2.is_active() {
                match sec2.open_record(control.aes_engine(), &rx_buf[..len], &mut sec2_plain) {
                    od_device::security::Sec2UnwrapOutcome::Plaintext => (&rx_buf[..len], false),
                    od_device::security::Sec2UnwrapOutcome::Decrypted { plain_len } => {
                        (&sec2_plain[..plain_len], true)
                    }
                    od_device::security::Sec2UnwrapOutcome::Rejected { code, teardown } => {
                        let nack = [
                            wire::RESP_NACK as u8,
                            rx_buf.get(1).copied().unwrap_or(0),
                            code,
                        ];
                        let mut sealed_nack = [0u8; 32];
                        if let Some(sn) =
                            sec2.seal_reply(control.aes_engine(), &nack, &mut sealed_nack)
                        {
                            write_frame(stream, &sealed_nack[..sn])
                                .await
                                .map_err(TcpSessionError::Frame)?;
                        }
                        if teardown {
                            return Ok(());
                        }
                        cadence.on_activity(t_rx, false);
                        continue;
                    }
                }
            } else {
                (&rx_buf[..len], false)
            };
            #[cfg(not(feature = "sec2-ecdh"))]
            let dispatch_slice = &rx_buf[..len];

            let step = {
                #[cfg(feature = "sec2-ecdh")]
                let mut sec2_replies = [[0u8; 256]; 2];
                #[cfg(feature = "sec2-ecdh")]
                let mut sec2_reply_lens = [0usize; 2];
                #[cfg(feature = "sec2-ecdh")]
                let mut sec2_reply_count = 0usize;
                let step = dispatch_frame(
                    generation,
                    dispatch_slice,
                    t_rx,
                    device,
                    sink,
                    control,
                    ota_sink,
                    &mut config_writer,
                    &mut ota_rx,
                    &mut auth,
                    cadence,
                    &mut tracker,
                    chunk_buf,
                    config_scratch,
                    &mut now_ms,
                    async |reply| {
                        #[cfg(feature = "sec2-ecdh")]
                        if sec2_sealed_mode {
                            if sec2_reply_count >= sec2_replies.len()
                                || reply.len() > sec2_replies[0].len()
                            {
                                return Err(StreamFrameError::Frame(
                                    crate::framing::FrameError::FrameTooLarge {
                                        declared: reply.len(),
                                    },
                                ));
                            }
                            sec2_replies[sec2_reply_count][..reply.len()].copy_from_slice(reply);
                            sec2_reply_lens[sec2_reply_count] = reply.len();
                            sec2_reply_count += 1;
                            return Ok(());
                        }
                        write_frame(stream, reply).await
                    },
                )
                .await?;
                #[cfg(feature = "sec2-ecdh")]
                if sec2_sealed_mode {
                    let mut sec2_reply_buf = [0u8; 288];
                    for i in 0..sec2_reply_count {
                        let Some(sn) = sec2.seal_reply(
                            control.aes_engine(),
                            &sec2_replies[i][..sec2_reply_lens[i]],
                            &mut sec2_reply_buf,
                        ) else {
                            return Err(TcpSessionError::Device(DeviceError::FrameTooLarge));
                        };
                        write_frame(stream, &sec2_reply_buf[..sn])
                            .await
                            .map_err(TcpSessionError::Frame)?;
                    }
                }
                step
            };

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
    #[cfg(feature = "sec2-ecdh")]
    sec2.on_disconnect();
    if device.disconnect(generation) {
        sink.abort().await;
    }
    tracker.on_abort(now_ms(), control);
    cadence.on_disconnect();
    if pending_reboot {
        control.reboot();
    }
    outcome
}

/// Default inactivity timeout for connectionless UDP sessions (15 s).
pub const UDP_PEER_TIMEOUT_MS: u64 = 15_000;

/// Outcome of handling one incoming UDP datagram via [`UdpSession::handle_datagram`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UdpStep {
    /// Another peer owns the session; a busy NACK was sent to the rejected peer.
    Busy,
    /// Session finished cleanly or aborted; device ownership is released and radio can sleep.
    Idle,
    /// Multi-frame upload, OTA, or config write is still active; caller should keep active
    /// radio cadence and arm the inactivity deadline to `now + inactivity_timeout_ms`.
    Active,
    /// Config commit or OTA finalize succeeded; caller should wait briefly and reboot.
    Reboot,
}

/// Shared connectionless UDP session state machine (`OD-137` / `OD-158`) reused by
/// both Thread UDPv6 and Wi-Fi UDPv4 boards.
pub struct UdpSession<P: Copy + Eq> {
    owner: PeerOwnership<P>,
    ota_rx: OtaReceiver,
    gen_id: Option<u32>,
    auth: Option<DeviceAuthSession>,
    #[cfg(feature = "sec2-ecdh")]
    sec2: Option<od_device::security::LiveSec2Session>,
    tracker: NetTransferTracker,
    pipe_limits: PipeLimits,
}

impl<P: Copy + Eq> UdpSession<P> {
    pub fn new(inactivity_timeout_ms: u64, pipe_limits: PipeLimits) -> Self {
        Self {
            owner: PeerOwnership::new(inactivity_timeout_ms),
            ota_rx: OtaReceiver::default(),
            gen_id: None,
            auth: None,
            #[cfg(feature = "sec2-ecdh")]
            sec2: None,
            tracker: NetTransferTracker::new(TransferTransport::Udp),
            pipe_limits,
        }
    }

    pub const fn is_busy(&self) -> bool {
        self.owner.active_peer().is_some()
    }

    async fn abort_active<const CAPACITY: usize, D: DisplaySink, C: DeviceControl, O: OtaSink>(
        &mut self,
        now_ms: u64,
        device: &mut SharedDevice<CAPACITY>,
        sink: &mut D,
        control: &mut C,
        ota_sink: &mut O,
        cfg_writer: &mut ConfigWriteReassembler,
    ) {
        self.ota_rx.abort_if_active(ota_sink).await;
        cfg_writer.reset();
        self.auth = None;
        #[cfg(feature = "sec2-ecdh")]
        if let Some(mut s) = self.sec2.take() {
            s.on_disconnect();
        }
        if let Some(g) = self.gen_id.take() {
            if device.disconnect(g) {
                sink.abort().await;
            }
        }
        self.tracker.on_abort(now_ms, control);
    }

    /// Expires an inactive UDP session if `now_ms` has passed the inactivity timeout.
    /// Returns `true` when an active session was expired and torn down.
    pub async fn poll_expire<
        const CAPACITY: usize,
        D: DisplaySink,
        C: DeviceControl,
        O: OtaSink,
    >(
        &mut self,
        now_ms: u64,
        device: &mut SharedDevice<CAPACITY>,
        sink: &mut D,
        control: &mut C,
        ota_sink: &mut O,
        cfg_writer: &mut ConfigWriteReassembler,
    ) -> bool {
        if !self.owner.poll_expire(now_ms) {
            return false;
        }
        self.abort_active(now_ms, device, sink, control, ota_sink, cfg_writer)
            .await;
        true
    }

    /// Unconditionally expires the current UDP session (called when the external
    /// inactivity timer fires).
    pub async fn expire_now<const CAPACITY: usize, D: DisplaySink, C: DeviceControl, O: OtaSink>(
        &mut self,
        now_ms: u64,
        device: &mut SharedDevice<CAPACITY>,
        sink: &mut D,
        control: &mut C,
        ota_sink: &mut O,
        cfg_writer: &mut ConfigWriteReassembler,
    ) {
        self.abort_active(now_ms, device, sink, control, ota_sink, cfg_writer)
            .await;
        if let Some(peer) = self.owner.active_peer() {
            self.owner.release(peer);
        }
    }

    /// Processes a single incoming UDP datagram from `peer` at `now_ms`.
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_datagram<
        const CAPACITY: usize,
        D: DisplaySink,
        C: DeviceControl,
        O: OtaSink,
        IoErr,
        SendFn,
    >(
        &mut self,
        peer: P,
        frame: &[u8],
        t_rx: u64,
        device: &mut SharedDevice<CAPACITY>,
        sink: &mut D,
        control: &mut C,
        ota_sink: &mut O,
        cfg_writer: &mut ConfigWriteReassembler,
        cadence: &mut RadioCadence,
        chunk_buf: &mut [u8],
        config_scratch: &mut [u8],
        now_ms: impl FnMut() -> u64,
        mut send_reply: SendFn,
    ) -> UdpStep
    where
        SendFn: core::ops::AsyncFnMut(&[u8]) -> Result<(), StreamFrameError<IoErr>>,
    {
        let _ = self
            .poll_expire(t_rx, device, sink, control, ota_sink, cfg_writer)
            .await;
        if self.owner.admit(peer, t_rx) == PeerDecision::Busy {
            // Only send a busy NACK for well-formed 2-byte OpenDisplay command
            // envelopes (`0x00 <op_lo>`); ignore malformed/short datagrams and
            // emit a 3-byte OTA busy error reply for OTA opcodes (`0x00A0..0x00A3`).
            if frame.len() >= 2 && frame[0] == 0x00 {
                let op = frame[1];
                if od_ota::wire::is_ota_command_frame(frame) {
                    let mut nack = [0u8; 3];
                    if let Ok(n) = od_ota::wire::encode_error_reply(
                        op,
                        od_ota::wire::OtaErrorCode::Busy,
                        &mut nack,
                    ) {
                        let _ = send_reply(&nack[..n]).await;
                    }
                } else {
                    let _ = send_reply(&[wire::RESP_NACK as u8, op]).await;
                }
            }
            return UdpStep::Busy;
        }
        let gen_id = match self.gen_id {
            Some(g) => g,
            None => {
                let _ = device.set_pipe_limits(self.pipe_limits);
                match device.connect() {
                    Ok(g) => {
                        self.gen_id = Some(g);
                        g
                    }
                    Err(_) => {
                        self.owner.release(peer);
                        return UdpStep::Idle;
                    }
                }
            }
        };
        let auth = self.auth.get_or_insert_with(|| {
            DeviceAuthSession::new(DeviceSecurityConfig::from_blob(control.current_config()))
        });
        #[cfg(feature = "sec2-ecdh")]
        if od_device::security::is_sec2_frame(frame) {
            let sec2 = self.sec2.get_or_insert_with(|| {
                od_device::security::LiveSec2Session::new_from_control(control, 100)
            });
            let busy =
                device.is_upload_active() || self.ota_rx.is_active() || cfg_writer.is_active();
            if let Ok(sec2_out) = od_device::security::dispatch_sec2_transport_frame(
                sec2,
                frame,
                100,
                busy,
                control,
                config_scratch,
                send_reply,
            )
            .await
            {
                if matches!(
                    sec2_out,
                    od_device::security::LiveSec2Outcome::Claimed { .. }
                        | od_device::security::LiveSec2Outcome::Authenticated { .. }
                ) {
                    auth.mark_sec2_authenticated(t_rx);
                }
            }
            cadence.on_activity(t_rx, false);
            return UdpStep::Active;
        }
        #[cfg(feature = "sec2-ecdh")]
        let mut sec2_plain = [0u8; 256];
        #[cfg(feature = "sec2-ecdh")]
        let (dispatch_slice, sec2_sealed_mode) = if let Some(sec2) = self.sec2.as_mut() {
            if sec2.is_active() {
                match sec2.open_record(control.aes_engine(), frame, &mut sec2_plain) {
                    od_device::security::Sec2UnwrapOutcome::Plaintext => (frame, false),
                    od_device::security::Sec2UnwrapOutcome::Decrypted { plain_len } => {
                        (&sec2_plain[..plain_len], true)
                    }
                    od_device::security::Sec2UnwrapOutcome::Rejected { code, teardown } => {
                        let nack = [
                            wire::RESP_NACK as u8,
                            frame.get(1).copied().unwrap_or(0),
                            code,
                        ];
                        let mut sealed_nack = [0u8; 32];
                        if let Some(sn) =
                            sec2.seal_reply(control.aes_engine(), &nack, &mut sealed_nack)
                        {
                            let _ = send_reply(&sealed_nack[..sn]).await;
                        }
                        if teardown {
                            self.abort_active(t_rx, device, sink, control, ota_sink, cfg_writer)
                                .await;
                            self.owner.release(peer);
                            return UdpStep::Idle;
                        }
                        cadence.on_activity(t_rx, false);
                        return UdpStep::Active;
                    }
                }
            } else {
                (frame, false)
            }
        } else {
            (frame, false)
        };
        #[cfg(not(feature = "sec2-ecdh"))]
        let dispatch_slice = frame;

        #[cfg(feature = "sec2-ecdh")]
        let mut udp_sec2_replies = [[0u8; 256]; 2];
        #[cfg(feature = "sec2-ecdh")]
        let mut udp_sec2_lens = [0usize; 2];
        #[cfg(feature = "sec2-ecdh")]
        let mut udp_sec2_count = 0usize;
        let step = dispatch_frame(
            gen_id,
            dispatch_slice,
            t_rx,
            device,
            sink,
            control,
            ota_sink,
            cfg_writer,
            &mut self.ota_rx,
            auth,
            cadence,
            &mut self.tracker,
            chunk_buf,
            config_scratch,
            now_ms,
            async |reply| {
                #[cfg(feature = "sec2-ecdh")]
                if sec2_sealed_mode {
                    if udp_sec2_count >= udp_sec2_replies.len()
                        || reply.len() > udp_sec2_replies[0].len()
                    {
                        return Err(StreamFrameError::Frame(
                            crate::framing::FrameError::FrameTooLarge {
                                declared: reply.len(),
                            },
                        ));
                    }
                    udp_sec2_replies[udp_sec2_count][..reply.len()].copy_from_slice(reply);
                    udp_sec2_lens[udp_sec2_count] = reply.len();
                    udp_sec2_count += 1;
                    return Ok(());
                }
                send_reply(reply).await
            },
        )
        .await;
        #[cfg(feature = "sec2-ecdh")]
        if sec2_sealed_mode && step.is_ok() {
            if let Some(sec2) = self.sec2.as_mut() {
                let mut sec2_reply_buf = [0u8; 288];
                for i in 0..udp_sec2_count {
                    let Some(sn) = sec2.seal_reply(
                        control.aes_engine(),
                        &udp_sec2_replies[i][..udp_sec2_lens[i]],
                        &mut sec2_reply_buf,
                    ) else {
                        self.abort_active(t_rx, device, sink, control, ota_sink, cfg_writer)
                            .await;
                        self.owner.release(peer);
                        return UdpStep::Idle;
                    };
                    let _ = send_reply(&sec2_reply_buf[..sn]).await;
                }
            }
        }
        match step {
            Ok(FrameOutcome::Continue) => {
                let auth_active = self.auth.as_mut().is_some_and(|a| a.is_active(t_rx));
                #[cfg(feature = "sec2-ecdh")]
                let sec2_active = self.sec2.as_ref().is_some_and(|s| s.is_active());
                #[cfg(not(feature = "sec2-ecdh"))]
                let sec2_active = false;
                let busy = device.is_upload_active()
                    || self.ota_rx.is_active()
                    || cfg_writer.is_active()
                    || auth_active
                    || sec2_active;
                if !busy {
                    // Retire auth state together with peer ownership so lifetimes stay coupled (A2).
                    self.auth = None;
                    #[cfg(feature = "sec2-ecdh")]
                    if let Some(mut s) = self.sec2.take() {
                        s.on_disconnect();
                    }
                    cfg_writer.reset();
                    if let Some(g) = self.gen_id.take() {
                        let _ = device.disconnect(g);
                    }
                    self.owner.release(peer);
                    UdpStep::Idle
                } else {
                    UdpStep::Active
                }
            }
            Ok(FrameOutcome::Close) | Err(_) => {
                self.abort_active(t_rx, device, sink, control, ota_sink, cfg_writer)
                    .await;
                self.owner.release(peer);
                UdpStep::Idle
            }
            Ok(FrameOutcome::Reboot) => UdpStep::Reboot,
        }
    }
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
