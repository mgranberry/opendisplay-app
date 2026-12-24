//! Shared IP TCP session runner (`serve_tcp_connection`) and frame dispatcher
//! (`dispatch_frame`) bridging OpenThread `TCPlp` and Wi-Fi `embassy-net`
//! directly into [`od_device::SharedDevice`].

use embedded_io_async::{Read, Write};
use od_device::command_dispatch::{
    finalize_ota_action, guard_busy_upload_frame, CommandOutcome, TransferScratch,
};
use od_device::control::{
    dispatch_control_frame, DeviceControl, TransferTimings, TransferTransport,
};
use od_device::ota::{OtaAction, OtaReceiver, OtaSink};
use od_device::security::{
    ConnectionIngress, ConnectionSecurity, EncryptedConfigReadError, SealedReplyStaging,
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

use crate::cadence::{RadioCadence, RadioEnergyController};
use crate::framing::{read_frame, write_frame, StreamFrameError};

#[derive(Debug)]
pub enum TcpSessionError<IoErr, SinkErr> {
    Frame(StreamFrameError<IoErr>),
    Device(DeviceError),
    Sink(SinkErr),
}

/// Outcome of dispatching one OpenDisplay TCP frame.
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

/// Per-upload timing accumulator for IP (Thread/Wi-Fi TCP) sessions,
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
    sec: &mut ConnectionSecurity,
    cadence: &mut RadioCadence,
    tracker: &mut NetTransferTracker,
    chunk_buf: &mut [u8],
    config_scratch: &mut [u8],
    now_ms: impl FnMut() -> u64,
    send_reply: SendFn,
) -> Result<FrameOutcome, TcpSessionError<IoErr, D::Error>>
where
    D: DisplaySink,
    C: DeviceControl,
    O: OtaSink,
    SendFn: core::ops::AsyncFnMut(&[u8]) -> Result<(), StreamFrameError<IoErr>>,
{
    let mut noop_energy = ();
    dispatch_frame_with_energy(
        generation,
        frame,
        t_rx,
        device,
        sink,
        control,
        ota_sink,
        config_writer,
        ota_rx,
        sec,
        cadence,
        &mut noop_energy,
        tracker,
        chunk_buf,
        config_scratch,
        now_ms,
        send_reply,
    )
    .await
}

