use std::process::Command;

use od_host::report::{
    sha256_hex, ClockKind, TimingOffsetsUs, TransportBackend, TransportMetrics,
    UploadAttemptReport, REPORT_SCHEMA_VERSION,
};
use od_host::update::{UpdateError, UpdateEvent, UpdateEventKind, UpdateKind, UpdateRunId};

fn json_str_field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\":\"");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

fn json_val_field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\":");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    let end = rest.find([',', '}']).unwrap_or(rest.len());
    Some(rest[..end].trim())
}

fn assert_balanced_json_object(line: &str) {
    let trimmed = line.trim();
    assert!(trimmed.starts_with('{') && trimmed.ends_with('}'), "{line}");
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escaped = false;
    for ch in trimmed.chars() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => depth += 1,
            '}' => depth -= 1,
            _ => {}
        }
        assert!(depth >= 0, "unbalanced json braces: {line}");
    }
    assert!(!in_str && depth == 0, "malformed json: {line}");
}

#[test]
fn report_derived_durations_handle_overlap_and_absent_marks() {
    // Final local completion occurs BEFORE refresh_us -> final_drain_us = 0, no double counting.
    let overlapping = TimingOffsetsUs {
        submitted_us: Some(0),
        first_write_us: Some(1_000),
        last_data_submit_us: Some(2_000),
        last_local_complete_us: Some(2_500),
        end_ack_us: Some(3_000),
        refresh_us: Some(5_000),
        terminal_us: Some(5_100),
    };
    let d = overlapping.derive_durations();
    assert_eq!(d.end_to_end_us, Some(5_100));
    assert_eq!(d.transfer_us, Some(2_000));
    assert_eq!(d.refresh_wait_us, Some(2_000));
    assert_eq!(d.final_drain_us, Some(0));

    // Timeout: end_ack present, refresh absent -> refresh_wait_us is None.
    let timed_out = TimingOffsetsUs {
        submitted_us: Some(0),
        first_write_us: Some(1_000),
        last_data_submit_us: Some(2_000),
        last_local_complete_us: Some(2_500),
        end_ack_us: Some(3_000),
        refresh_us: None,
        terminal_us: Some(50_000),
    };
    let dt = timed_out.derive_durations();
    assert_eq!(dt.end_to_end_us, Some(50_000));
    assert_eq!(dt.transfer_us, Some(2_000));
    assert_eq!(dt.refresh_wait_us, None);
    assert_eq!(dt.final_drain_us, None);
}

#[test]
fn report_json_handles_escaping_cancelled_and_uncertain_outcomes() {
    let cancel_events = vec![
        UpdateEvent {
            run_id: UpdateRunId(7),
            offset_us: 0,
            fixture_id: Some("mono_odd".into()),
            kind: UpdateEventKind::Submitted,
        },
        UpdateEvent {
            run_id: UpdateRunId(7),
            offset_us: 12_000,
            fixture_id: Some("mono_odd".into()),
            kind: UpdateEventKind::Cancelled,
        },
    ];
    let r_cancel = UploadAttemptReport::from_update_result(
        "od-cli",
        TransportBackend::Scripted,
        ClockKind::Simulated,
        "dev\"1",
        Some("mono_odd".into()),
        None,
        UpdateKind::Full,
        6,
        &Err(UpdateError::Cancelled),
        &cancel_events,
        &TransportMetrics::default(),
    );
    let line = r_cancel.to_json_line();
    assert_balanced_json_object(&line);
    assert_eq!(json_str_field(&line, "outcome"), Some("cancelled"));
    assert_eq!(json_str_field(&line, "error_code"), Some("cancelled"));
    assert!(line.contains("\"device_id\":\"dev\\\"1\""));
    assert!(line.contains("\"refresh_us\":null"));

    let r_uncertain = UploadAttemptReport::from_update_result(
        "flutter-android",
        TransportBackend::Ble,
        ClockKind::Hardware,
        "tag-9",
        None,
        Some(4),
        UpdateKind::Fast,
        24,
        &Err(UpdateError::UncertainOutcome("disconnected on END".into())),
        &[UpdateEvent {
            run_id: UpdateRunId(8),
            offset_us: 45_000,
            fixture_id: None,
            kind: UpdateEventKind::Failed(UpdateError::UncertainOutcome(
                "disconnected on END".into(),
            )),
        }],
        &TransportMetrics::default(),
    );
    let u_line = r_uncertain.to_json_line();
    assert_balanced_json_object(&u_line);
    assert_eq!(json_str_field(&u_line, "outcome"), Some("uncertain"));
    assert_eq!(json_val_field(&u_line, "seed_run_id"), Some("4"));
}

