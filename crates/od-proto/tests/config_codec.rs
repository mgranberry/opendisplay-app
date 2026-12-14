use od_proto::config::{config_crc, decode_config, ConfigError};
use od_proto::config::{
    crc16_ccitt_false, encode_config, DisplayLutWrite, FlexBuilder, FlexEnvelope, TlvEncode,
};
use od_proto::generated::tlv_schema::{
    DisplayConfig, DisplayConfigMut, DisplayConfigRef, DisplayLut, SystemConfigRef,
};
use od_proto::generated::tlv_schema::{ManufacturerData, PowerOption, SystemConfig};

#[test]
fn upstream_crc_vectors_and_outer_length() {
    assert_eq!(config_crc(&[0, 0, 1]), Ok(0xdcbd));
    assert_eq!(config_crc(&[0x2a, 0, 1, 0xaa, 0xbb]), Ok(0xc239));
    let frame = [7, 0, 1, 0xaa, 0xbb, 0x39, 0xc2];
    assert_eq!(decode_config(&frame), Ok(&[0xaa, 0xbb][..]));
    let mut damaged = frame;
    damaged[3] ^= 1;
    assert_eq!(decode_config(&damaged), Err(ConfigError::InvalidCrc));
}

fn valid_config(total_len: usize) -> std::vec::Vec<u8> {
    let mut config = std::vec![0; total_len];
    config[2] = 1;
    let packet_body_len = total_len - 9;
    config[3] = 0;
    config[4] = 0x80; // Unknown extended record retained as opaque bytes.
    config[5..7].copy_from_slice(&(packet_body_len as u16).to_le_bytes());
    let crc = config_crc(&config[..total_len - 2]).unwrap();
    config[total_len - 2..].copy_from_slice(&crc.to_le_bytes());
    config
}

#[test]
fn config_writer_chunk_boundaries_and_clear_command() {
    use od_proto::config::{ConfigWriter, WriteProgress, CONFIG_CLEAR_COMMAND};
    for (size, expected_frames) in [(199, 1), (200, 1), (201, 2), (400, 2), (401, 3)] {
        let config = valid_config(size);
        let mut writer = ConfigWriter::new(&config).unwrap();
        let mut storage = [0; 204];
        let mut frames = std::vec::Vec::new();
        while let Some(frame) = writer.next_frame(&mut storage).unwrap() {
            frames.push((frame.opcode, frame.bytes.to_vec()));
            let response = match frame.opcode {
                0x0041 => [0x00, 0x41],
                _ => [0x00, 0x42],
            };
            let progress = writer.accept_response(&response).unwrap();
            assert_eq!(
                progress,
                if frames.len() == expected_frames {
                    WriteProgress::Complete
                } else {
                    WriteProgress::ChunkAccepted
                }
            );
        }
        assert_eq!(frames.len(), expected_frames);
        assert_eq!(
            frames
                .iter()
                .map(|(_, bytes)| bytes.len() - 2)
                .sum::<usize>(),
            size + usize::from(size > 200) * 2
        );
        if size <= 200 {
            assert_eq!(frames[0].0, 0x0041);
            assert_eq!(&frames[0].1[..2], &[0x00, 0x41]);
            assert_eq!(&frames[0].1[2..], config);
        } else {
            assert_eq!(frames[0].0, 0x0041);
            assert_eq!(frames[0].1.len(), 204);
            assert_eq!(&frames[0].1[..2], &[0x00, 0x41]);
            assert_eq!(&frames[0].1[2..4], &(size as u16).to_le_bytes());
            assert_eq!(&frames[0].1[4..], &config[..200]);
            assert!(frames[1..]
                .iter()
                .all(|(opcode, bytes)| *opcode == 0x0042 && bytes.len() <= 202));
            let reconstructed: std::vec::Vec<u8> = frames[0].1[4..]
                .iter()
                .chain(frames[1..].iter().flat_map(|(_, bytes)| bytes[2..].iter()))
                .copied()
                .collect();
            assert_eq!(reconstructed, config);
        }
    }
    assert_eq!(CONFIG_CLEAR_COMMAND, [0x00, 0x45]);
}

