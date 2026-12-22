//! Context-aware decoding of plaintext device notifications.
use crate::config_read::{FIRST_DATA_LEN, MIN_CONFIG_ENVELOPE_LEN, NEXT_DATA_LEN};
use crate::direct::PartialNack;
use crate::generated::wire_constants::{self as wire, CommandOpcode};
use crate::identity::DeviceIdentity;
use crate::pipe::{PipeStartNack, PIPE_MIN_WINDOW};
use crate::wire::WireWriter;

// An ACK envelope with this single status byte signals an integrity failure.
const INTEGRITY_FAILURE: u8 = 0xff;
// A NACK envelope uses the same byte as AUTH_REQUIRED for an oversized frame.
const FRAME_TOO_LARGE: u8 = 0xfe;
// AUTH challenge reply nonce length from the protocol header's authentication envelope.
const AUTH_NONCE_LEN: usize = 16;
const AUTH_DEVICE_ID_LEN: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionPhase {
    Reply,
    AuthChallenge,
    AuthProof,
    Refresh,
    FinalDirectData,
    PipeEnd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    Truncated,
    InvalidFrame,
    UnexpectedResponse,
    ReplayCounter,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Response<'a> {
    Ack {
        opcode: CommandOpcode,
        data: &'a [u8],
    },
    Nack {
        opcode: CommandOpcode,
        data: &'a [u8],
    },
    AuthRequired {
        opcode: CommandOpcode,
    },
    IntegrityFailure {
        opcode: CommandOpcode,
    },
    AmbiguousGateOrAck {
        opcode: CommandOpcode,
        value: u8,
    },
    AuthChallenge {
        nonce: &'a [u8; AUTH_NONCE_LEN],
        device_id: &'a [u8; AUTH_DEVICE_ID_LEN],
    },
    AuthProof {
        server_proof: &'a [u8; AUTH_NONCE_LEN],
    },
    AuthStatus(u8),
    RefreshSuccess,
    RefreshTimeout,
    DirectEndAck,
    PipeDataAck {
        highest: u8,
        mask: u32,
    },
}

pub struct ResponseDecoder;

