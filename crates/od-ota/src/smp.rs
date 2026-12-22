//! Bounded, allocation-free MCUmgr SMP v1/v2 wire header & CBOR codec (`OD-138`).
//!
//! Implements the subset of Apache Mynewt / Zephyr Simple Management Protocol
//! (SMP) required by upstream `py-opendisplay` and standard MCUmgr BLE clients:
//! - Standard BLE GATT service `8D53DC1D-1DB7-4CD3-868B-8A527460AA84` and
//!   characteristic `DA2E7828-FBCE-4E01-AE9E-261174997C48`.
//! - 8-byte big-endian SMP header (`ver` 0 = SMP v1, `ver` 1 = SMP v2).
//! - Image Management group (`MGMT_GROUP_ID_IMAGE = 1`):
//!   - `IMG_MGMT_ID_STATE (0)`: `READ` (list slots) and `WRITE` (test/confirm).
//!   - `IMG_MGMT_ID_UPLOAD (1)`: `WRITE` (chunked upload + offset recovery).
//!   - `IMG_MGMT_ID_ERASE (5)`: `WRITE` (erase/abort staged secondary slot).
//! - OS Management group (`MGMT_GROUP_ID_OS = 0`):
//!   - `OS_MGMT_ID_RESET (5)`: `WRITE` (reboot device).
//!
//! All CBOR parsing and encoding uses explicit bounded `while` loops with zero
//! recursion and zero heap allocation.

use crate::sha256::SHA256_LEN;

/// Standard MCUmgr SMP BLE GATT Service UUID (128-bit).
pub const SMP_BLE_SERVICE_UUID_STR: &str = "8d53dc1d-1db7-4cd3-868b-8a527460aa84";
/// Standard MCUmgr SMP BLE GATT Characteristic UUID (128-bit).
pub const SMP_BLE_CHAR_UUID_STR: &str = "da2e7828-fbce-4e01-ae9e-261174997c48";

/// Fixed SMP header length in bytes (big-endian).
pub const SMP_HEADER_LEN: usize = 8;

/// SMP protocol version 1 (`ver = 0`).
pub const SMP_VERSION_1: u8 = 0;
/// SMP protocol version 2 (`ver = 1`).
pub const SMP_VERSION_2: u8 = 1;

/// Maximum SMP CBOR payload accepted by the bounded device decoder.
pub const SMP_MAX_PAYLOAD_LEN: usize = 512;
/// Maximum total SMP packet length (header + payload).
pub const SMP_MAX_PACKET_LEN: usize = SMP_HEADER_LEN + SMP_MAX_PAYLOAD_LEN;

/// MCUmgr OS management group (`MGMT_GROUP_ID_OS`).
pub const MGMT_GROUP_ID_OS: u16 = 0;
/// MCUmgr Image management group (`MGMT_GROUP_ID_IMAGE`).
pub const MGMT_GROUP_ID_IMAGE: u16 = 1;

/// OS management command ID: Echo (`OS_MGMT_ID_ECHO`).
pub const OS_MGMT_ID_ECHO: u8 = 0;
/// OS management command ID: Reset (`OS_MGMT_ID_RESET`).
pub const OS_MGMT_ID_RESET: u8 = 5;

/// Image management command ID: State read/write (`IMG_MGMT_ID_STATE`).
pub const IMG_MGMT_ID_STATE: u8 = 0;
/// Image management command ID: Chunked upload (`IMG_MGMT_ID_UPLOAD`).
pub const IMG_MGMT_ID_UPLOAD: u8 = 1;
/// Image management command ID: Erase inactive slot (`IMG_MGMT_ID_ERASE`).
pub const IMG_MGMT_ID_ERASE: u8 = 5;

/// SMP header byte-0 bitmasks.
const SMP_HDR_RES_MASK: u8 = 0xE0;
const SMP_HDR_VER_SHIFT: u8 = 3;
const SMP_HDR_VER_MASK: u8 = 0x03;
const SMP_HDR_OP_MASK: u8 = 0x07;

/// CBOR major type constants (top 3 bits of initial byte).
const CBOR_MAJOR_UINT: u8 = 0;
const CBOR_MAJOR_NINT: u8 = 1;
const CBOR_MAJOR_BSTR: u8 = 2;
const CBOR_MAJOR_TSTR: u8 = 3;
const CBOR_MAJOR_ARRAY: u8 = 4;
const CBOR_MAJOR_MAP: u8 = 5;
const CBOR_MAJOR_SIMPLE: u8 = 7;

/// CBOR additional info constants (low 5 bits of initial byte).
const CBOR_AI_INLINE_MAX: u8 = 23;
const CBOR_AI_U8: u8 = 24;
const CBOR_AI_U16: u8 = 25;
const CBOR_AI_U32: u8 = 26;
const CBOR_AI_U64: u8 = 27;
const CBOR_AI_INDEF: u8 = 31;

/// CBOR simple values (major type 7).
const CBOR_SIMPLE_FALSE: u8 = 20;
const CBOR_SIMPLE_TRUE: u8 = 21;
const CBOR_SIMPLE_NULL: u8 = 22;
const CBOR_SIMPLE_UNDEF: u8 = 23;
const CBOR_BREAK_BYTE: u8 = 0xFF;

/// Maximum number of CBOR items skipped inside a single unknown value.
const MAX_CBOR_SKIP_ITEMS: usize = 32;
/// Maximum key-value pairs parsed in a single SMP CBOR request map.
const MAX_SMP_MAP_ENTRIES: usize = 32;

/// SMP header operation (`nh_op`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SmpOp {
    Read = 0,
    ReadRsp = 1,
    Write = 2,
    WriteRsp = 3,
}

impl SmpOp {
    pub const fn from_wire(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Read),
            1 => Some(Self::ReadRsp),
            2 => Some(Self::Write),
            3 => Some(Self::WriteRsp),
            _ => None,
        }
    }

    pub const fn response_op(self) -> Option<Self> {
        match self {
            Self::Read => Some(Self::ReadRsp),
            Self::Write => Some(Self::WriteRsp),
            Self::ReadRsp | Self::WriteRsp => None,
        }
    }
}

/// Standard MCUmgr return codes (`MGMT_ERR_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SmpErrorCode {
    Ok = 0,
    Unknown = 1,
    NoMem = 2,
    Inval = 3,
    Timeout = 4,
    NoEnt = 5,
    BadState = 6,
    MsgSize = 7,
    NotSup = 8,
    Corrupt = 9,
    Busy = 10,
    AccessDenied = 11,
}

impl SmpErrorCode {
    pub const fn from_wire(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Ok),
            1 => Some(Self::Unknown),
            2 => Some(Self::NoMem),
            3 => Some(Self::Inval),
            4 => Some(Self::Timeout),
            5 => Some(Self::NoEnt),
            6 => Some(Self::BadState),
            7 => Some(Self::MsgSize),
            8 => Some(Self::NotSup),
            9 => Some(Self::Corrupt),
            10 => Some(Self::Busy),
            11 => Some(Self::AccessDenied),
            _ => None,
        }
    }
}

/// SMP wire/CBOR framing error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmpWireError {
    TooShort,
    BufferTooSmall,
    InvalidHeader,
    LengthMismatch,
    PayloadTooLarge,
    MalformedCbor,
    MissingField,
    InvalidField,
}

/// Decoded 8-byte MCUmgr SMP header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmpHeader {
    pub ver: u8,
    pub op: SmpOp,
    pub flags: u8,
    pub len: u16,
    pub group: u16,
    pub seq: u8,
    pub id: u8,
}

