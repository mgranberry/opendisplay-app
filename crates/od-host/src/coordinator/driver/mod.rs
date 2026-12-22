//! Protocol session driver adapting `od-proto` state machines (`Session`,
//! `ConfigReader`, `DeviceIdentity`, `PipeSession`, `DirectSession`) to host
//! transport events and monotonic deadlines.
//!
//! ## SACK lifetime & sequence-wrap guarantee
//! `od_proto::pipe_session::PipeSession` tracks a sliding window of `FrameIndex`
//! values (wrapping 8-bit wire sequence numbers). Retaining each compressed payload
//! in `in_flight` until its index is below `SackUpdate::window_base` enables
//! retransmission; to prevent a delayed SACK for `H` from colliding with `H + 256`
//! on a long Pipe upload, the transport adapter must guarantee ordered delivery
//! or retirement of earlier SACKs before the sequence wraps.

mod direct;
mod pipe;
mod read;
mod write;

pub(crate) use direct::DirectUploadDriver;
pub(crate) use pipe::PipeUploadDriver;
pub(crate) use read::{ConfigReadDriver, ReadIdentDriver};
pub(crate) use write::ConfigWriteDriver;

use std::collections::VecDeque;

use od_proto::compress::{EncodeStatus, ZlibEncoder};
use od_proto::direct::{DirectSecurity, TransferCapabilities};
use od_proto::drive_modes::{PartialRect, PartialState};
use od_proto::generated::wire_constants as wire;
use od_proto::identity::DeviceIdentity;
use od_proto::response::SessionPhase;
use od_proto::session::{
    OperationId, Outcome, PollResult, ReplyMode, Request, Session, SessionState, TransportEvent,
};

use crate::zlib::ZlibRsEncoder;

use super::state::WriteKind;
use super::types::{
    FailureReason, JobStage, ProgressUnits, StepResult, TimeoutPhase, UploadImageSpec,
};

pub(super) const CONFIG_STAGING_CAP: usize = 8192;
pub(super) const CONFIG_CHUNK_SLOTS: usize = 512;
pub(super) const SESSION_TX_CAP: usize = 512;
pub(super) const SESSION_REPLY_CAP: usize = 512;
pub(super) const PIPE_END_FRAME_LEN: usize = 3;
pub(super) const PIPE_END_ETAG_FRAME_LEN: usize = 7;
/// Direct START wire header lengths (2-byte opcode + optional 4-byte size / 17-byte partial header).
pub(super) const DIRECT_START_BARE_LEN: usize = 2;
pub(super) const DIRECT_START_COMPRESSED_HEADER_LEN: usize = 6;
pub(super) const DIRECT_START_PARTIAL_HEADER_LEN: usize = 19;
pub(super) const DIRECT_SCRATCH_CAP: usize =
    DirectSecurity::Plaintext.max_data_payload() + (wire::BLE_CMD_HEADER_SIZE as usize);
pub(super) const TX_BUF_HEADROOM: usize = 32;
/// Safe upper bound (`< 2^31`) for wrapping `u32` `od_proto::session::Ms` intervals.
pub(super) const MAX_SESSION_INTERVAL_MS: u64 = 0x7FFF_FFFF / 2;

pub(super) fn tx_buf_cap(max_payload: usize) -> usize {
    SESSION_TX_CAP.max(max_payload.saturating_add(TX_BUF_HEADROOM))
}

pub(crate) enum DriverStep {
    ConfigRead(Box<ConfigReadDriver>),
    ConfigWrite(Box<ConfigWriteDriver>),
    ReadIdent(Box<ReadIdentDriver>),
    PipeUpload(Box<PipeUploadDriver>),
    DirectUpload(Box<DirectUploadDriver>),
}

impl DriverStep {
    pub(crate) fn stage(&self) -> JobStage {
        match self {
            Self::ConfigRead(_) => JobStage::ReadingConfig,
            Self::ConfigWrite(_) => JobStage::WritingConfig,
            Self::ReadIdent(_) => JobStage::ReadingIdent,
            Self::PipeUpload(_) | Self::DirectUpload(_) => JobStage::Uploading,
        }
    }

