use od_proto::config::{config_crc, ConfigError};
use od_proto::config_read::{
    ChunkSlot, ConfigReader, ConfigReaderStorage, ReadError, ReadProgress,
};

fn blob(size: usize) -> Vec<u8> {
    // One opaque extension supplies enough bytes to exercise multiple chunks.
    assert!(size >= 33);
    let mut data = vec![0; size];
    data[..3].copy_from_slice(&[(size & 0xff) as u8, (size >> 8) as u8, 1]);
    data[3..5].copy_from_slice(&[0, 0x01]);
    data[27..29].copy_from_slice(&[1, 0xb3]);
    let body_size = (size - 33) as u16;
    data[29..31].copy_from_slice(&body_size.to_le_bytes());
    for (i, byte) in data[31..size - 2].iter_mut().enumerate() {
        *byte = (i % 251) as u8;
    }
    let crc = config_crc(&data[..size - 2]).unwrap();
    data[size - 2..].copy_from_slice(&crc.to_le_bytes());
    data
}

fn chunk(data: &[u8], index: usize) -> Vec<u8> {
    let start = if index == 0 { 0 } else { 94 + (index - 1) * 96 };
    let end = data.len().min(start + if index == 0 { 94 } else { 96 });
    let mut frame = vec![0, 0x40];
    frame.extend_from_slice(&(index as u16).to_le_bytes());
    if index == 0 {
        frame.extend_from_slice(&(data.len() as u16).to_le_bytes());
    }
    frame.extend_from_slice(&data[start..end]);
    frame
}

#[test]
fn every_order_duplicates_and_missing_chunks() {
    let data = blob(240);
    let frames: Vec<_> = (0..3).map(|index| chunk(&data, index)).collect();
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let (mut staging, mut slots) = ([0; 240], [ChunkSlot::default(); 3]);
        let mut reader = ConfigReader::new(&mut staging, &mut slots);
        assert_eq!(reader.push(&frames[order[0]]), Ok(ReadProgress::Pending));
        assert_eq!(reader.push(&frames[order[0]]), Ok(ReadProgress::Duplicate));
        assert!(reader.completed().is_none());
        assert_eq!(reader.push(&frames[order[1]]), Ok(ReadProgress::Pending));
        assert_eq!(reader.push(&frames[order[2]]), Ok(ReadProgress::Complete));
        assert_eq!(reader.completed(), Some(data.as_slice()));
        assert_eq!(reader.push(&frames[order[2]]), Err(ReadError::Terminal));
    }
}

#[test]
fn invalid_crc_conflicts_and_bad_sizes_never_publish() {
    let data = blob(240);
    let (mut staging, mut slots) = ([0; 240], [ChunkSlot::default(); 3]);
    let mut reader = ConfigReader::new(&mut staging, &mut slots);
    let mut chunk1 = chunk(&data, 1);
    assert_eq!(reader.push(&chunk1), Ok(ReadProgress::Pending));
    chunk1[4] ^= 1;
    assert_eq!(reader.push(&chunk1), Err(ReadError::ConflictingDuplicate));
    assert!(reader.completed().is_none());
    assert_eq!(reader.push(&chunk(&data, 0)), Err(ReadError::Terminal));

    let mut corrupt = data.clone();
    corrupt[80] ^= 1;
    let (mut staging, mut slots) = ([0; 240], [ChunkSlot::default(); 3]);
    let mut reader = ConfigReader::new(&mut staging, &mut slots);
    assert_eq!(reader.push(&chunk(&corrupt, 2)), Ok(ReadProgress::Pending));
    assert_eq!(reader.push(&chunk(&corrupt, 0)), Ok(ReadProgress::Pending));
    assert_eq!(
        reader.push(&chunk(&corrupt, 1)),
        Err(ReadError::Config(ConfigError::InvalidCrc))
    );
    assert!(reader.completed().is_none());

    let (mut staging, mut slots) = ([0; 240], [ChunkSlot::default(); 3]);
    let mut reader = ConfigReader::new(&mut staging, &mut slots);
    let mut short = chunk(&data, 1);
    short.pop();
    assert_eq!(reader.push(&short), Ok(ReadProgress::Pending));
    assert_eq!(reader.push(&chunk(&data, 0)), Ok(ReadProgress::Pending));
    assert!(reader.completed().is_none());
}

#[test]
fn empty_responses_and_bounds() {
    for response in [&[0xff, 0x40, 0, 0][..], &[0, 0x40, 0, 0, 0, 0]] {
        let (mut staging, mut slots) = ([0; 5], [ChunkSlot::default(); 1]);
        let mut reader = ConfigReader::new(&mut staging, &mut slots);
        assert_eq!(reader.push(response), Ok(ReadProgress::NoConfig));
        assert_eq!(reader.completed(), None);
    }
    let (mut staging, mut slots) = ([0; 240], [ChunkSlot::default(); 3]);
    let mut reader = ConfigReader::new(&mut staging, &mut slots);
    assert_eq!(
        reader.push(&[0, 0x40, 0xff, 0xff, 1]),
        Err(ReadError::Capacity)
    );
}

