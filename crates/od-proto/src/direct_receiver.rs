//! Sans-I/O device-side state machine for Direct (`0x0070`–`0x0072`) and 1-bpp partial (`0x0076`) uploads.

use crate::command::{Command, CommandDecodeError, CommandDecoder, DirectEnd, DirectStart};
use crate::direct::{DirectRefreshMode, DriveStartConfig, PartialNack, PARTIAL_FLAG_COMPRESSED};
use crate::drive_modes::PartialRect;
use crate::generated::wire_constants::{self as wire, CommandOpcode};
use crate::response::{EncodeError, ResponseEncoder};

const CURRENT_COMMAND_ENVELOPE_PREFIX: u8 = 0x00;
const PARTIAL_PLANE_COUNT: u32 = 2;

/// Static panel and capability configuration for [`DirectReceiver`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectReceiverConfig {
    pub panel_width: u16,
    pub panel_height: u16,
    pub expected_frame_bytes: u32,
    pub supports_compression: bool,
    pub supports_partial: bool,
    pub is_1bpp: bool,
    pub initial_etag: Option<u32>,
}

/// Errors returned by a [`DirectInflater`] implementation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InflateError {
    Refused,
    CorruptStream,
    OutputOverflow,
}

/// Result of one pull-stepped inflate chunk call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InflateChunkResult {
    pub consumed: usize,
    pub produced: usize,
}

/// Zero-allocation streaming-inflate boundary for compressed Direct and partial uploads.
pub trait DirectInflater {
    fn begin(&mut self, expected_uncompressed: u32) -> Result<(), InflateError>;
    fn push(
        &mut self,
        compressed: &[u8],
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
    ) -> Result<u32, InflateError>;
    /// Pull-stepped decompression into caller-supplied `out`, returning bytes
    /// consumed from `compressed` and bytes written to `out`.
    fn push_chunk(
        &mut self,
        _compressed: &[u8],
        _out: &mut [u8],
    ) -> Result<InflateChunkResult, InflateError> {
        Err(InflateError::Refused)
    }
    fn finish(
        &mut self,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
    ) -> Result<u32, InflateError>;
    /// Pull-stepped flush at `END`; returns bytes written to `out`.
    fn finish_chunk(&mut self, _out: &mut [u8]) -> Result<usize, InflateError> {
        Ok(0)
    }
    fn reset(&mut self);
}

/// Default [`DirectInflater`] that refuses all compressed uploads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoInflater;

impl DirectInflater for NoInflater {
    fn begin(&mut self, _expected_uncompressed: u32) -> Result<(), InflateError> {
        Err(InflateError::Refused)
    }

    fn push(
        &mut self,
        _compressed: &[u8],
        _on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
    ) -> Result<u32, InflateError> {
        Err(InflateError::Refused)
    }

    fn finish(
        &mut self,
        _on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
    ) -> Result<u32, InflateError> {
        Err(InflateError::Refused)
    }

    fn reset(&mut self) {}
}

/// Current lifecycle phase of [`DirectReceiver`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectReceivePhase {
    Idle,
    Receiving,
    Refreshing,
    Complete,
    Failed,
}

/// Active transfer mode negotiated by `START`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectReceiveMode {
    Uncompressed,
    Compressed,
    Partial1bpp,
}

/// Reason a command frame was rejected with a protocol NACK.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectReceiveReject {
    CompressionRefused,
    Partial(PartialNack),
    Drive(u8),
    WrongPhase,
    Overflow,
    Incomplete,
    InflateFailed,
    SinkFailed,
    UnsupportedCommand,
    InvalidCommand,
}

/// Event emitted by [`DirectReceiver::handle_frame`] or [`DirectReceiver::complete_refresh`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectReceiveEvent {
    Started {
        mode: DirectReceiveMode,
        expected_bytes: u32,
    },
    DataWritten {
        offset: u32,
        len: u32,
    },
    RefreshRequested {
        refresh: DirectRefreshMode,
        pending_etag: Option<u32>,
    },
    Complete {
        committed_etag: Option<u32>,
    },
    RefreshTimeout,
    Rejected {
        reason: DirectReceiveReject,
    },
}

/// Result of processing one command frame or completing display refresh.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectReceiveOutcome {
    pub reply_len: usize,
    pub event: DirectReceiveEvent,
}

/// Fatal caller/API error from [`DirectReceiver`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectReceiveError {
    InvalidConfig,
    BufferTooShort,
    InvalidFrame,
    WrongPhase,
}

impl From<EncodeError> for DirectReceiveError {
    fn from(err: EncodeError) -> Self {
        match err {
            EncodeError::BufferTooShort => Self::BufferTooShort,
            EncodeError::InvalidOpcode | EncodeError::InvalidParameter => Self::InvalidFrame,
        }
    }
}

/// Allocation-free, zero-lifetime sans-I/O receiver for Direct and 1-bpp partial uploads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectReceiver {
    panel_width: u16,
    panel_height: u16,
    expected_frame_bytes: u32,
    expected_bytes: u32,
    received_bytes: u32,
    pending_etag: Option<u32>,
    committed_etag: Option<u32>,
    supports_compression: bool,
    supports_partial: bool,
    is_1bpp: bool,
    compressed: bool,
    active_partial_rect: Option<PartialRect>,
    phase: DirectReceivePhase,
    mode: DirectReceiveMode,
}

impl DirectReceiver {
    /// Creates a new receiver in [`DirectReceivePhase::Idle`].
    pub const fn new(config: DirectReceiverConfig) -> Result<Self, DirectReceiveError> {
        if config.panel_width == 0 || config.panel_height == 0 || config.expected_frame_bytes == 0 {
            return Err(DirectReceiveError::InvalidConfig);
        }
        Ok(Self {
            panel_width: config.panel_width,
            panel_height: config.panel_height,
            expected_frame_bytes: config.expected_frame_bytes,
            expected_bytes: 0,
            received_bytes: 0,
            pending_etag: None,
            committed_etag: config.initial_etag,
            supports_compression: config.supports_compression,
            supports_partial: config.supports_partial,
            is_1bpp: config.is_1bpp,
            compressed: false,
            active_partial_rect: None,
            phase: DirectReceivePhase::Idle,
            mode: DirectReceiveMode::Uncompressed,
        })
    }

    pub const fn phase(&self) -> DirectReceivePhase {
        self.phase
    }

    pub const fn received_bytes(&self) -> u32 {
        self.received_bytes
    }

    pub const fn expected_bytes(&self) -> u32 {
        self.expected_bytes
    }

    pub const fn committed_etag(&self) -> Option<u32> {
        self.committed_etag
    }

    /// Synchronize the committed ETag from a sibling receiver (e.g. Pipe) after
    /// a successful refresh so Direct and Pipe partial checks stay coherent.
    pub fn set_committed_etag(&mut self, etag: Option<u32>) {
        self.committed_etag = etag;
    }

    pub const fn active_partial_rect(&self) -> Option<PartialRect> {
        self.active_partial_rect
    }

    /// Resets active transfer state to [`DirectReceivePhase::Idle`], preserving `committed_etag`.
    pub fn reset(&mut self) {
        self.phase = DirectReceivePhase::Idle;
        self.mode = DirectReceiveMode::Uncompressed;
        self.compressed = false;
        self.active_partial_rect = None;
        self.expected_bytes = 0;
        self.received_bytes = 0;
        self.pending_etag = None;
    }

    /// Processes one host-to-device command frame and writes the response into `out`.
    ///
    /// # Output Capacity Contract
    /// - All 2-byte ACK/NACK outcomes require `out.len() >= 2`.
    /// - Any `CMD_PARTIAL_WRITE_START` rejection (`PartialNack`) requires `out.len() >= 3`.
    /// - A `CMD_PARTIAL_WRITE_START` with an empty `initial_stream` and uncompressed stream
    ///   that succeeds requires `out.len() >= 2`; when `CMD_PARTIAL_WRITE_START` is
    ///   compressed or carries a non-empty `initial_stream`, `out.len() >= 3` is preflighted
    ///   before invoking `inflater` or `on_data` so any failure can encode a 3-byte `PartialNack`.
    pub fn handle_frame<I: DirectInflater, E>(
        &mut self,
        frame: &[u8],
        inflater: &mut I,
        out: &mut [u8],
        mut on_data: impl FnMut(u32, &[u8]) -> Result<(), E>,
    ) -> Result<DirectReceiveOutcome, DirectReceiveError> {
        if frame.len() < 2 || frame[0] != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Err(DirectReceiveError::InvalidFrame);
        }
        let op_byte = frame[1];
        let op = CommandOpcode(u16::from(op_byte));
        if out.len() < 2 {
            return Err(DirectReceiveError::BufferTooShort);
        }