impl SmpHeader {
    /// Decode an 8-byte big-endian SMP header.
    pub fn decode(buf: &[u8]) -> Result<Self, SmpWireError> {
        if buf.len() < SMP_HEADER_LEN {
            return Err(SmpWireError::TooShort);
        }
        let b0 = buf[0];
        if (b0 & SMP_HDR_RES_MASK) != 0 {
            return Err(SmpWireError::InvalidHeader);
        }
        let ver = (b0 >> SMP_HDR_VER_SHIFT) & SMP_HDR_VER_MASK;
        if ver > SMP_VERSION_2 {
            return Err(SmpWireError::InvalidHeader);
        }
        let Some(op) = SmpOp::from_wire(b0 & SMP_HDR_OP_MASK) else {
            return Err(SmpWireError::InvalidHeader);
        };
        Ok(Self {
            ver,
            op,
            flags: buf[1],
            len: u16::from_be_bytes([buf[2], buf[3]]),
            group: u16::from_be_bytes([buf[4], buf[5]]),
            seq: buf[6],
            id: buf[7],
        })
    }

    /// Encode this 8-byte big-endian SMP header into `out`.
    pub fn encode(&self, out: &mut [u8]) -> Result<usize, SmpWireError> {
        if self.ver > SMP_VERSION_2 {
            return Err(SmpWireError::InvalidHeader);
        }
        if out.len() < SMP_HEADER_LEN {
            return Err(SmpWireError::BufferTooSmall);
        }
        out[0] = ((self.ver & SMP_HDR_VER_MASK) << SMP_HDR_VER_SHIFT) | (self.op as u8);
        out[1] = self.flags;
        let len_be = self.len.to_be_bytes();
        out[2] = len_be[0];
        out[3] = len_be[1];
        let grp_be = self.group.to_be_bytes();
        out[4] = grp_be[0];
        out[5] = grp_be[1];
        out[6] = self.seq;
        out[7] = self.id;
        Ok(SMP_HEADER_LEN)
    }

    /// Build the matching response header for a request header and encoded CBOR payload length.
    pub fn response_header(&self, payload_len: u16) -> Result<Self, SmpWireError> {
        let Some(rsp_op) = self.op.response_op() else {
            return Err(SmpWireError::InvalidHeader);
        };
        Ok(Self {
            ver: self.ver,
            op: rsp_op,
            flags: 0,
            len: payload_len,
            group: self.group,
            seq: self.seq,
            id: self.id,
        })
    }
}

/// Decoded `IMG_MGMT_ID_UPLOAD` (`group=1, id=1, op=WRITE`) request payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmpUploadRequest<'a> {
    pub image: u32,
    pub off: u32,
    pub data: &'a [u8],
    pub len: Option<u32>,
    pub sha: Option<&'a [u8]>,
    pub upgrade: bool,
    pub match_requested: bool,
}

/// Decoded `IMG_MGMT_ID_STATE` (`group=1, id=0, op=WRITE`) request payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmpStateWriteRequest<'a> {
    pub confirm: bool,
    pub hash: Option<&'a [u8]>,
}

/// Decoded `IMG_MGMT_ID_ERASE` (`group=1, id=5, op=WRITE`) request payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmpEraseRequest {
    pub slot: u32,
}

/// Decoded `OS_MGMT_ID_RESET` (`group=0, id=5, op=WRITE`) request payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmpResetRequest {
    pub force: bool,
}

/// Decoded SMP request command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmpCommand<'a> {
    OsReset(SmpResetRequest),
    ImageStateRead,
    ImageStateWrite(SmpStateWriteRequest<'a>),
    ImageUpload(SmpUploadRequest<'a>),
    ImageErase(SmpEraseRequest),
    Unsupported { group: u16, id: u8, op: SmpOp },
}

/// Image slot descriptor encoded in `IMG_MGMT_ID_STATE` responses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmpImageSlotInfo<'a> {
    pub slot: u8,
    pub version: &'a str,
    pub hash: [u8; SHA256_LEN],
    pub bootable: bool,
    pub pending: bool,
    pub confirmed: bool,
    pub active: bool,
    pub permanent: bool,
}

/// Decode a complete SMP request frame (`8-byte header + CBOR payload`).
pub fn decode_smp_request(frame: &[u8]) -> Result<(SmpHeader, SmpCommand<'_>), SmpWireError> {
    let hdr = SmpHeader::decode(frame)?;
    if !matches!(hdr.op, SmpOp::Read | SmpOp::Write) {
        return Err(SmpWireError::InvalidHeader);
    }
    let payload_len = usize::from(hdr.len);
    if payload_len > SMP_MAX_PAYLOAD_LEN {
        return Err(SmpWireError::PayloadTooLarge);
    }
    if frame.len() != SMP_HEADER_LEN + payload_len {
        return Err(SmpWireError::LengthMismatch);
    }
    let payload = &frame[SMP_HEADER_LEN..];

    let cmd = match (hdr.group, hdr.id, hdr.op) {
        (MGMT_GROUP_ID_OS, OS_MGMT_ID_RESET, SmpOp::Write) => {
            SmpCommand::OsReset(decode_reset_payload(payload)?)
        }
        (MGMT_GROUP_ID_IMAGE, IMG_MGMT_ID_STATE, SmpOp::Read) => {
            decode_empty_or_map_payload(payload)?;
            SmpCommand::ImageStateRead
        }
        (MGMT_GROUP_ID_IMAGE, IMG_MGMT_ID_STATE, SmpOp::Write) => {
            SmpCommand::ImageStateWrite(decode_state_write_payload(payload)?)
        }
        (MGMT_GROUP_ID_IMAGE, IMG_MGMT_ID_UPLOAD, SmpOp::Write) => {
            SmpCommand::ImageUpload(decode_upload_payload(payload)?)
        }
        (MGMT_GROUP_ID_IMAGE, IMG_MGMT_ID_ERASE, SmpOp::Write) => {
            SmpCommand::ImageErase(decode_erase_payload(payload)?)
        }
        _ => SmpCommand::Unsupported {
            group: hdr.group,
            id: hdr.id,
            op: hdr.op,
        },
    };
    Ok((hdr, cmd))
}

/// Encode an SMP error response `{"rc": <code>}` into `out`.
pub fn encode_error_response(
    req: &SmpHeader,
    rc: SmpErrorCode,
    out: &mut [u8],
) -> Result<usize, SmpWireError> {
    if out.len() < SMP_HEADER_LEN {
        return Err(SmpWireError::BufferTooSmall);
    }
    let mut w = CborWriter::new(&mut out[SMP_HEADER_LEN..]);
    w.write_map_header(1)?;
    w.write_tstr("rc")?;
    w.write_uint(u64::from(rc as u8))?;
    let payload_len = w.written();
    finish_response(req, payload_len, out)
}

/// Encode a minimal SMP success response `{"rc": 0}` into `out`.
pub fn encode_ok_response(req: &SmpHeader, out: &mut [u8]) -> Result<usize, SmpWireError> {
    encode_error_response(req, SmpErrorCode::Ok, out)
}

