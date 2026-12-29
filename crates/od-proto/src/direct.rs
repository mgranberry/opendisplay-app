//! Direct (`0x0070`–`0x0072`) and 1-bpp partial (`0x0076`) fallback transfers.

use crate::drive_modes::PartialRect;
use crate::generated::wire_constants as wire;
use crate::response::{DecodeError, Response, ResponseDecoder, SessionPhase};
use crate::wire::WireWriter;

const OPCODE_LEN: usize = size_of::<u16>();
const COMPRESSED_START_PREFIX_LEN: usize = size_of::<u32>();
const PARTIAL_START_PREFIX_LEN: usize =
    size_of::<u8>() + 2 * size_of::<u32>() + 4 * size_of::<u16>();
const DRIVE_START_BASE_LEN: usize = 5;
const DRIVE_START_ETAG_LEN: usize = size_of::<u32>();
const DRIVE_START_RECT_LEN: usize = 4 * size_of::<u16>();
const DRIVE_START_COMPRESSED_LEN: usize = size_of::<u32>();
const MAX_START_ENCRYPTED: usize = 154;
const LEGACY_COMPRESSION_REFUSAL: [u8; 2] = [0xff, 0xff];
// Pinned protocol header CMD_DIRECT_WRITE_DATA payload ceilings.
// Plaintext direct data fits any framed LAN/TCP payload (`OD_LAN_MAX_PAYLOAD - 2 = 4092`);
// BLE routes clamp further to their negotiated GATT `max_payload`.
const MAX_DIRECT_DATA_UNENCRYPTED: usize = (wire::OD_LAN_MAX_PAYLOAD as usize) - OPCODE_LEN;
const MAX_DIRECT_DATA_ENCRYPTED: usize = 154;
pub const PARTIAL_PIXEL_ALIGNMENT: u16 = 8;
/// `CMD_PARTIAL_WRITE_START` (`0x0076`) flag bit 0: payload stream is zlib-compressed
/// (`OD_PARTIAL_FLAG_COMPRESSED` / `OD_PARTIAL_ALLOWED_FLAGS` in `od_xfer_partial.c`).
pub const PARTIAL_FLAG_COMPRESSED: u8 = 0x01;
pub(crate) const PARTIAL_ALLOWED_FLAGS: u8 = PARTIAL_FLAG_COMPRESSED;

pub(crate) const fn partial_flags_valid(flags: u8) -> bool {
    (flags & !PARTIAL_ALLOWED_FLAGS) == 0
}

/// Device capabilities used to route an image transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransferCapabilities {
    pub supports_pipe: bool,
    pub supports_compression: bool,
    pub supports_partial: bool,
    pub is_1bpp: bool,
}

/// Selected transfer path for an image update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferRoute {
    Pipe,
    DirectCompressed,
    DirectUncompressed,
    Partial1bpp,
}

/// Security envelope used by the transport for direct DATA frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectSecurity {
    Plaintext,
    Encrypted,
}

impl DirectSecurity {
    pub const fn max_start_payload(self) -> usize {
        match self {
            Self::Plaintext => wire::CONFIG_CHUNK_SIZE as usize,
            Self::Encrypted => MAX_START_ENCRYPTED,
        }
    }

    pub const fn max_data_payload(self) -> usize {
        match self {
            Self::Plaintext => MAX_DIRECT_DATA_UNENCRYPTED,
            Self::Encrypted => MAX_DIRECT_DATA_ENCRYPTED,
        }
    }
}

/// Selects the transfer route from device capabilities and update kind.
pub const fn select_transfer_route(
    caps: &TransferCapabilities,
    want_partial: bool,
) -> TransferRoute {
    if caps.supports_pipe {
        TransferRoute::Pipe
    } else if want_partial && caps.supports_partial && caps.is_1bpp {
        TransferRoute::Partial1bpp
    } else if caps.supports_compression {
        TransferRoute::DirectCompressed
    } else {
        TransferRoute::DirectUncompressed
    }
}

/// Refresh mode encoded in `CMD_DIRECT_WRITE_END` (`0x0072`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DirectRefreshMode {
    Full = 0,
    Fast = 1,
    Partial = 2,
}

