//! Pipe transfer state machine (`0x0080` START, `0x0081` DATA, `0x0082` END).

use crate::generated::wire_constants as wire;
use crate::response::{DecodeError, Response, ResponseDecoder, SessionPhase};
use crate::sack::{FrameIndex, RetransmitPlan, SackError, SackUpdate, SackWindow};
use crate::wire::{WireReader, WireWriter};

const PIPE_CMD_START: u16 = wire::CMD_PIPE_WRITE_START as u16;
const PIPE_CMD_DATA: u16 = wire::CMD_PIPE_WRITE_DATA as u16;
const PIPE_CMD_END: u16 = wire::CMD_PIPE_WRITE_END as u16;

const PIPE_START_ERR_BAD_HEADER: u8 = wire::OD_ERR_PIPE_START_BAD_HEADER as u8;
const PIPE_START_ERR_UNKNOWN_FLAG: u8 = wire::OD_ERR_PIPE_START_UNKNOWN_FLAG as u8;
const PIPE_START_ERR_SIZE_MISMATCH: u8 = wire::OD_ERR_PIPE_START_SIZE_MISMATCH as u8;
const PIPE_START_ERR_ETAG_MISMATCH: u8 = wire::OD_ERR_PIPE_START_ETAG_MISMATCH as u8;
const PIPE_START_ERR_PARTIAL_UNSUPPORTED: u8 = wire::OD_ERR_PIPE_START_PARTIAL_UNSUPPORTED as u8;
const PIPE_START_ERR_RECT_INVALID: u8 = wire::OD_ERR_PIPE_START_RECT_INVALID as u8;
const PIPE_START_ERR_NEEDS_MIGRATION: u8 = 0x08;
const PIPE_START_ERR_PANEL_BUSY: u8 = 0x09;

const PIPE_MIN_WINDOW: u8 = 1;
const PIPE_MAX_WINDOW: u8 = wire::PIPE_ACK_MASK_BITS as u8;
const PIPE_VERSION: u8 = wire::PIPE_VERSION as u8;
const PIPE_MAX_FRAME: u16 = wire::PIPE_MAX_FRAME as u16;
const PIPE_FRAME_OVERHEAD: u16 = wire::PIPE_FRAME_OVERHEAD as u16;

/// Partial-update rectangle and base ETag for `CMD_PIPE_WRITE_START`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PipePartial {
    pub old_etag: u32,
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

/// Host parameters for `CMD_PIPE_WRITE_START` (`0x0080`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PipeStartConfig {
    pub flags: u8,
    pub req_window: u8,
    pub req_ack_every: u8,
    pub client_max_frame: u16,
    pub total_size: u32,
    pub partial: Option<PipePartial>,
}

/// Negotiated Pipe session parameters from the `0x0080` ACK.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PipeNegotiated {
    pub version: u8,
    pub max_window: u8,
    pub max_ack_every: u8,
    pub max_frame: u16,
    pub resp_flags: u8,
    pub effective_window: u8,
    pub effective_ack_every: u8,
    pub effective_max_frame: u16,
    pub effective_payload_cap: usize,
}

/// Refresh mode requested in `CMD_PIPE_WRITE_END` (`0x0082`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PipeRefreshMode {
    Full = 0,
    Fast = 1,
    Partial = 2,
}

/// Scoped `0x0080` START NACK reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeStartNack {
    BadHeader,
    UnknownFlag,
    SizeMismatch,
    EtagMismatch,
    PartialUnsupported,
    RectInvalid,
    NeedsMigration,
    PanelBusy,
    Other(u8),
}

/// Actionable disposition for a `0x0080` START NACK.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeDisposition {
    Retry,
    Replan,
    Terminal,
}

impl PipeStartNack {
    pub const fn from_wire(code: u8) -> Self {
        match code {
            PIPE_START_ERR_BAD_HEADER => Self::BadHeader,
            PIPE_START_ERR_UNKNOWN_FLAG => Self::UnknownFlag,
            PIPE_START_ERR_SIZE_MISMATCH => Self::SizeMismatch,
            PIPE_START_ERR_ETAG_MISMATCH => Self::EtagMismatch,
            PIPE_START_ERR_PARTIAL_UNSUPPORTED => Self::PartialUnsupported,
            PIPE_START_ERR_RECT_INVALID => Self::RectInvalid,
            PIPE_START_ERR_NEEDS_MIGRATION => Self::NeedsMigration,
            PIPE_START_ERR_PANEL_BUSY => Self::PanelBusy,
            other => Self::Other(other),
        }
    }

