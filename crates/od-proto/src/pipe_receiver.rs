//! Sans-I/O device-side state machine for Pipe (`0x0080`–`0x0082`) uploads.

use crate::command::{Command, CommandDecodeError, CommandDecoder};
use crate::direct::DriveStartConfig;
use crate::direct_receiver::{DirectInflater, InflateError};
use crate::drive_modes::PartialRect;
use crate::generated::wire_constants::{self as wire, CommandOpcode};
use crate::pipe::{
    PipeRefreshMode, PipeStartConfig, PipeStartNack, DRIVE_PIPELINED_DEFAULT_ACK_EVERY,
    DRIVE_PIPELINED_DEFAULT_WINDOW, PIPE_MIN_WINDOW,
};
use crate::response::{EncodeError, PipeStartAck, ResponseEncoder};
use crate::sack::MAX_SACK_WINDOW;

const CURRENT_COMMAND_ENVELOPE_PREFIX: u8 = 0x00;

/// Transport-level negotiation ceilings advertised in `CMD_PIPE_WRITE_START` ACKs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PipeLimits {
    pub max_window: u8,
    pub max_ack_every: u8,
    pub max_frame: u16,
}

impl PipeLimits {
    pub const fn is_valid(self) -> bool {
        self.max_window >= PIPE_MIN_WINDOW
            && self.max_window <= wire::PIPE_ACK_MASK_BITS as u8
            && self.max_ack_every >= PIPE_MIN_WINDOW
            && self.max_ack_every <= self.max_window
            && self.max_frame > wire::PIPE_FRAME_OVERHEAD as u16
            && self.max_frame <= crate::pipe::PIPE_MAX_FRAME_IP
    }
}

/// Static panel, window, and capability configuration for [`PipeReceiver`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PipeReceiverConfig {
    pub panel_width: u16,
    pub panel_height: u16,
    pub expected_frame_bytes: u32,
    pub max_window: u8,
    pub max_ack_every: u8,
    pub max_frame: u16,
    pub supports_selective_repeat: bool,
    pub supports_compression: bool,
    pub supports_partial: bool,
    pub is_1bpp: bool,
    pub initial_etag: Option<u32>,
}

/// Current lifecycle phase of [`PipeReceiver`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeReceivePhase {
    Idle,
    Receiving,
    Refreshing,
    Complete,
    Failed,
}

/// Reason a Pipe command frame was rejected with a protocol NACK.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeReceiveReject {
    Start(PipeStartNack),
    WrongPhase,
    Overflow,
    Incomplete,
    InflateFailed,
    SinkFailed,
    UnsupportedCommand,
    InvalidCommand,
}

/// Event emitted by [`PipeReceiver::handle_frame`] or [`PipeReceiver::complete_refresh`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeReceiveEvent {
    Started {
        negotiated_window: u8,
        negotiated_ack_every: u8,
        payload_cap: usize,
        selective_repeat: bool,
        is_partial: bool,
        compressed: bool,
        expected_bytes: u32,
    },
    DataAccepted {
        delivered_bytes: u32,
        buffered_ooo: bool,
        duplicate_or_stale: bool,
        sack_emitted: bool,
    },
    AutoCommitRefreshRequested,
    RefreshRequested {
        refresh: PipeRefreshMode,
        pending_etag: Option<u32>,
    },
    Complete {
        committed_etag: Option<u32>,
    },
    RefreshTimeout,
    Rejected {
        reason: PipeReceiveReject,
    },
}

/// Result of processing one Pipe command frame or completing display refresh.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PipeReceiveOutcome {
    pub reply_len: usize,
    pub event: PipeReceiveEvent,
}

/// Fatal caller/API error from [`PipeReceiver`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeReceiveError {
    InvalidConfig,
    BufferTooShort,
    ReorderBufferTooShort,
    InvalidFrame,
    WrongPhase,
}

impl From<EncodeError> for PipeReceiveError {
    fn from(err: EncodeError) -> Self {
        match err {
            EncodeError::BufferTooShort => Self::BufferTooShort,
            EncodeError::InvalidOpcode | EncodeError::InvalidParameter => Self::InvalidFrame,
        }
    }
}

/// Allocation-free, zero-lifetime sans-I/O receiver for Pipe uploads.
///
/// Supports both Go-Back-N (`supports_selective_repeat = false`, zero reorder RAM)
/// and Selective Repeat (`supports_selective_repeat = true`, caller-supplied per-call
/// `reorder: &mut [u8]` ring).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PipeReceiver {
    panel_width: u16,
    panel_height: u16,
    expected_frame_bytes: u32,
    max_window: u8,
    max_ack_every: u8,
    max_frame: u16,
    supports_selective_repeat: bool,
    supports_compression: bool,
    supports_partial: bool,
    is_1bpp: bool,

    phase: PipeReceivePhase,
    effective_window: u8,
    effective_ack_every: u8,
    payload_cap: u16,
    selective_repeat: bool,
    compressed: bool,
    is_partial: bool,
    drive_pipelined: bool,
    active_partial_rect: Option<PartialRect>,
    frames_since_ack: u8,

    logical_base: u32,
    buffered_mask: u32,
    slot_lens: [u16; MAX_SACK_WINDOW],
    expected_bytes: u32,
    written_bytes: u32,
    pending_etag: Option<u32>,
    committed_etag: Option<u32>,
}

/// Compute the OpenDisplay PIPE SACK `ack_mask` for `contiguous_count`
/// consecutively received frames (`seq 0..contiguous_count`).
///
/// Bit `k` (`0..32`) represents frame `highest - 1 - k`, so all `prefix_bits`
/// preceding frames are set to `1`.
pub const fn contiguous_sack_mask(contiguous_count: u32) -> u32 {
    let prefix_bits = if contiguous_count == 0 {
        0
    } else if contiguous_count > 32 {
        32
    } else {
        contiguous_count - 1
    };
    if prefix_bits == 32 {
        u32::MAX
    } else {
        (1u32 << prefix_bits) - 1
    }
}

impl PipeReceiver {
    /// Creates a new receiver in [`PipeReceivePhase::Idle`].
    pub const fn new(config: PipeReceiverConfig) -> Result<Self, PipeReceiveError> {
        let limits = PipeLimits {
            max_window: config.max_window,
            max_ack_every: config.max_ack_every,
            max_frame: config.max_frame,
        };
        if config.panel_width == 0
            || config.panel_height == 0
            || config.expected_frame_bytes == 0
            || !limits.is_valid()
        {
            return Err(PipeReceiveError::InvalidConfig);
        }
        Ok(Self {
            panel_width: config.panel_width,
            panel_height: config.panel_height,
            expected_frame_bytes: config.expected_frame_bytes,
            max_window: config.max_window,
            max_ack_every: config.max_ack_every,
            max_frame: config.max_frame,
            supports_selective_repeat: config.supports_selective_repeat,
            supports_compression: config.supports_compression,
            supports_partial: config.supports_partial,
            is_1bpp: config.is_1bpp,
            phase: PipeReceivePhase::Idle,
            effective_window: 0,
            effective_ack_every: 0,
            payload_cap: 0,
            selective_repeat: false,
            compressed: false,
            is_partial: false,
            drive_pipelined: false,
            active_partial_rect: None,
            frames_since_ack: 0,
            logical_base: 0,
            buffered_mask: 0,
            slot_lens: [0; MAX_SACK_WINDOW],
            expected_bytes: 0,
            written_bytes: 0,
            pending_etag: None,
            committed_etag: config.initial_etag,
        })
    }

    pub const fn phase(&self) -> PipeReceivePhase {
        self.phase
    }

    /// Updates transport negotiation ceilings while no Pipe transfer is active.
    /// Leaves existing limits untouched on error.
    pub fn set_limits(&mut self, limits: PipeLimits) -> Result<(), PipeReceiveError> {
        if !limits.is_valid() {
            return Err(PipeReceiveError::InvalidConfig);
        }
        if !matches!(
            self.phase,
            PipeReceivePhase::Idle | PipeReceivePhase::Complete | PipeReceivePhase::Failed
        ) {
            return Err(PipeReceiveError::WrongPhase);
        }
        self.max_window = limits.max_window;
        self.max_ack_every = limits.max_ack_every;
        self.max_frame = limits.max_frame;
        Ok(())
    }

    pub const fn expected_seq(&self) -> u8 {
        self.logical_base as u8
    }

    pub const fn written_bytes(&self) -> u32 {
        self.written_bytes
    }

    pub const fn active_partial_rect(&self) -> Option<PartialRect> {
        self.active_partial_rect
    }

    /// Returns `true` when frames have been accepted since the last SACK was emitted.
    pub const fn has_pending_sack(&self) -> bool {
        matches!(self.phase, PipeReceivePhase::Receiving) && self.frames_since_ack > 0
    }

    /// Emits a gratuitous SACK for unacknowledged accepted frames (e.g., on an idle
    /// firmware timer when `ack_every > 1` leaves a short tail).
    ///
    /// Returns `Ok(0)` without mutating `out` if no frames are awaiting acknowledgement.
    /// On `Err(PipeReceiveError::BufferTooShort)`, both `out` and `has_pending_sack()`
    /// remain unchanged.
    pub fn encode_idle_sack(&mut self, out: &mut [u8]) -> Result<usize, PipeReceiveError> {
        if !self.has_pending_sack() {
            return Ok(0);
        }
        let n = self.encode_sack(out)?;
        self.frames_since_ack = 0;
        Ok(n)
    }

    pub const fn expected_bytes(&self) -> u32 {
        self.expected_bytes
    }

    /// Negotiated `ack_every` cadence (`>= 1`) while receiving a pipelined upload,
    /// or `0` when idle.
    pub const fn effective_ack_every(&self) -> u8 {
        if matches!(self.phase, PipeReceivePhase::Receiving) {
            self.effective_ack_every
        } else {
            0
        }
    }

    pub const fn committed_etag(&self) -> Option<u32> {
        self.committed_etag
    }

    /// Synchronize the committed ETag from a sibling receiver (e.g. Direct)
    /// after a successful refresh so Direct and Pipe partial checks stay coherent.
    pub fn set_committed_etag(&mut self, etag: Option<u32>) {
        self.committed_etag = etag;
    }

