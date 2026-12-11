use crate::config::{decode_config, ConfigError};
use crate::generated::{tlv_schema::*, wire_constants::CommandOpcode};
use crate::response::{DecodeError, Response, ResponseDecoder, SessionPhase::*};
use crate::wire::{BufferTooShort, WireReader, WireWriter};

#[kani::proof]
fn proof_decoder_total_and_disjoint() {
    let bytes: [u8; 516] = kani::any();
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
    if length < 2 {
        assert!((result) == (Err(DecodeError::Truncated)));
    }
    kani::cover!(length == 516 && result.is_ok());
}

#[kani::proof]
#[kani::unwind(4)]
fn proof_response_aliases() {
    let decode = ResponseDecoder::decode;
    assert!(
        (decode(CommandOpcode(0x73), Reply, &[0, 0x73]))
            == (Ok(Response::Ack {
                opcode: CommandOpcode(0x73),
                data: &[]
            }))
    );
    assert!((decode(CommandOpcode(0x72), Refresh, &[0, 0x73])) == (Ok(Response::RefreshSuccess)));
    let code = kani::any();
    let echo = if kani::any() { 0x76 } else { 0x80 };
    let nack = [0xff, echo, code];
    let opcode = CommandOpcode(u16::from(echo));
    assert!(matches!(decode(opcode, Reply, &nack),
        Ok(Response::Nack { opcode: actual, data: [actual_code] })
        if actual == opcode && *actual_code == code));
    assert!((decode(CommandOpcode(0x72), Reply, &nack)) == (Err(DecodeError::UnexpectedResponse)));
    assert!(
        (decode(CommandOpcode(0x72), Reply, &[0, 0x72, 0xff]))
            == (Ok(Response::IntegrityFailure {
                opcode: CommandOpcode(0x72)
            }))
    );
    assert!(
        (decode(CommandOpcode(0x49), Reply, &[0, 0x49, 0xff]))
            == (Ok(Response::AmbiguousGateOrAck {
                opcode: CommandOpcode(0x49),
                value: 0xff
            }))
    );
}

#[kani::proof]
fn proof_auth_response_lengths() {
    let mut bytes: [u8; 24] = kani::any();
    let status = bytes[2];
    bytes[..2].copy_from_slice(&[0, 0x50]);
    let len = usize::from(kani::any::<u8>());
    kani::assume((3..=24).contains(&len));
    let opcode = CommandOpcode(0x50);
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
        bytes[0] = 0xff;
        assert!(
            matches!(ResponseDecoder::decode(opcode, AuthProof, &bytes[..3]),
            Ok(Response::Nack { opcode: CommandOpcode(0x50), data: [code] }) if *code == status)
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
    let mut bytes = [0; 40];
    // One sequence byte, followed by the version-1 extension and its flags.
    bytes[35] = 1;
    bytes[37] = kani::any();
    bytes[38] = 1;
    bytes[39] = kani::any();
    let decoded = DisplayMode::decode(&bytes);
    if bytes[39] & 0xf8 != 0 {
        assert!(matches!(decoded, Err(ConfigError::InvalidBody)));
        return;
    }
    let Ok(packet) = decoded else {
        panic!("expected valid display mode");
    };
    let mut encoded = [0; 40];
    assert!(packet.encode(&mut encoded) == Ok(40));
    let index = usize::from(kani::any::<u8>());
    kani::assume(index < 40);
    assert!(encoded[index] == bytes[index]);
}

variable_roundtrip!(proof_tlv_lut, DisplayLut, 8);
variable_roundtrip!(proof_tlv_calibration, DisplayCalibration, 18);
variable_roundtrip!(proof_tlv_panel, DisplayPanel, 17);
variable_roundtrip!(proof_tlv_actions, ActionTable, 20);
