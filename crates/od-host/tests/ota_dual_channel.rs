//! End-to-end integration tests for dual-channel OTA format & firmware-family isolation
//! (`OD-200`) over the real `od ota` CLI binary and loopback TCP servers.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use od_device::ota::{dispatch_ota_frame, OtaAction, OtaReceiver, OtaSink};
use od_device::storage::ConfigWriteReassembler;
use od_device::{DisplayConfiguration, SharedDevice};
use od_host::lan::encode_lan_frame;
use od_ota::family::{
    CORTEX_M_VECTOR_TABLE_MIN_LEN, ESP32_IMAGE_HEADER_MAGIC, ESP_APP_DESC_MAGIC_LE,
    ESP_APP_DESC_MIN_IMAGE_LEN, ESP_APP_DESC_OFFSET, ESP_APP_DESC_PROJECT_NAME_OFFSET,
    MCUBOOT_HEADER_MIN_LEN, MCUBOOT_MAGIC_LE, PKZIP_LOCAL_HEADER_MAGIC, PKZIP_LOCAL_HEADER_MIN_LEN,
    RODIE_NRF_IMAGE_MARKER, RODIE_NRF_RAW_MIN_LEN, SILABS_GBL_MAGIC_LE, SILABS_GBL_MIN_LEN,
    UF2_MAGIC_START0_LE, UF2_MAGIC_START1_LE,
};
use od_ota::wire::{OtaErrorCode, OtaTarget};
use od_proto::generated::wire_constants::CMD_FIRMWARE_VERSION;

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
        65_536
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

fn encode_fw_version_frame(commit: &str) -> Vec<u8> {
    let mut frame = vec![0x00, CMD_FIRMWARE_VERSION as u8, 3, 7, commit.len() as u8];
    frame.extend_from_slice(commit.as_bytes());
    frame
}

fn make_rodie_nrf_image(len: usize) -> Vec<u8> {
    assert!(len >= RODIE_NRF_RAW_MIN_LEN);
    let mut img = vec![0x2Au8; len];
    img[0..4].copy_from_slice(&0x2004_0000u32.to_le_bytes());
    img[4..8].copy_from_slice(&0x0000_3101u32.to_le_bytes());
    img[CORTEX_M_VECTOR_TABLE_MIN_LEN..RODIE_NRF_RAW_MIN_LEN]
        .copy_from_slice(RODIE_NRF_IMAGE_MARKER);
    img
}

fn make_esp32_image(project_name: &[u8], total_len: usize) -> Vec<u8> {
    assert!(total_len >= ESP_APP_DESC_MIN_IMAGE_LEN);
    let mut img = vec![0x11u8; total_len];
    img[0] = ESP32_IMAGE_HEADER_MAGIC;
    img[1] = 2;
    img[ESP_APP_DESC_OFFSET..ESP_APP_DESC_OFFSET + 4].copy_from_slice(&ESP_APP_DESC_MAGIC_LE);
    img[ESP_APP_DESC_PROJECT_NAME_OFFSET..ESP_APP_DESC_PROJECT_NAME_OFFSET + 32].fill(0);
    img[ESP_APP_DESC_PROJECT_NAME_OFFSET..ESP_APP_DESC_PROJECT_NAME_OFFSET + project_name.len()]
        .copy_from_slice(project_name);
    img
}

fn make_stock_mcuboot_image() -> Vec<u8> {
    let mut img = vec![0x55u8; 256];
    img[0..4].copy_from_slice(&MCUBOOT_MAGIC_LE);
    img[8..10].copy_from_slice(&(MCUBOOT_HEADER_MIN_LEN as u16).to_le_bytes());
    img
}

fn make_stock_gbl_image() -> Vec<u8> {
    let mut img = vec![0x66u8; SILABS_GBL_MIN_LEN + 64];
    img[0..4].copy_from_slice(&SILABS_GBL_MAGIC_LE);
    img
}

fn make_stock_dfu_zip_image() -> Vec<u8> {
    let mut img = vec![0x77u8; PKZIP_LOCAL_HEADER_MIN_LEN + 64];
    img[0..4].copy_from_slice(&PKZIP_LOCAL_HEADER_MAGIC);
    img
}

struct MockOtaServer {
    endpoint: String,
    saw_ota_start: Arc<AtomicBool>,
    written: Arc<Mutex<Vec<u8>>>,
    finished: Arc<Mutex<bool>>,
    handle: std::thread::JoinHandle<()>,
}