/// Encode an `IMG_MGMT_ID_UPLOAD` response `{"rc": 0, "off": <off>[, "match": <bool>]}`.
pub fn encode_upload_response(
    req: &SmpHeader,
    off: u32,
    match_ok: Option<bool>,
    out: &mut [u8],
) -> Result<usize, SmpWireError> {
    if out.len() < SMP_HEADER_LEN {
        return Err(SmpWireError::BufferTooSmall);
    }
    let mut w = CborWriter::new(&mut out[SMP_HEADER_LEN..]);
    let pair_count = if match_ok.is_some() { 3 } else { 2 };
    w.write_map_header(pair_count)?;
    w.write_tstr("rc")?;
    w.write_uint(0)?;
    w.write_tstr("off")?;
    w.write_uint(u64::from(off))?;
    if let Some(matched) = match_ok {
        w.write_tstr("match")?;
        w.write_bool(matched)?;
    }
    let payload_len = w.written();
    finish_response(req, payload_len, out)
}

/// Encode an `IMG_MGMT_ID_STATE` response `{"images": [...], "splitStatus": 0}`.
pub fn encode_state_response(
    req: &SmpHeader,
    slots: &[SmpImageSlotInfo<'_>],
    out: &mut [u8],
) -> Result<usize, SmpWireError> {
    if out.len() < SMP_HEADER_LEN {
        return Err(SmpWireError::BufferTooSmall);
    }
    let mut w = CborWriter::new(&mut out[SMP_HEADER_LEN..]);
    w.write_map_header(2)?;
    w.write_tstr("images")?;
    w.write_array_header(slots.len())?;
    let mut i = 0usize;
    while i < slots.len() {
        let s = &slots[i];
        w.write_map_header(8)?;
        w.write_tstr("slot")?;
        w.write_uint(u64::from(s.slot))?;
        w.write_tstr("version")?;
        w.write_tstr(s.version)?;
        w.write_tstr("hash")?;
        w.write_bstr(&s.hash)?;
        w.write_tstr("bootable")?;
        w.write_bool(s.bootable)?;
        w.write_tstr("pending")?;
        w.write_bool(s.pending)?;
        w.write_tstr("confirmed")?;
        w.write_bool(s.confirmed)?;
        w.write_tstr("active")?;
        w.write_bool(s.active)?;
        w.write_tstr("permanent")?;
        w.write_bool(s.permanent)?;
        i += 1;
    }
    w.write_tstr("splitStatus")?;
    w.write_uint(0)?;
    let payload_len = w.written();
    finish_response(req, payload_len, out)
}

fn finish_response(
    req: &SmpHeader,
    payload_len: usize,
    out: &mut [u8],
) -> Result<usize, SmpWireError> {
    let len_u16 = u16::try_from(payload_len).map_err(|_| SmpWireError::PayloadTooLarge)?;
    let rsp_hdr = req.response_header(len_u16)?;
    rsp_hdr.encode(out)?;
    Ok(SMP_HEADER_LEN + payload_len)
}

/// Result of pushing one BLE GATT write chunk into [`SmpReassembler`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmpReassemblyStatus {
    /// More chunks are needed to complete the current SMP packet.
    Incomplete,
    /// A complete SMP packet of `usize` bytes is ready in [`SmpReassembler::as_slice`].
    Complete(usize),
    /// Header or length was invalid / oversized; the reassembler has been reset.
    Invalid,
}

/// Bounded zero-heap SMP packet reassembler for BLE GATT writes split across
/// multiple ATT MTU packets.
pub struct SmpReassembler<const CAP: usize> {
    buf: [u8; CAP],
    len: usize,
    expected: usize,
}

impl<const CAP: usize> Default for SmpReassembler<CAP> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const CAP: usize> SmpReassembler<CAP> {
    pub const fn new() -> Self {
        Self {
            buf: [0u8; CAP],
            len: 0,
            expected: 0,
        }
    }

    /// Clear any in-progress partial packet.
    pub fn reset(&mut self) {
        self.len = 0;
        self.expected = 0;
    }

    /// Returns `true` if a partial packet is currently buffered.
    pub const fn is_active(&self) -> bool {
        self.len > 0
    }

    /// Returns the currently buffered bytes.
    pub fn as_slice(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    /// Append one BLE GATT write chunk to the reassembly buffer.
    pub fn push_chunk(&mut self, chunk: &[u8]) -> SmpReassemblyStatus {
        if chunk.is_empty() {
            return SmpReassemblyStatus::Incomplete;
        }
        // If a previous complete frame was not reset by the caller, start fresh.
        if self.expected > 0 && self.len >= self.expected {
            self.reset();
        }
        let Some(next_len) = self.len.checked_add(chunk.len()) else {
            self.reset();
            return SmpReassemblyStatus::Invalid;
        };
        if next_len > CAP {
            self.reset();
            return SmpReassemblyStatus::Invalid;
        }
        self.buf[self.len..next_len].copy_from_slice(chunk);
        self.len = next_len;

        if self.expected == 0 {
            if self.len < SMP_HEADER_LEN {
                return SmpReassemblyStatus::Incomplete;
            }
            let Ok(hdr) = SmpHeader::decode(&self.buf[..SMP_HEADER_LEN]) else {
                self.reset();
                return SmpReassemblyStatus::Invalid;
            };
            let total = SMP_HEADER_LEN + usize::from(hdr.len);
            if usize::from(hdr.len) > SMP_MAX_PAYLOAD_LEN || total > CAP {
                self.reset();
                return SmpReassemblyStatus::Invalid;
            }
            self.expected = total;
        }

        if self.len > self.expected {
            self.reset();
            return SmpReassemblyStatus::Invalid;
        }
        if self.len == self.expected {
            SmpReassemblyStatus::Complete(self.len)
        } else {
            SmpReassemblyStatus::Incomplete
        }
    }
}

// ---------------------------------------------------------------------------
// Bounded CBOR payload decoders (zero heap, zero recursion, explicit loops)
// ---------------------------------------------------------------------------

fn decode_empty_or_map_payload(payload: &[u8]) -> Result<(), SmpWireError> {
    if payload.is_empty() {
        return Ok(());
    }
    let mut r = CborReader::new(payload);
    let count = r.read_map_header()?;
    let mut seen = 0usize;
    while !r.map_done(count, seen)? {
        if seen >= MAX_SMP_MAP_ENTRIES {
            return Err(SmpWireError::MalformedCbor);
        }
        let _ = r.read_tstr_bytes()?;
        r.skip_value()?;
        seen += 1;
    }
    if !r.is_eof() {
        return Err(SmpWireError::MalformedCbor);
    }
    Ok(())
}

fn decode_reset_payload(payload: &[u8]) -> Result<SmpResetRequest, SmpWireError> {
    let mut force = false;
    if payload.is_empty() {
        return Ok(SmpResetRequest { force });
    }
    let mut r = CborReader::new(payload);
    let count = r.read_map_header()?;
    let mut seen = 0usize;
    while !r.map_done(count, seen)? {
        if seen >= MAX_SMP_MAP_ENTRIES {
            return Err(SmpWireError::MalformedCbor);
        }
        let key = r.read_tstr_bytes()?;
        if key == b"force" {
            force = r.read_bool()?;
        } else {
            r.skip_value()?;
        }
        seen += 1;
    }
    if !r.is_eof() {
        return Err(SmpWireError::MalformedCbor);
    }
    Ok(SmpResetRequest { force })
}

fn decode_erase_payload(payload: &[u8]) -> Result<SmpEraseRequest, SmpWireError> {
    let mut slot = 1u32;
    if payload.is_empty() {
        return Ok(SmpEraseRequest { slot });
    }
    let mut r = CborReader::new(payload);
    let count = r.read_map_header()?;
    let mut seen = 0usize;
    while !r.map_done(count, seen)? {
        if seen >= MAX_SMP_MAP_ENTRIES {
            return Err(SmpWireError::MalformedCbor);
        }
        let key = r.read_tstr_bytes()?;
        if key == b"slot" {
            slot = r.read_u32()?;
        } else {
            r.skip_value()?;
        }
        seen += 1;
    }
    if !r.is_eof() {
        return Err(SmpWireError::MalformedCbor);
    }
    Ok(SmpEraseRequest { slot })
}

fn decode_state_write_payload(payload: &[u8]) -> Result<SmpStateWriteRequest<'_>, SmpWireError> {
    let mut confirm = false;
    let mut hash: Option<&[u8]> = None;
    if payload.is_empty() {
        return Ok(SmpStateWriteRequest { confirm, hash });
    }
    let mut r = CborReader::new(payload);
    let count = r.read_map_header()?;
    let mut seen = 0usize;
    while !r.map_done(count, seen)? {
        if seen >= MAX_SMP_MAP_ENTRIES {
            return Err(SmpWireError::MalformedCbor);
        }
        let key = r.read_tstr_bytes()?;
        if key == b"confirm" {
            confirm = r.read_bool()?;
        } else if key == b"hash" {
            let b = r.read_bstr()?;
            if b.len() > SHA256_LEN {
                return Err(SmpWireError::InvalidField);
            }
            hash = Some(b);
        } else {
            r.skip_value()?;
        }
        seen += 1;
    }
    if !r.is_eof() {
        return Err(SmpWireError::MalformedCbor);
    }
    Ok(SmpStateWriteRequest { confirm, hash })
}