/// Dispatches one decoded frame with an explicit [`RadioEnergyController`]
/// wakelock so high-energy radio state can be dropped before blocking display
/// refreshes without coupling radio power policy into [`DisplaySink`].
#[allow(clippy::too_many_arguments)]
pub async fn dispatch_frame_with_energy<const CAPACITY: usize, D, C, O, E, IoErr, SendFn>(
    generation: u32,
    frame: &[u8],
    t_rx: u64,
    device: &mut SharedDevice<CAPACITY>,
    sink: &mut D,
    control: &mut C,
    ota_sink: &mut O,
    config_writer: &mut ConfigWriteReassembler,
    ota_rx: &mut OtaReceiver,
    sec: &mut ConnectionSecurity,
    cadence: &mut RadioCadence,
    energy: &mut E,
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
    E: RadioEnergyController,
    SendFn: core::ops::AsyncFnMut(&[u8]) -> Result<(), StreamFrameError<IoErr>>,
{
    let busy = device.is_upload_active() || ota_rx.is_active() || config_writer.is_active();
    let mut enc_plain = [0u8; 256];
    let (frame, protection) = match sec
        .handle_ingress(
            frame,
            t_rx,
            busy,
            control,
            config_scratch,
            &mut enc_plain,
            &mut send_reply,
        )
        .await
        .map_err(TcpSessionError::Frame)?
    {
        ConnectionIngress::Consumed => {
            cadence.on_activity(t_rx, false);
            return Ok(FrameOutcome::Continue);
        }
        ConnectionIngress::Teardown => return Ok(FrameOutcome::Close),
        ConnectionIngress::Forward { slice, protection } => (slice, protection),
    };

    // Unified multi-chunk CMD_CONFIG_READ streaming across Plain, V1, and Sec2 (`OD-169`).
    match sec
        .try_stream_config_read(
            protection,
            usize::MAX,
            frame,
            t_rx,
            control,
            &mut send_reply,
        )
        .await
    {
        Ok(Some(_chunks)) => {
            cadence.on_activity(t_rx, false);
            return Ok(FrameOutcome::Continue);
        }
        Ok(None) => {}
        Err(EncryptedConfigReadError::CapacityOrSeal) => {
            return Err(TcpSessionError::Device(DeviceError::FrameTooLarge));
        }
        Err(EncryptedConfigReadError::Send(io)) => {
            return Err(TcpSessionError::Frame(io));
        }
    }

    let mut staged = SealedReplyStaging::new();
    let flush_staged = async |sec: &mut ConnectionSecurity,
                              control: &C,
                              staged: &mut SealedReplyStaging,
                              send_reply: &mut SendFn|
           -> Result<(), TcpSessionError<IoErr, D::Error>> {
        if protection.is_protected() {
            let res = staged
                .flush_protected(
                    sec,
                    od_device::control::BoardCrypto::aes_engine(control.board_crypto()),
                    protection,
                    t_rx,
                    send_reply,
                )
                .await;
            *staged = SealedReplyStaging::new();
            res.map_err(|err| match err {
                EncryptedConfigReadError::CapacityOrSeal => {
                    TcpSessionError::Device(DeviceError::FrameTooLarge)
                }
                EncryptedConfigReadError::Send(io) => TcpSessionError::Frame(io),
            })?;
        }
        Ok(())
    };
    let stage_reply = async |reply: &[u8],
                             staged: &mut SealedReplyStaging,
                             send_reply: &mut SendFn|
           -> Result<(), TcpSessionError<IoErr, D::Error>> {
        if protection.is_protected() {
            if !staged.push(reply) {
                // Never fall back to unprotected plaintext on overflow (A8).
                return Err(TcpSessionError::Device(DeviceError::FrameTooLarge));
            }
            return Ok(());
        }
        send_reply(reply).await.map_err(TcpSessionError::Frame)
    };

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
        let send_res = match action {
            OtaAction::None => Ok(()),
            OtaAction::Reply(n) | OtaAction::RebootAfterReply(n) => {
                match stage_reply(&ota_reply[..n], &mut staged, &mut send_reply).await {
                    Ok(()) => flush_staged(sec, control, &mut staged, &mut send_reply).await,
                    Err(e) => Err(e),
                }
            }
        };
        return match finalize_ota_action(action, send_res)? {
            CommandOutcome::Silence
            | CommandOutcome::SingleReply { .. }
            | CommandOutcome::StreamedConfigRead { .. }
            | CommandOutcome::Unhandled => Ok(FrameOutcome::Continue),
            CommandOutcome::Close => Ok(FrameOutcome::Close),
            CommandOutcome::CommittedReboot(ob) => {
                let _ = ob.into_reason();
                Ok(FrameOutcome::Reboot)
            }
        };
    }

    struct SinkValidatedControl<'a, C, D> {
        control: &'a mut C,
        sink: &'a mut D,
    }
    impl<C: DeviceControl, D: DisplaySink> DeviceControl for SinkValidatedControl<'_, C, D> {
        type Crypto = C::Crypto;

        fn board_crypto(&self) -> &Self::Crypto {
            self.control.board_crypto()
        }

        fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
            self.control.board_crypto_mut()
        }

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
        fn power_off(&mut self) -> bool {
            self.control.power_off()
        }
        fn reboot(&mut self) -> ! {
            self.control.reboot()
        }
    }
    let ctrl_outcome = {
        let mut validated_control = SinkValidatedControl { control, sink };
        let mut scratch = TransferScratch::new(config_scratch);
        dispatch_control_frame(
            frame,
            device.is_upload_active() || ota_rx.is_active(),
            &mut validated_control,
            config_writer,
            &mut scratch,
            async |reply| stage_reply(reply, &mut staged, &mut send_reply).await,
        )
        .await?
    };
    let flush_res = flush_staged(sec, control, &mut staged, &mut send_reply).await;
    match ctrl_outcome {
        CommandOutcome::CommittedReboot(ob) => {
            // Preserve committed reboot obligation even if flushing the final reply failed.
            let _ = flush_res;
            let _ = ob.into_reason();
            return Ok(FrameOutcome::Reboot);
        }
        CommandOutcome::Silence
        | CommandOutcome::SingleReply { .. }
        | CommandOutcome::StreamedConfigRead { .. } => {
            flush_res?;
            cadence.on_activity(t_rx, false);
            return Ok(FrameOutcome::Continue);
        }
        CommandOutcome::Close => {
            flush_res?;
            return Ok(FrameOutcome::Close);
        }
        CommandOutcome::Unhandled => {
            flush_res?;
        }
    }

    let mut busy_nack = [0u8; 4];
    if let Some(n) = guard_busy_upload_frame(
        frame,
        ota_rx.is_active(),
        control.allow_write(),
        &mut busy_nack,
    ) {
        stage_reply(&busy_nack[..n], &mut staged, &mut send_reply).await?;
        flush_staged(sec, control, &mut staged, &mut send_reply).await?;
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
            stage_reply(outcome.reply.response(), &mut staged, &mut send_reply).await?;
            flush_staged(sec, control, &mut staged, &mut send_reply).await?;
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
        stage_reply(reply.response(), &mut staged, &mut send_reply).await?;
        flush_staged(sec, control, &mut staged, &mut send_reply).await?;
    }

    if reply.refresh_pending {
        let t_before_refresh = now_ms();
        cadence.on_refresh_start();
        energy.set_high_energy(false);
        let ok = sink.refresh(reply.refresh_mode).await.is_ok();
        let t_after_refresh = now_ms();
        let done_reply = device
            .complete_refresh(generation, ok)
            .map_err(TcpSessionError::Device)?;
        if !done_reply.response().is_empty() {
            stage_reply(done_reply.response(), &mut staged, &mut send_reply).await?;
            flush_staged(sec, control, &mut staged, &mut send_reply).await?;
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
    now_ms: ClockFn,
) -> Result<(), TcpSessionError<S::Error, D::Error>>
where
    S: Read + Write,
    D: DisplaySink,
    C: DeviceControl,
    O: OtaSink,
    ClockFn: FnMut() -> u64,
{
    let mut noop_energy = ();
    serve_tcp_connection_with_energy(
        stream,
        device,
        sink,
        control,
        ota_sink,
        cadence,
        &mut noop_energy,
        rx_buf,
        chunk_buf,
        config_scratch,
        now_ms,
    )
    .await
}

/// Runs one OpenDisplay-over-TCP connection with an explicit
/// [`RadioEnergyController`] wakelock owner so the transport can drop out of
/// high-energy RX mode before blocking display refreshes and on disconnect.
#[allow(clippy::too_many_arguments)]
pub async fn serve_tcp_connection_with_energy<const CAPACITY: usize, S, D, C, O, E, ClockFn>(
    stream: &mut S,
    device: &mut SharedDevice<CAPACITY>,
    sink: &mut D,
    control: &mut C,
    ota_sink: &mut O,
    cadence: &mut RadioCadence,
    energy: &mut E,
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
    E: RadioEnergyController,
    ClockFn: FnMut() -> u64,
{
    let generation = device.connect().map_err(TcpSessionError::Device)?;
    let mut config_writer = ConfigWriteReassembler::new();
    let mut ota_rx = OtaReceiver::default();
    let mut sec = ConnectionSecurity::new_from_control(control, 100);
    let mut tracker = NetTransferTracker::new(TransferTransport::Tcp);
    let mut pending_reboot = false;

    energy.set_high_energy(true);

    let outcome: Result<(), TcpSessionError<S::Error, D::Error>> = async {
        loop {
            let Some(len) = read_frame(stream, rx_buf)
                .await
                .map_err(TcpSessionError::Frame)?
            else {
                return Ok(());
            };

            let t_rx = now_ms();
            energy.set_high_energy(true);
            let step = dispatch_frame_with_energy(
                generation,
                &rx_buf[..len],
                t_rx,
                device,
                sink,
                control,
                ota_sink,
                &mut config_writer,
                &mut ota_rx,
                &mut sec,
                cadence,
                energy,
                &mut tracker,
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
    sec.on_disconnect();
    if device.disconnect(generation) {
        sink.abort().await;
    }
    tracker.on_abort(now_ms(), control);
    cadence.on_disconnect();
    energy.set_high_energy(false);
    if pending_reboot {
        control.reboot();
    }
    outcome
}