        if matches!(
            self.phase,
            DirectReceivePhase::Refreshing
                | DirectReceivePhase::Complete
                | DirectReceivePhase::Failed
        ) {
            return self.reject_nack(op, out, DirectReceiveReject::WrongPhase);
        }

        let cmd = match CommandDecoder::decode_direct(frame) {
            Ok(cmd) => cmd,
            Err(CommandDecodeError::InvalidPartialStart(nack)) => {
                return self.reject_partial(nack, out);
            }
            Err(CommandDecodeError::Truncated | CommandDecodeError::InvalidPayload)
                if u32::from(op_byte) == wire::CMD_PARTIAL_WRITE_START =>
            {
                return self.reject_partial(PartialNack::Stream, out);
            }
            Err(CommandDecodeError::UnknownOpcode) => {
                return self.reject_nack(op, out, DirectReceiveReject::UnsupportedCommand);
            }
            Err(_) => {
                return self.reject_nack(op, out, DirectReceiveReject::InvalidCommand);
            }
        };

        match (self.phase, cmd) {
            (DirectReceivePhase::Idle, Command::DirectWriteStart(start)) => {
                self.handle_direct_start(start, inflater, out, &mut on_data)
            }
            (
                DirectReceivePhase::Idle,
                Command::PartialWriteStart {
                    config,
                    initial_stream,
                },
            ) => self.handle_partial_start(config, initial_stream, inflater, out, &mut on_data),
            (
                DirectReceivePhase::Idle,
                Command::DirectWriteData(_) | Command::DirectWriteEnd(_),
            ) => self.reject_nack(op, out, DirectReceiveReject::WrongPhase),
            (
                DirectReceivePhase::Receiving,
                Command::DirectWriteStart(_) | Command::PartialWriteStart { .. },
            ) => self.reject_nack(op, out, DirectReceiveReject::WrongPhase),
            (DirectReceivePhase::Receiving, Command::DirectWriteData(chunk)) => {
                self.handle_data(chunk, inflater, out, &mut on_data)
            }
            (DirectReceivePhase::Receiving, Command::DirectWriteEnd(end)) => {
                self.handle_end(end, inflater, out, &mut on_data)
            }
            _ => self.reject_nack(op, out, DirectReceiveReject::UnsupportedCommand),
        }
    }

    /// Async variant of [`Self::handle_frame`] that streams uncompressed and
    /// pull-inflated chunks to an async `on_data` sink.
    pub async fn handle_frame_async<I, E, F>(
        &mut self,
        frame: &[u8],
        inflater: &mut I,
        out: &mut [u8],
        chunk_buf: &mut [u8],
        mut on_data: F,
    ) -> Result<DirectReceiveOutcome, DirectReceiveError>
    where
        I: DirectInflater,
        F: core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), E>,
    {
        if frame.len() < 2 || frame[0] != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Err(DirectReceiveError::InvalidFrame);
        }
        let op_byte = frame[1];
        let op = CommandOpcode(u16::from(op_byte));
        if out.len() < 2 {
            return Err(DirectReceiveError::BufferTooShort);
        }

        if matches!(
            self.phase,
            DirectReceivePhase::Refreshing
                | DirectReceivePhase::Complete
                | DirectReceivePhase::Failed
        ) {
            return self.reject_nack(op, out, DirectReceiveReject::WrongPhase);
        }

        let cmd = match CommandDecoder::decode_direct(frame) {
            Ok(cmd) => cmd,
            Err(CommandDecodeError::InvalidPartialStart(nack)) => {
                return self.reject_partial(nack, out);
            }
            Err(CommandDecodeError::Truncated | CommandDecodeError::InvalidPayload)
                if u32::from(op_byte) == wire::CMD_PARTIAL_WRITE_START =>
            {
                return self.reject_partial(PartialNack::Stream, out);
            }
            Err(CommandDecodeError::UnknownOpcode) => {
                return self.reject_nack(op, out, DirectReceiveReject::UnsupportedCommand);
            }
            Err(_) => {
                return self.reject_nack(op, out, DirectReceiveReject::InvalidCommand);
            }
        };

        match (self.phase, cmd) {
            (DirectReceivePhase::Idle, Command::DirectWriteStart(start)) => {
                self.handle_direct_start_async(start, inflater, out, chunk_buf, &mut on_data)
                    .await
            }
            (
                DirectReceivePhase::Idle,
                Command::PartialWriteStart {
                    config,
                    initial_stream,
                },
            ) => {
                self.handle_partial_start_async(
                    config,
                    initial_stream,
                    inflater,
                    out,
                    chunk_buf,
                    &mut on_data,
                )
                .await
            }
            (
                DirectReceivePhase::Idle,
                Command::DirectWriteData(_) | Command::DirectWriteEnd(_),
            ) => self.reject_nack(op, out, DirectReceiveReject::WrongPhase),
            (
                DirectReceivePhase::Receiving,
                Command::DirectWriteStart(_) | Command::PartialWriteStart { .. },
            ) => self.reject_nack(op, out, DirectReceiveReject::WrongPhase),
            (DirectReceivePhase::Receiving, Command::DirectWriteData(chunk)) => {
                self.handle_data_async(chunk, inflater, out, chunk_buf, &mut on_data)
                    .await
            }
            (DirectReceivePhase::Receiving, Command::DirectWriteEnd(end)) => {
                self.handle_end_async(end, inflater, out, chunk_buf, &mut on_data)
                    .await
            }
            _ => self.reject_nack(op, out, DirectReceiveReject::UnsupportedCommand),
        }
    }

    /// Completes display refresh after [`DirectReceiveEvent::RefreshRequested`].
    pub fn complete_refresh(
        &mut self,
        success: bool,
        out: &mut [u8],
    ) -> Result<DirectReceiveOutcome, DirectReceiveError> {
        if self.phase != DirectReceivePhase::Refreshing {
            return Err(DirectReceiveError::WrongPhase);
        }
        let reply_len = if success {
            ResponseEncoder::encode_refresh_success(out)?
        } else {
            ResponseEncoder::encode_refresh_timeout(out)?
        };
        if success {
            self.committed_etag = self.pending_etag;
            self.pending_etag = None;
            self.phase = DirectReceivePhase::Complete;
            Ok(DirectReceiveOutcome {
                reply_len,
                event: DirectReceiveEvent::Complete {
                    committed_etag: self.committed_etag,
                },
            })
        } else {
            self.pending_etag = None;
            self.phase = DirectReceivePhase::Failed;
            Ok(DirectReceiveOutcome {
                reply_len,
                event: DirectReceiveEvent::RefreshTimeout,
            })
        }
    }

    fn handle_direct_start<I: DirectInflater, E>(
        &mut self,
        start: DirectStart<'_>,
        inflater: &mut I,
        out: &mut [u8],
        on_data: &mut impl FnMut(u32, &[u8]) -> Result<(), E>,
    ) -> Result<DirectReceiveOutcome, DirectReceiveError> {
        let op = CommandOpcode(wire::CMD_DIRECT_WRITE_START as u16);
        match start {
            DirectStart::Bare => {
                let reply_len = ResponseEncoder::encode_ack(op, &[], out)?;
                self.phase = DirectReceivePhase::Receiving;
                self.mode = DirectReceiveMode::Uncompressed;
                self.compressed = false;
                self.active_partial_rect = None;
                self.expected_bytes = self.expected_frame_bytes;
                self.received_bytes = 0;
                self.pending_etag = None;
                Ok(DirectReceiveOutcome {
                    reply_len,
                    event: DirectReceiveEvent::Started {
                        mode: DirectReceiveMode::Uncompressed,
                        expected_bytes: self.expected_bytes,
                    },
                })
            }
            DirectStart::Compressed {
                uncompressed_size,
                initial_zlib,
            } => {
                if !self.supports_compression
                    || uncompressed_size != self.expected_frame_bytes
                    || inflater.begin(uncompressed_size).is_err()
                {
                    inflater.reset();
                    return self.reject_nack(op, out, DirectReceiveReject::CompressionRefused);
                }
                let mut written = 0u32;
                if !initial_zlib.is_empty() {
                    if let Err(reject) = push_inflated(
                        inflater,
                        initial_zlib,
                        0,
                        uncompressed_size,
                        &mut written,
                        on_data,
                    ) {
                        inflater.reset();
                        return self.reject_nack(op, out, reject);
                    }
                }
                let reply_len = ResponseEncoder::encode_ack(op, &[], out)?;
                self.phase = DirectReceivePhase::Receiving;
                self.mode = DirectReceiveMode::Compressed;
                self.compressed = true;
                self.active_partial_rect = None;
                self.expected_bytes = uncompressed_size;
                self.received_bytes = written;
                self.pending_etag = None;
                Ok(DirectReceiveOutcome {
                    reply_len,
                    event: DirectReceiveEvent::Started {
                        mode: DirectReceiveMode::Compressed,
                        expected_bytes: uncompressed_size,
                    },
                })
            }
        }
    }

    fn handle_partial_start<I: DirectInflater, E>(
        &mut self,
        pcfg: crate::direct::PartialStartConfig,
        initial_stream: &[u8],
        inflater: &mut I,
        out: &mut [u8],
        on_data: &mut impl FnMut(u32, &[u8]) -> Result<(), E>,
    ) -> Result<DirectReceiveOutcome, DirectReceiveError> {
        if !self.supports_partial || !self.is_1bpp {
            return self.reject_partial(PartialNack::Unsupported, out);
        }
        if self.committed_etag != Some(pcfg.old_etag) {
            return self.reject_partial(PartialNack::EtagMismatch, out);
        }
        if u32::from(pcfg.x) + u32::from(pcfg.w) > u32::from(self.panel_width)
            || u32::from(pcfg.y) + u32::from(pcfg.h) > u32::from(self.panel_height)
        {
            return self.reject_partial(PartialNack::RectOob, out);
        }
        let plane_bytes = u32::from(pcfg.w / 8).saturating_mul(u32::from(pcfg.h));
        let Some(expected) = plane_bytes
            .checked_mul(PARTIAL_PLANE_COUNT)
            .filter(|&n| n > 0)
        else {
            return self.reject_partial(PartialNack::Stream, out);
        };

        let compressed = (pcfg.flags & PARTIAL_FLAG_COMPRESSED) != 0;
        if compressed && !self.supports_compression {
            return self.reject_partial(PartialNack::Flags, out);
        }
        if (compressed || !initial_stream.is_empty()) && out.len() < 3 {
            return Err(DirectReceiveError::BufferTooShort);
        }
        if compressed && inflater.begin(expected).is_err() {
            inflater.reset();
            return self.reject_partial(PartialNack::Flags, out);
        }
        let mut written = 0u32;
        if compressed {
            if !initial_stream.is_empty()
                && push_inflated(inflater, initial_stream, 0, expected, &mut written, on_data)
                    .is_err()
            {
                inflater.reset();
                return self.reject_partial(PartialNack::Stream, out);
            }
        } else if !initial_stream.is_empty() {
            let Ok(chunk_len) = u32::try_from(initial_stream.len()) else {
                return self.reject_partial(PartialNack::Stream, out);
            };
            if chunk_len > expected {
                return self.reject_partial(PartialNack::Stream, out);
            }
            if on_data(0, initial_stream).is_err() {
                return self.reject_partial(PartialNack::Stream, out);
            }
            written = chunk_len;
        }

        let op = CommandOpcode(wire::CMD_PARTIAL_WRITE_START as u16);
        let reply_len = ResponseEncoder::encode_ack(op, &[], out)?;
        self.phase = DirectReceivePhase::Receiving;
        self.mode = DirectReceiveMode::Partial1bpp;
        self.compressed = compressed;
        self.active_partial_rect = Some(PartialRect {
            x: pcfg.x,
            y: pcfg.y,
            w: pcfg.w,
            h: pcfg.h,
        });
        self.expected_bytes = expected;
        self.received_bytes = written;
        self.pending_etag = Some(pcfg.new_etag);
        Ok(DirectReceiveOutcome {
            reply_len,
            event: DirectReceiveEvent::Started {
                mode: DirectReceiveMode::Partial1bpp,
                expected_bytes: expected,
            },
        })
    }

    fn handle_data<I: DirectInflater, E>(
        &mut self,
        chunk: &[u8],
        inflater: &mut I,
        out: &mut [u8],
        on_data: &mut impl FnMut(u32, &[u8]) -> Result<(), E>,
    ) -> Result<DirectReceiveOutcome, DirectReceiveError> {
        let op = CommandOpcode(wire::CMD_DIRECT_WRITE_DATA as u16);
        if self.compressed {
            let start_offset = self.received_bytes;
            let mut next_written = start_offset;
            if let Err(reject) = push_inflated(
                inflater,
                chunk,
                start_offset,
                self.expected_bytes,
                &mut next_written,
                on_data,
            ) {
                inflater.reset();
                self.phase = DirectReceivePhase::Failed;
                self.pending_etag = None;
                return self.reject_nack(op, out, reject);
            }
            let reply_len = ResponseEncoder::encode_ack(op, &[], out)?;
            self.received_bytes = next_written;
            return Ok(DirectReceiveOutcome {
                reply_len,
                event: DirectReceiveEvent::DataWritten {
                    offset: start_offset,
                    len: next_written - start_offset,
                },
            });
        }

        let Ok(chunk_len) = u32::try_from(chunk.len()) else {
            return self.reject_nack(op, out, DirectReceiveReject::Overflow);
        };
        let Some(end) = self
            .received_bytes
            .checked_add(chunk_len)
            .filter(|&n| n <= self.expected_bytes)
        else {
            return self.reject_nack(op, out, DirectReceiveReject::Overflow);
        };
        if on_data(self.received_bytes, chunk).is_err() {
            self.phase = DirectReceivePhase::Failed;
            self.pending_etag = None;
            return self.reject_nack(op, out, DirectReceiveReject::SinkFailed);
        }
        let offset = self.received_bytes;
        let reply_len = ResponseEncoder::encode_ack(op, &[], out)?;
        self.received_bytes = end;
        Ok(DirectReceiveOutcome {
            reply_len,
            event: DirectReceiveEvent::DataWritten {
                offset,
                len: chunk_len,
            },
        })
    }

    fn handle_end<I: DirectInflater, E>(
        &mut self,
        end: DirectEnd,
        inflater: &mut I,
        out: &mut [u8],
        on_data: &mut impl FnMut(u32, &[u8]) -> Result<(), E>,
    ) -> Result<DirectReceiveOutcome, DirectReceiveError> {
        let op = CommandOpcode(wire::CMD_DIRECT_WRITE_END as u16);
        if self.compressed {
            let mut next_written = self.received_bytes;
            if let Err(reject) = finish_inflated(
                inflater,
                self.received_bytes,
                self.expected_bytes,
                &mut next_written,
                on_data,
            ) {
                inflater.reset();
                self.phase = DirectReceivePhase::Failed;
                self.pending_etag = None;
                return self.reject_nack(op, out, reject);
            }
            self.received_bytes = next_written;
        }
        if self.received_bytes != self.expected_bytes {
            self.phase = DirectReceivePhase::Failed;
            self.pending_etag = None;
            return self.reject_nack(op, out, DirectReceiveReject::Incomplete);
        }
        if self.mode != DirectReceiveMode::Partial1bpp {
            self.pending_etag = end.new_etag.filter(|&e| e != 0);
        }
        let reply_len = ResponseEncoder::encode_ack(op, &[], out)?;
        self.phase = DirectReceivePhase::Refreshing;
        Ok(DirectReceiveOutcome {
            reply_len,
            event: DirectReceiveEvent::RefreshRequested {
                refresh: end.refresh,
                pending_etag: self.pending_etag,
            },
        })
    }

    fn reject_nack(
        &self,
        op: CommandOpcode,
        out: &mut [u8],
        reason: DirectReceiveReject,
    ) -> Result<DirectReceiveOutcome, DirectReceiveError> {
        let reply_len = ResponseEncoder::encode_nack(op, &[], out)?;
        Ok(DirectReceiveOutcome {
            reply_len,
            event: DirectReceiveEvent::Rejected { reason },
        })
    }

    fn reject_partial(
        &self,
        nack: PartialNack,
        out: &mut [u8],
    ) -> Result<DirectReceiveOutcome, DirectReceiveError> {
        let reply_len = ResponseEncoder::encode_partial_start_nack(nack, out)?;
        Ok(DirectReceiveOutcome {
            reply_len,
            event: DirectReceiveEvent::Rejected {
                reason: DirectReceiveReject::Partial(nack),
            },
        })
    }

    fn reject_drive(
        &self,
        err: u8,
        mode: u8,
        out: &mut [u8],
    ) -> Result<DirectReceiveOutcome, DirectReceiveError> {
        let reply_len = ResponseEncoder::encode_drive_start_nack(err, mode, out)?;
        Ok(DirectReceiveOutcome {
            reply_len,
            event: DirectReceiveEvent::Rejected {
                reason: DirectReceiveReject::Drive(err),
            },
        })
    }

    /// Validates and begins a `CMD_DIRECT_WRITE_START` (`0x0070`) or
    /// `CMD_PARTIAL_WRITE_START` (`0x0076`) session without streaming any inline
    /// `initial_zlib` / `initial_stream` bytes yet, returning `(outcome, initial_offset)`.
    /// Callers must call `begin_frame` on the display sink before feeding
    /// `&frame[initial_offset..]` via [`Self::feed_initial_drive_data_async`].
    pub fn begin_start_header<I: DirectInflater>(
        &mut self,
        frame: &[u8],
        inflater: &mut I,
        out: &mut [u8],
    ) -> Result<(DirectReceiveOutcome, usize), DirectReceiveError> {
        let (&prefix, rest) = frame
            .split_first()
            .ok_or(DirectReceiveError::InvalidFrame)?;
        let (&op_byte, _) = rest.split_first().ok_or(DirectReceiveError::InvalidFrame)?;
        if prefix != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Err(DirectReceiveError::InvalidFrame);
        }
        let op = CommandOpcode(u16::from(op_byte));
        if self.phase != DirectReceivePhase::Idle {
            return self
                .reject_nack(op, out, DirectReceiveReject::WrongPhase)
                .map(|o| (o, frame.len()));
        }
        let cmd = match CommandDecoder::decode_direct(frame) {
            Ok(cmd) => cmd,
            Err(CommandDecodeError::InvalidPartialStart(nack)) => {
                return self.reject_partial(nack, out).map(|o| (o, frame.len()));
            }
            Err(CommandDecodeError::Truncated | CommandDecodeError::InvalidPayload)
                if u32::from(op_byte) == wire::CMD_PARTIAL_WRITE_START =>
            {
                return self
                    .reject_partial(PartialNack::Stream, out)
                    .map(|o| (o, frame.len()));
            }
            Err(CommandDecodeError::UnknownOpcode) => {
                return self
                    .reject_nack(op, out, DirectReceiveReject::UnsupportedCommand)
                    .map(|o| (o, frame.len()));
            }
            Err(_) => {
                return self
                    .reject_nack(op, out, DirectReceiveReject::InvalidCommand)
                    .map(|o| (o, frame.len()));
            }
        };
        match cmd {
            Command::DirectWriteStart(DirectStart::Bare) => {
                let reply_len = ResponseEncoder::encode_ack(op, &[], out)?;
                self.phase = DirectReceivePhase::Receiving;
                self.mode = DirectReceiveMode::Uncompressed;
                self.compressed = false;
                self.active_partial_rect = None;
                self.expected_bytes = self.expected_frame_bytes;
                self.received_bytes = 0;
                self.pending_etag = None;
                Ok((
                    DirectReceiveOutcome {
                        reply_len,
                        event: DirectReceiveEvent::Started {
                            mode: DirectReceiveMode::Uncompressed,
                            expected_bytes: self.expected_bytes,
                        },
                    },
                    frame.len(),
                ))
            }
            Command::DirectWriteStart(DirectStart::Compressed {
                uncompressed_size,
                initial_zlib,
            }) => {
                if !self.supports_compression
                    || uncompressed_size != self.expected_frame_bytes
                    || inflater.begin(uncompressed_size).is_err()
                {
                    inflater.reset();
                    return self
                        .reject_nack(op, out, DirectReceiveReject::CompressionRefused)
                        .map(|o| (o, frame.len()));
                }
                let reply_len = ResponseEncoder::encode_ack(op, &[], out)?;
                self.phase = DirectReceivePhase::Receiving;
                self.mode = DirectReceiveMode::Compressed;
                self.compressed = true;
                self.active_partial_rect = None;
                self.expected_bytes = uncompressed_size;
                self.received_bytes = 0;
                self.pending_etag = None;
                let initial_offset = frame.len().saturating_sub(initial_zlib.len());
                Ok((
                    DirectReceiveOutcome {
                        reply_len,
                        event: DirectReceiveEvent::Started {
                            mode: DirectReceiveMode::Compressed,
                            expected_bytes: uncompressed_size,
                        },
                    },
                    initial_offset,
                ))
            }
            Command::PartialWriteStart {
                config: pcfg,
                initial_stream,
            } => {
                if !self.supports_partial || !self.is_1bpp {
                    return self
                        .reject_partial(PartialNack::Unsupported, out)
                        .map(|o| (o, frame.len()));
                }
                if self.committed_etag != Some(pcfg.old_etag) {
                    return self
                        .reject_partial(PartialNack::EtagMismatch, out)
                        .map(|o| (o, frame.len()));
                }
                if u32::from(pcfg.x) + u32::from(pcfg.w) > u32::from(self.panel_width)
                    || u32::from(pcfg.y) + u32::from(pcfg.h) > u32::from(self.panel_height)
                {
                    return self
                        .reject_partial(PartialNack::RectOob, out)
                        .map(|o| (o, frame.len()));
                }
                let plane_bytes = u32::from(pcfg.w / 8).saturating_mul(u32::from(pcfg.h));
                let Some(expected) = plane_bytes
                    .checked_mul(PARTIAL_PLANE_COUNT)
                    .filter(|&n| n > 0)
                else {
                    return self
                        .reject_partial(PartialNack::Stream, out)
                        .map(|o| (o, frame.len()));
                };
                let compressed = (pcfg.flags & PARTIAL_FLAG_COMPRESSED) != 0;
                if compressed && !self.supports_compression {
                    return self
                        .reject_partial(PartialNack::Flags, out)
                        .map(|o| (o, frame.len()));
                }
                if compressed && inflater.begin(expected).is_err() {
                    inflater.reset();
                    return self
                        .reject_partial(PartialNack::Flags, out)
                        .map(|o| (o, frame.len()));
                }
                let reply_len = ResponseEncoder::encode_ack(op, &[], out)?;
                self.phase = DirectReceivePhase::Receiving;
                self.mode = DirectReceiveMode::Partial1bpp;
                self.compressed = compressed;
                self.active_partial_rect = Some(PartialRect {
                    x: pcfg.x,
                    y: pcfg.y,
                    w: pcfg.w,
                    h: pcfg.h,
                });
                self.expected_bytes = expected;
                self.received_bytes = 0;
                self.pending_etag = Some(pcfg.new_etag);
                let initial_offset = frame.len().saturating_sub(initial_stream.len());
                Ok((
                    DirectReceiveOutcome {
                        reply_len,
                        event: DirectReceiveEvent::Started {
                            mode: DirectReceiveMode::Partial1bpp,
                            expected_bytes: expected,
                        },
                    },
                    initial_offset,
                ))
            }
            _ => self
                .reject_nack(op, out, DirectReceiveReject::UnsupportedCommand)
                .map(|o| (o, frame.len())),
        }
    }

    /// Starts a `CMD_DRIVE_WRITE_START` (`0x0085`) session after the caller resolves
    /// `mode`, `passes`, `expected_bytes`, and `temp_c` from the device config.
    pub fn begin_drive_write<I: DirectInflater>(
        &mut self,
        cfg: DriveStartConfig,
        resolved_passes: u8,
        expected_bytes: u32,
        temp_c: i8,
        inflater: &mut I,
        out: &mut [u8],
    ) -> Result<DirectReceiveOutcome, DirectReceiveError> {
        if !matches!(
            self.phase,
            DirectReceivePhase::Idle | DirectReceivePhase::Complete | DirectReceivePhase::Failed
        ) {
            return Err(DirectReceiveError::WrongPhase);
        }
        if !cfg.is_valid() {
            return self.reject_drive(wire::OD_ERR_DRIVE_BAD_ARGS as u8, cfg.mode, out);
        }
        let unsupported_flags = (wire::DRIVE_WRITE_FLAG_PIPELINED as u8) | 0x04;
        if (cfg.flags & unsupported_flags) != 0 {
            return self.reject_drive(wire::OD_ERR_DRIVE_UNSUPPORTED as u8, cfg.mode, out);
        }
        if let Some(old_etag) = cfg.old_etag {
            if old_etag != 0 && self.committed_etag != Some(old_etag) {
                return self.reject_drive(wire::OD_ERR_DRIVE_ETAG_MISMATCH as u8, cfg.mode, out);
            }
        }
        let compressed = (cfg.flags & (wire::DRIVE_WRITE_FLAG_COMPRESSED as u8)) != 0;
        if compressed {
            if !self.supports_compression {
                return self.reject_drive(wire::OD_ERR_DRIVE_UNSUPPORTED as u8, cfg.mode, out);
            }
            if cfg.uncompressed_size != Some(expected_bytes)
                || inflater.begin(expected_bytes).is_err()
            {
                inflater.reset();
                return self.reject_drive(wire::OD_ERR_DRIVE_BAD_SIZE as u8, cfg.mode, out);
            }
        } else {
            inflater.reset();
        }

        let reply_len =
            ResponseEncoder::encode_drive_start_ack(cfg.mode, resolved_passes, temp_c, out)?;
        self.phase = DirectReceivePhase::Receiving;
        self.mode = if compressed {
            DirectReceiveMode::Compressed
        } else {
            DirectReceiveMode::Uncompressed
        };
        self.compressed = compressed;
        self.active_partial_rect = cfg.rect;
        self.expected_bytes = expected_bytes;
        self.received_bytes = 0;
        self.pending_etag = None;
        Ok(DirectReceiveOutcome {
            reply_len,
            event: DirectReceiveEvent::Started {
                mode: self.mode,
                expected_bytes,
            },
        })
    }

    /// Streams optional inline `initial_data` from `CMD_DRIVE_WRITE_START` (`0x0085`)
    /// into `on_data` after `sink.begin_frame` has succeeded.
    pub async fn feed_initial_drive_data_async<I, E, F>(
        &mut self,
        initial_data: &[u8],
        inflater: &mut I,
        chunk_buf: &mut [u8],
        mut on_data: F,
    ) -> Result<(), DirectReceiveReject>
    where
        I: DirectInflater,
        F: AsyncFnMut(u32, &[u8]) -> Result<(), E>,
    {
        if initial_data.is_empty() {
            return Ok(());
        }
        if self.phase != DirectReceivePhase::Receiving {
            return Err(DirectReceiveReject::WrongPhase);
        }
        if self.compressed {
            let mut next_written = self.received_bytes;
            push_inflated_async(
                inflater,
                initial_data,
                self.received_bytes,
                self.expected_bytes,
                &mut next_written,
                chunk_buf,
                &mut on_data,
            )
            .await
            .inspect_err(|_| {
                inflater.reset();
                self.phase = DirectReceivePhase::Failed;
            })?;
            self.received_bytes = next_written;
            Ok(())
        } else {
            let Ok(chunk_len) = u32::try_from(initial_data.len()) else {
                self.phase = DirectReceivePhase::Failed;
                return Err(DirectReceiveReject::Overflow);
            };
            let Some(next) = self.received_bytes.checked_add(chunk_len) else {
                self.phase = DirectReceivePhase::Failed;
                return Err(DirectReceiveReject::Overflow);
            };
            if next > self.expected_bytes {
                self.phase = DirectReceivePhase::Failed;
                return Err(DirectReceiveReject::Overflow);
            }
            if on_data(self.received_bytes, initial_data).await.is_err() {
                self.phase = DirectReceivePhase::Failed;
                return Err(DirectReceiveReject::SinkFailed);
            }
            self.received_bytes = next;
            Ok(())
        }
    }

    async fn handle_direct_start_async<I, E, F>(
        &mut self,
        start: DirectStart<'_>,
        inflater: &mut I,
        out: &mut [u8],
        chunk_buf: &mut [u8],
        on_data: &mut F,
    ) -> Result<DirectReceiveOutcome, DirectReceiveError>
    where
        I: DirectInflater,
        F: core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), E>,
    {
        let op = CommandOpcode(wire::CMD_DIRECT_WRITE_START as u16);
        match start {
            DirectStart::Bare => {
                let reply_len = ResponseEncoder::encode_ack(op, &[], out)?;
                self.phase = DirectReceivePhase::Receiving;
                self.mode = DirectReceiveMode::Uncompressed;
                self.compressed = false;
                self.active_partial_rect = None;
                self.expected_bytes = self.expected_frame_bytes;
                self.received_bytes = 0;
                self.pending_etag = None;
                Ok(DirectReceiveOutcome {
                    reply_len,
                    event: DirectReceiveEvent::Started {
                        mode: DirectReceiveMode::Uncompressed,
                        expected_bytes: self.expected_bytes,
                    },
                })
            }
            DirectStart::Compressed {
                uncompressed_size,
                initial_zlib,
            } => {
                if !self.supports_compression
                    || uncompressed_size != self.expected_frame_bytes
                    || inflater.begin(uncompressed_size).is_err()
                {
                    inflater.reset();
                    return self.reject_nack(op, out, DirectReceiveReject::CompressionRefused);
                }
                let mut written = 0u32;
                if !initial_zlib.is_empty() {
                    if let Err(reject) = push_inflated_async(
                        inflater,
                        initial_zlib,
                        0,
                        uncompressed_size,
                        &mut written,
                        chunk_buf,
                        on_data,
                    )
                    .await
                    {
                        inflater.reset();
                        return self.reject_nack(op, out, reject);
                    }
                }
                let reply_len = ResponseEncoder::encode_ack(op, &[], out)?;
                self.phase = DirectReceivePhase::Receiving;
                self.mode = DirectReceiveMode::Compressed;
                self.compressed = true;
                self.active_partial_rect = None;
                self.expected_bytes = uncompressed_size;
                self.received_bytes = written;
                self.pending_etag = None;
                Ok(DirectReceiveOutcome {
                    reply_len,
                    event: DirectReceiveEvent::Started {
                        mode: DirectReceiveMode::Compressed,
                        expected_bytes: uncompressed_size,
                    },
                })
            }
        }
    }

    async fn handle_partial_start_async<I, E, F>(
        &mut self,
        pcfg: crate::direct::PartialStartConfig,
        initial_stream: &[u8],
        inflater: &mut I,
        out: &mut [u8],
        chunk_buf: &mut [u8],
        on_data: &mut F,
    ) -> Result<DirectReceiveOutcome, DirectReceiveError>
    where
        I: DirectInflater,
        F: core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), E>,
    {
        if !self.supports_partial || !self.is_1bpp {
            return self.reject_partial(PartialNack::Unsupported, out);
        }
        if self.committed_etag != Some(pcfg.old_etag) {
            return self.reject_partial(PartialNack::EtagMismatch, out);
        }
        if u32::from(pcfg.x) + u32::from(pcfg.w) > u32::from(self.panel_width)
            || u32::from(pcfg.y) + u32::from(pcfg.h) > u32::from(self.panel_height)
        {
            return self.reject_partial(PartialNack::RectOob, out);
        }
        let plane_bytes = u32::from(pcfg.w / 8).saturating_mul(u32::from(pcfg.h));
        let Some(expected) = plane_bytes
            .checked_mul(PARTIAL_PLANE_COUNT)
            .filter(|&n| n > 0)
        else {
            return self.reject_partial(PartialNack::Stream, out);
        };

        let compressed = (pcfg.flags & PARTIAL_FLAG_COMPRESSED) != 0;
        if compressed && !self.supports_compression {
            return self.reject_partial(PartialNack::Flags, out);
        }
        if (compressed || !initial_stream.is_empty()) && out.len() < 3 {
            return Err(DirectReceiveError::BufferTooShort);
        }
        if compressed && inflater.begin(expected).is_err() {
            inflater.reset();
            return self.reject_partial(PartialNack::Flags, out);
        }
        let mut written = 0u32;
        if compressed {
            if !initial_stream.is_empty()
                && push_inflated_async(
                    inflater,
                    initial_stream,
                    0,
                    expected,
                    &mut written,
                    chunk_buf,
                    on_data,
                )
                .await
                .is_err()
            {
                inflater.reset();
                return self.reject_partial(PartialNack::Stream, out);
            }
        } else if !initial_stream.is_empty() {
            let Ok(chunk_len) = u32::try_from(initial_stream.len()) else {
                return self.reject_partial(PartialNack::Stream, out);
            };
            if chunk_len > expected {
                return self.reject_partial(PartialNack::Stream, out);
            }
            if on_data(0, initial_stream).await.is_err() {
                return self.reject_partial(PartialNack::Stream, out);
            }
            written = chunk_len;
        }

        let op = CommandOpcode(wire::CMD_PARTIAL_WRITE_START as u16);
        let reply_len = ResponseEncoder::encode_ack(op, &[], out)?;
        self.phase = DirectReceivePhase::Receiving;
        self.mode = DirectReceiveMode::Partial1bpp;
        self.compressed = compressed;
        self.active_partial_rect = Some(PartialRect {
            x: pcfg.x,
            y: pcfg.y,
            w: pcfg.w,
            h: pcfg.h,
        });
        self.expected_bytes = expected;
        self.received_bytes = written;
        self.pending_etag = Some(pcfg.new_etag);
        Ok(DirectReceiveOutcome {
            reply_len,
            event: DirectReceiveEvent::Started {
                mode: DirectReceiveMode::Partial1bpp,
                expected_bytes: expected,
            },
        })
    }

    async fn handle_data_async<I, E, F>(
        &mut self,
        chunk: &[u8],
        inflater: &mut I,
        out: &mut [u8],
        chunk_buf: &mut [u8],
        on_data: &mut F,
    ) -> Result<DirectReceiveOutcome, DirectReceiveError>
    where
        I: DirectInflater,
        F: core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), E>,
    {
        let op = CommandOpcode(wire::CMD_DIRECT_WRITE_DATA as u16);
        if self.compressed {
            let start_offset = self.received_bytes;
            let mut next_written = start_offset;
            if let Err(reject) = push_inflated_async(
                inflater,
                chunk,
                start_offset,
                self.expected_bytes,
                &mut next_written,
                chunk_buf,
                on_data,
            )
            .await
            {
                inflater.reset();
                self.phase = DirectReceivePhase::Failed;
                self.pending_etag = None;
                return self.reject_nack(op, out, reject);
            }
            let reply_len = ResponseEncoder::encode_ack(op, &[], out)?;
            self.received_bytes = next_written;
            return Ok(DirectReceiveOutcome {
                reply_len,
                event: DirectReceiveEvent::DataWritten {
                    offset: start_offset,
                    len: next_written - start_offset,
                },
            });
        }

        let Ok(chunk_len) = u32::try_from(chunk.len()) else {
            return self.reject_nack(op, out, DirectReceiveReject::Overflow);
        };
        let Some(end) = self
            .received_bytes
            .checked_add(chunk_len)
            .filter(|&n| n <= self.expected_bytes)
        else {
            return self.reject_nack(op, out, DirectReceiveReject::Overflow);
        };
        if on_data(self.received_bytes, chunk).await.is_err() {
            self.phase = DirectReceivePhase::Failed;
            self.pending_etag = None;
            return self.reject_nack(op, out, DirectReceiveReject::SinkFailed);
        }
        let offset = self.received_bytes;
        let reply_len = ResponseEncoder::encode_ack(op, &[], out)?;
        self.received_bytes = end;
        Ok(DirectReceiveOutcome {
            reply_len,
            event: DirectReceiveEvent::DataWritten {
                offset,
                len: chunk_len,
            },
        })
    }

    async fn handle_end_async<I, E, F>(
        &mut self,
        end: DirectEnd,
        inflater: &mut I,
        out: &mut [u8],
        chunk_buf: &mut [u8],
        on_data: &mut F,
    ) -> Result<DirectReceiveOutcome, DirectReceiveError>
    where
        I: DirectInflater,
        F: core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), E>,
    {
        let op = CommandOpcode(wire::CMD_DIRECT_WRITE_END as u16);
        if self.compressed {
            let mut next_written = self.received_bytes;
            if let Err(reject) = finish_inflated_async(
                inflater,
                self.received_bytes,
                self.expected_bytes,
                &mut next_written,
                chunk_buf,
                on_data,
            )
            .await
            {
                inflater.reset();
                self.phase = DirectReceivePhase::Failed;
                self.pending_etag = None;
                return self.reject_nack(op, out, reject);
            }
            self.received_bytes = next_written;
        }
        if self.received_bytes != self.expected_bytes {
            self.phase = DirectReceivePhase::Failed;
            self.pending_etag = None;
            return self.reject_nack(op, out, DirectReceiveReject::Incomplete);
        }
        if self.mode != DirectReceiveMode::Partial1bpp {
            self.pending_etag = end.new_etag.filter(|&e| e != 0);
        }
        let reply_len = ResponseEncoder::encode_ack(op, &[], out)?;
        self.phase = DirectReceivePhase::Refreshing;
        Ok(DirectReceiveOutcome {
            reply_len,
            event: DirectReceiveEvent::RefreshRequested {
                refresh: end.refresh,
                pending_etag: self.pending_etag,
            },
        })
    }
}