fn decode_upload_payload(payload: &[u8]) -> Result<SmpUploadRequest<'_>, SmpWireError> {
    let mut r = CborReader::new(payload);
    let count = r.read_map_header()?;
    let mut image = 0u32;
    let mut off: Option<u32> = None;
    let mut data: Option<&[u8]> = None;
    let mut len: Option<u32> = None;
    let mut sha: Option<&[u8]> = None;
    let mut upgrade = false;
    let mut match_requested = false;

    let mut seen = 0usize;
    while !r.map_done(count, seen)? {
        if seen >= MAX_SMP_MAP_ENTRIES {
            return Err(SmpWireError::MalformedCbor);
        }
        let key = r.read_tstr_bytes()?;
        match key {
            b"image" => image = r.read_u32()?,
            b"off" => off = Some(r.read_u32()?),
            b"data" => data = Some(r.read_bstr()?),
            b"len" => len = Some(r.read_u32()?),
            b"sha" => {
                let b = r.read_bstr()?;
                if b.is_empty() || b.len() > SHA256_LEN {
                    return Err(SmpWireError::InvalidField);
                }
                sha = Some(b);
            }
            b"upgrade" => upgrade = r.read_bool()?,
            b"match" => match_requested = r.read_bool()?,
            _ => r.skip_value()?,
        }
        seen += 1;
    }
    if !r.is_eof() {
        return Err(SmpWireError::MalformedCbor);
    }
    let Some(off) = off else {
        return Err(SmpWireError::MissingField);
    };
    let Some(data) = data else {
        return Err(SmpWireError::MissingField);
    };
    Ok(SmpUploadRequest {
        image,
        off,
        data,
        len,
        sha,
        upgrade,
        match_requested,
    })
}

// ---------------------------------------------------------------------------
// Minimal bounded CBOR reader & writer (RFC 8949)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum MapLen {
    Definite(usize),
    Indefinite,
}

struct CborReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> CborReader<'a> {
    const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    const fn is_eof(&self) -> bool {
        self.pos == self.buf.len()
    }

    fn read_byte(&mut self) -> Result<u8, SmpWireError> {
        if self.pos >= self.buf.len() {
            return Err(SmpWireError::MalformedCbor);
        }
        let b = self.buf[self.pos];
        self.pos += 1;
        Ok(b)
    }

    fn read_slice(&mut self, len: usize) -> Result<&'a [u8], SmpWireError> {
        let Some(end) = self.pos.checked_add(len) else {
            return Err(SmpWireError::MalformedCbor);
        };
        if end > self.buf.len() {
            return Err(SmpWireError::MalformedCbor);
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn read_arg(&mut self, ai: u8) -> Result<u64, SmpWireError> {
        if ai <= CBOR_AI_INLINE_MAX {
            Ok(u64::from(ai))
        } else if ai == CBOR_AI_U8 {
            Ok(u64::from(self.read_byte()?))
        } else if ai == CBOR_AI_U16 {
            let b = self.read_slice(2)?;
            Ok(u64::from(u16::from_be_bytes([b[0], b[1]])))
        } else if ai == CBOR_AI_U32 {
            let b = self.read_slice(4)?;
            Ok(u64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]])))
        } else if ai == CBOR_AI_U64 {
            let b = self.read_slice(8)?;
            Ok(u64::from_be_bytes([
                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
            ]))
        } else {
            Err(SmpWireError::MalformedCbor)
        }
    }

    fn read_map_header(&mut self) -> Result<MapLen, SmpWireError> {
        let head = self.read_byte()?;
        let major = head >> 5;
        let ai = head & 0x1F;
        if major != CBOR_MAJOR_MAP {
            return Err(SmpWireError::MalformedCbor);
        }
        if ai == CBOR_AI_INDEF {
            return Ok(MapLen::Indefinite);
        }
        let n = self.read_arg(ai)?;
        let n_usize = usize::try_from(n).map_err(|_| SmpWireError::MalformedCbor)?;
        Ok(MapLen::Definite(n_usize))
    }

    fn map_done(&mut self, len: MapLen, seen: usize) -> Result<bool, SmpWireError> {
        match len {
            MapLen::Definite(n) => Ok(seen >= n),
            MapLen::Indefinite => {
                if self.pos >= self.buf.len() {
                    return Err(SmpWireError::MalformedCbor);
                }
                if self.buf[self.pos] == CBOR_BREAK_BYTE {
                    self.pos += 1;
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
        }
    }

    fn read_u32(&mut self) -> Result<u32, SmpWireError> {
        let head = self.read_byte()?;
        let major = head >> 5;
        let ai = head & 0x1F;
        if major != CBOR_MAJOR_UINT {
            return Err(SmpWireError::InvalidField);
        }
        let v = self.read_arg(ai)?;
        u32::try_from(v).map_err(|_| SmpWireError::InvalidField)
    }

    fn read_bool(&mut self) -> Result<bool, SmpWireError> {
        let head = self.read_byte()?;
        let major = head >> 5;
        let ai = head & 0x1F;
        if major != CBOR_MAJOR_SIMPLE {
            return Err(SmpWireError::InvalidField);
        }
        match ai {
            CBOR_SIMPLE_FALSE => Ok(false),
            CBOR_SIMPLE_TRUE => Ok(true),
            _ => Err(SmpWireError::InvalidField),
        }
    }

    fn read_bstr(&mut self) -> Result<&'a [u8], SmpWireError> {
        let head = self.read_byte()?;
        let major = head >> 5;
        let ai = head & 0x1F;
        if major != CBOR_MAJOR_BSTR {
            return Err(SmpWireError::InvalidField);
        }
        let n = self.read_arg(ai)?;
        let len = usize::try_from(n).map_err(|_| SmpWireError::MalformedCbor)?;
        self.read_slice(len)
    }

    fn read_tstr_bytes(&mut self) -> Result<&'a [u8], SmpWireError> {
        let head = self.read_byte()?;
        let major = head >> 5;
        let ai = head & 0x1F;
        if major != CBOR_MAJOR_TSTR {
            return Err(SmpWireError::MalformedCbor);
        }
        let n = self.read_arg(ai)?;
        let len = usize::try_from(n).map_err(|_| SmpWireError::MalformedCbor)?;
        self.read_slice(len)
    }

    /// Iteratively skip one definite-length CBOR value using O(1) state
    /// (`remaining` item counter, bounded by `MAX_CBOR_SKIP_ITEMS`).
    fn skip_value(&mut self) -> Result<(), SmpWireError> {
        let mut remaining = 1usize;
        let mut steps = 0usize;
        while remaining > 0 {
            if steps >= MAX_CBOR_SKIP_ITEMS {
                return Err(SmpWireError::MalformedCbor);
            }
            steps += 1;
            remaining -= 1;

            let head = self.read_byte()?;
            let major = head >> 5;
            let ai = head & 0x1F;
            match major {
                CBOR_MAJOR_UINT | CBOR_MAJOR_NINT => {
                    let _ = self.read_arg(ai)?;
                }
                CBOR_MAJOR_BSTR | CBOR_MAJOR_TSTR => {
                    let n = self.read_arg(ai)?;
                    let len = usize::try_from(n).map_err(|_| SmpWireError::MalformedCbor)?;
                    let _ = self.read_slice(len)?;
                }
                CBOR_MAJOR_ARRAY => {
                    let n = self.read_arg(ai)?;
                    let count = usize::try_from(n).map_err(|_| SmpWireError::MalformedCbor)?;
                    remaining = remaining
                        .checked_add(count)
                        .ok_or(SmpWireError::MalformedCbor)?;
                }
                CBOR_MAJOR_MAP => {
                    let n = self.read_arg(ai)?;
                    let pairs = usize::try_from(n).map_err(|_| SmpWireError::MalformedCbor)?;
                    let items = pairs.checked_mul(2).ok_or(SmpWireError::MalformedCbor)?;
                    remaining = remaining
                        .checked_add(items)
                        .ok_or(SmpWireError::MalformedCbor)?;
                }
                CBOR_MAJOR_SIMPLE => match ai {
                    CBOR_SIMPLE_FALSE | CBOR_SIMPLE_TRUE | CBOR_SIMPLE_NULL | CBOR_SIMPLE_UNDEF => {
                    }
                    _ => return Err(SmpWireError::MalformedCbor),
                },
                _ => return Err(SmpWireError::MalformedCbor),
            }
        }
        Ok(())
    }
}

