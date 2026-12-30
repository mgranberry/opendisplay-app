//! Pipe transfer state machine for START, DATA, and END commands.

use crate::direct::{
    validate_drive_acceptance, DriveAcceptanceMismatch, DriveRequest, DriveStartAck,
    DriveStartConfig,
};
use crate::generated::wire_constants as wire;
use crate::response::{DecodeError, Response, ResponseDecoder, SessionPhase};
use crate::sack::{FrameIndex, RetransmitPlan, SackError, SackUpdate, SackWindow};
use crate::wire::{WireReader, WireWriter};

pub(crate) const PIPE_MIN_WINDOW: u8 = 1;
/// Extended negotiated `PIPE` frame ceiling for IP TCP transports, generated
/// from `specs/rodie_extensions.yaml`, while BLE remains bounded by
/// [`wire::PIPE_MAX_FRAME`] (`244`) via transport `PipeLimits`.
pub use crate::generated::rodie_extensions::PIPE_MAX_FRAME_IP;
/// Default Pipe window used for `CMD_DRIVE_WRITE_START` (`0x0085`) `DRIVE_WRITE_FLAG_PIPELINED`
/// (`0x02`), which has no window/ACK-cadence negotiation fields in the wire spec.
pub const DRIVE_PIPELINED_DEFAULT_WINDOW: u8 = 16;
/// Default Pipe ACK cadence used for `CMD_DRIVE_WRITE_START` (`0x0085`) `DRIVE_WRITE_FLAG_PIPELINED`.
pub const DRIVE_PIPELINED_DEFAULT_ACK_EVERY: u8 = 4;
// CMD_PIPE_WRITE_START has a 10-byte body and an optional 12-byte partial extension.
pub const PIPE_START_FRAME_LEN: usize = 12;
pub const PIPE_PARTIAL_EXTENSION_LEN: usize = 12;
// Firmware_Unified od_xfer_pipe_arm_partial packs two one-bit planes.
const PARTIAL_PIXELS_PER_BYTE: u16 = 8;
const PARTIAL_ALIGNMENT_MASK: u16 = PARTIAL_PIXELS_PER_BYTE - 1;
const PARTIAL_PLANE_COUNT: u32 = 2;
/// SEC2 claim-mode gate refusal (`opendisplay_protocol.h` SECTION 10: `[0xFF][cmd_lo][0xFD]`).
const GATE_CLAIM_MODE_NACK: u8 = 0xFD;

/// Partial-update rectangle and base ETag for `CMD_PIPE_WRITE_START`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PipePartial {
    pub old_etag: u32,
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl PipePartial {
    /// Check the rectangle against the physical panel and uncompressed Pipe size.
    /// Validates partial update parameters against the panel dimensions and
    /// expected uncompressed payload size, returning the specific wire NACK on failure.
    pub fn validate_for_panel_reason(
        self,
        panel_width: u16,
        panel_height: u16,
        total_size: u32,
    ) -> Result<(), PipeStartNack> {
        if self.old_etag == 0 {
            return Err(PipeStartNack::EtagMismatch);
        }
        if self.w == 0
            || self.h == 0
            || self.x & PARTIAL_ALIGNMENT_MASK != 0
            || self.w & PARTIAL_ALIGNMENT_MASK != 0
            || u32::from(self.x) + u32::from(self.w) > u32::from(panel_width)
            || u32::from(self.y) + u32::from(self.h) > u32::from(panel_height)
        {
            return Err(PipeStartNack::RectInvalid);
        }
        let plane_bytes = u32::from(self.w / PARTIAL_PIXELS_PER_BYTE) * u32::from(self.h);
        if total_size != plane_bytes * PARTIAL_PLANE_COUNT {
            return Err(PipeStartNack::SizeMismatch);
        }
        Ok(())
    }

    pub fn validate_for_panel(self, panel_width: u16, panel_height: u16, total_size: u32) -> bool {
        self.validate_for_panel_reason(panel_width, panel_height, total_size)
            .is_ok()
    }
}

/// Host parameters for `CMD_PIPE_WRITE_START`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PipeStartConfig {
    pub flags: u8,
    pub req_window: u8,
    pub req_ack_every: u8,
    pub client_max_frame: u16,
    pub total_size: u32,
    pub partial: Option<PipePartial>,
}

/// Negotiated Pipe session parameters from the START ACK.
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

/// Refresh mode requested in `CMD_PIPE_WRITE_END`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PipeRefreshMode {
    Full = 0,
    Fast = 1,
    Partial = 2,
}

/// Scoped START NACK reason.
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
    ClaimMode,
    Other(u8),
}

/// Actionable disposition for a START NACK.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeDisposition {
    Retry,
    Replan,
    Terminal,
}

impl PipeStartNack {
    pub const fn from_wire(code: u8) -> Self {
        match code as u32 {
            wire::OD_ERR_PIPE_START_BAD_HEADER => Self::BadHeader,
            wire::OD_ERR_PIPE_START_UNKNOWN_FLAG => Self::UnknownFlag,
            wire::OD_ERR_PIPE_START_SIZE_MISMATCH => Self::SizeMismatch,
            wire::OD_ERR_PIPE_START_ETAG_MISMATCH => Self::EtagMismatch,
            wire::OD_ERR_PIPE_START_PARTIAL_UNSUPPORTED => Self::PartialUnsupported,
            wire::OD_ERR_PIPE_START_RECT_INVALID => Self::RectInvalid,
            wire::OD_ERR_NEEDS_MIGRATION => Self::NeedsMigration,
            wire::OD_ERR_PANEL_BUSY => Self::PanelBusy,
            other if other == GATE_CLAIM_MODE_NACK as u32 => Self::ClaimMode,
            other => Self::Other(other as u8),
        }
    }

