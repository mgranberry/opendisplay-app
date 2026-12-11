//! Context-aware decoding of plaintext device notifications.
use crate::generated::wire_constants::{self as wire, CommandOpcode};

const ACK: u8 = wire::RESP_ACK as u8;
const NACK: u8 = wire::RESP_NACK as u8;
const AUTH_REQUIRED: u8 = wire::RESP_AUTH_REQUIRED as u8;
// An ACK envelope with this single status byte signals an integrity failure.
const INTEGRITY_FAILURE: u8 = 0xff;
// A NACK envelope uses the same byte as AUTH_REQUIRED for an oversized frame.
const FRAME_TOO_LARGE: u8 = 0xfe;
const CLAIM_MODE_REFUSAL: u8 = wire::OD_GATE_CLAIM_MODE as u8;
const RECORD_ERROR: u8 = wire::OD_SEC_NACK_RECORD as u8;
const RECORD_INTEGRITY_ERROR: u8 = wire::OD_SEC_NACK_INTEGRITY as u8;
const REFRESH_SUCCESS: u8 = wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8;
const REFRESH_TIMEOUT: u8 = wire::RESP_DIRECT_WRITE_REFRESH_TIMEOUT as u8;
const DIRECT_END_ACK: u8 = wire::RESP_DIRECT_WRITE_END_ACK as u8;
const PIPE_DATA_OPCODE: u16 = wire::CMD_PIPE_WRITE_DATA as u16;
const PIPE_DATA_ECHO: u8 = PIPE_DATA_OPCODE as u8;
const AUTH_CHALLENGE_STATUS: u8 = wire::AUTH_STATUS_CHALLENGE as u8;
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
        if status == ACK && phase == SessionPhase::Refresh {
            return match (echo, data.is_empty()) {
                (REFRESH_SUCCESS, true) => Ok(Response::RefreshSuccess),
                (REFRESH_TIMEOUT, true) => Ok(Response::RefreshTimeout),
                (DIRECT_END_ACK, true) if expected.0 == wire::CMD_DIRECT_WRITE_END as u16 => {
                    Ok(Response::DirectEndAck)
                }
                _ => Err(DecodeError::UnexpectedResponse),
            };
        }
        if status == ACK
            && phase == SessionPhase::FinalDirectData
            && echo == DIRECT_END_ACK
            && data.is_empty()
        {
            return Ok(Response::DirectEndAck);
        }
        if echo == PIPE_DATA_ECHO
            && ((phase == SessionPhase::PipeEnd && expected.0 == wire::CMD_PIPE_WRITE_END as u16)
                || (phase == SessionPhase::Reply && expected.0 == PIPE_DATA_OPCODE))
        {
            return match (status, data) {
                (AUTH_REQUIRED, []) | (ACK, [AUTH_REQUIRED]) => Ok(Response::AuthRequired {
                    opcode: CommandOpcode(PIPE_DATA_OPCODE),
                }),
                (ACK, [INTEGRITY_FAILURE]) => Ok(Response::IntegrityFailure {
                    opcode: CommandOpcode(PIPE_DATA_OPCODE),
                }),
                (NACK, [])
                | (NACK, [RECORD_ERROR..=RECORD_INTEGRITY_ERROR])
                | (NACK, [CLAIM_MODE_REFUSAL])
                | (NACK, [FRAME_TOO_LARGE]) => Ok(Response::Nack {
                    opcode: CommandOpcode(PIPE_DATA_OPCODE),
                    data,
                }),
                (ACK, [highest, a, b, c, d]) => Ok(Response::PipeDataAck {
                    highest: *highest,
                    mask: u32::from_le_bytes([*a, *b, *c, *d]),
                }),
                (NACK, [_, _, _, _, _, _]) => Ok(Response::Nack {
                    opcode: CommandOpcode(PIPE_DATA_OPCODE),
                    data,
                }),
                _ => Err(DecodeError::InvalidFrame),
            };
        }
        if echo != expected.0 as u8 {
            return Err(DecodeError::UnexpectedResponse);
        }
        match status {
            AUTH_REQUIRED if data.is_empty() => Ok(Response::AuthRequired { opcode: expected }),
            NACK => Ok(Response::Nack {
                opcode: expected,
                data,
            }),
            ACK => {
                if expected.0 == wire::CMD_AUTHENTICATE as u16 {
                    return match (phase, data) {
                        (SessionPhase::AuthChallenge, [AUTH_CHALLENGE_STATUS, challenge @ ..])
                            if challenge.len() == AUTH_NONCE_LEN + AUTH_DEVICE_ID_LEN =>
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
                            if *status != AUTH_CHALLENGE_STATUS =>
                        {
                            Ok(Response::AuthStatus(*status))
                        }
                        (SessionPhase::AuthProof, [status]) => Ok(Response::AuthStatus(*status)),
                        _ => Err(DecodeError::InvalidFrame),
                    };
                }
                match data {
                    [value @ (AUTH_REQUIRED | INTEGRITY_FAILURE)]
                        if expected.0 == wire::CMD_ACTION_FIRE as u16
                            || (expected.0 == wire::CMD_FLASH_ERASE as u16
                                && *value == INTEGRITY_FAILURE) =>
                    {
                        return Ok(Response::AmbiguousGateOrAck {
                            opcode: expected,
                            value: *value,
                        });
                    }
                    [AUTH_REQUIRED] => return Ok(Response::AuthRequired { opcode: expected }),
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
