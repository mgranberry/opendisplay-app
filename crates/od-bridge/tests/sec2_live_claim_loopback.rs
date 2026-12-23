//! End-to-end loopback integration test for live FW 3.0 SEC2 claiming
//! (`0x0054` / `0x0055`) through `od_bridge::api::lan_claim_device_sec2`
//! against a real `od_device_net::serve_tcp_connection` + `SharedDevice`.
//!
//! Proves:
//! 1. `lan_claim_device_sec2` runs the real P-256 ECDH claim handshake over
//!    loopback TCP and persists the **actual** device-committed 16-byte master
//!    key into the SQLite vault.
//! 2. Exporting that key via `fleet_export_device_key_hex` matches the exact key
//!    committed into the device's `SecurityConfig` TLV and authenticates a
//!    subsequent `lan_probe_tag` (`0x0056` SEC2 ECDH + AES-CCM sealed
//!    `ReadIdent`/`ReadConfig`) against the same live device.
//! 3. Re-claiming an already-claimed device, claiming when not in claim mode,
//!    or claiming an unreachable port fails honestly without silently minting
//!    any local key.

#![cfg(not(target_arch = "wasm32"))]

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use embedded_io_async::{ErrorType, Read, Write};
use od_crypto_rust::SoftwareAes128;
use od_device::control::{
    BlockCipher128, BoardCrypto, ControlCommitError, DeviceControl, DeviceIdentConfig,
};
use od_device::ota::NoopOtaSink;
use od_device::security::DeviceSecurityConfig;
use od_device::{DisplayConfiguration, DisplaySink, RefreshMode, SharedDevice};
use od_device_net::cadence::{RadioCadence, RadioCadenceConfig};
use od_device_net::session::serve_tcp_connection;
use od_proto::config::FlexBuilder;
use od_proto::identity::FirmwareTarget;

fn test_vault_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn unique_store_path(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("od_bridge_sec2_live_{tag}_{nanos}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("mirror_state_v1.json")
        .to_string_lossy()
        .into_owned()
}

struct NoopSink;
impl DisplaySink for NoopSink {
    type Error = ();
    async fn begin_frame(
        &mut self,
        _: DisplayConfiguration,
        _: Option<od_proto::drive_modes::PartialRect>,
    ) -> Result<(), ()> {
        Ok(())
    }
    async fn write_chunk(&mut self, _: usize, _: &[u8]) -> Result<(), ()> {
        Ok(())
    }
    async fn refresh(&mut self, _: RefreshMode) -> Result<(), ()> {
        Ok(())
    }
    async fn abort(&mut self) {}
}

struct StdTcpStream(TcpStream);

impl ErrorType for StdTcpStream {
    type Error = embedded_io_async::ErrorKind;
}

impl Read for StdTcpStream {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        self.0
            .read(buf)
            .map_err(|_| embedded_io_async::ErrorKind::Other)
    }
}

impl Write for StdTcpStream {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        self.0
            .write(buf)
            .map_err(|_| embedded_io_async::ErrorKind::Other)
    }
    async fn flush(&mut self) -> Result<(), Self::Error> {
        self.0
            .flush()
            .map_err(|_| embedded_io_async::ErrorKind::Other)
    }
}

struct SharedDeviceState {
    config: Vec<u8>,
    committed_key: Option<[u8; 16]>,
    claim_mode: bool,
}

struct LiveTestControl {
    display: DisplayConfiguration,
    shared: Arc<Mutex<SharedDeviceState>>,
    local_config: Vec<u8>,
    uid: [u8; 8],
    rng_state: u64,
}

impl BoardCrypto for LiveTestControl {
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

    fn aes_engine(&self) -> &dyn BlockCipher128 {
        &SoftwareAes128
    }

    fn p256_engine(&self) -> &dyn od_device::control::P256Provider {
        &od_crypto_rust::sec2::ecdh::SoftwareP256
    }

    fn sec2_uid(&self) -> [u8; 8] {
        self.uid
    }

    fn sec2_claim_mode(&self) -> bool {
        self.shared.lock().unwrap().claim_mode
    }

    fn sec2_claim_window_s(&self) -> u16 {
        if self.shared.lock().unwrap().claim_mode {
            120
        } else {
            0
        }
    }