#[test]
fn config_writer_rejects_bad_crc_and_undersized_frame_storage_without_advancing() {
    use od_proto::config::{ConfigError, ConfigWriter, WriteProgress};
    let mut config = valid_config(201);
    config[3] ^= 1;
    assert_eq!(
        ConfigWriter::new(&config).err(),
        Some(ConfigError::InvalidCrc)
    );

    let config = valid_config(201);
    let mut writer = ConfigWriter::new(&config).unwrap();
    let mut too_small = [0; 201];
    assert_eq!(
        writer.next_frame(&mut too_small),
        Err(ConfigError::BufferTooShort)
    );
    let mut enough = [0; 204];
    let first = writer.next_frame(&mut enough).unwrap().unwrap();
    assert_eq!(first.opcode, 0x0041);
    assert_eq!(first.bytes.len(), 204);
    assert_eq!(
        writer.next_frame(&mut enough),
        Err(ConfigError::AwaitingResponse)
    );
    assert!(writer.accept_response(&[0x00, 0x41, 0x7f]).is_err());
    assert_eq!(
        writer.next_frame(&mut enough),
        Err(ConfigError::AwaitingResponse)
    );
    assert_eq!(
        writer.accept_response(&[0x00, 0x41]),
        Ok(WriteProgress::ChunkAccepted)
    );
    let final_chunk = writer.next_frame(&mut enough).unwrap().unwrap();
    assert_eq!(final_chunk.opcode, 0x0042);
    assert_eq!(
        writer.accept_response(&[0xff, 0x42, 0x01, 0x00]),
        Ok(WriteProgress::Rejected {
            opcode: 0x0042,
            details: &[0x01, 0x00]
        })
    );
    assert_eq!(writer.next_frame(&mut enough), Err(ConfigError::Failed));
}

#[test]
fn config_clear_reply_is_separate_and_reports_acceptance_or_rejection() {
    use od_proto::config::{decode_config_clear_reply, WriteProgress, CONFIG_CLEAR_COMMAND};
    assert_eq!(CONFIG_CLEAR_COMMAND, [0x00, 0x45]);
    assert_eq!(
        decode_config_clear_reply(&[0x00, 0x45]),
        Ok(WriteProgress::Complete)
    );
    assert_eq!(
        decode_config_clear_reply(&[0xff, 0x45]),
        Ok(WriteProgress::Rejected {
            opcode: 0x45,
            details: &[]
        })
    );
    assert_eq!(
        decode_config_clear_reply(&[0x00, 0x45, 0x00, 0x00]),
        Ok(WriteProgress::Complete)
    );
    assert!(decode_config_clear_reply(&[0x00, 0x41]).is_err());
}

#[test]
fn config_encoding_and_write_limit_boundaries() {
    use od_proto::config::{encode_config, ConfigWriter};
    let largest_packets = valid_config(4000);
    let packets = decode_config(&largest_packets).unwrap();
    let mut encoded = std::vec![0; 4000];
    let encoded_len = encode_config(packets, &mut encoded).unwrap();
    assert_eq!(encoded_len, 4000);
    assert_eq!(&encoded[..2], &4000u16.to_le_bytes());
    assert_eq!(decode_config(&encoded[..encoded_len]).unwrap(), packets);
    assert!(ConfigWriter::new(&encoded[..encoded_len]).is_ok());

    let oversized = valid_config(4001);
    assert_eq!(
        ConfigWriter::new(&oversized).err(),
        Some(ConfigError::TooLarge)
    );
}

