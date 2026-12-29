//! Integration tests for `OD-165` + `OD-33` frame-budget consistency across
//! `od info`, `od upload`, `od config`, `od ota`, and BLE `VaultAuthTransport`:
//! 1. Configured `--encryption-key` against an open (unclaimed) peer negotiates
//!    `Plain` (`0x0054 -> UNCLAIMED`), restores the full plaintext route frame
//!    budget, reports exact `"max_payload":36` in `od info --mtu 36`, refreshes
//!    `Coordinator::update_device_max_payload` on `AuthCompleted` for `od config`
//!    (`read` + `set --yes`), and completes `upload` and `ota`.
//! 2. Vault-claimed SEC2 peer (`OD_VAULT_PATH`) WITHOUT `--encryption-key` at a
//!    constrained `--mtu 100` reserves `Sec2H2d` record expansion (`16 B`) from
//!    the vault before sending, reports exact `"max_payload":84` in `od info`,
//!    authenticates via SEC2 (`0x0056`), keeps every sealed wire frame `<= 100`
//!    bytes, and completes `info`, `config read`, `upload`, and `ota`.
//! 3. MTU reduction (`100 -> 20`, leaving `20 - 16 = 4 < 6` under SEC2) fails
//!    closed before transmitting oversized data frames.
//! 4. BLE `VaultAuthTransport<ScriptedBleTransport>` enforces GATT MTU limits
//!    across claimed SEC2 `0x0085` `OD_ERR_DRIVE_UNSUPPORTED` Pipe-to-Direct
//!    fallback, mid-session BLE MTU reduction (`att_mtu: 83 -> 55`), and an
//!    open BLE peer with a configured SEC2 key restoring the negotiated `Plain`
//!    GATT payload budget.

use std::future::Future;
use std::net::TcpListener;
use std::path::PathBuf;
use std::pin::pin;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::Duration;

use embedded_io_async::{ErrorKind, ErrorType, Read, Write};
use od_device::control::{ControlCommitError, DeviceControl, DeviceIdentConfig};
use od_device::ota::OtaSink;
use od_device::security::build_claimed_security_config;
use od_device::{DisplayConfiguration, DisplaySink, PartialRect, RefreshMode, SharedDevice};
use od_device_net::cadence::{RadioCadence, RadioCadenceConfig};
use od_device_net::session::serve_tcp_connection;
use od_host::auth::{VaultAuthTransport, VaultAuthenticator};
use od_host::ble::{BleFaultScript, BleMtuLimits, ScriptedBleTransport};
use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::MemoryStorage;
use od_host::coordinator::types::{
    CallerId, CallerPermissions, CoordinatorConfig, CoordinatorEffect, CoordinatorEvent,
    DeviceSnapshot, JobSpec, ResultLookup, RouteCapabilities, RouteKind, RouteSelection,
    TerminalOutcome, UploadImageSpec, UploadRefreshMode,
};
use od_host::coordinator::{Coordinator, WakePlan};
use od_host::scripted::DeterministicClock;
use od_host::update::{AsyncClock, AsyncTransport};
use od_host::vault::{AuthProtocol, DeviceAlias, KeyKind, KeyMaterial, KeySlot, SharedDeviceVault};
use od_ota::wire::{OtaErrorCode, OtaTarget};
use od_proto::budget::ProtectionOverhead;
use od_proto::config::FlexBuilder;
use od_proto::direct::{DirectSecurity, TransferCapabilities};
use od_proto::drive_modes::DriveModeCapabilities;
use od_proto::generated::tlv_schema::DisplayConfig;
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;

fn unique_temp_dir(prefix: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("od165-{prefix}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

struct TrackingTcpStream {
    inner: std::net::TcpStream,
    hdr: [u8; 2],
    hdr_pos: usize,
    rem_body: usize,
    max_observed_h2d_payload: Arc<AtomicUsize>,
}

impl TrackingTcpStream {
    fn new(inner: std::net::TcpStream, max_observed_h2d_payload: Arc<AtomicUsize>) -> Self {
        Self {
            inner,
            hdr: [0u8; 2],
            hdr_pos: 0,
            rem_body: 0,
            max_observed_h2d_payload,
        }
    }

    fn observe_bytes(&mut self, mut chunk: &[u8]) {
        while !chunk.is_empty() {
            if self.rem_body > 0 {
                let take = self.rem_body.min(chunk.len());
                self.rem_body -= take;
                chunk = &chunk[take..];
            } else {
                let need = 2 - self.hdr_pos;
                let take = need.min(chunk.len());
                self.hdr[self.hdr_pos..self.hdr_pos + take].copy_from_slice(&chunk[..take]);
                self.hdr_pos += take;
                chunk = &chunk[take..];
                if self.hdr_pos == 2 {
                    let frame_len = usize::from(u16::from_le_bytes(self.hdr));
                    self.max_observed_h2d_payload
                        .fetch_max(frame_len, Ordering::Relaxed);
                    self.hdr_pos = 0;
                    self.rem_body = frame_len;
                }
            }
        }
    }
}

impl ErrorType for TrackingTcpStream {
    type Error = ErrorKind;
}

impl Read for TrackingTcpStream {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        let n = std::io::Read::read(&mut self.inner, buf).map_err(|_| ErrorKind::Other)?;
        self.observe_bytes(&buf[..n]);
        Ok(n)
    }
}

impl Write for TrackingTcpStream {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        std::io::Write::write(&mut self.inner, buf).map_err(|_| ErrorKind::Other)
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        std::io::Write::flush(&mut self.inner).map_err(|_| ErrorKind::Other)
    }
}