    fn consume_sec2_claim_mode(&mut self) {
        self.shared.lock().unwrap().claim_mode = false;
    }
}

impl DeviceControl for LiveTestControl {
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
            board: Some("x4"),
        }
    }

    fn current_config(&self) -> &[u8] {
        &self.local_config
    }

    async fn commit_config(&mut self, new_config: &[u8]) -> Result<(), ControlCommitError> {
        self.local_config = new_config.to_vec();
        let mut st = self.shared.lock().unwrap();
        st.config = new_config.to_vec();
        let sec = DeviceSecurityConfig::from_blob(new_config);
        if sec.is_locked() {
            st.committed_key = Some(sec.encryption_key);
            st.claim_mode = false;
        }
        Ok(())
    }

    fn reboot(&mut self) -> ! {
        unreachable!("reboot not expected in claim loopback test")
    }
}

fn build_unclaimed_config() -> Vec<u8> {
    let mut cfg_buf = [0u8; 256];
    let mut builder = FlexBuilder::new(&mut cfg_buf).unwrap();
    let pad = [0x3Cu8; 120];
    builder.push_raw(0xF0, &pad).unwrap();
    builder.finish().unwrap().to_vec()
}

fn spawn_live_sec2_server(
    max_conns: usize,
    initial_claim_mode: bool,
) -> (u16, Arc<Mutex<SharedDeviceState>>, thread::JoinHandle<()>) {
    let display = DisplayConfiguration {
        width: 24,
        height: 8,
        color_scheme: 0,
        supports_partial: false,
    };
    let shared = Arc::new(Mutex::new(SharedDeviceState {
        config: build_unclaimed_config(),
        committed_key: None,
        claim_mode: initial_claim_mode,
    }));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let shared_srv = Arc::clone(&shared);
    let handle = thread::spawn(move || {
        for _ in 0..max_conns {
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            let cfg_snapshot = shared_srv.lock().unwrap().config.clone();
            let mut device: SharedDevice<4096> = SharedDevice::new(display).unwrap();
            let uid = [0x16, 0x63, 0x93, 0xF6, 0x8F, 0xA5, 0x00, 0x01];
            let mut sink = NoopSink;
            let mut control = LiveTestControl {
                display,
                shared: Arc::clone(&shared_srv),
                local_config: cfg_snapshot,
                uid,
                rng_state: 0x0123_4567_89AB_CDEF,
            };
            let mut ota_sink = NoopOtaSink;
            let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
            let mut tcp = StdTcpStream(stream);
            let mut rx_buf = [0u8; 512];
            let mut chunk_buf = [0u8; 512];
            let mut scratch = [0u8; 1024];
            let mut t_ms = 1_000u64;
            let _ = futures::executor::block_on(serve_tcp_connection(
                &mut tcp,
                &mut device,
                &mut sink,
                &mut control,
                &mut ota_sink,
                &mut cadence,
                &mut rx_buf,
                &mut chunk_buf,
                &mut scratch,
                || {
                    t_ms += 1;
                    t_ms
                },
            ));
        }
    });
    (port, shared, handle)
}