#[test]
fn new_config_requires_extended_records_last_but_reads_keep_legacy_compatibility() {
    use od_proto::config::{encode_config, ConfigError, ConfigWriter};
    let mut system_body = [0; SystemConfig::<()>::HEAD_LEN];
    SystemConfig::zeroed().encode(&mut system_body).unwrap();
    let mut packets = std::vec![0, SystemConfig::<()>::ID];
    packets.extend_from_slice(&system_body);
    packets.extend_from_slice(&[0, 0x80, 0, 0]);
    packets.extend_from_slice(&[0, SystemConfig::<()>::ID]);
    packets.extend_from_slice(&system_body);
    let mut output = std::vec![0; 128];
    assert_eq!(
        encode_config(&packets, &mut output),
        Err(ConfigError::InvalidPacketOrder)
    );
    assert!(od_proto::config::validate_config_packets(&packets).is_ok());
    let total_len = 3 + packets.len() + 2;
    let mut legacy_config = std::vec![0; total_len];
    legacy_config[2] = 1;
    legacy_config[3..3 + packets.len()].copy_from_slice(&packets);
    let crc = config_crc(&legacy_config[..total_len - 2]).unwrap();
    legacy_config[total_len - 2..].copy_from_slice(&crc.to_le_bytes());
    assert!(decode_config(&legacy_config).is_ok());
    assert_eq!(
        ConfigWriter::new(&legacy_config).err(),
        Some(ConfigError::InvalidPacketOrder)
    );
}

#[test]
fn fixed_body_roundtrip_and_checked_buffer() {
    let mut power = PowerOption::zeroed();
    power.set_battery_capacity_mah(0x123456).unwrap();
    let mut body = [0; PowerOption::<()>::HEAD_LEN];
    assert_eq!(power.encode(&mut body), Ok(PowerOption::<()>::HEAD_LEN));
    assert_eq!(&body[1..4], &[0x56, 0x34, 0x12]);
    assert_eq!(PowerOption::decode(&body), Ok(power));
    assert_eq!(
        power.encode(&mut body[..2]),
        Err(ConfigError::BufferTooShort)
    );
    assert_eq!(
        power.set_battery_capacity_mah(0x1000000),
        Err(ConfigError::InvalidBody)
    );
    assert_eq!(
        SystemConfig::decode(&[0; SystemConfig::<()>::HEAD_LEN]),
        Ok(SystemConfig::zeroed())
    );
    assert_eq!(
        ManufacturerData::decode(&[0; ManufacturerData::<()>::HEAD_LEN]),
        Ok(ManufacturerData::zeroed())
    );
}

#[test]
fn packet_framing_retains_number_and_unknown_extension() {
    use od_proto::config::PacketReader;
    let mut bytes = [0u8; 28];
    bytes[0] = 7;
    bytes[1] = 1;
    bytes[24..].copy_from_slice(&[4, 0xb3, 0, 0]);
    let mut packets = PacketReader::new(&bytes);
    let first = packets.next_packet().unwrap().unwrap();
    assert_eq!((first.number, first.id, first.body.len()), (7, 1, 22));
    let second = packets.next_packet().unwrap().unwrap();
    assert_eq!((second.number, second.id, second.body.len()), (4, 0xb3, 0));
    assert_eq!(packets.next_packet(), Ok(None));
    let mut unknown = PacketReader::new(&[0, 0x22, 0xaa]);
    assert_eq!(unknown.next_packet(), Err(ConfigError::UnknownPacket));
    assert_eq!(unknown.remaining(), &[0, 0x22, 0xaa]);
}

#[test]
fn calibration_and_lut_tail_validation() {
    use od_proto::generated::tlv_schema::{DisplayCalibration, DisplayLut};
    let mut calibration = [0u8; 18];
    calibration[2] = 8;
    calibration[3] = 1;
    assert!(DisplayCalibration::decode(&calibration).is_ok());
    assert_eq!(
        DisplayCalibration::decode(&calibration[..17]),
        Err(ConfigError::InvalidBody)
    );
    calibration[2] = 0;
    assert!(DisplayCalibration::decode(&calibration[..12]).is_ok());
    // CRC16/CCITT-FALSE of "123456789" is 0x29b1.
    let lut = [
        0, 0, 0xb1, 0x29, b'1', b'2', b'3', b'4', b'5', b'6', b'7', b'8', b'9',
    ];
    assert!(DisplayLut::decode(&lut).is_ok());
    let mut corrupt = lut;
    corrupt[4] ^= 1;
    assert_eq!(DisplayLut::decode(&corrupt), Err(ConfigError::InvalidBody));
}