struct CborWriter<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl<'a> CborWriter<'a> {
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    const fn written(&self) -> usize {
        self.pos
    }

    fn write_byte(&mut self, b: u8) -> Result<(), SmpWireError> {
        if self.pos >= self.buf.len() {
            return Err(SmpWireError::BufferTooSmall);
        }
        self.buf[self.pos] = b;
        self.pos += 1;
        Ok(())
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), SmpWireError> {
        let Some(end) = self.pos.checked_add(bytes.len()) else {
            return Err(SmpWireError::BufferTooSmall);
        };
        if end > self.buf.len() {
            return Err(SmpWireError::BufferTooSmall);
        }
        self.buf[self.pos..end].copy_from_slice(bytes);
        self.pos = end;
        Ok(())
    }

    fn write_major_arg(&mut self, major: u8, val: u64) -> Result<(), SmpWireError> {
        let prefix = major << 5;
        if val <= u64::from(CBOR_AI_INLINE_MAX) {
            self.write_byte(prefix | (val as u8))
        } else if val <= u64::from(u8::MAX) {
            self.write_byte(prefix | CBOR_AI_U8)?;
            self.write_byte(val as u8)
        } else if val <= u64::from(u16::MAX) {
            self.write_byte(prefix | CBOR_AI_U16)?;
            self.write_bytes(&(val as u16).to_be_bytes())
        } else if val <= u64::from(u32::MAX) {
            self.write_byte(prefix | CBOR_AI_U32)?;
            self.write_bytes(&(val as u32).to_be_bytes())
        } else {
            self.write_byte(prefix | CBOR_AI_U64)?;
            self.write_bytes(&val.to_be_bytes())
        }
    }

    fn write_map_header(&mut self, pairs: usize) -> Result<(), SmpWireError> {
        self.write_major_arg(CBOR_MAJOR_MAP, pairs as u64)
    }

    fn write_array_header(&mut self, items: usize) -> Result<(), SmpWireError> {
        self.write_major_arg(CBOR_MAJOR_ARRAY, items as u64)
    }

    fn write_uint(&mut self, val: u64) -> Result<(), SmpWireError> {
        self.write_major_arg(CBOR_MAJOR_UINT, val)
    }

    fn write_tstr(&mut self, s: &str) -> Result<(), SmpWireError> {
        let bytes = s.as_bytes();
        self.write_major_arg(CBOR_MAJOR_TSTR, bytes.len() as u64)?;
        self.write_bytes(bytes)
    }

    fn write_bstr(&mut self, b: &[u8]) -> Result<(), SmpWireError> {
        self.write_major_arg(CBOR_MAJOR_BSTR, b.len() as u64)?;
        self.write_bytes(b)
    }

    fn write_bool(&mut self, v: bool) -> Result<(), SmpWireError> {
        let ai = if v {
            CBOR_SIMPLE_TRUE
        } else {
            CBOR_SIMPLE_FALSE
        };
        self.write_byte((CBOR_MAJOR_SIMPLE << 5) | ai)
    }
}

/// Test/host helper: encode an `IMG_MGMT_ID_UPLOAD` request frame into `out`.
pub fn encode_upload_request(
    ver: u8,
    seq: u8,
    req: &SmpUploadRequest<'_>,
    out: &mut [u8],
) -> Result<usize, SmpWireError> {
    if out.len() < SMP_HEADER_LEN {
        return Err(SmpWireError::BufferTooSmall);
    }
    let mut pairs = 2usize; // off + data
    if req.image != 0 {
        pairs += 1;
    }
    if req.len.is_some() {
        pairs += 1;
    }
    if req.sha.is_some() {
        pairs += 1;
    }
    if req.upgrade {
        pairs += 1;
    }
    if req.match_requested {
        pairs += 1;
    }
    let mut w = CborWriter::new(&mut out[SMP_HEADER_LEN..]);
    w.write_map_header(pairs)?;
    if req.image != 0 {
        w.write_tstr("image")?;
        w.write_uint(u64::from(req.image))?;
    }
    w.write_tstr("off")?;
    w.write_uint(u64::from(req.off))?;
    w.write_tstr("data")?;
    w.write_bstr(req.data)?;
    if let Some(len) = req.len {
        w.write_tstr("len")?;
        w.write_uint(u64::from(len))?;
    }
    if let Some(sha) = req.sha {
        w.write_tstr("sha")?;
        w.write_bstr(sha)?;
    }
    if req.upgrade {
        w.write_tstr("upgrade")?;
        w.write_bool(true)?;
    }
    if req.match_requested {
        w.write_tstr("match")?;
        w.write_bool(true)?;
    }
    let payload_len = w.written();
    let len_u16 = u16::try_from(payload_len).map_err(|_| SmpWireError::PayloadTooLarge)?;
    let hdr = SmpHeader {
        ver,
        op: SmpOp::Write,
        flags: 0,
        len: len_u16,
        group: MGMT_GROUP_ID_IMAGE,
        seq,
        id: IMG_MGMT_ID_UPLOAD,
    };
    hdr.encode(out)?;
    Ok(SMP_HEADER_LEN + payload_len)
}

