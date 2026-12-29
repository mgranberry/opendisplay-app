//! Shared IP TCP session runner (`serve_tcp_connection`) and frame dispatcher
//! (`dispatch_frame`) bridging OpenThread `TCPlp` and Wi-Fi `embassy-net`
//! directly into [`od_device::SharedDevice`].

use embedded_io_async::{Read, Write};
use od_device::command_dispatch::{
    finalize_ota_action, guard_busy_upload_frame, CommandOutcome, RebootReason, TransferScratch,
};
use od_device::control::{
    dispatch_control_frame, DeviceControl, TransferTimings, TransferTransport,
};
use od_device::ota::{OtaAction, OtaReceiver, OtaSink};
use od_device::security::{
    ConnectionIngress, ConnectionSecurity, EncryptedConfigReadError, SealedReplyStaging,
};
use od_device::storage::ConfigWriteReassembler;
use od_device::{DeviceError, DisplaySink, PipeLimits, RefreshOutcome, SharedDevice};
use od_proto::generated::wire_constants as wire;

/// Default pipe negotiation ceilings for IP TCP sessions (`TCP_RX_BUF_LEN = 4096`),
/// shared by Thread TCPv6 and Wi-Fi TCPv4/v6 boards.
pub const DEFAULT_TCP_PIPE_LIMITS: PipeLimits = PipeLimits {
    max_window: 8,
    max_ack_every: 4,
    max_frame: wire::PIPE_MAX_FRAME as u16,
};

use crate::cadence::{RadioCadence, RadioEnergyController};
use crate::framing::{read_frame_after_first_byte, write_frame, StreamFrameError};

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
    /// Close current connection cleanly (e.g., `CMD_POWER_OFF` / `CMD_DEEP_SLEEP` accepted).
    Close,
    /// Close current connection cleanly and reboot the device (`CMD_REBOOT`,
    /// committed `CMD_CONFIG_WRITE`, `CMD_CONFIG_CLEAR`, or finished OTA).
    Reboot,
    /// Close current connection cleanly and reset into DFU/UF2 bootloader (`CMD_ENTER_DFU`).
    EnterDfu,
}

