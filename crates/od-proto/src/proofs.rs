use crate::config::{
    config_crc, crc16_update, decode_config, ConfigError, ConfigWriter, DisplayLutWrite,
    FlexBuilder, FlexEnvelope, FlexFraming, TlvEncode, TlvFraming, TlvView, WriteProgress,
    WriteReplyError,
};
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
const CONFIG_WRITE: u8 = 0x41;
const CONFIG_CHUNK: u8 = 0x42;
const CONFIG_FIRST_FRAME_LEN: usize = 204;
const CONFIG_SINGLE_200_LEN: usize = 200;
const CONFIG_COMMAND_HEADER_LEN: usize = 2;
const CONFIG_TOTAL_201_LE: [u8; 2] = [0xc9, 0x00];
const CONFIG_201_CRC_LE: [u8; 2] = [0xb3, 0xea];

/// Independent wire fixture: 201-byte config with one opaque extended record.
const CONFIG_201_BYTES: [u8; 201] = {
    let mut config = [0; 201];
    config[0] = 0xc9;
    config[1] = 0;
    config[2] = 1;
    config[3] = 0;
    config[4] = 0x80;
    config[5] = 192;
    config[6] = 0;
    config[199] = CONFIG_201_CRC_LE[0];
    config[200] = CONFIG_201_CRC_LE[1];
    config
};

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
            let mut bytes = [0; $packet::<()>::HEAD_LEN];
            assert!((packet.encode(&mut bytes)) == (Ok(bytes.len())));
            assert!(($packet::decode(&bytes)) == (Ok(packet)));
            assert!(
                (packet.encode(&mut bytes[..$packet::<()>::HEAD_LEN - 1]))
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
    let mut bytes = [0; SystemConfig::<()>::HEAD_LEN];
    packet.encode(&mut bytes).unwrap();
    assert!((bytes[2]) == (flags & 0x07));
    assert!((SystemConfig::decode(&bytes)) == (Ok(packet)));
    bytes[2] |= 0x80;
    assert!((SystemConfig::decode(&bytes)) == (Err(ConfigError::ReservedBits)));
}

/// Prove a generated setter masks its field against an independently pinned
/// wire mask, and its decoder rejects one independently selected reserved bit.
macro_rules! packed_field_mask {
    ($proof:ident, $packet:ident, $setter:ident, $offset:literal, $mask:literal, $reserved:literal) => {
        #[kani::proof]
        fn $proof() {
            const FIELD_OFFSET: usize = $offset;
            const VALID_MASK: u8 = $mask;
            const RESERVED_BIT: u8 = $reserved;
            let value: u8 = kani::any();
            let mut packet = $packet::zeroed();
            packet.$setter(value);
            let mut bytes = [0; $packet::<()>::HEAD_LEN];
            assert!((packet.encode(&mut bytes)) == (Ok($packet::<()>::HEAD_LEN)));
            assert!(bytes[FIELD_OFFSET] == value & VALID_MASK);
            assert!(($packet::decode(&bytes)) == (Ok(packet)));
            bytes[FIELD_OFFSET] |= RESERVED_BIT;
            assert!(($packet::decode(&bytes)) == (Err(ConfigError::ReservedBits)));
        }
    };
}