    /// Required byte length of the per-call `reorder` slice for the active Selective Repeat
    /// session (`0` for Go-Back-N or while `Idle`).
    pub const fn required_reorder_len(&self) -> usize {
        if self.selective_repeat {
            (self.effective_window as usize) * (self.payload_cap as usize)
        } else {
            0
        }
    }

    pub const fn is_drive_pipelined(&self) -> bool {
        self.drive_pipelined
    }

    /// Resets active transfer state to [`PipeReceivePhase::Idle`], preserving `committed_etag`.
    pub fn reset(&mut self) {
        self.phase = PipeReceivePhase::Idle;
        self.effective_window = 0;
        self.effective_ack_every = 0;
        self.payload_cap = 0;
        self.selective_repeat = false;
        self.compressed = false;
        self.is_partial = false;
        self.drive_pipelined = false;
        self.active_partial_rect = None;
        self.frames_since_ack = 0;
        self.logical_base = 0;
        self.buffered_mask = 0;
        self.slot_lens = [0; MAX_SACK_WINDOW];
        self.expected_bytes = 0;
        self.written_bytes = 0;
        self.pending_etag = None;
    }

    /// Processes one host-to-device Pipe command frame, using caller-supplied `reorder`
    /// storage (required for Selective Repeat out-of-order buffering) and `out` reply buffer.
    pub fn handle_frame<I: DirectInflater, E>(
        &mut self,
        frame: &[u8],
        inflater: &mut I,
        reorder: &mut [u8],
        out: &mut [u8],
        mut on_data: impl FnMut(u32, &[u8]) -> Result<(), E>,
    ) -> Result<PipeReceiveOutcome, PipeReceiveError> {
        if frame.len() < 2 || frame[0] != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Err(PipeReceiveError::InvalidFrame);
        }
        let op_byte = frame[1];
        let op = CommandOpcode(u16::from(op_byte));
        if out.len() < 2 {
            return Err(PipeReceiveError::BufferTooShort);
        }

        if self.phase == PipeReceivePhase::Refreshing
            && u32::from(op_byte) == wire::CMD_PIPE_WRITE_DATA
        {
            return match CommandDecoder::decode_pipe(frame) {
                Ok(Command::PipeWriteData { .. }) => Ok(PipeReceiveOutcome {
                    reply_len: 0,
                    event: PipeReceiveEvent::DataAccepted {
                        delivered_bytes: 0,
                        buffered_ooo: false,
                        duplicate_or_stale: true,
                        sack_emitted: false,
                    },
                }),
                _ => self.reject_nack(op, out, PipeReceiveReject::WrongPhase),
            };
        }

        if matches!(
            self.phase,
            PipeReceivePhase::Refreshing | PipeReceivePhase::Complete | PipeReceivePhase::Failed
        ) {
            return self.reject_nack(op, out, PipeReceiveReject::WrongPhase);
        }

        let cmd = if self.drive_pipelined && u32::from(op_byte) == wire::CMD_DIRECT_WRITE_END {
            match CommandDecoder::decode_direct(frame) {
                Ok(Command::DirectWriteEnd(end)) => {
                    let refresh = match end.refresh {
                        crate::direct::DirectRefreshMode::Full => PipeRefreshMode::Full,
                        crate::direct::DirectRefreshMode::Fast => PipeRefreshMode::Fast,
                        crate::direct::DirectRefreshMode::Partial => PipeRefreshMode::Partial,
                    };
                    Command::PipeWriteEnd {
                        refresh,
                        new_etag: end.new_etag,
                    }
                }
                _ => return self.reject_nack(op, out, PipeReceiveReject::InvalidCommand),
            }
        } else {
            match CommandDecoder::decode_pipe(frame) {
                Ok(cmd) => cmd,
                Err(CommandDecodeError::InvalidPipePartial(nack))
                    if u32::from(op_byte) == wire::CMD_PIPE_WRITE_START =>
                {
                    return self.reject_start(nack, out);
                }
                Err(CommandDecodeError::InvalidConfig | CommandDecodeError::Truncated)
                    if u32::from(op_byte) == wire::CMD_PIPE_WRITE_START =>
                {
                    let nack = if frame.len() >= 4
                        && frame[2] == wire::PIPE_VERSION as u8
                        && (frame[3]
                            & !((wire::PIPE_FLAG_COMPRESSED | wire::PIPE_FLAG_PARTIAL) as u8))
                            != 0
                    {
                        PipeStartNack::UnknownFlag
                    } else {
                        PipeStartNack::BadHeader
                    };
                    return self.reject_start(nack, out);
                }
                Err(CommandDecodeError::UnknownOpcode) => {
                    return self.reject_nack(op, out, PipeReceiveReject::UnsupportedCommand);
                }
                Err(_) => {
                    return self.reject_nack(op, out, PipeReceiveReject::InvalidCommand);
                }
            }
        };

