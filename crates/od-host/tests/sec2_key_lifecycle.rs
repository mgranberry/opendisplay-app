//! End-to-end integration tests for `CMD_SEC_KEY` (`0x0057`: `KEY_ROTATE`,
//! `KEY_ROTATE_CONFIRM`, `KEY_UNCLAIM`) across `od-crypto-rust`, `od-device::security`,
//! `od-device-net::session::serve_tcp_connection`, and `od-host::sec2_client` (`OD-199`).

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::thread;

use embedded_io_async::{ErrorKind, ErrorType, Read, Write};
use od_crypto_rust::handshake::{
    decode_sec2_key_empty_ack, encode_sec2_key_rotate_confirm_req, HandshakeError,
};
use od_device::control::{ControlCommitError, DeviceControl, DeviceIdentConfig};
use od_device::ota::NoopOtaSink;
use od_device::security::{build_claimed_security_config, ClaimWindow, DeviceSecurityConfig};
use od_device::{DisplayConfiguration, DisplaySink, PartialRect, RefreshMode, SharedDevice};
use od_device_net::cadence::{RadioCadence, RadioCadenceConfig};
use od_device_net::session::serve_tcp_connection;
use od_host::sec2_client::{
    sec2_authenticate_async, sec2_claim_async, sec2_rotate_key_async, sec2_rotate_key_begin_async,
    sec2_rotate_key_confirm_async, sec2_unclaim_async, Sec2FrameLink, Sec2KeyError,
};
use od_proto::config::{FlexBuilder, FlexEnvelope, PacketReader, TlvEncode};
use od_proto::generated::tlv_schema::{FindMyConfig, SecurityConfig, WifiConfig};
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;

struct StdTcpStream(TcpStream);

impl ErrorType for StdTcpStream {
    type Error = ErrorKind;
}

impl Read for StdTcpStream {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        self.0.read(buf).map_err(|_| ErrorKind::Other)
    }
}

impl Write for StdTcpStream {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        self.0.write(buf).map_err(|_| ErrorKind::Other)
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        self.0.flush().map_err(|_| ErrorKind::Other)
    }
}

/// Simple LAN `u16` LE length-prefixed frame link over `TcpStream`.
struct TcpFrameLink(TcpStream);

impl TcpFrameLink {
    fn connect(addr: &str) -> Self {
        let stream = TcpStream::connect(addr).expect("connect to loopback device");
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .expect("set read timeout");
        Self(stream)
    }
}

impl Sec2FrameLink for TcpFrameLink {
    async fn send_frame(&mut self, frame: &[u8]) -> Result<(), String> {
        let len = u16::try_from(frame.len()).map_err(|_| "frame too large".to_string())?;
        self.0
            .write_all(&len.to_le_bytes())
            .map_err(|e| format!("write len failed: {e}"))?;
        self.0
            .write_all(frame)
            .map_err(|e| format!("write payload failed: {e}"))?;
        self.0.flush().map_err(|e| format!("flush failed: {e}"))
    }

    async fn recv_frame(&mut self) -> Result<Vec<u8>, String> {
        let mut hdr = [0u8; 2];
        self.0
            .read_exact(&mut hdr)
            .map_err(|e| format!("read len failed: {e}"))?;
        let len = usize::from(u16::from_le_bytes(hdr));
        let mut buf = vec![0u8; len];
        self.0
            .read_exact(&mut buf)
            .map_err(|e| format!("read payload failed: {e}"))?;
        Ok(buf)
    }
}

struct NoopSink;

impl DisplaySink for NoopSink {
    type Error = ();

    async fn begin_frame(
        &mut self,
        _config: DisplayConfiguration,
        _region: Option<PartialRect>,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn write_chunk(&mut self, _offset: usize, _packed: &[u8]) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn refresh(&mut self, _mode: RefreshMode) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn abort(&mut self) {}
}

struct SharedDeviceState {
    config: Mutex<Vec<u8>>,
    fail_commits: AtomicBool,
    claim_window: Mutex<ClaimWindow>,
}

struct PersistentTestControl {
    display: DisplayConfiguration,
    local_config: Vec<u8>,
    shared: Arc<SharedDeviceState>,
    uid: [u8; 8],
    rng_state: u64,
}

impl od_device::control::BoardCrypto for PersistentTestControl {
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

