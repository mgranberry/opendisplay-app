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
    if len == 3 {
        assert!(proof == Ok(Response::AuthStatus(status)));
        bytes[0] = NACK;
        assert!(
            matches!(ResponseDecoder::decode(opcode, AuthProof, &bytes[..3]),
            Ok(Response::Nack { opcode: actual, data: [code] }) if actual == opcode && *code == status)
        );
    } else {
        assert!(proof == Err(DecodeError::InvalidFrame));
    }
}
