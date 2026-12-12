use od_proto::generated::{tlv_schema::SensorDataRef, wire_constants as wire};
use od_proto::identity::{
    decode_sensor_reading, DeviceIdentity, DisplayIdentity, FirmwareTarget, FirmwareVersion,
    IdentityError, ManufacturerData, MsdFormat, MANUFACTURER_ID,
};
use od_proto::lifecycle::OperationCapability;
use od_proto::session::{EventResult, Outcome, PollResult, Session, StartError, TransportEvent};

const LEGACY: [u8; 11] = [0x02, 0x36, 0, 0x6c, 0, 0xc3, 1, 0xb8, 0x0b, 0xf6, 7];
const V1: [u8; 14] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 79, 0x2c, 0xaf];

#[test]
fn legacy_and_v1_manufacturer_records() {
    let legacy = ManufacturerData::decode(MANUFACTURER_ID, &LEGACY).unwrap();
    assert_eq!(legacy.format, MsdFormat::Legacy);
    assert_eq!(
        (
            legacy.battery_mv,
            legacy.temperature_half_c,
            legacy.loop_counter
        ),
        (3000, -20, 7)
    );

    let current = ManufacturerData::decode(MANUFACTURER_ID, &V1).unwrap();
    let MsdFormat::V1 {
        dynamic_data,
        flags,
    } = current.format
    else {
        panic!("expected v1");
    };
    assert_eq!(dynamic_data, V1[..11]);
    assert!(flags.reboot_flag());
    assert!(flags.connection_requested());
    assert!(flags.claim_mode());
    assert!(flags.session_required());
    assert_eq!(
        (
            current.battery_mv,
            current.temperature_half_c,
            current.loop_counter
        ),
        (3000, -1, 10)
    );
    assert_eq!(
        ManufacturerData::decode_lan_hex(b"0102030405060708090a0B4f2cAF"),
        Ok(current)
    );

    let mut reply = [0; 18];
    reply[..4].copy_from_slice(&[0, 0x44, 0x46, 0x24]);
    reply[4..].copy_from_slice(&V1);
    assert_eq!(ManufacturerData::decode_read_msd(&reply), Ok(current));
    assert_eq!(
        ManufacturerData::decode_read_msd(&reply[..17]),
        Err(IdentityError::Truncated)
    );
    assert_eq!(
        ManufacturerData::decode(0, &V1),
        Err(IdentityError::WrongManufacturer)
    );
    assert_eq!(
        ManufacturerData::decode(MANUFACTURER_ID, &[0; 11]),
        Err(IdentityError::InvalidLegacySignature)
    );
    assert_eq!(
        ManufacturerData::decode(MANUFACTURER_ID, &V1[..13]),
        Err(IdentityError::InvalidLength)
    );
    assert_eq!(
        ManufacturerData::decode_lan_hex(b"0102030405060708090a0B4f2cAG"),
        Err(IdentityError::InvalidMsdHex)
    );
}

#[test]
fn firmware_commit_and_optional_patch() {
    let legacy = b"\x00\x43\x03\x07\x04abcd";
    let current = b"\x00\x43\x03\x07\x04abcd\x05";
    assert_eq!(
        FirmwareVersion::decode(legacy),
        Ok(FirmwareVersion {
            major: 3,
            minor: 7,
            patch: 0,
            commit: "abcd"
        })
    );
    assert_eq!(FirmwareVersion::decode(current).unwrap().patch, 5);
    assert_eq!(
        FirmwareVersion::decode(b"\x00\x43\x03\x07\x00")
            .unwrap()
            .commit,
        ""
    );
    assert_eq!(
        FirmwareVersion::decode(&legacy[..8]),
        Err(IdentityError::Truncated)
    );
    assert_eq!(
        FirmwareVersion::decode(b"\x00\x43\x03\x07\x01\xff"),
        Err(IdentityError::InvalidCommit)
    );
    assert_eq!(
        FirmwareVersion::decode(b"\x00\x43\x03\x07\x29"),
        Err(IdentityError::InvalidCommit)
    );
    assert_eq!(
        FirmwareVersion::decode(b"\x00\x43\x03\x07\x00\x01\x02"),
        Err(IdentityError::InvalidLength)
    );
}