/// Parameters for `CMD_PARTIAL_WRITE_START` (`0x0076`, all fields big-endian).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PartialStartConfig {
    pub flags: u8,
    pub old_etag: u32,
    pub new_etag: u32,
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub is_1bpp: bool,
}

/// `CMD_DRIVE_WRITE_START` (`0x0085`) flag bit 2 (`INLINE_LUT`): per-update
/// host-built inline waveform table prefix (`reserved` LE byte length).
pub const DRIVE_WRITE_FLAG_INLINE_LUT: u8 = 0x04;

/// Single authoritative 4-quadrant preflight for `CMD_DRIVE_WRITE_START` (`0x0085`)
/// `INLINE_LUT` (`0x04`) and `reserved` (`inline_len`) wire fields, matching upstream
/// `Firmware_Unified/shared/core/od_cmd_drive.c`:
/// - `INLINE_LUT && reserved == 0` -> `Some(OD_ERR_DRIVE_BAD_ARGS)`
/// - `INLINE_LUT && reserved != 0` -> `Some(OD_ERR_DRIVE_UNSUPPORTED)`
/// - `!INLINE_LUT && reserved != 0` -> `Some(OD_ERR_DRIVE_BAD_ARGS)`
/// - `!INLINE_LUT && reserved == 0` -> `None`
pub const fn preflight_inline_lut_flags(flags: u8, reserved: u16) -> Option<u32> {
    if (flags & DRIVE_WRITE_FLAG_INLINE_LUT) != 0 {
        if reserved == 0 {
            Some(wire::OD_ERR_DRIVE_BAD_ARGS)
        } else {
            Some(wire::OD_ERR_DRIVE_UNSUPPORTED)
        }
    } else if reserved != 0 {
        Some(wire::OD_ERR_DRIVE_BAD_ARGS)
    } else {
        None
    }
}

/// Parameters for `CMD_DRIVE_WRITE_START` (`0x0085`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DriveStartConfig {
    pub mode: u8,
    pub refresh: DirectRefreshMode,
    pub flags: u8,
    pub reserved: u16,
    pub old_etag: Option<u32>,
    pub rect: Option<PartialRect>,
    pub uncompressed_size: Option<u32>,
}

impl DriveStartConfig {
    /// Returns the fixed + optional header byte length (excluding the 2-byte opcode and `initial_data`).
    pub fn header_len(&self) -> usize {
        DRIVE_START_BASE_LEN
            + if self.old_etag.is_some() {
                DRIVE_START_ETAG_LEN
            } else {
                0
            }
            + if self.rect.is_some() {
                DRIVE_START_RECT_LEN
            } else {
                0
            }
            + if self.uncompressed_size.is_some() {
                DRIVE_START_COMPRESSED_LEN
            } else {
                0
            }
    }

    /// Validates flag-bit consistency and non-zero uncompressed size.
    pub fn is_valid(&self) -> bool {
        if (self.flags & (wire::DRIVE_WRITE_FLAG_RESERVED as u8)) != 0 {
            return false;
        }
        if self.uncompressed_size == Some(0) {
            return false;
        }
        let has_etag = (self.flags & (wire::DRIVE_WRITE_FLAG_ETAG as u8)) != 0;
        let has_rect = (self.flags & (wire::DRIVE_WRITE_FLAG_RECT as u8)) != 0;
        let has_comp = (self.flags & (wire::DRIVE_WRITE_FLAG_COMPRESSED as u8)) != 0;
        self.old_etag.is_some() == has_etag
            && self.rect.is_some() == has_rect
            && self.uncompressed_size.is_some() == has_comp
    }