    pub(crate) fn max_concurrent_writes(&self, cfg_pipe_writes: usize) -> usize {
        match self {
            Self::PipeUpload(_) => cfg_pipe_writes.max(1),
            Self::ConfigRead(_)
            | Self::ConfigWrite(_)
            | Self::ReadIdent(_)
            | Self::DirectUpload(_) => 1,
        }
    }

    pub(crate) fn is_outcome_uncertain(&self) -> bool {
        match self {
            Self::ConfigRead(_) | Self::ReadIdent(_) => false,
            Self::ConfigWrite(c) => c.is_outcome_uncertain(),
            Self::PipeUpload(p) => p.is_outcome_uncertain(),
            Self::DirectUpload(d) => d.is_outcome_uncertain(),
        }
    }

    pub(crate) fn poll(&mut self, now_ms: u64, available_write_slots: usize) -> DriverPoll {
        match self {
            Self::ConfigRead(c) => c.poll(now_ms),
            Self::ConfigWrite(c) => c.poll(now_ms),
            Self::ReadIdent(r) => r.poll(now_ms),
            Self::PipeUpload(p) => p.poll(now_ms, available_write_slots),
            Self::DirectUpload(d) => d.poll(now_ms),
        }
    }

    pub(crate) fn on_write_completed(&mut self, now_ms: u64, kind: WriteKind) -> DriverProgress {
        match self {
            Self::ConfigRead(c) => c.on_write_completed(now_ms),
            Self::ConfigWrite(c) => c.on_write_completed(now_ms),
            Self::ReadIdent(r) => r.on_write_completed(now_ms),
            Self::PipeUpload(p) => p.on_write_completed(now_ms, kind),
            Self::DirectUpload(d) => d.on_write_completed(now_ms),
        }
    }

    pub(crate) fn on_notification(&mut self, now_ms: u64, frame: &[u8]) -> DriverProgress {
        match self {
            Self::ConfigRead(c) => c.on_notification(now_ms, frame),
            Self::ConfigWrite(c) => c.on_notification(now_ms, frame),
            Self::ReadIdent(r) => r.on_notification(now_ms, frame),
            Self::PipeUpload(p) => p.on_notification(now_ms, frame),
            Self::DirectUpload(d) => d.on_notification(now_ms, frame),
        }
    }

