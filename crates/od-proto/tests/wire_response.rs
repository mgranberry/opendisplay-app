use od_proto::{
    generated::wire_constants::CommandOpcode,
    response::{DecodeError, Response, ResponseDecoder, SessionPhase},
    wire::{BufferTooShort, WireReader, WireWriter},
};

#[test]
fn cursor_endianness_and_bounds() {
    let mut buffer = [0; 12];
    let mut writer = WireWriter::new(&mut buffer);
    writer.u16_be(0x0072).unwrap();
    writer.u16_le(0x1234).unwrap();
    writer.u32_le(0x12345678).unwrap();
    writer.u32_be(0x12345678).unwrap();
    assert_eq!(writer.write(&[1]), Err(BufferTooShort));
    let mut reader = WireReader::new(writer.written());
    assert_eq!(reader.u16_be(), Ok(0x0072));
    assert_eq!(reader.u16_le(), Ok(0x1234));
    assert_eq!(reader.u32_le(), Ok(0x12345678));
    assert_eq!(reader.u32_be(), Ok(0x12345678));
    assert_eq!(reader.u8(), Err(BufferTooShort));
    assert!(reader.remaining().is_empty());
}

#[test]
fn responses_use_phase_and_opcode() {
    let decode = ResponseDecoder::decode;
    assert_eq!(
        decode(CommandOpcode(0x73), SessionPhase::Reply, &[0, 0x73]),
        Ok(Response::Ack {
            opcode: CommandOpcode(0x73),
            data: &[]
        })
    );
    assert_eq!(
        decode(CommandOpcode(0x72), SessionPhase::Refresh, &[0, 0x73]),
        Ok(Response::RefreshSuccess)
    );
    for opcode in [0x76, 0x80] {
        assert_eq!(
            decode(
                CommandOpcode(opcode),
                SessionPhase::Reply,
                &[0xff, opcode as u8, 3, 0]
            ),
            Ok(Response::Nack {
                opcode: CommandOpcode(opcode),
                data: &[3, 0]
            })
        );
    }
    assert_eq!(
        decode(CommandOpcode(0x50), SessionPhase::AuthProof, &[0, 0x50, 0]),
        Ok(Response::AuthStatus(0))
    );
    let mut challenge = [0; 23];
    challenge[1] = 0x50;
    assert!(matches!(
        decode(CommandOpcode(0x50), SessionPhase::AuthChallenge, &challenge),
        Ok(Response::AuthChallenge { .. })
    ));
    assert_eq!(
        decode(CommandOpcode(0x50), SessionPhase::AuthProof, &challenge),
        Err(DecodeError::InvalidFrame)
    );
    assert_eq!(
        decode(CommandOpcode(0x40), SessionPhase::Reply, &[0]),
        Err(DecodeError::Truncated)
    );
}

#[test]
fn literal_wire_vectors_and_upload_exceptions() {
    let mut reader = WireReader::new(&[0x00, 0x40, 0x00, 0x00, 0x34, 0x12]);
    assert_eq!(reader.u16_be(), Ok(0x0040));
    assert_eq!(reader.u16_le(), Ok(0));
    assert_eq!(reader.u16_le(), Ok(0x1234));
    let mut buffer = [0; 7];
    let mut writer = WireWriter::new(&mut buffer);
    writer.u16_be(0x0072).unwrap();
    writer.u8(0).unwrap();
    writer.u32_be(0x12345678).unwrap();
    assert_eq!(writer.written(), &[0, 0x72, 0, 0x12, 0x34, 0x56, 0x78]);
    let decode = ResponseDecoder::decode;
    assert_eq!(
        decode(
            CommandOpcode(0x82),
            SessionPhase::PipeEnd,
            &[0, 0x81, 7, 0x78, 0x56, 0x34, 0x12]
        ),
        Ok(Response::PipeDataAck {
            highest: 7,
            mask: 0x12345678
        })
    );
    assert_eq!(
        decode(
            CommandOpcode(0x82),
            SessionPhase::PipeEnd,
            &[0xff, 0x81, 2, 7, 1, 2, 3, 4]
        ),
        Ok(Response::Nack {
            opcode: CommandOpcode(0x81),
            data: &[2, 7, 1, 2, 3, 4]
        })
    );
    assert_eq!(
        decode(CommandOpcode(0x72), SessionPhase::Refresh, &[0, 0x72]),
        Ok(Response::DirectEndAck)
    );
    assert_eq!(
        decode(CommandOpcode(0x72), SessionPhase::Reply, &[0, 0x72, 0xfe]),
        Ok(Response::AuthRequired {
            opcode: CommandOpcode(0x72)
        })
    );
    assert_eq!(
        decode(CommandOpcode(0x72), SessionPhase::Reply, &[0, 0x72, 0xff]),
        Ok(Response::IntegrityFailure {
            opcode: CommandOpcode(0x72)
        })
    );
    assert_eq!(
        decode(CommandOpcode(0x72), SessionPhase::Reply, &[0xff, 0x72]),
        Ok(Response::Nack {
            opcode: CommandOpcode(0x72),
            data: &[]
        })
    );
    assert_eq!(
        decode(CommandOpcode(0x72), SessionPhase::Reply, &[0xff, 0x70]),
        Err(DecodeError::UnexpectedResponse)
    );
    assert_eq!(
        decode(
            CommandOpcode(0x50),
            SessionPhase::AuthChallenge,
            &[0, 0x50, 0]
        ),
        Err(DecodeError::InvalidFrame)
    );
}

