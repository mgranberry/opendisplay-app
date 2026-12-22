#![no_main]

use libfuzzer_sys::fuzz_target;
use od_proto::config::{decode_config, ConfigWriter, FlexEnvelope, PacketReader};
use od_proto::config_read::{ChunkSlot, ConfigReader};
use od_proto::generated::wire_constants as wire;

fuzz_target!(|data: &[u8]| {
    // 1. Direct outer config & FlexTLV parsing.
    if let Ok(packets) = decode_config(data) {
        let mut iter = PacketReader::new(packets);
        let mut count = 0usize;
        while let Ok(Some(_)) = iter.next_packet() {
            count += 1;
            if count > 256 {
                break;
            }
        }
    }
    let _ = FlexEnvelope::parse(data);
    let _ = FlexEnvelope::parse_validated(data);

    // 2. Unordered multi-chunk ConfigReader reassembly from length-prefixed frames.
    let mut staging = [0u8; 4096];
    let mut slots = [ChunkSlot::default(); 64];
    let mut reader = ConfigReader::new(&mut staging, &mut slots);
    let mut cursor = data;
    let mut steps = 0usize;
    while !cursor.is_empty() && steps < 64 {
        let len = usize::from(cursor[0]).min(cursor.len() - 1);
        let frame = &cursor[1..1 + len];
        cursor = &cursor[1 + len..];
        let _ = reader.push(frame);
        steps += 1;
    }

    // 3. ConfigWriter chunking and untrusted reply handling.
    if let Ok(mut writer) = ConfigWriter::new(data) {
        let mut out = [0u8; 256];
        let mut writes = 0usize;
        while let Ok(Some(_)) = writer.next_frame(&mut out) {
            let _ = writer.accept_response(&[0x00, wire::CMD_CONFIG_WRITE as u8]);
            writes += 1;
            if writes > 32 {
                break;
            }
        }
    }
});