    pub(crate) fn on_ack_retry_timeout(
        &mut self,
        now_ms: u64,
    ) -> (DriverProgress, Option<(u64, DriverDeadlineKind)>) {
        match self {
            Self::PipeUpload(p) => (p.on_ack_retry_timeout(now_ms), p.next_deadline()),
            Self::ConfigRead(_)
            | Self::ConfigWrite(_)
            | Self::ReadIdent(_)
            | Self::DirectUpload(_) => (DriverProgress::None, None),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DriverDeadlineKind {
    UploadInactivity,
    Refresh,
    Recovery,
    PipeAckRetry,
}

impl DriverDeadlineKind {
    pub(crate) fn timeout_phase(self) -> TimeoutPhase {
        match self {
            Self::Recovery => TimeoutPhase::Recovery,
            Self::Refresh => TimeoutPhase::Refresh,
            Self::UploadInactivity | Self::PipeAckRetry => TimeoutPhase::UploadInactivity,
        }
    }

    /// Returns the terminal [`TimeoutPhase`] for this deadline, or `None` for non-terminal
    /// retry deadlines (`PipeAckRetry`).
    pub(crate) fn terminal_timeout_phase(self) -> Option<TimeoutPhase> {
        match self {
            Self::PipeAckRetry => None,
            other => Some(other.timeout_phase()),
        }
    }
}

#[derive(Debug)]
pub(crate) enum DriverProgress {
    None,
    /// Driver state changed (e.g. a zero-progress SACK queued retransmits) and needs another poll
    /// without emitting a new [`JobProgress`] snapshot.
    NeedsPoll,
    /// Pipelined drive-mode upload (`0x0085` + `DRIVE_WRITE_FLAG_PIPELINED`) was refused with
    /// `OD_ERR_DRIVE_UNSUPPORTED`; coordinator should re-run the step over Direct `0x0085`.
    FallbackToDirect,
    AcceptedProgress {
        sent: u64,
        acknowledged: u64,
        total: Option<u64>,
        units: ProgressUnits,
        retries: u32,
        awaiting_refresh: bool,
        compression_downgraded: bool,
    },
    Completed(StepResult),
    CompletedConfig {
        result: StepResult,
        panel: Option<(u16, u16)>,
        transfer_caps: Option<TransferCapabilities>,
    },
    Failed {
        reason: FailureReason,
        outcome_uncertain: bool,
    },
    TimedOut {
        phase: TimeoutPhase,
        outcome_uncertain: bool,
    },
    Disconnected {
        outcome_uncertain: bool,
    },
}

impl DriverProgress {
    fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed(_)
                | Self::CompletedConfig { .. }
                | Self::Failed { .. }
                | Self::TimedOut { .. }
                | Self::Disconnected { .. }
        )
    }
}

#[derive(Debug)]
pub(crate) struct DriverTransmit {
    pub kind: WriteKind,
    pub frame: Vec<u8>,
}

#[derive(Debug)]
pub(crate) struct DriverPoll {
    pub transmits: Vec<DriverTransmit>,
    pub next_deadline: Option<(u64, DriverDeadlineKind)>,
    pub progress: DriverProgress,
}

/// Owns the backing buffers, paused [`SessionState`], write-in-flight flag, and
/// early-notification queue for one protocol operation.
#[derive(Debug)]
pub(super) struct SessionBuffers {
    state: Option<SessionState>,
    tx: Vec<u8>,
    reply: Vec<u8>,
    operation: OperationId,
    write_in_flight: bool,
    control_epoch: u64,
    early_frames: VecDeque<(u64, Vec<u8>)>,
    early_cap: usize,
}

impl SessionBuffers {
    pub(super) fn new(
        state: SessionState,
        tx: Vec<u8>,
        reply: Vec<u8>,
        operation: OperationId,
        early_cap: usize,
    ) -> Self {
        Self {
            state: Some(state),
            tx,
            reply,
            operation,
            write_in_flight: false,
            control_epoch: 0,
            early_frames: VecDeque::new(),
            early_cap,
        }
    }

    /// Advance the control-request epoch and discard any early notifications buffered
    /// for a superseded request (e.g., compressed START refused before bare START is sent).
    pub(super) fn begin_new_control_request(&mut self) {
        self.control_epoch = self.control_epoch.saturating_add(1);
        self.early_frames.clear();
    }

    pub(super) fn start_command(
        cmd_opcode: u32,
        mode: ReplyMode,
        now_ms: u64,
        timeout_ms: u64,
        max_payload: usize,
        early_cap: usize,
        label: &str,
    ) -> Result<Self, FailureReason> {
        let cmd = wire_cmd_frame(cmd_opcode);
        Self::start_frame(
            &cmd,
            mode,
            now_ms,
            timeout_ms,
            max_payload,
            early_cap,
            label,
        )
    }

    /// Start one request carrying an already encoded command `frame` (header + payload).
    pub(super) fn start_frame(
        frame: &[u8],
        mode: ReplyMode,
        now_ms: u64,
        timeout_ms: u64,
        max_payload: usize,
        early_cap: usize,
        label: &str,
    ) -> Result<Self, FailureReason> {
        if frame.len() > max_payload {
            return Err(FailureReason::Protocol(
                "control frame exceeds route max_payload".into(),
            ));
        }
        let mut tx_buf = vec![0u8; SESSION_TX_CAP];
        let mut reply_buf = vec![0u8; SESSION_REPLY_CAP];
        let (state, op) = {
            let mut session = Session::new(&mut tx_buf, &mut reply_buf);
            let op = session
                .start(Request {
                    frame,
                    phase: SessionPhase::Reply,
                    mode,
                    send_at: to_ms(now_ms),
                    deadline: session_deadline(now_ms, timeout_ms),
                })
                .map_err(|e| FailureReason::Protocol(format!("{label} start: {e:?}")))?;
            (session.into_state(), op)
        };
        Ok(Self::new(state, tx_buf, reply_buf, op, early_cap))
    }