impl ResponseDecoder {
    pub fn decode(
        expected: CommandOpcode,
        phase: SessionPhase,
        frame: &[u8],
    ) -> Result<Response<'_>, DecodeError> {
        let (&status, rest) = frame.split_first().ok_or(DecodeError::Truncated)?;
        let (&echo, data) = rest.split_first().ok_or(DecodeError::Truncated)?;
        if expected.0 > u16::from(u8::MAX) {
            return Err(DecodeError::UnexpectedResponse);
        }
        // The same 0x73 echo can acknowledge a command or report a refresh.
        if u32::from(status) == wire::RESP_ACK && phase == SessionPhase::Refresh {
            if !data.is_empty() {
                return Err(DecodeError::UnexpectedResponse);
            }
            if u32::from(echo) == wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS {
                return Ok(Response::RefreshSuccess);
            }
            if u32::from(echo) == wire::RESP_DIRECT_WRITE_REFRESH_TIMEOUT {
                return Ok(Response::RefreshTimeout);
            }
            if u32::from(echo) == wire::RESP_DIRECT_WRITE_END_ACK
                && expected.0 == wire::CMD_DIRECT_WRITE_END as u16
            {
                return Ok(Response::DirectEndAck);
            }
            return Err(DecodeError::UnexpectedResponse);
        }
        if u32::from(status) == wire::RESP_ACK
            && phase == SessionPhase::FinalDirectData
            && u32::from(echo) == wire::RESP_DIRECT_WRITE_END_ACK
            && data.is_empty()
        {
            return Ok(Response::DirectEndAck);
        }
        if u32::from(echo) == wire::CMD_PIPE_WRITE_DATA
            && ((phase == SessionPhase::PipeEnd && expected.0 == wire::CMD_PIPE_WRITE_END as u16)
                || (phase == SessionPhase::Reply && expected.0 == wire::CMD_PIPE_WRITE_DATA as u16))
        {
            let pipe_opcode = CommandOpcode(wire::CMD_PIPE_WRITE_DATA as u16);
            let status_value = u32::from(status);
            if (status_value == wire::RESP_AUTH_REQUIRED && data.is_empty())
                || (status_value == wire::RESP_ACK && data == [wire::RESP_AUTH_REQUIRED as u8])
            {
                return Ok(Response::AuthRequired {
                    opcode: pipe_opcode,
                });
            }
            if status_value == wire::RESP_ACK && data == [INTEGRITY_FAILURE] {
                return Ok(Response::IntegrityFailure {
                    opcode: pipe_opcode,
                });
            }
            if status_value == wire::RESP_NACK
                && (data.is_empty()
                    || (data.len() == 1
                        && ((u32::from(data[0]) >= wire::OD_SEC_NACK_RECORD
                            && u32::from(data[0]) <= wire::OD_SEC_NACK_INTEGRITY)
                            || u32::from(data[0]) == wire::OD_GATE_CLAIM_MODE
                            || data[0] == FRAME_TOO_LARGE)))
            {
                return Ok(Response::Nack {
                    opcode: pipe_opcode,
                    data,
                });
            }
            if status_value == wire::RESP_ACK && data.len() == 5 {
                return Ok(Response::PipeDataAck {
                    highest: data[0],
                    mask: u32::from_le_bytes([data[1], data[2], data[3], data[4]]),
                });
            }
            if status_value == wire::RESP_NACK && data.len() == 6 {
                return Ok(Response::Nack {
                    opcode: pipe_opcode,
                    data,
                });
            }
            return Err(DecodeError::InvalidFrame);
        }
        if u16::from(echo) != expected.0 {
            return Err(DecodeError::UnexpectedResponse);
        }
        match u32::from(status) {
            wire::RESP_AUTH_REQUIRED if data.is_empty() => {
                Ok(Response::AuthRequired { opcode: expected })
            }
            wire::RESP_NACK => Ok(Response::Nack {
                opcode: expected,
                data,
            }),
            wire::RESP_ACK => {
                if expected.0 == wire::CMD_AUTHENTICATE as u16 {
                    return match (phase, data) {
                        (SessionPhase::AuthChallenge, [status, challenge @ ..])
                            if u32::from(*status) == wire::AUTH_STATUS_CHALLENGE
                                && challenge.len() == AUTH_NONCE_LEN + AUTH_DEVICE_ID_LEN =>
                        {
                            let (nonce, device_id) = challenge.split_at(AUTH_NONCE_LEN);
                            Ok(Response::AuthChallenge {
                                nonce: nonce.try_into().map_err(|_| DecodeError::InvalidFrame)?,
                                device_id: device_id
                                    .try_into()
                                    .map_err(|_| DecodeError::InvalidFrame)?,
                            })
                        }
                        (SessionPhase::AuthChallenge, [status])
                            if u32::from(*status) != wire::AUTH_STATUS_CHALLENGE =>
                        {
                            Ok(Response::AuthStatus(*status))
                        }
                        (SessionPhase::AuthProof, [status, proof @ ..])
                            if u32::from(*status) == wire::AUTH_STATUS_SUCCESS
                                && proof.len() == AUTH_NONCE_LEN =>
                        {
                            Ok(Response::AuthProof {
                                server_proof: proof
                                    .try_into()
                                    .map_err(|_| DecodeError::InvalidFrame)?,
                            })
                        }
                        (SessionPhase::AuthProof, [status]) => Ok(Response::AuthStatus(*status)),
                        _ => Err(DecodeError::InvalidFrame),
                    };
                }
                match data {
                    [value]
                        if (*value == wire::RESP_AUTH_REQUIRED as u8
                            || *value == INTEGRITY_FAILURE)
                            && (expected.0 == wire::CMD_ACTION_FIRE as u16
                                || (expected.0 == wire::CMD_FLASH_ERASE as u16
                                    && *value == INTEGRITY_FAILURE)) =>
                    {
                        return Ok(Response::AmbiguousGateOrAck {
                            opcode: expected,
                            value: *value,
                        });
                    }
                    [value] if u32::from(*value) == wire::RESP_AUTH_REQUIRED => {
                        return Ok(Response::AuthRequired { opcode: expected })
                    }
                    [INTEGRITY_FAILURE] => {
                        return Ok(Response::IntegrityFailure { opcode: expected })
                    }
                    _ => {}
                }
                Ok(Response::Ack {
                    opcode: expected,
                    data,
                })
            }
            _ => Err(DecodeError::InvalidFrame),
        }
    }
}

