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
    CborReader::new(payload).for_each_map_entry(|_key, r| r.skip_value())
}

fn decode_reset_payload(payload: &[u8]) -> Result<SmpResetRequest, SmpWireError> {
    let mut force = false;
    if payload.is_empty() {
        return Ok(SmpResetRequest { force });
    }
    CborReader::new(payload).for_each_map_entry(|key, r| {
        if key == b"force" {
            force = r.read_bool()?;
            Ok(())
        } else {
            r.skip_value()
        }
    })?;
    Ok(SmpResetRequest { force })
}

fn decode_erase_payload(payload: &[u8]) -> Result<SmpEraseRequest, SmpWireError> {
    let mut slot = 1u32;
    if payload.is_empty() {
        return Ok(SmpEraseRequest { slot });
    }
    CborReader::new(payload).for_each_map_entry(|key, r| {
        if key == b"slot" {
            slot = r.read_u32()?;
            Ok(())
        } else {
            r.skip_value()
        }
    })?;
    Ok(SmpEraseRequest { slot })
}

fn decode_state_write_payload(payload: &[u8]) -> Result<SmpStateWriteRequest<'_>, SmpWireError> {
    let mut confirm = false;
    let mut hash: Option<&[u8]> = None;
    if payload.is_empty() {
        return Ok(SmpStateWriteRequest { confirm, hash });
    }
    CborReader::new(payload).for_each_map_entry(|key, r| {
        if key == b"confirm" {
            confirm = r.read_bool()?;
            Ok(())
        } else if key == b"hash" {
            let b = r.read_bstr()?;
            if b.len() > SHA256_LEN {
                return Err(SmpWireError::InvalidField);
            }
            hash = Some(b);
            Ok(())
        } else {
            r.skip_value()
        }
    })?;
    Ok(SmpStateWriteRequest { confirm, hash })
}

fn decode_upload_payload(payload: &[u8]) -> Result<SmpUploadRequest<'_>, SmpWireError> {
    let mut image = 0u32;
    let mut off: Option<u32> = None;
    let mut data: Option<&[u8]> = None;
    let mut len: Option<u32> = None;
    let mut sha: Option<&[u8]> = None;
    let mut upgrade = false;
    let mut match_requested = false;

    CborReader::new(payload).for_each_map_entry(|key, r| {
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
        Ok(())
    })?;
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

    /// Decode a bounded CBOR map with an explicit `while` loop (zero iterators,
    /// preserving fast CBMC unwinding) and reject trailing bytes.
    fn for_each_map_entry<F>(&mut self, mut on_entry: F) -> Result<(), SmpWireError>
    where
        F: FnMut(&'a [u8], &mut Self) -> Result<(), SmpWireError>,
    {
        let count = self.read_map_header()?;
        let mut seen = 0usize;
        while !self.map_done(count, seen)? {
            if seen >= MAX_SMP_MAP_ENTRIES {
                return Err(SmpWireError::MalformedCbor);
            }
            let key = self.read_tstr_bytes()?;
            on_entry(key, self)?;
            seen += 1;
        }
        if !self.is_eof() {
            return Err(SmpWireError::MalformedCbor);
        }
        Ok(())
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
            let added = self.skip_one_item()?;
            remaining = remaining
                .checked_add(added)
                .ok_or(SmpWireError::MalformedCbor)?;
        }
        Ok(())
    }

    /// Consume one CBOR item header (and scalar/string payload) and return the
    /// number of child items that must still be skipped.
    fn skip_one_item(&mut self) -> Result<usize, SmpWireError> {
        let head = self.read_byte()?;
        let major = head >> 5;
        let ai = head & 0x1F;
        match major {
            CBOR_MAJOR_UINT | CBOR_MAJOR_NINT => {
                let _ = self.read_arg(ai)?;
                Ok(0)
            }
            CBOR_MAJOR_BSTR | CBOR_MAJOR_TSTR => {
                let n = self.read_arg(ai)?;
                let len = usize::try_from(n).map_err(|_| SmpWireError::MalformedCbor)?;
                let _ = self.read_slice(len)?;
                Ok(0)
            }
            CBOR_MAJOR_ARRAY => {
                let n = self.read_arg(ai)?;
                usize::try_from(n).map_err(|_| SmpWireError::MalformedCbor)
            }
            CBOR_MAJOR_MAP => {
                let n = self.read_arg(ai)?;
                let pairs = usize::try_from(n).map_err(|_| SmpWireError::MalformedCbor)?;
                pairs.checked_mul(2).ok_or(SmpWireError::MalformedCbor)
            }
            CBOR_MAJOR_SIMPLE => match ai {
                CBOR_SIMPLE_FALSE | CBOR_SIMPLE_TRUE | CBOR_SIMPLE_NULL | CBOR_SIMPLE_UNDEF => {
                    Ok(0)
                }
                _ => Err(SmpWireError::MalformedCbor),
            },
            _ => Err(SmpWireError::MalformedCbor),
        }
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
#[path = "smp_tests.rs"]
mod tests;

#[cfg(kani)]
#[path = "smp_kani_proofs.rs"]
mod kani_proofs;
