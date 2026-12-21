//! Provision a Thread Active Operational Dataset (private Flex TLV `0xF0`)
//! onto a BLE OpenDisplay device without modifying its existing Flex config
//! (panel, rail, buttons, LUTs), then reboot it into Thread mode.
//!
//! Usage:
//!   cargo run -p od-host --features ble-btleplug --example provision_thread -- \
//!     <BLE_MAC> <DATASET_HEX> [IDLE_POLL_MS=3000] [ACTIVE_POLL_MS=15]

use std::env;
use std::time::Duration;

use btleplug::api::{Central as _, Manager as _, Peripheral as _, ScanFilter, WriteType};
use btleplug::platform::Manager;
use futures::StreamExt as _;
use od_device_net::thread_config::{ThreadDatasetTlv, ThreadTransportFlags, THREAD_DATASET_TLV_ID};
use od_host::ble::contract::{OPENDISPLAY_CHAR_UUID_16, OPENDISPLAY_SERVICE_UUID_16};
use od_proto::config::{
    decode_config, encode_config, ConfigWriter, FlexFraming, PacketReader, TlvFraming,
    LENGTH_PREFIXED_PACKET_ID,
};
use od_proto::config_read::{ConfigReaderStorage, ReadProgress};
use od_proto::generated::wire_constants as wire;

fn parse_hex(s: &str) -> Vec<u8> {
    let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(clean.len() % 2 == 0, "dataset hex must have even length");
    (0..clean.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&clean[i..i + 2], 16).expect("valid hex"))
        .collect()
}

fn uuid_to_16(bytes: &[u8; 16]) -> Option<u16> {
    if bytes[0..2] == [0x00, 0x00]
        && bytes[4..16]
            == [
                0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0x80, 0x5f, 0x9b, 0x34, 0xfb,
            ]
    {
        Some(u16::from_be_bytes([bytes[2], bytes[3]]))
    } else {
        None
    }
}

fn upsert_thread_tlv(existing_config: &[u8], tlv: &ThreadDatasetTlv<'_>) -> Vec<u8> {
    let existing_packets = decode_config(existing_config).expect("valid existing Flex config");
    let mut rebuilt_packets = Vec::with_capacity(existing_packets.len() + 300);
    let mut reader = PacketReader::new(existing_packets);
    let mut seq: u8 = 0;

    while let Some(pkt) = reader.next_packet().expect("valid packet") {
        if pkt.id == THREAD_DATASET_TLV_ID {
            continue;
        }
        rebuilt_packets.push(seq);
        rebuilt_packets.push(pkt.id);
        if pkt.id >= LENGTH_PREFIXED_PACKET_ID {
            rebuilt_packets.extend_from_slice(&(pkt.body.len() as u16).to_le_bytes());
        }
        rebuilt_packets.extend_from_slice(pkt.body);
        seq = seq.checked_add(1).expect("packet sequence overflow");
    }

    let mut tlv_wire = [0u8; 300];
    let tlv_len = FlexFraming::write_record(&mut tlv_wire, seq, tlv).expect("encode 0xF0 TLV");
    rebuilt_packets.extend_from_slice(&tlv_wire[..tlv_len]);

    let mut out = vec![0u8; 4096];
    let total = encode_config(&rebuilt_packets, &mut out).expect("encode updated Flex config");
    out.truncate(total);
    out
}

fn main() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    rt.block_on(async_main());
}