fn push_inflated<I: DirectInflater, E>(
    inflater: &mut I,
    compressed: &[u8],
    start_offset: u32,
    expected_bytes: u32,
    written_out: &mut u32,
    on_data: &mut impl FnMut(u32, &[u8]) -> Result<(), E>,
) -> Result<(), DirectReceiveReject> {
    let mut cursor = start_offset;
    let mut sink_failed = false;
    let res = inflater.push(compressed, &mut |decompressed| {
        let len = u32::try_from(decompressed.len()).map_err(|_| InflateError::OutputOverflow)?;
        let next = cursor
            .checked_add(len)
            .filter(|&n| n <= expected_bytes)
            .ok_or(InflateError::OutputOverflow)?;
        if on_data(cursor, decompressed).is_err() {
            sink_failed = true;
            return Err(InflateError::OutputOverflow);
        }
        cursor = next;
        Ok(())
    });
    *written_out = cursor;
    match res {
        Ok(_) => Ok(()),
        Err(_) if sink_failed => Err(DirectReceiveReject::SinkFailed),
        Err(InflateError::OutputOverflow) => Err(DirectReceiveReject::Overflow),
        Err(InflateError::Refused) => Err(DirectReceiveReject::CompressionRefused),
        Err(InflateError::CorruptStream) => Err(DirectReceiveReject::InflateFailed),
    }
}