struct MemDisplaySink {
    delivered: Arc<Mutex<Vec<u8>>>,
}

impl DisplaySink for MemDisplaySink {
    type Error = ();

    async fn begin_frame(
        &mut self,
        _: DisplayConfiguration,
        _: Option<PartialRect>,
    ) -> Result<(), ()> {
        Ok(())
    }

    async fn write_chunk(&mut self, offset: usize, data: &[u8]) -> Result<(), ()> {
        let mut buf = self.delivered.lock().unwrap();
        if offset == 0 {
            buf.clear();
        }
        buf.extend_from_slice(data);
        Ok(())
    }

    async fn refresh(&mut self, _: RefreshMode) -> Result<(), ()> {
        Ok(())
    }

    async fn abort(&mut self) {}
}

struct MemOtaSink {
    written: Arc<Mutex<Vec<u8>>>,
    hasher: od_crypto_rust::sha256::Sha256,
}

impl OtaSink for MemOtaSink {
    fn target(&self) -> Option<OtaTarget> {
        Some(OtaTarget::Esp32C3)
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
        Ok(())
    }

    async fn abort(&mut self) {}
}

struct TestControl {
    display: DisplayConfiguration,
    config: Vec<u8>,
    shared_config: Arc<Mutex<Vec<u8>>>,
    uid: [u8; 8],
    rng_state: u64,
}

impl od_device::control::BoardCrypto for TestControl {
    fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
        for b in dest.iter_mut() {
            self.rng_state = self
                .rng_state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *b = (self.rng_state >> 32) as u8;
        }
        true
    }

    fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
        &od_crypto_rust::SoftwareAes128
    }

    fn p256_engine(&self) -> &dyn od_device::control::P256Provider {
        &od_crypto_rust::sec2::ecdh::SoftwareP256
    }

    fn sec2_uid(&self) -> [u8; 8] {
        self.uid
    }
}

impl DeviceControl for TestControl {
    type Crypto = Self;

    fn board_crypto(&self) -> &Self::Crypto {
        self
    }

    fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
        self
    }

    fn ident(&self) -> DeviceIdentConfig {
        DeviceIdentConfig {
            display: self.display,
            target: FirmwareTarget::Esp32,
            panel_ic_type: 39,
            board: Some("od165-test"),
        }
    }

    fn current_config(&self) -> &[u8] {
        &self.config
    }

    async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ControlCommitError> {
        self.config = blob.to_vec();
        *self.shared_config.lock().unwrap() = blob.to_vec();
        Ok(())
    }

    fn reboot(&mut self) -> ! {
        panic!("simulated reboot after OTA finish")
    }
}

fn build_64x16_flex_config(claimed_key: Option<[u8; 16]>) -> Vec<u8> {
    let mut buf = [0u8; 256];
    let mut builder = FlexBuilder::new(&mut buf).expect("flex builder");
    let mut d = DisplayConfig::zeroed();
    d.set_instance_number(0);
    d.set_pixel_width(64);
    d.set_pixel_height(16);
    d.set_color_scheme(wire::OD_COLOR_SCHEME_MONO as u8);
    d.set_partial_update_support(1);
    d.set_transmission_modes(
        (wire::OD_TRANSMISSION_MODE_PIPE_WRITE | wire::OD_TRANSMISSION_MODE_STREAMING_DECOMPRESSION)
            as u8,
    );
    builder.push(&d).expect("push DisplayConfig");
    let base = builder.finish().expect("finish FlexBuilder").to_vec();

    if let Some(key) = claimed_key {
        let mut locked_buf = [0u8; 512];
        build_claimed_security_config(&key, 120, &base, &mut locked_buf)
            .expect("build_claimed_security_config")
            .to_vec()
    } else {
        base
    }
}

