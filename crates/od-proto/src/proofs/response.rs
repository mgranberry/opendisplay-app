use crate::generated::wire_constants::CommandOpcode;
use crate::response::{DecodeError, Response, ResponseDecoder, SessionPhase::*};

const MAX_FRAME_LEN: usize = 516;
const RESPONSE_HEADER_LEN: usize = 2;
const ACK: u8 = 0x00;
const NACK: u8 = 0xff;
const INTEGRITY_FAILURE: u8 = 0xff;
const FLASH_ERASE: u8 = 0x49;
const AUTHENTICATE: u8 = 0x50;
const DIRECT_WRITE_END: u8 = 0x72;
const LED_ACK_OR_REFRESH_COMPLETE: u8 = 0x73;
const PARTIAL_WRITE_START: u8 = 0x76;
const PIPE_WRITE_START: u8 = 0x80;
fn command(echo: u8) -> CommandOpcode {
    CommandOpcode(u16::from(echo))
}

#[kani::proof]
fn proof_decoder_total_and_disjoint() {
    let bytes: [u8; MAX_FRAME_LEN] = kani::any();
    let length: usize = kani::any();
    kani::assume(length <= bytes.len());
    let phase = match kani::any::<u8>() {
        0 => Reply,
        1 => AuthChallenge,
        2 => AuthProof,
        3 => Refresh,
        4 => FinalDirectData,
        _ => PipeEnd,
    };
    let opcode = CommandOpcode(kani::any());
    let result = ResponseDecoder::decode(opcode, phase, &bytes[..length]);
    if length < RESPONSE_HEADER_LEN {
        assert!((result) == (Err(DecodeError::Truncated)));
    }
    kani::cover!(length == MAX_FRAME_LEN && result.is_ok());
}

#[kani::proof]
#[kani::unwind(4)]
fn proof_response_aliases() {
    let decode = ResponseDecoder::decode;
    assert!(
        (decode(
            command(LED_ACK_OR_REFRESH_COMPLETE),
            Reply,
            &[ACK, LED_ACK_OR_REFRESH_COMPLETE]
        )) == (Ok(Response::Ack {
            opcode: command(LED_ACK_OR_REFRESH_COMPLETE),
            data: &[]
        }))
    );
    assert!(
        (decode(
            command(DIRECT_WRITE_END),
            Refresh,
            &[ACK, LED_ACK_OR_REFRESH_COMPLETE]
        )) == (Ok(Response::RefreshSuccess))
    );
    let code = kani::any();
    let echo = if kani::any() {
        PARTIAL_WRITE_START
    } else {
        PIPE_WRITE_START
    };
    let nack = [NACK, echo, code];
    let opcode = CommandOpcode(u16::from(echo));
    assert!(matches!(decode(opcode, Reply, &nack),
        Ok(Response::Nack { opcode: actual, data: [actual_code] })
        if actual == opcode && *actual_code == code));
    assert!(
        (decode(command(DIRECT_WRITE_END), Reply, &nack)) == (Err(DecodeError::UnexpectedResponse))
    );
    assert!(
        (decode(
            command(DIRECT_WRITE_END),
            Reply,
            &[ACK, DIRECT_WRITE_END, INTEGRITY_FAILURE]
        )) == (Ok(Response::IntegrityFailure {
            opcode: command(DIRECT_WRITE_END)
        }))
    );
    assert!(
        (decode(
            command(FLASH_ERASE),
            Reply,
            &[ACK, FLASH_ERASE, INTEGRITY_FAILURE]
        )) == (Ok(Response::AmbiguousGateOrAck {
            opcode: command(FLASH_ERASE),
            value: INTEGRITY_FAILURE
        }))
    );
}

#[kani::proof]
fn proof_auth_response_lengths() {
    let mut bytes: [u8; 24] = kani::any();
    let status = bytes[2];
    bytes[..2].copy_from_slice(&[ACK, AUTHENTICATE]);
    let len = usize::from(kani::any::<u8>());
    kani::assume((3..=24).contains(&len));
    let opcode = command(AUTHENTICATE);
    let challenge = ResponseDecoder::decode(opcode, AuthChallenge, &bytes[..len]);
    match (len, status) {
        (23, 0) => {
            let Ok(Response::AuthChallenge { nonce, device_id }) = challenge else {
                panic!("expected challenge");
            };
            let index = usize::from(kani::any::<u8>());
            kani::assume(index < 16);
            assert!(nonce[index] == bytes[3 + index]);
            assert!(device_id[index % 4] == bytes[19 + index % 4]);
        }
        (3, nonzero) if nonzero != 0 => assert!(challenge == Ok(Response::AuthStatus(nonzero))),
        _ => assert!(challenge == Err(DecodeError::InvalidFrame)),
    }
    let proof = ResponseDecoder::decode(opcode, AuthProof, &bytes[..len]);
    match (len, status) {
        (19, 0) => {
            let Ok(Response::AuthProof { server_proof }) = proof else {
                panic!("expected mutual auth proof");
            };
            let index = usize::from(kani::any::<u8>());
            kani::assume(index < 16);
            assert!(server_proof[index] == bytes[3 + index]);
        }
        (3, _) => {
            assert!(proof == Ok(Response::AuthStatus(status)));
            bytes[0] = NACK;
            assert!(
                matches!(ResponseDecoder::decode(opcode, AuthProof, &bytes[..3]),
                Ok(Response::Nack { opcode: actual, data: [code] }) if actual == opcode && *code == status)
            );
        }
        _ => assert!(proof == Err(DecodeError::InvalidFrame)),
    }
}