#[test]
fn packed_bits_and_reserved_bytes() {
    let mut bytes = [0; SystemConfig::<()>::HEAD_LEN];
    bytes[2] = 0b101;
    bytes[5] = 0x97;
    let mut packet = SystemConfig::decode(&bytes).unwrap();
    assert_eq!(packet.communication_modes(), 0b101);
    packet.set_ic_type(0x1234);
    let mut out = [0; SystemConfig::<()>::HEAD_LEN];
    packet.encode(&mut out).unwrap();
    assert_eq!(out[5], 0x97);
    assert_eq!(&out[..3], &[0x34, 0x12, 0b101]);
    bytes[2] |= 0x80;
    let decoded = SystemConfig::decode(&bytes).unwrap();
    assert_eq!(decoded.as_bytes()[2], bytes[2]);
    assert_eq!(
        decoded.validate_reserved_bits(),
        Err(ConfigError::ReservedBits)
    );
    assert_eq!(decoded.encode(&mut out), Ok(SystemConfig::<()>::HEAD_LEN));
    assert_eq!(out[2], bytes[2]);
    assert_eq!(
        decoded.encode_strict(&mut out),
        Err(ConfigError::ReservedBits)
    );
}

#[test]
fn forward_compatible_decode_preserves_future_reserved_bits_and_fields() {
    use od_proto::config::{config_crc, FlexEnvelope};
    use od_proto::generated::tlv_schema::PowerOption;

    // SystemConfig with post-2.11 sleep_hold_pins=[5, 12] and sleep_hold_high=0x03
    // in bytes 5..20, plus PowerOption with sleep_flags=0x01.
    let mut sys_body = [0u8; SystemConfig::<()>::HEAD_LEN];
    sys_body[0] = 3; // ESP32-C3
    sys_body[2] = 1; // BLE
    sys_body[5] = 5;
    sys_body[6] = 12;
    sys_body[13] = 0x03;

    let mut pwr_body = [0u8; PowerOption::<()>::HEAD_LEN];
    pwr_body[0] = 1;
    pwr_body[7] = 0x01; // OD_SLEEP_FLAG_BUTTON_WAKE_DISABLE

    let total = 3 + (2 + sys_body.len()) + (2 + pwr_body.len()) + 2;
    let mut raw = [0u8; 64];
    raw[2] = 1;
    let mut pos = 3;
    raw[pos] = 0;
    raw[pos + 1] = SystemConfig::<()>::ID;
    raw[pos + 2..pos + 2 + sys_body.len()].copy_from_slice(&sys_body);
    pos += 2 + sys_body.len();
    raw[pos] = 1;
    raw[pos + 1] = PowerOption::<()>::ID;
    raw[pos + 2..pos + 2 + pwr_body.len()].copy_from_slice(&pwr_body);
    pos += 2 + pwr_body.len();
    let crc = config_crc(&raw[..pos]).unwrap();
    raw[pos..total].copy_from_slice(&crc.to_le_bytes());
    raw[..2].copy_from_slice(&(total as u16).to_le_bytes());

    let env = FlexEnvelope::parse_validated(&raw[..total]).unwrap();
    let sys_decoded = env.tlvs().get::<SystemConfig>().unwrap().unwrap();
    assert_eq!(sys_decoded.as_bytes()[5], 5);
    assert_eq!(sys_decoded.as_bytes()[6], 12);
    assert_eq!(sys_decoded.as_bytes()[13], 0x03);
    let pwr_decoded = env.tlvs().get::<PowerOption>().unwrap().unwrap();
    assert_eq!(pwr_decoded.as_bytes()[7], 0x01);
}