#[test]
fn configured_sensor_uses_live_msd_bytes_and_fixed_point_values() {
    let mut sensor_body = [0; 30];
    sensor_body[0] = 2;
    sensor_body[1..3].copy_from_slice(&(wire::SensorType::Sht40 as u16).to_le_bytes());
    sensor_body[5] = 0; // zero selects the default slot at byte seven
    let sensor = SensorDataRef::decode_ref(&sensor_body).unwrap();

    let mut msd_record = [0; 16];
    msd_record[..2].copy_from_slice(&MANUFACTURER_ID.to_le_bytes());
    msd_record[2 + 7..2 + 10].copy_from_slice(&[0x37, 0xea, 0x09]);
    let msd = ManufacturerData::decode_record(&msd_record).unwrap();
    assert_eq!(
        decode_sensor_reading(&sensor, &msd),
        Some(od_proto::identity::SensorReading {
            instance_number: 2,
            sensor_type: wire::SensorType::Sht40,
            temperature_deci_c: 234,
            humidity_deci_percent: 567,
        })
    );

    sensor_body[1..3].copy_from_slice(&(wire::SensorType::Aht20 as u16).to_le_bytes());
    sensor_body[5] = 2;
    let aht20 = SensorDataRef::decode_ref(&sensor_body).unwrap();
    msd_record[2 + 2..2 + 5].copy_from_slice(&[0x37, 0xea, 0x09]);
    let msd = ManufacturerData::decode_record(&msd_record).unwrap();
    assert_eq!(
        decode_sensor_reading(&aht20, &msd).map(|reading| reading.sensor_type),
        Some(wire::SensorType::Aht20)
    );

    msd_record[2 + 2..2 + 5].copy_from_slice(&[0, 0, 0]);
    let unwritten = ManufacturerData::decode_record(&msd_record).unwrap();
    assert_eq!(decode_sensor_reading(&aht20, &unwritten), None);
}

#[test]
fn read_msd_session_request_is_typed_and_parses_sensor_reply() {
    let (mut tx, mut rx) = ([0; 2], [0; 18]);
    let mut session = Session::new(&mut tx, &mut rx);
    assert_eq!(
        session.start_read_msd(OperationCapability::Unknown, 0, 20),
        Err(StartError::CapabilityUnknown)
    );
    assert_eq!(
        session.start_read_msd(OperationCapability::Unsupported, 0, 20),
        Err(StartError::UnsupportedOperation)
    );

    let operation = session
        .start_read_msd(OperationCapability::Supported, 0, 20)
        .unwrap();
    assert_eq!(
        session.poll(0),
        PollResult::Transmit {
            operation,
            frame: &[0x00, 0x44],
        }
    );
    assert_eq!(
        session.on_event(operation, 1, TransportEvent::Sent),
        EventResult::Applied
    );
    let mut reply = [0; 18];
    reply[..4].copy_from_slice(&[0, 0x44, 0x46, 0x24]);
    reply[4..].copy_from_slice(&V1);
    assert!(matches!(
        session.on_event(operation, 2, TransportEvent::Notification(&reply)),
        EventResult::Notification(_)
    ));
    let PollResult::Complete {
        outcome: Outcome::Reply(frame),
        ..
    } = session.poll(2)
    else {
        panic!("READ_MSD reply should complete")
    };
    assert_eq!(
        ManufacturerData::decode_read_msd(frame).unwrap().battery_mv,
        3000
    );
}

#[test]
fn ident_validates_records_and_reads_optional_tail() {
    let frame =
        b"\x00\x46\x09\x05\x01\x34\x12\x28\x01\x80\x00\x02\x1b\x00\x04\x34\x12\x03\x04nrf5\xaa";
    let ident = DeviceIdentity::decode(frame).unwrap();
    assert_eq!(
        (ident.protocol_minor, ident.target),
        (9, FirmwareTarget::Nrf52840)
    );
    assert_eq!(
        ident.displays(),
        &[DisplayIdentity {
            panel_ic_type: 0x1234,
            pixel_width: 296,
            pixel_height: 128,
            color_scheme: 2
        }]
    );
    let tail = ident.tail.unwrap();
    assert_eq!(
        (
            tail.flags,
            tail.max_config,
            tail.max_seq_steps,
            tail.escapes
        ),
        (0x1b, 1024, 0x1234, 3)
    );
    assert_eq!(tail.board, Some("nrf5"));
    assert_eq!(tail.extra, &[0xaa]);
    assert!(DeviceIdentity::decode(&frame[..12]).unwrap().tail.is_none());
    assert!(DeviceIdentity::decode(&frame[..18])
        .unwrap()
        .tail
        .unwrap()
        .board
        .is_none());
    assert!(DeviceIdentity::decode(&[0, 0x46, 9, 0x80, 0])
        .unwrap()
        .displays()
        .is_empty());
    assert_eq!(
        DeviceIdentity::decode(&[0xff, 0x46]),
        Err(IdentityError::Refused)
    );

    for len in [11, 13, 17, 21] {
        assert_eq!(
            DeviceIdentity::decode(&frame[..len]),
            Err(IdentityError::Truncated)
        );
    }
    assert_eq!(
        DeviceIdentity::decode(&[0, 0x46, 9, 5, 5]),
        Err(IdentityError::TooManyDisplays)
    );
    let mut invalid_board = *frame;
    invalid_board[19] = b'!';
    assert_eq!(
        DeviceIdentity::decode(&invalid_board),
        Err(IdentityError::InvalidBoardName)
    );
}
