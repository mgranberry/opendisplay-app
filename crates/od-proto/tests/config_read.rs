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
        let (mut staging, mut storage, mut slots) = ([0; 240], [0; 240], [ChunkSlot::default(); 3]);
        let mut reader = ConfigReader::new(&mut staging, &mut storage, &mut slots);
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
    let (mut staging, mut storage, mut slots) = ([0; 240], [0; 240], [ChunkSlot::default(); 3]);
    let mut reader = ConfigReader::new(&mut staging, &mut storage, &mut slots);
    let mut chunk1 = chunk(&data, 1);
    assert_eq!(reader.push(&chunk1), Ok(ReadProgress::Pending));
    chunk1[4] ^= 1;
    assert_eq!(reader.push(&chunk1), Err(ReadError::ConflictingDuplicate));
    assert!(reader.completed().is_none());
    assert_eq!(reader.push(&chunk(&data, 0)), Err(ReadError::Terminal));

    let mut corrupt = data.clone();
    corrupt[80] ^= 1;
    let (mut staging, mut storage, mut slots) = ([0; 240], [0; 240], [ChunkSlot::default(); 3]);
    let mut reader = ConfigReader::new(&mut staging, &mut storage, &mut slots);
    assert_eq!(reader.push(&chunk(&corrupt, 2)), Ok(ReadProgress::Pending));
    assert_eq!(reader.push(&chunk(&corrupt, 0)), Ok(ReadProgress::Pending));
    assert_eq!(
        reader.push(&chunk(&corrupt, 1)),
        Err(ReadError::Config(ConfigError::InvalidCrc))
    );
    assert!(reader.completed().is_none());

    let (mut staging, mut storage, mut slots) = ([0; 240], [0; 240], [ChunkSlot::default(); 3]);
    let mut reader = ConfigReader::new(&mut staging, &mut storage, &mut slots);
    let mut short = chunk(&data, 1);
    short.pop();
    assert_eq!(reader.push(&short), Ok(ReadProgress::Pending));
    assert_eq!(reader.push(&chunk(&data, 0)), Ok(ReadProgress::Pending));
    assert!(reader.completed().is_none());
}

#[test]
fn empty_responses_and_bounds() {
    for response in [&[0xff, 0x40, 0, 0][..], &[0, 0x40, 0, 0, 0, 0]] {
        let (mut staging, mut storage, mut slots) = ([0; 5], [0; 5], [ChunkSlot::default(); 1]);
        let mut reader = ConfigReader::new(&mut staging, &mut storage, &mut slots);
        assert_eq!(reader.push(response), Ok(ReadProgress::NoConfig));
        assert_eq!(reader.completed(), None);
    }
    let (mut staging, mut storage, mut slots) = ([0; 240], [0; 240], [ChunkSlot::default(); 3]);
    let mut reader = ConfigReader::new(&mut staging, &mut storage, &mut slots);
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
    let (mut staging, mut output, mut slots) = ([0; 50], [0; 50], [ChunkSlot::default(); 5]);
    let mut reader = ConfigReader::new(&mut staging, &mut output, &mut slots);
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
fn valid_crc_does_not_hide_invalid_tlv() {
    let mut data = blob(50);
    data[7] = 0x80; // SystemConfig communication_modes has reserved high bits.
    let crc = config_crc(&data[..data.len() - 2]).unwrap();
    let end = data.len();
    data[end - 2..].copy_from_slice(&crc.to_le_bytes());
    let (mut staging, mut output, mut slots) = ([0; 50], [0; 50], [ChunkSlot::default(); 1]);
    let mut reader = ConfigReader::new(&mut staging, &mut output, &mut slots);
    assert_eq!(
        reader.push(&chunk(&data, 0)),
        Err(ReadError::Config(ConfigError::ReservedBits))
    );
    assert!(reader.completed().is_none());
}

#[test]
fn full_byte_count_with_missing_index_is_rejected() {
    let (mut staging, mut output, mut slots) = ([0; 10], [0; 10], [ChunkSlot::default(); 3]);
    let mut reader = ConfigReader::new(&mut staging, &mut output, &mut slots);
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
    assert_eq!(reader2.push(&over_budget), Err(ReadError::Capacity));
    assert_eq!(reader2.completed(), None);
}
