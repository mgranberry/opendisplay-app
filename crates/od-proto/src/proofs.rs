use crate::config::{decode_config, ConfigError};
use crate::generated::{tlv_schema::*, wire_constants::CommandOpcode};
use crate::response::{DecodeError, Response, ResponseDecoder, SessionPhase::*};
use crate::wire::{BufferTooShort, WireReader, WireWriter};

// Keep expected wire values independent of the constants used by the decoder.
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

#[kani::proof]
#[kani::unwind(10)]
fn proof_cursor_bounds() {
    let bytes: [u8; 8] = kani::any();
    let length: usize = kani::any();
    kani::assume(length <= bytes.len());
    let mut reader = WireReader::new(&bytes[..length]);
    let mut output: [u8; 8] = kani::any();
    let before = output;
    let mut writer = WireWriter::new(&mut output[..length]);
    let offset: usize = kani::any();
    kani::assume(offset <= length);
    reader.take(offset).unwrap();
    writer.write(&bytes[..offset]).unwrap();
    let remaining = reader.remaining();
    let value: u32 = kani::any();
    if length - offset >= 4 {
        assert!(
            (reader.u32_be())
                == (Ok(u32::from_be_bytes([
                    bytes[offset],
                    bytes[offset + 1],
                    bytes[offset + 2],
                    bytes[offset + 3]
                ])))
        );
        assert!(reader.remaining().len() == length - offset - 4);
        assert!((writer.u32_le(value)) == (Ok(())));
        assert!(writer.written().len() == offset + 4);
        let index = usize::from(kani::any::<u8>());
        kani::assume(index < 4);
        assert!(writer.written()[offset + index] == value.to_le_bytes()[index]);
    } else {
        assert!((reader.u32_be()) == (Err(BufferTooShort)));
        assert!(reader.remaining().len() == remaining.len());
        assert!(reader.remaining().as_ptr() == remaining.as_ptr());
        assert!((writer.u32_le(value)) == (Err(BufferTooShort)));
        assert!(writer.written().len() == offset);
        let index = usize::from(kani::any::<u8>());
        kani::assume(index < output.len());
        assert!(
            output[index]
                == if index < offset {
                    bytes[index]
                } else {
                    before[index]
                }
        );
    }
}

macro_rules! fixed_roundtrip {
    ($harness:ident, $packet:ident) => {
        #[kani::proof]
        fn $harness() {
            let packet = $packet::symbolic();
            let mut bytes = [0; $packet::HEAD_LEN];
            assert!((packet.encode(&mut bytes)) == (Ok(bytes.len())));
            assert!(($packet::decode(&bytes)) == (Ok(packet)));
            assert!(
                (packet.encode(&mut bytes[..$packet::HEAD_LEN - 1]))
                    == (Err(ConfigError::BufferTooShort))
            );
        }
    };
}

fixed_roundtrip!(proof_tlv_system, SystemConfig);
fixed_roundtrip!(proof_tlv_manufacturer, ManufacturerData);
fixed_roundtrip!(proof_tlv_power, PowerOption);
fixed_roundtrip!(proof_tlv_display, DisplayConfig);
fixed_roundtrip!(proof_tlv_led, LedConfig);
fixed_roundtrip!(proof_tlv_sensor, SensorData);
fixed_roundtrip!(proof_tlv_bus, DataBus);
fixed_roundtrip!(proof_tlv_inputs, BinaryInputs);
fixed_roundtrip!(proof_tlv_wifi, WifiConfig);
fixed_roundtrip!(proof_tlv_security, SecurityConfig);
fixed_roundtrip!(proof_tlv_touch, TouchController);
fixed_roundtrip!(proof_tlv_buzzer, PassiveBuzzer);
fixed_roundtrip!(proof_tlv_nfc, NfcConfig);
fixed_roundtrip!(proof_tlv_flash, FlashConfig);
fixed_roundtrip!(proof_tlv_extended_data, DataExtended);
fixed_roundtrip!(proof_tlv_find_my, FindMyConfig);