#[test]
fn lan_live_sec2_claim_commits_real_key_and_authenticates_subsequent_probe() {
    let _guard = test_vault_lock();
    let store_path = unique_store_path("claim_and_auth");
    let _ = od_bridge::api::fleet_vault_init(store_path).unwrap();

    // Serve 3 sequential connections:
    // 1) live SEC2 claim (0x0054 + 0x0055)
    // 2) live authenticated lan_probe_tag (0x0054 + 0x0056 + sealed ReadIdent/ReadConfig)
    // 3) second claim attempt against the now-claimed device -> rejected as AlreadyClaimed
    let (port, shared, srv_handle) = spawn_live_sec2_server(3, true);
    let device_key = "lan:16:63:93:F6:8F:A5".to_owned();

    // 1. Live SEC2 claim over loopback TCP.
    let job1 = od_bridge::api::allocate_job_id();
    let claimed = od_bridge::api::lan_claim_device_sec2(
        job1,
        "127.0.0.1".to_owned(),
        port,
        device_key.clone(),
        Some("OD-X4 Loopback".to_owned()),
        Some("3.0.4".to_owned()),
        "lan".to_owned(),
        None,
        10_000,
    )
    .unwrap();
    assert_eq!(claimed.outcome, "claimed", "claim failed: {claimed:?}");
    assert_eq!(claimed.claim_state, "claimed");
    assert_eq!(claimed.key_slot, Some(0));
    assert_eq!(claimed.key_generation, Some(1));

    // Verify exported 32-char hex matches the exact key committed on the live device!
    let device_committed = shared
        .lock()
        .unwrap()
        .committed_key
        .expect("device must have committed a 16-byte SEC2 master key");
    let expected_hex: String = device_committed
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let exported_hex = od_bridge::api::fleet_export_device_key_hex(device_key.clone(), 0).unwrap();
    assert_eq!(exported_hex, expected_hex);

    // 2. Subsequent lan_probe_tag authenticates using the newly vaulted SEC2 key!
    let job2 = od_bridge::api::allocate_job_id();
    let probed =
        od_bridge::api::lan_probe_tag(job2, "127.0.0.1".to_owned(), port, device_key.clone())
            .expect("authenticated lan_probe_tag should succeed with vaulted SEC2 key");
    assert_eq!(probed.panel_width, 24);
    assert_eq!(probed.panel_height, 8);

    // 3. Re-claiming the already-claimed device is rejected honestly.
    let job3 = od_bridge::api::allocate_job_id();
    let re_claim = od_bridge::api::lan_claim_device_sec2(
        job3,
        "127.0.0.1".to_owned(),
        port,
        device_key.clone(),
        None,
        None,
        "lan".to_owned(),
        None,
        20_000,
    )
    .unwrap();
    assert_eq!(re_claim.outcome, "rejected");
    assert!(
        re_claim.message.contains("already claimed"),
        "expected already-claimed rejection, got: {}",
        re_claim.message
    );

    let _ = srv_handle.join();
}

#[test]
fn lan_live_sec2_claim_rejects_when_device_not_in_claim_mode_without_minting_key() {
    let _guard = test_vault_lock();
    let store_path = unique_store_path("not_in_claim_mode");
    let _ = od_bridge::api::fleet_vault_init(store_path).unwrap();

    let (port, shared, srv_handle) = spawn_live_sec2_server(1, false);
    let device_key = "lan:AA:BB:CC:DD:EE:43".to_owned();
    let job = od_bridge::api::allocate_job_id();
    let res = od_bridge::api::lan_claim_device_sec2(
        job,
        "127.0.0.1".to_owned(),
        port,
        device_key.clone(),
        Some("Not Claiming Tag".to_owned()),
        Some("3.0.4".to_owned()),
        "lan".to_owned(),
        None,
        25_000,
    )
    .unwrap();
    assert_eq!(res.outcome, "rejected");
    assert_eq!(res.claim_state, "unclaimed");
    assert!(
        res.message.contains("not in claim mode"),
        "got: {}",
        res.message
    );
    assert!(shared.lock().unwrap().committed_key.is_none());
    assert!(od_bridge::api::fleet_export_device_key_hex(device_key, 0).is_err());

    let _ = srv_handle.join();
}

#[test]
fn lan_live_sec2_claim_fails_honestly_when_unreachable_without_minting_key() {
    let _guard = test_vault_lock();
    let store_path = unique_store_path("unreachable");
    let _ = od_bridge::api::fleet_vault_init(store_path).unwrap();

    // Bind and immediately drop a loopback listener to obtain an unused closed port.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_port = listener.local_addr().unwrap().port();
    drop(listener);

    let device_key = "lan:AA:BB:CC:DD:EE:44".to_owned();
    let job = od_bridge::api::allocate_job_id();
    let res = od_bridge::api::lan_claim_device_sec2(
        job,
        "127.0.0.1".to_owned(),
        closed_port,
        device_key.clone(),
        Some("Offline Tag".to_owned()),
        Some("3.0.4".to_owned()),
        "lan".to_owned(),
        None,
        30_000,
    )
    .unwrap();
    assert_eq!(res.outcome, "error");
    assert_eq!(res.claim_state, "unclaimed");
    assert!(res.key_slot.is_none());
    // Vault must NEVER contain a key for the unreachable device.
    assert!(od_bridge::api::fleet_export_device_key_hex(device_key, 0).is_err());
}