#[test]
fn cli_b1_scan_info_mono_odd_timeout_and_invalid_device() {
    let od = env!("CARGO_BIN_EXE_od");

    // 1. scan --transport scripted --jsonl
    let scan = Command::new(od)
        .args(["scan", "--transport", "scripted", "--jsonl"])
        .output()
        .expect("run od scan");
    assert_eq!(scan.status.code(), Some(0));
    assert!(
        scan.stderr.is_empty(),
        "unexpected stderr: {:?}",
        scan.stderr
    );
    let scan_stdout = String::from_utf8(scan.stdout).unwrap();
    let scan_lines: Vec<&str> = scan_stdout.lines().collect();
    assert!(scan_lines.len() >= 4);
    for l in &scan_lines {
        assert_balanced_json_object(l);
    }
    assert!(scan_lines
        .iter()
        .any(|l| json_str_field(l, "device_id") == Some("scripted-mono-odd")));

    // 2. info --device scripted-mono-odd --jsonl
    let info = Command::new(od)
        .args(["info", "--device", "scripted-mono-odd", "--jsonl"])
        .output()
        .expect("run od info");
    assert_eq!(info.status.code(), Some(0));
    assert!(info.stderr.is_empty());
    let info_stdout = String::from_utf8(info.stdout).unwrap();
    let info_line = info_stdout.trim();
    assert_balanced_json_object(info_line);
    assert_eq!(json_val_field(info_line, "width"), Some("9"));
    assert_eq!(json_val_field(info_line, "height"), Some("3"));

    // 3. upload --device scripted-mono-odd mono_odd --refresh-mode full --jsonl
    let up = Command::new(od)
        .args([
            "upload",
            "--device",
            "scripted-mono-odd",
            "mono_odd",
            "--refresh-mode",
            "full",
            "--jsonl",
        ])
        .output()
        .expect("run od upload mono_odd");
    assert_eq!(up.status.code(), Some(0));
    assert!(up.stderr.is_empty(), "unexpected stderr: {:?}", up.stderr);
    let up_stdout = String::from_utf8(up.stdout).unwrap();
    let up_line = up_stdout.trim();
    assert_balanced_json_object(up_line);
    assert_eq!(
        json_val_field(up_line, "schema_version"),
        Some(REPORT_SCHEMA_VERSION.to_string().as_str())
    );
    assert_eq!(json_str_field(up_line, "fixture_id"), Some("mono_odd"));
    assert_eq!(json_str_field(up_line, "outcome"), Some("completed"));
    assert_eq!(json_str_field(up_line, "confirmed_kind"), Some("full"));
    assert_eq!(json_val_field(up_line, "raw_bytes"), Some("6"));
    let expected_sha = sha256_hex(&[0x55, 0x00, 0xff, 0x80, 0x55, 0x00]);
    assert_eq!(
        json_str_field(up_line, "output_sha256"),
        Some(expected_sha.as_str())
    );
    assert_ne!(json_val_field(up_line, "image_writes"), Some("0"));

    // 4. upload --device scripted-timeout mono_odd --timeout-ms 10 --jsonl -> exit 5
    let to = Command::new(od)
        .args([
            "upload",
            "--device",
            "scripted-timeout",
            "mono_odd",
            "--refresh-mode",
            "full",
            "--timeout-ms",
            "10",
            "--jsonl",
        ])
        .output()
        .expect("run od upload timeout");
    assert_eq!(to.status.code(), Some(5));
    assert!(!to.stderr.is_empty(), "diagnostics should be on stderr");
    let to_stdout = String::from_utf8(to.stdout).unwrap();
    let to_line = to_stdout.trim();
    assert_balanced_json_object(to_line);
    let to_outcome = json_str_field(to_line, "outcome").unwrap();
    assert!(matches!(to_outcome, "timeout" | "uncertain"));
    assert!(to_line.contains("\"refresh_us\":null"));

    // 5. Invalid device selection -> exit 2, stdout parses, diagnostics on stderr
    let bad_info = Command::new(od)
        .args(["info", "--device", "does-not-exist", "--jsonl"])
        .output()
        .expect("run od info invalid");
    assert_eq!(bad_info.status.code(), Some(2));
    assert!(!bad_info.stderr.is_empty());
    let bad_info_line = String::from_utf8(bad_info.stdout).unwrap();
    assert_balanced_json_object(bad_info_line.trim());
    assert_eq!(
        json_str_field(bad_info_line.trim(), "error_code"),
        Some("unknown_device")
    );

    let bad_up = Command::new(od)
        .args([
            "upload",
            "--device",
            "does-not-exist",
            "mono_odd",
            "--jsonl",
        ])
        .output()
        .expect("run od upload invalid");
    assert_eq!(bad_up.status.code(), Some(2));
    assert!(!bad_up.stderr.is_empty());
    let bad_up_line = String::from_utf8(bad_up.stdout).unwrap();
    assert_balanced_json_object(bad_up_line.trim());
    assert_eq!(
        json_str_field(bad_up_line.trim(), "error_code"),
        Some("unknown_device")
    );
    assert_eq!(
        json_val_field(bad_up_line.trim(), "image_writes"),
        Some("0")
    );
}