/// Per-upload timing accumulator for IP (Thread/Wi-Fi TCP) sessions,
/// reporting through the same [`TransferTimings`] / [`DeviceControl::on_transfer_timings`]
/// path as BLE.
#[derive(Clone, Copy, Debug)]
pub struct NetTransferTracker {
    start_ms: u64,
    timings: TransferTimings,
    transport: TransferTransport,
    active: bool,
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
        self.timings.begin_frame_us = init_ms.saturating_mul(1000).min(u64::from(u32::MAX)) as u32;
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
            .saturating_mul(1000)
            .min(u64::from(u32::MAX)) as u32;
        self.timings.refresh_us = after_refresh_ms
            .saturating_sub(before_refresh_ms)
            .saturating_mul(1000)
            .min(u64::from(u32::MAX)) as u32;
        self.timings.total_us = after_refresh_ms
            .saturating_sub(self.start_ms)
            .saturating_mul(1000)
            .min(u64::from(u32::MAX)) as u32;
        self.timings.completed = ok;
        self.active = false;
        control.on_transfer_timings(&self.timings);
    }

    pub fn on_abort<C: DeviceControl>(&mut self, now_ms: u64, control: &mut C) {
        if !self.active {
            return;
        }
        self.timings.transfer_us = now_ms
            .saturating_sub(self.start_ms)
            .saturating_mul(1000)
            .min(u64::from(u32::MAX)) as u32;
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

    async fn clear_config(
        &mut self,
        scratch: &mut [u8],
    ) -> Result<(), od_device::control::ControlCommitError> {
        self.control.clear_config(scratch).await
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

    fn deep_sleep(
        &mut self,
        req: od_device::control::DeepSleepRequest,
    ) -> Result<od_device::control::DeepSleepAck, od_device::control::DeepSleepError> {
        self.control.deep_sleep(req)
    }

    fn supports_dfu(&self) -> bool {
        self.control.supports_dfu()
    }

    fn enter_dfu(&mut self) -> ! {
        self.control.enter_dfu()
    }

    fn led_activate(
        &mut self,
        instance: u8,
        pattern: od_proto::lifecycle::LedFlashPattern,
    ) -> od_device::control::FeedbackOutcome {
        self.control.led_activate(instance, pattern)
    }

    fn led_stop(&mut self, instance: u8) -> od_device::control::FeedbackOutcome {
        self.control.led_stop(instance)
    }

    fn buzzer_play(
        &mut self,
        instance: u8,
        outer_repeats: u8,
        patterns: &[u8],
    ) -> od_device::control::FeedbackOutcome {
        self.control.buzzer_play(instance, outer_repeats, patterns)
    }

    fn reboot(&mut self) -> ! {
        self.control.reboot()
    }
}

async fn stage_protected_reply<IoErr, SinkErr, SendFn>(
    reply: &[u8],
    protection: od_device::security::ReplyProtection,
    staged: &mut SealedReplyStaging,
    send_reply: &mut SendFn,
) -> Result<(), TcpSessionError<IoErr, SinkErr>>
where
    SendFn: core::ops::AsyncFnMut(&[u8]) -> Result<(), StreamFrameError<IoErr>>,
{
    if protection.is_protected() {
        if !staged.push(reply) {
            // Never fall back to unprotected plaintext on overflow (A8).
            return Err(TcpSessionError::Device(DeviceError::FrameTooLarge));
        }
        return Ok(());
    }
    send_reply(reply).await.map_err(TcpSessionError::Frame)
}

async fn flush_protected_reply<C, IoErr, SinkErr, SendFn>(
    sec: &mut ConnectionSecurity,
    control: &C,
    protection: od_device::security::ReplyProtection,
    t_rx: u64,
    staged: &mut SealedReplyStaging,
    send_reply: &mut SendFn,
) -> Result<(), TcpSessionError<IoErr, SinkErr>>
where
    C: DeviceControl,
    SendFn: core::ops::AsyncFnMut(&[u8]) -> Result<(), StreamFrameError<IoErr>>,
{
    if !protection.is_protected() {
        return Ok(());
    }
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
    })
}

async fn send_staged_reply<C, IoErr, SinkErr, SendFn>(
    reply: &[u8],
    sec: &mut ConnectionSecurity,
    control: &C,
    protection: od_device::security::ReplyProtection,
    t_rx: u64,
    staged: &mut SealedReplyStaging,
    send_reply: &mut SendFn,
) -> Result<(), TcpSessionError<IoErr, SinkErr>>
where
    C: DeviceControl,
    SendFn: core::ops::AsyncFnMut(&[u8]) -> Result<(), StreamFrameError<IoErr>>,
{
    stage_protected_reply(reply, protection, staged, send_reply).await?;
    flush_protected_reply(sec, control, protection, t_rx, staged, send_reply).await
}