/// Error returned when encoding a device-to-host response frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodeError {
    BufferTooShort,
    InvalidOpcode,
    InvalidParameter,
}

/// Parameters for `RESP_ACK` + `CMD_PIPE_WRITE_START`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PipeStartAck {
    pub max_window: u8,
    pub max_ack_every: u8,
    pub max_frame: u16,
    pub resp_flags: u8,
}

/// Parameters for one `CMD_CONFIG_READ` response chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfigReadChunk<'a> {
    pub chunk_index: u16,
    /// Required on `chunk_index == 0` (`Some(0)` for `NoConfig`, `Some(t >= 5)` otherwise);
    /// must be `None` for `chunk_index > 0`.
    pub total_len: Option<u16>,
    pub data: &'a [u8],
}

/// Stateless, preflight-checked encoder for plaintext device-to-host response frames.
/// Every method validates parameters and `out` capacity before writing any byte.
pub struct ResponseEncoder;

impl ResponseEncoder {
    /// Encode `[RESP_ACK, opcode, data...]`.
    pub fn encode_ack(
        opcode: CommandOpcode,
        data: &[u8],
        out: &mut [u8],
    ) -> Result<usize, EncodeError> {
        encode_envelope(wire::RESP_ACK as u8, opcode, data, out)
    }

    /// Encode `[RESP_NACK, opcode, data...]`.
    pub fn encode_nack(
        opcode: CommandOpcode,
        data: &[u8],
        out: &mut [u8],
    ) -> Result<usize, EncodeError> {
        encode_envelope(wire::RESP_NACK as u8, opcode, data, out)
    }

    /// Encode `[RESP_AUTH_REQUIRED, opcode]`.
    pub fn encode_auth_required(
        opcode: CommandOpcode,
        out: &mut [u8],
    ) -> Result<usize, EncodeError> {
        encode_envelope(wire::RESP_AUTH_REQUIRED as u8, opcode, &[], out)
    }

    /// Encode `CMD_PIPE_WRITE_START` ACK (`[RESP_ACK, 0x80, PIPE_VERSION, max_window, max_ack_every, max_frame_le:2, resp_flags]`).
    pub fn encode_pipe_start_ack(ack: PipeStartAck, out: &mut [u8]) -> Result<usize, EncodeError> {
        const PIPE_START_ACK_ALLOWED_FLAGS: u8 =
            (wire::PIPE_RESP_FLAG_SELECTIVE_REPEAT | wire::PIPE_RESP_FLAG_PARTIAL_ACCEPTED) as u8;
        if !(PIPE_MIN_WINDOW..=wire::PIPE_ACK_MASK_BITS as u8).contains(&ack.max_window)
            || !(PIPE_MIN_WINDOW..=ack.max_window).contains(&ack.max_ack_every)
            || ack.max_frame <= wire::PIPE_FRAME_OVERHEAD as u16
            || ack.max_frame > crate::pipe::PIPE_MAX_FRAME_IP
            || (ack.resp_flags & !PIPE_START_ACK_ALLOWED_FLAGS) != 0
        {
            return Err(EncodeError::InvalidParameter);
        }
        const NEEDED: usize = 8;
        let slot = out.get_mut(..NEEDED).ok_or(EncodeError::BufferTooShort)?;
        let mut w = WireWriter::new(slot);
        w.u8(wire::RESP_ACK as u8)
            .map_err(|_| EncodeError::BufferTooShort)?;
        w.u8(wire::CMD_PIPE_WRITE_START as u8)
            .map_err(|_| EncodeError::BufferTooShort)?;
        w.u8(wire::PIPE_VERSION as u8)
            .map_err(|_| EncodeError::BufferTooShort)?;
        w.u8(ack.max_window)
            .map_err(|_| EncodeError::BufferTooShort)?;
        w.u8(ack.max_ack_every)
            .map_err(|_| EncodeError::BufferTooShort)?;
        w.u16_le(ack.max_frame)
            .map_err(|_| EncodeError::BufferTooShort)?;
        w.u8(ack.resp_flags)
            .map_err(|_| EncodeError::BufferTooShort)?;
        Ok(NEEDED)
    }