    pub const fn disposition(self) -> PipeDisposition {
        match self {
            Self::PanelBusy => PipeDisposition::Retry,
            Self::EtagMismatch | Self::PartialUnsupported | Self::NeedsMigration => {
                PipeDisposition::Replan
            }
            Self::BadHeader
            | Self::UnknownFlag
            | Self::SizeMismatch
            | Self::RectInvalid
            | Self::Other(_) => PipeDisposition::Terminal,
        }
    }
}

/// Events produced by `PipeTransfer::handle_frame`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeEvent {
    Negotiated(PipeNegotiated),
    Acked(SackUpdate),
    EndAcked,
    Complete { new_etag: Option<u32> },
}

/// Errors returned by `PipeTransfer`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeError {
    InvalidConfig,
    InvalidPartial,
    BufferTooShort,
    WrongPhase,
    WindowFull,
    ChunksOutstanding,
    Decode(DecodeError),
    StartRejected(PipeStartNack, PipeDisposition),
    DataFatal(u8),
    EndIncomplete,
    RefreshTimeout,
    AuthRequired,
    IntegrityFailure,
    UnexpectedResponse,
    Sack(SackError),
}

impl From<DecodeError> for PipeError {
    fn from(err: DecodeError) -> Self {
        Self::Decode(err)
    }
}

impl From<SackError> for PipeError {
    fn from(err: SackError) -> Self {
        Self::Sack(err)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    WaitStart,
    Sending,
    WaitEnd,
    WaitRefresh,
    Complete,
    Failed,
}

/// Stateful Pipe transfer driver (`0x0080` -> `0x0081` -> `0x0082` -> `0x0073`/`0x0074`).
pub struct PipeTransfer {
    phase: Phase,
    requested: Option<PipeStartConfig>,
    negotiated: Option<PipeNegotiated>,
    sack: Option<SackWindow>,
    in_flight: usize,
    pending_etag: Option<u32>,
    committed_etag: Option<u32>,
}

impl PipeTransfer {
    pub const fn new() -> Self {
        Self {
            phase: Phase::Idle,
            requested: None,
            negotiated: None,
            sack: None,
            in_flight: 0,
            pending_etag: None,
            committed_etag: None,
        }
    }

    pub const fn negotiated(&self) -> Option<PipeNegotiated> {
        self.negotiated
    }

    pub const fn committed_etag(&self) -> Option<u32> {
        self.committed_etag
    }

    pub fn can_send_new(&self) -> bool {
        self.phase == Phase::Sending
            && self
                .negotiated
                .is_some_and(|n| self.in_flight < usize::from(n.effective_window))
    }

    pub fn all_acked(&self) -> bool {
        self.in_flight == 0
    }

    pub fn timeout_retransmit(&mut self) -> Result<RetransmitPlan, PipeError> {
        let sack = self.sack.as_mut().ok_or(PipeError::WrongPhase)?;
        Ok(sack.timeout_retransmit()?)
    }