fn start_mock_ota_server(commit: &'static str, target: OtaTarget) -> MockOtaServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock OTA server");
    let endpoint = listener.local_addr().unwrap().to_string();
    let saw_ota_start = Arc::new(AtomicBool::new(false));
    let written = Arc::new(Mutex::new(Vec::new()));
    let finished = Arc::new(Mutex::new(false));

    let saw_ota_start_srv = Arc::clone(&saw_ota_start);
    let written_srv = Arc::clone(&written);
    let finished_srv = Arc::clone(&finished);

    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept client");
        let mut device = SharedDevice::<64>::new(DisplayConfiguration {
            width: 8,
            height: 8,
            color_scheme: 0,
            supports_partial: false,
        })
        .unwrap();
        let mut ota_rx = OtaReceiver::default();
        let mut ota_sink = MemOtaSink {
            target,
            written: written_srv,
            finished: finished_srv,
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
            if frame.len() == 2 && frame[0] == 0x00 && frame[1] == CMD_FIRMWARE_VERSION as u8 {
                let fw = encode_fw_version_frame(commit);
                let _ = stream.write_all(&encode_lan_frame(&fw).unwrap());
                continue;
            }
            if frame.len() >= 2 && frame[0] == 0x00 && frame[1] == 0xA0 {
                saw_ota_start_srv.store(true, Ordering::SeqCst);
            }
            if let Some(action) = futures::executor::block_on(dispatch_ota_frame(
                &frame,
                &mut device,
                &mut ota_rx,
                &mut ota_sink,
                &mut cfg_writer,
                &mut scratch,
                true,
                &mut reply,
            )) {
                match action {
                    OtaAction::None => {}
                    OtaAction::Reply(n) => {
                        let _ = stream.write_all(&encode_lan_frame(&reply[..n]).unwrap());
                    }
                    OtaAction::RebootAfterReply(n) => {
                        let _ = stream.write_all(&encode_lan_frame(&reply[..n]).unwrap());
                        break;
                    }
                }
            }
        }
    });

    MockOtaServer {
        endpoint,
        saw_ota_start,
        written,
        finished,
        handle,
    }
}

#[test]
fn cli_ota_rodie_to_rodie_succeeds_over_tcp() {
    let image = make_rodie_nrf_image(1024);
    let tmp = std::env::temp_dir().join(format!("od200-rodie-nrf-{}.bin", std::process::id()));
    std::fs::write(&tmp, &image).expect("write image");

    let srv = start_mock_ota_server("rodie-0.1.0", OtaTarget::Nrf52840);

    let out = Command::new(env!("CARGO_BIN_EXE_od"))
        .args([
            "ota",
            "--transport",
            "tcp",
            "--device",
            &srv.endpoint,
            "--target",
            "nrf52840",
            tmp.to_str().unwrap(),
        ])
        .output()
        .expect("run od ota");
    let _ = std::fs::remove_file(&tmp);
    srv.handle.join().unwrap();

    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(srv.saw_ota_start.load(Ordering::SeqCst));
    assert!(*srv.finished.lock().unwrap());
    assert_eq!(*srv.written.lock().unwrap(), image);
}

#[test]
fn cli_ota_stock_image_for_rodie_device_fails_closed_without_ota_start() {
    let cases: [(&str, Vec<u8>); 4] = [
        ("mcuboot", make_stock_mcuboot_image()),
        ("gbl", make_stock_gbl_image()),
        ("dfuzip", make_stock_dfu_zip_image()),
        ("stock-esp32", make_esp32_image(b"OpenDisplay", 256)),
    ];

    for (label, image) in cases {
        let tmp =
            std::env::temp_dir().join(format!("od200-stock-{label}-{}.bin", std::process::id()));
        std::fs::write(&tmp, &image).expect("write stock image");

        let srv = start_mock_ota_server("rodie-0.1.0", OtaTarget::Nrf52840);

        let out = Command::new(env!("CARGO_BIN_EXE_od"))
            .args([
                "ota",
                "--transport",
                "tcp",
                "--device",
                &srv.endpoint,
                "--target",
                "nrf52840",
                tmp.to_str().unwrap(),
            ])
            .output()
            .expect("run od ota");
        let _ = std::fs::remove_file(&tmp);
        srv.handle.join().unwrap();

        assert_ne!(out.status.code(), Some(0), "case {label} must fail closed");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("refusing cross-flash"),
            "case {label} stderr: {stderr}"
        );
        assert!(
            !srv.saw_ota_start.load(Ordering::SeqCst),
            "case {label} must never transmit CMD_OTA_START"
        );
        assert!(!*srv.finished.lock().unwrap());
    }
}

#[test]
fn cli_ota_rodie_image_for_stock_device_fails_closed_without_ota_start() {
    let cases: [(&str, &str, Vec<u8>); 2] = [
        ("rodie-nrf", "nrf52840", make_rodie_nrf_image(256)),
        (
            "rodie-esp32",
            "esp32c3",
            make_esp32_image(b"od-device-xteink-x4", 256),
        ),
    ];

    for (label, target, image) in cases {
        let tmp =
            std::env::temp_dir().join(format!("od200-rodie-{label}-{}.bin", std::process::id()));
        std::fs::write(&tmp, &image).expect("write rodie image");

        let srv = start_mock_ota_server("a1b2c3d4", OtaTarget::Nrf52840);

        let out = Command::new(env!("CARGO_BIN_EXE_od"))
            .args([
                "ota",
                "--transport",
                "tcp",
                "--device",
                &srv.endpoint,
                "--target",
                target,
                tmp.to_str().unwrap(),
            ])
            .output()
            .expect("run od ota");
        let _ = std::fs::remove_file(&tmp);
        srv.handle.join().unwrap();

        assert_ne!(out.status.code(), Some(0), "case {label} must fail closed");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("refusing cross-flash"),
            "case {label} stderr: {stderr}"
        );
        assert!(
            !srv.saw_ota_start.load(Ordering::SeqCst),
            "case {label} must never transmit CMD_OTA_START"
        );
        assert!(!*srv.finished.lock().unwrap());
    }
}