#[test]
fn cli_unsupported_options_a2_partial_seed_unchanged_and_od_demo_preserved() {
    let od = env!("CARGO_BIN_EXE_od");

    // 1. Unsupported transport (ble when ble-btleplug is disabled) -> exit 3
    #[cfg(not(feature = "ble-btleplug"))]
    {
        let out = Command::new(od)
            .args([
                "upload",
                "--transport",
                "ble",
                "--device",
                "scripted-mono-odd",
                "mono_odd",
                "--jsonl",
            ])
            .output()
            .expect("run od unsupported transport");
        assert_eq!(out.status.code(), Some(3));
        assert!(!out.stderr.is_empty());
        let line = String::from_utf8(out.stdout).unwrap();
        assert_balanced_json_object(line.trim());
        assert_eq!(
            json_str_field(line.trim(), "error_code"),
            Some("unsupported_transport")
        );
    }

    // 2. Unsupported refresh mode (fast on scripted-mono-odd) -> exit 3, 0 writes
    let bad_fast = Command::new(od)
        .args([
            "upload",
            "--device",
            "scripted-mono-odd",
            "mono_odd",
            "--refresh-mode",
            "fast",
            "--jsonl",
        ])
        .output()
        .expect("run od unsupported fast");
    assert_eq!(bad_fast.status.code(), Some(3));
    let fast_line = String::from_utf8(bad_fast.stdout).unwrap();
    assert_balanced_json_object(fast_line.trim());
    assert_eq!(json_val_field(fast_line.trim(), "image_writes"), Some("0"));

    // 3. Partial without baseline -> exit 4, 0 writes
    let no_base = Command::new(od)
        .args([
            "upload",
            "--device",
            "scripted-mono-24x8",
            "aligned_24x8_changed",
            "--refresh-mode",
            "partial",
            "--before",
            "aligned_24x8_zero",
            "--jsonl",
        ])
        .output()
        .expect("run od missing baseline");
    assert_eq!(no_base.status.code(), Some(4));
    let nb_line = String::from_utf8(no_base.stdout).unwrap();
    assert_balanced_json_object(nb_line.trim());
    assert_eq!(json_val_field(nb_line.trim(), "image_writes"), Some("0"));

    // 4. Seed + Partial Diff -> 2 JSONL lines, seed_run_id linked
    let diff_ok = Command::new(od)
        .args([
            "upload",
            "--device",
            "scripted-mono-24x8",
            "aligned_24x8_changed",
            "--refresh-mode",
            "partial",
            "--seed",
            "aligned_24x8_zero",
            "--before",
            "aligned_24x8_zero",
            "--jsonl",
        ])
        .output()
        .expect("run od seed + diff");
    assert_eq!(diff_ok.status.code(), Some(0));
    let diff_stdout = String::from_utf8(diff_ok.stdout).unwrap();
    let diff_lines: Vec<&str> = diff_stdout.lines().collect();
    assert_eq!(diff_lines.len(), 2);
    assert_balanced_json_object(diff_lines[0]);
    assert_balanced_json_object(diff_lines[1]);
    let seed_run = json_val_field(diff_lines[0], "run_id").unwrap();
    assert_eq!(json_val_field(diff_lines[1], "seed_run_id"), Some(seed_run));
    assert_eq!(json_str_field(diff_lines[1], "outcome"), Some("completed"));

    // 5. Seed + Unchanged Diff -> 2 JSONL lines, 0 image writes on second attempt
    let unchanged = Command::new(od)
        .args([
            "upload",
            "--device",
            "scripted-mono-24x8",
            "aligned_24x8_zero",
            "--refresh-mode",
            "partial",
            "--seed",
            "aligned_24x8_zero",
            "--before",
            "aligned_24x8_zero",
            "--jsonl",
        ])
        .output()
        .expect("run od seed + unchanged");
    assert_eq!(unchanged.status.code(), Some(0));
    let u_stdout = String::from_utf8(unchanged.stdout).unwrap();
    let u_lines: Vec<&str> = u_stdout.lines().collect();
    assert_eq!(u_lines.len(), 2);
    assert_eq!(json_str_field(u_lines[1], "outcome"), Some("unchanged"));
    assert_eq!(json_val_field(u_lines[1], "unchanged"), Some("true"));
    assert_eq!(json_val_field(u_lines[1], "image_writes"), Some("0"));

    // 6. Seed + Repeated Regions over Pipe -> exit 0
    let regions_ok = Command::new(od)
        .args([
            "upload",
            "--device",
            "scripted-pipe-24x8",
            "aligned_24x8_ones",
            "--refresh-mode",
            "partial",
            "--seed",
            "aligned_24x8_zero",
            "--region",
            "0,0,8,1",
            "--region",
            "16,0,8,1",
            "--jsonl",
        ])
        .output()
        .expect("run od seed + regions");
    assert_eq!(regions_ok.status.code(), Some(0));
    let r_stdout = String::from_utf8(regions_ok.stdout).unwrap();
    let r_lines: Vec<&str> = r_stdout.lines().collect();
    assert_eq!(r_lines.len(), 2);
    assert_eq!(json_str_field(r_lines[1], "outcome"), Some("completed"));
}