    /// Encode `CMD_PIPE_WRITE_START` NACK (`[RESP_NACK, 0x80, reason, 0]`).
    pub fn encode_pipe_start_nack(
        nack: PipeStartNack,
        out: &mut [u8],
    ) -> Result<usize, EncodeError> {
        encode_envelope(
            wire::RESP_NACK as u8,
            CommandOpcode(wire::CMD_PIPE_WRITE_START as u16),
            &[nack.to_wire(), 0],
            out,
        )
    }

    /// Encode `CMD_PIPE_WRITE_DATA` SACK (`[RESP_ACK, 0x81, highest, mask_le:4]`).
    pub fn encode_pipe_data_ack(
        highest: u8,
        mask: u32,
        out: &mut [u8],
    ) -> Result<usize, EncodeError> {
        const NEEDED: usize = 7;
        let slot = out.get_mut(..NEEDED).ok_or(EncodeError::BufferTooShort)?;
        let mut w = WireWriter::new(slot);
        w.u8(wire::RESP_ACK as u8)
            .map_err(|_| EncodeError::BufferTooShort)?;
        w.u8(wire::CMD_PIPE_WRITE_DATA as u8)
            .map_err(|_| EncodeError::BufferTooShort)?;
        w.u8(highest).map_err(|_| EncodeError::BufferTooShort)?;
        w.u32_le(mask).map_err(|_| EncodeError::BufferTooShort)?;
        Ok(NEEDED)
    }

    /// Encode `CMD_PIPE_WRITE_END` ACK (`[RESP_ACK, 0x82]`).
    pub fn encode_pipe_end_ack(out: &mut [u8]) -> Result<usize, EncodeError> {
        encode_envelope(
            wire::RESP_ACK as u8,
            CommandOpcode(wire::CMD_PIPE_WRITE_END as u16),
            &[],
            out,
        )
    }

    /// Encode `CMD_PARTIAL_WRITE_START` NACK (`[RESP_NACK, 0x76, reason]`).
    pub fn encode_partial_start_nack(
        nack: PartialNack,
        out: &mut [u8],
    ) -> Result<usize, EncodeError> {
        encode_envelope(
            wire::RESP_NACK as u8,
            CommandOpcode(wire::CMD_PARTIAL_WRITE_START as u16),
            &[nack.to_wire()],
            out,
        )
    }

    /// Encode `CMD_DRIVE_WRITE_START` ACK (`[RESP_ACK, 0x85, mode, passes, temp_c]`).
    pub fn encode_drive_start_ack(
        mode: u8,
        passes: u8,
        temp_c: i8,
        out: &mut [u8],
    ) -> Result<usize, EncodeError> {
        encode_envelope(
            wire::RESP_ACK as u8,
            CommandOpcode(wire::CMD_DRIVE_WRITE_START as u16),
            &[mode, passes, temp_c as u8],
            out,
        )
    }

    /// Encode `CMD_DRIVE_WRITE_START` NACK (`[RESP_NACK, 0x85, err, mode]`).
    pub fn encode_drive_start_nack(
        err: u8,
        mode: u8,
        out: &mut [u8],
    ) -> Result<usize, EncodeError> {
        encode_envelope(
            wire::RESP_NACK as u8,
            CommandOpcode(wire::CMD_DRIVE_WRITE_START as u16),
            &[err, mode],
            out,
        )
    }

    /// Encode refresh success (`[RESP_ACK, RESP_DIRECT_WRITE_REFRESH_SUCCESS]`).
    pub fn encode_refresh_success(out: &mut [u8]) -> Result<usize, EncodeError> {
        encode_envelope(
            wire::RESP_ACK as u8,
            CommandOpcode(wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u16),
            &[],
            out,
        )
    }