    fn sec2_claim_window_s(&self) -> u16 {
        self.shared
            .claim_window
            .lock()
            .unwrap()
            .remaining_seconds(10)
    }

    fn sec2_claim_generation(&self) -> Option<od_device::security::ClaimGeneration> {
        self.shared
            .claim_window
            .lock()
            .unwrap()
            .active_generation(10)
    }

    fn try_reserve_sec2_claim(
        &mut self,
        expected_gen: od_device::security::ClaimGeneration,
    ) -> Option<od_device::security::ClaimToken> {
        self.shared
            .claim_window
            .lock()
            .unwrap()
            .try_reserve(10, expected_gen)
    }

    fn release_sec2_claim_reservation(&mut self, token: od_device::security::ClaimToken) {
        self.shared
            .claim_window
            .lock()
            .unwrap()
            .release_reservation(token);
    }

    fn consume_sec2_claim_reservation(&mut self, token: od_device::security::ClaimToken) {
        self.shared
            .claim_window
            .lock()
            .unwrap()
            .consume_reservation(token);
    }
}

impl DeviceControl for PersistentTestControl {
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
            board: Some("test-sec2-key"),
        }
    }

    fn current_config(&self) -> &[u8] {
        &self.local_config
    }

    async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ControlCommitError> {
        if self.shared.fail_commits.load(Ordering::SeqCst) {
            return Err(ControlCommitError::Failed);
        }
        self.local_config = blob.to_vec();
        *self.shared.config.lock().unwrap() = blob.to_vec();
        Ok(())
    }

    fn reboot(&mut self) -> ! {
        unreachable!("reboot not expected in sec2_key_lifecycle test")
    }
}

fn block_on_single<F: std::future::Future>(fut: F) -> F::Output {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut fut = pin!(fut);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(val) => return val,
            Poll::Pending => thread::sleep(std::time::Duration::from_millis(1)),
        }
    }
}