    pub const fn to_wire(self) -> u8 {
        match self {
            Self::BadHeader => wire::OD_ERR_PIPE_START_BAD_HEADER as u8,
            Self::UnknownFlag => wire::OD_ERR_PIPE_START_UNKNOWN_FLAG as u8,
            Self::SizeMismatch => wire::OD_ERR_PIPE_START_SIZE_MISMATCH as u8,
            Self::EtagMismatch => wire::OD_ERR_PIPE_START_ETAG_MISMATCH as u8,
            Self::PartialUnsupported => wire::OD_ERR_PIPE_START_PARTIAL_UNSUPPORTED as u8,
            Self::RectInvalid => wire::OD_ERR_PIPE_START_RECT_INVALID as u8,
            Self::NeedsMigration => wire::OD_ERR_NEEDS_MIGRATION as u8,
            Self::PanelBusy => wire::OD_ERR_PANEL_BUSY as u8,
            Self::ClaimMode => GATE_CLAIM_MODE_NACK,
            Self::Other(code) => code,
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
            | Self::ClaimMode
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
    DriveAcceptanceMismatch(DriveAcceptanceMismatch),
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

/// Stateful Pipe transfer driver from START through DATA, END, and refresh result.
#[derive(Debug)]
pub struct PipeTransfer {
    phase: Phase,
    is_drive_pipelined: bool,
    drive_planned: Option<(u8, u8)>,
    requested: Option<PipeStartConfig>,
    negotiated: Option<PipeNegotiated>,
    sack: Option<SackWindow>,
    in_flight: usize,
    uncompressed_bytes_queued: u32,
    pending_etag: Option<u32>,
    committed_etag: Option<u32>,
}

impl PipeTransfer {
    pub const fn new() -> Self {
        Self {
            phase: Phase::Idle,
            is_drive_pipelined: false,
            drive_planned: None,
            requested: None,
            negotiated: None,
            sack: None,
            in_flight: 0,
            uncompressed_bytes_queued: 0,
            pending_etag: None,
            committed_etag: None,
        }
    }

    #[cfg(kani)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn kani_at_sending_rollover(
        base: u32,
        total_size: u32,
        window: u8,
        ack_every: u8,
        payload_cap: u16,
        retry_budget: u32,
        old_etag: u32,
    ) -> Self {
        let max_frame = payload_cap + wire::PIPE_FRAME_OVERHEAD as u16;
        let start_cfg = PipeStartConfig {
            flags: wire::PIPE_FLAG_PARTIAL as u8,
            req_window: window,
            req_ack_every: ack_every,
            client_max_frame: max_frame,
            total_size,
            partial: Some(PipePartial {
                old_etag,
                x: 0,
                y: 0,
                w: 8,
                h: 1,
            }),
        };
        let neg = PipeNegotiated {
            version: wire::PIPE_VERSION as u8,
            max_window: window,
            max_ack_every: ack_every,
            max_frame,
            resp_flags: wire::PIPE_RESP_FLAG_PARTIAL_ACCEPTED as u8,
            effective_window: window,
            effective_ack_every: ack_every,
            effective_max_frame: max_frame,
            effective_payload_cap: usize::from(payload_cap),
        };
        Self {
            phase: Phase::Sending,
            is_drive_pipelined: false,
            drive_planned: None,
            requested: Some(start_cfg),
            negotiated: Some(neg),
            sack: Some(SackWindow::kani_at_base(window, retry_budget, base)),
            in_flight: 0,
            uncompressed_bytes_queued: base,
            pending_etag: None,
            committed_etag: None,
        }
    }

    #[cfg(kani)]
    pub(crate) fn kani_at_drive_phase(wait_start: bool, total_size: u32) -> Self {
        let max_frame = 32u16;
        let payload_cap = max_frame - wire::PIPE_FRAME_OVERHEAD as u16;
        let start_cfg = PipeStartConfig {
            flags: 0,
            req_window: DRIVE_PIPELINED_DEFAULT_WINDOW,
            req_ack_every: DRIVE_PIPELINED_DEFAULT_ACK_EVERY,
            client_max_frame: max_frame,
            total_size,
            partial: None,
        };
        if wait_start {
            Self {
                phase: Phase::WaitStart,
                is_drive_pipelined: true,
                drive_planned: Some((0, 1)),
                requested: Some(start_cfg),
                negotiated: None,
                sack: None,
                in_flight: 0,
                uncompressed_bytes_queued: 0,
                pending_etag: None,
                committed_etag: None,
            }
        } else {
            let neg = PipeNegotiated {
                version: wire::PIPE_VERSION as u8,
                max_window: 2,
                max_ack_every: 1,
                max_frame,
                resp_flags: 0,
                effective_window: 2,
                effective_ack_every: 1,
                effective_max_frame: max_frame,
                effective_payload_cap: usize::from(payload_cap),
            };
            Self {
                phase: Phase::Sending,
                is_drive_pipelined: true,
                drive_planned: Some((0, 1)),
                requested: Some(start_cfg),
                negotiated: Some(neg),
                sack: Some(SackWindow::kani_at_base(2, 4, 0)),
                in_flight: 0,
                uncompressed_bytes_queued: 0,
                pending_etag: None,
                committed_etag: None,
            }
        }
    }

    pub const fn negotiated(&self) -> Option<PipeNegotiated> {
        self.negotiated
    }

    pub const fn committed_etag(&self) -> Option<u32> {
        self.committed_etag
    }

    /// Total uncompressed/encoded payload bytes queued across initial `DATA` frames so far.
    pub const fn uncompressed_bytes_queued(&self) -> u32 {
        self.uncompressed_bytes_queued
    }

    pub fn can_send_new(&self) -> bool {
        self.phase == Phase::Sending
            && self
                .sack
                .as_ref()
                .zip(self.negotiated)
                .is_some_and(|(sack, negotiated)| sack.in_flight() < negotiated.effective_window)
    }

    pub fn all_acked(&self) -> bool {
        self.in_flight == 0
    }

    pub fn window_base(&self) -> Option<FrameIndex> {
        self.sack.as_ref().map(SackWindow::window_base)
    }

    pub fn in_flight_frames(&self) -> u8 {
        self.sack.as_ref().map_or(0, SackWindow::in_flight)
    }

    pub fn retries_scheduled(&self) -> Option<u32> {
        self.sack.as_ref().map(SackWindow::retries_scheduled)
    }

    pub fn retries_remaining(&self) -> Option<u32> {
        self.sack.as_ref().map(SackWindow::retries_remaining)
    }

    /// True if the transfer has entered an explicit `END`, refresh wait, or automatic
    /// uncompressed full-frame commit window where device display state may have changed.
    pub fn is_commit_uncertain(&self) -> bool {
        matches!(self.phase, Phase::WaitEnd | Phase::WaitRefresh)
            || (self.accepts_automatic_end() && self.uncompressed_bytes_queued > 0)
    }

    /// True when `END` has been sent or automatic `END ACK` was accepted and the transfer
    /// is waiting for `END ACK` or final display refresh completion.
    pub const fn is_awaiting_end_or_refresh(&self) -> bool {
        matches!(self.phase, Phase::WaitEnd | Phase::WaitRefresh)
    }

    pub(crate) fn accepts_automatic_end(&self) -> bool {
        self.phase == Phase::Sending
            && !self.is_drive_pipelined
            && self.requested.is_some_and(|request| {
                request.partial.is_none()
                    && request.flags & wire::PIPE_FLAG_COMPRESSED as u8 == 0
                    && self.uncompressed_bytes_queued == request.total_size
            })
    }

    /// A final short burst may not reach the receiver's ACK cadence. After the
    /// caller's tail timeout, probe the oldest outstanding frame via
    /// `timeout_retransmit` so a lost frame or missing cadence ACK cannot stall.
    pub fn tail_probe_needed(&self, input_finished: bool) -> bool {
        self.phase == Phase::Sending
            && input_finished
            && !self.all_acked()
            && self
                .sack
                .as_ref()
                .zip(self.negotiated)
                .is_some_and(|(sack, negotiated)| sack.in_flight() < negotiated.effective_ack_every)
    }

    pub fn timeout_retransmit(&mut self) -> Result<RetransmitPlan, PipeError> {
        if self.phase != Phase::Sending {
            return Err(PipeError::WrongPhase);
        }
        let sack = self.sack.as_mut().ok_or(PipeError::WrongPhase)?;
        match sack.timeout_retransmit() {
            Ok(plan) => Ok(plan),
            Err(error) => {
                if error == SackError::RetryBudgetExceeded {
                    self.phase = Phase::Failed;
                }
                Err(error.into())
            }
        }
    }

    /// Retransmits every unacknowledged frame in the active window on a full
    /// PTO timeout, charging a single retry event.
    pub fn timeout_retransmit_window(&mut self) -> Result<RetransmitPlan, PipeError> {
        if self.phase != Phase::Sending {
            return Err(PipeError::WrongPhase);
        }
        let sack = self.sack.as_mut().ok_or(PipeError::WrongPhase)?;
        match sack.timeout_retransmit_window() {
            Ok(plan) => Ok(plan),
            Err(error) => {
                if error == SackError::RetryBudgetExceeded {
                    self.phase = Phase::Failed;
                }
                Err(error.into())
            }
        }
    }

    /// Validates `config` and writes a `CMD_PIPE_WRITE_START` frame into `out`.
    pub fn start(&mut self, config: PipeStartConfig, out: &mut [u8]) -> Result<usize, PipeError> {
        if config.total_size == 0
            || config.flags & !((wire::PIPE_FLAG_COMPRESSED | wire::PIPE_FLAG_PARTIAL) as u8) != 0
            || !(PIPE_MIN_WINDOW..=wire::PIPE_ACK_MASK_BITS as u8).contains(&config.req_window)
            || !(PIPE_MIN_WINDOW..=wire::PIPE_ACK_MASK_BITS as u8).contains(&config.req_ack_every)
            || config.client_max_frame <= wire::PIPE_FRAME_OVERHEAD as u16
            || config.client_max_frame > PIPE_MAX_FRAME_IP
        {
            return Err(PipeError::InvalidConfig);
        }
        let is_partial = (config.flags & (wire::PIPE_FLAG_PARTIAL as u8)) != 0;
        if is_partial != config.partial.is_some() {
            return Err(PipeError::InvalidPartial);
        }
        if let Some(p) = config.partial {
            if !p.validate_for_panel(u16::MAX, u16::MAX, config.total_size) {
                return Err(PipeError::InvalidPartial);
            }
        }
        let needed = PIPE_START_FRAME_LEN
            + if is_partial {
                PIPE_PARTIAL_EXTENSION_LEN
            } else {
                0
            };
        let slot = out.get_mut(..needed).ok_or(PipeError::BufferTooShort)?;
        let mut w = WireWriter::new(slot);
        w.u16_be(wire::CMD_PIPE_WRITE_START as u16)
            .map_err(|_| PipeError::BufferTooShort)?;
        w.u8(wire::PIPE_VERSION as u8)
            .map_err(|_| PipeError::BufferTooShort)?;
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
        self.is_drive_pipelined = false;
        self.drive_planned = None;
        self.requested = Some(config);
        self.negotiated = None;
        self.sack = None;
        self.in_flight = 0;
        self.uncompressed_bytes_queued = 0;
        self.pending_etag = None;
        Ok(needed)
    }

    /// Validates `cfg` and writes a `CMD_DRIVE_WRITE_START` (`0x0085`) frame with
    /// `DRIVE_WRITE_FLAG_PIPELINED` (`0x02`) into `out`, expecting `1` pass in the ACK.
    pub fn start_drive_pipelined(
        &mut self,
        cfg: DriveStartConfig,
        total_size: u32,
        client_max_frame: u16,
        out: &mut [u8],
    ) -> Result<usize, PipeError> {
        self.start_drive_pipelined_with_passes(cfg, 1, total_size, client_max_frame, out)
    }

    /// Validates `cfg` and writes a `CMD_DRIVE_WRITE_START` (`0x0085`) frame with
    /// `DRIVE_WRITE_FLAG_PIPELINED` (`0x02`) into `out`, gating `Sending` on
    /// `ack.mode == cfg.mode && ack.passes == planned_passes` (`OD-203` `R04`).
    ///
    /// Rejects `RECT + PIPELINED` (`OD-203` `R08`).
    pub fn start_drive_pipelined_with_passes(
        &mut self,
        cfg: DriveStartConfig,
        planned_passes: u8,
        total_size: u32,
        client_max_frame: u16,
        out: &mut [u8],
    ) -> Result<usize, PipeError> {
        let req = DriveRequest::try_from_config(cfg, true).map_err(|_| PipeError::InvalidConfig)?;
        if planned_passes == 0
            || total_size == 0
            || client_max_frame <= wire::PIPE_FRAME_OVERHEAD as u16
            || client_max_frame > PIPE_MAX_FRAME_IP
        {
            return Err(PipeError::InvalidConfig);
        }
        let needed = req
            .encode_frame(&[], out)
            .map_err(|_| PipeError::BufferTooShort)?;

        let pipe_flags = if (cfg.flags & (wire::DRIVE_WRITE_FLAG_COMPRESSED as u8)) != 0 {
            wire::PIPE_FLAG_COMPRESSED as u8
        } else {
            0
        };
        self.phase = Phase::WaitStart;
        self.is_drive_pipelined = true;
        self.drive_planned = Some((cfg.mode, planned_passes));
        self.requested = Some(PipeStartConfig {
            flags: pipe_flags,
            req_window: DRIVE_PIPELINED_DEFAULT_WINDOW,
            req_ack_every: DRIVE_PIPELINED_DEFAULT_ACK_EVERY,
            client_max_frame,
            total_size,
            partial: cfg.rect.map(|r| PipePartial {
                old_etag: cfg.old_etag.unwrap_or(0),
                x: r.x,
                y: r.y,
                w: r.w,
                h: r.h,
            }),
        });
        self.negotiated = None;
        self.sack = None;
        self.in_flight = 0;
        self.uncompressed_bytes_queued = 0;
        self.pending_etag = None;
        Ok(needed)
    }

    pub(crate) fn peek_next_frame_index(
        &self,
        max_window_cap: u8,
    ) -> Result<Option<(FrameIndex, usize)>, PipeError> {
        if self.phase != Phase::Sending {
            return Err(PipeError::WrongPhase);
        }
        let neg = self.negotiated.ok_or(PipeError::WrongPhase)?;
        let sack = self.sack.as_ref().ok_or(PipeError::WrongPhase)?;
        let window_cap = neg.effective_window.min(max_window_cap);
        if sack.in_flight() >= window_cap {
            return Ok(None);
        }
        let Some(idx) = sack.peek_next()? else {
            return Ok(None);
        };
        Ok(Some((idx, neg.effective_payload_cap)))
    }

    pub(crate) fn preflight_uncompressed_addition(
        &self,
        payload_len: usize,
    ) -> Result<u32, PipeError> {
        let request = self.requested.ok_or(PipeError::WrongPhase)?;
        let is_uncompressed = request.flags & wire::PIPE_FLAG_COMPRESSED as u8 == 0;
        if is_uncompressed {
            let len_u32 = u32::try_from(payload_len).map_err(|_| PipeError::InvalidConfig)?;
            let next = self
                .uncompressed_bytes_queued
                .checked_add(len_u32)
                .ok_or(PipeError::InvalidConfig)?;
            if next > request.total_size {
                return Err(PipeError::InvalidConfig);
            }
            Ok(next)
        } else {
            Ok(self.uncompressed_bytes_queued)
        }
    }

    /// Commits a new `CMD_PIPE_WRITE_DATA` frame whose `payload_len` payload bytes have
    /// already been written into `out[3 .. 3 + payload_len]`, writing the 3-byte header
    /// into `out[..3]`.
    pub(crate) fn commit_next_data_in_place(
        &mut self,
        payload_len: usize,
        out: &mut [u8],
    ) -> Result<(FrameIndex, usize), PipeError> {
        if self.phase != Phase::Sending {
            return Err(PipeError::WrongPhase);
        }
        let neg = self.negotiated.ok_or(PipeError::WrongPhase)?;
        if payload_len > neg.effective_payload_cap {
            return Err(PipeError::InvalidConfig);
        }
        let next_uncompressed_bytes = self.preflight_uncompressed_addition(payload_len)?;
        let header_len = wire::PIPE_FRAME_OVERHEAD as usize;
        let needed = header_len
            .checked_add(payload_len)
            .ok_or(PipeError::InvalidConfig)?;
        if out.len() < needed {
            return Err(PipeError::BufferTooShort);
        }
        let sack = self.sack.as_mut().ok_or(PipeError::WrongPhase)?;
        let idx = sack.reserve_next()?.ok_or(PipeError::WindowFull)?;
        self.in_flight += 1;
        self.uncompressed_bytes_queued = next_uncompressed_bytes;
        let mut w = WireWriter::new(&mut out[..header_len]);
        w.u16_be(wire::CMD_PIPE_WRITE_DATA as u16)
            .map_err(|_| PipeError::BufferTooShort)?;
        w.u8(idx.sequence())
            .map_err(|_| PipeError::BufferTooShort)?;
        Ok((idx, needed))
    }

    pub(crate) fn preflight_retransmit(&self, idx: FrameIndex) -> Result<usize, PipeError> {
        if self.phase != Phase::Sending {
            return Err(PipeError::WrongPhase);
        }
        let sack = self.sack.as_ref().ok_or(PipeError::WrongPhase)?;
        if idx.logical() < sack.window_base().logical()
            || idx.logical() >= sack.next_to_send().logical()
        {
            return Err(PipeError::InvalidConfig);
        }
        let neg = self.negotiated.ok_or(PipeError::WrongPhase)?;
        Ok(neg.effective_payload_cap)
    }

    pub(crate) fn finish_retransmit_in_place(
        &self,
        idx: FrameIndex,
        payload_len: usize,
        out: &mut [u8],
    ) -> Result<usize, PipeError> {
        let cap = self.preflight_retransmit(idx)?;
        if payload_len > cap {
            return Err(PipeError::InvalidConfig);
        }
        let header_len = wire::PIPE_FRAME_OVERHEAD as usize;
        let needed = header_len
            .checked_add(payload_len)
            .ok_or(PipeError::InvalidConfig)?;
        if out.len() < needed {
            return Err(PipeError::BufferTooShort);
        }
        let mut w = WireWriter::new(&mut out[..header_len]);
        w.u16_be(wire::CMD_PIPE_WRITE_DATA as u16)
            .map_err(|_| PipeError::BufferTooShort)?;
        w.u8(idx.sequence())
            .map_err(|_| PipeError::BufferTooShort)?;
        Ok(needed)
    }

    /// Writes the next new `CMD_PIPE_WRITE_DATA` frame into `out`.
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
        let request = self.requested.ok_or(PipeError::WrongPhase)?;
        let is_uncompressed = request.flags & wire::PIPE_FLAG_COMPRESSED as u8 == 0;
        let next_uncompressed_bytes = if is_uncompressed {
            let payload_len = u32::try_from(payload.len()).map_err(|_| PipeError::InvalidConfig)?;
            let next = self
                .uncompressed_bytes_queued
                .checked_add(payload_len)
                .ok_or(PipeError::InvalidConfig)?;
            if next > request.total_size {
                return Err(PipeError::InvalidConfig);
            }
            next
        } else {
            self.uncompressed_bytes_queued
        };
        let needed = 3 + payload.len();
        let slot = out.get_mut(..needed).ok_or(PipeError::BufferTooShort)?;
        let sack = self.sack.as_mut().ok_or(PipeError::WrongPhase)?;
        let idx = sack.reserve_next()?.ok_or(PipeError::WindowFull)?;
        self.in_flight += 1;
        self.uncompressed_bytes_queued = next_uncompressed_bytes;
        let mut w = WireWriter::new(slot);
        w.u16_be(wire::CMD_PIPE_WRITE_DATA as u16)
            .map_err(|_| PipeError::BufferTooShort)?;
        w.u8(idx.sequence())
            .map_err(|_| PipeError::BufferTooShort)?;
        w.write(payload).map_err(|_| PipeError::BufferTooShort)?;
        Ok((idx, needed))
    }

    /// Writes a retransmission `CMD_PIPE_WRITE_DATA` frame into `out`.
    pub fn retransmit_frame(
        &mut self,
        idx: FrameIndex,
        payload: &[u8],
        out: &mut [u8],
    ) -> Result<usize, PipeError> {
        if self.phase != Phase::Sending {
            return Err(PipeError::WrongPhase);
        }
        let sack = self.sack.as_ref().ok_or(PipeError::WrongPhase)?;
        if idx.logical() < sack.window_base().logical()
            || idx.logical() >= sack.next_to_send().logical()
        {
            return Err(PipeError::InvalidConfig);
        }
        let neg = self.negotiated.ok_or(PipeError::WrongPhase)?;
        if payload.len() > neg.effective_payload_cap {
            return Err(PipeError::InvalidConfig);
        }
        let needed = 3 + payload.len();
        let slot = out.get_mut(..needed).ok_or(PipeError::BufferTooShort)?;
        let mut w = WireWriter::new(slot);
        w.u16_be(wire::CMD_PIPE_WRITE_DATA as u16)
            .map_err(|_| PipeError::BufferTooShort)?;
        w.u8(idx.sequence())
            .map_err(|_| PipeError::BufferTooShort)?;
        w.write(payload).map_err(|_| PipeError::BufferTooShort)?;
        Ok(needed)
    }

    /// Writes `CMD_PIPE_WRITE_END` into `out` once all chunks are acked.
    pub fn encode_end(
        &mut self,
        refresh: PipeRefreshMode,
        new_etag: Option<u32>,
        out: &mut [u8],
    ) -> Result<usize, PipeError> {
        if self.phase != Phase::Sending {
            return Err(PipeError::WrongPhase);
        }
        if self.requested.is_some_and(|request| {
            request.flags & wire::PIPE_FLAG_COMPRESSED as u8 == 0
                && self.uncompressed_bytes_queued != request.total_size
        }) {
            return Err(PipeError::InvalidConfig);
        }
        if self
            .requested
            .is_some_and(|request| request.partial.is_some())
            && !new_etag.is_some_and(|etag| etag != 0)
        {
            return Err(PipeError::InvalidConfig);
        }
        if !self.all_acked() {
            return Err(PipeError::ChunksOutstanding);
        }
        let needed = if new_etag.is_some() { 7 } else { 3 };
        let slot = out.get_mut(..needed).ok_or(PipeError::BufferTooShort)?;
        let mut w = WireWriter::new(slot);
        let end_opcode = if self.is_drive_pipelined {
            wire::CMD_DIRECT_WRITE_END as u16
        } else {
            wire::CMD_PIPE_WRITE_END as u16
        };
        w.u16_be(end_opcode)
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
        // Firmware_Unified completes an uncompressed full transfer as soon as
        // total_size bytes arrive, then emits END ACK without an END command.
        if self.accepts_automatic_end()
            && frame == [wire::RESP_ACK as u8, wire::CMD_PIPE_WRITE_END as u8]
        {
            self.in_flight = 0;
            self.pending_etag = None;
            self.phase = Phase::WaitRefresh;
            return Ok(PipeEvent::EndAcked);
        }
        match self.phase {
            Phase::WaitStart => self.handle_start_reply(frame),
            Phase::Sending => self.handle_data_reply(frame),
            Phase::WaitEnd => self.handle_end_reply(frame),
            Phase::WaitRefresh => self.handle_refresh_reply(frame),
            Phase::Idle | Phase::Complete | Phase::Failed => Err(PipeError::WrongPhase),
        }
    }

    #[cfg(kani)]
    pub(crate) fn kani_handle_data_reply(&mut self, frame: &[u8]) -> Result<PipeEvent, PipeError> {
        self.handle_data_reply(frame)
    }

    #[cfg(kani)]
    pub(crate) fn kani_handle_end_reply(&mut self, frame: &[u8]) -> Result<PipeEvent, PipeError> {
        self.handle_end_reply(frame)
    }

    #[cfg(kani)]
    pub(crate) fn kani_handle_refresh_reply(
        &mut self,
        frame: &[u8],
    ) -> Result<PipeEvent, PipeError> {
        self.handle_refresh_reply(frame)
    }

    fn handle_start_reply(&mut self, frame: &[u8]) -> Result<PipeEvent, PipeError> {
        if self.is_drive_pipelined {
            let resp = ResponseDecoder::decode(
                wire::CommandOpcode(wire::CMD_DRIVE_WRITE_START as u16),
                SessionPhase::Reply,
                frame,
            )?;
            return match resp {
                Response::Ack { data, .. } => {
                    if data.len() < 3 {
                        self.phase = Phase::Failed;
                        return Err(PipeError::UnexpectedResponse);
                    }
                    let (planned_mode, planned_passes) =
                        self.drive_planned.ok_or(PipeError::WrongPhase)?;
                    let ack = DriveStartAck {
                        mode: data[0],
                        passes: data[1],
                        temp_c: data[2] as i8,
                    };
                    if let Err(mismatch) =
                        validate_drive_acceptance(planned_mode, planned_passes, ack)
                    {
                        self.phase = Phase::Failed;
                        return Err(PipeError::DriveAcceptanceMismatch(mismatch));
                    }
                    let req = self.requested.ok_or(PipeError::WrongPhase)?;
                    let effective_window = DRIVE_PIPELINED_DEFAULT_WINDOW;
                    let effective_ack_every = DRIVE_PIPELINED_DEFAULT_ACK_EVERY;
                    let effective_max_frame = req.client_max_frame;
                    let effective_payload_cap = usize::from(
                        effective_max_frame.saturating_sub(wire::PIPE_FRAME_OVERHEAD as u16),
                    );
                    let neg = PipeNegotiated {
                        version: wire::PIPE_VERSION as u8,
                        max_window: effective_window,
                        max_ack_every: effective_ack_every,
                        max_frame: effective_max_frame,
                        resp_flags: 0,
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
                    let disp = if u32::from(code) == wire::OD_ERR_DRIVE_UNSUPPORTED {
                        PipeDisposition::Replan
                    } else {
                        PipeDisposition::Terminal
                    };
                    Err(PipeError::StartRejected(PipeStartNack::Other(code), disp))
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
            };
        }
        let resp = ResponseDecoder::decode(
            wire::CommandOpcode(wire::CMD_PIPE_WRITE_START as u16),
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
                if !r.remaining().is_empty() || version != wire::PIPE_VERSION as u8 {
                    self.phase = Phase::Failed;
                    return Err(PipeError::UnexpectedResponse);
                }
                let req = self.requested.ok_or(PipeError::WrongPhase)?;
                if req.partial.is_some()
                    && resp_flags & wire::PIPE_RESP_FLAG_PARTIAL_ACCEPTED as u8 == 0
                {
                    self.phase = Phase::Failed;
                    return Err(PipeError::StartRejected(
                        PipeStartNack::PartialUnsupported,
                        PipeDisposition::Replan,
                    ));
                }
                let effective_window = req
                    .req_window
                    .min(max_window)
                    .clamp(PIPE_MIN_WINDOW, wire::PIPE_ACK_MASK_BITS as u8);
                let effective_ack_every = req
                    .req_ack_every
                    .min(max_ack_every)
                    .clamp(PIPE_MIN_WINDOW, effective_window);
                let effective_max_frame =
                    req.client_max_frame.min(max_frame).min(PIPE_MAX_FRAME_IP);
                let effective_payload_cap = usize::from(
                    effective_max_frame.saturating_sub(wire::PIPE_FRAME_OVERHEAD as u16),
                );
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

    fn apply_data_ack(&mut self, highest: u8, mask: u32) -> Result<PipeEvent, PipeError> {
        let negotiated = self.negotiated.ok_or(PipeError::WrongPhase)?;
        let selective_repeat =
            negotiated.resp_flags & wire::PIPE_RESP_FLAG_SELECTIVE_REPEAT as u8 != 0;
        let sack = self.sack.as_mut().ok_or(PipeError::WrongPhase)?;
        let update = match sack.apply_sack(highest, mask, selective_repeat) {
            Ok(update) => update,
            Err(error) => {
                if error == SackError::RetryBudgetExceeded {
                    self.phase = Phase::Failed;
                }
                return Err(error.into());
            }
        };
        self.in_flight = self
            .in_flight
            .saturating_sub(usize::from(update.newly_acked));
        Ok(PipeEvent::Acked(update))
    }

    fn handle_data_reply(&mut self, frame: &[u8]) -> Result<PipeEvent, PipeError> {
        let resp = ResponseDecoder::decode(
            wire::CommandOpcode(wire::CMD_PIPE_WRITE_DATA as u16),
            SessionPhase::Reply,
            frame,
        )?;
        match resp {
            Response::PipeDataAck { highest, mask } => self.apply_data_ack(highest, mask),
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
        // A tail-flush DATA SACK can arrive before the END ACK.
        let end_opcode = if self.is_drive_pipelined {
            wire::CMD_DIRECT_WRITE_END as u16
        } else {
            wire::CMD_PIPE_WRITE_END as u16
        };
        let resp = ResponseDecoder::decode(
            wire::CommandOpcode(end_opcode),
            SessionPhase::PipeEnd,
            frame,
        )?;
        match resp {
            Response::PipeDataAck { highest, mask } => self.apply_data_ack(highest, mask),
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
            wire::CommandOpcode(wire::CMD_PIPE_WRITE_END as u16),
            SessionPhase::Refresh,
            frame,
        )?;
        match resp {
            Response::RefreshSuccess => {
                self.committed_etag = self.pending_etag.filter(|&etag| etag != 0);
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

#[cfg(kani)]
mod proofs {
    use super::{PipeError, PipeEvent, PipePartial, PipeTransfer};

    #[kani::proof]
    fn partial_geometry_stays_inside_the_panel() {
        let partial = PipePartial {
            old_etag: kani::any(),
            x: kani::any(),
            y: kani::any(),
            w: kani::any(),
            h: kani::any(),
        };
        let width: u16 = kani::any();
        let height: u16 = kani::any();
        let size: u32 = kani::any();
        if partial.validate_for_panel(width, height, size) {
            assert!(partial.old_etag != 0 && partial.w != 0 && partial.h != 0);
            assert_eq!(partial.x & 7, 0);
            assert_eq!(partial.w & 7, 0);
            assert!(u32::from(partial.x) + u32::from(partial.w) <= u32::from(width));
            assert!(u32::from(partial.y) + u32::from(partial.h) <= u32::from(height));
            assert_eq!(size, u32::from(partial.w) * u32::from(partial.h) / 4);
        }
        kani::cover!(
            partial.x == 8
                && partial.y == 4
                && partial.w == 8
                && partial.h == 4
                && width == 16
                && height == 8
                && partial.old_etag == 1
                && size == 8
        );
    }

    #[kani::proof]
    fn proof_drive_pipelined_start_and_nack_disposition() {
        use super::{PipeDisposition, PipeError, PipeStartNack, PipeTransfer};
        use crate::direct::{DirectRefreshMode, DriveStartConfig};

        let mode: u8 = kani::any();
        let compressed: bool = kani::any();
        let nack_err: u8 = kani::any();

        let cfg = DriveStartConfig {
            mode,
            refresh: DirectRefreshMode::Full,
            flags: 0x02 | if compressed { 0x01 } else { 0x00 },
            reserved: 0,
            old_etag: None,
            rect: None,
            uncompressed_size: if compressed { Some(4) } else { None },
        };

        let mut tx = PipeTransfer::new();
        let mut out = [0u8; 16];
        let start_len = tx.start_drive_pipelined(cfg, 4, 64, &mut out).unwrap();
        assert_eq!(out[0], 0x00);
        assert_eq!(out[1], 0x85);
        assert_eq!(out[2], mode);
        assert_eq!(out[4] & 0x02, 0x02);
        assert_eq!(start_len, if compressed { 11 } else { 7 });

        let err = tx.handle_frame(&[0xFF, 0x85, nack_err, mode]).unwrap_err();
        let expected_disp = if nack_err == 0x05 {
            PipeDisposition::Replan
        } else {
            PipeDisposition::Terminal
        };
        assert_eq!(
            err,
            PipeError::StartRejected(PipeStartNack::Other(nack_err), expected_disp)
        );
        kani::cover!(compressed);
        kani::cover!(nack_err == 0x05);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_drive_pipelined_start_and_accept() {
        use super::{
            PipeEvent, PipeTransfer, DRIVE_PIPELINED_DEFAULT_ACK_EVERY,
            DRIVE_PIPELINED_DEFAULT_WINDOW,
        };
        use crate::direct::{DirectRefreshMode, DriveStartConfig};

        let mode: u8 = kani::any();
        let cfg = DriveStartConfig {
            mode,
            refresh: DirectRefreshMode::Full,
            flags: 0x02,
            reserved: 0,
            old_etag: None,
            rect: None,
            uncompressed_size: None,
        };

        let mut tx = PipeTransfer::new();
        let mut out = [0u8; 16];
        let Ok(start_len) = tx.start_drive_pipelined(cfg, 4, 64, &mut out) else {
            panic!("start_drive_pipelined failed");
        };
        assert!(start_len == 7);
        assert!(out[0] == 0x00 && out[1] == 0x85);

        let Ok(PipeEvent::Negotiated(neg)) = tx.handle_frame(&[0x00, 0x85, mode, 1, 20]) else {
            panic!("expected negotiated");
        };
        assert!(neg.effective_window == DRIVE_PIPELINED_DEFAULT_WINDOW);
        assert!(neg.effective_ack_every == DRIVE_PIPELINED_DEFAULT_ACK_EVERY);
        assert!(tx.can_send_new());
        kani::cover!(mode == 0);
        kani::cover!(mode != 0);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_drive_pipelined_accept_and_end_0x0072() {
        use super::{PipeEvent, PipeRefreshMode, PipeTransfer};

        let mut tx = PipeTransfer::kani_at_drive_phase(false, 4);
        let mut out = [0u8; 16];
        assert!(tx.can_send_new());

        let Ok((idx, data_len)) = tx.next_data_frame(&[1, 2, 3, 4], &mut out) else {
            panic!("next_data_frame failed");
        };
        assert!(idx.sequence() == 0);
        assert!(data_len == 7);
        let Ok(PipeEvent::Acked(_)) = tx.handle_frame(&[0x00, 0x81, 0, 1, 0, 0, 0]) else {
            panic!("sack failed");
        };

        let Ok(end_len) = tx.encode_end(PipeRefreshMode::Full, None, &mut out) else {
            panic!("encode_end failed");
        };
        assert!(end_len == 3);
        assert!(out[0] == 0x00 && out[1] == 0x72 && out[2] == 0x00);
        assert!(tx.handle_frame(&[0x00, 0x72]) == Ok(PipeEvent::EndAcked));
        kani::cover!(true);
    }

    #[kani::proof]
    fn proof_drive_ack_gates_data() {
        let planned_mode: u8 = kani::any();
        let planned_passes: u8 = kani::any();
        kani::assume(planned_passes > 0);
        let ack_mode: u8 = kani::any();
        let ack_passes: u8 = kani::any();
        let temp_c: u8 = kani::any();

        let mut tx = PipeTransfer::kani_at_drive_phase(true, 16);
        tx.drive_planned = Some((planned_mode, planned_passes));

        let res = tx.handle_frame(&[0x00, 0x85, ack_mode, ack_passes, temp_c]);
        if ack_mode != planned_mode || ack_passes != planned_passes {
            assert!(matches!(res, Err(PipeError::DriveAcceptanceMismatch(_))));
            assert!(tx.negotiated().is_none());
            let mut out = [0u8; 32];
            assert!(tx.next_data_frame(&[1, 2, 3, 4], &mut out) == Err(PipeError::WrongPhase));
            kani::cover!(ack_mode != planned_mode);
            kani::cover!(ack_mode == planned_mode && ack_passes != planned_passes);
        } else {
            assert!(matches!(res, Ok(PipeEvent::Negotiated(_))));
            assert!(tx.negotiated().is_some());
            kani::cover!(true);
        }
    }
}
