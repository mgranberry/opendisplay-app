use crate::config::{ConfigError, ConfigWriter, WriteProgress, WriteReplyError};
use crate::generated::tlv_schema::*;

const ACK: u8 = 0x00;
const NACK: u8 = 0xff;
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
    let Ok(_) = packet.encode(&mut bytes) else {
        panic!("SystemConfig::encode must succeed");
    };
    assert!((bytes[2]) == (flags & 0x07));
    assert!((SystemConfig::decode(&bytes)) == (Ok(packet)));
    bytes[2] |= 0x80;
    let Ok(tolerated) = SystemConfig::decode(&bytes) else {
        panic!("SystemConfig::decode must tolerate reserved bits");
    };
    assert!((tolerated.as_bytes()[2]) == (bytes[2]));
    assert!((tolerated.validate_reserved_bits()) == (Err(ConfigError::ReservedBits)));
    let expected_byte = bytes[2];
    assert!((tolerated.encode(&mut bytes)) == (Ok(SystemConfig::<()>::HEAD_LEN)));
    assert!((bytes[2]) == (expected_byte));
    assert!((tolerated.encode_strict(&mut bytes)) == (Err(ConfigError::ReservedBits)));
}

/// Prove a generated setter masks its field against an independently pinned
/// wire mask, decode preserves reserved bits, and encode rejects them.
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
            let Ok(tolerated) = $packet::decode(&bytes) else {
                panic!("decode must tolerate reserved bits");
            };
            assert!(tolerated.as_bytes()[FIELD_OFFSET] == bytes[FIELD_OFFSET]);
            assert!((tolerated.validate_reserved_bits()) == (Err(ConfigError::ReservedBits)));
            let expected_byte = bytes[FIELD_OFFSET];
            assert!((tolerated.encode(&mut bytes)) == (Ok($packet::<()>::HEAD_LEN)));
            assert!(bytes[FIELD_OFFSET] == expected_byte);
            assert!((tolerated.encode_strict(&mut bytes)) == (Err(ConfigError::ReservedBits)));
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
    let Ok(decoded) = DisplayLut::decode(&body) else {
        panic!("DisplayLut::decode must succeed");
    };
    let mut encoded = [0; DisplayLut::HEAD_LEN];
    if slot & !SLOT_MASK != 0 {
        assert!(matches!(
            decoded.validate_reserved_bits(),
            Err(ConfigError::ReservedBits)
        ));
        assert!(decoded.encode(&mut encoded) == Ok(DisplayLut::HEAD_LEN));
        assert!(encoded[SLOT_OFFSET] == slot);
        assert!(matches!(
            decoded.encode_strict(&mut encoded),
            Err(ConfigError::ReservedBits)
        ));
    } else {
        assert!(decoded.encode(&mut encoded) == Ok(DisplayLut::HEAD_LEN));
        assert!(encoded[SLOT_OFFSET] == slot);
        body[SLOT_OFFSET] |= RESERVED_SLOT_BIT;
        let Ok(tolerated) = DisplayLut::decode(&body) else {
            panic!("DisplayLut::decode must tolerate reserved slot bit");
        };
        assert!(matches!(
            tolerated.validate_reserved_bits(),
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
    let Ok(decoded) = DisplayCalibration::decode(&body[..body_length]) else {
        panic!("DisplayCalibration::decode must succeed");
    };
    let mut encoded = [0; DisplayCalibration::HEAD_LEN + 14];
    if flags & !FLAGS_MASK != 0 {
        assert!(matches!(
            decoded.validate_reserved_bits(),
            Err(ConfigError::ReservedBits)
        ));
        assert!(decoded.encode(&mut encoded) == Ok(body_length));
        assert!(encoded[FLAGS_OFFSET] == flags);
        assert!(matches!(
            decoded.encode_strict(&mut encoded),
            Err(ConfigError::ReservedBits)
        ));
    } else {
        assert!(decoded.encode(&mut encoded) == Ok(body_length));
        assert!(encoded[FLAGS_OFFSET] == flags);
        body[FLAGS_OFFSET] |= RESERVED_FLAG_BIT;
        let Ok(tolerated) = DisplayCalibration::decode(&body[..body_length]) else {
            panic!("DisplayCalibration::decode must tolerate reserved flag bit");
        };
        assert!(matches!(
            tolerated.validate_reserved_bits(),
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
    let Ok(decoded) = DisplayPanel::decode(&body) else {
        panic!("DisplayPanel::decode must succeed");
    };
    let mut encoded = [0; DisplayPanel::HEAD_LEN];
    if flags & !FLAGS_MASK != 0 {
        assert!(matches!(
            decoded.validate_reserved_bits(),
            Err(ConfigError::ReservedBits)
        ));
        assert!(decoded.encode(&mut encoded) == Ok(DisplayPanel::HEAD_LEN));
        assert!(encoded[FLAGS_OFFSET] == flags);
        assert!(matches!(
            decoded.encode_strict(&mut encoded),
            Err(ConfigError::ReservedBits)
        ));
    } else {
        assert!(decoded.encode(&mut encoded) == Ok(DisplayPanel::HEAD_LEN));
        assert!(encoded[FLAGS_OFFSET] == flags);
        body[FLAGS_OFFSET] |= RESERVED_FLAG_BIT;
        let Ok(tolerated) = DisplayPanel::decode(&body) else {
            panic!("DisplayPanel::decode must tolerate reserved flag bit");
        };
        assert!(matches!(
            tolerated.validate_reserved_bits(),
            Err(ConfigError::ReservedBits)
        ));
    }
}

#[kani::proof]
#[kani::unwind(16)]
fn proof_config_writer_201_byte_chunk_and_ack_state() {
    // The fixture is a fixed, valid frame whose CRC is independently pinned
    // above; exercise the post-validation writer state machine here. The
    // public constructor's CRC/TLV checks remain covered by integration tests.
    let mut writer = ConfigWriter::from_validated_for_proof(&CONFIG_201_BYTES);
    let mut frame_storage = [0; CONFIG_FIRST_FRAME_LEN];
    let Ok(Some(first)) = writer.next_frame(&mut frame_storage) else {
        panic!("first config frame must be emitted");
    };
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

    let Ok(Some(last)) = writer.next_frame(&mut frame_storage) else {
        panic!("last config frame must be emitted");
    };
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
            let Ok(Some(frame)) = writer.next_frame(&mut output) else {
                panic!("single config frame must be emitted");
            };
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
                let Ok(len) = packet.encode(&mut encoded) else {
                    panic!("decoded packet must re-encode within bound");
                };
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
    // OD-125: reserved flag bits are accepted for forward compatibility and
    // preserved verbatim on round-trip; genuine truncation is still rejected.
    let Ok(packet) = DisplayMode::decode(&bytes) else {
        panic!("expected valid display mode");
    };
    let mut encoded = [0; BODY_LEN];
    assert!(packet.encode(&mut encoded) == Ok(BODY_LEN));
    let index = usize::from(kani::any::<u8>());
    kani::assume(index < BODY_LEN);
    assert!(encoded[index] == bytes[index]);
    assert!(DisplayMode::decode(&bytes[..SEQUENCE_OFFSET]) == Err(ConfigError::InvalidBody));
    kani::cover!(flags & RESERVED_FLAGS != 0);
}

variable_roundtrip!(proof_tlv_lut, DisplayLut, 8);
variable_roundtrip!(proof_tlv_calibration, DisplayCalibration, 18);
variable_roundtrip!(proof_tlv_panel, DisplayPanel, 17);
variable_roundtrip!(proof_tlv_actions, ActionTable, 20);

// --- Zero-copy TLV views, CRC engine and Flex builder ---------------------------

macro_rules! continuation_boundary_proof {
    ($name:ident, $size:literal) => {
        #[kani::proof]
        #[kani::unwind(16)]
        fn $name() {
            let config: [u8; $size] = kani::any();
            let witness = usize::from(kani::any::<u8>());
            kani::assume(witness < 200);
            let mut writer = ConfigWriter::from_validated_for_proof(&config);
            let mut output = [0; 204];
            let Ok(Some(first)) = writer.next_frame(&mut output) else {
                panic!("first continuation frame must be emitted");
            };
            assert_eq!(first.opcode, 0x0041);
            assert_eq!(first.bytes.len(), 204);
            assert_eq!(&first.bytes[..2], &[0x00, 0x41]);
            assert_eq!(&first.bytes[2..4], &($size as u16).to_le_bytes());
            assert_eq!(first.bytes[4 + witness], config[witness]);
            assert_eq!(
                writer.accept_response(&[ACK, CONFIG_WRITE]),
                Ok(WriteProgress::ChunkAccepted)
            );
            let Ok(Some(second)) = writer.next_frame(&mut output) else {
                panic!("second continuation frame must be emitted");
            };
            assert_eq!(second.opcode, 0x0042);
            assert_eq!(second.bytes.len(), 202);
            assert_eq!(&second.bytes[..2], &[0x00, 0x42]);
            assert_eq!(second.bytes[2 + witness], config[200 + witness]);
            if $size == 400 {
                assert_eq!(
                    writer.accept_response(&[ACK, CONFIG_CHUNK]),
                    Ok(WriteProgress::Complete)
                );
            } else {
                assert_eq!(
                    writer.accept_response(&[ACK, CONFIG_CHUNK]),
                    Ok(WriteProgress::ChunkAccepted)
                );
                let Ok(Some(last)) = writer.next_frame(&mut output) else {
                    panic!("final continuation frame must be emitted");
                };
                assert_eq!(last.bytes, &[0, CONFIG_CHUNK, config[400]]);
                assert_eq!(
                    writer.accept_response(&[ACK, CONFIG_CHUNK]),
                    Ok(WriteProgress::Complete)
                );
            }
            assert_eq!(writer.next_frame(&mut output), Ok(None));
        }
    };
}

continuation_boundary_proof!(proof_config_writer_400_bytes, 400);
continuation_boundary_proof!(proof_config_writer_401_bytes, 401);

#[kani::proof]
#[kani::unwind(12)]
fn proof_action_single_entry_bounds() {
    const HEADER: usize = 6;
    const STEP_BYTES: usize = 4;
    const MAX_STEPS: u8 = 8;
    let steps: u8 = kani::any();
    let flags: u8 = kani::any();
    kani::assume(steps <= MAX_STEPS);
    let length = HEADER + usize::from(steps) * STEP_BYTES;
    let mut body = [0; HEADER + 8 * STEP_BYTES];
    body[0] = length as u8;
    body[4] = flags;
    body[5] = steps;
    let result = ActionTable::decode(&body[..length]);
    // OD-125: reserved flag bits are accepted and preserved on round-trip;
    // declared length exceeding remaining bytes is still rejected.
    let Ok(table) = result else {
        panic!("expected valid action table");
    };
    let mut encoded = [0; HEADER + 8 * STEP_BYTES];
    assert!(table.encode(&mut encoded) == Ok(length));
    let witness = usize::from(kani::any::<u8>());
    kani::assume(witness < length);
    assert!(encoded[witness] == body[witness]);
    if steps > 0 {
        assert!(ActionTable::decode(&body[..length - 1]) == Err(ConfigError::InvalidBody));
    }
    kani::cover!(steps == 8 && flags == 0);
    kani::cover!(steps == 8 && flags == 2);
}

#[kani::proof]
#[kani::unwind(12)]
fn proof_calibration_entry_counts_and_white_point() {
    const HEAD: usize = 4;
    const ENTRY: usize = 8;
    const WHITE_POINT: usize = 6;
    let entries: u8 = kani::any();
    let white: bool = kani::any();
    kani::assume((1..=32).contains(&entries));
    let length = HEAD + usize::from(entries) * ENTRY + if white { WHITE_POINT } else { 0 };
    let mut body = [0; HEAD + 32 * ENTRY + WHITE_POINT];
    body[2] = if white { 8 } else { 0 };
    body[3] = entries;
    let Ok(calibration) = DisplayCalibration::decode(&body[..length]) else {
        panic!("DisplayCalibration::decode must succeed");
    };
    assert_eq!(calibration.entry_count(), entries);
    assert_eq!(calibration.tail().len(), length - HEAD);
    assert_eq!(
        DisplayCalibration::decode(&body[..length - 1]),
        Err(ConfigError::InvalidBody)
    );
    kani::cover!(entries == 32 && white);
}

#[kani::proof]
fn proof_action_rejects_nine_steps() {
    const HEADER: usize = 6;
    const STEP_BYTES: usize = 4;
    const NINE_STEPS: u8 = 9;
    let mut body = [0; HEADER + 9 * STEP_BYTES];
    body[0] = body.len() as u8;
    body[5] = NINE_STEPS;
    assert_eq!(ActionTable::decode(&body), Err(ConfigError::InvalidBody));
}

#[kani::proof]
fn proof_calibration_rejects_zero_or_33_entries() {
    const HEAD: usize = 4;
    const ENTRY: usize = 8;
    let too_many: bool = kani::any();
    let entries: u8 = if too_many { 33 } else { 0 };
    let mut body = [0; HEAD + 33 * ENTRY];
    body[3] = entries;
    let length = HEAD + usize::from(entries) * ENTRY;
    assert_eq!(
        DisplayCalibration::decode(&body[..length]),
        Err(ConfigError::InvalidBody)
    );
    kani::cover!(too_many);
    kani::cover!(!too_many);
}

#[kani::proof]
#[kani::unwind(10)]
fn proof_panel_acceptance_matches_minimum_tail_length_and_flags() {
    const HEAD: usize = 13;
    const FLAGS_OFFSET: usize = 1;
    const SLEEP_LENGTH_OFFSET: usize = 12;
    const MAX_TAIL: usize = 8;
    let declared: u8 = kani::any();
    let flags: u8 = kani::any();
    let actual: u8 = kani::any();
    kani::assume(actual <= MAX_TAIL as u8);
    let mut body = [0; HEAD + MAX_TAIL];
    body[FLAGS_OFFSET] = flags;
    body[SLEEP_LENGTH_OFFSET] = declared;
    let decoded = DisplayPanel::decode(&body[..HEAD + usize::from(actual)]);
    // OD-125: reserved flag bits are accepted and preserved on round-trip;
    // declared sleep sequence exceeding actual tail length is still rejected.
    let valid = declared <= actual;
    assert!(decoded.is_ok() == valid);
    if let Ok(panel) = decoded {
        let mut encoded = [0; HEAD + MAX_TAIL];
        let total_len = HEAD + usize::from(actual);
        assert!(panel.encode(&mut encoded) == Ok(total_len));
        assert!(encoded[FLAGS_OFFSET] == flags);
    }
    kani::cover!(valid && actual == MAX_TAIL as u8);
    kani::cover!(valid && declared < actual && flags == 0);
    kani::cover!(declared > actual && flags == 0);
    kani::cover!(valid && declared == actual && flags == 0x08);
}

#[kani::proof]
#[kani::unwind(10)]
fn proof_display_mode_sequence_and_extension_acceptance() {
    const HEAD: usize = 37;
    const SEQUENCE_LENGTH_OFFSET: usize = 35;
    const MAX_TAIL: usize = 4;
    let sequence_len: u8 = kani::any();
    let tail_len: u8 = kani::any();
    kani::assume(sequence_len <= 6 && tail_len <= MAX_TAIL as u8);
    let tail: [u8; MAX_TAIL] = kani::any();
    let mut body = [0; HEAD + MAX_TAIL];
    body[SEQUENCE_LENGTH_OFFSET] = sequence_len;
    body[HEAD..].copy_from_slice(&tail);
    let actual_len = usize::from(tail_len);
    let declared_len = usize::from(sequence_len);
    let expected_valid = declared_len <= actual_len;
    let decoded = DisplayMode::decode(&body[..HEAD + actual_len]);
    assert!(decoded.is_ok() == expected_valid);
    if let Ok(mode) = decoded {
        let mut encoded = [0; HEAD + MAX_TAIL];
        let total_len = HEAD + actual_len;
        assert!(mode.encode(&mut encoded) == Ok(total_len));
        let witness = usize::from(kani::any::<u8>());
        if actual_len > 0 {
            kani::assume(witness < actual_len);
            assert!(encoded[HEAD + witness] == tail[witness]);
        }
    }
    kani::cover!(sequence_len == 4 && tail_len == 4);
    kani::cover!(sequence_len == 5 && tail_len == 4);
    kani::cover!(sequence_len == 0 && tail_len >= 2 && tail[0] == 1 && tail[1] == 0xf8);
}
