//! Wire framing for Unified Compressed BLE OTA over the OpenDisplay `0x2446` characteristic.
//!
//! Opcodes live in `0x00A0..=0x00A3` (outside OpenDisplay's `0x0001..=0x008F` command space)
//! and follow the same big-endian 2-byte command header + little-endian payload fields +
//! modulo-256 SACK bitmask convention used by `od-proto`'s Pipe transport.

use od_proto::wire::{WireReader, WireWriter};

use crate::sha256::SHA256_LEN;

/// Unified OTA protocol version.
pub const OTA_WIRE_VERSION: u8 = 1;

/// Start a Unified OTA session (`[0x00, 0xA0][total_len: u32 LE][sha256: 32B][flags: u8][target: u8]`).
pub const CMD_OTA_START: u16 = 0x00A0;
/// Stream a sequenced OTA data chunk (`[0x00, 0xA1][seq: u8][payload...]`).
pub const CMD_OTA_DATA: u16 = 0x00A1;
/// Verify SHA-256, mark staging slot boot-pending, and reboot (`[0x00, 0xA2]`).
pub const CMD_OTA_FINISH: u16 = 0x00A2;
/// Abort an in-progress OTA session (`[0x00, 0xA3]`).
pub const CMD_OTA_ABORT: u16 = 0x00A3;

/// Error response prefix byte (`[0xFF, op_lo, reason]`).
pub const RESP_OTA_ERR_PREFIX: u8 = 0xFF;

/// Flag bit 0: payload is compressed with 512 B-window RFC 1950 zlib (`CINFO <= 1`).
pub const OTA_FLAG_ZLIB: u8 = 0x01;

/// Wire target identifiers for cross-target flash protection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum OtaTarget {
    Nrf52840 = 1,
    Esp32C3 = 2,
    Esp32S3 = 3,
    Esp32C6 = 4,
    Nrf54L15 = 5,
}

impl OtaTarget {
    pub const fn from_wire(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Nrf52840),
            2 => Some(Self::Esp32C3),
            3 => Some(Self::Esp32S3),
            4 => Some(Self::Esp32C6),
            5 => Some(Self::Nrf54L15),
            _ => None,
        }
    }
}

/// Wire error reasons returned in `[0xFF, op_lo, reason]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum OtaErrorCode {
    Unsupported = 1,
    LowBattery = 2,
    ImageTooLarge = 3,
    TargetMismatch = 4,
    Busy = 5,
    FlashError = 6,
    BadState = 7,
    DecompressError = 8,
    HashMismatch = 9,
    LengthMismatch = 10,
}

impl OtaErrorCode {
    pub const fn from_wire(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Unsupported),
            2 => Some(Self::LowBattery),
            3 => Some(Self::ImageTooLarge),
            4 => Some(Self::TargetMismatch),
            5 => Some(Self::Busy),
            6 => Some(Self::FlashError),
            7 => Some(Self::BadState),
            8 => Some(Self::DecompressError),
            9 => Some(Self::HashMismatch),
            10 => Some(Self::LengthMismatch),
            _ => None,
        }
    }
}

/// Parameters sent in `CMD_OTA_START` (`0x00A0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OtaStartRequest {
    pub total_len: u32,
    pub sha256: [u8; SHA256_LEN],
    pub flags: u8,
    pub target: OtaTarget,
}

impl OtaStartRequest {
    pub const fn is_zlib(&self) -> bool {
        (self.flags & OTA_FLAG_ZLIB) != 0
    }
}

/// Negotiated limits returned by the device in response to `CMD_OTA_START`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OtaReadyReply {
    pub version: u8,
    pub max_window: u8,
    pub max_ack_every: u8,
    pub max_frame: u16,
    pub slot_size: u32,
    pub flags: u8,
}

/// SACK reply returned by the device for `CMD_OTA_DATA` (`0x00A1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OtaDataAck {
    pub highest_seq: u8,
    pub ack_mask: u32,
}

/// Decoded host → device OTA command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtaCommand<'a> {
    Start(OtaStartRequest),
    Data { seq: u8, payload: &'a [u8] },
    Finish,
    Abort,
}

/// Decoded device → host OTA reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtaReply {
    Ready(OtaReadyReply),
    DataAck(OtaDataAck),
    FinishOk,
    AbortOk,
    Error { op_lo: u8, code: OtaErrorCode },
}

/// Wire framing error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireError {
    TooShort,
    BufferTooSmall,
    UnknownOpcode,
    InvalidField,
}

/// Returns `true` if `frame` starts with a Unified OTA command opcode (`0x00A0..=0x00A3`).
pub fn is_ota_command_frame(frame: &[u8]) -> bool {
    if frame.len() < 2 {
        return false;
    }
    let op = u16::from_be_bytes([frame[0], frame[1]]);
    matches!(
        op,
        CMD_OTA_START | CMD_OTA_DATA | CMD_OTA_FINISH | CMD_OTA_ABORT
    )
}