        match (self.phase, cmd) {
            (PipeReceivePhase::Idle, Command::PipeWriteStart(cfg)) => {
                self.handle_start(cfg, inflater, out)
            }
            (
                PipeReceivePhase::Idle,
                Command::PipeWriteData { .. } | Command::PipeWriteEnd { .. },
            ) => self.reject_nack(op, out, PipeReceiveReject::WrongPhase),
            (PipeReceivePhase::Receiving, Command::PipeWriteStart(_)) => {
                self.reject_nack(op, out, PipeReceiveReject::WrongPhase)
            }
            (PipeReceivePhase::Receiving, Command::PipeWriteData { seq, data }) => {
                self.handle_data(seq, data, inflater, reorder, out, &mut on_data)
            }
            (PipeReceivePhase::Receiving, Command::PipeWriteEnd { refresh, new_etag }) => {
                self.handle_end(refresh, new_etag, inflater, out, &mut on_data)
            }
            _ => self.reject_nack(op, out, PipeReceiveReject::UnsupportedCommand),
        }
    }

    /// Async variant of [`Self::handle_frame`] that streams uncompressed and
    /// pull-inflated chunks to an async `on_data` sink.
    pub async fn handle_frame_async<I, E, F>(
        &mut self,
        frame: &[u8],
        inflater: &mut I,
        reorder: &mut [u8],
        out: &mut [u8],
        chunk_buf: &mut [u8],
        mut on_data: F,
    ) -> Result<PipeReceiveOutcome, PipeReceiveError>
    where
        I: DirectInflater,
        F: core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), E>,
    {
        if frame.len() < 2 || frame[0] != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Err(PipeReceiveError::InvalidFrame);
        }
        let op_byte = frame[1];
        let op = CommandOpcode(u16::from(op_byte));
        if out.len() < 2 {
            return Err(PipeReceiveError::BufferTooShort);
        }

        if self.phase == PipeReceivePhase::Refreshing
            && u32::from(op_byte) == wire::CMD_PIPE_WRITE_DATA
        {
            return match CommandDecoder::decode_pipe(frame) {
                Ok(Command::PipeWriteData { .. }) => Ok(PipeReceiveOutcome {
                    reply_len: 0,
                    event: PipeReceiveEvent::DataAccepted {
                        delivered_bytes: 0,
                        buffered_ooo: false,
                        duplicate_or_stale: true,
                        sack_emitted: false,
                    },
                }),
                _ => self.reject_nack(op, out, PipeReceiveReject::WrongPhase),
            };
        }

        if matches!(
            self.phase,
            PipeReceivePhase::Refreshing | PipeReceivePhase::Complete | PipeReceivePhase::Failed
        ) {
            return self.reject_nack(op, out, PipeReceiveReject::WrongPhase);
        }

        let cmd = if self.drive_pipelined && u32::from(op_byte) == wire::CMD_DIRECT_WRITE_END {
            match CommandDecoder::decode_direct(frame) {
                Ok(Command::DirectWriteEnd(end)) => {
                    let refresh = match end.refresh {
                        crate::direct::DirectRefreshMode::Full => PipeRefreshMode::Full,
                        crate::direct::DirectRefreshMode::Fast => PipeRefreshMode::Fast,
                        crate::direct::DirectRefreshMode::Partial => PipeRefreshMode::Partial,
                    };
                    Command::PipeWriteEnd {
                        refresh,
                        new_etag: end.new_etag,
                    }
                }
                _ => return self.reject_nack(op, out, PipeReceiveReject::InvalidCommand),
            }
        } else {
            match CommandDecoder::decode_pipe(frame) {
                Ok(cmd) => cmd,
                Err(CommandDecodeError::InvalidPipePartial(nack))
                    if u32::from(op_byte) == wire::CMD_PIPE_WRITE_START =>
                {
                    return self.reject_start(nack, out);
                }
                Err(CommandDecodeError::InvalidConfig | CommandDecodeError::Truncated)
                    if u32::from(op_byte) == wire::CMD_PIPE_WRITE_START =>
                {
                    let nack = if frame.len() >= 4
                        && frame[2] == wire::PIPE_VERSION as u8
                        && (frame[3]
                            & !((wire::PIPE_FLAG_COMPRESSED | wire::PIPE_FLAG_PARTIAL) as u8))
                            != 0
                    {
                        PipeStartNack::UnknownFlag
                    } else {
                        PipeStartNack::BadHeader
                    };
                    return self.reject_start(nack, out);
                }
                Err(CommandDecodeError::UnknownOpcode) => {
                    return self.reject_nack(op, out, PipeReceiveReject::UnsupportedCommand);
                }
                Err(_) => {
                    return self.reject_nack(op, out, PipeReceiveReject::InvalidCommand);
                }
            }
        };

        match (self.phase, cmd) {
            (PipeReceivePhase::Idle, Command::PipeWriteStart(cfg)) => {
                self.handle_start(cfg, inflater, out)
            }
            (
                PipeReceivePhase::Idle,
                Command::PipeWriteData { .. } | Command::PipeWriteEnd { .. },
            ) => self.reject_nack(op, out, PipeReceiveReject::WrongPhase),
            (PipeReceivePhase::Receiving, Command::PipeWriteStart(_)) => {
                self.reject_nack(op, out, PipeReceiveReject::WrongPhase)
            }
            (PipeReceivePhase::Receiving, Command::PipeWriteData { seq, data }) => {
                self.handle_data_async(seq, data, inflater, reorder, out, chunk_buf, &mut on_data)
                    .await
            }
            (PipeReceivePhase::Receiving, Command::PipeWriteEnd { refresh, new_etag }) => {
                self.handle_end_async(refresh, new_etag, inflater, out, chunk_buf, &mut on_data)
                    .await
            }
            _ => self.reject_nack(op, out, PipeReceiveReject::UnsupportedCommand),
        }
    }

    /// Completes display refresh after [`PipeReceiveEvent::AutoCommitRefreshRequested`]
    /// or [`PipeReceiveEvent::RefreshRequested`].
    pub fn complete_refresh(
        &mut self,
        success: bool,
        out: &mut [u8],
    ) -> Result<PipeReceiveOutcome, PipeReceiveError> {
        if self.phase != PipeReceivePhase::Refreshing {
            return Err(PipeReceiveError::WrongPhase);
        }
        let reply_len = if success {
            ResponseEncoder::encode_refresh_success(out)?
        } else {
            ResponseEncoder::encode_refresh_timeout(out)?
        };
        if success {
            self.committed_etag = self.pending_etag;
            self.pending_etag = None;
            self.phase = PipeReceivePhase::Complete;
            Ok(PipeReceiveOutcome {
                reply_len,
                event: PipeReceiveEvent::Complete {
                    committed_etag: self.committed_etag,
                },
            })
        } else {
            self.pending_etag = None;
            self.phase = PipeReceivePhase::Failed;
            Ok(PipeReceiveOutcome {
                reply_len,
                event: PipeReceiveEvent::RefreshTimeout,
            })
        }
    }

    fn handle_start<I: DirectInflater>(
        &mut self,
        cfg: PipeStartConfig,
        inflater: &mut I,
        out: &mut [u8],
    ) -> Result<PipeReceiveOutcome, PipeReceiveError> {
        let compressed = (cfg.flags & wire::PIPE_FLAG_COMPRESSED as u8) != 0;
        let is_partial = (cfg.flags & wire::PIPE_FLAG_PARTIAL as u8) != 0;

        if is_partial {
            if !self.supports_partial || !self.is_1bpp {
                return self.reject_start(PipeStartNack::PartialUnsupported, out);
            }
            let Some(p) = cfg.partial else {
                return self.reject_start(PipeStartNack::BadHeader, out);
            };
            if self.committed_etag != Some(p.old_etag) {
                return self.reject_start(PipeStartNack::EtagMismatch, out);
            }
            if let Err(nack) =
                p.validate_for_panel_reason(self.panel_width, self.panel_height, cfg.total_size)
            {
                return self.reject_start(nack, out);
            }
        } else {
            if cfg.partial.is_some() {
                return self.reject_start(PipeStartNack::BadHeader, out);
            }
            if cfg.total_size != self.expected_frame_bytes {
                return self.reject_start(PipeStartNack::SizeMismatch, out);
            }
        }

        if compressed && !self.supports_compression {
            return self.reject_start(PipeStartNack::UnknownFlag, out);
        }

        let effective_window = cfg
            .req_window
            .min(self.max_window)
            .clamp(PIPE_MIN_WINDOW, wire::PIPE_ACK_MASK_BITS as u8);
        let effective_ack_every = cfg
            .req_ack_every
            .min(self.max_ack_every)
            .clamp(PIPE_MIN_WINDOW, effective_window);
        let effective_max_frame = cfg
            .client_max_frame
            .min(self.max_frame)
            .min(crate::pipe::PIPE_MAX_FRAME_IP);
        let payload_cap = effective_max_frame.saturating_sub(wire::PIPE_FRAME_OVERHEAD as u16);
        if payload_cap == 0 {
            return self.reject_start(PipeStartNack::BadHeader, out);
        }
        if out.len() < 8 {
            return Err(PipeReceiveError::BufferTooShort);
        }
        if compressed && inflater.begin(cfg.total_size).is_err() {
            inflater.reset();
            return self.reject_start(PipeStartNack::UnknownFlag, out);
        }

        let selective_repeat = self.supports_selective_repeat;
        let mut resp_flags = if selective_repeat {
            wire::PIPE_RESP_FLAG_SELECTIVE_REPEAT as u8
        } else {
            0
        };
        if is_partial {
            resp_flags |= wire::PIPE_RESP_FLAG_PARTIAL_ACCEPTED as u8;
        }

        let ack = PipeStartAck {
            max_window: effective_window,
            max_ack_every: effective_ack_every,
            max_frame: effective_max_frame,
            resp_flags,
        };
        let reply_len = match ResponseEncoder::encode_pipe_start_ack(ack, out) {
            Ok(n) => n,
            Err(e) => {
                if compressed {
                    inflater.reset();
                }
                return Err(e.into());
            }
        };

        self.phase = PipeReceivePhase::Receiving;
        self.effective_window = effective_window;
        self.effective_ack_every = effective_ack_every;
        self.payload_cap = payload_cap;
        self.selective_repeat = selective_repeat;
        self.compressed = compressed;
        self.is_partial = is_partial;
        self.active_partial_rect = if is_partial {
            cfg.partial.map(|p| PartialRect {
                x: p.x,
                y: p.y,
                w: p.w,
                h: p.h,
            })
        } else {
            None
        };
        self.frames_since_ack = 0;
        self.logical_base = 0;
        self.buffered_mask = 0;
        self.slot_lens = [0; MAX_SACK_WINDOW];
        self.expected_bytes = cfg.total_size;
        self.written_bytes = 0;
        self.pending_etag = None;

        Ok(PipeReceiveOutcome {
            reply_len,
            event: PipeReceiveEvent::Started {
                negotiated_window: effective_window,
                negotiated_ack_every: effective_ack_every,
                payload_cap: usize::from(payload_cap),
                selective_repeat,
                is_partial,
                compressed,
                expected_bytes: cfg.total_size,
            },
        })
    }

    fn handle_data<I: DirectInflater, E>(
        &mut self,
        seq: u8,
        data: &[u8],
        inflater: &mut I,
        reorder: &mut [u8],
        out: &mut [u8],
        on_data: &mut impl FnMut(u32, &[u8]) -> Result<(), E>,
    ) -> Result<PipeReceiveOutcome, PipeReceiveError> {
        let op = CommandOpcode(wire::CMD_PIPE_WRITE_DATA as u16);
        let cap = usize::from(self.payload_cap);
        if data.len() > cap {
            return self.reject_nack(op, out, PipeReceiveReject::Overflow);
        }

        let delta = seq.wrapping_sub(self.expected_seq());
        if delta == 0 {
            if self.selective_repeat
                && self.buffered_mask != 0
                && reorder.len() < self.required_reorder_len()
            {
                return Err(PipeReceiveError::ReorderBufferTooShort);
            }
            if out.len() < 7 {
                return Err(PipeReceiveError::BufferTooShort);
            }

            let start_written = self.written_bytes;
            if let Err(reject) = self.deliver_payload(data, inflater, on_data) {
                if self.compressed || reject != PipeReceiveReject::Overflow {
                    if self.compressed {
                        inflater.reset();
                    }
                    self.phase = PipeReceivePhase::Failed;
                    self.pending_etag = None;
                    self.buffered_mask = 0;
                    self.slot_lens = [0; MAX_SACK_WINDOW];
                }
                return self.reject_nack(op, out, reject);
            }
            let Some(next_base) = self.logical_base.checked_add(1) else {
                self.phase = PipeReceivePhase::Failed;
                return self.reject_nack(op, out, PipeReceiveReject::Overflow);
            };
            self.logical_base = next_base;
            self.frames_since_ack = self.frames_since_ack.saturating_add(1);

            if self.selective_repeat {
                while (self.buffered_mask & 1) != 0 {
                    let slot = (self.logical_base % u32::from(self.effective_window)) as usize;
                    let slot_len = usize::from(self.slot_lens[slot]);
                    let offset = slot * cap;
                    let buffered_slice = &reorder[offset..offset + slot_len];
                    if let Err(reject) = self.deliver_payload(buffered_slice, inflater, on_data) {
                        if self.compressed {
                            inflater.reset();
                        }
                        self.phase = PipeReceivePhase::Failed;
                        self.pending_etag = None;
                        self.buffered_mask = 0;
                        self.slot_lens = [0; MAX_SACK_WINDOW];
                        return self.reject_nack(op, out, reject);
                    }
                    self.buffered_mask >>= 1;
                    self.slot_lens[slot] = 0;
                    let Some(next_base) = self.logical_base.checked_add(1) else {
                        self.phase = PipeReceivePhase::Failed;
                        return self.reject_nack(op, out, PipeReceiveReject::Overflow);
                    };
                    self.logical_base = next_base;
                    self.frames_since_ack = self.frames_since_ack.saturating_add(1);
                }
                self.buffered_mask >>= 1;
            }

            let delivered_bytes = self.written_bytes - start_written;
            if !self.compressed
                && !self.is_partial
                && !self.drive_pipelined
                && self.written_bytes == self.expected_bytes
                && self.buffered_mask == 0
            {
                let end_opcode = if self.drive_pipelined {
                    CommandOpcode(wire::CMD_DIRECT_WRITE_END as u16)
                } else {
                    CommandOpcode(wire::CMD_PIPE_WRITE_END as u16)
                };
                let reply_len = ResponseEncoder::encode_ack(end_opcode, &[], out)?;
                self.pending_etag = None;
                self.phase = PipeReceivePhase::Refreshing;
                return Ok(PipeReceiveOutcome {
                    reply_len,
                    event: PipeReceiveEvent::AutoCommitRefreshRequested,
                });
            }

            let should_ack = self.frames_since_ack >= self.effective_ack_every
                || self.buffered_mask != 0
                || (self.logical_base == 1 && self.frames_since_ack == 1)
                || self.written_bytes == self.expected_bytes;
            let reply_len = if should_ack {
                self.frames_since_ack = 0;
                self.encode_sack(out)?
            } else {
                0
            };
            return Ok(PipeReceiveOutcome {
                reply_len,
                event: PipeReceiveEvent::DataAccepted {
                    delivered_bytes,
                    buffered_ooo: false,
                    duplicate_or_stale: false,
                    sack_emitted: should_ack,
                },
            });
        }

        if delta < self.effective_window {
            if !self.selective_repeat {
                let (reply_len, sack_emitted) = if self.logical_base > 0 {
                    (self.encode_sack(out)?, true)
                } else {
                    (0, false)
                };
                return Ok(PipeReceiveOutcome {
                    reply_len,
                    event: PipeReceiveEvent::DataAccepted {
                        delivered_bytes: 0,
                        buffered_ooo: false,
                        duplicate_or_stale: true,
                        sack_emitted,
                    },
                });
            }

            if reorder.len() < self.required_reorder_len() {
                return Err(PipeReceiveError::ReorderBufferTooShort);
            }
            if out.len() < 7 {
                return Err(PipeReceiveError::BufferTooShort);
            }

            let bit = 1u32 << (delta - 1);
            let duplicate = (self.buffered_mask & bit) != 0;
            if !duplicate {
                let slot = (self.logical_base.wrapping_add(u32::from(delta))
                    % u32::from(self.effective_window)) as usize;
                let offset = slot * cap;
                reorder[offset..offset + data.len()].copy_from_slice(data);
                self.slot_lens[slot] = data.len() as u16;
                self.buffered_mask |= bit;
            }
            self.frames_since_ack = 0;
            let reply_len = self.encode_sack(out)?;
            return Ok(PipeReceiveOutcome {
                reply_len,
                event: PipeReceiveEvent::DataAccepted {
                    delivered_bytes: 0,
                    buffered_ooo: !duplicate,
                    duplicate_or_stale: duplicate,
                    sack_emitted: true,
                },
            });
        }

        // Stale or out-of-window sequence: drop without modifying sink or window.
        let (reply_len, sack_emitted) = if self.logical_base > 0 || self.buffered_mask != 0 {
            (self.encode_sack(out)?, true)
        } else {
            (0, false)
        };
        Ok(PipeReceiveOutcome {
            reply_len,
            event: PipeReceiveEvent::DataAccepted {
                delivered_bytes: 0,
                buffered_ooo: false,
                duplicate_or_stale: true,
                sack_emitted,
            },
        })
    }

    /// Starts a `CMD_DRIVE_WRITE_START` (`0x0085`) pipelined (`0x0081` DATA + `0x0072` END) session.
    pub fn begin_drive_pipelined<I: DirectInflater>(
        &mut self,
        cfg: DriveStartConfig,
        resolved_passes: u8,
        expected_bytes: u32,
        temp_c: i8,
        inflater: &mut I,
        out: &mut [u8],
    ) -> Result<PipeReceiveOutcome, PipeReceiveError> {
        if !matches!(
            self.phase,
            PipeReceivePhase::Idle | PipeReceivePhase::Complete | PipeReceivePhase::Failed
        ) {
            return Err(PipeReceiveError::WrongPhase);
        }
        if !cfg.is_valid() || (cfg.flags & (wire::DRIVE_WRITE_FLAG_PIPELINED as u8)) == 0 {
            let reply_len = ResponseEncoder::encode_drive_start_nack(
                wire::OD_ERR_DRIVE_BAD_ARGS as u8,
                cfg.mode,
                out,
            )?;
            return Ok(PipeReceiveOutcome {
                reply_len,
                event: PipeReceiveEvent::Rejected {
                    reason: PipeReceiveReject::InvalidCommand,
                },
            });
        }
        if (cfg.flags & 0x04) != 0 {
            let reply_len = ResponseEncoder::encode_drive_start_nack(
                wire::OD_ERR_DRIVE_UNSUPPORTED as u8,
                cfg.mode,
                out,
            )?;
            return Ok(PipeReceiveOutcome {
                reply_len,
                event: PipeReceiveEvent::Rejected {
                    reason: PipeReceiveReject::UnsupportedCommand,
                },
            });
        }
        if let Some(old_etag) = cfg.old_etag {
            if old_etag != 0 && self.committed_etag != Some(old_etag) {
                let reply_len = ResponseEncoder::encode_drive_start_nack(
                    wire::OD_ERR_DRIVE_ETAG_MISMATCH as u8,
                    cfg.mode,
                    out,
                )?;
                return Ok(PipeReceiveOutcome {
                    reply_len,
                    event: PipeReceiveEvent::Rejected {
                        reason: PipeReceiveReject::Start(PipeStartNack::EtagMismatch),
                    },
                });
            }
        }
        let compressed = (cfg.flags & (wire::DRIVE_WRITE_FLAG_COMPRESSED as u8)) != 0;
        if compressed {
            if !self.supports_compression {
                let reply_len = ResponseEncoder::encode_drive_start_nack(
                    wire::OD_ERR_DRIVE_UNSUPPORTED as u8,
                    cfg.mode,
                    out,
                )?;
                return Ok(PipeReceiveOutcome {
                    reply_len,
                    event: PipeReceiveEvent::Rejected {
                        reason: PipeReceiveReject::UnsupportedCommand,
                    },
                });
            }
            if cfg.uncompressed_size != Some(expected_bytes)
                || inflater.begin(expected_bytes).is_err()
            {
                inflater.reset();
                let reply_len = ResponseEncoder::encode_drive_start_nack(
                    wire::OD_ERR_DRIVE_BAD_SIZE as u8,
                    cfg.mode,
                    out,
                )?;
                return Ok(PipeReceiveOutcome {
                    reply_len,
                    event: PipeReceiveEvent::Rejected {
                        reason: PipeReceiveReject::InvalidCommand,
                    },
                });
            }
        } else {
            inflater.reset();
        }

        let effective_window = DRIVE_PIPELINED_DEFAULT_WINDOW.min(self.max_window);
        let effective_ack_every = DRIVE_PIPELINED_DEFAULT_ACK_EVERY
            .min(self.max_ack_every)
            .min(effective_window);
        let payload_cap = self
            .max_frame
            .saturating_sub(wire::PIPE_FRAME_OVERHEAD as u16);
        let reply_len =
            ResponseEncoder::encode_drive_start_ack(cfg.mode, resolved_passes, temp_c, out)?;

        self.phase = PipeReceivePhase::Receiving;
        self.effective_window = effective_window;
        self.effective_ack_every = effective_ack_every;
        self.payload_cap = payload_cap;
        self.selective_repeat = self.supports_selective_repeat;
        self.compressed = compressed;
        self.is_partial = cfg.rect.is_some();
        self.drive_pipelined = true;
        self.active_partial_rect = cfg.rect;
        self.frames_since_ack = 0;
        self.logical_base = 0;
        self.buffered_mask = 0;
        self.slot_lens = [0; MAX_SACK_WINDOW];
        self.expected_bytes = expected_bytes;
        self.written_bytes = 0;
        self.pending_etag = None;

        Ok(PipeReceiveOutcome {
            reply_len,
            event: PipeReceiveEvent::Started {
                negotiated_window: effective_window,
                negotiated_ack_every: effective_ack_every,
                payload_cap: usize::from(payload_cap),
                selective_repeat: self.selective_repeat,
                is_partial: self.is_partial,
                compressed,
                expected_bytes,
            },
        })
    }

    const fn end_opcode(&self) -> CommandOpcode {
        if self.drive_pipelined {
            CommandOpcode(wire::CMD_DIRECT_WRITE_END as u16)
        } else {
            CommandOpcode(wire::CMD_PIPE_WRITE_END as u16)
        }
    }

    fn handle_end<I: DirectInflater, E>(
        &mut self,
        refresh: PipeRefreshMode,
        new_etag: Option<u32>,
        inflater: &mut I,
        out: &mut [u8],
        on_data: &mut impl FnMut(u32, &[u8]) -> Result<(), E>,
    ) -> Result<PipeReceiveOutcome, PipeReceiveError> {
        let op = self.end_opcode();
        if self.buffered_mask != 0 {
            self.phase = PipeReceivePhase::Failed;
            self.pending_etag = None;
            self.buffered_mask = 0;
            self.slot_lens = [0; MAX_SACK_WINDOW];
            return self.reject_nack(op, out, PipeReceiveReject::Incomplete);
        }
        if self.compressed {
            if let Err(reject) = self.finish_compressed(inflater, on_data) {
                inflater.reset();
                self.phase = PipeReceivePhase::Failed;
                self.pending_etag = None;
                self.buffered_mask = 0;
                self.slot_lens = [0; MAX_SACK_WINDOW];
                return self.reject_nack(op, out, reject);
            }
        }
        if self.written_bytes != self.expected_bytes {
            self.phase = PipeReceivePhase::Failed;
            self.pending_etag = None;
            self.buffered_mask = 0;
            self.slot_lens = [0; MAX_SACK_WINDOW];
            return self.reject_nack(op, out, PipeReceiveReject::Incomplete);
        }
        if self.is_partial && !new_etag.is_some_and(|e| e != 0) {
            self.phase = PipeReceivePhase::Failed;
            self.pending_etag = None;
            self.buffered_mask = 0;
            self.slot_lens = [0; MAX_SACK_WINDOW];
            return self.reject_nack(op, out, PipeReceiveReject::InvalidCommand);
        }

        let end_opcode = if self.drive_pipelined {
            CommandOpcode(wire::CMD_DIRECT_WRITE_END as u16)
        } else {
            CommandOpcode(wire::CMD_PIPE_WRITE_END as u16)
        };
        let reply_len = ResponseEncoder::encode_ack(end_opcode, &[], out)?;
        self.pending_etag = new_etag.filter(|&e| e != 0);
        self.phase = PipeReceivePhase::Refreshing;
        Ok(PipeReceiveOutcome {
            reply_len,
            event: PipeReceiveEvent::RefreshRequested {
                refresh,
                pending_etag: self.pending_etag,
            },
        })
    }

    fn deliver_payload<I: DirectInflater, E>(
        &mut self,
        chunk: &[u8],
        inflater: &mut I,
        on_data: &mut impl FnMut(u32, &[u8]) -> Result<(), E>,
    ) -> Result<(), PipeReceiveReject> {
        if self.compressed {
            let mut cursor = self.written_bytes;
            let expected = self.expected_bytes;
            let mut sink_failed = false;
            let res = inflater.push(chunk, &mut |decompressed| {
                let len =
                    u32::try_from(decompressed.len()).map_err(|_| InflateError::OutputOverflow)?;
                let next = cursor
                    .checked_add(len)
                    .filter(|&n| n <= expected)
                    .ok_or(InflateError::OutputOverflow)?;
                if on_data(cursor, decompressed).is_err() {
                    sink_failed = true;
                    return Err(InflateError::OutputOverflow);
                }
                cursor = next;
                Ok(())
            });
            self.written_bytes = cursor;
            return match res {
                Ok(_) => Ok(()),
                Err(_) if sink_failed => Err(PipeReceiveReject::SinkFailed),
                Err(InflateError::OutputOverflow) => Err(PipeReceiveReject::Overflow),
                Err(InflateError::Refused | InflateError::CorruptStream) => {
                    Err(PipeReceiveReject::InflateFailed)
                }
            };
        }

        let Ok(chunk_len) = u32::try_from(chunk.len()) else {
            return Err(PipeReceiveReject::Overflow);
        };
        let Some(next) = self
            .written_bytes
            .checked_add(chunk_len)
            .filter(|&n| n <= self.expected_bytes)
        else {
            return Err(PipeReceiveReject::Overflow);
        };
        if on_data(self.written_bytes, chunk).is_err() {
            return Err(PipeReceiveReject::SinkFailed);
        }
        self.written_bytes = next;
        Ok(())
    }

    fn finish_compressed<I: DirectInflater, E>(
        &mut self,
        inflater: &mut I,
        on_data: &mut impl FnMut(u32, &[u8]) -> Result<(), E>,
    ) -> Result<(), PipeReceiveReject> {
        let mut cursor = self.written_bytes;
        let expected = self.expected_bytes;
        let mut sink_failed = false;
        let res = inflater.finish(&mut |decompressed| {
            let len =
                u32::try_from(decompressed.len()).map_err(|_| InflateError::OutputOverflow)?;
            let next = cursor
                .checked_add(len)
                .filter(|&n| n <= expected)
                .ok_or(InflateError::OutputOverflow)?;
            if on_data(cursor, decompressed).is_err() {
                sink_failed = true;
                return Err(InflateError::OutputOverflow);
            }
            cursor = next;
            Ok(())
        });
        self.written_bytes = cursor;
        match res {
            Ok(_) => Ok(()),
            Err(_) if sink_failed => Err(PipeReceiveReject::SinkFailed),
            Err(InflateError::OutputOverflow) => Err(PipeReceiveReject::Overflow),
            Err(InflateError::Refused | InflateError::CorruptStream) => {
                Err(PipeReceiveReject::InflateFailed)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_data_async<I, E, F>(
        &mut self,
        seq: u8,
        data: &[u8],
        inflater: &mut I,
        reorder: &mut [u8],
        out: &mut [u8],
        chunk_buf: &mut [u8],
        on_data: &mut F,
    ) -> Result<PipeReceiveOutcome, PipeReceiveError>
    where
        I: DirectInflater,
        F: core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), E>,
    {
        let op = CommandOpcode(wire::CMD_PIPE_WRITE_DATA as u16);
        let cap = usize::from(self.payload_cap);
        if data.len() > cap {
            return self.reject_nack(op, out, PipeReceiveReject::Overflow);
        }

        let delta = seq.wrapping_sub(self.expected_seq());
        if delta == 0 {
            if self.selective_repeat
                && self.buffered_mask != 0
                && reorder.len() < self.required_reorder_len()
            {
                return Err(PipeReceiveError::ReorderBufferTooShort);
            }
            if out.len() < 7 {
                return Err(PipeReceiveError::BufferTooShort);
            }

            let start_written = self.written_bytes;
            if let Err(reject) = self
                .deliver_payload_async(data, inflater, chunk_buf, on_data)
                .await
            {
                if self.compressed || reject != PipeReceiveReject::Overflow {
                    if self.compressed {
                        inflater.reset();
                    }
                    self.phase = PipeReceivePhase::Failed;
                    self.pending_etag = None;
                    self.buffered_mask = 0;
                    self.slot_lens = [0; MAX_SACK_WINDOW];
                }
                return self.reject_nack(op, out, reject);
            }
            let Some(next_base) = self.logical_base.checked_add(1) else {
                self.phase = PipeReceivePhase::Failed;
                return self.reject_nack(op, out, PipeReceiveReject::Overflow);
            };
            self.logical_base = next_base;
            self.frames_since_ack = self.frames_since_ack.saturating_add(1);

            if self.selective_repeat {
                while (self.buffered_mask & 1) != 0 {
                    let slot = (self.logical_base % u32::from(self.effective_window)) as usize;
                    let slot_len = usize::from(self.slot_lens[slot]);
                    let offset = slot * cap;
                    let buffered_slice = &reorder[offset..offset + slot_len];
                    if let Err(reject) = self
                        .deliver_payload_async(buffered_slice, inflater, chunk_buf, on_data)
                        .await
                    {
                        if self.compressed {
                            inflater.reset();
                        }
                        self.phase = PipeReceivePhase::Failed;
                        self.pending_etag = None;
                        self.buffered_mask = 0;
                        self.slot_lens = [0; MAX_SACK_WINDOW];
                        return self.reject_nack(op, out, reject);
                    }
                    self.buffered_mask >>= 1;
                    self.slot_lens[slot] = 0;
                    let Some(next_base) = self.logical_base.checked_add(1) else {
                        self.phase = PipeReceivePhase::Failed;
                        return self.reject_nack(op, out, PipeReceiveReject::Overflow);
                    };
                    self.logical_base = next_base;
                    self.frames_since_ack = self.frames_since_ack.saturating_add(1);
                }
                self.buffered_mask >>= 1;
            }

            let delivered_bytes = self.written_bytes - start_written;
            if !self.compressed
                && !self.is_partial
                && !self.drive_pipelined
                && self.written_bytes == self.expected_bytes
                && self.buffered_mask == 0
            {
                let end_opcode = if self.drive_pipelined {
                    CommandOpcode(wire::CMD_DIRECT_WRITE_END as u16)
                } else {
                    CommandOpcode(wire::CMD_PIPE_WRITE_END as u16)
                };
                let reply_len = ResponseEncoder::encode_ack(end_opcode, &[], out)?;
                self.pending_etag = None;
                self.phase = PipeReceivePhase::Refreshing;
                return Ok(PipeReceiveOutcome {
                    reply_len,
                    event: PipeReceiveEvent::AutoCommitRefreshRequested,
                });
            }

            let should_ack = self.frames_since_ack >= self.effective_ack_every
                || self.buffered_mask != 0
                || (self.logical_base == 1 && self.frames_since_ack == 1)
                || self.written_bytes == self.expected_bytes;
            let reply_len = if should_ack {
                self.frames_since_ack = 0;
                self.encode_sack(out)?
            } else {
                0
            };
            return Ok(PipeReceiveOutcome {
                reply_len,
                event: PipeReceiveEvent::DataAccepted {
                    delivered_bytes,
                    buffered_ooo: false,
                    duplicate_or_stale: false,
                    sack_emitted: should_ack,
                },
            });
        }

        if delta < self.effective_window {
            if !self.selective_repeat {
                let (reply_len, sack_emitted) = if self.logical_base > 0 {
                    (self.encode_sack(out)?, true)
                } else {
                    (0, false)
                };
                return Ok(PipeReceiveOutcome {
                    reply_len,
                    event: PipeReceiveEvent::DataAccepted {
                        delivered_bytes: 0,
                        buffered_ooo: false,
                        duplicate_or_stale: true,
                        sack_emitted,
                    },
                });
            }

            if reorder.len() < self.required_reorder_len() {
                return Err(PipeReceiveError::ReorderBufferTooShort);
            }
            if out.len() < 7 {
                return Err(PipeReceiveError::BufferTooShort);
            }

            let bit = 1u32 << (delta - 1);
            let duplicate = (self.buffered_mask & bit) != 0;
            if !duplicate {
                let slot = (self.logical_base.wrapping_add(u32::from(delta))
                    % u32::from(self.effective_window)) as usize;
                let offset = slot * cap;
                reorder[offset..offset + data.len()].copy_from_slice(data);
                self.slot_lens[slot] = data.len() as u16;
                self.buffered_mask |= bit;
            }
            self.frames_since_ack = 0;
            let reply_len = self.encode_sack(out)?;
            return Ok(PipeReceiveOutcome {
                reply_len,
                event: PipeReceiveEvent::DataAccepted {
                    delivered_bytes: 0,
                    buffered_ooo: !duplicate,
                    duplicate_or_stale: duplicate,
                    sack_emitted: true,
                },
            });
        }

        let (reply_len, sack_emitted) = if self.logical_base > 0 || self.buffered_mask != 0 {
            (self.encode_sack(out)?, true)
        } else {
            (0, false)
        };
        Ok(PipeReceiveOutcome {
            reply_len,
            event: PipeReceiveEvent::DataAccepted {
                delivered_bytes: 0,
                buffered_ooo: false,
                duplicate_or_stale: true,
                sack_emitted,
            },
        })
    }

    async fn handle_end_async<I, E, F>(
        &mut self,
        refresh: PipeRefreshMode,
        new_etag: Option<u32>,
        inflater: &mut I,
        out: &mut [u8],
        chunk_buf: &mut [u8],
        on_data: &mut F,
    ) -> Result<PipeReceiveOutcome, PipeReceiveError>
    where
        I: DirectInflater,
        F: core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), E>,
    {
        let op = self.end_opcode();
        if self.buffered_mask != 0 {
            self.phase = PipeReceivePhase::Failed;
            self.pending_etag = None;
            self.buffered_mask = 0;
            self.slot_lens = [0; MAX_SACK_WINDOW];
            return self.reject_nack(op, out, PipeReceiveReject::Incomplete);
        }
        if self.compressed {
            if let Err(reject) = self
                .finish_compressed_async(inflater, chunk_buf, on_data)
                .await
            {
                inflater.reset();
                self.phase = PipeReceivePhase::Failed;
                self.pending_etag = None;
                self.buffered_mask = 0;
                self.slot_lens = [0; MAX_SACK_WINDOW];
                return self.reject_nack(op, out, reject);
            }
        }
        if self.written_bytes != self.expected_bytes {
            self.phase = PipeReceivePhase::Failed;
            self.pending_etag = None;
            self.buffered_mask = 0;
            self.slot_lens = [0; MAX_SACK_WINDOW];
            return self.reject_nack(op, out, PipeReceiveReject::Incomplete);
        }
        if self.is_partial && !new_etag.is_some_and(|e| e != 0) {
            self.phase = PipeReceivePhase::Failed;
            self.pending_etag = None;
            self.buffered_mask = 0;
            self.slot_lens = [0; MAX_SACK_WINDOW];
            return self.reject_nack(op, out, PipeReceiveReject::InvalidCommand);
        }

        let end_opcode = if self.drive_pipelined {
            CommandOpcode(wire::CMD_DIRECT_WRITE_END as u16)
        } else {
            CommandOpcode(wire::CMD_PIPE_WRITE_END as u16)
        };
        let reply_len = ResponseEncoder::encode_ack(end_opcode, &[], out)?;
        self.pending_etag = new_etag.filter(|&e| e != 0);
        self.phase = PipeReceivePhase::Refreshing;
        Ok(PipeReceiveOutcome {
            reply_len,
            event: PipeReceiveEvent::RefreshRequested {
                refresh,
                pending_etag: self.pending_etag,
            },
        })
    }

    async fn deliver_payload_async<I, E, F>(
        &mut self,
        chunk: &[u8],
        inflater: &mut I,
        chunk_buf: &mut [u8],
        on_data: &mut F,
    ) -> Result<(), PipeReceiveReject>
    where
        I: DirectInflater,
        F: core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), E>,
    {
        if self.compressed {
            if chunk_buf.is_empty() {
                return Err(PipeReceiveReject::InflateFailed);
            }
            let mut cursor = self.written_bytes;
            let expected = self.expected_bytes;
            let mut remaining = chunk;
            loop {
                let step = match inflater.push_chunk(remaining, chunk_buf) {
                    Ok(step) => step,
                    Err(InflateError::OutputOverflow) => {
                        self.written_bytes = cursor;
                        return Err(PipeReceiveReject::Overflow);
                    }
                    Err(InflateError::Refused | InflateError::CorruptStream) => {
                        self.written_bytes = cursor;
                        return Err(PipeReceiveReject::InflateFailed);
                    }
                };
                if step.produced > 0 {
                    let Some(produced) = chunk_buf.get(..step.produced) else {
                        self.written_bytes = cursor;
                        return Err(PipeReceiveReject::InflateFailed);
                    };
                    let Ok(len) = u32::try_from(produced.len()) else {
                        self.written_bytes = cursor;
                        return Err(PipeReceiveReject::Overflow);
                    };
                    let Some(next) = cursor.checked_add(len).filter(|&n| n <= expected) else {
                        self.written_bytes = cursor;
                        return Err(PipeReceiveReject::Overflow);
                    };
                    if on_data(cursor, produced).await.is_err() {
                        self.written_bytes = cursor;
                        return Err(PipeReceiveReject::SinkFailed);
                    }
                    cursor = next;
                }
                let Some(rest) = remaining.get(step.consumed..) else {
                    self.written_bytes = cursor;
                    return Err(PipeReceiveReject::InflateFailed);
                };
                remaining = rest;
                if step.consumed == 0 && step.produced == 0 {
                    break;
                }
                if remaining.is_empty() && step.produced < chunk_buf.len() {
                    break;
                }
            }
            self.written_bytes = cursor;
            return Ok(());
        }

        let Ok(chunk_len) = u32::try_from(chunk.len()) else {
            return Err(PipeReceiveReject::Overflow);
        };
        let Some(next) = self
            .written_bytes
            .checked_add(chunk_len)
            .filter(|&n| n <= self.expected_bytes)
        else {
            return Err(PipeReceiveReject::Overflow);
        };
        if on_data(self.written_bytes, chunk).await.is_err() {
            return Err(PipeReceiveReject::SinkFailed);
        }
        self.written_bytes = next;
        Ok(())
    }

    async fn finish_compressed_async<I, E, F>(
        &mut self,
        inflater: &mut I,
        chunk_buf: &mut [u8],
        on_data: &mut F,
    ) -> Result<(), PipeReceiveReject>
    where
        I: DirectInflater,
        F: core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), E>,
    {
        if chunk_buf.is_empty() {
            return Err(PipeReceiveReject::InflateFailed);
        }
        let mut cursor = self.written_bytes;
        let expected = self.expected_bytes;
        loop {
            let produced_len = match inflater.finish_chunk(chunk_buf) {
                Ok(n) => n,
                Err(InflateError::OutputOverflow) => {
                    self.written_bytes = cursor;
                    return Err(PipeReceiveReject::Overflow);
                }
                Err(InflateError::Refused | InflateError::CorruptStream) => {
                    self.written_bytes = cursor;
                    return Err(PipeReceiveReject::InflateFailed);
                }
            };
            if produced_len == 0 {
                break;
            }
            let Some(produced) = chunk_buf.get(..produced_len) else {
                self.written_bytes = cursor;
                return Err(PipeReceiveReject::InflateFailed);
            };
            let Ok(len) = u32::try_from(produced.len()) else {
                self.written_bytes = cursor;
                return Err(PipeReceiveReject::Overflow);
            };
            let Some(next) = cursor.checked_add(len).filter(|&n| n <= expected) else {
                self.written_bytes = cursor;
                return Err(PipeReceiveReject::Overflow);
            };
            if on_data(cursor, produced).await.is_err() {
                self.written_bytes = cursor;
                return Err(PipeReceiveReject::SinkFailed);
            }
            cursor = next;
        }
        self.written_bytes = cursor;
        Ok(())
    }

    /// Computes `(highest_seen, ack_mask)` for the current `logical_base` and `buffered_mask`.
    /// Requires `logical_base > 0 || buffered_mask != 0`.
    pub(crate) fn build_sack(&self) -> (u8, u32) {
        if self.buffered_mask == 0 {
            let highest = self.logical_base.wrapping_sub(1) as u8;
            let mask = contiguous_sack_mask(self.logical_base);
            return (highest, mask);
        }

        let max_d = 32 - self.buffered_mask.leading_zeros();
        let highest = self.logical_base.wrapping_add(max_d) as u8;
        let buffered_part = if max_d <= 1 {
            0
        } else {
            self.buffered_mask.reverse_bits() >> (33 - max_d)
        };
        let avail = 32 - max_d;
        let prefix_bits = self.logical_base.min(avail);
        let delivered_part = if prefix_bits == 0 {
            0
        } else {
            ((1u32 << prefix_bits) - 1) << max_d
        };
        (highest, buffered_part | delivered_part)
    }

    fn encode_sack(&self, out: &mut [u8]) -> Result<usize, PipeReceiveError> {
        let (highest, mask) = self.build_sack();
        ResponseEncoder::encode_pipe_data_ack(highest, mask, out).map_err(Into::into)
    }

    fn reject_start(
        &self,
        nack: PipeStartNack,
        out: &mut [u8],
    ) -> Result<PipeReceiveOutcome, PipeReceiveError> {
        let reply_len = ResponseEncoder::encode_pipe_start_nack(nack, out)?;
        Ok(PipeReceiveOutcome {
            reply_len,
            event: PipeReceiveEvent::Rejected {
                reason: PipeReceiveReject::Start(nack),
            },
        })
    }

    fn reject_nack(
        &self,
        op: CommandOpcode,
        out: &mut [u8],
        reason: PipeReceiveReject,
    ) -> Result<PipeReceiveOutcome, PipeReceiveError> {
        let reply_len = ResponseEncoder::encode_nack(op, &[], out)?;
        Ok(PipeReceiveOutcome {
            reply_len,
            event: PipeReceiveEvent::Rejected { reason },
        })
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::{
        PipeReceivePhase, PipeReceiver, PipeReceiverConfig, PipeRefreshMode, PipeStartConfig,
    };
    use crate::direct_receiver::NoInflater;
    use crate::generated::wire_constants as wire;

    #[kani::proof]
    #[kani::unwind(2)]
    fn proof_pipe_receiver_sack_in_order_soundness() {
        let logical_base: u32 = kani::any();
        let effective_window: u8 = kani::any();
        kani::assume((1..=32u8).contains(&effective_window));
        kani::assume(logical_base > 0);

        let mut rx = PipeReceiver::new(PipeReceiverConfig {
            panel_width: 64,
            panel_height: 64,
            expected_frame_bytes: 1024,
            max_window: 32,
            max_ack_every: 1,
            max_frame: 244,
            supports_selective_repeat: true,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: true,
            initial_etag: None,
        })
        .unwrap();
        rx.phase = PipeReceivePhase::Receiving;
        rx.effective_window = effective_window;
        rx.logical_base = logical_base;
        rx.buffered_mask = 0;

        let mut wire_out = [0u8; 7];
        let wire_len = rx.encode_sack(&mut wire_out).unwrap();
        assert_eq!(wire_len, 7);
        assert_eq!(wire_out[0], 0x00);
        assert_eq!(wire_out[1], wire::CMD_PIPE_WRITE_DATA as u8);
        let wire_highest = wire_out[2];
        let wire_mask = u32::from_le_bytes([wire_out[3], wire_out[4], wire_out[5], wire_out[6]]);
        assert_eq!(rx.build_sack(), (wire_highest, wire_mask));

        // Independent oracle for highest received logical index (no buffered OOO frames).
        let expected_highest_i64 = i64::from(logical_base) - 1;
        assert_eq!(wire_highest, expected_highest_i64 as u8);

        let d_below: u32 = kani::any();
        kani::assume(d_below <= 32);
        let acked = d_below == 0 || ((wire_mask & (1u32 << (d_below - 1))) != 0);
        let target_i64 = expected_highest_i64 - i64::from(d_below);
        let actually_received = target_i64 >= 0 && target_i64 < i64::from(logical_base);
        assert_eq!(acked, actually_received);

        kani::cover!((logical_base as u8) == 0);
        kani::cover!((logical_base as u8) == 255);
        kani::cover!(d_below > 0 && acked);
        kani::cover!(d_below > 0 && !acked);
    }

    #[kani::proof]
    #[kani::unwind(2)]
    fn proof_pipe_receiver_sack_sr_hole_soundness() {
        let logical_base: u32 = kani::any();
        let effective_window: u8 = kani::any();
        let buffered_mask: u32 = kani::any();
        let max_delta: u32 = kani::any();
        kani::assume((2..=32u8).contains(&effective_window));
        let allowed_mask = (1u32 << (effective_window - 1)) - 1;
        kani::assume((buffered_mask & !allowed_mask) == 0);
        kani::assume(buffered_mask != 0);
        kani::assume(max_delta >= 1 && max_delta < u32::from(effective_window));
        kani::assume((buffered_mask & (1u32 << (max_delta - 1))) != 0);
        kani::assume((buffered_mask >> max_delta) == 0);

        let mut rx = PipeReceiver::new(PipeReceiverConfig {
            panel_width: 64,
            panel_height: 64,
            expected_frame_bytes: 1024,
            max_window: 32,
            max_ack_every: 1,
            max_frame: 244,
            supports_selective_repeat: true,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: true,
            initial_etag: None,
        })
        .unwrap();
        rx.phase = PipeReceivePhase::Receiving;
        rx.effective_window = effective_window;
        rx.logical_base = logical_base;
        rx.buffered_mask = buffered_mask;

        let mut wire_out = [0u8; 7];
        let wire_len = rx.encode_sack(&mut wire_out).unwrap();
        assert_eq!(wire_len, 7);
        assert_eq!(wire_out[0], 0x00);
        assert_eq!(wire_out[1], wire::CMD_PIPE_WRITE_DATA as u8);
        let wire_highest = wire_out[2];
        let wire_mask = u32::from_le_bytes([wire_out[3], wire_out[4], wire_out[5], wire_out[6]]);
        assert_eq!(rx.build_sack(), (wire_highest, wire_mask));

        // Independent oracle for highest received logical index (no higher received slot omitted).
        let expected_highest_i64 = i64::from(logical_base) + i64::from(max_delta);
        assert_eq!(wire_highest, expected_highest_i64 as u8);

        let d_below: u32 = kani::any();
        kani::assume(d_below <= 32);
        let acked = d_below == 0 || ((wire_mask & (1u32 << (d_below - 1))) != 0);
        let target_i64 = expected_highest_i64 - i64::from(d_below);
        let actually_received = if target_i64 < 0 {
            false
        } else if target_i64 < i64::from(logical_base) {
            true
        } else if target_i64 == i64::from(logical_base) {
            false
        } else {
            let delta = (target_i64 - i64::from(logical_base)) as u32;
            delta < u32::from(effective_window) && ((buffered_mask & (1u32 << (delta - 1))) != 0)
        };
        assert_eq!(acked, actually_received);

        kani::cover!((logical_base as u8) == 255);
        kani::cover!(logical_base == 0);
        kani::cover!(target_i64 == i64::from(logical_base) && !acked);
        kani::cover!(target_i64 > i64::from(logical_base) && acked);
    }

    #[kani::proof]
    #[kani::unwind(2)]
    fn proof_pipe_receiver_sr_slot_injectivity_and_bounds() {
        let effective_window: u8 = kani::any();
        let r: u8 = kani::any();
        let d1: u8 = kani::any();
        let d2: u8 = kani::any();
        kani::assume((2..=32u8).contains(&effective_window));
        kani::assume(r < effective_window);
        kani::assume(d1 < d2 && d2 < effective_window);

        let mut rx = PipeReceiver::new(PipeReceiverConfig {
            panel_width: 64,
            panel_height: 64,
            expected_frame_bytes: 1024,
            max_window: 32,
            max_ack_every: 1,
            max_frame: 12, // payload_cap = 9
            supports_selective_repeat: true,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: true,
            initial_etag: None,
        })
        .unwrap();
        rx.selective_repeat = true;
        rx.effective_window = effective_window;
        rx.payload_cap = 9;

        // For any logical_base = q * w + r (r < w), (logical_base + d) % w == (r + d) % w.
        let s1 = usize::from((r + d1) % effective_window);
        let s2 = usize::from((r + d2) % effective_window);
        assert_ne!(s1, s2);
        assert!(s1 * 9 + 9 <= rx.required_reorder_len());
        assert!(s2 * 9 + 9 <= rx.required_reorder_len());

        // Direct u32 modulo check across the 255 -> 256 sequence rollover boundary.
        let w32 = u32::from(effective_window);
        let rs1 = ((255u32 + u32::from(d1)) % w32) as usize;
        let rs2 = ((255u32 + u32::from(d2)) % w32) as usize;
        assert_ne!(rs1, rs2);

        kani::cover!(effective_window == 2);
        kani::cover!(effective_window == 3 && r == 2);
        kani::cover!(effective_window == 7 && d1 == 0 && d2 == 6);
        kani::cover!(effective_window == 32 && d1 == 0 && d2 == 31);
    }

    #[kani::proof]
    #[kani::unwind(2)]
    fn proof_pipe_receiver_sr_window_one_single_slot() {
        let logical_base: u32 = kani::any();
        let mut rx = PipeReceiver::new(PipeReceiverConfig {
            panel_width: 64,
            panel_height: 64,
            expected_frame_bytes: 1024,
            max_window: 1,
            max_ack_every: 1,
            max_frame: 12, // payload_cap = 9
            supports_selective_repeat: true,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: true,
            initial_etag: None,
        })
        .unwrap();
        rx.selective_repeat = true;
        rx.effective_window = 1;
        rx.payload_cap = 9;

        let slot = (logical_base % 1) as usize;
        assert_eq!(slot, 0);
        assert!(slot * 9 + 9 <= rx.required_reorder_len());
        kani::cover!(logical_base == 0);
        kani::cover!((logical_base as u8) == 255);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_pipe_receiver_sr_ooo_buffer_and_dup_preservation() {
        let win_idx: usize = kani::any();
        kani::assume(win_idx < 5);
        let effective_window = [2u8, 3, 7, 16, 32][win_idx];
        let logical_base: u32 = kani::any();
        let delta: u8 = kani::any();
        let already_buffered: bool = kani::any();
        kani::assume(delta >= 1 && delta < effective_window);

        let mut rx = PipeReceiver::new(PipeReceiverConfig {
            panel_width: 64,
            panel_height: 64,
            expected_frame_bytes: 1024,
            max_window: 32,
            max_ack_every: 1,
            max_frame: 6, // payload_cap = 3
            supports_selective_repeat: true,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: true,
            initial_etag: None,
        })
        .unwrap();
        rx.phase = PipeReceivePhase::Receiving;
        rx.effective_window = effective_window;
        rx.effective_ack_every = 1;
        rx.payload_cap = 3;
        rx.selective_repeat = true;
        rx.expected_bytes = 1024;
        rx.logical_base = logical_base;

        let bit = 1u32 << (delta - 1);
        let slot =
            (logical_base.wrapping_add(u32::from(delta)) as usize) % usize::from(effective_window);
        let mut reorder = [0u8; 32 * 3];
        if already_buffered {
            rx.buffered_mask = bit;
            rx.slot_lens[slot] = 2;
            reorder[slot * 3] = 0x11;
            reorder[slot * 3 + 1] = 0x22;
        }

        let seq = (logical_base as u8).wrapping_add(delta);
        let frame = [0x00, wire::CMD_PIPE_WRITE_DATA as u8, seq, 0xAA, 0xBB, 0xCC];
        let mut inflater = NoInflater;
        let mut out = [0u8; 7];
        let mut sink_called = false;

        let res = rx
            .handle_frame(&frame, &mut inflater, &mut reorder, &mut out, |_, _| {
                sink_called = true;
                Ok::<(), ()>(())
            })
            .unwrap();
        assert!(!sink_called);
        assert_eq!(res.reply_len, 7);
        assert_eq!(rx.logical_base, logical_base);
        assert_ne!(rx.buffered_mask & bit, 0);
        if already_buffered {
            assert_eq!(rx.slot_lens[slot], 2);
            assert_eq!(reorder[slot * 3], 0x11);
            assert_eq!(reorder[slot * 3 + 1], 0x22);
        } else {
            assert_eq!(rx.slot_lens[slot], 3);
            assert_eq!(reorder[slot * 3], 0xAA);
            assert_eq!(reorder[slot * 3 + 1], 0xBB);
            assert_eq!(reorder[slot * 3 + 2], 0xCC);
        }
        kani::cover!(already_buffered);
        kani::cover!(!already_buffered && (logical_base as u8) == 255);
        kani::cover!(effective_window == 3);
    }

    fn check_sr_hole_fill_drain(k: u8, extra_after_hole: Option<bool>) -> bool {
        let extra_after_hole_val = extra_after_hole.unwrap_or_else(kani::any);
        let effective_window = if k == 2 && extra_after_hole_val {
            let win_idx: usize = kani::any();
            kani::assume(win_idx < 3);
            [5u8, 7, 8][win_idx]
        } else {
            let win_idx: usize = kani::any();
            kani::assume(win_idx < 4);
            [4u8, 5, 7, 8][win_idx]
        };
        let logical_base: u32 = kani::any();
        kani::assume(logical_base <= u32::MAX - u32::from(effective_window));
        if extra_after_hole_val {
            kani::assume(k + 2 < effective_window);
        }

        let mut rx = PipeReceiver::new(PipeReceiverConfig {
            panel_width: 64,
            panel_height: 64,
            expected_frame_bytes: 1024,
            max_window: 8,
            max_ack_every: 1,
            max_frame: 5, // payload_cap = 2
            supports_selective_repeat: true,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: true,
            initial_etag: None,
        })
        .unwrap();
        rx.phase = PipeReceivePhase::Receiving;
        rx.effective_window = effective_window;
        rx.effective_ack_every = 1;
        rx.payload_cap = 2;
        rx.selective_repeat = true;
        rx.expected_bytes = 1024;
        rx.logical_base = logical_base;

        let mut reorder = [0u8; 8 * 2];
        let w = usize::from(effective_window);
        let s1 = ((logical_base + 1) as usize) % w;
        rx.slot_lens[s1] = 2;
        reorder[s1 * 2] = 0x11;
        reorder[s1 * 2 + 1] = 0x12;
        let mut mask = 1u32; // bit 0 = logical_base + 1

        let s2 = ((logical_base + 2) as usize) % w;
        if k == 2 {
            rx.slot_lens[s2] = 2;
            reorder[s2 * 2] = 0x21;
            reorder[s2 * 2 + 1] = 0x22;
            mask |= 1u32 << 1;
        }
        // Second hole at logical_base + k + 1 (bit k is 0).
        if extra_after_hole_val {
            let s_extra = ((logical_base + u32::from(k) + 2) as usize) % w;
            rx.slot_lens[s_extra] = 2;
            reorder[s_extra * 2] = 0xEE;
            reorder[s_extra * 2 + 1] = 0xEF;
            mask |= 1u32 << (k + 1);
        }
        rx.buffered_mask = mask;

        let seq0 = logical_base as u8;
        let frame0 = [0x00, wire::CMD_PIPE_WRITE_DATA as u8, seq0, 0x01, 0x02];
        let mut inflater = NoInflater;
        let mut out = [0u8; 7];

        let mut call_count = 0usize;
        let mut emitted = [0u8; 6];
        rx.handle_frame(&frame0, &mut inflater, &mut reorder, &mut out, |off, d| {
            assert_eq!(off, (call_count * 2) as u32);
            assert_eq!(d.len(), 2);
            emitted[call_count * 2] = d[0];
            emitted[call_count * 2 + 1] = d[1];
            call_count += 1;
            Ok::<(), ()>(())
        })
        .unwrap();

        assert_eq!(call_count, 1 + usize::from(k));
        assert_eq!(emitted[0], 0x01);
        assert_eq!(emitted[1], 0x02);
        assert_eq!(emitted[2], 0x11);
        assert_eq!(emitted[3], 0x12);
        if k == 2 {
            assert_eq!(emitted[4], 0x21);
            assert_eq!(emitted[5], 0x22);
        }
        assert_eq!(rx.logical_base, logical_base + 1 + u32::from(k));
        assert_eq!(rx.buffered_mask, mask >> (k + 1));
        assert_eq!(rx.slot_lens[s1], 0);
        if k == 2 {
            assert_eq!(rx.slot_lens[s2], 0);
        }

        kani::cover!(effective_window == 5);
        kani::cover!((logical_base as u8) == 255);
        extra_after_hole_val
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_pipe_receiver_sr_hole_fill_drains_k1() {
        let tail = check_sr_hole_fill_drain(1, None);
        kani::cover!(tail);
        kani::cover!(!tail);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_pipe_receiver_sr_hole_fill_drains_k2_empty_tail() {
        let tail = check_sr_hole_fill_drain(2, Some(false));
        kani::cover!(!tail);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_pipe_receiver_sr_hole_fill_drains_k2_preserved_tail() {
        let tail = check_sr_hole_fill_drain(2, Some(true));
        kani::cover!(tail);
    }

    #[kani::proof]
    #[kani::unwind(2)]
    fn proof_pipe_receiver_stale_and_out_of_window_no_sink() {
        let effective_window: u8 = kani::any();
        let logical_base: u32 = kani::any();
        let seq: u8 = kani::any();
        kani::assume((1..=32u8).contains(&effective_window));
        let delta = seq.wrapping_sub(logical_base as u8);
        kani::assume(delta >= effective_window);
        kani::assume(logical_base > 0);

        let mut rx = PipeReceiver::new(PipeReceiverConfig {
            panel_width: 64,
            panel_height: 64,
            expected_frame_bytes: 1024,
            max_window: 32,
            max_ack_every: 1,
            max_frame: 6,
            supports_selective_repeat: true,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: true,
            initial_etag: None,
        })
        .unwrap();
        rx.phase = PipeReceivePhase::Receiving;
        rx.effective_window = effective_window;
        rx.effective_ack_every = 1;
        rx.payload_cap = 3;
        rx.selective_repeat = true;
        rx.expected_bytes = 1024;
        rx.logical_base = logical_base;
        rx.buffered_mask = 0;

        let frame = [0x00, wire::CMD_PIPE_WRITE_DATA as u8, seq, 0xAA];
        let mut inflater = NoInflater;
        let mut reorder = [0u8; 32 * 3];
        let mut out = [0u8; 7];
        let mut sink_called = false;
        let _ = rx
            .handle_frame(&frame, &mut inflater, &mut reorder, &mut out, |_, _| {
                sink_called = true;
                Ok::<(), ()>(())
            })
            .unwrap();
        assert!(!sink_called);
        assert_eq!(rx.logical_base, logical_base);
        assert_eq!(rx.written_bytes, 0);
        assert_eq!(rx.buffered_mask, 0);
        kani::cover!(delta == 255);
        kani::cover!(delta == effective_window);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_pipe_receiver_auto_commit_and_etag() {
        let refresh_ok: bool = kani::any();
        let mut rx = PipeReceiver::new(PipeReceiverConfig {
            panel_width: 16,
            panel_height: 16,
            expected_frame_bytes: 4,
            max_window: 4,
            max_ack_every: 2,
            max_frame: 16,
            supports_selective_repeat: false,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: true,
            initial_etag: Some(0xDEAD_BEEF),
        })
        .unwrap();
        let mut inflater = NoInflater;
        let mut reorder = [];
        let mut out = [0u8; 8];

        let start = PipeStartConfig {
            flags: 0,
            req_window: 4,
            req_ack_every: 2,
            client_max_frame: 16,
            total_size: 4,
            partial: None,
        };
        let _ = rx.handle_start(start, &mut inflater, &mut out).unwrap();

        let data = [0x00, 0x81, 0x00, 1, 2, 3, 4];
        let auto = rx
            .handle_frame(&data, &mut inflater, &mut reorder, &mut out, |_, _| {
                Ok::<(), ()>(())
            })
            .unwrap();
        assert_eq!(auto.reply_len, 2);
        assert!(out[0] == 0x00 && out[1] == 0x82);
        assert_eq!(rx.phase(), PipeReceivePhase::Refreshing);

        let fin = rx.complete_refresh(refresh_ok, &mut out).unwrap();
        assert_eq!(fin.reply_len, 2);
        if refresh_ok {
            assert_eq!(rx.committed_etag(), None);
            assert_eq!(rx.phase(), PipeReceivePhase::Complete);
            kani::cover!(true);
        } else {
            assert_eq!(rx.committed_etag(), Some(0xDEAD_BEEF));
            assert_eq!(rx.phase(), PipeReceivePhase::Failed);
            kani::cover!(true);
        }
        let _ = PipeRefreshMode::Full;
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_pipe_receiver_drive_pipelined_lifecycle_and_etag() {
        let refresh_ok: bool = kani::any();
        let new_etag: u32 = kani::any();
        kani::assume(new_etag != 0);
        let mut rx = PipeReceiver::new(PipeReceiverConfig {
            panel_width: 16,
            panel_height: 16,
            expected_frame_bytes: 4,
            max_window: 16,
            max_ack_every: 4,
            max_frame: 16,
            supports_selective_repeat: true,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: true,
            initial_etag: Some(0x1111_2222),
        })
        .unwrap();
        let mut inflater = NoInflater;
        let mut reorder = [0u8; 16 * 16];
        let mut out = [0u8; 12];

        let cfg = crate::direct::DriveStartConfig {
            mode: 2,
            refresh: crate::direct::DirectRefreshMode::Full,
            flags: wire::DRIVE_WRITE_FLAG_PIPELINED as u8,
            reserved: 0,
            old_etag: None,
            rect: None,
            uncompressed_size: None,
        };
        let started = rx
            .begin_drive_pipelined(cfg, 1, 4, 21, &mut inflater, &mut out)
            .unwrap();
        assert_eq!(started.reply_len, 5);
        assert_eq!(&out[..5], &[0x00, 0x85, 2, 1, 21]);
        assert!(rx.is_drive_pipelined());
        assert_eq!(rx.committed_etag(), Some(0x1111_2222));

        let data = [0x00, 0x81, 0x00, 1, 2, 3, 4];
        let d_res = rx
            .handle_frame(&data, &mut inflater, &mut reorder, &mut out, |_, _| {
                Ok::<(), ()>(())
            })
            .unwrap();
        assert_eq!(rx.phase(), PipeReceivePhase::Receiving);
        let _ = d_res;

        let mut end_frame = [0x00, 0x72, 0x00, 0, 0, 0, 0];
        end_frame[3..7].copy_from_slice(&new_etag.to_be_bytes());
        let end_res = rx
            .handle_frame(&end_frame, &mut inflater, &mut reorder, &mut out, |_, _| {
                Ok::<(), ()>(())
            })
            .unwrap();
        assert_eq!(end_res.reply_len, 2);
        assert_eq!(&out[..2], &[0x00, 0x72]);
        assert_eq!(rx.phase(), PipeReceivePhase::Refreshing);

        let fin = rx.complete_refresh(refresh_ok, &mut out).unwrap();
        assert_eq!(fin.reply_len, 2);
        if refresh_ok {
            assert_eq!(rx.committed_etag(), Some(new_etag));
            assert_eq!(rx.phase(), PipeReceivePhase::Complete);
            kani::cover!(true);
        } else {
            assert_eq!(rx.committed_etag(), Some(0x1111_2222));
            assert_eq!(rx.phase(), PipeReceivePhase::Failed);
            kani::cover!(true);
        }
    }
}