struct RunningDeviceServer {
    endpoint: String,
    delivered_display: Arc<Mutex<Vec<u8>>>,
    delivered_ota: Arc<Mutex<Vec<u8>>>,
    committed_config: Arc<Mutex<Vec<u8>>>,
    max_h2d_frame: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl RunningDeviceServer {
    fn start(claimed_key: Option<[u8; 16]>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        listener.set_nonblocking(true).expect("set nonblocking");
        let endpoint = listener.local_addr().expect("local_addr").to_string();
        let delivered_display = Arc::new(Mutex::new(Vec::new()));
        let delivered_ota = Arc::new(Mutex::new(Vec::new()));
        let committed_config = Arc::new(Mutex::new(build_64x16_flex_config(claimed_key)));
        let max_h2d_frame = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let disp_bg = Arc::clone(&delivered_display);
        let ota_bg = Arc::clone(&delivered_ota);
        let cfg_bg = Arc::clone(&committed_config);
        let max_bg = Arc::clone(&max_h2d_frame);
        let stop_bg = Arc::clone(&stop);
        let display = DisplayConfiguration {
            width: 64,
            height: 16,
            color_scheme: wire::OD_COLOR_SCHEME_MONO as u8,
            supports_partial: true,
        };

        let handle = thread::spawn(move || {
            let mut now_ms = 1_000u64;
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut tracked = TrackingTcpStream::new(stream, Arc::clone(&max_bg));
                        let mut device = SharedDevice::<4096>::new(display).expect("SharedDevice");
                        let mut disp_sink = MemDisplaySink {
                            delivered: Arc::clone(&disp_bg),
                        };
                        let mut ota_sink = MemOtaSink {
                            written: Arc::clone(&ota_bg),
                            hasher: od_crypto_rust::sha256::Sha256::new(),
                        };
                        let cur_cfg = cfg_bg.lock().unwrap().clone();
                        let mut control = TestControl {
                            display,
                            config: cur_cfg,
                            shared_config: Arc::clone(&cfg_bg),
                            uid: [0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80],
                            rng_state: 0x1234_5678_9ABC_DEF0,
                        };
                        let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
                        let mut rx_buf = [0u8; 4096];
                        let mut chunk_buf = [0u8; 4096];
                        let mut scratch = [0u8; 4096];
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            futures::executor::block_on(serve_tcp_connection(
                                &mut tracked,
                                &mut device,
                                &mut disp_sink,
                                &mut control,
                                &mut ota_sink,
                                &mut cadence,
                                &mut rx_buf,
                                &mut chunk_buf,
                                &mut scratch,
                                || {
                                    now_ms += 1;
                                    now_ms
                                },
                            ))
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            endpoint,
            delivered_display,
            delivered_ota,
            committed_config,
            max_h2d_frame,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for RunningDeviceServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(&self.endpoint);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn od165_configured_key_with_open_peer_restores_plaintext_budget_for_info_upload_and_ota() {
    let srv = RunningDeviceServer::start(None);
    let od = env!("CARGO_BIN_EXE_od");
    let key_hex = "00112233445566778899aabbccddeeff";
    let dir = unique_temp_dir("open-peer");
    let empty_vault = dir.join("empty.sqlite3");

    // 1. `od info --mtu 36` with configured --encryption-key against open peer
    //    reports negotiated `"max_payload":36` (not conservative 36 - 16 = 20!).
    let info = Command::new(od)
        .env("OD_VAULT_PATH", &empty_vault)
        .args([
            "info",
            "--transport",
            "tcp",
            "--device",
            &srv.endpoint,
            "--mtu",
            "36",
            "--encryption-key",
            key_hex,
            "--jsonl",
        ])
        .output()
        .expect("run od info open peer");
    assert_eq!(
        info.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&info.stderr)
    );
    let info_out = String::from_utf8_lossy(&info.stdout);
    assert!(info_out.contains("\"width\":64"), "stdout: {info_out}");
    assert!(
        info_out.contains("\"max_payload\":36"),
        "expected negotiated Plain max_payload 36 in od info stdout: {info_out}"
    );

    // 2. `od config read` + `od config set --yes` with --mtu 60 and --encryption-key
    //    against open peer: pre-probe budget is 60 - 16 = 44 B (too small for the 55 B
    //    `CMD_CONFIG_WRITE` frame carrying the 51 B Flex config!), then `AuthCompleted`
    //    refreshes `coord.update_device_max_payload` to 60 B (`Plain`) so `WriteConfig`
    //    succeeds and emits the 55 B `CMD_CONFIG_WRITE` frame (44 < 55 <= 60).
    let cfg_open_read = Command::new(od)
        .env("OD_VAULT_PATH", &empty_vault)
        .args([
            "config",
            "read",
            "--transport",
            "tcp",
            "--device",
            &srv.endpoint,
            "--mtu",
            "60",
            "--encryption-key",
            key_hex,
            "--json",
        ])
        .output()
        .expect("run od config read open peer");
    assert_eq!(
        cfg_open_read.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&cfg_open_read.stderr)
    );

    let before_cfg = srv.committed_config.lock().unwrap().clone();
    let backup_path = dir.join("open-peer-backup.bin");
    srv.max_h2d_frame.store(0, Ordering::Relaxed);
    let cfg_open_set = Command::new(od)
        .env("OD_VAULT_PATH", &empty_vault)
        .args([
            "config",
            "set",
            "--transport",
            "tcp",
            "--device",
            &srv.endpoint,
            "--mtu",
            "60",
            "--encryption-key",
            key_hex,
            "--yes",
            "--backup",
            backup_path.to_str().unwrap(),
            "display[0].panel_ic_type=40",
        ])
        .output()
        .expect("run od config set open peer");
    assert_eq!(
        cfg_open_set.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&cfg_open_set.stderr)
    );
    let max_cfg_set = srv.max_h2d_frame.load(Ordering::Relaxed);
    assert!(
        max_cfg_set > 44 && max_cfg_set <= 60,
        "open-peer config set must refresh negotiated Plain budget (44 < {max_cfg_set} <= 60)"
    );
    assert_ne!(
        *srv.committed_config.lock().unwrap(),
        before_cfg,
        "od config set --yes must commit updated config blob"
    );

    // 3. `od upload` with --mtu 36 and configured --encryption-key against open peer:
    //    pre-probe budget is 36 - 16 = 20 B (fits ReadIdent/ReadConfig), then 0x0054
    //    negotiates Plain and restores the full 36 B route budget so uncompressed
    //    128 B upload (64x16 1bpp) uses full 36 B frames (> 20 B)!
    srv.max_h2d_frame.store(0, Ordering::Relaxed);
    let up = Command::new(od)
        .env("OD_VAULT_PATH", &empty_vault)
        .args([
            "upload",
            "--transport",
            "tcp",
            "--device",
            &srv.endpoint,
            "--mtu",
            "36",
            "--encryption-key",
            key_hex,
            "--compression",
            "none",
            "pattern:checker",
            "--refresh-mode",
            "full",
            "--jsonl",
        ])
        .output()
        .expect("run od upload open peer");
    assert_eq!(
        up.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&up.stderr)
    );
    let max_seen = srv.max_h2d_frame.load(Ordering::Relaxed);
    assert!(
        max_seen > 20 && max_seen <= 36,
        "open peer should restore negotiated Plain budget (20 < {max_seen} <= 36)"
    );
    assert_eq!(srv.delivered_display.lock().unwrap().len(), 128);

    // 3. `od ota` with configured --encryption-key against open peer succeeds.
    let mut ota_img = vec![0xA5u8; 512];
    ota_img[0] = od_ota::family::ESP32_IMAGE_HEADER_MAGIC;
    ota_img[1] = 2;
    ota_img[od_ota::family::ESP_APP_DESC_OFFSET..od_ota::family::ESP_APP_DESC_OFFSET + 4]
        .copy_from_slice(&od_ota::family::ESP_APP_DESC_MAGIC_LE);
    ota_img[od_ota::family::ESP_APP_DESC_PROJECT_NAME_OFFSET
        ..od_ota::family::ESP_APP_DESC_PROJECT_NAME_OFFSET + 32]
        .fill(0);
    let proj = b"od-device-xteink-x4";
    ota_img[od_ota::family::ESP_APP_DESC_PROJECT_NAME_OFFSET
        ..od_ota::family::ESP_APP_DESC_PROJECT_NAME_OFFSET + proj.len()]
        .copy_from_slice(proj);
    let ota_path = dir.join("fw.bin");
    std::fs::write(&ota_path, &ota_img).expect("write ota bin");
    let ota = Command::new(od)
        .env("OD_VAULT_PATH", &empty_vault)
        .args([
            "ota",
            "--transport",
            "tcp",
            "--device",
            &srv.endpoint,
            "--target",
            "esp32c3",
            "--encryption-key",
            key_hex,
            ota_path.to_str().unwrap(),
        ])
        .output()
        .expect("run od ota open peer");
    assert_eq!(
        ota.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&ota.stderr)
    );
    assert_eq!(&*srv.delivered_ota.lock().unwrap(), &ota_img);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn od165_vault_claimed_sec2_peer_without_cli_key_respects_mtu_budget_across_info_config_upload_and_ota(
) {
    let k_dev = [
        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF,
        0x01,
    ];
    let srv = RunningDeviceServer::start(Some(k_dev));

    let dir = unique_temp_dir("vault-claimed");
    let vault_path = dir.join("vault.sqlite3");
    let hw = "aa:bb:cc:11:22:33";
    {
        let vault = SharedDeviceVault::open_protected(&vault_path).expect("open protected vault");
        vault.with_vault(|v| {
            v.record_claim(
                hw,
                AuthProtocol::Sec2Ecdh,
                KeySlot::PRIMARY,
                KeyKind::Sec2Master,
                &KeyMaterial::from_bytes(k_dev),
                Some(120_000),
                1_000,
            )
            .expect("record claim");
            v.upsert_alias(&DeviceAlias {
                route_key: format!("lan:{}", srv.endpoint),
                hardware_key: hw.into(),
                route_kind: "lan".into(),
                last_seen_ms: 1_001,
            })
            .expect("upsert lan alias");
        });
    }

    let od = env!("CARGO_BIN_EXE_od");

    // 1. `od info` without --encryption-key authenticates via OD_VAULT_PATH at --mtu 100.
    srv.max_h2d_frame.store(0, Ordering::Relaxed);
    let info = Command::new(od)
        .env("OD_VAULT_PATH", &vault_path)
        .args([
            "info",
            "--transport",
            "tcp",
            "--device",
            &srv.endpoint,
            "--mtu",
            "100",
            "--jsonl",
        ])
        .output()
        .expect("run od info vault-claimed");
    assert_eq!(
        info.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&info.stderr)
    );
    let claimed_info_out = String::from_utf8_lossy(&info.stdout);
    assert!(
        claimed_info_out.contains("\"max_payload\":84"),
        "expected SEC2 negotiated max_payload 84 (100 - 16) in od info stdout: {claimed_info_out}"
    );
    assert!(
        srv.max_h2d_frame.load(Ordering::Relaxed) <= 100,
        "info H2D wire frame exceeded --mtu 100: {}",
        srv.max_h2d_frame.load(Ordering::Relaxed)
    );