#[test]
fn cli_ota_stock_to_stock_validates_channel_and_never_sends_rodie_start() {
    let image = make_stock_mcuboot_image();
    let tmp = std::env::temp_dir().join(format!("od200-stock-ok-{}.bin", std::process::id()));
    std::fs::write(&tmp, &image).expect("write stock image");

    let srv = start_mock_ota_server("a1b2c3d4", OtaTarget::Nrf52840);

    let out = Command::new(env!("CARGO_BIN_EXE_od"))
        .args([
            "ota",
            "--transport",
            "tcp",
            "--device",
            &srv.endpoint,
            "--target",
            "nrf52840",
            tmp.to_str().unwrap(),
        ])
        .output()
        .expect("run od ota");
    let _ = std::fs::remove_file(&tmp);
    srv.handle.join().unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "validated Stock OpenDisplay target + StockMcuboot image -> StockMcubootSmp channel"
        ),
        "stderr: {stderr}"
    );
    assert!(
        !srv.saw_ota_start.load(Ordering::SeqCst),
        "Stock -> Stock must never fall back to Rodie CMD_OTA_START"
    );
}

#[test]
fn cli_ota_rejects_corrupt_and_unsupported_headers_before_connecting() {
    let mut uf2 = vec![0u8; 512];
    uf2[0..4].copy_from_slice(&UF2_MAGIC_START0_LE);
    uf2[4..8].copy_from_slice(&UF2_MAGIC_START1_LE);

    let mut generic_cm = vec![0x00u8; 128];
    generic_cm[0..4].copy_from_slice(&0x2004_0000u32.to_le_bytes());
    generic_cm[4..8].copy_from_slice(&0x0000_3101u32.to_le_bytes());

    for (label, bytes, expected_err) in [
        ("empty", Vec::new(), "Empty"),
        ("garbage", vec![0xDEu8; 128], "UnrecognizedFormat"),
        ("generic-cortex-m", generic_cm, "UnrecognizedFormat"),
        (
            "foreign-esp32",
            make_esp32_image(b"esp-idf-blink", 256),
            "UnrecognizedFormat",
        ),
        ("uf2", uf2, "UnsupportedContainer"),
    ] {
        let tmp =
            std::env::temp_dir().join(format!("od200-bad-{label}-{}.bin", std::process::id()));
        std::fs::write(&tmp, &bytes).expect("write bad image");

        // Unreachable address proves preflight fails BEFORE any network connection.
        let out = Command::new(env!("CARGO_BIN_EXE_od"))
            .args([
                "ota",
                "--transport",
                "tcp",
                "--device",
                "127.0.0.1:1",
                "--target",
                "nrf52840",
                tmp.to_str().unwrap(),
            ])
            .output()
            .expect("run od ota");
        let _ = std::fs::remove_file(&tmp);

        assert_eq!(out.status.code(), Some(2), "case {label} must exit USAGE");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected_err),
            "case {label} expected {expected_err}, stderr: {stderr}"
        );
    }
}

#[test]
fn cli_ota_rejects_rodie_cross_architecture_before_connecting() {
    let cases: [(&str, &str, Vec<u8>); 2] = [
        (
            "nrf-target-with-esp32-img",
            "nrf52840",
            make_esp32_image(b"od-device-xteink-x4", 256),
        ),
        (
            "esp32-target-with-nrf-img",
            "esp32c3",
            make_rodie_nrf_image(256),
        ),
    ];

    for (label, target, bytes) in cases {
        let tmp =
            std::env::temp_dir().join(format!("od200-arch-{label}-{}.bin", std::process::id()));
        std::fs::write(&tmp, &bytes).expect("write image");

        // Unreachable address proves preflight rejects cross-arch BEFORE any TCP connect.
        let out = Command::new(env!("CARGO_BIN_EXE_od"))
            .args([
                "ota",
                "--transport",
                "tcp",
                "--device",
                "127.0.0.1:1",
                "--target",
                target,
                tmp.to_str().unwrap(),
            ])
            .output()
            .expect("run od ota");
        let _ = std::fs::remove_file(&tmp);

        assert_eq!(out.status.code(), Some(2), "case {label} must exit USAGE");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("refusing cross-architecture Rodie flash"),
            "case {label} stderr: {stderr}"
        );
    }
}