    /// Single authoritative preflight for `CMD_DRIVE_WRITE_START` (`0x0085`) wire flags
    /// and `reserved` (`inline_len`) shared by `DirectReceiver`, `PipeReceiver`, and
    /// `od-device::drive_admission`.
    pub const fn preflight_wire_flags(&self, expect_pipelined: bool) -> Result<(), u8> {
        if (self.flags & (wire::DRIVE_WRITE_FLAG_RESERVED as u8)) != 0 {
            return Err(wire::OD_ERR_DRIVE_BAD_ARGS as u8);
        }
        if matches!(self.uncompressed_size, Some(0)) {
            return Err(wire::OD_ERR_DRIVE_BAD_ARGS as u8);
        }
        let has_etag = (self.flags & (wire::DRIVE_WRITE_FLAG_ETAG as u8)) != 0;
        let has_rect = (self.flags & (wire::DRIVE_WRITE_FLAG_RECT as u8)) != 0;
        let has_comp = (self.flags & (wire::DRIVE_WRITE_FLAG_COMPRESSED as u8)) != 0;
        if self.old_etag.is_some() != has_etag
            || self.rect.is_some() != has_rect
            || self.uncompressed_size.is_some() != has_comp
        {
            return Err(wire::OD_ERR_DRIVE_BAD_ARGS as u8);
        }
        if let Some(err) = preflight_inline_lut_flags(self.flags, self.reserved) {
            return Err(err as u8);
        }
        let is_pipelined = (self.flags & (wire::DRIVE_WRITE_FLAG_PIPELINED as u8)) != 0;
        if expect_pipelined && !is_pipelined {
            return Err(wire::OD_ERR_DRIVE_BAD_ARGS as u8);
        }
        if !expect_pipelined && is_pipelined {
            return Err(wire::OD_ERR_DRIVE_UNSUPPORTED as u8);
        }
        Ok(())
    }
}

/// Decoded `CMD_DRIVE_WRITE_START` (`0x0085`) acceptance payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DriveStartAck {
    pub mode: u8,
    pub passes: u8,
    pub temp_c: i8,
}

/// Scoped `0x0076` partial-write NACK codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartialNack {
    EtagMismatch,
    RectOob,
    RectAlign,
    Flags,
    Stream,
    Unsupported,
    Other(u8),
}

impl PartialNack {
    pub const fn from_wire(code: u8) -> Self {
        match code as u32 {
            wire::OD_ERR_PARTIAL_ETAG_MISMATCH => Self::EtagMismatch,
            wire::OD_ERR_PARTIAL_RECT_OOB => Self::RectOob,
            wire::OD_ERR_PARTIAL_RECT_ALIGN => Self::RectAlign,
            wire::OD_ERR_PARTIAL_FLAGS => Self::Flags,
            wire::OD_ERR_PARTIAL_STREAM => Self::Stream,
            wire::OD_ERR_PARTIAL_UNSUPPORTED => Self::Unsupported,
            other => Self::Other(other as u8),
        }
    }

    pub const fn to_wire(self) -> u8 {
        match self {
            Self::EtagMismatch => wire::OD_ERR_PARTIAL_ETAG_MISMATCH as u8,
            Self::RectOob => wire::OD_ERR_PARTIAL_RECT_OOB as u8,
            Self::RectAlign => wire::OD_ERR_PARTIAL_RECT_ALIGN as u8,
            Self::Flags => wire::OD_ERR_PARTIAL_FLAGS as u8,
            Self::Stream => wire::OD_ERR_PARTIAL_STREAM as u8,
            Self::Unsupported => wire::OD_ERR_PARTIAL_UNSUPPORTED as u8,
            Self::Other(code) => code,
        }
    }
}

/// Events produced by `DirectTransfer::handle_frame`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectEvent {
    Started,
    DriveStartAccepted(DriveStartAck),
    CompressionRefused,
    DataAcked,
    EndAcked,
    Complete { new_etag: Option<u32> },
}

/// Errors returned by `DirectTransfer`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectError {
    InvalidPartial,
    InvalidDriveArgs,
    InvalidSize,
    StartTooLarge,
    DataTooLarge,
    BufferTooShort,
    WrongPhase,
    Decode(DecodeError),
    StartRejected,
    PartialRejected(PartialNack),
    DriveRejected { err: u8, mode: u8 },
    DataFailed,
    EndIncomplete,
    RefreshTimeout,
    AuthRequired,
    IntegrityFailure,
    UnexpectedResponse,
}

#[derive(Clone, Copy)]
pub(crate) enum StartFormat {
    Bare,
    Compressed,
    Partial,
    Drive(usize),
}

pub(crate) struct StartLengths {
    pub payload: usize,
    pub frame: usize,
}