#[test]
fn ambiguous_gates_and_normal_pipe_sack() {
    let decode = ResponseDecoder::decode;
    assert_eq!(
        decode(CommandOpcode(0x49), SessionPhase::Reply, &[0, 0x49, 0xfe]),
        Ok(Response::AuthRequired {
            opcode: CommandOpcode(0x49)
        })
    );
    for (op, value) in [(0x49, 0xff), (0x4d, 0xfe), (0x4d, 0xff)] {
        assert_eq!(
            decode(
                CommandOpcode(op),
                SessionPhase::Reply,
                &[0, op as u8, value]
            ),
            Ok(Response::AmbiguousGateOrAck {
                opcode: CommandOpcode(op),
                value
            })
        );
    }
    assert_eq!(
        decode(
            CommandOpcode(0x81),
            SessionPhase::Reply,
            &[0, 0x81, 7, 0x78, 0x56, 0x34, 0x12]
        ),
        Ok(Response::PipeDataAck {
            highest: 7,
            mask: 0x12345678
        })
    );
    assert_eq!(
        decode(CommandOpcode(0x81), SessionPhase::Reply, &[0, 0x81]),
        Err(DecodeError::InvalidFrame)
    );
    let mut reader = WireReader::new(&[0, 0x40, 2, 1, 0xaa]);
    assert_eq!(reader.u16_be(), Ok(0x40));
    assert_eq!(reader.u16_le(), Ok(0x0102));
    assert_eq!(reader.remaining(), &[0xaa]);
}

#[test]
fn pipe_dispatcher_replies_are_preserved() {
    for (op, phase) in [(0x81, SessionPhase::Reply), (0x82, SessionPhase::PipeEnd)] {
        let decode = |frame: &[u8]| {
            ResponseDecoder::decode(CommandOpcode(op), phase, frame).map(|r| {
                matches!(
                    r,
                    Response::AuthRequired { .. }
                        | Response::IntegrityFailure { .. }
                        | Response::Nack { .. }
                )
            })
        };
        for frame in [
            &[0, 0x81, 0xfe][..],
            &[0, 0x81, 0xff],
            &[0xfe, 0x81],
            &[0xff, 0x81, 0xfd],
            &[0xff, 0x81, 0xfe],
            &[0xff, 0x81],
        ] {
            assert_eq!(decode(frame), Ok(true));
        }
    }
}

#[test]
fn pipe_record_layer_nacks_keep_opcode_and_error() {
    for (op, phase) in [(0x81, SessionPhase::Reply), (0x82, SessionPhase::PipeEnd)] {
        for error in [0xf1, 0xf2, 0xf3] {
            let frame = [0xff, 0x81, error];
            assert_eq!(
                ResponseDecoder::decode(CommandOpcode(op), phase, &frame),
                Ok(Response::Nack {
                    opcode: CommandOpcode(0x81),
                    data: &frame[2..]
                })
            );
        }
    }
}