#[test]
fn extended_reserved_bits_are_checked() {
    use od_proto::generated::tlv_schema::{ActionTable, DisplayCalibration, DisplayMode};
    let mut mode = [0u8; 39];
    mode[37] = 1;
    mode[38] = 0x80;
    assert!(DisplayMode::decode(&mode).is_ok());
    assert_eq!(
        DisplayMode::decode(&mode[..36]),
        Err(ConfigError::InvalidBody)
    );
    let mut truncated_seq = [0u8; 39];
    truncated_seq[35] = 5;
    assert_eq!(
        DisplayMode::decode(&truncated_seq),
        Err(ConfigError::InvalidBody)
    );
    mode[37] = 2;
    assert!(DisplayMode::decode(&mode).is_ok());
    assert!(ActionTable::decode(&[6, 0, 0, 0, 2, 0]).is_ok());
    assert!(ActionTable::decode(&[6, 0, 0, 0, 1, 0]).is_ok());
    assert!(ActionTable::decode(&[6, 0, 0, 0, 1, 0, 0xaa]).is_ok());
    assert_eq!(
        ActionTable::decode(&[6, 0, 0, 0, 0, 1]),
        Err(ConfigError::InvalidBody)
    );
    assert_eq!(
        ActionTable::decode(&[10, 0, 0, 0, 0, 1]),
        Err(ConfigError::InvalidBody)
    );

    let mut cal = [0u8; 13];
    cal[3] = 1; // 1 entry = 8 tail bytes + 1 trailing future byte.
    assert!(DisplayCalibration::decode(&cal).is_ok());
    cal[2] = 0x10; // Future calibration flag bit outside 0x0f.
    let decoded_cal = DisplayCalibration::decode(&cal).unwrap();
    assert_eq!(
        decoded_cal.validate_reserved_bits(),
        Err(ConfigError::ReservedBits)
    );
    let mut cal_out = [0u8; 13];
    assert_eq!(decoded_cal.encode(&mut cal_out), Ok(13));
    assert_eq!(cal_out[2], 0x10);
    assert_eq!(
        decoded_cal.encode_strict(&mut cal_out),
        Err(ConfigError::ReservedBits)
    );
    assert_eq!(
        DisplayCalibration::decode(&cal[..11]),
        Err(ConfigError::InvalidBody)
    );
}

// --- Flex builder, envelope and TLV view -------------------------------------

const LUT_BYTES: [u8; 5] = [0x10, 0x20, 0x30, 0x40, 0x50];
const LUT_INSTANCE: u8 = 3;
const LUT_SLOT: u8 = 0x01;
/// Wire ID of DisplayLut and the first ID that uses a `u16` length prefix.
const LUT_ID: u8 = 0xaf;
/// Wire offset of the inner CRC16 inside a DisplayLut body, after instance and slot.
const LUT_CRC_BODY_OFFSET: usize = 2;
const LEGACY_HEADER_LEN: usize = 2;
const EXTENDED_HEADER_LEN: usize = 4;
const OUTER_HEADER_LEN: usize = 3;

fn build_sample(storage: &mut [u8]) -> &[u8] {
    let mut display = DisplayConfig::zeroed();
    display.set_instance_number(0);
    let mut builder = FlexBuilder::new(storage).unwrap();
    assert_eq!(builder.push(&SystemConfig::zeroed()), Ok(0));
    assert_eq!(builder.push(&display), Ok(1));
    let lut = DisplayLutWrite {
        instance_number: LUT_INSTANCE,
        lut_slot: LUT_SLOT,
        lut_bytes: &LUT_BYTES,
    };
    assert_eq!(builder.push(&lut), Ok(2));
    builder.finish().unwrap()
}

#[test]
fn builder_output_parses_and_views_zero_copy() {
    let mut storage = [0u8; 400];
    let bytes = build_sample(&mut storage);
    let envelope = FlexEnvelope::parse_validated(bytes).unwrap();
    assert_eq!(envelope.raw(), bytes);
    assert_eq!(
        envelope.stored_crc(),
        u16::from_le_bytes([bytes[bytes.len() - 2], bytes[bytes.len() - 1]])
    );
    let view = envelope.tlvs();
    let system = view.get::<SystemConfigRef<'_>>().unwrap().unwrap();
    assert_eq!(system.as_bytes(), &[0; 22]);
    let displays: std::vec::Vec<_> = view
        .iter_of::<DisplayConfigRef<'_>>()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(displays.len(), 1);
    assert_eq!(displays[0].0, 1);
    let luts: std::vec::Vec<_> = view
        .iter_of::<DisplayLut<'_>>()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(luts.len(), 1);
    assert_eq!(luts[0].0, 2);
    assert_eq!(luts[0].1.tail(), &LUT_BYTES);
    assert_eq!(luts[0].1.instance_number(), LUT_INSTANCE);
}