#[test]
fn short_chunks_and_session_handoff() {
    use od_proto::response::{DecodeError, Response, SessionPhase};
    use od_proto::session::{EventResult, PollResult, ReplyMode, Request, TransportEvent};
    use od_proto::Session;

    let data = blob(50);
    let mut chunks = Vec::new();
    for (i, part) in data.chunks(10).enumerate() {
        let mut frame = vec![0, 0x40];
        frame.extend_from_slice(&(i as u16).to_le_bytes());
        if i == 0 {
            frame.extend_from_slice(&(data.len() as u16).to_le_bytes());
        }
        frame.extend_from_slice(part);
        chunks.push(frame);
    }
    let (mut staging, mut slots) = ([0; 50], [ChunkSlot::default(); 5]);
    let mut reader = ConfigReader::new(&mut staging, &mut slots);
    let (mut tx, mut rx) = ([0; 2], []);
    let mut session = Session::new(&mut tx, &mut rx);
    let op = session
        .start(Request {
            frame: &[0, 0x40],
            phase: SessionPhase::Reply,
            mode: ReplyMode::Stream,
            send_at: 0,
            deadline: 100,
        })
        .unwrap();
    assert!(matches!(session.poll(0), PollResult::Transmit { .. }));
    assert_eq!(
        session.on_event(op, 0, TransportEvent::Sent),
        EventResult::Applied
    );
    assert_eq!(
        session.on_event(op, 1, TransportEvent::Notification(&[0, 0x43])),
        EventResult::Rejected(DecodeError::UnexpectedResponse)
    );
    for (step, index) in [4, 2, 1, 3, 0].into_iter().enumerate() {
        let frame = &chunks[index];
        assert!(matches!(
            session.on_event(op, step as u32 + 2, TransportEvent::Notification(frame)),
            EventResult::Notification(Response::Ack { .. })
        ));
        let expected = if index == 0 {
            ReadProgress::Complete
        } else {
            ReadProgress::Pending
        };
        assert_eq!(reader.push(frame), Ok(expected));
    }
    assert_eq!(reader.completed(), Some(data.as_slice()));
    assert!(session.finish(op));
}

#[test]
fn valid_crc_preserves_future_reserved_bits_on_decode() {
    let mut data = blob(50);
    data[7] = 0x80; // SystemConfig communication_modes with future reserved bit.
    let crc = config_crc(&data[..data.len() - 2]).unwrap();
    let end = data.len();
    data[end - 2..].copy_from_slice(&crc.to_le_bytes());
    let (mut staging, mut slots) = ([0; 50], [ChunkSlot::default(); 1]);
    let mut reader = ConfigReader::new(&mut staging, &mut slots);
    assert_eq!(reader.push(&chunk(&data, 0)), Ok(ReadProgress::Complete));
    assert_eq!(reader.completed(), Some(data.as_slice()));
}

#[test]
fn valid_crc_does_not_hide_invalid_tlv() {
    const TOTAL: usize = 20;
    let mut data = [0u8; TOTAL];
    data[..3].copy_from_slice(&[TOTAL as u8, 0, 1]);
    data[3..5].copy_from_slice(&[0, 0xb1]); // DisplayPanel: 13-byte head + tail.
    data[5 + 12] = 1; // sleep_sequence_length = 1 with 0-byte tail.
    let crc = config_crc(&data[..TOTAL - 2]).unwrap();
    data[TOTAL - 2..].copy_from_slice(&crc.to_le_bytes());

    let (mut staging, mut slots) = ([0; TOTAL], [ChunkSlot::default(); 1]);
    let mut reader = ConfigReader::new(&mut staging, &mut slots);
    assert_eq!(
        reader.push(&chunk(&data, 0)),
        Err(ReadError::Config(ConfigError::InvalidBody))
    );
    assert_eq!(reader.completed(), None);
}

#[test]
fn full_byte_count_with_missing_index_is_rejected() {
    let (mut staging, mut slots) = ([0; 10], [ChunkSlot::default(); 3]);
    let mut reader = ConfigReader::new(&mut staging, &mut slots);
    assert_eq!(
        reader.push(&[0, 0x40, 0, 0, 10, 0, 1, 2, 3, 4, 5]),
        Ok(ReadProgress::Pending)
    );
    assert_eq!(
        reader.push(&[0, 0x40, 2, 0, 6, 7, 8, 9, 10]),
        Err(ReadError::InvalidChunk)
    );
    assert!(reader.completed().is_none());
}