#[test]
fn cli_tcp_loopback_upload_mono_odd_jsonl() {
    let od = env!("CARGO_BIN_EXE_od");
    let srv = od_host::lan::LoopbackLanServer::start(
        9,
        3,
        6,
        od_proto::direct::TransferCapabilities {
            supports_pipe: false,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: true,
        },
    )
    .expect("start loopback server");
    let endpoint = srv.endpoint();

    let out = Command::new(od)
        .args([
            "upload",
            "--transport",
            "tcp",
            "--device",
            &endpoint,
            "mono_odd",
            "--refresh-mode",
            "full",
            "--jsonl",
        ])
        .output()
        .expect("run od tcp upload");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let line = String::from_utf8(out.stdout).unwrap();
    let trimmed = line.trim();
    assert_balanced_json_object(trimmed);
    assert_eq!(json_str_field(trimmed, "transport"), Some("tcp"));
    assert_eq!(json_str_field(trimmed, "clock_kind"), Some("loopback"));
    assert_eq!(json_str_field(trimmed, "outcome"), Some("completed"));
    assert_eq!(json_val_field(trimmed, "raw_bytes"), Some("6"));
    assert_eq!(json_str_field(trimmed, "confirmed_kind"), Some("full"));
    assert_eq!(
        srv.delivered_bytes(),
        vec![0x55, 0x00, 0xff, 0x80, 0x55, 0x00]
    );
}