    pub(super) fn poll_single(
        &mut self,
        now_ms: u64,
        deadline: (u64, DriverDeadlineKind),
        send_failed_label: &str,
        on_reply: impl FnOnce(&[u8]) -> DriverProgress,
    ) -> DriverPoll {
        let timeout_phase = deadline.1.timeout_phase();
        let mut transmits = Vec::new();
        let mut sent_frame = false;
        let mut on_reply = Some(on_reply);
        let progress = match self.with_session(|session, _| match session.poll(to_ms(now_ms)) {
            PollResult::Transmit { frame, .. } => {
                sent_frame = true;
                transmits.push(DriverTransmit {
                    kind: WriteKind::Control,
                    frame: frame.to_vec(),
                });
                DriverProgress::None
            }
            PollResult::Complete {
                outcome: Outcome::Reply(frame),
                ..
            } => {
                if let Some(f) = on_reply.take() {
                    f(frame)
                } else {
                    DriverProgress::None
                }
            }
            PollResult::Complete { outcome, .. } => {
                map_session_outcome(outcome, timeout_phase, false, send_failed_label)
            }
            PollResult::Idle | PollResult::WaitNotification { .. } | PollResult::Timer { .. } => {
                DriverProgress::None
            }
        }) {
            Ok(p) => p,
            Err(reason) => DriverProgress::Failed {
                reason,
                outcome_uncertain: false,
            },
        };
        if sent_frame {
            self.write_in_flight = true;
        }
        DriverPoll {
            transmits,
            next_deadline: Some(deadline),
            progress,
        }
    }

    pub(super) fn is_write_in_flight(&self) -> bool {
        self.write_in_flight
    }

    pub(super) fn mark_write_in_flight(&mut self) {
        self.write_in_flight = true;
    }

