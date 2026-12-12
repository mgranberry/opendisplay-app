use od_proto::config::{FlexEnvelope, PacketReader};
use od_proto::config_read::{ChunkSlot, ConfigReader, ReadError, ReadProgress};
use od_proto::generated::tlv_schema::DisplayPanel;

const INKPLATE_5V2: &[u8] = include_bytes!("fixtures/toolbox/inkplate-5v2.bin");
const EN04_EP154: &[u8] = include_bytes!("fixtures/toolbox/en04-ep154-200x200.bin");

fn stock_read_chunk(config: &[u8], index: usize) -> Vec<u8> {
    let start = if index == 0 { 0 } else { 94 + (index - 1) * 96 };
    let capacity = if index == 0 { 94 } else { 96 };
    let end = config.len().min(start + capacity);
    assert!(start < end, "chunk index {index} is outside the config");

    let mut frame = Vec::with_capacity(6 + end - start);
    frame.extend_from_slice(&[0x00, 0x40]);
    frame.extend_from_slice(&(index as u16).to_le_bytes());
    if index == 0 {
        frame.extend_from_slice(&(config.len() as u16).to_le_bytes());
    }
    frame.extend_from_slice(&config[start..end]);
    frame
}

fn reassemble_in_reverse(config: &[u8]) -> Result<Vec<u8>, ReadError> {
    let chunk_count = 1 + config.len().saturating_sub(94).div_ceil(96);
    let mut staging = vec![0; config.len()];
    let mut output = vec![0; config.len()];
    let mut slots = vec![ChunkSlot::default(); chunk_count];
    let mut reader = ConfigReader::new(&mut staging, &mut output, &mut slots);

    for index in (1..chunk_count).rev() {
        assert_eq!(
            reader.push(&stock_read_chunk(config, index)),
            Ok(ReadProgress::Pending),
            "nonzero chunk {index} should remain pending"
        );
    }
    match reader.push(&stock_read_chunk(config, 0)) {
        Ok(ReadProgress::Complete) => Ok(reader.completed().unwrap().to_vec()),
        Err(error) => Err(error),
        other => panic!("chunk zero did not complete the config: {other:?}"),
    }
}

#[test]
fn pinned_toolbox_inkplate_config_validates_and_reassembles() {
    assert_eq!(INKPLATE_5V2.len(), 423);
    assert!(FlexEnvelope::parse_validated(INKPLATE_5V2).is_ok());
    assert_eq!(reassemble_in_reverse(INKPLATE_5V2).unwrap(), INKPLATE_5V2);
}

#[test]
fn pinned_toolbox_display_panel_extension_is_validated_and_preserved() {
    assert_eq!(EN04_EP154.len(), 1437);

    // The envelope and packet boundaries are valid. The known compatibility
    // gap is the nine-byte v1 extension after the 15-byte sleep sequence.
    let envelope = FlexEnvelope::parse(EN04_EP154).unwrap();
    let mut packets = PacketReader::new(envelope.tlvs().packets());
    let panel = loop {
        match packets.next_packet().unwrap() {
            Some(packet) if packet.id == 0xb1 => break packet,
            Some(_) => {}
            None => panic!("generated config has no DisplayPanel packet"),
        }
    };
    assert_eq!(panel.body.len(), 37);
    assert_eq!(panel.body[0], 0); // display instance
    assert_eq!(panel.body[12], 15); // sleep sequence length
    let panel_body = panel.body;
    let panel = DisplayPanel::decode(panel_body).unwrap();
    assert_eq!(panel.sleep_sequence().len(), 15);
    assert_eq!(panel.extension(), &[0x01, 0x1a, 0, 1, 0, 0, 0x32, 0, 0]);

    let mut encoded = [0; 37];
    assert_eq!(panel.encode(&mut encoded).unwrap(), 37);
    assert_eq!(encoded.as_slice(), panel_body);
    assert!(FlexEnvelope::parse_validated(EN04_EP154).is_ok());
    assert_eq!(reassemble_in_reverse(EN04_EP154).unwrap(), EN04_EP154);
}