#[test]
fn builder_matches_batch_encoder() {
    let mut storage = [0u8; 400];
    let built = build_sample(&mut storage).to_vec();
    let packets = &built[OUTER_HEADER_LEN..built.len() - 2];
    let mut batch = [0u8; 400];
    let len = encode_config(packets, &mut batch).unwrap();
    assert_eq!(&batch[..len], &built[..]);
}

#[test]
fn outer_and_inner_crc_corruption() {
    let mut storage = [0u8; 400];
    let good = build_sample(&mut storage).to_vec();

    let mut outer = good.clone();
    outer[OUTER_HEADER_LEN + LEGACY_HEADER_LEN] ^= 1;
    assert_eq!(FlexEnvelope::parse(&outer), Err(ConfigError::InvalidCrc));

    // Corrupt a LUT byte, then restamp the outer CRC so only the inner CRC is wrong.
    let mut inner = good.clone();
    let last_payload = inner.len() - 2 - 1;
    inner[last_payload] ^= 1;
    let crc = config_crc(&inner[..inner.len() - 2]).unwrap();
    let crc_at = inner.len() - 2;
    inner[crc_at..].copy_from_slice(&crc.to_le_bytes());
    assert!(FlexEnvelope::parse(&inner).is_ok());
    assert_eq!(
        FlexEnvelope::parse_validated(&inner),
        Err(ConfigError::InvalidBody)
    );

    // The stamped inner CRC covers only the LUT bytes.
    let lut_record_start = good.len() - 2 - (EXTENDED_HEADER_LEN + 4 + LUT_BYTES.len());
    let crc_offset = lut_record_start + EXTENDED_HEADER_LEN + LUT_CRC_BODY_OFFSET;
    assert_eq!(good[lut_record_start + 1], LUT_ID);
    assert_eq!(
        &good[crc_offset..crc_offset + 2],
        &crc16_ccitt_false(&LUT_BYTES).to_le_bytes()
    );
}

#[test]
fn zeroed_and_mismatched_length_header() {
    let mut storage = [0u8; 400];
    let mut bytes = build_sample(&mut storage).to_vec();
    bytes[..2].copy_from_slice(&0u16.to_le_bytes());
    assert!(decode_config(&bytes).is_ok());
    let wrong = (bytes.len() as u16 + 1).to_le_bytes();
    bytes[..2].copy_from_slice(&wrong);
    assert_eq!(decode_config(&bytes), Err(ConfigError::InvalidLength));
}

#[test]
fn in_place_mutation_then_push() {
    let mut raw = [0u8; 46];
    let mut view = DisplayConfigMut::zeroed_in(&mut raw);
    view.set_instance_number(7);
    let mut storage = [0u8; 100];
    let mut builder = FlexBuilder::new(&mut storage).unwrap();
    builder.push(&view).unwrap();
    let bytes = builder.finish().unwrap();
    let envelope = FlexEnvelope::parse_validated(bytes).unwrap();
    let (_, display) = envelope
        .tlvs()
        .iter_of::<DisplayConfigRef<'_>>()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(display.instance_number(), 7);
}

#[test]
fn ordering_rejected_and_burned_ids_skipped() {
    let mut storage = [0u8; 400];
    let mut builder = FlexBuilder::new(&mut storage).unwrap();
    let lut = DisplayLutWrite {
        instance_number: 0,
        lut_slot: 0,
        lut_bytes: &LUT_BYTES,
    };
    builder.push(&lut).unwrap();
    assert_eq!(
        builder.push(&SystemConfig::zeroed()),
        Err(ConfigError::InvalidPacketOrder)
    );

    // A burned legacy ID (0x2e, 157-byte body) is skipped by typed lookups.
    const BURNED_ID: u8 = 0x2e;
    const BURNED_BODY_LEN: usize = 157;
    let mut packets = std::vec![0, BURNED_ID];
    packets.extend(std::iter::repeat_n(0, BURNED_BODY_LEN));
    packets.extend([1, SystemConfig::<()>::ID]);
    packets.extend([0; 22]);
    let mut out = [0u8; 300];
    let len = encode_config(&packets, &mut out).unwrap();
    let envelope = FlexEnvelope::parse_validated(&out[..len]).unwrap();
    let (number, _) = envelope
        .tlvs()
        .iter_of::<SystemConfigRef<'_>>()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(number, 1);
}