    /// Encode refresh timeout (`[RESP_ACK, RESP_DIRECT_WRITE_REFRESH_TIMEOUT]`).
    pub fn encode_refresh_timeout(out: &mut [u8]) -> Result<usize, EncodeError> {
        encode_envelope(
            wire::RESP_ACK as u8,
            CommandOpcode(wire::RESP_DIRECT_WRITE_REFRESH_TIMEOUT as u16),
            &[],
            out,
        )
    }

    /// Encode one `CMD_CONFIG_READ` chunk frame (`[RESP_ACK, 0x40, chunk_idx_le:2, (total_le:2)?, data...]`).
    pub fn encode_config_read_chunk(
        chunk: ConfigReadChunk<'_>,
        out: &mut [u8],
    ) -> Result<usize, EncodeError> {
        let needed = if chunk.chunk_index == 0 {
            let Some(total) = chunk.total_len else {
                return Err(EncodeError::InvalidParameter);
            };
            if total == 0 {
                if !chunk.data.is_empty() {
                    return Err(EncodeError::InvalidParameter);
                }
            } else if usize::from(total) < MIN_CONFIG_ENVELOPE_LEN
                || chunk.data.is_empty()
                || chunk.data.len() > FIRST_DATA_LEN
                || chunk.data.len() > usize::from(total)
            {
                return Err(EncodeError::InvalidParameter);
            }
            6 + chunk.data.len()
        } else {
            if chunk.total_len.is_some()
                || chunk.data.is_empty()
                || chunk.data.len() > NEXT_DATA_LEN
            {
                return Err(EncodeError::InvalidParameter);
            }
            4 + chunk.data.len()
        };

        let slot = out.get_mut(..needed).ok_or(EncodeError::BufferTooShort)?;
        let mut w = WireWriter::new(slot);
        w.u8(wire::RESP_ACK as u8)
            .map_err(|_| EncodeError::BufferTooShort)?;
        w.u8(wire::CMD_CONFIG_READ as u8)
            .map_err(|_| EncodeError::BufferTooShort)?;
        w.u16_le(chunk.chunk_index)
            .map_err(|_| EncodeError::BufferTooShort)?;
        if let Some(total) = chunk.total_len {
            w.u16_le(total).map_err(|_| EncodeError::BufferTooShort)?;
        }
        w.write(chunk.data)
            .map_err(|_| EncodeError::BufferTooShort)?;
        Ok(needed)
    }