impl StartFormat {
    pub(crate) fn lengths(self, stream_len: usize) -> Result<StartLengths, DirectError> {
        let payload = match self {
            Self::Bare => 0,
            Self::Compressed => COMPRESSED_START_PREFIX_LEN
                .checked_add(stream_len)
                .ok_or(DirectError::StartTooLarge)?,
            Self::Partial => PARTIAL_START_PREFIX_LEN
                .checked_add(stream_len)
                .ok_or(DirectError::StartTooLarge)?,
            Self::Drive(header_len) => header_len
                .checked_add(stream_len)
                .ok_or(DirectError::StartTooLarge)?,
        };
        let frame = OPCODE_LEN
            .checked_add(payload)
            .ok_or(DirectError::StartTooLarge)?;
        Ok(StartLengths { payload, frame })
    }
}

#[cfg(test)]
mod start_length_tests {
    use super::{DirectError, StartFormat};

    #[test]
    fn overflowing_start_lengths_are_rejected() {
        for format in [StartFormat::Compressed, StartFormat::Partial] {
            assert!(matches!(
                format.lengths(usize::MAX),
                Err(DirectError::StartTooLarge)
            ));
        }
        const COMPRESSED_WIRE_PREFIX_BYTES: usize = 4;
        const PARTIAL_WIRE_PREFIX_BYTES: usize = 17;
        assert!(matches!(
            StartFormat::Compressed.lengths(usize::MAX - COMPRESSED_WIRE_PREFIX_BYTES),
            Err(DirectError::StartTooLarge)
        ));
        assert!(matches!(
            StartFormat::Partial.lengths(usize::MAX - PARTIAL_WIRE_PREFIX_BYTES),
            Err(DirectError::StartTooLarge)
        ));
    }
}