    // 2. `od config read` without --encryption-key authenticates via OD_VAULT_PATH at --mtu 100.
    srv.max_h2d_frame.store(0, Ordering::Relaxed);
    let cfg_read = Command::new(od)
        .env("OD_VAULT_PATH", &vault_path)
        .args([
            "config",
            "read",
            "--transport",
            "tcp",
            "--device",
            &srv.endpoint,
            "--mtu",
            "100",
            "--json",
        ])
        .output()
        .expect("run od config read vault-claimed");
    assert_eq!(
        cfg_read.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&cfg_read.stderr)
    );
    assert!(
        srv.max_h2d_frame.load(Ordering::Relaxed) <= 100,
        "config read H2D wire frame exceeded --mtu 100: {}",
        srv.max_h2d_frame.load(Ordering::Relaxed)
    );

    // 3. `od upload` without --encryption-key authenticates via OD_VAULT_PATH at --mtu 100
    //    and never exceeds 100 wire bytes on the 128 B image even after +16 B SEC2 sealing!
    srv.max_h2d_frame.store(0, Ordering::Relaxed);
    let up = Command::new(od)
        .env("OD_VAULT_PATH", &vault_path)
        .args([
            "upload",
            "--transport",
            "tcp",
            "--device",
            &srv.endpoint,
            "--mtu",
            "100",
            "--compression",
            "none",
            "pattern:checker",
            "--refresh-mode",
            "full",
            "--jsonl",
        ])
        .output()
        .expect("run od upload vault-claimed");
    assert_eq!(
        up.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&up.stderr)
    );
    let max_up = srv.max_h2d_frame.load(Ordering::Relaxed);
    assert!(
        max_up <= 100,
        "upload H2D wire frame exceeded --mtu 100: {max_up}"
    );
    assert_eq!(srv.delivered_display.lock().unwrap().len(), 128);

    // 4a. Exact minimum BLE 4.0 MTU boundary (20 B) under SEC2 (`20 - 16 = 4 == MIN_VIABLE_ROUTE_PAYLOAD`)
    //     succeeds and keeps every sealed H2D wire frame <= 20 B (exact 20 B on 0x0071 DATA)!
    srv.max_h2d_frame.store(0, Ordering::Relaxed);
    let exact_min = Command::new(od)
        .env("OD_VAULT_PATH", &vault_path)
        .args([
            "upload",
            "--transport",
            "tcp",
            "--device",
            &srv.endpoint,
            "--mtu",
            "20",
            "--compression",
            "none",
            "pattern:checker",
            "--refresh-mode",
            "full",
        ])
        .output()
        .expect("run od upload exact mtu 20");
    assert_eq!(
        exact_min.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&exact_min.stderr)
    );
    assert_eq!(
        srv.max_h2d_frame.load(Ordering::Relaxed),
        20,
        "exact --mtu 20 under SEC2 must cap every wire frame at 20 B"
    );

    // 4b. One byte below minimum (`--mtu 19`: `19 - 16 = 3 < MIN_VIABLE_ROUTE_PAYLOAD = 4`)
    //     fails closed upfront before connecting or transmitting any wire frames.
    srv.max_h2d_frame.store(0, Ordering::Relaxed);
    let too_small = Command::new(od)
        .env("OD_VAULT_PATH", &vault_path)
        .args([
            "upload",
            "--transport",
            "tcp",
            "--device",
            &srv.endpoint,
            "--mtu",
            "19",
            "pattern:checker",
        ])
        .output()
        .expect("run od upload mtu 19");
    assert_ne!(too_small.status.code(), Some(0));
    assert_eq!(
        srv.max_h2d_frame.load(Ordering::Relaxed),
        0,
        "below-minimum --mtu 19 must fail closed before sending any wire frames"
    );

    // 5. `od ota` without --encryption-key resolves SEC2 key from OD_VAULT_PATH and succeeds.
    let mut ota_img = vec![0x3Cu8; 1024];
    ota_img[0] = od_ota::family::ESP32_IMAGE_HEADER_MAGIC;
    ota_img[1] = 2;
    ota_img[od_ota::family::ESP_APP_DESC_OFFSET..od_ota::family::ESP_APP_DESC_OFFSET + 4]
        .copy_from_slice(&od_ota::family::ESP_APP_DESC_MAGIC_LE);
    ota_img[od_ota::family::ESP_APP_DESC_PROJECT_NAME_OFFSET
        ..od_ota::family::ESP_APP_DESC_PROJECT_NAME_OFFSET + 32]
        .fill(0);
    let proj = b"od-device-xteink-x4";
    ota_img[od_ota::family::ESP_APP_DESC_PROJECT_NAME_OFFSET
        ..od_ota::family::ESP_APP_DESC_PROJECT_NAME_OFFSET + proj.len()]
        .copy_from_slice(proj);
    let ota_path = dir.join("claimed-fw.bin");
    std::fs::write(&ota_path, &ota_img).expect("write ota bin");
    let ota = Command::new(od)
        .env("OD_VAULT_PATH", &vault_path)
        .args([
            "ota",
            "--transport",
            "tcp",
            "--device",
            &srv.endpoint,
            "--target",
            "esp32c3",
            ota_path.to_str().unwrap(),
        ])
        .output()
        .expect("run od ota vault-claimed");
    assert_eq!(
        ota.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&ota.stderr)
    );
    assert_eq!(&*srv.delivered_ota.lock().unwrap(), &ota_img);

    let _ = std::fs::remove_dir_all(&dir);
}