#[test]
fn display_lut_write_rejects_reserved_slot_bits() {
    let mut storage = [0u8; 100];
    let mut builder = FlexBuilder::new(&mut storage).unwrap();
    let lut = DisplayLutWrite {
        instance_number: 0,
        lut_slot: 0x70,
        lut_bytes: &LUT_BYTES,
    };
    assert_eq!(builder.push(&lut), Err(ConfigError::ReservedBits));
}

#[test]
fn flex_builder_reserves_crc_capacity_before_accepting_a_record() {
    const OUTER_HEADER_BYTES: usize = 3;
    const OUTER_CRC_BYTES: usize = 2;
    const MINIMUM_ENVELOPE_LEN: usize = 5;
    const LUT_RECORD_LEN: usize = 8;
    const EXACT_CAPACITY: usize = 13;
    const SHORT_CAPACITIES: [usize; 2] = [11, 12];
    assert_eq!(MINIMUM_ENVELOPE_LEN + LUT_RECORD_LEN, EXACT_CAPACITY);

    let lut = DisplayLutWrite {
        instance_number: 0,
        lut_slot: 0,
        lut_bytes: &[],
    };
    for capacity in SHORT_CAPACITIES {
        let mut storage = std::vec![0xa5; capacity];
        {
            let mut builder = FlexBuilder::new(&mut storage).unwrap();
            let crc_before_failed_push = builder.running_crc();
            assert_eq!(builder.push(&lut), Err(ConfigError::BufferTooShort));
            assert_eq!(builder.running_crc(), crc_before_failed_push);
        }
        assert_eq!(storage, std::vec![0xa5; capacity]);
    }

    let mut exact_storage = [0xa5; EXACT_CAPACITY];
    let mut exact_builder = FlexBuilder::new(&mut exact_storage).unwrap();
    assert_eq!(exact_builder.push(&lut), Ok(0));
    let exact = exact_builder.finish().unwrap();
    assert_eq!(exact.len(), EXACT_CAPACITY);
    // CRC-16/CCITT-FALSE over 00 00 01 00 af 04 00 00 00 ff ff.
    assert_eq!(&exact[EXACT_CAPACITY - 2..], &[0x64, 0x6b]);
    assert!(FlexEnvelope::parse_validated(exact).is_ok());
    assert_eq!(MINIMUM_ENVELOPE_LEN, OUTER_HEADER_BYTES + OUTER_CRC_BYTES);
}

#[test]
fn flex_builder_rejects_overflowing_encoded_length_before_writing() {
    /// First Flex packet ID using a length-prefixed header, independently fixed by the wire format.
    const EXTENDED_RECORD_ID: u8 = 0x80;
    const MINIMUM_ENVELOPE_LEN: usize = 5;
    const REMAINING_STORAGE_LEN: usize = 59;

    struct HugeLengthRecord;
    impl TlvEncode<u8> for HugeLengthRecord {
        const ID: u8 = EXTENDED_RECORD_ID;

        fn encoded_len(&self) -> usize {
            usize::MAX
        }

        fn encode_tlv(&self, _output: &mut [u8]) -> Result<usize, ConfigError> {
            panic!("encoding must not run for an overflowing length")
        }
    }

    let mut storage = [0xa5; 64];
    {
        let mut builder = FlexBuilder::new(&mut storage).unwrap();
        let crc_before_failed_push = builder.running_crc();
        assert_eq!(builder.push(&HugeLengthRecord), Err(ConfigError::TooLarge));
        assert_eq!(builder.running_crc(), crc_before_failed_push);
    }
    assert_eq!(storage, [0xa5; 64]);
    assert_eq!(MINIMUM_ENVELOPE_LEN + REMAINING_STORAGE_LEN, storage.len());
}

#[test]
fn pipe_start_nack_claim_mode_roundtrips() {
    use od_proto::pipe::{PipeDisposition, PipeStartNack};

    let decoded = PipeStartNack::from_wire(0xFD);
    assert_eq!(decoded, PipeStartNack::ClaimMode);
    assert_eq!(decoded.to_wire(), 0xFD);
    assert_eq!(decoded.disposition(), PipeDisposition::Terminal);
}