impl From<DecodeError> for DirectError {
    fn from(err: DecodeError) -> Self {
        Self::Decode(err)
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartKind {
    Direct,
    Partial,
    Drive,
}

/// Stateful driver for `0x0070`–`0x0072` direct write, `0x0076` 1-bpp partial write,
/// and `0x0085` drive-mode write.
#[derive(Debug)]
pub struct DirectTransfer {
    phase: Phase,
    start_kind: StartKind,
    compressed_start: bool,
    pending_etag: Option<u32>,
    committed_etag: Option<u32>,
}

impl DirectTransfer {
    pub const fn new() -> Self {
        Self {
            phase: Phase::Idle,
            start_kind: StartKind::Direct,
            compressed_start: false,
            pending_etag: None,
            committed_etag: None,
        }
    }

    pub const fn committed_etag(&self) -> Option<u32> {
        self.committed_etag
    }

    /// Encodes `CMD_DIRECT_WRITE_START` (`0x0070`).
    ///
    /// When `uncompressed_size` is `Some(size)`, encodes `[0x00][0x70][size:4 LE][initial_zlib...]`.
    /// When `None`, encodes bare `[0x00][0x70]` (all uncompressed bytes follow via `0x0071`).
    pub fn start_direct(
        &mut self,
        uncompressed_size: Option<u32>,
        initial_zlib: &[u8],
        out: &mut [u8],
    ) -> Result<usize, DirectError> {
        if uncompressed_size == Some(0) {
            return Err(DirectError::InvalidSize);
        }
        let format = if uncompressed_size.is_some() {
            StartFormat::Compressed
        } else {
            StartFormat::Bare
        };
        let lengths = format.lengths(initial_zlib.len())?;
        if lengths.payload > wire::CONFIG_CHUNK_SIZE as usize {
            return Err(DirectError::StartTooLarge);
        }
        let needed = lengths.frame;
        let slot = out.get_mut(..needed).ok_or(DirectError::BufferTooShort)?;
        let mut w = WireWriter::new(slot);
        w.u16_be(wire::CMD_DIRECT_WRITE_START as u16)
            .map_err(|_| DirectError::BufferTooShort)?;
        if let Some(size) = uncompressed_size {
            w.u32_le(size).map_err(|_| DirectError::BufferTooShort)?;
            w.write(initial_zlib)
                .map_err(|_| DirectError::BufferTooShort)?;
        }
        self.phase = Phase::WaitStart;
        self.start_kind = StartKind::Direct;
        self.compressed_start = uncompressed_size.is_some();
        self.pending_etag = None;
        Ok(needed)
    }

    /// Encodes `CMD_DRIVE_WRITE_START` (`0x0085`).
    pub fn start_drive(
        &mut self,
        cfg: DriveStartConfig,
        initial_data: &[u8],
        out: &mut [u8],
    ) -> Result<usize, DirectError> {
        if !cfg.is_valid() {
            return Err(DirectError::InvalidDriveArgs);
        }
        let lengths = StartFormat::Drive(cfg.header_len()).lengths(initial_data.len())?;
        if lengths.payload > wire::CONFIG_CHUNK_SIZE as usize {
            return Err(DirectError::StartTooLarge);
        }
        let needed = lengths.frame;
        let slot = out.get_mut(..needed).ok_or(DirectError::BufferTooShort)?;
        let mut w = WireWriter::new(slot);
        w.u16_be(wire::CMD_DRIVE_WRITE_START as u16)
            .map_err(|_| DirectError::BufferTooShort)?;
        w.u8(cfg.mode).map_err(|_| DirectError::BufferTooShort)?;
        w.u8(cfg.refresh as u8)
            .map_err(|_| DirectError::BufferTooShort)?;
        w.u8(cfg.flags).map_err(|_| DirectError::BufferTooShort)?;
        w.u16_le(cfg.reserved)
            .map_err(|_| DirectError::BufferTooShort)?;
        if let Some(old_etag) = cfg.old_etag {
            w.u32_be(old_etag)
                .map_err(|_| DirectError::BufferTooShort)?;
        }
        if let Some(rect) = cfg.rect {
            w.u16_le(rect.x).map_err(|_| DirectError::BufferTooShort)?;
            w.u16_le(rect.y).map_err(|_| DirectError::BufferTooShort)?;
            w.u16_le(rect.w).map_err(|_| DirectError::BufferTooShort)?;
            w.u16_le(rect.h).map_err(|_| DirectError::BufferTooShort)?;
        }
        if let Some(size) = cfg.uncompressed_size {
            w.u32_le(size).map_err(|_| DirectError::BufferTooShort)?;
        }
        w.write(initial_data)
            .map_err(|_| DirectError::BufferTooShort)?;

        self.phase = Phase::WaitStart;
        self.start_kind = StartKind::Drive;
        self.compressed_start = cfg.uncompressed_size.is_some();
        self.pending_etag = None;
        Ok(needed)
    }

    /// Encodes `CMD_PARTIAL_WRITE_START` (`0x0076`) with big-endian geometry and ETags.
    pub fn start_partial(
        &mut self,
        partial: PartialStartConfig,
        initial_stream: &[u8],
        out: &mut [u8],
    ) -> Result<usize, DirectError> {
        if !partial.is_1bpp
            || !partial_flags_valid(partial.flags)
            || partial.old_etag == 0
            || partial.new_etag == 0
            || partial.w == 0
            || partial.h == 0
            || !partial.x.is_multiple_of(PARTIAL_PIXEL_ALIGNMENT)
            || !partial.w.is_multiple_of(PARTIAL_PIXEL_ALIGNMENT)
            || u32::from(partial.x) + u32::from(partial.w) > u32::from(u16::MAX)
            || u32::from(partial.y) + u32::from(partial.h) > u32::from(u16::MAX)
        {
            return Err(DirectError::InvalidPartial);
        }
        let lengths = StartFormat::Partial.lengths(initial_stream.len())?;
        if lengths.payload > wire::CONFIG_CHUNK_SIZE as usize {
            return Err(DirectError::StartTooLarge);
        }
        let needed = lengths.frame;
        let slot = out.get_mut(..needed).ok_or(DirectError::BufferTooShort)?;
        let mut w = WireWriter::new(slot);
        w.u16_be(wire::CMD_PARTIAL_WRITE_START as u16)
            .map_err(|_| DirectError::BufferTooShort)?;
        w.u8(partial.flags)
            .map_err(|_| DirectError::BufferTooShort)?;
        w.u32_be(partial.old_etag)
            .map_err(|_| DirectError::BufferTooShort)?;
        w.u32_be(partial.new_etag)
            .map_err(|_| DirectError::BufferTooShort)?;
        w.u16_be(partial.x)
            .map_err(|_| DirectError::BufferTooShort)?;
        w.u16_be(partial.y)
            .map_err(|_| DirectError::BufferTooShort)?;
        w.u16_be(partial.w)
            .map_err(|_| DirectError::BufferTooShort)?;
        w.u16_be(partial.h)
            .map_err(|_| DirectError::BufferTooShort)?;
        w.write(initial_stream)
            .map_err(|_| DirectError::BufferTooShort)?;

        self.phase = Phase::WaitStart;
        self.start_kind = StartKind::Partial;
        self.compressed_start = false;
        self.pending_etag = Some(partial.new_etag);
        Ok(needed)
    }

    /// Encodes `CMD_DIRECT_WRITE_DATA` (`0x0071`).
    pub fn encode_data(&self, chunk: &[u8], out: &mut [u8]) -> Result<usize, DirectError> {
        self.encode_data_with_security(chunk, DirectSecurity::Plaintext, out)
    }

    /// Encodes DATA while enforcing the pinned plaintext or encrypted payload limit.
    pub fn encode_data_with_security(
        &self,
        chunk: &[u8],
        security: DirectSecurity,
        out: &mut [u8],
    ) -> Result<usize, DirectError> {
        if self.phase != Phase::Sending {
            return Err(DirectError::WrongPhase);
        }
        if chunk.is_empty() || chunk.len() > security.max_data_payload() {
            return Err(DirectError::DataTooLarge);
        }
        let needed = chunk
            .len()
            .checked_add(2)
            .ok_or(DirectError::BufferTooShort)?;
        let slot = out.get_mut(..needed).ok_or(DirectError::BufferTooShort)?;
        let mut w = WireWriter::new(slot);
        w.u16_be(wire::CMD_DIRECT_WRITE_DATA as u16)
            .map_err(|_| DirectError::BufferTooShort)?;
        w.write(chunk).map_err(|_| DirectError::BufferTooShort)?;
        Ok(needed)
    }

    /// Encodes `CMD_DIRECT_WRITE_END` (`0x0072`) with refresh mode and optional BE ETag.
    pub fn encode_end(
        &mut self,
        refresh: DirectRefreshMode,
        new_etag: Option<u32>,
        out: &mut [u8],
    ) -> Result<usize, DirectError> {
        if self.phase != Phase::Sending {
            return Err(DirectError::WrongPhase);
        }
        let needed = if new_etag.is_some() { 7 } else { 3 };
        let slot = out.get_mut(..needed).ok_or(DirectError::BufferTooShort)?;
        let mut w = WireWriter::new(slot);
        w.u16_be(wire::CMD_DIRECT_WRITE_END as u16)
            .map_err(|_| DirectError::BufferTooShort)?;
        w.u8(refresh as u8)
            .map_err(|_| DirectError::BufferTooShort)?;
        if let Some(etag) = new_etag {
            w.u32_be(etag).map_err(|_| DirectError::BufferTooShort)?;
        }
        if new_etag.is_some() {
            self.pending_etag = new_etag;
        }
        self.phase = Phase::WaitEnd;
        Ok(needed)
    }

    /// Encodes the protocol's bare two-byte END, which means full refresh.
    pub fn encode_bare_end(&mut self, out: &mut [u8]) -> Result<usize, DirectError> {
        if self.phase != Phase::Sending {
            return Err(DirectError::WrongPhase);
        }
        let slot = out.get_mut(..2).ok_or(DirectError::BufferTooShort)?;
        let mut w = WireWriter::new(slot);
        w.u16_be(wire::CMD_DIRECT_WRITE_END as u16)
            .map_err(|_| DirectError::BufferTooShort)?;
        self.phase = Phase::WaitEnd;
        Ok(2)
    }

    /// Processes an incoming plaintext response frame.
    pub fn handle_frame(&mut self, frame: &[u8]) -> Result<DirectEvent, DirectError> {
        match self.phase {
            Phase::WaitStart => self.handle_start_reply(frame),
            Phase::Sending => self.handle_data_reply(frame),
            Phase::WaitEnd => self.handle_end_reply(frame),
            Phase::WaitRefresh => self.handle_refresh_reply(frame),
            Phase::Idle | Phase::Complete | Phase::Failed => Err(DirectError::WrongPhase),
        }
    }

    fn handle_start_reply(&mut self, frame: &[u8]) -> Result<DirectEvent, DirectError> {
        if self.start_kind == StartKind::Direct
            && self.compressed_start
            && frame == LEGACY_COMPRESSION_REFUSAL
        {
            self.phase = Phase::Failed;
            return Ok(DirectEvent::CompressionRefused);
        }
        let expected = match self.start_kind {
            StartKind::Direct => wire::CMD_DIRECT_WRITE_START as u16,
            StartKind::Partial => wire::CMD_PARTIAL_WRITE_START as u16,
            StartKind::Drive => wire::CMD_DRIVE_WRITE_START as u16,
        };
        let resp =
            ResponseDecoder::decode(wire::CommandOpcode(expected), SessionPhase::Reply, frame)?;
        match resp {
            Response::Ack { data, .. } => {
                if self.start_kind == StartKind::Drive {
                    if data.len() < 3 {
                        self.phase = Phase::Failed;
                        return Err(DirectError::UnexpectedResponse);
                    }
                    self.phase = Phase::Sending;
                    return Ok(DirectEvent::DriveStartAccepted(DriveStartAck {
                        mode: data[0],
                        passes: data[1],
                        temp_c: data[2] as i8,
                    }));
                }
                self.phase = Phase::Sending;
                Ok(DirectEvent::Started)
            }
            Response::IntegrityFailure { .. }
                if self.start_kind == StartKind::Direct && self.compressed_start =>
            {
                self.phase = Phase::Failed;
                Ok(DirectEvent::CompressionRefused)
            }
            Response::Nack { data, .. } => {
                self.phase = Phase::Failed;
                match self.start_kind {
                    StartKind::Partial => {
                        let code = data.first().copied().unwrap_or(0);
                        Err(DirectError::PartialRejected(PartialNack::from_wire(code)))
                    }
                    StartKind::Drive => {
                        let err = data.first().copied().unwrap_or(0);
                        let mode = data.get(1).copied().unwrap_or(0);
                        Err(DirectError::DriveRejected { err, mode })
                    }
                    StartKind::Direct if self.compressed_start => {
                        let reason = data.first().copied().unwrap_or(0);
                        if matches!(
                            u32::from(reason),
                            wire::OD_GATE_CLAIM_MODE
                                | wire::OD_ERR_NEEDS_MIGRATION
                                | wire::OD_ERR_PANEL_BUSY
                        ) {
                            Err(DirectError::StartRejected)
                        } else {
                            Ok(DirectEvent::CompressionRefused)
                        }
                    }
                    StartKind::Direct => Err(DirectError::StartRejected),
                }
            }
            Response::AuthRequired { .. } => {
                self.phase = Phase::Failed;
                Err(DirectError::AuthRequired)
            }
            Response::IntegrityFailure { .. } => {
                self.phase = Phase::Failed;
                Err(DirectError::IntegrityFailure)
            }
            _ => {
                self.phase = Phase::Failed;
                Err(DirectError::UnexpectedResponse)
            }
        }
    }

    fn handle_data_reply(&mut self, frame: &[u8]) -> Result<DirectEvent, DirectError> {
        let resp = ResponseDecoder::decode(
            wire::CommandOpcode(wire::CMD_DIRECT_WRITE_DATA as u16),
            SessionPhase::Reply,
            frame,
        )?;
        match resp {
            Response::Ack { .. } => Ok(DirectEvent::DataAcked),
            Response::Nack { .. } => {
                self.phase = Phase::Failed;
                Err(DirectError::DataFailed)
            }
            Response::AuthRequired { .. } => {
                self.phase = Phase::Failed;
                Err(DirectError::AuthRequired)
            }
            Response::IntegrityFailure { .. } => {
                self.phase = Phase::Failed;
                Err(DirectError::IntegrityFailure)
            }
            _ => Err(DirectError::UnexpectedResponse),
        }
    }

    fn handle_end_reply(&mut self, frame: &[u8]) -> Result<DirectEvent, DirectError> {
        let resp = ResponseDecoder::decode(
            wire::CommandOpcode(wire::CMD_DIRECT_WRITE_END as u16),
            SessionPhase::Reply,
            frame,
        )?;
        match resp {
            Response::Ack { .. } => {
                self.phase = Phase::WaitRefresh;
                Ok(DirectEvent::EndAcked)
            }
            Response::Nack { .. } => {
                self.phase = Phase::Failed;
                Err(DirectError::EndIncomplete)
            }
            Response::AuthRequired { .. } => {
                self.phase = Phase::Failed;
                Err(DirectError::AuthRequired)
            }
            Response::IntegrityFailure { .. } => {
                self.phase = Phase::Failed;
                Err(DirectError::IntegrityFailure)
            }
            _ => {
                self.phase = Phase::Failed;
                Err(DirectError::UnexpectedResponse)
            }
        }
    }

    fn handle_refresh_reply(&mut self, frame: &[u8]) -> Result<DirectEvent, DirectError> {
        let resp = ResponseDecoder::decode(
            wire::CommandOpcode(wire::CMD_DIRECT_WRITE_END as u16),
            SessionPhase::Refresh,
            frame,
        )?;
        match resp {
            Response::RefreshSuccess => {
                if let Some(etag) = self.pending_etag {
                    self.committed_etag = Some(etag);
                }
                self.phase = Phase::Complete;
                Ok(DirectEvent::Complete {
                    new_etag: self.committed_etag,
                })
            }
            Response::RefreshTimeout => {
                self.phase = Phase::Failed;
                Err(DirectError::RefreshTimeout)
            }
            _ => {
                self.phase = Phase::Failed;
                Err(DirectError::UnexpectedResponse)
            }
        }
    }
}

impl Default for DirectTransfer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Prove the 4-quadrant `(INLINE_LUT, reserved)` + `PIPELINED` + `RESERVED_0xE0`
    /// preflight table on [`DriveStartConfig::preflight_wire_flags`].
    #[kani::proof]
    fn proof_drive_start_preflight_wire_flags_four_quadrant() {
        let flags: u8 = kani::any();
        let reserved: u16 = kani::any();
        let expect_pipelined: bool = kani::any();
        let has_comp = (flags & 0x01) != 0;
        let pipelined = (flags & 0x02) != 0;
        let inline_lut = (flags & 0x04) != 0;
        let has_etag = (flags & 0x08) != 0;
        let has_rect = (flags & 0x10) != 0;

        let cfg = DriveStartConfig {
            mode: 1,
            refresh: DirectRefreshMode::Full,
            flags,
            reserved,
            old_etag: has_etag.then_some(1),
            rect: has_rect.then_some(PartialRect {
                x: 0,
                y: 0,
                w: 8,
                h: 4,
            }),
            uncompressed_size: has_comp.then_some(16),
        };

        let res = cfg.preflight_wire_flags(expect_pipelined);
        let reserved_bits = (flags & 0xE0) != 0;

        let expected: Result<(), u8> = if reserved_bits {
            Err(0x01) // OD_ERR_DRIVE_BAD_ARGS
        } else if inline_lut && reserved == 0 {
            Err(0x01) // OD_ERR_DRIVE_BAD_ARGS
        } else if inline_lut && reserved != 0 {
            Err(0x05) // OD_ERR_DRIVE_UNSUPPORTED
        } else if !inline_lut && reserved != 0 {
            Err(0x01) // OD_ERR_DRIVE_BAD_ARGS
        } else if expect_pipelined && !pipelined {
            Err(0x01) // OD_ERR_DRIVE_BAD_ARGS
        } else if !expect_pipelined && pipelined {
            Err(0x05) // OD_ERR_DRIVE_UNSUPPORTED
        } else {
            Ok(())
        };

        assert!(res == expected);
        kani::cover!(res.is_ok());
        kani::cover!(res == Err(0x01));
        kani::cover!(res == Err(0x05));
        kani::cover!(inline_lut && reserved == 0 && res == Err(0x01));
        kani::cover!(inline_lut && reserved != 0 && res == Err(0x05));
        kani::cover!(!inline_lut && reserved != 0 && res == Err(0x01));
    }
}