/// Spawns a multi-connection loopback device server sharing one persistent config store.
fn spawn_persistent_device(
    initial_config: Vec<u8>,
    uid: [u8; 8],
    max_connections: usize,
) -> (String, Arc<SharedDeviceState>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr").to_string();
    let shared = Arc::new(SharedDeviceState {
        config: Mutex::new(initial_config),
        fail_commits: AtomicBool::new(false),
        claim_window: Mutex::new(ClaimWindow::new()),
    });
    let shared_bg = Arc::clone(&shared);
    let handle = thread::spawn(move || {
        for conn_idx in 0..max_connections {
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            let display = DisplayConfiguration {
                width: 32,
                height: 16,
                color_scheme: 0,
                supports_partial: true,
            };
            let mut device: SharedDevice<4096> = SharedDevice::new(display).unwrap();
            let mut sink = NoopSink;
            let cfg = shared_bg.config.lock().unwrap().clone();
            let mut control = PersistentTestControl {
                display,
                local_config: cfg,
                shared: Arc::clone(&shared_bg),
                uid,
                rng_state: 0x1234_5678_9abc_def0u64.wrapping_add((conn_idx as u64) * 0x9E37_79B9),
            };
            let mut ota_sink = NoopOtaSink;
            let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
            let mut rx_buf = [0u8; 512];
            let mut chunk_buf = [0u8; 512];
            let mut scratch = [0u8; 1024];
            let mut tcp = StdTcpStream(stream);
            let mut t_ms = 1_000u64;
            let _ = block_on_single(serve_tcp_connection(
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
    (addr, shared, handle)
}

fn build_config_with_secrets(key: Option<&[u8; 16]>) -> Vec<u8> {
    let mut base_buf = [0u8; 512];
    let mut b = FlexBuilder::new(&mut base_buf).expect("builder");

    let mut wifi_raw = [0u8; <WifiConfig>::HEAD_LEN];
    let mut wifi = WifiConfig::decode(&wifi_raw).expect("wifi decode");
    wifi.set_password(&[0x55; 32]);
    b.push(&wifi).expect("push wifi");

    let mut fm_raw = [0u8; <FindMyConfig>::HEAD_LEN];
    let mut fm = FindMyConfig::decode(&fm_raw).expect("findmy decode");
    fm.set_eik(&[0x77; 32]);
    fm.set_net_a_adv_key(&[0x88; 28]);
    fm.set_advertisement_key(&[0x99; 20]);
    b.push(&fm).expect("push findmy");

    let mut sec_raw = [0u8; <SecurityConfig>::HEAD_LEN];
    let mut sec = SecurityConfig::decode(&sec_raw).expect("sec decode");
    sec.set_flags(wire::OD_SECURITY_FLAG_SHOW_KEY_ON_SCREEN as u8);
    sec.set_reset_pin(7);
    b.push(&sec).expect("push sec");

    let base_bytes = b.finish().expect("finish base").to_vec();
    wifi_raw.fill(0);
    fm_raw.fill(0);
    sec_raw.fill(0);

    match key {
        Some(k) => {
            let mut out = [0u8; 512];
            build_claimed_security_config(k, 120, &base_bytes, &mut out)
                .expect("build claimed")
                .to_vec()
        }
        None => base_bytes,
    }
}

#[test]
fn rotate_key_commits_atomically_tears_down_old_session_and_old_key_fails() {
    let uid = [0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80];
    let k_old = [0x11u8; 16];
    let initial_cfg = build_config_with_secrets(Some(&k_old));
    let (addr, shared, server) = spawn_persistent_device(initial_cfg, uid, 3);

    // 1. Authenticate with K_old and rotate to K_new.
    let mut link1 = TcpFrameLink::connect(&addr);
    let mut sess1 = block_on_single(sec2_authenticate_async(&k_old, 244, &mut link1))
        .expect("auth with k_old")
        .expect("claimed session");
    assert_eq!(sess1.uid(), Some(uid));
    assert!(sess1.sid().is_some());

    let mut staged_seen = None;
    let k_new = block_on_single(sec2_rotate_key_async(&mut sess1, &mut link1, |k| {
        staged_seen = Some(*k);
        Ok(())
    }))
    .expect("rotate key must succeed");
    assert_eq!(staged_seen, Some(k_new));
    assert_ne!(k_new, k_old, "device must generate a fresh key");

    // Old session must be torn down on device: another sealed command on sess1 must fail with AUTH_REQUIRED.
    let sealed_cfg_read = sess1
        .seal_h2d(&[0x00, wire::CMD_CONFIG_READ as u8])
        .expect("seal");
    block_on_single(link1.send_frame(&sealed_cfg_read)).expect("send");
    let after_reply = block_on_single(link1.recv_frame()).expect("recv");
    assert_eq!(
        after_reply,
        vec![
            0x00,
            wire::CMD_CONFIG_READ as u8,
            wire::RESP_AUTH_REQUIRED as u8,
        ],
        "old SEC2 session must be torn down immediately after ROTATE_CONFIRM"
    );
    drop(link1);

    // Persisted config must hold K_new.
    let persisted = shared.config.lock().unwrap().clone();
    let sec_cfg = DeviceSecurityConfig::from_blob(&persisted);
    assert!(sec_cfg.is_locked());
    assert_eq!(sec_cfg.encryption_key, k_new);

    // 2. Reconnect with K_old -> MUST FAIL.
    let mut link2 = TcpFrameLink::connect(&addr);
    let old_err = block_on_single(sec2_authenticate_async(&k_old, 244, &mut link2))
        .err()
        .expect("old key must fail after rotation");
    assert!(
        old_err.contains("mutual-auth failed") || old_err.contains("rejected"),
        "unexpected old-key error: {old_err}"
    );
    drop(link2);

    // 3. Reconnect with K_new -> MUST SUCCEED and seal/open application commands.
    let mut link3 = TcpFrameLink::connect(&addr);
    let mut sess3 = block_on_single(sec2_authenticate_async(&k_new, 244, &mut link3))
        .expect("auth with k_new")
        .expect("claimed session with k_new");
    let req = sess3
        .seal_h2d(&[0x00, wire::CMD_CONFIG_READ as u8])
        .expect("seal");
    block_on_single(link3.send_frame(&req)).expect("send");
    let resp_wire = block_on_single(link3.recv_frame()).expect("recv");
    let resp_plain = sess3.open_d2h(&resp_wire).expect("open d2h");
    assert_eq!(resp_plain[0], wire::RESP_ACK as u8);
    assert_eq!(resp_plain[1], wire::CMD_CONFIG_READ as u8);
    drop(link3);

    server.join().expect("server thread exit");
}

#[test]
fn interrupted_rotate_and_error_paths_preserve_old_key() {
    let uid = [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0x01, 0x02];
    let k_old = [0x22u8; 16];
    let initial_cfg = build_config_with_secrets(Some(&k_old));
    let (addr, shared, server) = spawn_persistent_device(initial_cfg, uid, 5);

    // 1. Interrupted rotate: receive K_new via KEY_ROTATE, then disconnect without confirming.
    let mut link1 = TcpFrameLink::connect(&addr);
    let mut sess1 = block_on_single(sec2_authenticate_async(&k_old, 244, &mut link1))
        .expect("auth")
        .expect("session");
    let abandoned_k_new =
        block_on_single(sec2_rotate_key_begin_async(&mut sess1, &mut link1)).expect("rotate begin");
    assert_ne!(abandoned_k_new, k_old);
    drop(link1);

    // Abandoned K_new must NOT work on reconnect.
    let mut link2 = TcpFrameLink::connect(&addr);
    assert!(
        block_on_single(sec2_authenticate_async(&abandoned_k_new, 244, &mut link2)).is_err(),
        "abandoned candidate key must not authenticate"
    );
    drop(link2);

    // 2. Host staging failure prevents ROTATE_CONFIRM; K_old stays active.
    let mut link3 = TcpFrameLink::connect(&addr);
    let mut sess3 = block_on_single(sec2_authenticate_async(&k_old, 244, &mut link3))
        .expect("auth with k_old still works")
        .expect("session");
    let stage_err = block_on_single(sec2_rotate_key_async(&mut sess3, &mut link3, |_| {
        Err("vault disk full".to_string())
    }))
    .unwrap_err();
    assert_eq!(
        stage_err,
        Sec2KeyError::StageFailed("vault disk full".to_string())
    );

    // 3. Wrong confirmation tag returns OD_SEC_ERR_AUTH_FAILED and drops pending key.
    let candidate =
        block_on_single(sec2_rotate_key_begin_async(&mut sess3, &mut link3)).expect("rotate begin");
    let mut bad_confirm = encode_sec2_key_rotate_confirm_req(
        &candidate,
        &sess3.uid().unwrap(),
        &sess3.sid().unwrap(),
    );
    bad_confirm[3] ^= 0xFF;
    let sealed_bad = sess3.seal_h2d(&bad_confirm).expect("seal");
    block_on_single(link3.send_frame(&sealed_bad)).expect("send");
    let bad_reply_plain = sess3
        .open_d2h(&block_on_single(link3.recv_frame()).expect("recv"))
        .expect("open");
    assert_eq!(
        decode_sec2_key_empty_ack(wire::OD_SEC2_KEY_ROTATE_CONFIRM as u8, &bad_reply_plain),
        Err(HandshakeError::Rejected(wire::OD_SEC_ERR_AUTH_FAILED as u8))
    );

    // Retrying confirm with the real tag must now fail with OD_SEC_ERR_BAD_STATE.
    let retry_err = block_on_single(sec2_rotate_key_confirm_async(
        &mut sess3, &candidate, &mut link3,
    ))
    .unwrap_err();
    assert_eq!(
        retry_err,
        Sec2KeyError::DeviceRejected {
            sub_op: wire::OD_SEC2_KEY_ROTATE_CONFIRM as u8,
            code: wire::OD_SEC_ERR_BAD_STATE as u8,
        }
    );
    drop(link3);

    // 4. Device storage failure during ROTATE_CONFIRM returns OD_SEC_ERR_STORAGE_ERROR and preserves K_old.
    shared.fail_commits.store(true, Ordering::SeqCst);
    let mut link4 = TcpFrameLink::connect(&addr);
    let mut sess4 = block_on_single(sec2_authenticate_async(&k_old, 244, &mut link4))
        .expect("auth with k_old")
        .expect("session");
    let storage_err =
        block_on_single(sec2_rotate_key_async(&mut sess4, &mut link4, |_| Ok(()))).unwrap_err();
    assert_eq!(
        storage_err,
        Sec2KeyError::DeviceRejected {
            sub_op: wire::OD_SEC2_KEY_ROTATE_CONFIRM as u8,
            code: wire::OD_SEC_ERR_STORAGE_ERROR as u8,
        }
    );
    drop(link4);
    shared.fail_commits.store(false, Ordering::SeqCst);

    // 5. K_old still authenticates cleanly!
    let mut link5 = TcpFrameLink::connect(&addr);
    assert!(
        block_on_single(sec2_authenticate_async(&k_old, 244, &mut link5))
            .expect("auth")
            .is_some()
    );
    drop(link5);

    server.join().expect("server thread exit");
}

#[test]
fn unclaim_scrubs_secrets_opens_device_and_allows_reclaim() {
    let uid = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
    let k_orig = [0x33u8; 16];
    let initial_cfg = build_config_with_secrets(Some(&k_orig));
    let (addr, shared, server) = spawn_persistent_device(initial_cfg, uid, 4);

    // 1. Authenticate, verify bad unclaim guard fails closed, then unclaim cleanly.
    let mut link1 = TcpFrameLink::connect(&addr);
    let mut sess1 = block_on_single(sec2_authenticate_async(&k_orig, 244, &mut link1))
        .expect("auth")
        .expect("session");

    let bad_guard = [
        0x00,
        wire::CMD_SEC_KEY as u8,
        wire::OD_SEC2_KEY_UNCLAIM as u8,
        0xA5,
        0x5B, // wrong second guard byte
    ];
    let sealed_bad = sess1.seal_h2d(&bad_guard).expect("seal");
    block_on_single(link1.send_frame(&sealed_bad)).expect("send");
    let bad_plain = sess1
        .open_d2h(&block_on_single(link1.recv_frame()).expect("recv"))
        .expect("open");
    assert_eq!(
        decode_sec2_key_empty_ack(wire::OD_SEC2_KEY_UNCLAIM as u8, &bad_plain),
        Err(HandshakeError::Rejected(wire::OD_SEC_ERR_MALFORMED as u8))
    );

    block_on_single(sec2_unclaim_async(&mut sess1, &mut link1)).expect("unclaim must succeed");
    drop(link1);

    // Verify persisted config is unclaimed and all secrets (0x26, 0x2D, 0x27) are scrubbed.
    let persisted = shared.config.lock().unwrap().clone();
    let sec_cfg = DeviceSecurityConfig::from_blob(&persisted);
    assert!(!sec_cfg.is_locked());
    assert_eq!(sec_cfg.encryption_key, [0u8; 16]);
    assert!(!sec_cfg.show_key_on_screen());
    assert_eq!(sec_cfg.reset_pin, 7, "non-secret fields must be preserved");

    let env = FlexEnvelope::parse(&persisted).expect("valid config");
    let mut reader = PacketReader::new(env.tlvs().packets());
    while let Some(pkt) = reader.next_packet().expect("packet") {
        if pkt.id == <WifiConfig as TlvEncode<u8>>::ID {
            let wifi = WifiConfig::decode(pkt.body).expect("wifi");
            assert_eq!(
                wifi.password(),
                &[0u8; 32],
                "wifi password must be scrubbed"
            );
        } else if pkt.id == <FindMyConfig as TlvEncode<u8>>::ID {
            let fm = FindMyConfig::decode(pkt.body).expect("findmy");
            assert_eq!(fm.eik(), &[0u8; 32], "findmy eik must be scrubbed");
            assert_eq!(
                fm.net_a_adv_key(),
                &[0u8; 28],
                "findmy net_a_adv_key must be scrubbed"
            );
            assert_eq!(
                fm.advertisement_key(),
                &[0u8; 20],
                "findmy advertisement_key must be scrubbed"
            );
        }
    }

    // 2. Reconnect: device reports UNCLAIMED (sec2_authenticate_async returns Ok(None)).
    let mut link2 = TcpFrameLink::connect(&addr);
    let auth_unclaimed = block_on_single(sec2_authenticate_async(&k_orig, 244, &mut link2))
        .expect("sec_status on unclaimed");
    assert!(
        auth_unclaimed.is_none(),
        "unclaimed device must report open state"
    );
    drop(link2);

    // 3. Open claim window and re-claim with a new key.
    shared.claim_window.lock().unwrap().open(10, 60);
    let mut link3 = TcpFrameLink::connect(&addr);
    let claim_out = block_on_single(sec2_claim_async(244, &mut link3)).expect("re-claim must work");
    let k_reclaimed = claim_out.k_new;
    assert_ne!(k_reclaimed, k_orig);
    drop(link3);

    // 4. Authenticate with the newly reclaimed key.
    let mut link4 = TcpFrameLink::connect(&addr);
    assert!(
        block_on_single(sec2_authenticate_async(&k_reclaimed, 244, &mut link4))
            .expect("auth with reclaimed key")
            .is_some()
    );
    drop(link4);

    server.join().expect("server thread exit");
}

#[test]
fn unauthenticated_and_unclaimed_sec_key_requests_fail_closed() {
    let uid = [0x99; 8];
    let k_dev = [0x44u8; 16];

    // A. Locked device without authentication: plaintext CMD_SEC_KEY must return AUTH_REQUIRED (0xFE).
    let locked_cfg = build_config_with_secrets(Some(&k_dev));
    let (addr_locked, shared_locked, server_locked) = spawn_persistent_device(locked_cfg, uid, 1);

    let mut link_locked = TcpFrameLink::connect(&addr_locked);
    for raw in [
        &[
            0x00,
            wire::CMD_SEC_KEY as u8,
            wire::OD_SEC2_KEY_ROTATE as u8,
        ][..],
        &[
            0x00,
            wire::CMD_SEC_KEY as u8,
            wire::OD_SEC2_KEY_UNCLAIM as u8,
            0xA5,
            0x5A,
        ][..],
    ] {
        block_on_single(link_locked.send_frame(raw)).expect("send");
        let reply = block_on_single(link_locked.recv_frame()).expect("recv");
        assert_eq!(
            reply,
            vec![
                0x00,
                wire::CMD_SEC_KEY as u8,
                wire::RESP_AUTH_REQUIRED as u8
            ]
        );
    }
    drop(link_locked);
    server_locked.join().expect("locked server exit");
    let still_locked = DeviceSecurityConfig::from_blob(&shared_locked.config.lock().unwrap());
    assert!(still_locked.is_locked());
    assert_eq!(still_locked.encryption_key, k_dev);

    // B. Unclaimed device (open): plaintext CMD_SEC_KEY must return [0xFF, 0x57, sub, NOT_CLAIMED].
    let open_cfg = build_config_with_secrets(None);
    let (addr_open, _shared_open, server_open) = spawn_persistent_device(open_cfg, uid, 1);

    let mut link_open = TcpFrameLink::connect(&addr_open);
    for (sub, raw) in [
        (
            wire::OD_SEC2_KEY_ROTATE as u8,
            &[
                0x00,
                wire::CMD_SEC_KEY as u8,
                wire::OD_SEC2_KEY_ROTATE as u8,
            ][..],
        ),
        (
            wire::OD_SEC2_KEY_UNCLAIM as u8,
            &[
                0x00,
                wire::CMD_SEC_KEY as u8,
                wire::OD_SEC2_KEY_UNCLAIM as u8,
                0xA5,
                0x5A,
            ][..],
        ),
    ] {
        block_on_single(link_open.send_frame(raw)).expect("send");
        let reply = block_on_single(link_open.recv_frame()).expect("recv");
        assert_eq!(
            reply,
            vec![
                wire::RESP_NACK as u8,
                wire::CMD_SEC_KEY as u8,
                sub,
                wire::OD_SEC_ERR_NOT_CLAIMED as u8,
            ]
        );
    }
    drop(link_open);
    server_open.join().expect("open server exit");
}