/// Returns `true` if `frame` is a Unified OTA reply (`0x00A0..=0x00A3` or `0xFFA0..=0xFFA3`).
pub fn is_ota_reply_frame(frame: &[u8]) -> bool {
    if frame.len() < 2 {
        return false;
    }
    matches!(frame[0], 0x00 | RESP_OTA_ERR_PREFIX) && (0xA0..=0xA3).contains(&frame[1])
}

pub fn encode_start(req: &OtaStartRequest, out: &mut [u8]) -> Result<usize, WireError> {
    let mut w = WireWriter::new(out);
    w.u16_be(CMD_OTA_START)
        .map_err(|_| WireError::BufferTooSmall)?;
    w.u32_le(req.total_len)
        .map_err(|_| WireError::BufferTooSmall)?;
    w.write(&req.sha256)
        .map_err(|_| WireError::BufferTooSmall)?;
    w.u8(req.flags).map_err(|_| WireError::BufferTooSmall)?;
    w.u8(req.target as u8)
        .map_err(|_| WireError::BufferTooSmall)?;
    Ok(w.written().len())
}

pub fn encode_data(seq: u8, payload: &[u8], out: &mut [u8]) -> Result<usize, WireError> {
    let mut w = WireWriter::new(out);
    w.u16_be(CMD_OTA_DATA)
        .map_err(|_| WireError::BufferTooSmall)?;
    w.u8(seq).map_err(|_| WireError::BufferTooSmall)?;
    w.write(payload).map_err(|_| WireError::BufferTooSmall)?;
    Ok(w.written().len())
}

pub fn encode_finish(out: &mut [u8]) -> Result<usize, WireError> {
    let mut w = WireWriter::new(out);
    w.u16_be(CMD_OTA_FINISH)
        .map_err(|_| WireError::BufferTooSmall)?;
    Ok(w.written().len())
}

pub fn encode_abort(out: &mut [u8]) -> Result<usize, WireError> {
    let mut w = WireWriter::new(out);
    w.u16_be(CMD_OTA_ABORT)
        .map_err(|_| WireError::BufferTooSmall)?;
    Ok(w.written().len())
}

pub fn decode_command(frame: &[u8]) -> Result<OtaCommand<'_>, WireError> {
    let mut r = WireReader::new(frame);
    let op = r.u16_be().map_err(|_| WireError::TooShort)?;
    match op {
        CMD_OTA_START => {
            let total_len = r.u32_le().map_err(|_| WireError::TooShort)?;
            let sha_slice = r.take(SHA256_LEN).map_err(|_| WireError::TooShort)?;
            let mut sha256 = [0u8; SHA256_LEN];
            sha256.copy_from_slice(sha_slice);
            let flags = r.u8().map_err(|_| WireError::TooShort)?;
            let target_wire = r.u8().map_err(|_| WireError::TooShort)?;
            let target = OtaTarget::from_wire(target_wire).ok_or(WireError::InvalidField)?;
            Ok(OtaCommand::Start(OtaStartRequest {
                total_len,
                sha256,
                flags,
                target,
            }))
        }
        CMD_OTA_DATA => {
            let seq = r.u8().map_err(|_| WireError::TooShort)?;
            let payload = r.remaining();
            Ok(OtaCommand::Data { seq, payload })
        }
        CMD_OTA_FINISH => Ok(OtaCommand::Finish),
        CMD_OTA_ABORT => Ok(OtaCommand::Abort),
        _ => Err(WireError::UnknownOpcode),
    }
}

pub fn encode_ready_reply(reply: &OtaReadyReply, out: &mut [u8]) -> Result<usize, WireError> {
    let mut w = WireWriter::new(out);
    w.u16_be(CMD_OTA_START)
        .map_err(|_| WireError::BufferTooSmall)?;
    w.u8(reply.version).map_err(|_| WireError::BufferTooSmall)?;
    w.u8(reply.max_window)
        .map_err(|_| WireError::BufferTooSmall)?;
    w.u8(reply.max_ack_every)
        .map_err(|_| WireError::BufferTooSmall)?;
    w.u16_le(reply.max_frame)
        .map_err(|_| WireError::BufferTooSmall)?;
    w.u32_le(reply.slot_size)
        .map_err(|_| WireError::BufferTooSmall)?;
    w.u8(reply.flags).map_err(|_| WireError::BufferTooSmall)?;
    Ok(w.written().len())
}

pub fn encode_data_ack(ack: &OtaDataAck, out: &mut [u8]) -> Result<usize, WireError> {
    let mut w = WireWriter::new(out);
    w.u16_be(CMD_OTA_DATA)
        .map_err(|_| WireError::BufferTooSmall)?;
    w.u8(ack.highest_seq)
        .map_err(|_| WireError::BufferTooSmall)?;
    w.u32_le(ack.ack_mask)
        .map_err(|_| WireError::BufferTooSmall)?;
    Ok(w.written().len())
}