packed_field_mask!(
    proof_mask_manufacturer_firmware_flags,
    ManufacturerData,
    set_firmware_flags,
    16,
    0x03,
    0x80
);
packed_field_mask!(
    proof_mask_power_charger_flags,
    PowerOption,
    set_charger_flags,
    22,
    0x03,
    0x80
);
packed_field_mask!(
    proof_mask_display_transmission_modes,
    DisplayConfig,
    set_transmission_modes,
    22,
    0x9f,
    0x20
);
packed_field_mask!(
    proof_mask_display_frame_scan,
    DisplayConfig,
    set_frame_scan,
    34,
    0x0f,
    0x10
);
packed_field_mask!(
    proof_mask_display_plane_invert,
    DisplayConfig,
    set_plane_invert,
    39,
    0x03,
    0x80
);
packed_field_mask!(
    proof_mask_led_flags,
    LedConfig,
    set_led_flags,
    6,
    0x1f,
    0x20
);
packed_field_mask!(proof_mask_bus_flags, DataBus, set_bus_flags, 13, 0x00, 0x01);
packed_field_mask!(proof_mask_bus_pullups, DataBus, set_pullups, 14, 0x7f, 0x80);
packed_field_mask!(
    proof_mask_bus_pulldowns,
    DataBus,
    set_pulldowns,
    15,
    0x7f,
    0x80
);
packed_field_mask!(
    proof_mask_power_sleep_flags,
    PowerOption,
    set_sleep_flags,
    7,
    0x00,
    0x01
);
packed_field_mask!(
    proof_mask_power_battery_sense_flags,
    PowerOption,
    set_battery_sense_flags,
    10,
    0x00,
    0x01
);
packed_field_mask!(
    proof_mask_security_flags,
    SecurityConfig,
    set_flags,
    19,
    0x7f,
    0x80
);
packed_field_mask!(
    proof_mask_touch_flags,
    TouchController,
    set_flags,
    8,
    0x07,
    0x08
);
packed_field_mask!(
    proof_mask_buzzer_flags,
    PassiveBuzzer,
    set_flags,
    3,
    0x03,
    0x04
);
packed_field_mask!(proof_mask_nfc_flags, NfcConfig, set_flags, 3, 0x01, 0x02);
packed_field_mask!(
    proof_mask_flash_flags,
    FlashConfig,
    set_flags,
    3,
    0x01,
    0x02
);
packed_field_mask!(
    proof_mask_find_my_flags,
    FindMyConfig,
    set_flags,
    0,
    0x03,
    0x04
);

#[kani::proof]
fn proof_mask_display_lut_slot() {
    const SLOT_OFFSET: usize = 1;
    const SLOT_MASK: u8 = 0x8f;
    const RESERVED_SLOT_BIT: u8 = 0x10;
    let slot: u8 = kani::any();
    let mut body = [0; DisplayLut::HEAD_LEN];
    body[SLOT_OFFSET] = slot;
    body[2] = 0xff;
    body[3] = 0xff; // CRC-16/CCITT-FALSE of an empty LUT tail.
    let decoded = DisplayLut::decode(&body);
    if slot & !SLOT_MASK != 0 {
        assert!(matches!(decoded, Err(ConfigError::ReservedBits)));
    } else {
        let packet = decoded.unwrap();
        let mut encoded = [0; DisplayLut::HEAD_LEN];
        assert!(packet.encode(&mut encoded) == Ok(DisplayLut::HEAD_LEN));
        assert!(encoded[SLOT_OFFSET] == slot);
        body[SLOT_OFFSET] |= RESERVED_SLOT_BIT;
        assert!(matches!(
            DisplayLut::decode(&body),
            Err(ConfigError::ReservedBits)
        ));
    }
}

#[kani::proof]
fn proof_mask_display_calibration_flags() {
    const FLAGS_OFFSET: usize = 2;
    const ENTRY_COUNT_OFFSET: usize = 3;
    const FLAGS_MASK: u8 = 0x0f;
    const RESERVED_FLAG_BIT: u8 = 0x10;
    const BASE_BODY_LEN: usize = DisplayCalibration::HEAD_LEN + 8;
    const EXTRA_WHITE_POINT_LEN: usize = 6;
    let flags: u8 = kani::any();
    let mut body = [0; DisplayCalibration::HEAD_LEN + 14];
    body[FLAGS_OFFSET] = flags;
    body[ENTRY_COUNT_OFFSET] = 1;
    let tail_length = if flags & 0x08 != 0 {
        EXTRA_WHITE_POINT_LEN
    } else {
        0
    };
    let body_length = BASE_BODY_LEN + tail_length;
    let decoded = DisplayCalibration::decode(&body[..body_length]);
    if flags & !FLAGS_MASK != 0 {
        assert!(matches!(decoded, Err(ConfigError::ReservedBits)));
    } else {
        let packet = decoded.unwrap();
        let mut encoded = [0; DisplayCalibration::HEAD_LEN + 14];
        assert!(packet.encode(&mut encoded) == Ok(body_length));
        assert!(encoded[FLAGS_OFFSET] == flags);
        body[FLAGS_OFFSET] |= RESERVED_FLAG_BIT;
        assert!(matches!(
            DisplayCalibration::decode(&body[..body_length]),
            Err(ConfigError::ReservedBits)
        ));
    }
}