fn finish_inflated<I: DirectInflater, E>(
    inflater: &mut I,
    start_offset: u32,
    expected_bytes: u32,
    written_out: &mut u32,
    on_data: &mut impl FnMut(u32, &[u8]) -> Result<(), E>,
) -> Result<(), DirectReceiveReject> {
    let mut cursor = start_offset;
    let mut sink_failed = false;
    let res = inflater.finish(&mut |decompressed| {
        let len = u32::try_from(decompressed.len()).map_err(|_| InflateError::OutputOverflow)?;
        let next = cursor
            .checked_add(len)
            .filter(|&n| n <= expected_bytes)
            .ok_or(InflateError::OutputOverflow)?;
        if on_data(cursor, decompressed).is_err() {
            sink_failed = true;
            return Err(InflateError::OutputOverflow);
        }
        cursor = next;
        Ok(())
    });
    *written_out = cursor;
    match res {
        Ok(_) => Ok(()),
        Err(_) if sink_failed => Err(DirectReceiveReject::SinkFailed),
        Err(InflateError::OutputOverflow) => Err(DirectReceiveReject::Overflow),
        Err(InflateError::Refused) => Err(DirectReceiveReject::CompressionRefused),
        Err(InflateError::CorruptStream) => Err(DirectReceiveReject::InflateFailed),
    }
}