    pub(super) fn with_session<R>(
        &mut self,
        f: impl FnOnce(&mut Session<'_>, OperationId) -> R,
    ) -> Result<R, FailureReason> {
        let s_state = self
            .state
            .take()
            .ok_or_else(|| FailureReason::Protocol("session state missing".into()))?;
        let mut session = Session::resume(s_state, &mut self.tx, &mut self.reply)
            .map_err(|_| FailureReason::Protocol("session resume failed".into()))?;
        let out = f(&mut session, self.operation);
        self.state = Some(session.into_state());
        Ok(out)
    }

    /// Buffer `frame` if a control write is still in flight or earlier frames are queued.
    /// Returns `Some(progress)` if handled (buffered or overflowed), or `None` if caller
    /// should dispatch `frame` immediately.
    pub(super) fn try_buffer_early(
        &mut self,
        frame: &[u8],
        outcome_uncertain: bool,
    ) -> Option<DriverProgress> {
        if !self.write_in_flight && self.early_frames.is_empty() {
            return None;
        }
        if frame.len() > self.reply.len() {
            return Some(DriverProgress::Failed {
                reason: FailureReason::Protocol("early notification exceeds reply buffer".into()),
                outcome_uncertain,
            });
        }
        if self.early_frames.len() >= self.early_cap {
            return Some(DriverProgress::Failed {
                reason: FailureReason::Protocol("early notification buffer overflow".into()),
                outcome_uncertain,
            });
        }
        self.early_frames
            .push_back((self.control_epoch, frame.to_vec()));
        Some(DriverProgress::None)
    }

    /// Deliver `TransportEvent::Sent` for the in-flight control write and drain buffered
    /// early notifications in arrival order until terminal progress or `dispatch` signals
    /// that a new outbound control frame has been scheduled (`stop_drain == true`).
    pub(super) fn complete_write_and_drain(
        &mut self,
        now_ms: u64,
        outcome_uncertain: bool,
        mut dispatch: impl FnMut(&mut Self, &[u8]) -> (DriverProgress, bool),
    ) -> DriverProgress {
        self.write_in_flight = false;
        if let Err(reason) = self.with_session(|session, op| {
            let _ = session.on_event(op, to_ms(now_ms), TransportEvent::Sent);
        }) {
            return DriverProgress::Failed {
                reason,
                outcome_uncertain,
            };
        }
        let mut last_progress = DriverProgress::None;
        while let Some((epoch, frame)) = self.early_frames.pop_front() {
            if epoch != self.control_epoch {
                continue;
            }
            let (next, stop_drain) = dispatch(self, &frame);
            if next.is_terminal() || stop_drain {
                return next;
            }
            if matches!(next, DriverProgress::AcceptedProgress { .. })
                || (matches!(next, DriverProgress::NeedsPoll)
                    && matches!(last_progress, DriverProgress::None))
            {
                last_progress = next;
            }
        }
        last_progress
    }
}

pub(super) fn map_session_outcome(
    outcome: Outcome<'_>,
    timeout_phase: TimeoutPhase,
    uncertain: bool,
    send_failed_label: &str,
) -> DriverProgress {
    match outcome {
        Outcome::TimedOut { .. } => DriverProgress::TimedOut {
            phase: timeout_phase,
            outcome_uncertain: uncertain,
        },
        Outcome::Disconnected { .. } => DriverProgress::Disconnected {
            outcome_uncertain: uncertain,
        },
        Outcome::TransportFailed => DriverProgress::Failed {
            reason: FailureReason::Transport(send_failed_label.into()),
            outcome_uncertain: uncertain,
        },
        Outcome::ReplyTooLarge => DriverProgress::Failed {
            reason: FailureReason::Protocol("session reply exceeded buffer".into()),
            outcome_uncertain: uncertain,
        },
        Outcome::SecureSessionGone => DriverProgress::Failed {
            reason: FailureReason::AuthFailed("secure session gone".into()),
            outcome_uncertain: uncertain,
        },
        Outcome::SecureFailure(failure) => DriverProgress::Failed {
            reason: FailureReason::Protocol(format!("secure session failure: {failure:?}")),
            outcome_uncertain: uncertain,
        },
        Outcome::Reply(_) | Outcome::Sent | Outcome::Finished | Outcome::Aborted => {
            DriverProgress::None
        }
    }
}

pub(super) fn decode_ident_step_result(frame: &[u8]) -> DriverProgress {
    match DeviceIdentity::decode(frame) {
        Ok(ident) => DriverProgress::Completed(StepResult::IdentRead {
            target: ident.target,
            panel: ident.primary_panel(),
            protocol_minor: ident.protocol_minor,
        }),
        Err(e) => DriverProgress::Failed {
            reason: FailureReason::Protocol(format!("read_ident decode: {e:?}")),
            outcome_uncertain: false,
        },
    }
}

pub(super) struct ValidatedPartialInputs {
    pub(super) rect: PartialRect,
    pub(super) old_etag: u32,
    pub(super) new_etag: u32,
}

pub(super) fn validate_partial_upload_inputs(
    partial_state: &PartialState,
    spec: &UploadImageSpec,
) -> Result<ValidatedPartialInputs, FailureReason> {
    let rect = spec
        .partial_rect
        .ok_or_else(|| FailureReason::Protocol("partial upload requested without rect".into()))?;
    let old_etag = partial_state.displayed_etag().ok_or_else(|| {
        FailureReason::Protocol("partial upload requires known displayed ETag".into())
    })?;
    let new_etag = spec.new_etag.filter(|&e| e != 0).ok_or_else(|| {
        FailureReason::Protocol("partial upload requires nonzero new_etag".into())
    })?;
    Ok(ValidatedPartialInputs {
        rect,
        old_etag,
        new_etag,
    })
}

pub(super) fn to_ms(now_ms: u64) -> u32 {
    u32::try_from(now_ms & u64::from(u32::MAX)).unwrap_or(0)
}

pub(super) fn wire_cmd_frame(opcode: u32) -> [u8; 2] {
    let b = opcode.to_be_bytes();
    [b[2], b[3]]
}

pub(super) fn usize_to_u64(v: usize) -> u64 {
    u64::try_from(v).unwrap_or(u64::MAX)
}

pub(super) fn session_deadline(now_ms: u64, timeout_ms: u64) -> u32 {
    let clamped = u32::try_from(timeout_ms.clamp(1, MAX_SESSION_INTERVAL_MS)).unwrap_or(1);
    to_ms(now_ms).wrapping_add(clamped)
}

pub(super) fn compress_all(input: &[u8]) -> Result<Vec<u8>, FailureReason> {
    let mut encoder = ZlibRsEncoder::new();
    let mut out = Vec::with_capacity(input.len().max(64));
    let mut consumed = 0usize;
    let mut scratch = [0u8; 512];
    loop {
        let p = encoder
            .encode(&input[consumed..], &mut scratch, true)
            .map_err(|e| FailureReason::Protocol(format!("zlib encode error: {e:?}")))?;
        consumed += p.consumed;
        out.extend_from_slice(&scratch[..p.written]);
        if p.status == EncodeStatus::Finished {
            break;
        }
        if p.consumed == 0 && p.written == 0 {
            return Err(FailureReason::Protocol(
                "zlib encoder stalled without progress".to_string(),
            ));
        }
    }
    Ok(out)
}

/// Shared monotonic inactivity and refresh deadline tracker for Pipe and Direct uploads.
#[derive(Clone, Copy, Debug)]
pub(super) struct UploadDeadlines {
    inactivity_deadline_ms: u64,
    inactivity_timeout_ms: u64,
    refresh_timeout_ms: u64,
    refresh_deadline_ms: Option<u64>,
}

impl UploadDeadlines {
    pub(super) fn new(now_ms: u64, inactivity_timeout_ms: u64, refresh_timeout_ms: u64) -> Self {
        Self {
            inactivity_deadline_ms: now_ms.saturating_add(inactivity_timeout_ms),
            inactivity_timeout_ms,
            refresh_timeout_ms,
            refresh_deadline_ms: None,
        }
    }