fn block_on_ready<F: Future>(fut: F) -> F::Output {
    let mut f = pin!(fut);
    let mut cx = Context::from_waker(Waker::noop());
    for _ in 0..5_000 {
        if let Poll::Ready(out) = f.as_mut().poll(&mut cx) {
            return out;
        }
    }
    panic!("future did not resolve synchronously within 5000 polls");
}

fn sec2_adjusted_ble_payload(raw_max: usize, overhead: ProtectionOverhead) -> usize {
    let record_expansion = overhead.bytes().saturating_sub(2);
    od_proto::budget::effective_plaintext_budget(raw_max, record_expansion, 2)
        .expect("viable BLE plaintext budget")
        .0
}

fn seed_ble_drive_caps(
    coord: &mut Coordinator<MemoryStorage>,
    dev: od_host::coordinator::types::DeviceId,
    caps: TransferCapabilities,
    drive_caps: DriveModeCapabilities,
) {
    let mut snap: DeviceSnapshot = coord
        .snapshot()
        .devices
        .into_iter()
        .find(|d| d.device_id == dev)
        .expect("ingested BLE device snapshot");
    snap.panel = Some((64, 16));
    snap.transfer_capabilities = caps;
    snap.drive_capabilities = Some(drive_caps);
    coord.seed_cached_snapshot(dev, &snap);
}