async fn push_inflated_async<I, E, F>(
    inflater: &mut I,
    compressed: &[u8],
    start_offset: u32,
    expected_bytes: u32,
    written_out: &mut u32,
    chunk_buf: &mut [u8],
    on_data: &mut F,
) -> Result<(), DirectReceiveReject>
where
    I: DirectInflater,
    F: core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), E>,
{
    if chunk_buf.is_empty() {
        return Err(DirectReceiveReject::CompressionRefused);
    }
    let mut cursor = start_offset;
    let mut remaining = compressed;
    loop {
        let step = match inflater.push_chunk(remaining, chunk_buf) {
            Ok(step) => step,
            Err(InflateError::OutputOverflow) => {
                *written_out = cursor;
                return Err(DirectReceiveReject::Overflow);
            }
            Err(InflateError::Refused) => {
                *written_out = cursor;
                return Err(DirectReceiveReject::CompressionRefused);
            }
            Err(InflateError::CorruptStream) => {
                *written_out = cursor;
                return Err(DirectReceiveReject::InflateFailed);
            }
        };
        if step.produced > 0 {
            let Some(produced) = chunk_buf.get(..step.produced) else {
                *written_out = cursor;
                return Err(DirectReceiveReject::InflateFailed);
            };
            let Ok(len) = u32::try_from(produced.len()) else {
                *written_out = cursor;
                return Err(DirectReceiveReject::Overflow);
            };
            let Some(next) = cursor.checked_add(len).filter(|&n| n <= expected_bytes) else {
                *written_out = cursor;
                return Err(DirectReceiveReject::Overflow);
            };
            if on_data(cursor, produced).await.is_err() {
                *written_out = cursor;
                return Err(DirectReceiveReject::SinkFailed);
            }
            cursor = next;
        }
        let Some(rest) = remaining.get(step.consumed..) else {
            *written_out = cursor;
            return Err(DirectReceiveReject::InflateFailed);
        };
        remaining = rest;
        if step.consumed == 0 && step.produced == 0 {
            break;
        }
        if remaining.is_empty() && step.produced < chunk_buf.len() {
            break;
        }
    }
    *written_out = cursor;
    Ok(())
}