#[kani::proof]
fn proof_mask_display_panel_flags() {
    const FLAGS_OFFSET: usize = 1;
    const SLEEP_SEQUENCE_LENGTH_OFFSET: usize = 12;
    const FLAGS_MASK: u8 = 0x07;
    const RESERVED_FLAG_BIT: u8 = 0x08;
    let flags: u8 = kani::any();
    let mut body = [0; DisplayPanel::HEAD_LEN];
    body[FLAGS_OFFSET] = flags;
    body[SLEEP_SEQUENCE_LENGTH_OFFSET] = 0;
    let decoded = DisplayPanel::decode(&body);
    if flags & !FLAGS_MASK != 0 {
        assert!(matches!(decoded, Err(ConfigError::ReservedBits)));
    } else {
        let packet = decoded.unwrap();
        let mut encoded = [0; DisplayPanel::HEAD_LEN];
        assert!(packet.encode(&mut encoded) == Ok(DisplayPanel::HEAD_LEN));
        assert!(encoded[FLAGS_OFFSET] == flags);
        body[FLAGS_OFFSET] |= RESERVED_FLAG_BIT;
        assert!(matches!(
            DisplayPanel::decode(&body),
            Err(ConfigError::ReservedBits)
        ));
    }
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

#[kani::proof]
#[kani::unwind(16)]
fn proof_config_writer_201_byte_chunk_and_ack_state() {
    // The fixture is a fixed, valid frame whose CRC is independently pinned
    // above; exercise the post-validation writer state machine here. The
    // public constructor's CRC/TLV checks remain covered by integration tests.
    let mut writer = ConfigWriter::from_validated_for_proof(&CONFIG_201_BYTES);
    let mut frame_storage = [0; CONFIG_FIRST_FRAME_LEN];
    let first = writer.next_frame(&mut frame_storage).unwrap().unwrap();
    assert!(first.opcode == 0x0041);
    assert!((first.bytes[..2]) == ([0, CONFIG_WRITE]));
    assert!((first.bytes[2..4]) == (CONFIG_TOTAL_201_LE));
    assert!(first.bytes.len() == CONFIG_FIRST_FRAME_LEN);
    let first_chunk_index: usize = kani::any();
    kani::assume(first_chunk_index < 200);
    assert!(first.bytes[4 + first_chunk_index] == CONFIG_201_BYTES[first_chunk_index]);
    kani::cover!(first.bytes.len() == 204);

    // A malformed matching ACK cannot release the frame or advance the writer.
    assert!(writer.accept_response(&[ACK, CONFIG_WRITE, 0x7f]) == Err(WriteReplyError::Unexpected));
    assert!(writer.next_frame(&mut frame_storage) == Err(ConfigError::AwaitingResponse));
    assert!(writer.accept_response(&[ACK, CONFIG_WRITE]) == Ok(WriteProgress::ChunkAccepted));

    let last = writer.next_frame(&mut frame_storage).unwrap().unwrap();
    assert!(last.opcode == 0x0042);
    assert!((last.bytes) == ([0, CONFIG_CHUNK, CONFIG_201_BYTES[200]]));
    let reject_final_chunk: bool = kani::any();
    if reject_final_chunk {
        assert!(
            writer.accept_response(&[NACK, CONFIG_CHUNK, 0x01, 0x00])
                == Ok(WriteProgress::Rejected {
                    opcode: 0x0042,
                    details: &[0x01, 0x00]
                })
        );
        assert!(writer.next_frame(&mut frame_storage) == Err(ConfigError::Failed));
        kani::cover!(reject_final_chunk);
    } else {
        assert!(writer.accept_response(&[ACK, CONFIG_CHUNK]) == Ok(WriteProgress::Complete));
        assert!(writer.next_frame(&mut frame_storage) == Ok(None));
        kani::cover!(!reject_final_chunk);
    }
}

macro_rules! single_frame_boundary_proof {
    ($proof:ident, $config_len:literal) => {
        #[kani::proof]
        #[kani::unwind(16)]
        fn $proof() {
            // Isolate framing from constructor CRC/TLV validation; public
            // construction is exercised with checked fixtures in integration tests.
            let config = [0xa5; $config_len];
            let mut writer = ConfigWriter::from_validated_for_proof(&config);
            let mut output = [0; CONFIG_SINGLE_200_LEN + CONFIG_COMMAND_HEADER_LEN];
            let frame = writer.next_frame(&mut output).unwrap().unwrap();
            assert!(frame.opcode == u16::from(CONFIG_WRITE));
            assert!((frame.bytes[..CONFIG_COMMAND_HEADER_LEN]) == ([0, CONFIG_WRITE]));
            assert!(frame.bytes.len() == $config_len + CONFIG_COMMAND_HEADER_LEN);
            let index: usize = kani::any();
            kani::assume(index < $config_len);
            assert!(frame.bytes[CONFIG_COMMAND_HEADER_LEN + index] == 0xa5);
            assert!(writer.accept_response(&[ACK, CONFIG_WRITE]) == Ok(WriteProgress::Complete));
            assert!(writer.next_frame(&mut output) == Ok(None));
        }
    };
}

single_frame_boundary_proof!(proof_config_writer_199_byte_single_frame, 199);
single_frame_boundary_proof!(proof_config_writer_200_byte_single_frame, 200);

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

// --- Zero-copy TLV views, CRC engine and Flex builder ---------------------------

const CRC_POLYNOMIAL: u16 = 0x1021;
const CRC_TOP_BIT: u16 = 0x8000;
const BITS_PER_BYTE: u32 = 8;
const OUTER_HEADER_LEN: usize = 3;
const OUTER_CRC_LEN: usize = 2;
const LEGACY_HEADER_LEN: usize = 2;
const EXTENDED_HEADER_LEN: usize = 4;
const FIRST_EXTENDED_ID: u8 = 0x80;
const SYSTEM_CONFIG_BODY_LEN: usize = 22;
const DISPLAY_CONFIG_BODY_LEN: usize = 46;
const LUT_HEAD_LEN: usize = 4;
const LUT_CRC_BODY_OFFSET: usize = 2;
const LUT_SLOT_RESERVED_BITS: u8 = !0x8f;
const MAX_LUT_BYTES: usize = 8;

#[kani::proof]
fn proof_crc16_algebraic_equivalence() {
    let crc: u16 = kani::any();
    let byte: u8 = kani::any();
    // Bitwise definition of CRC-16/CCITT-FALSE, written without the production step.
    let mut expected = crc ^ (u16::from(byte) << 8);
    let mut bit = 0;
    while bit < BITS_PER_BYTE {
        expected = if expected & CRC_TOP_BIT != 0 {
            (expected << 1) ^ CRC_POLYNOMIAL
        } else {
            expected << 1
        };
        bit += 1;
    }
    assert!(crc16_update(crc, byte) == expected);
}

/// Outer envelope around one opaque length-prefixed record with a two-byte
/// body: `[0, 0x80, 2, 0, a, b]` is the packet region. Small enough that the
/// CRC over a symbolic bit flip stays fast; the CRC step itself is proved for
/// every input by `proof_crc16_algebraic_equivalence`.
const OPAQUE_RECORD_ID: u8 = 0x80;
const OPAQUE_BODY_LEN: usize = 2;
const ENVELOPE_LEN: usize =
    OUTER_HEADER_LEN + EXTENDED_HEADER_LEN + OPAQUE_BODY_LEN + OUTER_CRC_LEN;

#[kani::proof]
#[kani::unwind(12)]
fn proof_outer_crc_zeroed_length_invariance_and_corruption() {
    let packets = [
        0,
        OPAQUE_RECORD_ID,
        OPAQUE_BODY_LEN as u8,
        0,
        kani::any(),
        kani::any(),
    ];
    let mut frame = [0; ENVELOPE_LEN];
    assert!(crate::config::encode_config(&packets, &mut frame) == Ok(ENVELOPE_LEN));
    assert!(FlexEnvelope::parse(&frame).is_ok());

    // The CRC ignores the two length bytes.
    let mut relabeled = frame;
    relabeled[0] = kani::any();
    relabeled[1] = kani::any();
    let crc_offset = ENVELOPE_LEN - OUTER_CRC_LEN;
    assert!(config_crc(&frame[..crc_offset]) == config_crc(&relabeled[..crc_offset]));

    // Any single-bit flip after the length bytes is detected.
    let index: usize = kani::any();
    kani::assume(index >= 2 && index < ENVELOPE_LEN);
    let bit: u8 = kani::any();
    kani::assume(bit < 8);
    let mut flipped = frame;
    flipped[index] ^= 1 << bit;
    let error = FlexEnvelope::parse(&flipped).err();
    // The version byte is checked before the CRC.
    let expected = if index == 2 {
        ConfigError::UnsupportedVersion
    } else {
        ConfigError::InvalidCrc
    };
    assert!(error == Some(expected));

    // A non-zero length that is not the frame length is rejected.
    let wrong: u16 = kani::any();
    kani::assume(wrong != 0 && usize::from(wrong) != ENVELOPE_LEN);
    let mut relength = frame;
    relength[..2].copy_from_slice(&wrong.to_le_bytes());
    assert!(FlexEnvelope::parse(&relength).err() == Some(ConfigError::InvalidLength));
}

#[kani::proof]
#[kani::unwind(20)]
fn proof_display_lut_write_inner_crc_and_corruption() {
    let lut: [u8; MAX_LUT_BYTES] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= MAX_LUT_BYTES);
    let instance_number: u8 = kani::any();
    let lut_slot: u8 = kani::any();
    let record = DisplayLutWrite {
        instance_number,
        lut_slot,
        lut_bytes: &lut[..len],
    };
    let mut output = [0; EXTENDED_HEADER_LEN + LUT_HEAD_LEN + MAX_LUT_BYTES];
    let written = FlexFraming::write_record(&mut output, 0, &record);
    if lut_slot & LUT_SLOT_RESERVED_BITS != 0 {
        assert!(written == Err(ConfigError::ReservedBits));
        return;
    }
    let total = EXTENDED_HEADER_LEN + LUT_HEAD_LEN + len;
    assert!(written == Ok(total));
    let body = &output[EXTENDED_HEADER_LEN..total];
    let decoded = DisplayLut::decode(body).unwrap();
    assert!(decoded.tail() == &lut[..len]);

    // Flip one bit in the stored CRC or the LUT bytes.
    let index: usize = kani::any();
    kani::assume(index >= LUT_CRC_BODY_OFFSET && index < body.len());
    let bit: u8 = kani::any();
    kani::assume(bit < 8);
    let mut damaged = [0; LUT_HEAD_LEN + MAX_LUT_BYTES];
    damaged[..body.len()].copy_from_slice(body);
    damaged[index] ^= 1 << bit;
    assert!(DisplayLut::decode(&damaged[..body.len()]).err() == Some(ConfigError::InvalidBody));
}