#[allow(clippy::too_many_arguments)]
async fn try_dispatch_ota_phase<const CAPACITY: usize, D, C, O, IoErr, SendFn>(
    frame: &[u8],
    t_rx: u64,
    protection: od_device::security::ReplyProtection,
    device: &mut SharedDevice<CAPACITY>,
    control: &C,
    ota_sink: &mut O,
    config_writer: &mut ConfigWriteReassembler,
    ota_rx: &mut OtaReceiver,
    sec: &mut ConnectionSecurity,
    cadence: &mut RadioCadence,
    config_scratch: &mut [u8],
    staged: &mut SealedReplyStaging,
    send_reply: &mut SendFn,
) -> Result<Option<FrameOutcome>, TcpSessionError<IoErr, D::Error>>
where
    D: DisplaySink,
    C: DeviceControl,
    O: OtaSink,
    SendFn: core::ops::AsyncFnMut(&[u8]) -> Result<(), StreamFrameError<IoErr>>,
{
    let mut ota_reply = [0u8; 32];
    let Some(action) = od_device::ota::dispatch_ota_frame(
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
    else {
        return Ok(None);
    };

    cadence.on_activity(t_rx, ota_rx.is_active());
    let send_res = match action {
        OtaAction::None => Ok(()),
        OtaAction::Reply(n) | OtaAction::RebootAfterReply(n) => {
            send_staged_reply(
                &ota_reply[..n],
                sec,
                control,
                protection,
                t_rx,
                staged,
                send_reply,
            )
            .await
        }
    };
    let outcome = match finalize_ota_action(action, send_res)? {
        CommandOutcome::Silence
        | CommandOutcome::SingleReply { .. }
        | CommandOutcome::StreamedConfigRead { .. }
        | CommandOutcome::Unhandled => FrameOutcome::Continue,
        CommandOutcome::Close => FrameOutcome::Close,
        CommandOutcome::CommittedReboot(ob) => {
            let _ = ob.into_reason();
            FrameOutcome::Reboot
        }
    };
    Ok(Some(outcome))
}

#[allow(clippy::too_many_arguments)]
async fn try_dispatch_control_phase<const CAPACITY: usize, D, C, IoErr, SendFn>(
    frame: &[u8],
    t_rx: u64,
    busy: bool,
    protection: od_device::security::ReplyProtection,
    device: &mut SharedDevice<CAPACITY>,
    sink: &mut D,
    control: &mut C,
    config_writer: &mut ConfigWriteReassembler,
    sec: &mut ConnectionSecurity,
    cadence: &mut RadioCadence,
    config_scratch: &mut [u8],
    staged: &mut SealedReplyStaging,
    send_reply: &mut SendFn,
) -> Result<Option<FrameOutcome>, TcpSessionError<IoErr, D::Error>>
where
    D: DisplaySink,
    C: DeviceControl,
    SendFn: core::ops::AsyncFnMut(&[u8]) -> Result<(), StreamFrameError<IoErr>>,
{
    let ctrl_outcome = {
        let mut validated_control = SinkValidatedControl { control, sink };
        let mut scratch = TransferScratch::new(config_scratch);
        dispatch_control_frame(
            frame,
            busy,
            &mut validated_control,
            config_writer,
            &mut scratch,
            async |reply| stage_protected_reply(reply, protection, staged, send_reply).await,
        )
        .await?
    };
    let flush_res = flush_protected_reply(sec, control, protection, t_rx, staged, send_reply).await;
    match ctrl_outcome {
        CommandOutcome::CommittedReboot(ob) => {
            // Preserve committed reboot obligation even if flushing the final reply failed.
            let _ = flush_res;
            match ob.into_reason() {
                RebootReason::EnterDfu => Ok(Some(FrameOutcome::EnterDfu)),
                RebootReason::ConfigCleared => {
                    device.invalidate_baseline();
                    Ok(Some(FrameOutcome::Reboot))
                }
                RebootReason::OtaCommitted
                | RebootReason::ConfigCommitted
                | RebootReason::ExplicitCommand => Ok(Some(FrameOutcome::Reboot)),
            }
        }
        CommandOutcome::Silence
        | CommandOutcome::SingleReply { .. }
        | CommandOutcome::StreamedConfigRead { .. } => {
            flush_res?;
            cadence.on_activity(t_rx, false);
            Ok(Some(FrameOutcome::Continue))
        }
        CommandOutcome::Close => {
            flush_res?;
            Ok(Some(FrameOutcome::Close))
        }
        CommandOutcome::Unhandled => {
            flush_res?;
            Ok(None)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn try_dispatch_upload_start_phase<const CAPACITY: usize, D, C, IoErr, SendFn>(
    generation: u32,
    frame: &[u8],
    t_rx: u64,
    protection: od_device::security::ReplyProtection,
    device: &mut SharedDevice<CAPACITY>,
    sink: &mut D,
    control: &C,
    config_writer: &mut ConfigWriteReassembler,
    sec: &mut ConnectionSecurity,
    cadence: &mut RadioCadence,
    tracker: &mut NetTransferTracker,
    chunk_buf: &mut [u8],
    config_scratch: &mut [u8],
    staged: &mut SealedReplyStaging,
    now_ms: &mut impl FnMut() -> u64,
    send_reply: &mut SendFn,
) -> Result<Option<FrameOutcome>, TcpSessionError<IoErr, D::Error>>
where
    D: DisplaySink,
    C: DeviceControl,
    SendFn: core::ops::AsyncFnMut(&[u8]) -> Result<(), StreamFrameError<IoErr>>,
{
    let Some(outcome) = device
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
    else {
        return Ok(None);
    };

    config_writer.reset();
    let active = device.is_upload_active();
    cadence.on_activity(t_rx, active);
    if active {
        let init_ms = now_ms().saturating_sub(t_rx);
        tracker.on_start(t_rx, init_ms, frame.len());
    }
    if !outcome.reply.response().is_empty() {
        send_staged_reply(
            outcome.reply.response(),
            sec,
            control,
            protection,
            t_rx,
            staged,
            send_reply,
        )
        .await?;
    }
    Ok(Some(FrameOutcome::Continue))
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_device_request_phase<const CAPACITY: usize, D, C, E, IoErr, SendFn>(
    generation: u32,
    frame: &[u8],
    t_rx: u64,
    protection: od_device::security::ReplyProtection,
    device: &mut SharedDevice<CAPACITY>,
    sink: &mut D,
    control: &mut C,
    sec: &mut ConnectionSecurity,
    cadence: &mut RadioCadence,
    energy: &mut E,
    tracker: &mut NetTransferTracker,
    chunk_buf: &mut [u8],
    staged: &mut SealedReplyStaging,
    now_ms: &mut impl FnMut() -> u64,
    send_reply: &mut SendFn,
) -> Result<FrameOutcome, TcpSessionError<IoErr, D::Error>>
where
    D: DisplaySink,
    C: DeviceControl,
    E: RadioEnergyController,
    SendFn: core::ops::AsyncFnMut(&[u8]) -> Result<(), StreamFrameError<IoErr>>,
{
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
        send_staged_reply(
            reply.response(),
            sec,
            control,
            protection,
            t_rx,
            staged,
            send_reply,
        )
        .await?;
    }

    if reply.refresh_pending {
        let t_before_refresh = now_ms();
        cadence.on_refresh_start();
        energy.set_high_energy(false);
        let ticket = device
            .take_refresh_ticket(generation)
            .ok_or(TcpSessionError::Device(DeviceError::InvalidRequest))?;
        let ok = sink.refresh(reply.refresh_mode).await.is_ok();
        let t_after_refresh = now_ms();
        let outcome = if ok {
            RefreshOutcome::Completed
        } else {
            RefreshOutcome::FailedAfterPanelMutation
        };
        let done_reply = device
            .complete_refresh_with_ticket(ticket, outcome)
            .map_err(TcpSessionError::Device)?;
        if !done_reply.response().is_empty() {
            send_staged_reply(
                done_reply.response(),
                sec,
                control,
                protection,
                t_rx,
                staged,
                send_reply,
            )
            .await?;
        }
        tracker.on_refresh(t_before_refresh, t_after_refresh, ok, control);
        cadence.on_transfer_done(t_after_refresh);
    }

    Ok(FrameOutcome::Continue)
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
    if let Some(outcome) = try_dispatch_ota_phase::<CAPACITY, D, C, O, IoErr, SendFn>(
        frame,
        t_rx,
        protection,
        device,
        control,
        ota_sink,
        config_writer,
        ota_rx,
        sec,
        cadence,
        config_scratch,
        &mut staged,
        &mut send_reply,
    )
    .await?
    {
        return Ok(outcome);
    }

    if let Some(outcome) = try_dispatch_control_phase(
        frame,
        t_rx,
        device.is_upload_active() || ota_rx.is_active(),
        protection,
        device,
        sink,
        control,
        config_writer,
        sec,
        cadence,
        config_scratch,
        &mut staged,
        &mut send_reply,
    )
    .await?
    {
        return Ok(outcome);
    }

    let mut busy_nack = [0u8; 4];
    if let Some(n) = guard_busy_upload_frame(
        frame,
        ota_rx.is_active(),
        control.allow_write(),
        &mut busy_nack,
    ) {
        send_staged_reply(
            &busy_nack[..n],
            sec,
            control,
            protection,
            t_rx,
            &mut staged,
            &mut send_reply,
        )
        .await?;
        return Ok(FrameOutcome::Continue);
    }

    if let Some(outcome) = try_dispatch_upload_start_phase(
        generation,
        frame,
        t_rx,
        protection,
        device,
        sink,
        control,
        config_writer,
        sec,
        cadence,
        tracker,
        chunk_buf,
        config_scratch,
        &mut staged,
        &mut now_ms,
        &mut send_reply,
    )
    .await?
    {
        return Ok(outcome);
    }

    dispatch_device_request_phase(
        generation,
        frame,
        t_rx,
        protection,
        device,
        sink,
        control,
        sec,
        cadence,
        energy,
        tracker,
        chunk_buf,
        &mut staged,
        &mut now_ms,
        &mut send_reply,
    )
    .await
}

/// Default idle frame-boundary timeout (`15 s`) for TCP sessions when no
/// upload/OTA/config write is in progress. Closes half-open peer connections
/// cleanly so single-socket Thread/Wi-Fi servers cannot wedge or strand the
/// radio in high-energy mode.
pub const DEFAULT_TCP_IDLE_TIMEOUT_MS: u64 = 15_000;

enum Select2<A, B> {
    First(A),
    Second(B),
}

async fn select2<A, B>(a: A, b: B) -> Select2<A::Output, B::Output>
where
    A: core::future::Future,
    B: core::future::Future,
{
    let mut a = core::pin::pin!(a);
    let mut b = core::pin::pin!(b);
    core::future::poll_fn(|cx| {
        if let core::task::Poll::Ready(v) = a.as_mut().poll(cx) {
            return core::task::Poll::Ready(Select2::First(v));
        }
        if let core::task::Poll::Ready(v) = b.as_mut().poll(cx) {
            return core::task::Poll::Ready(Select2::Second(v));
        }
        core::task::Poll::Pending
    })
    .await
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
        None,
        rx_buf,
        chunk_buf,
        config_scratch,
        now_ms,
        async |_deadline_ms| core::future::pending::<()>().await,
    )
    .await
}

/// Runs one OpenDisplay-over-TCP connection with an explicit
/// [`RadioEnergyController`] wakelock owner, optional idle timeout
/// (`idle_timeout_ms`, e.g. [`DEFAULT_TCP_IDLE_TIMEOUT_MS`]), and deadline
/// sleeper so the transport can:
/// - drop out of high-energy RX mode before blocking display refreshes,
/// - relax out of high-energy RX mode once `RadioCadence`'s grace period expires
///   while still connected (without losing frame alignment), and
/// - close half-open idle connections cleanly when no transfer is active.
#[allow(clippy::too_many_arguments)]
pub async fn serve_tcp_connection_with_energy<
    const CAPACITY: usize,
    S,
    D,
    C,
    O,
    E,
    ClockFn,
    SleepFn,
>(
    stream: &mut S,
    device: &mut SharedDevice<CAPACITY>,
    sink: &mut D,
    control: &mut C,
    ota_sink: &mut O,
    cadence: &mut RadioCadence,
    energy: &mut E,
    idle_timeout_ms: Option<u64>,
    rx_buf: &mut [u8],
    chunk_buf: &mut [u8],
    config_scratch: &mut [u8],
    mut now_ms: ClockFn,
    mut sleep_until_ms: SleepFn,
) -> Result<(), TcpSessionError<S::Error, D::Error>>
where
    S: Read + Write,
    D: DisplaySink,
    C: DeviceControl,
    O: OtaSink,
    E: RadioEnergyController,
    ClockFn: FnMut() -> u64,
    SleepFn: core::ops::AsyncFnMut(u64),
{
    let generation = device.connect().map_err(TcpSessionError::Device)?;
    let mut config_writer = ConfigWriteReassembler::new();
    let mut ota_rx = OtaReceiver::default();
    let mut sec = ConnectionSecurity::new_from_control(control, 100);
    let mut tracker = NetTransferTracker::new(TransferTransport::Tcp);
    enum PendingReset {
        Reboot,
        EnterDfu,
    }
    let mut pending_reset: Option<PendingReset> = None;

    let mut last_activity_ms = now_ms();
    cadence.on_activity(last_activity_ms, false);
    energy.set_high_energy(true);

    let outcome: Result<(), TcpSessionError<S::Error, D::Error>> = async {
        loop {
            let first_byte = loop {
                let transfer_active =
                    device.is_upload_active() || ota_rx.is_active() || config_writer.is_active();
                let now = now_ms();
                if !cadence.is_high_energy(now) {
                    energy.set_high_energy(false);
                }
                let grace_deadline = cadence.grace_deadline_ms();
                let idle_deadline = if transfer_active {
                    None
                } else {
                    idle_timeout_ms.map(|timeout| last_activity_ms.saturating_add(timeout))
                };
                if idle_deadline.is_some_and(|d| now >= d) {
                    return Ok(());
                }
                let next_deadline = match (grace_deadline, idle_deadline) {
                    (Some(g), Some(i)) => Some(g.min(i)),
                    (Some(g), None) => Some(g),
                    (None, Some(i)) => Some(i),
                    (None, None) => None,
                };

                let mut byte = [0u8; 1];
                match next_deadline {
                    Some(deadline) => {
                        match select2(stream.read(&mut byte), sleep_until_ms(deadline)).await {
                            Select2::First(Ok(0)) => return Ok(()),
                            Select2::First(Ok(_)) => break byte[0],
                            Select2::First(Err(err)) => {
                                return Err(TcpSessionError::Frame(StreamFrameError::Io(err)));
                            }
                            Select2::Second(()) => continue,
                        }
                    }
                    None => match stream.read(&mut byte).await {
                        Ok(0) => return Ok(()),
                        Ok(_) => break byte[0],
                        Err(err) => {
                            return Err(TcpSessionError::Frame(StreamFrameError::Io(err)));
                        }
                    },
                }
            };

            energy.set_high_energy(true);
            let len = read_frame_after_first_byte(stream, first_byte, rx_buf)
                .await
                .map_err(TcpSessionError::Frame)?;

            let t_rx = now_ms();
            last_activity_ms = t_rx;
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
            last_activity_ms = now_ms();

            match step {
                FrameOutcome::Continue => {}
                FrameOutcome::Close => return Ok(()),
                FrameOutcome::Reboot => {
                    pending_reset = Some(PendingReset::Reboot);
                    return Ok(());
                }
                FrameOutcome::EnterDfu => {
                    pending_reset = Some(PendingReset::EnterDfu);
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
    match pending_reset {
        Some(PendingReset::Reboot) => control.reboot(),
        Some(PendingReset::EnterDfu) => control.enter_dfu(),
        None => outcome,
    }
}