async fn async_main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 3 {
        eprintln!(
            "usage: {} <BLE_MAC> <DATASET_HEX> [IDLE_POLL_MS=3000] [ACTIVE_POLL_MS=15]",
            args[0]
        );
        std::process::exit(2);
    }
    let target_mac = args[1].to_ascii_uppercase();
    let dataset = parse_hex(&args[2]);
    let idle_poll_ms: u16 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(3_000);
    let active_poll_ms: u16 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(15);

    let tlv = ThreadDatasetTlv {
        flags: ThreadTransportFlags(
            ThreadTransportFlags::ENABLE_THREAD | ThreadTransportFlags::ENABLE_UDP_TELEMETRY,
        ),
        idle_poll_ms,
        active_poll_ms,
        dataset: &dataset,
    };

    let manager = Manager::new().await.expect("btleplug manager");
    let adapter = manager
        .adapters()
        .await
        .expect("adapters")
        .into_iter()
        .next()
        .expect("no BLE adapter");

    println!("Scanning for {target_mac}...");
    adapter
        .start_scan(ScanFilter::default())
        .await
        .expect("start scan");

    let mut found = None;
    for _ in 0..40 {
        for p in adapter.peripherals().await.expect("peripherals") {
            if let Ok(Some(props)) = p.properties().await {
                if props.address.to_string().to_ascii_uppercase() == target_mac {
                    found = Some(p);
                    break;
                }
            }
        }
        if found.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let _ = adapter.stop_scan().await;
    let peripheral = found.expect("target BLE device not found during scan");

    println!("Connecting to {target_mac}...");
    peripheral.connect().await.expect("connect");
    peripheral.discover_services().await.expect("discover");
    let ch = peripheral
        .characteristics()
        .into_iter()
        .find(|c| {
            uuid_to_16(c.service_uuid.as_bytes()) == Some(OPENDISPLAY_SERVICE_UUID_16)
                && uuid_to_16(c.uuid.as_bytes()) == Some(OPENDISPLAY_CHAR_UUID_16)
        })
        .expect("OpenDisplay GATT characteristic not found");

    peripheral.subscribe(&ch).await.expect("subscribe");
    let mut notifs = peripheral.notifications().await.expect("notifications");

    // 1. Read existing Flex config.
    println!("Reading existing Flex config...");
    let read_cmd = (wire::CMD_CONFIG_READ as u16).to_be_bytes();
    peripheral
        .write(&ch, &read_cmd, WriteType::WithoutResponse)
        .await
        .expect("write CMD_CONFIG_READ");

    let mut reader_storage = ConfigReaderStorage::<4096, 64>::default();
    let existing = {
        let mut reader = reader_storage.reader();
        loop {
            let n = tokio::time::timeout(Duration::from_secs(5), notifs.next())
                .await
                .expect("timeout waiting for CONFIG_READ chunk")
                .expect("notification stream ended");
            match reader.push(&n.value).expect("CONFIG_READ push") {
                ReadProgress::Pending | ReadProgress::Duplicate => continue,
                ReadProgress::NoConfig => panic!("device reported NoConfig"),
                ReadProgress::Complete => break reader.completed().expect("completed").to_vec(),
            }
        }
    };
    println!("Read existing Flex config: {} bytes", existing.len());

    // 2. Append 0xF0 ThreadDatasetTlv and recompute outer CRC.
    let updated = upsert_thread_tlv(&existing, &tlv);
    println!(
        "Built updated Flex config: {} bytes (dataset={} bytes, idle={}ms, active={}ms)",
        updated.len(),
        dataset.len(),
        idle_poll_ms,
        active_poll_ms
    );

    // 3. Write updated Flex config via ConfigWriter.
    let mut writer = ConfigWriter::new(&updated).expect("ConfigWriter::new");
    let mut frame_buf = [0u8; 256];
    let mut frames_sent = 0usize;
    while let Some(frame) = writer.next_frame(&mut frame_buf).expect("next_frame") {
        peripheral
            .write(&ch, frame.bytes, WriteType::WithoutResponse)
            .await
            .expect("write config frame");
        let n = tokio::time::timeout(Duration::from_secs(10), notifs.next())
            .await
            .expect("timeout waiting for CONFIG_WRITE ack")
            .expect("notification stream ended");
        writer.accept_response(&n.value).expect("CONFIG_WRITE ack");
        frames_sent += 1;
    }
    println!("Committed updated Flex config in {frames_sent} frames!");

    // 4. Reboot device into Thread mode.
    println!("Sending CMD_REBOOT...");
    let reboot_cmd = (wire::CMD_REBOOT as u16).to_be_bytes();
    let _ = peripheral
        .write(&ch, &reboot_cmd, WriteType::WithoutResponse)
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = peripheral.disconnect().await;
    println!("Done! Watch USB console / SRP for Thread join.");
}