    /// Validates `config` and writes a `CMD_PIPE_WRITE_START` (`0x0080`) frame into `out`.
    pub fn start(&mut self, config: PipeStartConfig, out: &mut [u8]) -> Result<usize, PipeError> {
        if !(PIPE_MIN_WINDOW..=PIPE_MAX_WINDOW).contains(&config.req_window)
            || !(PIPE_MIN_WINDOW..=PIPE_MAX_WINDOW).contains(&config.req_ack_every)
            || config.client_max_frame <= PIPE_FRAME_OVERHEAD
            || config.client_max_frame > PIPE_MAX_FRAME
        {
            return Err(PipeError::InvalidConfig);
        }
        let is_partial = (config.flags & (wire::PIPE_FLAG_PARTIAL as u8)) != 0;
        if is_partial != config.partial.is_some() {
            return Err(PipeError::InvalidPartial);
        }
        if let Some(p) = config.partial {
            if p.old_etag == 0 || p.w == 0 || p.h == 0 {
                return Err(PipeError::InvalidPartial);
            }
        }
        let needed = if is_partial { 24 } else { 12 };
        let slot = out.get_mut(..needed).ok_or(PipeError::BufferTooShort)?;
        let mut w = WireWriter::new(slot);
        w.u16_be(PIPE_CMD_START)
            .map_err(|_| PipeError::BufferTooShort)?;
        w.u8(PIPE_VERSION).map_err(|_| PipeError::BufferTooShort)?;
        w.u8(config.flags).map_err(|_| PipeError::BufferTooShort)?;
        w.u8(config.req_window)
            .map_err(|_| PipeError::BufferTooShort)?;
        w.u8(config.req_ack_every)
            .map_err(|_| PipeError::BufferTooShort)?;
        w.u16_le(config.client_max_frame)
            .map_err(|_| PipeError::BufferTooShort)?;
        w.u32_le(config.total_size)
            .map_err(|_| PipeError::BufferTooShort)?;
        if let Some(p) = config.partial {
            w.u32_le(p.old_etag)
                .map_err(|_| PipeError::BufferTooShort)?;
            w.u16_le(p.x).map_err(|_| PipeError::BufferTooShort)?;
            w.u16_le(p.y).map_err(|_| PipeError::BufferTooShort)?;
            w.u16_le(p.w).map_err(|_| PipeError::BufferTooShort)?;
            w.u16_le(p.h).map_err(|_| PipeError::BufferTooShort)?;
        }
        self.phase = Phase::WaitStart;
        self.requested = Some(config);
        self.negotiated = None;
        self.sack = None;
        self.in_flight = 0;
        self.pending_etag = None;
        Ok(needed)
    }

    /// Writes the next new `CMD_PIPE_WRITE_DATA` (`0x0081`) frame into `out`.
    pub fn next_data_frame(
        &mut self,
        payload: &[u8],
        out: &mut [u8],
    ) -> Result<(FrameIndex, usize), PipeError> {
        if self.phase != Phase::Sending {
            return Err(PipeError::WrongPhase);
        }
        let neg = self.negotiated.ok_or(PipeError::WrongPhase)?;
        if payload.len() > neg.effective_payload_cap {
            return Err(PipeError::InvalidConfig);
        }
        let needed = 3 + payload.len();
        let slot = out.get_mut(..needed).ok_or(PipeError::BufferTooShort)?;
        let sack = self.sack.as_mut().ok_or(PipeError::WrongPhase)?;
        let idx = sack.reserve_next()?.ok_or(PipeError::WindowFull)?;
        self.in_flight += 1;
        let mut w = WireWriter::new(slot);
        w.u16_be(PIPE_CMD_DATA)
            .map_err(|_| PipeError::BufferTooShort)?;
        w.u8(idx.sequence())
            .map_err(|_| PipeError::BufferTooShort)?;
        w.write(payload).map_err(|_| PipeError::BufferTooShort)?;
        Ok((idx, needed))
    }

    /// Writes a retransmission `CMD_PIPE_WRITE_DATA` (`0x0081`) frame into `out`.
    pub fn retransmit_frame(
        &mut self,
        idx: FrameIndex,
        payload: &[u8],
        out: &mut [u8],
    ) -> Result<usize, PipeError> {
        if self.phase != Phase::Sending {
            return Err(PipeError::WrongPhase);
        }
        let neg = self.negotiated.ok_or(PipeError::WrongPhase)?;
        if payload.len() > neg.effective_payload_cap {
            return Err(PipeError::InvalidConfig);
        }
        let needed = 3 + payload.len();
        let slot = out.get_mut(..needed).ok_or(PipeError::BufferTooShort)?;
        let mut w = WireWriter::new(slot);
        w.u16_be(PIPE_CMD_DATA)
            .map_err(|_| PipeError::BufferTooShort)?;
        w.u8(idx.sequence())
            .map_err(|_| PipeError::BufferTooShort)?;
        w.write(payload).map_err(|_| PipeError::BufferTooShort)?;
        Ok(needed)
    }