#[kani::proof]
fn proof_pipe_ack_mask_and_malformed_lengths() {
    let highest: u8 = kani::any();
    let mask_bytes: [u8; 4] = kani::any();
    let pipe_end: bool = kani::any();
    let frame = [
        ACK,
        PIPE_WRITE_START + 1,
        highest,
        mask_bytes[0],
        mask_bytes[1],
        mask_bytes[2],
        mask_bytes[3],
    ];
    let (opcode, phase) = if pipe_end {
        (command(0x82), PipeEnd)
    } else {
        (command(0x81), Reply)
    };
    let expected_mask = u32::from(mask_bytes[0])
        | (u32::from(mask_bytes[1]) << 8)
        | (u32::from(mask_bytes[2]) << 16)
        | (u32::from(mask_bytes[3]) << 24);
    assert_eq!(
        ResponseDecoder::decode(opcode, phase, &frame),
        Ok(Response::PipeDataAck {
            highest,
            mask: expected_mask
        })
    );
    for length in [2usize, 4, 5, 6] {
        assert_eq!(
            ResponseDecoder::decode(opcode, phase, &frame[..length]),
            Err(DecodeError::InvalidFrame)
        );
    }
    kani::cover!(pipe_end && highest == 255 && expected_mask == u32::MAX);
    kani::cover!(!pipe_end && highest == 0 && expected_mask == 0);
}

#[kani::proof]
#[kani::unwind(5)]
fn proof_action_ack_gate_alias_classification() {
    const ACTION_FIRE: u8 = 0x4d;
    const AUTH_REQUIRED_WIRE: u8 = 0xfe;
    let value: u8 = kani::any();
    let frame = [ACK, ACTION_FIRE, value];
    let opcode = command(ACTION_FIRE);
    let result = ResponseDecoder::decode(opcode, Reply, &frame);
    if value == AUTH_REQUIRED_WIRE || value == 0xff {
        assert_eq!(result, Ok(Response::AmbiguousGateOrAck { opcode, value }));
    } else {
        assert_eq!(
            result,
            Ok(Response::Ack {
                opcode,
                data: &frame[2..]
            })
        );
    }
    kani::cover!(value == AUTH_REQUIRED_WIRE);
    kani::cover!(value == 0xff);
    kani::cover!(value == 0);
}

#[kani::proof]
#[kani::unwind(5)]
fn proof_pipe_gate_alias_and_oversized_ack() {
    const PIPE_DATA: u8 = 0x81;
    const PIPE_END: u8 = 0x82;
    const AUTH_REQUIRED_WIRE: u8 = 0xfe;
    let pipe_end: bool = kani::any();
    let alias: bool = kani::any();
    let expected = if pipe_end {
        command(PIPE_END)
    } else {
        command(PIPE_DATA)
    };
    let phase = if pipe_end { PipeEnd } else { Reply };
    let opcode = command(PIPE_DATA);
    let frame = if alias {
        [AUTH_REQUIRED_WIRE, PIPE_DATA, 0]
    } else {
        [ACK, PIPE_DATA, AUTH_REQUIRED_WIRE]
    };
    let length = if alias { 2 } else { 3 };
    assert_eq!(
        ResponseDecoder::decode(expected, phase, &frame[..length]),
        Ok(Response::AuthRequired { opcode })
    );
    assert_eq!(
        ResponseDecoder::decode(expected, phase, &[ACK, PIPE_DATA, 0xff]),
        Ok(Response::IntegrityFailure { opcode })
    );
    let overlong = [ACK, PIPE_DATA, 1, 2, 3, 4, 5, 6];
    assert_eq!(
        ResponseDecoder::decode(expected, phase, &overlong),
        Err(DecodeError::InvalidFrame)
    );
    let invalid: u8 = kani::any();
    kani::assume(invalid != AUTH_REQUIRED_WIRE && invalid != 0xff);
    assert_eq!(
        ResponseDecoder::decode(expected, phase, &[ACK, PIPE_DATA, invalid]),
        Err(DecodeError::InvalidFrame)
    );
    kani::cover!(alias && pipe_end);
    kani::cover!(!alias && !pipe_end);
}