#[kani::proof]
fn proof_tlv_unused_bits_zero_and_roundtrip() {
    let mut packet = SystemConfig::zeroed();
    let flags: u8 = kani::any();
    packet.set_communication_modes(flags);
    let mut bytes = [0; SystemConfig::HEAD_LEN];
    packet.encode(&mut bytes).unwrap();
    assert!((bytes[2]) == (flags & 0x07));
    assert!((SystemConfig::decode(&bytes)) == (Ok(packet)));
    bytes[2] |= 0x80;
    assert!((SystemConfig::decode(&bytes)) == (Err(ConfigError::ReservedBits)));
}

#[kani::proof]
#[kani::unwind(9)]
fn proof_config_crc_single_bit_error() {
    let mut frame = [7, 0, 1, 0xaa, 0xbb, 0x39, 0xc2];
    assert!((decode_config(&frame)) == (Ok(&[0xaa, 0xbb][..])));
    let byte = if kani::any() { 3 } else { 4 };
    let bit = kani::any::<u8>();
    kani::assume(bit < 8);
    frame[byte] ^= 1 << bit;
    assert!((decode_config(&frame)) == (Err(ConfigError::InvalidCrc)));
}

/// Include a complete entry or payload in each bound. Exercise both successful
/// and rejected inputs, with a witness for the largest accepted body.
macro_rules! variable_roundtrip {
    ($harness:ident, $packet:ident, $bound:literal) => {
        #[kani::proof]
        #[kani::unwind(12)]
        fn $harness() {
            let storage: [u8; $bound] = kani::any();
            let size: usize = kani::any();
            kani::assume(size <= $bound);
            let parsed = $packet::decode(&storage[..size]);
            kani::cover!(parsed.is_err());
            if let Ok(packet) = parsed {
                let mut encoded = [0; $bound];
                let len = packet.encode(&mut encoded).unwrap();
                kani::cover!(len == $bound);
                assert!(len == size);
                let index: usize = kani::any();
                kani::assume(index < size);
                assert!(encoded[index] == storage[index]);
            }
        }
    };
}

#[kani::proof]
fn proof_tlv_mode() {
    const SEQUENCE_LENGTH_OFFSET: usize = 35;
    const SEQUENCE_OFFSET: usize = 37;
    const EXTENSION_VERSION_OFFSET: usize = SEQUENCE_OFFSET + 1;
    const FLAGS_OFFSET: usize = EXTENSION_VERSION_OFFSET + 1;
    const BODY_LEN: usize = FLAGS_OFFSET + 1;
    const RESERVED_FLAGS: u8 = 0xf8;

    let mut bytes = [0; BODY_LEN];
    bytes[SEQUENCE_LENGTH_OFFSET] = 1;
    bytes[SEQUENCE_OFFSET] = kani::any();
    bytes[EXTENSION_VERSION_OFFSET] = 1;
    let flags: u8 = kani::any();
    bytes[FLAGS_OFFSET] = flags;
    let decoded = DisplayMode::decode(&bytes);
    if flags & RESERVED_FLAGS != 0 {
        assert!(matches!(decoded, Err(ConfigError::InvalidBody)));
        return;
    }
    let Ok(packet) = decoded else {
        panic!("expected valid display mode");
    };
    let mut encoded = [0; BODY_LEN];
    assert!(packet.encode(&mut encoded) == Ok(BODY_LEN));
    let index = usize::from(kani::any::<u8>());
    kani::assume(index < BODY_LEN);
    assert!(encoded[index] == bytes[index]);
}

variable_roundtrip!(proof_tlv_lut, DisplayLut, 8);
variable_roundtrip!(proof_tlv_calibration, DisplayCalibration, 18);
variable_roundtrip!(proof_tlv_panel, DisplayPanel, 17);
variable_roundtrip!(proof_tlv_actions, ActionTable, 20);