pub fn encode_finish_ok(out: &mut [u8]) -> Result<usize, WireError> {
    encode_finish(out)
}

pub fn encode_abort_ok(out: &mut [u8]) -> Result<usize, WireError> {
    encode_abort(out)
}

pub fn encode_error_reply(
    op_lo: u8,
    code: OtaErrorCode,
    out: &mut [u8],
) -> Result<usize, WireError> {
    let mut w = WireWriter::new(out);
    w.u8(RESP_OTA_ERR_PREFIX)
        .map_err(|_| WireError::BufferTooSmall)?;
    w.u8(op_lo).map_err(|_| WireError::BufferTooSmall)?;
    w.u8(code as u8).map_err(|_| WireError::BufferTooSmall)?;
    Ok(w.written().len())
}

pub fn decode_reply(frame: &[u8]) -> Result<OtaReply, WireError> {
    let mut r = WireReader::new(frame);
    let b0 = r.u8().map_err(|_| WireError::TooShort)?;
    let b1 = r.u8().map_err(|_| WireError::TooShort)?;
    if b0 == RESP_OTA_ERR_PREFIX {
        let code_wire = r.u8().map_err(|_| WireError::TooShort)?;
        let code = OtaErrorCode::from_wire(code_wire).ok_or(WireError::InvalidField)?;
        return Ok(OtaReply::Error { op_lo: b1, code });
    }
    let op = u16::from_be_bytes([b0, b1]);
    match op {
        CMD_OTA_START => {
            let version = r.u8().map_err(|_| WireError::TooShort)?;
            let max_window = r.u8().map_err(|_| WireError::TooShort)?;
            let max_ack_every = r.u8().map_err(|_| WireError::TooShort)?;
            let max_frame = r.u16_le().map_err(|_| WireError::TooShort)?;
            let slot_size = r.u32_le().map_err(|_| WireError::TooShort)?;
            let flags = r.u8().map_err(|_| WireError::TooShort)?;
            Ok(OtaReply::Ready(OtaReadyReply {
                version,
                max_window,
                max_ack_every,
                max_frame,
                slot_size,
                flags,
            }))
        }
        CMD_OTA_DATA => {
            let highest_seq = r.u8().map_err(|_| WireError::TooShort)?;
            let ack_mask = r.u32_le().map_err(|_| WireError::TooShort)?;
            Ok(OtaReply::DataAck(OtaDataAck {
                highest_seq,
                ack_mask,
            }))
        }
        CMD_OTA_FINISH => Ok(OtaReply::FinishOk),
        CMD_OTA_ABORT => Ok(OtaReply::AbortOk),
        _ => Err(WireError::UnknownOpcode),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_and_reply_round_trips() {
        let mut buf = [0u8; 64];
        let req = OtaStartRequest {
            total_len: 392_104,
            sha256: [0xAB; 32],
            flags: OTA_FLAG_ZLIB,
            target: OtaTarget::Nrf52840,
        };
        let n = encode_start(&req, &mut buf).unwrap();
        assert_eq!(n, 40);
        assert!(is_ota_command_frame(&buf[..n]));
        assert_eq!(decode_command(&buf[..n]).unwrap(), OtaCommand::Start(req));

        let n = encode_data(7, b"hello", &mut buf).unwrap();
        assert_eq!(
            decode_command(&buf[..n]).unwrap(),
            OtaCommand::Data {
                seq: 7,
                payload: b"hello"
            }
        );

        let ready = OtaReadyReply {
            version: OTA_WIRE_VERSION,
            max_window: 16,
            max_ack_every: 4,
            max_frame: 240,
            slot_size: 442_368,
            flags: OTA_FLAG_ZLIB,
        };
        let n = encode_ready_reply(&ready, &mut buf).unwrap();
        assert_eq!(n, 12);
        assert!(is_ota_reply_frame(&buf[..n]));
        assert_eq!(decode_reply(&buf[..n]).unwrap(), OtaReply::Ready(ready));

        let ack = OtaDataAck {
            highest_seq: 42,
            ack_mask: 0x0000_FFFF,
        };
        let n = encode_data_ack(&ack, &mut buf).unwrap();
        assert_eq!(n, 7);
        assert_eq!(decode_reply(&buf[..n]).unwrap(), OtaReply::DataAck(ack));

        let n = encode_error_reply(0xA2, OtaErrorCode::HashMismatch, &mut buf).unwrap();
        assert!(is_ota_reply_frame(&buf[..n]));
        assert_eq!(
            decode_reply(&buf[..n]).unwrap(),
            OtaReply::Error {
                op_lo: 0xA2,
                code: OtaErrorCode::HashMismatch
            }
        );
    }
}