#[kani::proof]
fn proof_tlv_display_ref_zero_copy_bijection() {
    let raw: [u8; DISPLAY_CONFIG_BODY_LEN] = kani::any();
    let view = DisplayConfigRef::decode_ref(&raw);
    assert!(view.is_ok() == DisplayConfig::decode(&raw).is_ok());
    if let Ok(view) = view {
        assert!(view.as_array().as_ptr() == raw.as_ptr());
        let mut out = [0; DISPLAY_CONFIG_BODY_LEN];
        assert!(view.encode(&mut out) == Ok(DISPLAY_CONFIG_BODY_LEN));
        let index: usize = kani::any();
        kani::assume(index < DISPLAY_CONFIG_BODY_LEN);
        assert!(out[index] == raw[index]);
    }
}

#[kani::proof]
#[kani::unwind(3)]
fn proof_flex_framing_step_termination_and_rollback() {
    const MAX_INPUT: usize = 40;
    let input: [u8; MAX_INPUT] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= MAX_INPUT);
    let start = &input[..len];
    let mut cursor = start;
    match FlexFraming::take_next(&mut cursor) {
        Ok(None) => assert!(len == 0),
        Ok(Some(packet)) => {
            let header = if packet.id >= FIRST_EXTENDED_ID {
                EXTENDED_HEADER_LEN
            } else {
                LEGACY_HEADER_LEN
            };
            assert!(cursor.len() + header + packet.body.len() == len);
            // The body is the slice immediately after the header: zero-copy.
            assert!(packet.body.as_ptr() == start[header..].as_ptr());
        }
        Err(_) => {
            assert!(cursor.len() == len);
            assert!(cursor.as_ptr() == start.as_ptr());
        }
    }
}