    /// Encode a `CMD_READ_IDENT` reply (`[RESP_ACK, 0x46, protocol_minor, target, count, displays..., tail...]`).
    pub fn encode_read_ident(
        ident: &DeviceIdentity<'_>,
        out: &mut [u8],
    ) -> Result<usize, EncodeError> {
        let target_wire = ident.target.to_wire();
        let canonical_target = crate::identity::FirmwareTarget::from(target_wire);
        if canonical_target != ident.target {
            return Err(EncodeError::InvalidParameter);
        }
        let displays = ident.displays();
        let count_u8 = u8::try_from(displays.len()).map_err(|_| EncodeError::InvalidParameter)?;
        // 2B envelope + 3B header + 7B per display
        let mut needed = 5usize
            .checked_add(displays.len().saturating_mul(7))
            .ok_or(EncodeError::InvalidParameter)?;
        if let Some(tail) = ident.tail {
            // 6B fixed tail (flags, max_config_le, max_seq_steps_le, escapes)
            needed = needed.checked_add(6).ok_or(EncodeError::InvalidParameter)?;
            if let Some(board) = tail.board {
                if board.is_empty()
                    || board.len() > wire::OD_IDENT_BOARD_MAX as usize
                    || canonical_target == crate::identity::FirmwareTarget::ThirdParty
                    || !board.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-')
                    })
                {
                    return Err(EncodeError::InvalidParameter);
                }
                needed = needed
                    .checked_add(1 + board.len())
                    .ok_or(EncodeError::InvalidParameter)?;
            } else if !tail.extra.is_empty() {
                needed = needed.checked_add(1).ok_or(EncodeError::InvalidParameter)?;
            }
            needed = needed
                .checked_add(tail.extra.len())
                .ok_or(EncodeError::InvalidParameter)?;
        }

        let slot = out.get_mut(..needed).ok_or(EncodeError::BufferTooShort)?;
        let mut w = WireWriter::new(slot);
        w.u8(wire::RESP_ACK as u8)
            .map_err(|_| EncodeError::BufferTooShort)?;
        w.u8(wire::CMD_READ_IDENT as u8)
            .map_err(|_| EncodeError::BufferTooShort)?;
        w.u8(ident.protocol_minor)
            .map_err(|_| EncodeError::BufferTooShort)?;
        w.u8(target_wire).map_err(|_| EncodeError::BufferTooShort)?;
        w.u8(count_u8).map_err(|_| EncodeError::BufferTooShort)?;
        for d in displays {
            w.u16_le(d.panel_ic_type)
                .map_err(|_| EncodeError::BufferTooShort)?;
            w.u16_le(d.pixel_width)
                .map_err(|_| EncodeError::BufferTooShort)?;
            w.u16_le(d.pixel_height)
                .map_err(|_| EncodeError::BufferTooShort)?;
            w.u8(d.color_scheme)
                .map_err(|_| EncodeError::BufferTooShort)?;
        }
        if let Some(tail) = ident.tail {
            w.u8(tail.flags).map_err(|_| EncodeError::BufferTooShort)?;
            w.u16_le(tail.max_config)
                .map_err(|_| EncodeError::BufferTooShort)?;
            w.u16_le(tail.max_seq_steps)
                .map_err(|_| EncodeError::BufferTooShort)?;
            w.u8(tail.escapes)
                .map_err(|_| EncodeError::BufferTooShort)?;
            if let Some(board) = tail.board {
                w.u8(board.len() as u8)
                    .map_err(|_| EncodeError::BufferTooShort)?;
                w.write(board.as_bytes())
                    .map_err(|_| EncodeError::BufferTooShort)?;
            } else if !tail.extra.is_empty() {
                w.u8(0).map_err(|_| EncodeError::BufferTooShort)?;
            }
            w.write(tail.extra)
                .map_err(|_| EncodeError::BufferTooShort)?;
        }
        Ok(needed)
    }
}

fn encode_envelope(
    status: u8,
    opcode: CommandOpcode,
    data: &[u8],
    out: &mut [u8],
) -> Result<usize, EncodeError> {
    let op_byte = u8::try_from(opcode.0).map_err(|_| EncodeError::InvalidOpcode)?;
    let needed = 2usize
        .checked_add(data.len())
        .ok_or(EncodeError::InvalidParameter)?;
    let slot = out.get_mut(..needed).ok_or(EncodeError::BufferTooShort)?;
    let mut w = WireWriter::new(slot);
    w.u8(status).map_err(|_| EncodeError::BufferTooShort)?;
    w.u8(op_byte).map_err(|_| EncodeError::BufferTooShort)?;
    w.write(data).map_err(|_| EncodeError::BufferTooShort)?;
    Ok(needed)
}

#[cfg(kani)]
mod kani_proofs {
    use super::{
        ConfigReadChunk, EncodeError, PipeStartAck, Response, ResponseDecoder, ResponseEncoder,
        SessionPhase,
    };
    use crate::generated::wire_constants::CommandOpcode;