#[test]
fn fixed_capacity_storage_bounds_and_reassembly() {
    let mut storage = ConfigReaderStorage::<64, 4>::new();
    let mut reader = storage.reader();
    let config = [5, 0, 1, 0xbd, 0xdc];
    let frame = [0x00, 0x40, 0, 0, 5, 0, 5, 0, 1, 0xbd, 0xdc];
    assert_eq!(reader.push(&frame), Ok(ReadProgress::Complete));
    assert_eq!(reader.completed(), Some(&config[..]));

    // Over-budget total is rejected and publishes nothing.
    let mut reader2 = storage.reader();
    let over_budget = [0x00, 0x40, 0, 0, 65, 0, 1, 2, 3];
    assert_eq!(
        reader2.push(&over_budget),
        Err(ReadError::ExceedsDeviceBudget)
    );
    assert_eq!(reader2.completed(), None);
}

#[test]
fn reader_storage_sizes_cover_common_website_and_full_wire_configs() {
    assert_eq!(core::mem::size_of::<ConfigReaderStorage<512, 6>>(), 536);
    // ChunkSlot alignment rounds the odd payload plus metadata from 537 to 538.
    assert_eq!(core::mem::size_of::<ConfigReaderStorage<513, 6>>(), 538);
    assert_eq!(core::mem::size_of::<ConfigReaderStorage<3072, 42>>(), 3240);
    assert_eq!(core::mem::size_of::<ConfigReaderStorage<4000, 42>>(), 4168);

    // OD-82's largest pinned website output is 3016 bytes. A 3072-byte
    // caller-owned workspace reassembles it without a second payload copy.
    let website_sized_config = blob(3016);
    let chunk_count = 1 + website_sized_config.len().saturating_sub(94).div_ceil(96);
    assert_eq!(chunk_count, 32);
    let mut storage = ConfigReaderStorage::<3072, 42>::new();
    let mut reader = storage.reader();
    for index in (1..chunk_count).rev() {
        assert_eq!(
            reader.push(&chunk(&website_sized_config, index)),
            Ok(ReadProgress::Pending)
        );
    }
    assert_eq!(
        reader.push(&chunk(&website_sized_config, 0)),
        Ok(ReadProgress::Complete)
    );
    assert_eq!(reader.completed(), Some(website_sized_config.as_slice()));

    // The protocol write ceiling remains representable when the caller opts
    // into a full-size workspace and all 42 stock-sized read slots.
    let max_wire_config = blob(4000);
    let mut max_storage = ConfigReaderStorage::<4000, 42>::new();
    let mut max_reader = max_storage.reader();
    let max_chunk_count = 1 + max_wire_config.len().saturating_sub(94).div_ceil(96);
    assert_eq!(max_chunk_count, 42);
    for index in (1..max_chunk_count).rev() {
        assert_eq!(
            max_reader.push(&chunk(&max_wire_config, index)),
            Ok(ReadProgress::Pending)
        );
    }
    assert_eq!(
        max_reader.push(&chunk(&max_wire_config, 0)),
        Ok(ReadProgress::Complete)
    );
    assert_eq!(max_reader.completed(), Some(max_wire_config.as_slice()));
}

#[test]
fn repeated_packet_types_survive_config_read_reassembly() {
    use od_proto::config::{FlexBuilder, FlexEnvelope};
    use od_proto::generated::tlv_schema::{DisplayConfig, DisplayConfigRef, SystemConfig};

    let mut encoded = [0; 256];
    let mut builder = FlexBuilder::new(&mut encoded).unwrap();
    builder.push(&SystemConfig::zeroed()).unwrap();
    let mut first_display = DisplayConfig::zeroed();
    first_display.set_instance_number(0);
    let mut second_display = DisplayConfig::zeroed();
    second_display.set_instance_number(1);
    builder.push(&first_display).unwrap();
    builder.push(&second_display).unwrap();
    let config = builder.finish().unwrap().to_vec();
    assert!(FlexEnvelope::parse_validated(&config).is_ok());

    let chunk_count = 1 + config.len().saturating_sub(94).div_ceil(96);
    let mut storage = ConfigReaderStorage::<256, 4>::new();
    let mut reader = storage.reader();
    for index in (1..chunk_count).rev() {
        assert_eq!(
            reader.push(&chunk(&config, index)),
            Ok(ReadProgress::Pending)
        );
    }
    assert_eq!(reader.push(&chunk(&config, 0)), Ok(ReadProgress::Complete));
    let completed = reader.completed().unwrap();
    assert_eq!(completed, config.as_slice());

    let parsed = FlexEnvelope::parse_validated(completed).unwrap();
    let displays: Vec<_> = parsed
        .tlvs()
        .iter_of::<DisplayConfigRef<'_>>()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(displays.len(), 2);
    assert_eq!(displays[0].1.instance_number(), 0);
    assert_eq!(displays[1].1.instance_number(), 1);
}