async fn finish_inflated_async<I, E, F>(
    inflater: &mut I,
    start_offset: u32,
    expected_bytes: u32,
    written_out: &mut u32,
    chunk_buf: &mut [u8],
    on_data: &mut F,
) -> Result<(), DirectReceiveReject>
where
    I: DirectInflater,
    F: core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), E>,
{
    if chunk_buf.is_empty() {
        return Err(DirectReceiveReject::CompressionRefused);
    }
    let mut cursor = start_offset;
    loop {
        let produced_len = match inflater.finish_chunk(chunk_buf) {
            Ok(n) => n,
            Err(InflateError::OutputOverflow) => {
                *written_out = cursor;
                return Err(DirectReceiveReject::Overflow);
            }
            Err(InflateError::Refused) => {
                *written_out = cursor;
                return Err(DirectReceiveReject::CompressionRefused);
            }
            Err(InflateError::CorruptStream) => {
                *written_out = cursor;
                return Err(DirectReceiveReject::InflateFailed);
            }
        };
        if produced_len == 0 {
            break;
        }
        let Some(produced) = chunk_buf.get(..produced_len) else {
            *written_out = cursor;
            return Err(DirectReceiveReject::InflateFailed);
        };
        let Ok(len) = u32::try_from(produced.len()) else {
            *written_out = cursor;
            return Err(DirectReceiveReject::Overflow);
        };
        let Some(next) = cursor.checked_add(len).filter(|&n| n <= expected_bytes) else {
            *written_out = cursor;
            return Err(DirectReceiveReject::Overflow);
        };
        if on_data(cursor, produced).await.is_err() {
            *written_out = cursor;
            return Err(DirectReceiveReject::SinkFailed);
        }
        cursor = next;
    }
    *written_out = cursor;
    Ok(())
}