/// Test/host helper: encode an `IMG_MGMT_ID_STATE` read request frame into `out`.
pub fn encode_state_read_request(ver: u8, seq: u8, out: &mut [u8]) -> Result<usize, SmpWireError> {
    if out.len() < SMP_HEADER_LEN + 1 {
        return Err(SmpWireError::BufferTooSmall);
    }
    out[SMP_HEADER_LEN] = 0xA0; // empty CBOR map {}
    let hdr = SmpHeader {
        ver,
        op: SmpOp::Read,
        flags: 0,
        len: 1,
        group: MGMT_GROUP_ID_IMAGE,
        seq,
        id: IMG_MGMT_ID_STATE,
    };
    hdr.encode(out)?;
    Ok(SMP_HEADER_LEN + 1)
}

/// Test/host helper: encode an `IMG_MGMT_ID_STATE` write request frame into `out`.
pub fn encode_state_write_request(
    ver: u8,
    seq: u8,
    confirm: bool,
    hash: Option<&[u8]>,
    out: &mut [u8],
) -> Result<usize, SmpWireError> {
    if out.len() < SMP_HEADER_LEN {
        return Err(SmpWireError::BufferTooSmall);
    }
    let pairs = 1 + usize::from(hash.is_some());
    let mut w = CborWriter::new(&mut out[SMP_HEADER_LEN..]);
    w.write_map_header(pairs)?;
    w.write_tstr("confirm")?;
    w.write_bool(confirm)?;
    if let Some(h) = hash {
        w.write_tstr("hash")?;
        w.write_bstr(h)?;
    }
    let payload_len = w.written();
    let len_u16 = u16::try_from(payload_len).map_err(|_| SmpWireError::PayloadTooLarge)?;
    let hdr = SmpHeader {
        ver,
        op: SmpOp::Write,
        flags: 0,
        len: len_u16,
        group: MGMT_GROUP_ID_IMAGE,
        seq,
        id: IMG_MGMT_ID_STATE,
    };
    hdr.encode(out)?;
    Ok(SMP_HEADER_LEN + payload_len)
}

/// Test/host helper: encode an `OS_MGMT_ID_RESET` request frame into `out`.
pub fn encode_reset_request(
    ver: u8,
    seq: u8,
    force: bool,
    out: &mut [u8],
) -> Result<usize, SmpWireError> {
    if out.len() < SMP_HEADER_LEN {
        return Err(SmpWireError::BufferTooSmall);
    }
    let mut w = CborWriter::new(&mut out[SMP_HEADER_LEN..]);
    if force {
        w.write_map_header(1)?;
        w.write_tstr("force")?;
        w.write_bool(true)?;
    } else {
        w.write_map_header(0)?;
    }
    let payload_len = w.written();
    let len_u16 = u16::try_from(payload_len).map_err(|_| SmpWireError::PayloadTooLarge)?;
    let hdr = SmpHeader {
        ver,
        op: SmpOp::Write,
        flags: 0,
        len: len_u16,
        group: MGMT_GROUP_ID_OS,
        seq,
        id: OS_MGMT_ID_RESET,
    };
    hdr.encode(out)?;
    Ok(SMP_HEADER_LEN + payload_len)
}