/// Builder step: one symbolic record takes the builder from empty to a finished
/// envelope whose stored CRC is the running CRC and whose bytes are the record
/// behind its legacy header. Several records are covered by
/// `proof_flex_builder_sequence_and_order`, so no harness hashes more than one
/// symbolic record. The builder's CRC equals the batch CRC of `parse`
/// (`proof_outer_crc_zeroed_length_invariance_and_corruption` checks the batch
/// side symbolically; the integration tests compare builder and batch output).
#[kani::proof]
#[kani::unwind(52)]
fn proof_flex_builder_and_view_roundtrip() {
    const TOTAL: usize =
        OUTER_HEADER_LEN + LEGACY_HEADER_LEN + DISPLAY_CONFIG_BODY_LEN + OUTER_CRC_LEN;
    let display = DisplayConfig::symbolic();
    let mut storage = [0; TOTAL];
    let mut builder = FlexBuilder::new(&mut storage).unwrap();
    assert!(builder.push(&display) == Ok(0));
    let running = builder.running_crc();
    let bytes = builder.finish().unwrap();
    assert!(bytes.len() == TOTAL);
    assert!(u16::from_le_bytes([bytes[TOTAL - 2], bytes[TOTAL - 1]]) == running);
    let body_start = OUTER_HEADER_LEN + LEGACY_HEADER_LEN;
    assert!(&bytes[body_start..TOTAL - OUTER_CRC_LEN] == display.as_bytes());
}

