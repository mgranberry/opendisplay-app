//! Context-aware decoding of plaintext device notifications.
use crate::generated::wire_constants::{self as wire, CommandOpcode};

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