fn drive_ble_coord_job(
    coord: &mut Coordinator<MemoryStorage>,
    dev: od_host::coordinator::types::DeviceId,
    transport: &mut VaultAuthTransport<ScriptedBleTransport>,
    clock: &DeterministicClock,
    auth: &mut VaultAuthenticator,
    raw_max_payload: usize,
    spec: JobSpec,
) {
    let caller = CallerId::new("od165-ble");
    let perms = CallerPermissions {
        require_auth: auth.device_requires_auth(dev),
        ..CallerPermissions::default()
    };
    let job = coord
        .submit_job(
            clock.now_ms(),
            caller.clone(),
            perms,
            dev,
            RouteSelection::Automatic,
            spec,
        )
        .expect("submit BLE job");
    let mut pending_event: Option<CoordinatorEvent> = None;
    for _ in 0..2_000 {
        if matches!(pending_event, Some(CoordinatorEvent::AuthCompleted { .. })) {
            let negotiated = sec2_adjusted_ble_payload(
                raw_max_payload,
                transport.negotiated_protection_overhead(),
            );
            let _ = coord.update_device_max_payload(dev, negotiated);
        }
        let now_ms = clock.now_ms();
        let turn = coord.step_turn(now_ms, pending_event.take(), auth);
        let effects: Vec<CoordinatorEffect> = turn.effects.into_vec();
        if !effects.is_empty() {
            block_on_ready(transport.dispatch(effects, now_ms));
        }
        if let ResultLookup::Completed(outcome) = coord.lookup_result(now_ms, &caller, job) {
            match outcome {
                TerminalOutcome::Completed(_) => return,
                other => panic!("BLE job failed: {other:?}"),
            }
        }
        if matches!(turn.next_wake, WakePlan::Ready) {
            continue;
        }
        let mut cx = Context::from_waker(Waker::noop());
        let ev_poll = {
            let mut next_fut = pin!(transport.next_event());
            next_fut.as_mut().poll(&mut cx)
        };
        match ev_poll {
            Poll::Ready(Some(ev)) => pending_event = Some(ev),
            Poll::Ready(None) => panic!("BLE transport closed early"),
            Poll::Pending => {
                if let WakePlan::WaitUntil(deadline) = turn.next_wake {
                    clock.advance_by(deadline.saturating_sub(clock.now_ms()));
                } else {
                    panic!("BLE job parked with no transport events");
                }
            }
        }
    }
    panic!("drive_ble_coord_job exceeded 2000 iterations");
}