/// Test/host helper: encode an `IMG_MGMT_ID_ERASE` request frame into `out`.
pub fn encode_erase_request(
    ver: u8,
    seq: u8,
    slot: u32,
    out: &mut [u8],
) -> Result<usize, SmpWireError> {
    if out.len() < SMP_HEADER_LEN {
        return Err(SmpWireError::BufferTooSmall);
    }
    let mut w = CborWriter::new(&mut out[SMP_HEADER_LEN..]);
    w.write_map_header(1)?;
    w.write_tstr("slot")?;
    w.write_uint(u64::from(slot))?;
    let payload_len = w.written();
    let len_u16 = u16::try_from(payload_len).map_err(|_| SmpWireError::PayloadTooLarge)?;
    let hdr = SmpHeader {
        ver,
        op: SmpOp::Write,
        flags: 0,
        len: len_u16,
        group: MGMT_GROUP_ID_IMAGE,
        seq,
        id: IMG_MGMT_ID_ERASE,
    };
    hdr.encode(out)?;
    Ok(SMP_HEADER_LEN + payload_len)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smp_header_roundtrip_and_invalid_rejections() {
        for ver in [SMP_VERSION_1, SMP_VERSION_2] {
            for op in [SmpOp::Read, SmpOp::ReadRsp, SmpOp::Write, SmpOp::WriteRsp] {
                let hdr = SmpHeader {
                    ver,
                    op,
                    flags: 0,
                    len: 0x0123,
                    group: MGMT_GROUP_ID_IMAGE,
                    seq: 0x42,
                    id: IMG_MGMT_ID_UPLOAD,
                };
                let mut buf = [0u8; 8];
                assert_eq!(hdr.encode(&mut buf), Ok(8));
                assert_eq!(SmpHeader::decode(&buf), Ok(hdr));
            }
        }
        // Reserved bits non-zero
        assert_eq!(
            SmpHeader::decode(&[0x20, 0, 0, 0, 0, 1, 0, 0]),
            Err(SmpWireError::InvalidHeader)
        );
        // Invalid version (2)
        assert_eq!(
            SmpHeader::decode(&[0x10, 0, 0, 0, 0, 1, 0, 0]),
            Err(SmpWireError::InvalidHeader)
        );
        // Invalid op (4)
        assert_eq!(
            SmpHeader::decode(&[0x04, 0, 0, 0, 0, 1, 0, 0]),
            Err(SmpWireError::InvalidHeader)
        );
        // Too short
        assert_eq!(SmpHeader::decode(&[0u8; 7]), Err(SmpWireError::TooShort));
    }

    #[test]
    fn upload_request_and_response_roundtrip() {
        let sha = [0xABu8; 32];
        let data = b"hello firmware";
        let req = SmpUploadRequest {
            image: 0,
            off: 0,
            data,
            len: Some(4096),
            sha: Some(&sha),
            upgrade: true,
            match_requested: true,
        };
        let mut buf = [0u8; 128];
        let n = encode_upload_request(SMP_VERSION_2, 7, &req, &mut buf).unwrap();
        let (hdr, cmd) = decode_smp_request(&buf[..n]).unwrap();
        assert_eq!(hdr.ver, SMP_VERSION_2);
        assert_eq!(hdr.seq, 7);
        assert_eq!(cmd, SmpCommand::ImageUpload(req));

        let mut rsp = [0u8; 64];
        let rn = encode_upload_response(&hdr, 14, Some(true), &mut rsp).unwrap();
        // Exact capacity succeeds; one byte short fails.
        let mut exact = [0u8; 64];
        assert_eq!(
            encode_upload_response(&hdr, 14, Some(true), &mut exact[..rn]),
            Ok(rn)
        );
        assert_eq!(
            encode_upload_response(&hdr, 14, Some(true), &mut exact[..rn - 1]),
            Err(SmpWireError::BufferTooSmall)
        );
        let rsp_hdr = SmpHeader::decode(&rsp[..8]).unwrap();
        assert_eq!(rsp_hdr.ver, SMP_VERSION_2);
        assert_eq!(rsp_hdr.op, SmpOp::WriteRsp);
        assert_eq!(rsp_hdr.seq, 7);
        assert_eq!(usize::from(rsp_hdr.len) + 8, rn);
    }

    #[test]
    fn indefinite_map_and_unknown_keys_decoded() {
        // Indefinite-length CBOR map: { "extra": [1, 2], "confirm": true, "hash": h'0102' }
        let mut frame = [0u8; 64];
        let cbor: &[u8] = &[
            0xBF, // map(*)
            0x65, b'e', b'x', b't', b'r', b'a', // "extra"
            0x82, 0x01, 0x02, // [1, 2]
            0x67, b'c', b'o', b'n', b'f', b'i', b'r', b'm', // "confirm"
            0xF5, // true
            0x64, b'h', b'a', b's', b'h', // "hash"
            0x42, 0x01, 0x02, // h'0102'
            0xFF, // break
        ];
        let hdr = SmpHeader {
            ver: SMP_VERSION_1,
            op: SmpOp::Write,
            flags: 0,
            len: cbor.len() as u16,
            group: MGMT_GROUP_ID_IMAGE,
            seq: 3,
            id: IMG_MGMT_ID_STATE,
        };
        hdr.encode(&mut frame).unwrap();
        frame[8..8 + cbor.len()].copy_from_slice(cbor);
        let (decoded_hdr, cmd) = decode_smp_request(&frame[..8 + cbor.len()]).unwrap();
        assert_eq!(decoded_hdr, hdr);
        assert_eq!(
            cmd,
            SmpCommand::ImageStateWrite(SmpStateWriteRequest {
                confirm: true,
                hash: Some(&[0x01, 0x02]),
            })
        );
    }

    #[test]
    fn state_response_encodes_two_slots_and_checks_capacity() {
        let req = SmpHeader {
            ver: SMP_VERSION_1,
            op: SmpOp::Read,
            flags: 0,
            len: 1,
            group: MGMT_GROUP_ID_IMAGE,
            seq: 1,
            id: IMG_MGMT_ID_STATE,
        };
        let slots = [
            SmpImageSlotInfo {
                slot: 0,
                version: "0.1.0",
                hash: [0x11u8; 32],
                bootable: true,
                pending: false,
                confirmed: true,
                active: true,
                permanent: true,
            },
            SmpImageSlotInfo {
                slot: 1,
                version: "staged",
                hash: [0x22u8; 32],
                bootable: true,
                pending: true,
                confirmed: false,
                active: false,
                permanent: false,
            },
        ];
        let mut out = [0u8; 300];
        let n = encode_state_response(&req, &slots, &mut out).unwrap();
        assert!(n <= 260);
        assert_eq!(
            encode_state_response(&req, &slots, &mut out[..n - 1]),
            Err(SmpWireError::BufferTooSmall)
        );
    }

    #[test]
    fn reassembler_handles_splits_and_rejects_overflow() {
        let mut frame = [0u8; 64];
        let n = encode_state_write_request(SMP_VERSION_2, 9, false, Some(&[0xAA; 16]), &mut frame)
            .unwrap();
        let mut rx = SmpReassembler::<64>::new();
        assert_eq!(rx.push_chunk(&frame[..4]), SmpReassemblyStatus::Incomplete);
        assert_eq!(
            rx.push_chunk(&frame[4..12]),
            SmpReassemblyStatus::Incomplete
        );
        assert_eq!(
            rx.push_chunk(&frame[12..n]),
            SmpReassemblyStatus::Complete(n)
        );
        assert_eq!(rx.as_slice(), &frame[..n]);
        rx.reset();
        assert!(!rx.is_active());

        // Oversized payload length in header rejected and reset
        let mut bad = [0u8; 8];
        let bad_hdr = SmpHeader {
            ver: SMP_VERSION_1,
            op: SmpOp::Write,
            flags: 0,
            len: 100,
            group: MGMT_GROUP_ID_IMAGE,
            seq: 1,
            id: IMG_MGMT_ID_UPLOAD,
        };
        bad_hdr.encode(&mut bad).unwrap();
        assert_eq!(rx.push_chunk(&bad), SmpReassemblyStatus::Invalid);
        assert!(!rx.is_active());
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Proves 8-byte SMP header decode/encode round-trip against independent wire
    /// bitmasks/offsets and proves rejection of reserved bits, invalid versions,
    /// invalid opcodes, and short buffers.
    #[kani::proof]
    fn proof_smp_header_roundtrip_and_rejections() {
        let raw: [u8; 8] = kani::any();
        let res_bits = raw[0] & 0xE0;
        let ver_bits = (raw[0] >> 3) & 0x03;
        let op_bits = raw[0] & 0x07;
        let valid_wire = res_bits == 0 && ver_bits <= 1 && op_bits <= 3;

        match SmpHeader::decode(&raw) {
            Ok(hdr) => {
                assert!(valid_wire);
                assert!(hdr.ver == ver_bits);
                assert!((hdr.op as u8) == op_bits);
                assert!(hdr.flags == raw[1]);
                assert!(hdr.len == u16::from_be_bytes([raw[2], raw[3]]));
                assert!(hdr.group == u16::from_be_bytes([raw[4], raw[5]]));
                assert!(hdr.seq == raw[6]);
                assert!(hdr.id == raw[7]);

                let mut reencoded = [0u8; 8];
                let Ok(n) = hdr.encode(&mut reencoded) else {
                    panic!("valid header must encode into 8 bytes");
                };
                assert!(n == 8);
                assert!(reencoded == raw);

                let mut short = [0u8; 7];
                assert!(matches!(
                    hdr.encode(&mut short),
                    Err(SmpWireError::BufferTooSmall)
                ));

                kani::cover!(ver_bits == 0 && op_bits == 0);
                kani::cover!(ver_bits == 1 && op_bits == 2);
                kani::cover!(op_bits == 1 || op_bits == 3);
            }
            Err(SmpWireError::InvalidHeader) => {
                assert!(!valid_wire);
                kani::cover!(res_bits != 0);
                kani::cover!(res_bits == 0 && ver_bits > 1);
                kani::cover!(res_bits == 0 && ver_bits <= 1 && op_bits > 3);
            }
            Err(_) => panic!("unexpected error variant for 8-byte header"),
        }

        let short_in: [u8; 7] = kani::any();
        assert!(matches!(
            SmpHeader::decode(&short_in),
            Err(SmpWireError::TooShort)
        ));
    }

    /// Proves bounded CBOR `uint` reader/writer round-trip across all 4 CBOR width
    /// encodings (inline `0..=23`, `u8`, `u16`, `u32`).
    #[kani::proof]
    fn proof_smp_cbor_uint_roundtrip() {
        let v_inline: u8 = kani::any();
        kani::assume(v_inline <= 23);
        let mut b1 = [0u8; 1];
        let mut w1 = CborWriter::new(&mut b1);
        assert!(w1.write_uint(u64::from(v_inline)).is_ok());
        assert!(w1.written() == 1);
        let mut r1 = CborReader::new(&b1);
        assert!(r1.read_u32() == Ok(u32::from(v_inline)));
        assert!(r1.is_eof());

        let v_u8: u8 = kani::any();
        kani::assume(v_u8 > 23);
        let mut b2 = [0u8; 2];
        let mut w2 = CborWriter::new(&mut b2);
        assert!(w2.write_uint(u64::from(v_u8)).is_ok());
        assert!(w2.written() == 2);
        let mut r2 = CborReader::new(&b2);
        assert!(r2.read_u32() == Ok(u32::from(v_u8)));
        assert!(r2.is_eof());

        let v_u16: u16 = kani::any();
        kani::assume(v_u16 > u16::from(u8::MAX));
        let mut b3 = [0u8; 3];
        let mut w3 = CborWriter::new(&mut b3);
        assert!(w3.write_uint(u64::from(v_u16)).is_ok());
        assert!(w3.written() == 3);
        let mut r3 = CborReader::new(&b3);
        assert!(r3.read_u32() == Ok(u32::from(v_u16)));
        assert!(r3.is_eof());

        let v_u32: u32 = kani::any();
        kani::assume(v_u32 > u32::from(u16::MAX));
        let mut b5 = [0u8; 5];
        let mut w5 = CborWriter::new(&mut b5);
        assert!(w5.write_uint(u64::from(v_u32)).is_ok());
        assert!(w5.written() == 5);
        let mut r5 = CborReader::new(&b5);
        assert!(r5.read_u32() == Ok(v_u32));
        assert!(r5.is_eof());

        kani::cover!(v_inline == 0);
        kani::cover!(v_inline == 23);
        kani::cover!(v_u8 == u8::MAX);
        kani::cover!(v_u16 == u16::MAX);
        kani::cover!(v_u32 == u32::MAX);
    }

    /// Proves `IMG_MGMT_ID_UPLOAD` rejects maps missing required `"data"` or `"off"`.
    #[kani::proof]
    #[kani::unwind(2)]
    fn proof_smp_upload_missing_field_rejected() {
        let ver: u8 = if kani::any() { 0 } else { 1 };
        let seq: u8 = kani::any();
        let drop_data: bool = kani::any();

        if drop_data {
            // CBOR: { "off": 0 } = A1 63 'o' 'f' 'f' 00
            let missing_data: [u8; 14] = [
                (ver << 3) | 2,
                0,
                0,
                6,
                0,
                1,
                seq,
                1,
                0xA1,
                0x63,
                b'o',
                b'f',
                b'f',
                0x00,
            ];
            assert!(matches!(
                decode_smp_request(&missing_data),
                Err(SmpWireError::MissingField)
            ));
            kani::cover!(true);
        } else {
            // CBOR: { "data": h'AA' } = A1 64 'd' 'a' 't' 'a' 41 AA
            let missing_off: [u8; 16] = [
                (ver << 3) | 2,
                0,
                0,
                8,
                0,
                1,
                seq,
                1,
                0xA1,
                0x64,
                b'd',
                b'a',
                b't',
                b'a',
                0x41,
                0xAA,
            ];
            assert!(matches!(
                decode_smp_request(&missing_off),
                Err(SmpWireError::MissingField)
            ));
            kani::cover!(true);
        }
    }

    /// Proves `encode_upload_response` and `encode_error_response` wire framing,
    /// exact capacity, and one-byte-short rejection across inline and u32 offsets.
    #[kani::proof]
    fn proof_smp_response_encoding_and_capacity() {
        let ver: u8 = if kani::any() { 0 } else { 1 };
        let seq: u8 = kani::any();
        let req = SmpHeader {
            ver,
            op: SmpOp::Write,
            flags: 0,
            len: 0,
            group: 1,
            seq,
            id: 1,
        };

        // Small inline offset (0..=23): 8 B header + 10 B CBOR = 18 B exact.
        let small_off: u8 = kani::any();
        kani::assume(small_off <= 23);
        let mut small_rsp = [0u8; 18];
        let Ok(sn) = encode_upload_response(&req, u32::from(small_off), None, &mut small_rsp)
        else {
            panic!("small upload response must fit in 18 bytes");
        };
        assert!(sn == 18);
        assert!(small_rsp[0] == ((ver << 3) | 3));
        assert!(u16::from_be_bytes([small_rsp[2], small_rsp[3]]) == 10);
        assert!(small_rsp[6] == seq);
        assert!(small_rsp[17] == small_off);
        let mut short_small = [0u8; 17];
        assert!(matches!(
            encode_upload_response(&req, u32::from(small_off), None, &mut short_small),
            Err(SmpWireError::BufferTooSmall)
        ));

        // Large u32 offset (> 65535): 8 B header + 14 B CBOR = 22 B exact.
        let big_off: u32 = kani::any();
        kani::assume(big_off > u32::from(u16::MAX));
        let mut big_rsp = [0u8; 22];
        let Ok(bn) = encode_upload_response(&req, big_off, None, &mut big_rsp) else {
            panic!("large upload response must fit in 22 bytes");
        };
        assert!(bn == 22);
        assert!(u16::from_be_bytes([big_rsp[2], big_rsp[3]]) == 14);
        assert!(big_rsp[17] == 0x1A); // CBOR uint32 prefix
        assert!(
            u32::from_be_bytes([big_rsp[18], big_rsp[19], big_rsp[20], big_rsp[21]]) == big_off
        );
        let mut short_big = [0u8; 21];
        assert!(matches!(
            encode_upload_response(&req, big_off, None, &mut short_big),
            Err(SmpWireError::BufferTooSmall)
        ));

        // Error response for all valid SmpErrorCode wire values: 8 B header + 5 B CBOR = 13 B.
        let rc_wire: u8 = kani::any();
        if let Some(rc) = SmpErrorCode::from_wire(rc_wire) {
            let mut err_rsp = [0u8; 13];
            let Ok(en) = encode_error_response(&req, rc, &mut err_rsp) else {
                panic!("error response must fit in 13 bytes");
            };
            assert!(en == 13);
            assert!(err_rsp[12] == rc_wire);
            let mut short_err = [0u8; 12];
            assert!(matches!(
                encode_error_response(&req, rc, &mut short_err),
                Err(SmpWireError::BufferTooSmall)
            ));
            kani::cover!(rc_wire == 10); // MGMT_ERR_EBUSY
            kani::cover!(rc_wire == 9); // MGMT_ERR_ECORRUPT
        } else {
            kani::cover!(rc_wire > 11);
        }

        kani::cover!(small_off == 0);
        kani::cover!(big_off == u32::MAX);
    }

    /// Proves `SmpReassembler` reconstructs arbitrary 2-way splits of a valid SMP
    /// packet and rejects oversized headers and trailing overflow chunks cleanly.
    #[kani::proof]
    fn proof_smp_reassembler_splits_and_rejections() {
        const CAP: usize = 24;
        // Fixed 12-byte valid SMP packet: 8-byte header (len = 4) + 4 payload bytes.
        let payload: [u8; 4] = kani::any();
        let mut pkt = [0u8; 12];
        pkt[0] = 0x0A; // ver = 1, op = Write (2)
        pkt[3] = 4; // len = 4
        pkt[5] = 1; // group = 1
        pkt[7] = 0; // id = 0
        pkt[8..12].copy_from_slice(&payload);

        let split: usize = kani::any();
        kani::assume(split <= 12);

        let mut rx = SmpReassembler::<CAP>::new();
        if split == 0 || split == 12 {
            assert!(rx.push_chunk(&pkt) == SmpReassemblyStatus::Complete(12));
            assert!(rx.as_slice() == &pkt);
            kani::cover!(split == 0);
        } else {
            assert!(rx.push_chunk(&pkt[..split]) == SmpReassemblyStatus::Incomplete);
            assert!(rx.push_chunk(&pkt[split..]) == SmpReassemblyStatus::Complete(12));
            assert!(rx.as_slice() == &pkt);
            kani::cover!(split < 8);
            kani::cover!(split >= 8);
        }

        // Oversized header (len = 20 => total 28 > CAP 24) must reject & reset.
        rx.reset();
        let oversized: [u8; 8] = [0x02, 0, 0, 20, 0, 1, 0, 1];
        assert!(rx.push_chunk(&oversized) == SmpReassemblyStatus::Invalid);
        assert!(!rx.is_active());

        // Overflow chunk (expected 12, push 8 then 5) must reject & reset.
        assert!(rx.push_chunk(&pkt[..8]) == SmpReassemblyStatus::Incomplete);
        let extra = [0u8; 5];
        assert!(rx.push_chunk(&extra) == SmpReassemblyStatus::Invalid);
        assert!(!rx.is_active());
    }
}