/// Views over a symbolic record: lookup yields the packet number and borrows
/// the body from the input. Kept apart from the CRC proofs so a small unwind
/// bound covers the lookup loop.
#[kani::proof]
#[kani::unwind(5)]
fn proof_tlv_view_zero_copy_lookup() {
    const PACKETS_LEN: usize = LEGACY_HEADER_LEN + DISPLAY_CONFIG_BODY_LEN;
    let seq: u8 = kani::any();
    let body: [u8; DISPLAY_CONFIG_BODY_LEN] = kani::any();
    let mut packets = [0; PACKETS_LEN];
    packets[0] = seq;
    packets[1] = DisplayConfig::<()>::ID;
    packets[LEGACY_HEADER_LEN..].copy_from_slice(&body);
    let found = TlvView::<FlexFraming>::new(&packets)
        .iter_of::<DisplayConfigRef<'_>>()
        .next();
    match found {
        Some(Ok((number, record))) => {
            assert!(DisplayConfig::decode(&body).is_ok());
            assert!(number == seq);
            assert!(record.as_array().as_ptr() == packets[LEGACY_HEADER_LEN..].as_ptr());
        }
        Some(Err(_)) => assert!(DisplayConfig::decode(&body).is_err()),
        None => assert!(false),
    }
}

#[kani::proof]
#[kani::unwind(130)]
fn proof_flex_builder_sequence_and_order() {
    const TOTAL: usize = OUTER_HEADER_LEN
        + LEGACY_HEADER_LEN
        + SYSTEM_CONFIG_BODY_LEN
        + 2 * (LEGACY_HEADER_LEN + DISPLAY_CONFIG_BODY_LEN)
        + OUTER_CRC_LEN;
    let mut storage = [0; TOTAL];
    let mut builder = FlexBuilder::new(&mut storage).unwrap();
    assert!(builder.push(&SystemConfig::zeroed()) == Ok(0));
    assert!(builder.push(&DisplayConfig::zeroed()) == Ok(1));
    assert!(builder.push(&DisplayConfig::zeroed()) == Ok(2));
    assert!(builder.finish().unwrap().len() == TOTAL);

    // A legacy record after a length-prefixed one is out of order.
    let mut small = [0; 64];
    let mut ordered = FlexBuilder::new(&mut small).unwrap();
    let lut = DisplayLutWrite {
        instance_number: 0,
        lut_slot: 0,
        lut_bytes: &[],
    };
    assert!(ordered.push(&lut) == Ok(0));
    assert!(ordered.push(&SystemConfig::zeroed()) == Err(ConfigError::InvalidPacketOrder));
}