#[cfg(kani)]
mod kani_proofs {
    use super::{
        DirectReceiveError, DirectReceiveEvent, DirectReceivePhase, DirectReceiveReject,
        DirectReceiver, DirectReceiverConfig, NoInflater,
    };

    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_direct_receiver_uncompressed_data_step() {
        let expected: u32 = kani::any();
        let start_received: u32 = kani::any();
        let chunk_len: usize = kani::any();
        kani::assume(expected > 0);
        kani::assume(start_received <= expected);
        kani::assume(chunk_len >= 1 && chunk_len <= 4);

        let mut rx = DirectReceiver::new(DirectReceiverConfig {
            panel_width: 64,
            panel_height: 64,
            expected_frame_bytes: expected,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: true,
            initial_etag: None,
        })
        .unwrap();
        let mut inflater = NoInflater;
        let mut out = [0u8; 4];

        rx.phase = DirectReceivePhase::Receiving;
        rx.expected_bytes = expected;
        rx.received_bytes = start_received;
        let mut data_frame = [0u8; 6];
        data_frame[0] = 0x00;
        data_frame[1] = 0x71;
        let mut sink_called = false;
        let data_res = rx
            .handle_frame(
                &data_frame[..2 + chunk_len],
                &mut inflater,
                &mut out,
                |offset, slice| {
                    sink_called = true;
                    assert_eq!(offset, start_received);
                    assert_eq!(slice.len(), chunk_len);
                    Ok::<(), ()>(())
                },
            )
            .unwrap();
        assert_eq!(data_res.reply_len, 2);

        let sum_u64 = u64::from(start_received) + (chunk_len as u64);
        let expected_u64 = u64::from(expected);
        let u32_max_u64 = u64::from(u32::MAX);
        if sum_u64 <= expected_u64 {
            assert!(sink_called);
            assert_eq!(out[..2], [0x00, 0x71]);
            assert_eq!(rx.received_bytes(), sum_u64 as u32);
            kani::cover!(true);
        } else {
            assert!(!sink_called);
            assert_eq!(out[..2], [0xFF, 0x71]);
            assert_eq!(rx.received_bytes(), start_received);
            kani::cover!(sum_u64 <= u32_max_u64);
            kani::cover!(sum_u64 > u32_max_u64);
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_direct_receiver_etag_replacement_and_timeout() {
        let has_initial: bool = kani::any();
        let initial_val: u32 = kani::any();
        kani::assume(!has_initial || initial_val != 0);
        let initial_etag = if has_initial { Some(initial_val) } else { None };

        let has_new_etag: bool = kani::any();
        let new_etag_raw: u32 = kani::any();
        let refresh_ok: bool = kani::any();

        let mut rx = DirectReceiver::new(DirectReceiverConfig {
            panel_width: 64,
            panel_height: 64,
            expected_frame_bytes: 16,
            supports_compression: false,
            supports_partial: true,
            is_1bpp: true,
            initial_etag,
        })
        .unwrap();
        rx.phase = DirectReceivePhase::Receiving;
        rx.expected_bytes = 16;
        rx.received_bytes = 16;

        let mut frame = [0u8; 7];
        frame[0] = 0x00;
        frame[1] = 0x72;
        frame[2] = 0x00;
        let frame_len = if has_new_etag {
            frame[3..7].copy_from_slice(&new_etag_raw.to_be_bytes());
            7
        } else {
            3
        };

        let mut inflater = NoInflater;
        let mut out = [0u8; 4];
        let end_res = rx
            .handle_frame(&frame[..frame_len], &mut inflater, &mut out, |_, _| {
                Ok::<(), ()>(())
            })
            .unwrap();
        assert_eq!(end_res.reply_len, 2);
        assert_eq!(out[..2], [0x00, 0x72]);

        let expected_after_commit = if has_new_etag && new_etag_raw != 0 {
            Some(new_etag_raw)
        } else {
            None
        };
        let ref_res = rx.complete_refresh(refresh_ok, &mut out).unwrap();
        assert_eq!(ref_res.reply_len, 2);
        if refresh_ok {
            assert_eq!(out[..2], [0x00, 0x73]);
            assert_eq!(rx.committed_etag(), expected_after_commit);
            kani::cover!(has_initial && !has_new_etag);
            kani::cover!(has_initial && has_new_etag && new_etag_raw == 0);
            kani::cover!(has_new_etag && new_etag_raw != 0);
        } else {
            assert_eq!(out[..2], [0x00, 0x74]);
            assert_eq!(rx.committed_etag(), initial_etag);
            kani::cover!(has_initial);
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_direct_receiver_uncompressed_end_and_refresh_commit() {
        let expected: u32 = kani::any();
        let received: u32 = kani::any();
        let refresh_ok: bool = kani::any();
        kani::assume(expected > 0 && expected <= 1024);
        kani::assume(received <= expected);

        let mut rx = DirectReceiver::new(DirectReceiverConfig {
            panel_width: 64,
            panel_height: 64,
            expected_frame_bytes: expected,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: true,
            initial_etag: None,
        })
        .unwrap();
        rx.phase = DirectReceivePhase::Receiving;
        rx.expected_bytes = expected;
        rx.received_bytes = received;

        let mut inflater = NoInflater;
        let mut out = [0u8; 4];
        let end_frame = [0x00, 0x72, 0x00, 0x12, 0x34, 0x56, 0x78];
        let end_res = rx
            .handle_frame(&end_frame, &mut inflater, &mut out, |_, _| Ok::<(), ()>(()))
            .unwrap();
        if received == expected {
            assert_eq!(out[..2], [0x00, 0x72]);
            assert_eq!(rx.phase(), DirectReceivePhase::Refreshing);
            let ref_res = rx.complete_refresh(refresh_ok, &mut out).unwrap();
            if refresh_ok {
                assert_eq!(out[..2], [0x00, 0x73]);
                assert_eq!(rx.committed_etag(), Some(0x1234_5678));
                assert!(matches!(
                    ref_res.event,
                    DirectReceiveEvent::Complete {
                        committed_etag: Some(0x1234_5678)
                    }
                ));
                kani::cover!(true);
            } else {
                assert_eq!(out[..2], [0x00, 0x74]);
                assert_eq!(rx.committed_etag(), None);
                assert_eq!(rx.phase(), DirectReceivePhase::Failed);
                kani::cover!(true);
            }
        } else {
            assert_eq!(out[..2], [0xFF, 0x72]);
            assert_eq!(rx.phase(), DirectReceivePhase::Failed);
            assert_eq!(rx.committed_etag(), None);
            assert!(matches!(end_res.event, DirectReceiveEvent::Rejected { .. }));
            kani::cover!(true);
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_direct_receiver_partial_etag_and_rect() {
        let committed_etag: u32 = kani::any();
        let old_etag: u32 = kani::any();
        let new_etag: u32 = kani::any();
        let x: u16 = kani::any();
        let y: u16 = kani::any();
        let w: u16 = kani::any();
        let h: u16 = kani::any();
        kani::assume(committed_etag != 0 && old_etag != 0 && new_etag != 0);
        kani::assume(w != 0 && h != 0 && x % 8 == 0 && w % 8 == 0);
        kani::assume(u32::from(x) + u32::from(w) <= u32::from(u16::MAX));
        kani::assume(u32::from(y) + u32::from(h) <= u32::from(u16::MAX));

        let mut rx = DirectReceiver::new(DirectReceiverConfig {
            panel_width: 64,
            panel_height: 64,
            expected_frame_bytes: 1024,
            supports_compression: false,
            supports_partial: true,
            is_1bpp: true,
            initial_etag: Some(committed_etag),
        })
        .unwrap();

        let mut frame = [0u8; 19];
        frame[0] = 0x00;
        frame[1] = 0x76;
        frame[2] = 0x00;
        frame[3..7].copy_from_slice(&old_etag.to_be_bytes());
        frame[7..11].copy_from_slice(&new_etag.to_be_bytes());
        frame[11..13].copy_from_slice(&x.to_be_bytes());
        frame[13..15].copy_from_slice(&y.to_be_bytes());
        frame[15..17].copy_from_slice(&w.to_be_bytes());
        frame[17..19].copy_from_slice(&h.to_be_bytes());

        let mut inflater = NoInflater;
        let mut out = [0u8; 4];
        let mut wrote_any = false;
        let outcome = rx
            .handle_frame(&frame, &mut inflater, &mut out, |_, _| {
                wrote_any = true;
                Ok::<(), ()>(())
            })
            .unwrap();
        assert!(!wrote_any);
        assert_eq!(rx.committed_etag(), Some(committed_etag));

        if old_etag != committed_etag {
            assert_eq!(outcome.reply_len, 3);
            assert_eq!(out[..3], [0xFF, 0x76, 1]);
            assert_eq!(rx.phase(), DirectReceivePhase::Idle);
            kani::cover!(true);
        } else if u32::from(x) + u32::from(w) > 64 || u32::from(y) + u32::from(h) > 64 {
            assert_eq!(outcome.reply_len, 3);
            assert_eq!(out[..3], [0xFF, 0x76, 3]);
            assert_eq!(rx.phase(), DirectReceivePhase::Idle);
            kani::cover!(true);
        } else {
            assert_eq!(outcome.reply_len, 2);
            assert_eq!(out[..2], [0x00, 0x76]);
            assert_eq!(rx.phase(), DirectReceivePhase::Receiving);
            kani::cover!(true);
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_direct_receiver_terminal_and_capacity() {
        let terminal_complete: bool = kani::any();
        let mut rx = DirectReceiver::new(DirectReceiverConfig {
            panel_width: 16,
            panel_height: 16,
            expected_frame_bytes: 32,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: true,
            initial_etag: Some(0x1111_2222),
        })
        .unwrap();
        rx.phase = if terminal_complete {
            DirectReceivePhase::Complete
        } else {
            DirectReceivePhase::Failed
        };
        let mut inflater = NoInflater;

        // 1-byte-short buffer fails cleanly without mutating sentinel output or phase.
        let mut short = [0xA5u8; 1];
        assert_eq!(
            rx.handle_frame(
                &[0x00, 0x70],
                &mut inflater,
                &mut short,
                |_, _| Ok::<(), ()>(())
            ),
            Err(DirectReceiveError::BufferTooShort)
        );
        assert_eq!(short, [0xA5u8; 1]);

        // Terminal states reject frames without changing committed_etag until reset().
        let mut out = [0u8; 2];
        let rej = rx
            .handle_frame(&[0x00, 0x70], &mut inflater, &mut out, |_, _| {
                Ok::<(), ()>(())
            })
            .unwrap();
        assert_eq!(rej.reply_len, 2);
        assert_eq!(out, [0xFF, 0x70]);
        assert_eq!(rx.committed_etag(), Some(0x1111_2222));

        rx.reset();
        assert_eq!(rx.phase(), DirectReceivePhase::Idle);
        let ok = rx
            .handle_frame(&[0x00, 0x70], &mut inflater, &mut out, |_, _| {
                Ok::<(), ()>(())
            })
            .unwrap();
        assert_eq!(ok.reply_len, 2);
        assert_eq!(out, [0x00, 0x70]);
        assert_eq!(rx.phase(), DirectReceivePhase::Receiving);
        kani::cover!(terminal_complete);
        kani::cover!(!terminal_complete);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_direct_receiver_sink_failure() {
        let mut inflater = NoInflater;
        let mut rx = DirectReceiver::new(DirectReceiverConfig {
            panel_width: 16,
            panel_height: 16,
            expected_frame_bytes: 32,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: true,
            initial_etag: Some(0xABCD_EF01),
        })
        .unwrap();
        rx.phase = DirectReceivePhase::Receiving;
        rx.expected_bytes = 32;
        rx.received_bytes = 4;

        let mut out = [0u8; 2];
        let res = rx
            .handle_frame(
                &[0x00, 0x71, 0x11, 0x22],
                &mut inflater,
                &mut out,
                |_, _| Err::<(), ()>(()),
            )
            .unwrap();
        assert_eq!(res.reply_len, 2);
        assert_eq!(out, [0xFF, 0x71]);
        assert_eq!(
            res.event,
            DirectReceiveEvent::Rejected {
                reason: DirectReceiveReject::SinkFailed
            }
        );
        assert_eq!(rx.phase(), DirectReceivePhase::Failed);
        assert_eq!(rx.committed_etag(), Some(0xABCD_EF01));
        kani::cover!(true);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_direct_receiver_partial_capacity_empty() {
        let mut inflater = NoInflater;
        let out_len: usize = kani::any();
        kani::assume((1..=2).contains(&out_len));

        let mut rx = DirectReceiver::new(DirectReceiverConfig {
            panel_width: 16,
            panel_height: 16,
            expected_frame_bytes: 32,
            supports_compression: false,
            supports_partial: true,
            is_1bpp: true,
            initial_etag: Some(1),
        })
        .unwrap();

        let frame: [u8; 19] = [
            0x00, 0x76, 0x00, 0x00, 0x00, 0x00, 0x01, // old_etag=1
            0x00, 0x00, 0x00, 0x02, // new_etag=2
            0x00, 0x00, 0x00, 0x00, // x=0, y=0
            0x00, 0x08, 0x00, 0x02, // w=8, h=2
        ];
        let mut out = [0xA5u8; 2];
        let mut sink_called = false;
        let res = rx.handle_frame(&frame, &mut inflater, &mut out[..out_len], |_, _| {
            sink_called = true;
            Ok::<(), ()>(())
        });

        if out_len < 2 {
            assert_eq!(res, Err(DirectReceiveError::BufferTooShort));
            assert!(out[0] == 0xA5 && out[1] == 0xA5);
            assert!(!sink_called);
            assert_eq!(rx.phase(), DirectReceivePhase::Idle);
            kani::cover!(true);
        } else {
            let ok = res.unwrap();
            assert_eq!(ok.reply_len, 2);
            assert!(out[0] == 0x00 && out[1] == 0x76);
            assert!(!sink_called);
            assert_eq!(rx.received_bytes(), 0);
            assert_eq!(rx.phase(), DirectReceivePhase::Receiving);
            kani::cover!(true);
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_direct_receiver_partial_capacity_inline() {
        let mut inflater = NoInflater;
        let out_len: usize = kani::any();
        kani::assume((2..=3).contains(&out_len));

        let mut rx = DirectReceiver::new(DirectReceiverConfig {
            panel_width: 16,
            panel_height: 16,
            expected_frame_bytes: 32,
            supports_compression: false,
            supports_partial: true,
            is_1bpp: true,
            initial_etag: Some(1),
        })
        .unwrap();

        let frame: [u8; 20] = [
            0x00, 0x76, 0x00, 0x00, 0x00, 0x00, 0x01, // old_etag=1
            0x00, 0x00, 0x00, 0x02, // new_etag=2
            0x00, 0x00, 0x00, 0x00, // x=0, y=0
            0x00, 0x08, 0x00, 0x02, // w=8, h=2
            0xAA, // inline stream byte
        ];
        let mut out = [0xA5u8; 3];
        let mut sink_called = false;
        let res = rx.handle_frame(&frame, &mut inflater, &mut out[..out_len], |_, _| {
            sink_called = true;
            Ok::<(), ()>(())
        });

        if out_len < 3 {
            assert_eq!(res, Err(DirectReceiveError::BufferTooShort));
            assert!(out[0] == 0xA5 && out[1] == 0xA5 && out[2] == 0xA5);
            assert!(!sink_called);
            assert_eq!(rx.phase(), DirectReceivePhase::Idle);
            kani::cover!(true);
        } else {
            let ok = res.unwrap();
            assert_eq!(ok.reply_len, 2);
            assert!(out[0] == 0x00 && out[1] == 0x76 && out[2] == 0xA5);
            assert!(sink_called);
            assert_eq!(rx.received_bytes(), 1);
            assert_eq!(rx.phase(), DirectReceivePhase::Receiving);
            kani::cover!(true);
        }
    }
}
