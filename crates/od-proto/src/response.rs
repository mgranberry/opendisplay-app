//! Context-aware decoding of plaintext device notifications.
use crate::generated::wire_constants::CommandOpcode;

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
        nonce: &'a [u8; 16],
        device_id: &'a [u8; 4],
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
        if expected.0 > 0xff {
            return Err(DecodeError::UnexpectedResponse);
        }
        if status == 0 && phase == SessionPhase::Refresh {
            return match (echo, data.is_empty()) {
                (0x73, true) => Ok(Response::RefreshSuccess),
                (0x74, true) => Ok(Response::RefreshTimeout),
                (0x72, true) if expected.0 == 0x72 => Ok(Response::DirectEndAck),
                _ => Err(DecodeError::UnexpectedResponse),
            };
        }
        if status == 0 && phase == SessionPhase::FinalDirectData && echo == 0x72 && data.is_empty()
        {
            return Ok(Response::DirectEndAck);
        }
        if echo == 0x81
            && ((phase == SessionPhase::PipeEnd && expected.0 == 0x82)
                || (phase == SessionPhase::Reply && expected.0 == 0x81))
        {
            return match (status, data) {
                (0xfe, []) | (0, [0xfe]) => Ok(Response::AuthRequired {
                    opcode: CommandOpcode(0x81),
                }),
                (0, [0xff]) => Ok(Response::IntegrityFailure {
                    opcode: CommandOpcode(0x81),
                }),
                (0xff, []) | (0xff, [0xf1..=0xf3]) | (0xff, [0xfd]) | (0xff, [0xfe]) => {
                    Ok(Response::Nack {
                        opcode: CommandOpcode(0x81),
                        data,
                    })
                }
                (0, [highest, a, b, c, d]) => Ok(Response::PipeDataAck {
                    highest: *highest,
                    mask: u32::from_le_bytes([*a, *b, *c, *d]),
                }),
                (0xff, [_, _, _, _, _, _]) => Ok(Response::Nack {
                    opcode: CommandOpcode(0x81),
                    data,
                }),
                _ => Err(DecodeError::InvalidFrame),
            };
        }
        if echo != expected.0 as u8 {
            return Err(DecodeError::UnexpectedResponse);
        }
        match status {
            0xfe if data.is_empty() => Ok(Response::AuthRequired { opcode: expected }),
            0xff => Ok(Response::Nack {
                opcode: expected,
                data,
            }),
            0 => {
                if expected.0 == 0x50 {
                    return match (phase, data) {
                        (SessionPhase::AuthChallenge, [0, nonce @ ..]) if nonce.len() == 20 => {
                            let (nonce, device_id) = nonce.split_at(16);
                            Ok(Response::AuthChallenge {
                                nonce: nonce.try_into().map_err(|_| DecodeError::InvalidFrame)?,
                                device_id: device_id
                                    .try_into()
                                    .map_err(|_| DecodeError::InvalidFrame)?,
                            })
                        }
                        (SessionPhase::AuthChallenge, [status]) if *status != 0 => {
                            Ok(Response::AuthStatus(*status))
                        }
                        (SessionPhase::AuthProof, [status]) => Ok(Response::AuthStatus(*status)),
                        _ => Err(DecodeError::InvalidFrame),
                    };
                }
                match data {
                    [value @ (0xfe | 0xff)]
                        if expected.0 == 0x4d || (expected.0 == 0x49 && *value == 0xff) =>
                    {
                        return Ok(Response::AmbiguousGateOrAck {
                            opcode: expected,
                            value: *value,
                        });
                    }
                    [0xfe] => return Ok(Response::AuthRequired { opcode: expected }),
                    [0xff] => return Ok(Response::IntegrityFailure { opcode: expected }),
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