    /// Writes `CMD_PIPE_WRITE_END` (`0x0082`) into `out` once all chunks are acked.
    pub fn encode_end(
        &mut self,
        refresh: PipeRefreshMode,
        new_etag: Option<u32>,
        out: &mut [u8],
    ) -> Result<usize, PipeError> {
        if self.phase != Phase::Sending {
            return Err(PipeError::WrongPhase);
        }
        if !self.all_acked() {
            return Err(PipeError::ChunksOutstanding);
        }
        let needed = if new_etag.is_some() { 7 } else { 3 };
        let slot = out.get_mut(..needed).ok_or(PipeError::BufferTooShort)?;
        let mut w = WireWriter::new(slot);
        w.u16_be(PIPE_CMD_END)
            .map_err(|_| PipeError::BufferTooShort)?;
        w.u8(refresh as u8).map_err(|_| PipeError::BufferTooShort)?;
        if let Some(etag) = new_etag {
            w.u32_be(etag).map_err(|_| PipeError::BufferTooShort)?;
        }
        self.pending_etag = new_etag;
        self.phase = Phase::WaitEnd;
        Ok(needed)
    }

    /// Processes an incoming plaintext response frame for the current Pipe phase.
    pub fn handle_frame(&mut self, frame: &[u8]) -> Result<PipeEvent, PipeError> {
        match self.phase {
            Phase::WaitStart => self.handle_start_reply(frame),
            Phase::Sending => self.handle_data_reply(frame),
            Phase::WaitEnd => self.handle_end_reply(frame),
            Phase::WaitRefresh => self.handle_refresh_reply(frame),
            Phase::Idle | Phase::Complete | Phase::Failed => Err(PipeError::WrongPhase),
        }
    }

    fn handle_start_reply(&mut self, frame: &[u8]) -> Result<PipeEvent, PipeError> {
        let resp = ResponseDecoder::decode(
            wire::CommandOpcode(PIPE_CMD_START),
            SessionPhase::Reply,
            frame,
        )?;
        match resp {
            Response::Ack { data, .. } => {
                let mut r = WireReader::new(data);
                let version = r.u8().map_err(|_| PipeError::UnexpectedResponse)?;
                let max_window = r.u8().map_err(|_| PipeError::UnexpectedResponse)?;
                let max_ack_every = r.u8().map_err(|_| PipeError::UnexpectedResponse)?;
                let max_frame = r.u16_le().map_err(|_| PipeError::UnexpectedResponse)?;
                let resp_flags = r.u8().map_err(|_| PipeError::UnexpectedResponse)?;
                if !r.remaining().is_empty() || version != PIPE_VERSION {
                    self.phase = Phase::Failed;
                    return Err(PipeError::UnexpectedResponse);
                }
                let req = self.requested.ok_or(PipeError::WrongPhase)?;
                let effective_window = req
                    .req_window
                    .min(max_window)
                    .clamp(PIPE_MIN_WINDOW, PIPE_MAX_WINDOW);
                let effective_ack_every = req
                    .req_ack_every
                    .min(max_ack_every)
                    .clamp(PIPE_MIN_WINDOW, PIPE_MAX_WINDOW);
                let effective_max_frame = req.client_max_frame.min(max_frame).min(PIPE_MAX_FRAME);
                let effective_payload_cap =
                    usize::from(effective_max_frame.saturating_sub(PIPE_FRAME_OVERHEAD));
                if effective_payload_cap == 0 {
                    self.phase = Phase::Failed;
                    return Err(PipeError::InvalidConfig);
                }
                let neg = PipeNegotiated {
                    version,
                    max_window,
                    max_ack_every,
                    max_frame,
                    resp_flags,
                    effective_window,
                    effective_ack_every,
                    effective_max_frame,
                    effective_payload_cap,
                };
                let retry_budget = crate::sack::recommended_retry_budget(
                    req.total_size.div_ceil(effective_payload_cap as u32),
                    effective_window,
                )
                .unwrap_or(64);
                self.sack = Some(SackWindow::new(effective_window, retry_budget)?);
                self.negotiated = Some(neg);
                self.phase = Phase::Sending;
                Ok(PipeEvent::Negotiated(neg))
            }
            Response::Nack { data, .. } => {
                self.phase = Phase::Failed;
                let code = data.first().copied().unwrap_or(0);
                let nack = PipeStartNack::from_wire(code);
                Err(PipeError::StartRejected(nack, nack.disposition()))
            }
            Response::AuthRequired { .. } => {
                self.phase = Phase::Failed;
                Err(PipeError::AuthRequired)
            }
            Response::IntegrityFailure { .. } => {
                self.phase = Phase::Failed;
                Err(PipeError::IntegrityFailure)
            }
            _ => {
                self.phase = Phase::Failed;
                Err(PipeError::UnexpectedResponse)
            }
        }
    }

