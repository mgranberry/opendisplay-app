use od_proto::config::{FlexEnvelope, PacketReader};
use od_proto::config_read::{ChunkSlot, ConfigReader, ReadError, ReadProgress};
use od_proto::generated::tlv_schema::{DisplayPanel, SystemConfigRef, WifiConfigRef};

const INKPLATE_5V2: &[u8] = include_bytes!("fixtures/toolbox/inkplate-5v2.bin");
const EN04_EP154: &[u8] = include_bytes!("fixtures/toolbox/en04-ep154-200x200.bin");
const TOOLBOX_CORPUS: &[u8] = include_bytes!("fixtures/toolbox/toolbox-corpus.bin");
const TOOLBOX_CORPUS_INDEX: &str = include_str!("fixtures/toolbox/toolbox-corpus.tsv");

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
    let mut slots = vec![ChunkSlot::default(); chunk_count];
    let mut reader = ConfigReader::new(&mut staging, &mut slots);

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

#[test]
fn all_pinned_toolbox_configs_validate_and_reassemble() {
    let mut hardware_count = 0;
    let mut wifi_count = 0;
    let mut total_bytes = 0;
    let mut minimum_size = usize::MAX;
    let mut maximum_size = 0;

    for line in TOOLBOX_CORPUS_INDEX.lines() {
        let mut fields = line.split('\t');
        let kind = fields.next().expect("fixture kind");
        let name = fields.next().expect("fixture name");
        let board = fields.next().expect("board id");
        let display = fields.next().expect("display id");
        let offset: usize = fields.next().expect("corpus offset").parse().unwrap();
        let len: usize = fields.next().expect("config length").parse().unwrap();
        assert!(fields.next().is_none(), "unexpected manifest field");
        let end = offset.checked_add(len).expect("corpus range overflow");
        let config = TOOLBOX_CORPUS
            .get(offset..end)
            .unwrap_or_else(|| panic!("{kind}/{name} {board}/{display} range is outside corpus"));

        FlexEnvelope::parse_validated(config).unwrap_or_else(|error| {
            panic!("{kind}/{name} {board}/{display} failed validation: {error:?}")
        });
        assert_eq!(
            reassemble_in_reverse(config).unwrap_or_else(|error| {
                panic!("{kind}/{name} {board}/{display} failed reverse reassembly: {error:?}")
            }),
            config,
            "{kind}/{name} {board}/{display} changed during reassembly"
        );

        match kind {
            "hardware" => hardware_count += 1,
            "wifi" => {
                wifi_count += 1;
                let envelope = FlexEnvelope::parse_validated(config).unwrap();
                let system: Vec<_> = envelope
                    .tlvs()
                    .iter_of::<SystemConfigRef<'_>>()
                    .collect::<Result<_, _>>()
                    .unwrap();
                let wifi: Vec<_> = envelope
                    .tlvs()
                    .iter_of::<WifiConfigRef<'_>>()
                    .collect::<Result<_, _>>()
                    .unwrap();
                assert_eq!(system.len(), 1, "{name} system packet count");
                assert_eq!(
                    system[0].1.communication_modes() & 0x04,
                    0x04,
                    "{name} Wi-Fi mode"
                );
                assert_eq!(wifi.len(), 1, "{name} Wi-Fi packet count");
                let (ssid, password, encryption_type): (&[u8], &[u8], u8) = match name {
                    "wpa2-typical" => (b"Rodie fixture", b"correct horse battery", 3),
                    "wpa3-max-credentials" => (&[b'S'; 31], &[b'p'; 31], 4),
                    "open-network" => (b"Open fixture", b"", 0),
                    _ => panic!("unknown Wi-Fi fixture {name}"),
                };
                assert_eq!(&wifi[0].1.ssid()[..ssid.len()], ssid, "{name} SSID");
                assert!(wifi[0].1.ssid()[ssid.len()..].iter().all(|byte| *byte == 0));
                assert_eq!(
                    &wifi[0].1.password()[..password.len()],
                    password,
                    "{name} password"
                );
                assert!(wifi[0].1.password()[password.len()..]
                    .iter()
                    .all(|byte| *byte == 0));
                assert_eq!(
                    wifi[0].1.encryption_type(),
                    encryption_type,
                    "{name} encryption"
                );
                assert!(wifi[0].1.reserved().iter().all(|byte| *byte == 0));
            }
            _ => panic!("unknown toolbox fixture kind {kind}"),
        }
        total_bytes += len;
        if kind == "hardware" {
            minimum_size = minimum_size.min(len);
            maximum_size = maximum_size.max(len);
        }
    }

    assert_eq!(
        hardware_count, 716,
        "pinned website hardware selection count changed"
    );
    assert_eq!(wifi_count, 3, "Wi-Fi field fixture count changed");
    assert_eq!(total_bytes, 1_144_687);
    assert_eq!(TOOLBOX_CORPUS.len(), total_bytes);
    assert_eq!(minimum_size, 423);
    assert_eq!(maximum_size, 3016);
}