#[test]
fn cli_tcp_loopback_info_and_pattern_upload_jsonl() {
    let od = env!("CARGO_BIN_EXE_od");
    let srv = od_host::lan::LoopbackLanServer::start(
        24,
        8,
        24,
        od_proto::direct::TransferCapabilities {
            supports_pipe: false,
            supports_compression: false,
            supports_partial: true,
            is_1bpp: true,
        },
    )
    .expect("start loopback server");
    let endpoint = srv.endpoint();

    // 1. Real ReadIdent + ReadConfig via `od info --transport tcp`
    let info = Command::new(od)
        .args([
            "info",
            "--transport",
            "tcp",
            "--device",
            &endpoint,
            "--jsonl",
        ])
        .output()
        .expect("run od tcp info");
    assert_eq!(
        info.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&info.stderr)
    );
    let info_line = String::from_utf8(info.stdout).unwrap();
    let info_trimmed = info_line.trim();
    assert_balanced_json_object(info_trimmed);
    assert_eq!(json_str_field(info_trimmed, "transport"), Some("tcp"));
    assert_eq!(json_str_field(info_trimmed, "target"), Some("Esp32"));
    assert_eq!(json_val_field(info_trimmed, "width"), Some("24"));
    assert_eq!(json_val_field(info_trimmed, "height"), Some("8"));
    assert_eq!(json_val_field(info_trimmed, "is_1bpp"), Some("true"));
    assert_eq!(json_val_field(info_trimmed, "supports_pipe"), Some("false"));
    assert_eq!(
        json_val_field(info_trimmed, "supports_partial"),
        Some("true")
    );

    // 2. Panel-matched `pattern:checker` upload using probed panel dimensions
    let up = Command::new(od)
        .args([
            "upload",
            "--transport",
            "tcp",
            "--device",
            &endpoint,
            "pattern:checker",
            "--refresh-mode",
            "full",
            "--jsonl",
        ])
        .output()
        .expect("run od tcp pattern upload");
    assert_eq!(
        up.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&up.stderr)
    );
    let up_line = String::from_utf8(up.stdout).unwrap();
    let up_trimmed = up_line.trim();
    assert_balanced_json_object(up_trimmed);
    assert_eq!(json_str_field(up_trimmed, "outcome"), Some("completed"));
    assert_eq!(json_val_field(up_trimmed, "raw_bytes"), Some("24"));
    assert_eq!(srv.delivered_bytes().len(), 24);
}