    fn handle_data_reply(&mut self, frame: &[u8]) -> Result<PipeEvent, PipeError> {
        let resp = ResponseDecoder::decode(
            wire::CommandOpcode(PIPE_CMD_DATA),
            SessionPhase::Reply,
            frame,
        )?;
        match resp {
            Response::PipeDataAck { highest, mask } => {
                let neg = self.negotiated.ok_or(PipeError::WrongPhase)?;
                let selective_repeat = (neg.resp_flags & 1) != 0;
                let sack = self.sack.as_mut().ok_or(PipeError::WrongPhase)?;
                let update = sack.apply_sack(highest, mask, selective_repeat)?;
                self.in_flight = self
                    .in_flight
                    .saturating_sub(usize::from(update.newly_acked));
                Ok(PipeEvent::Acked(update))
            }
            Response::Nack { data, .. } => {
                self.phase = Phase::Failed;
                let err = data.first().copied().unwrap_or(0);
                Err(PipeError::DataFatal(err))
            }
            Response::AuthRequired { .. } => {
                self.phase = Phase::Failed;
                Err(PipeError::AuthRequired)
            }
            Response::IntegrityFailure { .. } => {
                self.phase = Phase::Failed;
                Err(PipeError::IntegrityFailure)
            }
            _ => Err(PipeError::UnexpectedResponse),
        }
    }

    fn handle_end_reply(&mut self, frame: &[u8]) -> Result<PipeEvent, PipeError> {
        // Tail-flush SACK (0x0081) can arrive before 0x0082 END ACK.
        let resp = ResponseDecoder::decode(
            wire::CommandOpcode(PIPE_CMD_END),
            SessionPhase::PipeEnd,
            frame,
        )?;
        match resp {
            Response::PipeDataAck { highest, mask } => {
                let neg = self.negotiated.ok_or(PipeError::WrongPhase)?;
                let selective_repeat = (neg.resp_flags & 1) != 0;
                let sack = self.sack.as_mut().ok_or(PipeError::WrongPhase)?;
                let update = sack.apply_sack(highest, mask, selective_repeat)?;
                self.in_flight = self
                    .in_flight
                    .saturating_sub(usize::from(update.newly_acked));
                Ok(PipeEvent::Acked(update))
            }
            Response::Ack { .. } => {
                self.phase = Phase::WaitRefresh;
                Ok(PipeEvent::EndAcked)
            }
            Response::Nack { .. } => {
                self.phase = Phase::Failed;
                Err(PipeError::EndIncomplete)
            }
            Response::AuthRequired { .. } => {
                self.phase = Phase::Failed;
                Err(PipeError::AuthRequired)
            }
            Response::IntegrityFailure { .. } => {
                self.phase = Phase::Failed;
                Err(PipeError::IntegrityFailure)
            }
            _ => {
                self.phase = Phase::Failed;
                Err(PipeError::UnexpectedResponse)
            }
        }
    }

    fn handle_refresh_reply(&mut self, frame: &[u8]) -> Result<PipeEvent, PipeError> {
        let resp = ResponseDecoder::decode(
            wire::CommandOpcode(PIPE_CMD_END),
            SessionPhase::Refresh,
            frame,
        )?;
        match resp {
            Response::RefreshSuccess => {
                if let Some(etag) = self.pending_etag {
                    self.committed_etag = Some(etag);
                }
                self.phase = Phase::Complete;
                Ok(PipeEvent::Complete {
                    new_etag: self.committed_etag,
                })
            }
            Response::RefreshTimeout => {
                self.phase = Phase::Failed;
                Err(PipeError::RefreshTimeout)
            }
            _ => {
                self.phase = Phase::Failed;
                Err(PipeError::UnexpectedResponse)
            }
        }
    }
}

impl Default for PipeTransfer {
    fn default() -> Self {
        Self::new()
    }
}