    pub(super) fn renew_inactivity(&mut self, now_ms: u64) -> od_proto::session::Ms {
        self.inactivity_deadline_ms = now_ms.saturating_add(self.inactivity_timeout_ms);
        session_deadline(now_ms, self.inactivity_timeout_ms)
    }

    pub(super) fn enter_refresh(&mut self, now_ms: u64) -> od_proto::session::Ms {
        self.refresh_deadline_ms = Some(now_ms.saturating_add(self.refresh_timeout_ms));
        session_deadline(now_ms, self.refresh_timeout_ms)
    }

    pub(super) fn timeout_phase(&self) -> TimeoutPhase {
        if self.refresh_deadline_ms.is_some() {
            TimeoutPhase::Refresh
        } else {
            TimeoutPhase::UploadInactivity
        }
    }

    pub(super) fn expired_phase(&self, now_ms: u64) -> Option<TimeoutPhase> {
        if let Some(refresh_dl) = self.refresh_deadline_ms {
            (now_ms >= refresh_dl).then_some(TimeoutPhase::Refresh)
        } else {
            (now_ms >= self.inactivity_deadline_ms).then_some(TimeoutPhase::UploadInactivity)
        }
    }

    pub(super) fn next_deadline(
        &self,
        ack_retry_deadline_ms: Option<u64>,
    ) -> (u64, DriverDeadlineKind) {
        if let Some(r) = self.refresh_deadline_ms {
            return (r, DriverDeadlineKind::Refresh);
        }
        match ack_retry_deadline_ms {
            Some(ack_dl) if ack_dl < self.inactivity_deadline_ms => {
                (ack_dl, DriverDeadlineKind::PipeAckRetry)
            }
            _ => (
                self.inactivity_deadline_ms,
                DriverDeadlineKind::UploadInactivity,
            ),
        }
    }
}