    #[kani::proof]
    #[kani::unwind(12)]
    fn proof_response_encoder_pipe_start_ack() {
        let max_window: u8 = kani::any();
        let max_ack_every: u8 = kani::any();
        let max_frame: u16 = kani::any();
        let resp_flags: u8 = kani::any();

        // Independent wire rules: window/ack in 1..=32 (ack <= window),
        // max_frame in 4..=600 (PIPE_MAX_FRAME_IP), resp_flags in 0x00..=0x03.
        let valid = (1..=32u8).contains(&max_window)
            && (1..=max_window).contains(&max_ack_every)
            && max_frame > 3
            && max_frame <= 600
            && resp_flags <= 0x03;

        let ack = PipeStartAck {
            max_window,
            max_ack_every,
            max_frame,
            resp_flags,
        };
        let mut short = [0xAAu8; 7];
        let mut oversized = [0x5Au8; 10];
        if !valid {
            assert_eq!(
                ResponseEncoder::encode_pipe_start_ack(ack, &mut oversized),
                Err(EncodeError::InvalidParameter)
            );
            assert_eq!(oversized, [0x5Au8; 10]);
            kani::cover!((resp_flags & !0x03) != 0);
        } else {
            assert_eq!(
                ResponseEncoder::encode_pipe_start_ack(ack, &mut short),
                Err(EncodeError::BufferTooShort)
            );
            assert_eq!(short, [0xAAu8; 7]);

            let written = ResponseEncoder::encode_pipe_start_ack(ack, &mut oversized).unwrap();
            assert_eq!(written, 8);
            assert_eq!(oversized[0], 0x00);
            assert_eq!(oversized[1], 0x80);
            assert_eq!(oversized[2], 0x01);
            assert_eq!(oversized[3], max_window);
            assert_eq!(oversized[4], max_ack_every);
            assert_eq!(oversized[5], max_frame as u8);
            assert_eq!(oversized[6], (max_frame >> 8) as u8);
            assert_eq!(oversized[7], resp_flags);
            assert_eq!(oversized[8], 0x5A);
            assert_eq!(oversized[9], 0x5A);

            let decoded = ResponseDecoder::decode(
                CommandOpcode(0x0080),
                SessionPhase::Reply,
                &oversized[..8],
            )
            .unwrap();
            assert!(matches!(decoded, Response::Ack { data, .. } if data.len() == 6));
            kani::cover!(resp_flags == 0x00);
            kani::cover!(resp_flags == 0x01);
            kani::cover!(resp_flags == 0x02);
            kani::cover!(resp_flags == 0x03);
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn proof_response_encoder_envelope_and_sack() {
        let opcode_raw: u16 = kani::any();
        let b0: u8 = kani::any();
        let b1: u8 = kani::any();
        let op = CommandOpcode(opcode_raw);
        let payload = [b0, b1];

        let mut short_4 = [0xAAu8; 3];
        let mut out_6 = [0x5Au8; 6];
        let mut auth_short = [0xAAu8; 1];
        let mut auth_out = [0x5Au8; 4];

        if opcode_raw > 0x00FF {
            assert_eq!(
                ResponseEncoder::encode_ack(op, &payload, &mut out_6),
                Err(EncodeError::InvalidOpcode)
            );
            assert_eq!(out_6, [0x5Au8; 6]);
            assert_eq!(
                ResponseEncoder::encode_nack(op, &payload, &mut out_6),
                Err(EncodeError::InvalidOpcode)
            );
            assert_eq!(out_6, [0x5Au8; 6]);
            assert_eq!(
                ResponseEncoder::encode_auth_required(op, &mut auth_out),
                Err(EncodeError::InvalidOpcode)
            );
            assert_eq!(auth_out, [0x5Au8; 4]);
            kani::cover!(true);
        } else {
            let op_byte = opcode_raw as u8;
            assert_eq!(
                ResponseEncoder::encode_ack(op, &payload, &mut short_4),
                Err(EncodeError::BufferTooShort)
            );
            assert_eq!(short_4, [0xAAu8; 3]);
            assert_eq!(ResponseEncoder::encode_ack(op, &payload, &mut out_6), Ok(4));
            assert_eq!(&out_6[..4], &[0x00, op_byte, b0, b1]);
            assert_eq!(&out_6[4..], &[0x5A, 0x5A]);

            assert_eq!(
                ResponseEncoder::encode_nack(op, &payload, &mut short_4),
                Err(EncodeError::BufferTooShort)
            );
            assert_eq!(short_4, [0xAAu8; 3]);
            assert_eq!(
                ResponseEncoder::encode_nack(op, &payload, &mut out_6),
                Ok(4)
            );
            assert_eq!(&out_6[..4], &[0xFF, op_byte, b0, b1]);
            assert_eq!(&out_6[4..], &[0x5A, 0x5A]);

            assert_eq!(
                ResponseEncoder::encode_auth_required(op, &mut auth_short),
                Err(EncodeError::BufferTooShort)
            );
            assert_eq!(auth_short, [0xAAu8; 1]);
            assert_eq!(
                ResponseEncoder::encode_auth_required(op, &mut auth_out),
                Ok(2)
            );
            assert_eq!(&auth_out[..2], &[0xFE, op_byte]);
            assert_eq!(&auth_out[2..], &[0x5A, 0x5A]);
            kani::cover!(true);
        }

        // Pipe SACK encode -> decode round-trip + 1-byte-short non-mutation.
        let highest: u8 = kani::any();
        let mask: u32 = kani::any();
        let mut sack_short = [0x55u8; 6];
        assert_eq!(
            ResponseEncoder::encode_pipe_data_ack(highest, mask, &mut sack_short),
            Err(EncodeError::BufferTooShort)
        );
        assert_eq!(sack_short, [0x55u8; 6]);
        let mut sack_exact = [0u8; 7];
        assert_eq!(
            ResponseEncoder::encode_pipe_data_ack(highest, mask, &mut sack_exact),
            Ok(7)
        );
        assert_eq!(sack_exact[0], 0x00);
        assert_eq!(sack_exact[1], 0x81);
        assert_eq!(sack_exact[2], highest);
        assert_eq!(&sack_exact[3..7], &mask.to_le_bytes());
        assert_eq!(
            ResponseDecoder::decode(CommandOpcode(0x0081), SessionPhase::Reply, &sack_exact),
            Ok(Response::PipeDataAck { highest, mask })
        );
    }

    #[kani::proof]
    #[kani::unwind(12)]
    fn proof_response_encoder_config_read_chunk() {
        let chunk_index: u16 = kani::any();
        let has_total: bool = kani::any();
        let total_len_val: u16 = kani::any();
        let data_len: usize = kani::any();
        kani::assume(data_len <= 3);

        let payload = [0x11u8, 0x22, 0x33];
        let total_len = if has_total { Some(total_len_val) } else { None };
        let chunk = ConfigReadChunk {
            chunk_index,
            total_len,
            data: &payload[..data_len],
        };

        let valid = if chunk_index == 0 {
            has_total
                && ((total_len_val == 0 && data_len == 0)
                    || (total_len_val >= 5
                        && data_len >= 1
                        && data_len <= usize::from(total_len_val)))
        } else {
            !has_total && data_len >= 1
        };
        let expected_len = if chunk_index == 0 {
            6 + data_len
        } else {
            4 + data_len
        };

        let mut out = [0x5Au8; 10];
        if !valid {
            assert_eq!(
                ResponseEncoder::encode_config_read_chunk(chunk, &mut out),
                Err(EncodeError::InvalidParameter)
            );
            assert_eq!(out, [0x5Au8; 10]);
            kani::cover!(true);
        } else {
            let mut short = [0xAAu8; 9];
            assert_eq!(
                ResponseEncoder::encode_config_read_chunk(chunk, &mut short[..expected_len - 1]),
                Err(EncodeError::BufferTooShort)
            );
            assert_eq!(short, [0xAAu8; 9]);

            let written = ResponseEncoder::encode_config_read_chunk(chunk, &mut out).unwrap();
            assert_eq!(written, expected_len);
            assert_eq!(out[0], 0x00);
            assert_eq!(out[1], 0x40);
            assert_eq!(&out[2..4], &chunk_index.to_le_bytes());
            if chunk_index == 0 {
                assert_eq!(&out[4..6], &total_len_val.to_le_bytes());
                assert_eq!(&out[6..written], &payload[..data_len]);
                kani::cover!(total_len_val == 0);
                kani::cover!(total_len_val >= 5);
            } else {
                assert_eq!(&out[4..written], &payload[..data_len]);
                kani::cover!(true);
            }
            assert_eq!(out[written], 0x5A);
        }
    }
}
