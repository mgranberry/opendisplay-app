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