/// Preflight capacity includes the trailing CRC: one byte short rejects without writes, while
/// exact capacity admits and validates the complete envelope.
#[kani::proof]
#[kani::unwind(52)]
fn proof_flex_builder_crc_capacity_boundary() {
    const SHORT_CAPACITY: usize = 12;
    const EXACT_CAPACITY: usize = 13;
    const EMPTY_LUT_BODY_LEN: usize = 4;
    const EXTENDED_PACKET_HEADER_LEN: usize = 4;

    assert!(
        OUTER_HEADER_LEN + OUTER_CRC_LEN + EMPTY_LUT_BODY_LEN + EXTENDED_PACKET_HEADER_LEN
            == EXACT_CAPACITY
    );
    let lut = DisplayLutWrite {
        instance_number: 0,
        lut_slot: 0,
        lut_bytes: &[],
    };
    let mut short_storage = [0xa5; SHORT_CAPACITY];
    let mut short_builder = FlexBuilder::new(&mut short_storage).unwrap();
    let crc_before_rejection = short_builder.running_crc();
    assert!(short_builder.push(&lut) == Err(ConfigError::BufferTooShort));
    assert!(short_builder.running_crc() == crc_before_rejection);
    drop(short_builder);
    assert!(short_storage == [0xa5; SHORT_CAPACITY]);

    let mut exact_storage = [0; EXACT_CAPACITY];
    let mut exact_builder = FlexBuilder::new(&mut exact_storage).unwrap();
    assert!(exact_builder.push(&lut) == Ok(0));
    let frame = exact_builder.finish().unwrap();
    assert!(frame.len() == EXACT_CAPACITY);
    assert!(FlexEnvelope::parse_validated(frame).is_ok());
}

/// An unrepresentable extended body is rejected before the encoder callback or output writes.
#[kani::proof]
fn proof_flex_builder_rejects_overflowing_encoded_length() {
    const EXTENDED_PACKET_ID: u8 = 0x80;
    struct OversizedRecord;
    impl TlvEncode<u8> for OversizedRecord {
        const ID: u8 = EXTENDED_PACKET_ID;

        fn encoded_len(&self) -> usize {
            usize::MAX
        }

        fn encode_tlv(&self, _output: &mut [u8]) -> Result<usize, ConfigError> {
            Err(ConfigError::InvalidBody)
        }
    }

    let mut storage = [0xa5; 32];
    let mut builder = FlexBuilder::new(&mut storage).unwrap();
    let crc_before_rejection = builder.running_crc();
    assert!(builder.push(&OversizedRecord) == Err(ConfigError::TooLarge));
    assert!(builder.running_crc() == crc_before_rejection);
    drop(builder);
    assert!(storage == [0xa5; 32]);
}
