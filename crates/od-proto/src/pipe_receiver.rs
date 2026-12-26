//! Sans-I/O device-side state machine for Pipe (`0x0080`–`0x0082`) uploads.

use crate::command::{Command, CommandDecodeError, CommandDecoder};
use crate::direct::DriveStartConfig;
use crate::direct_receiver::{
    finish_inflated_async, finish_inflated_sync, push_inflated_async, push_inflated_sync,
    DeliveryError, DirectInflater,
};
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

impl PipeReceiveReject {
    const fn from_delivery(err: DeliveryError) -> Self {
        match err {
            DeliveryError::Overflow => Self::Overflow,
            DeliveryError::Refused | DeliveryError::CorruptStream => Self::InflateFailed,
            DeliveryError::SinkFailed => Self::SinkFailed,
        }
    }
}

enum PipeFramePlan<'a> {
    Done(PipeReceiveOutcome),
    DeliverInOrder {
        data: &'a [u8],
        start_written: u32,
    },
    FinishCompressedEnd {
        refresh: PipeRefreshMode,
        new_etag: Option<u32>,
    },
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

    #[cfg(kani)]
    pub(crate) const fn kani_at_receiving_rollover(
        base: u32,
        expected_bytes: u32,
        window: u8,
        ack_every: u8,
        payload_cap: u16,
        initial_etag: u32,
    ) -> Self {
        let max_frame = payload_cap + wire::PIPE_FRAME_OVERHEAD as u16;
        Self {
            panel_width: 64,
            panel_height: 64,
            expected_frame_bytes: expected_bytes,
            max_window: window,
            max_ack_every: ack_every,
            max_frame,
            supports_selective_repeat: true,
            supports_compression: false,
            supports_partial: true,
            is_1bpp: true,
            phase: PipeReceivePhase::Receiving,
            effective_window: window,
            effective_ack_every: ack_every,
            payload_cap,
            selective_repeat: true,
            compressed: false,
            is_partial: true,
            drive_pipelined: false,
            active_partial_rect: Some(PartialRect {
                x: 0,
                y: 0,
                w: 8,
                h: 1,
            }),
            frames_since_ack: 0,
            logical_base: base,
            buffered_mask: 0,
            slot_lens: [0; MAX_SACK_WINDOW],
            expected_bytes,
            written_bytes: base,
            pending_etag: None,
            committed_etag: Some(initial_etag),
        }
    }

    /// Marks relative slot `delta = 1` (`logical_base + 1`) as buffered in the SR ring
    /// (matching the exact post-state of `proof_coupled_pipe_w2_rollover_ooo_buffer_and_sack`).
    #[cfg(kani)]
    pub(crate) fn kani_set_ooo_slot1_buffered(&mut self, slot_idx: usize, byte_len: u16) {
        self.buffered_mask = 1u32;
        self.slot_lens[slot_idx] = byte_len;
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
        match self.begin_frame(frame, inflater, reorder, out)? {
            PipeFramePlan::Done(outcome) => Ok(outcome),
            PipeFramePlan::DeliverInOrder {
                data,
                start_written,
            } => {
                if let Err(reject) = self.deliver_payload_sync(data, inflater, &mut on_data) {
                    return self.fail_in_order_delivery(true, reject, inflater, out);
                }
                if let Some(outcome) = self.advance_logical_base(None, out)? {
                    return Ok(outcome);
                }
                while let Some((slot, offset, len)) = self.next_buffered_slot() {
                    let buffered_slice = &reorder[offset..offset + len];
                    if let Err(reject) =
                        self.deliver_payload_sync(buffered_slice, inflater, &mut on_data)
                    {
                        return self.fail_in_order_delivery(false, reject, inflater, out);
                    }
                    if let Some(outcome) = self.advance_logical_base(Some(slot), out)? {
                        return Ok(outcome);
                    }
                }
                self.finish_in_order_data(start_written, out)
            }
            PipeFramePlan::FinishCompressedEnd { refresh, new_etag } => {
                if let Err(reject) = self.finish_compressed_sync(inflater, &mut on_data) {
                    return self.fail_end_inflate(reject, inflater, out);
                }
                self.finish_end(refresh, new_etag, out)
            }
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
        match self.begin_frame(frame, inflater, reorder, out)? {
            PipeFramePlan::Done(outcome) => Ok(outcome),
            PipeFramePlan::DeliverInOrder {
                data,
                start_written,
            } => {
                if let Err(reject) = self
                    .deliver_payload_async(data, inflater, chunk_buf, &mut on_data)
                    .await
                {
                    return self.fail_in_order_delivery(true, reject, inflater, out);
                }
                if let Some(outcome) = self.advance_logical_base(None, out)? {
                    return Ok(outcome);
                }
                while let Some((slot, offset, len)) = self.next_buffered_slot() {
                    let buffered_slice = &reorder[offset..offset + len];
                    if let Err(reject) = self
                        .deliver_payload_async(buffered_slice, inflater, chunk_buf, &mut on_data)
                        .await
                    {
                        return self.fail_in_order_delivery(false, reject, inflater, out);
                    }
                    if let Some(outcome) = self.advance_logical_base(Some(slot), out)? {
                        return Ok(outcome);
                    }
                }
                self.finish_in_order_data(start_written, out)
            }
            PipeFramePlan::FinishCompressedEnd { refresh, new_etag } => {
                if let Err(reject) = self
                    .finish_compressed_async(inflater, chunk_buf, &mut on_data)
                    .await
                {
                    return self.fail_end_inflate(reject, inflater, out);
                }
                self.finish_end(refresh, new_etag, out)
            }
        }
    }

    fn begin_frame<'a, I: DirectInflater>(
        &mut self,
        frame: &'a [u8],
        inflater: &mut I,
        reorder: &mut [u8],
        out: &mut [u8],
    ) -> Result<PipeFramePlan<'a>, PipeReceiveError> {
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
                Ok(Command::PipeWriteData { .. }) => Ok(PipeFramePlan::Done(PipeReceiveOutcome {
                    reply_len: 0,
                    event: PipeReceiveEvent::DataAccepted {
                        delivered_bytes: 0,
                        buffered_ooo: false,
                        duplicate_or_stale: true,
                        sack_emitted: false,
                    },
                })),
                _ => self
                    .reject_nack(op, out, PipeReceiveReject::WrongPhase)
                    .map(PipeFramePlan::Done),
            };
        }

        if matches!(
            self.phase,
            PipeReceivePhase::Refreshing | PipeReceivePhase::Complete | PipeReceivePhase::Failed
        ) {
            return self
                .reject_nack(op, out, PipeReceiveReject::WrongPhase)
                .map(PipeFramePlan::Done);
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
                _ => {
                    return self
                        .reject_nack(op, out, PipeReceiveReject::InvalidCommand)
                        .map(PipeFramePlan::Done);
                }
            }
        } else {
            match CommandDecoder::decode_pipe(frame) {
                Ok(cmd) => cmd,
                Err(CommandDecodeError::InvalidPipePartial(nack))
                    if u32::from(op_byte) == wire::CMD_PIPE_WRITE_START =>
                {
                    return self.reject_start(nack, out).map(PipeFramePlan::Done);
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
                    return self.reject_start(nack, out).map(PipeFramePlan::Done);
                }
                Err(CommandDecodeError::UnknownOpcode) => {
                    return self
                        .reject_nack(op, out, PipeReceiveReject::UnsupportedCommand)
                        .map(PipeFramePlan::Done);
                }
                Err(_) => {
                    return self
                        .reject_nack(op, out, PipeReceiveReject::InvalidCommand)
                        .map(PipeFramePlan::Done);
                }
            }
        };

        match (self.phase, cmd) {
            (PipeReceivePhase::Idle, Command::PipeWriteStart(cfg)) => self
                .handle_start(cfg, inflater, out)
                .map(PipeFramePlan::Done),
            (
                PipeReceivePhase::Idle,
                Command::PipeWriteData { .. } | Command::PipeWriteEnd { .. },
            ) => self
                .reject_nack(op, out, PipeReceiveReject::WrongPhase)
                .map(PipeFramePlan::Done),
            (PipeReceivePhase::Receiving, Command::PipeWriteStart(_)) => self
                .reject_nack(op, out, PipeReceiveReject::WrongPhase)
                .map(PipeFramePlan::Done),
            (PipeReceivePhase::Receiving, Command::PipeWriteData { seq, data }) => {
                self.plan_data(seq, data, reorder, out)
            }
            (PipeReceivePhase::Receiving, Command::PipeWriteEnd { refresh, new_etag }) => {
                self.plan_end(refresh, new_etag, out)
            }
            _ => self
                .reject_nack(op, out, PipeReceiveReject::UnsupportedCommand)
                .map(PipeFramePlan::Done),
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

    fn plan_data<'a>(
        &mut self,
        seq: u8,
        data: &'a [u8],
        reorder: &mut [u8],
        out: &mut [u8],
    ) -> Result<PipeFramePlan<'a>, PipeReceiveError> {
        let op = CommandOpcode(wire::CMD_PIPE_WRITE_DATA as u16);
        let cap = usize::from(self.payload_cap);
        if data.len() > cap {
            return self
                .reject_nack(op, out, PipeReceiveReject::Overflow)
                .map(PipeFramePlan::Done);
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
            return Ok(PipeFramePlan::DeliverInOrder {
                data,
                start_written: self.written_bytes,
            });
        }

        if delta < self.effective_window {
            if !self.selective_repeat {
                let (reply_len, sack_emitted) = if self.logical_base > 0 {
                    (self.encode_sack(out)?, true)
                } else {
                    (0, false)
                };
                return Ok(PipeFramePlan::Done(PipeReceiveOutcome {
                    reply_len,
                    event: PipeReceiveEvent::DataAccepted {
                        delivered_bytes: 0,
                        buffered_ooo: false,
                        duplicate_or_stale: true,
                        sack_emitted,
                    },
                }));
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
            return Ok(PipeFramePlan::Done(PipeReceiveOutcome {
                reply_len,
                event: PipeReceiveEvent::DataAccepted {
                    delivered_bytes: 0,
                    buffered_ooo: !duplicate,
                    duplicate_or_stale: duplicate,
                    sack_emitted: true,
                },
            }));
        }

        // Stale or out-of-window sequence: drop without modifying sink or window.
        let (reply_len, sack_emitted) = if self.logical_base > 0 || self.buffered_mask != 0 {
            (self.encode_sack(out)?, true)
        } else {
            (0, false)
        };
        Ok(PipeFramePlan::Done(PipeReceiveOutcome {
            reply_len,
            event: PipeReceiveEvent::DataAccepted {
                delivered_bytes: 0,
                buffered_ooo: false,
                duplicate_or_stale: true,
                sack_emitted,
            },
        }))
    }

    fn fail_in_order_delivery<I: DirectInflater>(
        &mut self,
        is_initial: bool,
        reject: PipeReceiveReject,
        inflater: &mut I,
        out: &mut [u8],
    ) -> Result<PipeReceiveOutcome, PipeReceiveError> {
        let op = CommandOpcode(wire::CMD_PIPE_WRITE_DATA as u16);
        if !is_initial || self.compressed || reject != PipeReceiveReject::Overflow {
            if self.compressed {
                inflater.reset();
            }
            self.phase = PipeReceivePhase::Failed;
            self.pending_etag = None;
            self.buffered_mask = 0;
            self.slot_lens = [0; MAX_SACK_WINDOW];
        }
        self.reject_nack(op, out, reject)
    }

    fn next_buffered_slot(&self) -> Option<(usize, usize, usize)> {
        if !self.selective_repeat || (self.buffered_mask & 1) == 0 {
            return None;
        }
        let slot = (self.logical_base % u32::from(self.effective_window)) as usize;
        let len = usize::from(self.slot_lens[slot]);
        let offset = slot * usize::from(self.payload_cap);
        Some((slot, offset, len))
    }

    fn advance_logical_base(
        &mut self,
        completed_slot: Option<usize>,
        out: &mut [u8],
    ) -> Result<Option<PipeReceiveOutcome>, PipeReceiveError> {
        let op = CommandOpcode(wire::CMD_PIPE_WRITE_DATA as u16);
        if let Some(slot) = completed_slot {
            self.buffered_mask >>= 1;
            self.slot_lens[slot] = 0;
        }
        let Some(next_base) = self.logical_base.checked_add(1) else {
            self.phase = PipeReceivePhase::Failed;
            return self
                .reject_nack(op, out, PipeReceiveReject::Overflow)
                .map(Some);
        };
        self.logical_base = next_base;
        self.frames_since_ack = self.frames_since_ack.saturating_add(1);
        Ok(None)
    }

    fn finish_in_order_data(
        &mut self,
        start_written: u32,
        out: &mut [u8],
    ) -> Result<PipeReceiveOutcome, PipeReceiveError> {
        if self.selective_repeat {
            self.buffered_mask >>= 1;
        }
        let delivered_bytes = self.written_bytes - start_written;
        if !self.compressed
            && !self.is_partial
            && !self.drive_pipelined
            && self.written_bytes == self.expected_bytes
            && self.buffered_mask == 0
        {
            let reply_len = ResponseEncoder::encode_ack(self.end_opcode(), &[], out)?;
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
        Ok(PipeReceiveOutcome {
            reply_len,
            event: PipeReceiveEvent::DataAccepted {
                delivered_bytes,
                buffered_ooo: false,
                duplicate_or_stale: false,
                sack_emitted: should_ack,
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

    fn plan_end(
        &mut self,
        refresh: PipeRefreshMode,
        new_etag: Option<u32>,
        out: &mut [u8],
    ) -> Result<PipeFramePlan<'static>, PipeReceiveError> {
        let op = self.end_opcode();
        if self.buffered_mask != 0 {
            self.phase = PipeReceivePhase::Failed;
            self.pending_etag = None;
            self.buffered_mask = 0;
            self.slot_lens = [0; MAX_SACK_WINDOW];
            return self
                .reject_nack(op, out, PipeReceiveReject::Incomplete)
                .map(PipeFramePlan::Done);
        }
        if self.compressed {
            return Ok(PipeFramePlan::FinishCompressedEnd { refresh, new_etag });
        }
        self.finish_end(refresh, new_etag, out)
            .map(PipeFramePlan::Done)
    }

    fn fail_end_inflate<I: DirectInflater>(
        &mut self,
        reject: PipeReceiveReject,
        inflater: &mut I,
        out: &mut [u8],
    ) -> Result<PipeReceiveOutcome, PipeReceiveError> {
        let op = self.end_opcode();
        inflater.reset();
        self.phase = PipeReceivePhase::Failed;
        self.pending_etag = None;
        self.buffered_mask = 0;
        self.slot_lens = [0; MAX_SACK_WINDOW];
        self.reject_nack(op, out, reject)
    }

    fn finish_end(
        &mut self,
        refresh: PipeRefreshMode,
        new_etag: Option<u32>,
        out: &mut [u8],
    ) -> Result<PipeReceiveOutcome, PipeReceiveError> {
        let op = self.end_opcode();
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

        let reply_len = ResponseEncoder::encode_ack(op, &[], out)?;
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

    fn check_raw_payload_bounds(&self, chunk: &[u8]) -> Result<u32, PipeReceiveReject> {
        let Ok(chunk_len) = u32::try_from(chunk.len()) else {
            return Err(PipeReceiveReject::Overflow);
        };
        self.written_bytes
            .checked_add(chunk_len)
            .filter(|&n| n <= self.expected_bytes)
            .ok_or(PipeReceiveReject::Overflow)
    }

    fn deliver_payload_sync<I: DirectInflater, E>(
        &mut self,
        chunk: &[u8],
        inflater: &mut I,
        on_data: &mut impl FnMut(u32, &[u8]) -> Result<(), E>,
    ) -> Result<(), PipeReceiveReject> {
        if self.compressed {
            let mut next_written = self.written_bytes;
            let res = push_inflated_sync(
                inflater,
                chunk,
                self.written_bytes,
                self.expected_bytes,
                &mut next_written,
                on_data,
            );
            self.written_bytes = next_written;
            return res.map_err(PipeReceiveReject::from_delivery);
        }
        let next = self.check_raw_payload_bounds(chunk)?;
        if on_data(self.written_bytes, chunk).is_err() {
            return Err(PipeReceiveReject::SinkFailed);
        }
        self.written_bytes = next;
        Ok(())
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
            let mut next_written = self.written_bytes;
            let res = push_inflated_async(
                inflater,
                chunk,
                self.written_bytes,
                self.expected_bytes,
                &mut next_written,
                chunk_buf,
                on_data,
            )
            .await;
            self.written_bytes = next_written;
            return res.map_err(PipeReceiveReject::from_delivery);
        }
        let next = self.check_raw_payload_bounds(chunk)?;
        if on_data(self.written_bytes, chunk).await.is_err() {
            return Err(PipeReceiveReject::SinkFailed);
        }
        self.written_bytes = next;
        Ok(())
    }

    fn finish_compressed_sync<I: DirectInflater, E>(
        &mut self,
        inflater: &mut I,
        on_data: &mut impl FnMut(u32, &[u8]) -> Result<(), E>,
    ) -> Result<(), PipeReceiveReject> {
        let mut next_written = self.written_bytes;
        let res = finish_inflated_sync(
            inflater,
            self.written_bytes,
            self.expected_bytes,
            &mut next_written,
            on_data,
        );
        self.written_bytes = next_written;
        res.map_err(PipeReceiveReject::from_delivery)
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
        let mut next_written = self.written_bytes;
        let res = finish_inflated_async(
            inflater,
            self.written_bytes,
            self.expected_bytes,
            &mut next_written,
            chunk_buf,
            on_data,
        )
        .await;
        self.written_bytes = next_written;
        res.map_err(PipeReceiveReject::from_delivery)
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
mod kani_proofs;
