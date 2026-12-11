use od_proto::config::{config_crc, decode_config, ConfigError};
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
    let mut system_body = [0; SystemConfig::HEAD_LEN];
    SystemConfig::zeroed().encode(&mut system_body).unwrap();
    let mut packets = std::vec![0, SystemConfig::ID];
    packets.extend_from_slice(&system_body);
    packets.extend_from_slice(&[0, 0x80, 0, 0]);
    packets.extend_from_slice(&[0, SystemConfig::ID]);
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
    let mut body = [0; PowerOption::HEAD_LEN];
    assert_eq!(power.encode(&mut body), Ok(PowerOption::HEAD_LEN));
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
        SystemConfig::decode(&[0; SystemConfig::HEAD_LEN]),
        Ok(SystemConfig::zeroed())
    );
    assert_eq!(
        ManufacturerData::decode(&[0; ManufacturerData::HEAD_LEN]),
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
    let mut bytes = [0; SystemConfig::HEAD_LEN];
    bytes[2] = 0b101;
    bytes[5] = 0x97;
    let mut packet = SystemConfig::decode(&bytes).unwrap();
    assert_eq!(packet.communication_modes(), 0b101);
    packet.set_ic_type(0x1234);
    let mut out = [0; SystemConfig::HEAD_LEN];
    packet.encode(&mut out).unwrap();
    assert_eq!(out[5], 0x97);
    assert_eq!(&out[..3], &[0x34, 0x12, 0b101]);
    bytes[2] |= 0x80;
    assert_eq!(SystemConfig::decode(&bytes), Err(ConfigError::ReservedBits));
}

#[test]
fn extended_reserved_bits_are_checked() {
    use od_proto::generated::tlv_schema::{ActionTable, DisplayMode};
    let mut mode = [0u8; 39];
    mode[37] = 1;
    mode[38] = 0x80;
    assert_eq!(DisplayMode::decode(&mode), Err(ConfigError::InvalidBody));
    mode[37] = 2;
    assert!(DisplayMode::decode(&mode).is_ok());
    assert_eq!(
        ActionTable::decode(&[6, 0, 0, 0, 2, 0]),
        Err(ConfigError::InvalidBody)
    );
    assert!(ActionTable::decode(&[6, 0, 0, 0, 1, 0]).is_ok());
    assert!(ActionTable::decode(&[6, 0, 0, 0, 1, 0, 0xaa]).is_ok());
}