#[test]
fn od165_ble_vault_auth_transport_enforces_mtu_change_open_peer_and_pipe_to_direct_fallback() {
    let dir = unique_temp_dir("ble-sec2");
    let vault_path = dir.join("ble-vault.sqlite3");
    let k_dev = [0x42u8; 16];
    let uid = [0xAA, 0xBB, 0xCC, 0xDD, 0x11, 0x22, 0x33, 0x44];
    let hw = "aa:bb:cc:dd:11:22";

    let vault = SharedDeviceVault::open_protected(&vault_path).expect("open BLE vault");
    vault.with_vault(|v| {
        v.record_claim(
            hw,
            AuthProtocol::Sec2Ecdh,
            KeySlot::PRIMARY,
            KeyKind::Sec2Master,
            &KeyMaterial::from_bytes(k_dev),
            Some(120_000),
            1_000,
        )
        .expect("record BLE claim");
        v.upsert_alias(&DeviceAlias {
            route_key: "ble:ble-sec2-01".into(),
            hardware_key: hw.into(),
            route_kind: "ble".into(),
            last_seen_ms: 1_001,
        })
        .expect("upsert BLE alias");
    });

    let caps = TransferCapabilities {
        supports_pipe: true,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: true,
    };
    let drive_caps =
        DriveModeCapabilities::from_parts(false, false, false, false, false, false, 0, 8, 8, false);
    let image: Vec<u8> = (0..128u16)
        .map(|i| (i.wrapping_mul(29) & 0xFF) as u8)
        .collect();
    let make_drive_upload = |bytes: Vec<u8>| {
        JobSpec::UploadImage(UploadImageSpec {
            frame_bytes: bytes,
            width: 64,
            height: 16,
            want_partial: false,
            partial_rect: None,
            new_etag: None,
            refresh_mode: UploadRefreshMode::Full,
            prefer_compression: false,
            require_auth: true,
            security: DirectSecurity::Plaintext,
            drive_mode: Some(0),
        })
    };

    // --- (A) Claimed SEC2 BLE peer at att_mtu=83 (80 B GATT write cap, 64 B unsealed)
    //         with 0x0085 OD_ERR_DRIVE_UNSUPPORTED Pipe-to-Direct fallback ---
    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let mut auth = VaultAuthenticator::with_vault(vault);
    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: RouteKind::Ble {
                    peripheral_id: "ble-sec2-01".into(),
                    address: None,
                },
                route_caps: RouteCapabilities {
                    max_payload: 80,
                    supports_encryption: true,
                    ..RouteCapabilities::default()
                },
                display_name: Some("BLE SEC2 Tag".into()),
                hardware_key: Some(HardwareKey::Serial("ble-sec2-01".into())),
                target_hint: None,
                panel_hint: Some((64, 16)),
                payload: DiscoveryPayload::None,
            },
        )
        .expect("ingest BLE claimed peer");
    auth.bind_device(dev, "ble-sec2-01");
    assert_eq!(
        auth.configured_protection_overhead(dev),
        ProtectionOverhead::Sec2H2d
    );
    assert!(
        coord.update_device_max_payload(
            dev,
            sec2_adjusted_ble_payload(80, auth.configured_protection_overhead(dev)),
        ),
        "apply initial SEC2 BLE budget (64 B)"
    );
    seed_ble_drive_caps(&mut coord, dev, caps, drive_caps);

    let clock = DeterministicClock::new();
    let ble_claimed = ScriptedBleTransport::new(
        64,
        16,
        128,
        caps,
        BleMtuLimits::from_att_mtu(Some(83), None, None),
        BleFaultScript::None,
    )
    .with_sec2_security(uid, Some(k_dev));
    let mut sec_claimed = VaultAuthTransport::new(ble_claimed.clone(), auth.auth_handle(), 80);

    drive_ble_coord_job(
        &mut coord,
        dev,
        &mut sec_claimed,
        &clock,
        &mut auth,
        80,
        make_drive_upload(image.clone()),
    );
    assert_eq!(
        sec_claimed.negotiated_protection_overhead(),
        ProtectionOverhead::Sec2H2d
    );
    assert_eq!(ble_claimed.delivered_bytes(), image);
    assert_eq!(
        ble_claimed.max_observed_write_len(),
        80,
        "64 B unsealed fallback Direct frame + 16 B SEC2 expansion must hit exact 80 B GATT MTU"
    );

    // --- (B) Mid-session BLE MTU reduction on the active claimed SEC2 session:
    //         att_mtu 83 -> 55 (max_write_value 80 -> 52 B, unsealed 64 -> 36 B) ---
    ble_claimed.reset_observed_writes();
    ble_claimed.set_mtu_limits(BleMtuLimits::from_att_mtu(Some(55), None, None));
    assert!(
        coord.update_device_max_payload(
            dev,
            sec2_adjusted_ble_payload(52, sec_claimed.negotiated_protection_overhead()),
        ),
        "shrink BLE route max_payload to 36 B after MTU reduction"
    );
    drive_ble_coord_job(
        &mut coord,
        dev,
        &mut sec_claimed,
        &clock,
        &mut auth,
        52,
        make_drive_upload(image.clone()),
    );
    assert_eq!(ble_claimed.delivered_bytes(), image);
    assert_eq!(
        ble_claimed.max_observed_write_len(),
        52,
        "36 B unsealed frame + 16 B SEC2 expansion must stay <= 52 B after dynamic BLE MTU drop"
    );

    // --- (C) Open (unclaimed) BLE peer with configured SEC2 override key at att_mtu=55 (52 B):
    //         starts conservative at 52 - 16 = 36 B, negotiates Plain (0x0054 -> UNCLAIMED),
    //         and restores full 52 B GATT write frames on AuthCompleted ---
    let mut coord_open = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let mut auth_open = VaultAuthenticator::unclaimed_only().with_override_key(
        AuthProtocol::Sec2Ecdh,
        KeyMaterial::from_bytes(k_dev),
        None,
    );
    let dev_open = coord_open
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: RouteKind::Ble {
                    peripheral_id: "ble-open-01".into(),
                    address: None,
                },
                route_caps: RouteCapabilities {
                    max_payload: 36,
                    supports_encryption: true,
                    ..RouteCapabilities::default()
                },
                display_name: Some("BLE Open Tag".into()),
                hardware_key: Some(HardwareKey::Serial("ble-open-01".into())),
                target_hint: None,
                panel_hint: Some((64, 16)),
                payload: DiscoveryPayload::None,
            },
        )
        .expect("ingest BLE open peer");
    assert_eq!(
        auth_open.configured_protection_overhead(dev_open),
        ProtectionOverhead::Sec2H2d
    );
    seed_ble_drive_caps(&mut coord_open, dev_open, caps, drive_caps);

    let clock_open = DeterministicClock::new();
    let ble_open = ScriptedBleTransport::new(
        64,
        16,
        128,
        caps,
        BleMtuLimits::from_att_mtu(Some(55), None, None),
        BleFaultScript::None,
    )
    .with_sec2_security(uid, None);
    let mut sec_open = VaultAuthTransport::new(ble_open.clone(), auth_open.auth_handle(), 52);

    drive_ble_coord_job(
        &mut coord_open,
        dev_open,
        &mut sec_open,
        &clock_open,
        &mut auth_open,
        52,
        make_drive_upload(image.clone()),
    );
    assert_eq!(
        sec_open.negotiated_protection_overhead(),
        ProtectionOverhead::Plain
    );
    assert_eq!(ble_open.delivered_bytes(), image);
    assert_eq!(
        ble_open.max_observed_write_len(),
        52,
        "open BLE peer must restore negotiated Plain 52 B GATT budget (> conservative 36 B)"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