#[kani::proof]
#[kani::unwind(5)]
fn proof_refresh_codes_depend_on_session_phase() {
    const REFRESH_DONE: u8 = 0x73;
    const REFRESH_TIMEOUT: u8 = 0x74;
    let timeout: bool = kani::any();
    let refresh: bool = kani::any();
    let echo = if timeout {
        REFRESH_TIMEOUT
    } else {
        REFRESH_DONE
    };
    let opcode = command(echo);
    let frame = [ACK, echo];
    let phase = if refresh { Refresh } else { Reply };
    let result = ResponseDecoder::decode(opcode, phase, &frame);
    if refresh {
        assert_eq!(
            result,
            if timeout {
                Ok(Response::RefreshTimeout)
            } else {
                Ok(Response::RefreshSuccess)
            }
        );
    } else {
        assert_eq!(result, Ok(Response::Ack { opcode, data: &[] }));
    }
    kani::cover!(refresh && timeout);
    kani::cover!(!refresh && !timeout);
}

#[kani::proof]
#[kani::unwind(6)]
fn proof_all_phases_classification_and_disjointness() {
    const DIRECT_END_ECHO: u8 = 0x72;
    const REFRESH_DONE_ECHO: u8 = 0x73;
    const REFRESH_TIMEOUT_ECHO: u8 = 0x74;
    const PIPE_DATA_ECHO: u8 = 0x81;
    const PIPE_END_ECHO: u8 = 0x82;
    const AUTH_REQ_STATUS: u8 = 0xfe;

    let phase = match kani::any::<u8>() {
        0 => Reply,
        1 => AuthChallenge,
        2 => AuthProof,
        3 => Refresh,
        4 => FinalDirectData,
        _ => PipeEnd,
    };
    let expected_raw: u16 = kani::any();
    let expected = CommandOpcode(expected_raw);
    let mut frame = [0u8; 8];
    frame[0] = kani::any();
    frame[1] = kani::any();
    frame[2] = kani::any();
    let len: usize = kani::any();
    kani::assume((2..=8).contains(&len));
    let slice = &frame[..len];
    let status = frame[0];
    let echo = frame[1];
    let data = &slice[2..];

    let result = ResponseDecoder::decode(expected, phase, slice);

    // Any expected opcode > 255 cannot match a single-byte echo.
    if expected_raw > u16::from(u8::MAX) {
        assert_eq!(result, Err(DecodeError::UnexpectedResponse));
        return;
    }

    // Refresh phase ACK classification is strictly limited to 0x73, 0x74, and 0x72 (when expected == 0x72).
    if phase == Refresh && status == ACK {
        if echo == REFRESH_DONE_ECHO && data.is_empty() {
            assert_eq!(result, Ok(Response::RefreshSuccess));
        } else if echo == REFRESH_TIMEOUT_ECHO && data.is_empty() {
            assert_eq!(result, Ok(Response::RefreshTimeout));
        } else if echo == DIRECT_END_ECHO
            && data.is_empty()
            && expected_raw == u16::from(DIRECT_END_ECHO)
        {
            assert_eq!(result, Ok(Response::DirectEndAck));
        } else {
            assert_eq!(result, Err(DecodeError::UnexpectedResponse));
        }
        return;
    }

    // FinalDirectData phase accepts bare [0x00, 0x72] as DirectEndAck regardless of expected <= 255.
    if phase == FinalDirectData && status == ACK && echo == DIRECT_END_ECHO && data.is_empty() {
        assert_eq!(result, Ok(Response::DirectEndAck));
        return;
    }

    // Non-matching echo is UnexpectedResponse unless it is the PipeEnd 0x81 tail-flush for 0x82.
    let is_pipe_tail_flush =
        phase == PipeEnd && expected_raw == u16::from(PIPE_END_ECHO) && echo == PIPE_DATA_ECHO;
    if echo != expected_raw as u8 && !is_pipe_tail_flush {
        assert_eq!(result, Err(DecodeError::UnexpectedResponse));
        return;
    }

    // Matching echo (non-pipe-data) with unknown status byte is InvalidFrame.
    let is_pipe_data_path = echo == PIPE_DATA_ECHO
        && (is_pipe_tail_flush || (phase == Reply && expected_raw == u16::from(PIPE_DATA_ECHO)));
    if !is_pipe_data_path && status != ACK && status != NACK && status != AUTH_REQ_STATUS {
        assert_eq!(result, Err(DecodeError::InvalidFrame));
    }

    kani::cover!(phase == Refresh && result == Ok(Response::DirectEndAck));
    kani::cover!(phase == FinalDirectData && result == Ok(Response::DirectEndAck));
    kani::cover!(phase == AuthProof && result == Err(DecodeError::InvalidFrame));
    kani::cover!(phase == PipeEnd && is_pipe_tail_flush);
}