#[test]
fn cli_tcp_loopback_ota_compressed_and_target_rejection() {
    use od_device::ota::{dispatch_ota_frame, OtaAction, OtaReceiver, OtaSink};
    use od_device::storage::ConfigWriteReassembler;
    use od_device::{DisplayConfiguration, SharedDevice};
    use od_host::lan::encode_lan_frame;
    use od_ota::wire::{OtaErrorCode, OtaTarget};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    struct MemOtaSink {
        target: OtaTarget,
        written: Arc<Mutex<Vec<u8>>>,
        finished: Arc<Mutex<bool>>,
        hasher: od_crypto_rust::sha256::Sha256,
    }

    impl OtaSink for MemOtaSink {
        fn target(&self) -> Option<OtaTarget> {
            Some(self.target)
        }
        fn slot_size(&self) -> u32 {
            64 * 1024
        }
        fn ota_hasher(&mut self) -> &mut dyn od_ota::sha256::OtaHasher {
            &mut self.hasher
        }
        async fn begin(&mut self, _total_len: u32) -> Result<(), OtaErrorCode> {
            self.written.lock().unwrap().clear();
            Ok(())
        }
        async fn write_chunk(
            &mut self,
            offset: u32,
            data: &[u8],
            _stage: &mut [u8],
        ) -> Result<(), OtaErrorCode> {
            let mut buf = self.written.lock().unwrap();
            assert_eq!(buf.len(), offset as usize);
            buf.extend_from_slice(data);
            Ok(())
        }
        async fn finish(&mut self, _stage: &mut [u8]) -> Result<(), OtaErrorCode> {
            *self.finished.lock().unwrap() = true;
            Ok(())
        }
        async fn abort(&mut self) {}
    }

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback OTA listener");
    let endpoint = listener.local_addr().unwrap().to_string();
    let written = Arc::new(Mutex::new(Vec::new()));
    let finished = Arc::new(Mutex::new(false));
    let written_srv = Arc::clone(&written);
    let finished_srv = Arc::clone(&finished);

    let srv_thread = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().expect("accept OTA client");
            let mut device = SharedDevice::<64>::new(DisplayConfiguration {
                width: 8,
                height: 8,
                color_scheme: 0,
                supports_partial: false,
            })
            .unwrap();
            let mut ota_rx = OtaReceiver::default();
            let mut ota_sink = MemOtaSink {
                target: OtaTarget::Nrf52840,
                written: Arc::clone(&written_srv),
                finished: Arc::clone(&finished_srv),
                hasher: od_crypto_rust::sha256::Sha256::new(),
            };
            let mut cfg_writer = ConfigWriteReassembler::new();
            let mut scratch = [0u8; 4096];
            let mut reply = [0u8; 32];
            loop {
                let mut hdr = [0u8; 2];
                if stream.read_exact(&mut hdr).is_err() {
                    break;
                }
                let len = usize::from(u16::from_le_bytes(hdr));
                let mut frame = vec![0u8; len];
                if stream.read_exact(&mut frame).is_err() {
                    break;
                }
                if frame.len() == 2 && frame[0] == 0x00 && frame[1] == 0x43 {
                    let mut fw = [0u8; 32];
                    let n = od_device::control::encode_fw_version_reply(&mut fw).unwrap();
                    let enc = encode_lan_frame(&fw[..n]).unwrap();
                    let _ = stream.write_all(&enc);
                    continue;
                }
                let action = futures::executor::block_on(dispatch_ota_frame(
                    &frame,
                    &mut device,
                    &mut ota_rx,
                    &mut ota_sink,
                    &mut cfg_writer,
                    &mut scratch,
                    true,
                    &mut reply,
                ))
                .expect("valid OTA frame");
                match action {
                    OtaAction::None => {}
                    OtaAction::Reply(n) => {
                        let enc = encode_lan_frame(&reply[..n]).unwrap();
                        let _ = stream.write_all(&enc);
                    }
                    OtaAction::RebootAfterReply(n) => {
                        let enc = encode_lan_frame(&reply[..n]).unwrap();
                        let _ = stream.write_all(&enc);
                        break;
                    }
                }
            }
        }
    });

    // Deterministic compressible 6 KiB Rodie nRF52840 test image (spans multiple SACK batches).
    let mut image = Vec::with_capacity(6144);
    for i in 0..6144u32 {
        image.push(((i / 16) ^ (i & 0x0f)) as u8);
    }
    image[0..4].copy_from_slice(&0x2004_0000u32.to_le_bytes());
    image[4..8].copy_from_slice(&0x0000_3101u32.to_le_bytes());
    image[od_ota::family::CORTEX_M_VECTOR_TABLE_MIN_LEN..od_ota::family::RODIE_NRF_RAW_MIN_LEN]
        .copy_from_slice(od_ota::family::RODIE_NRF_IMAGE_MARKER);
    let tmp_path = std::env::temp_dir().join(format!("od-tcp-ota-{}.bin", std::process::id()));
    std::fs::write(&tmp_path, &image).expect("write temp OTA image");
    let mut esp32_image = vec![0x33u8; 256];
    esp32_image[0] = od_ota::family::ESP32_IMAGE_HEADER_MAGIC;
    esp32_image[1] = 2;
    esp32_image[od_ota::family::ESP_APP_DESC_OFFSET..od_ota::family::ESP_APP_DESC_OFFSET + 4]
        .copy_from_slice(&od_ota::family::ESP_APP_DESC_MAGIC_LE);
    esp32_image[od_ota::family::ESP_APP_DESC_PROJECT_NAME_OFFSET
        ..od_ota::family::ESP_APP_DESC_PROJECT_NAME_OFFSET + 32]
        .fill(0);
    let proj = b"od-device-xteink-x4";
    esp32_image[od_ota::family::ESP_APP_DESC_PROJECT_NAME_OFFSET
        ..od_ota::family::ESP_APP_DESC_PROJECT_NAME_OFFSET + proj.len()]
        .copy_from_slice(proj);
    let esp32_tmp_path =
        std::env::temp_dir().join(format!("od-tcp-ota-esp32-{}.bin", std::process::id()));
    std::fs::write(&esp32_tmp_path, &esp32_image).expect("write temp ESP32 OTA image");
    let od = env!("CARGO_BIN_EXE_od");

    // 1. Target mismatch (esp32c3 image+flag against nrf52840 sink) fails cleanly on wire.
    let bad = Command::new(od)
        .args([
            "ota",
            "--transport",
            "tcp",
            "--device",
            &endpoint,
            "--target",
            "esp32c3",
            esp32_tmp_path.to_str().unwrap(),
        ])
        .output()
        .expect("run od tcp ota mismatch");
    let _ = std::fs::remove_file(&esp32_tmp_path);
    assert_ne!(bad.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("TargetMismatch"),
        "stderr: {}",
        String::from_utf8_lossy(&bad.stderr)
    );

    // 2. Matching target succeeds with compressed streaming and exact payload verification.
    let ok = Command::new(od)
        .args([
            "ota",
            "--transport",
            "tcp",
            "--device",
            &endpoint,
            "--target",
            "nrf52840",
            tmp_path.to_str().unwrap(),
        ])
        .output()
        .expect("run od tcp ota success");
    let _ = std::fs::remove_file(&tmp_path);
    srv_thread.join().unwrap();
    assert_eq!(
        ok.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert!(*finished.lock().unwrap());
    assert_eq!(&*written.lock().unwrap(), &image);
}
