//! Live P-256 ECDH SEC2 (`0x0055` claiming / `0x0056` mutual auth) end-to-end
//! integration test using real `EphemeralKeyPair` agreement and durable config
//! persistence (`OD-29` / `A1`).
#![cfg(feature = "sec2-ecdh")]

use od_crypto_rust::handshake::{
    encode_sec2_fragments, Sec2AuthClient, Sec2ClaimClient, Sec2Reassembler, SEC2_MAX_BODY_LEN,
};
use od_crypto_rust::sec2::ecdh::EphemeralKeyPair;
use od_crypto_rust::RandomSource;
use od_device::control::{ControlCommitError, DeviceControl, DeviceIdentConfig};
use od_device::security::{LiveSec2Outcome, LiveSec2Session};
use od_device::DisplayConfiguration;
use od_proto::config::FlexEnvelope;
use od_proto::generated::tlv_schema::SecurityConfig;
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;

struct DeterministicRng(u8);
impl RandomSource for DeterministicRng {
    type Error = ();
    fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
        for b in dest.iter_mut() {
            self.0 = self.0.wrapping_mul(31).wrapping_add(17);
            *b = self.0.max(1);
        }
        Ok(())
    }
}

struct FakePersistentControl {
    display: DisplayConfiguration,
    stored: Vec<u8>,
    rng: DeterministicRng,
    fail_commit: bool,
    claim_mode: bool,
}

impl od_device::control::BoardCrypto for FakePersistentControl {
    fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
        self.rng.fill_random(dest).is_ok()
    }
    fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
        &od_crypto_rust::SoftwareAes128
    }
    fn p256_engine(&self) -> &dyn od_device::control::P256Provider {
        &od_crypto_rust::sec2::ecdh::SoftwareP256
    }
    fn sec2_claim_mode(&self) -> bool {
        self.claim_mode
    }
}

impl DeviceControl for FakePersistentControl {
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
            panel_ic_type: 0,
            board: Some("x4"),
        }
    }
    fn current_config(&self) -> &[u8] {
        &self.stored
    }
    async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ControlCommitError> {
        if self.fail_commit {
            return Err(ControlCommitError::Failed);
        }
        self.stored = blob.to_vec();
        Ok(())
    }
    fn reboot(&mut self) -> ! {
        panic!("unexpected reboot")
    }
}

fn send_live(
    sess: &mut LiveSec2Session,
    control: &mut FakePersistentControl,
    scratch: &mut [u8],
    cmd_lo: u8,
    sub_op: u8,
    body: &[u8],
    frag_max: usize,
) -> (LiveSec2Outcome, Vec<u8>) {
    let mut frags: Vec<Vec<u8>> = Vec::new();
    encode_sec2_fragments(cmd_lo, sub_op, body, frag_max, |f| -> Result<(), ()> {
        frags.push(f.to_vec());
        Ok(())
    })
    .unwrap();

    let mut last_outcome = LiveSec2Outcome::Unhandled;
    let mut reply_reasm = Sec2Reassembler::new();
    let mut reply_body = Vec::new();
    for f in &frags {
        let mut out_frags: Vec<Vec<u8>> = Vec::new();
        last_outcome =
            futures::executor::block_on(od_device::security::dispatch_sec2_transport_frame(
                sess,
                f,
                frag_max,
                false,
                control,
                scratch,
                async |rf| -> Result<(), ()> {
                    out_frags.push(rf.to_vec());
                    Ok(())
                },
            ))
            .unwrap();
        for rf in &out_frags {
            assert!(
                rf.len() <= frag_max,
                "outbound fragment {} exceeded live frag_max {}",
                rf.len(),
                frag_max
            );
            // Skip 3-byte NACKs when reassembling SEC2 reply fragments.
            if rf.first() == Some(&0x00) {
                if let Ok(Some(msg)) = reply_reasm.push(rf) {
                    reply_body = msg.body.to_vec();
                }
            }
        }
    }
    (last_outcome, reply_body)
}

#[test]
fn live_p256_sec2_claim_commits_reloads_and_mutual_auths_with_matching_keys() {
    let display = DisplayConfiguration {
        width: 800,
        height: 480,
        color_scheme: 0,
        supports_partial: false,
    };
    let uid = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
    let dflags = 0u8;
    let timeout_s = 120u16;
    // Exercise BLE default ATT MTU 23 => 20-byte fragment cap (6 fragments for 96B reply, A12).
    let frag_max = 20usize;

    let mut control = FakePersistentControl {
        display,
        stored: Vec::new(),
        rng: DeterministicRng(0x23),
        fail_commit: true,
        claim_mode: true,
    };
    let mut scratch = [0xA5u8; 512];
    let mut dev = LiveSec2Session::new_unclaimed(uid, dflags, timeout_s, frag_max);
    dev.set_claim_mode(true);

    // A13: when busy_for_commit is true (active upload/OTA/config write), claim is rejected
    // with OD_SEC_ERR_BAD_STATE and sentinel scratch bytes remain completely untouched.
    let busy_probe = [
        0x00,
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_BEGIN as u8,
        0x00,
    ];
    let busy_out = futures::executor::block_on(dev.handle_fragment(
        &busy_probe,
        frag_max,
        true,
        &mut control,
        &mut scratch,
        |_| -> Result<(), ()> { Ok(()) },
    ));
    assert!(
        matches!(busy_out, LiveSec2Outcome::Error(c) if c == wire::OD_SEC_ERR_BAD_STATE as u8),
        "busy claim must return BAD_STATE (A13), got {busy_out:?}"
    );
    assert!(
        scratch.iter().all(|&b| b == 0xA5),
        "busy claim must not overwrite active transfer scratch (A13)"
    );

    let mut cli_rng = DeterministicRng(0x91);
    let cli_kp = EphemeralKeyPair::generate(&mut cli_rng).unwrap();
    let cli_qc = cli_kp.public_xy();
    let mut cli_nc = [0u8; 16];
    cli_rng.fill_random(&mut cli_nc).unwrap();
    let mut cli = Sec2ClaimClient::new(uid, cli_qc, cli_nc);

    let mut buf = [0u8; SEC2_MAX_BODY_LEN];
    let begin_len = cli.encode_begin_body(frag_max as u8, &mut buf).unwrap();
    let (o1, begin_reply) = send_live(
        &mut dev,
        &mut control,
        &mut scratch,
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_BEGIN as u8,
        &buf[..begin_len],
        frag_max,
    );
    assert!(matches!(o1, LiveSec2Outcome::Replied), "got {o1:?}");
    let nonce_len = cli
        .handle_begin_reply(&begin_reply, |peer| cli_kp.agree(peer), &mut buf)
        .unwrap();

    let (o2, nonce_reply) = send_live(
        &mut dev,
        &mut control,
        &mut scratch,
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_NONCE as u8,
        &buf[..nonce_len],
        frag_max,
    );
    assert!(matches!(o2, LiveSec2Outcome::Replied), "got {o2:?}");
    let (confirm_len, _code) = cli
        .handle_nonce_reply::<()>(&nonce_reply, &mut buf)
        .unwrap();

    // Failed durable commit must discard confirmation fragments (client cannot see success) (A1).
    let (fail_out, fail_reply) = send_live(
        &mut dev,
        &mut control,
        &mut scratch,
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_CONFIRM as u8,
        &buf[..confirm_len],
        frag_max,
    );
    assert!(
        matches!(fail_out, LiveSec2Outcome::CommitFailed(_)),
        "expected CommitFailed, got {fail_out:?}"
    );
    assert!(
        fail_reply.is_empty(),
        "failed durable commit must emit zero confirmation fragments (A1)"
    );
    assert!(control.stored.is_empty());
    assert!(dev.session_keys().is_none());

    // Retry with working store succeeds and commits cleanly.
    control.fail_commit = false;
    let mut dev = LiveSec2Session::new_unclaimed(uid, dflags, timeout_s, frag_max);
    dev.set_claim_mode(true);
    let cli_kp = EphemeralKeyPair::generate(&mut cli_rng).unwrap();
    let cli_qc = cli_kp.public_xy();
    cli_rng.fill_random(&mut cli_nc).unwrap();
    let mut cli = Sec2ClaimClient::new(uid, cli_qc, cli_nc);

    let begin_len = cli.encode_begin_body(frag_max as u8, &mut buf).unwrap();
    let (o1, begin_reply) = send_live(
        &mut dev,
        &mut control,
        &mut scratch,
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_BEGIN as u8,
        &buf[..begin_len],
        frag_max,
    );
    assert!(matches!(o1, LiveSec2Outcome::Replied), "got {o1:?}");
    let nonce_len = cli
        .handle_begin_reply(&begin_reply, |peer| cli_kp.agree(peer), &mut buf)
        .unwrap();

    let (o2, nonce_reply) = send_live(
        &mut dev,
        &mut control,
        &mut scratch,
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_NONCE as u8,
        &buf[..nonce_len],
        frag_max,
    );
    assert!(matches!(o2, LiveSec2Outcome::Replied), "got {o2:?}");
    let (confirm_len, _code) = cli
        .handle_nonce_reply::<()>(&nonce_reply, &mut buf)
        .unwrap();

    let (o3, confirm_reply) = send_live(
        &mut dev,
        &mut control,
        &mut scratch,
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_CONFIRM as u8,
        &buf[..confirm_len],
        frag_max,
    );
    let LiveSec2Outcome::Claimed {
        k_h2d: dev_claim_h2d,
        k_d2h: dev_claim_d2h,
        ..
    } = o3
    else {
        panic!("expected Claimed, got {o3:?}");
    };
    let cli_claim = cli.handle_confirm_reply::<()>(&confirm_reply).unwrap();
    assert_eq!(dev_claim_h2d, cli_claim.session_keys.k_h2d);
    assert_eq!(dev_claim_d2h, cli_claim.session_keys.k_d2h);

    // Verify durable config committed with reserved[0] = 2 and flags = 0 (no SHOW_KEY_ON_SCREEN).
    let env = FlexEnvelope::parse(&control.stored).unwrap();
    let sec = env
        .tlvs()
        .get::<SecurityConfig>()
        .unwrap()
        .expect("committed SecurityConfig present");
    assert_eq!(sec.encryption_enabled(), 1);
    assert_eq!(sec.encryption_key(), &cli_claim.k_new);
    assert_eq!(sec.flags(), 0);
    assert_eq!(sec.reserved()[0], wire::OD_SEC27_AT_REST_SEC2 as u8);

    // Disconnect wipes session keys.
    dev.on_disconnect();
    assert!(dev.session_keys().is_none());

    // Reload fresh LiveSec2Session from persisted store and run live P-256 0x0056 AUTH.
    let mut dev_after = LiveSec2Session::new_with_engine(
        &od_crypto_rust::SoftwareAes128,
        uid,
        dflags,
        sec.session_timeout_seconds(),
        Some(sec.encryption_key()),
        frag_max,
    );
    let auth_kp = EphemeralKeyPair::generate(&mut cli_rng).unwrap();
    let auth_qc = auth_kp.public_xy();
    let mut auth_nc = [0u8; 16];
    cli_rng.fill_random(&mut auth_nc).unwrap();
    let mut auth_cli = Sec2AuthClient::new(uid, sec.encryption_key(), auth_qc, auth_nc);

    let hello_len = auth_cli
        .encode_hello_body(frag_max as u8, &mut buf)
        .unwrap();
    let (a1, hello_reply) = send_live(
        &mut dev_after,
        &mut control,
        &mut scratch,
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_HELLO as u8,
        &buf[..hello_len],
        frag_max,
    );
    assert!(matches!(a1, LiveSec2Outcome::Replied), "got {a1:?}");
    let finish_len = auth_cli
        .handle_hello_reply(&hello_reply, |peer| auth_kp.agree(peer), &mut buf)
        .unwrap();

    let (a2, finish_reply) = send_live(
        &mut dev_after,
        &mut control,
        &mut scratch,
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_FINISH as u8,
        &buf[..finish_len],
        frag_max,
    );
    let LiveSec2Outcome::Authenticated {
        k_h2d: dev_auth_h2d,
        k_d2h: dev_auth_d2h,
        ..
    } = a2
    else {
        panic!("expected Authenticated, got {a2:?}");
    };
    let cli_auth = auth_cli.handle_finish_reply::<()>(&finish_reply).unwrap();
    assert_eq!(dev_auth_h2d, cli_auth.session_keys.k_h2d);
    assert_eq!(dev_auth_d2h, cli_auth.session_keys.k_d2h);
    assert_eq!(
        dev_after.session_keys(),
        Some((cli_auth.session_keys.k_h2d, cli_auth.session_keys.k_d2h))
    );

    // Post-handshake SEC2 sealed application record (SECTION 10):
    // Seal H->D CMD_DIRECT_WRITE_START, open on device, seal D->H ACK, open with od_proto::crypto::open_sec2_record.
    let aes = od_crypto_rust::SoftwareAes128;
    let h2d_ctr = 1u32;
    let mut h2d_frame = Vec::new();
    h2d_frame.extend_from_slice(&(wire::CMD_DIRECT_WRITE_START as u16).to_be_bytes());
    h2d_frame.extend_from_slice(&h2d_ctr.to_le_bytes());
    let mut empty_ct = [];
    let mut h2d_tag = [0u8; od_proto::crypto::CRYPTO_TAG_LEN];
    od_crypto_rust::ccm_seal_in_place(
        &aes,
        &cli_auth.session_keys.k_h2d,
        &od_proto::crypto::sec2_nonce(false, h2d_ctr),
        &[
            wire::OD_SEC2_VERSION as u8,
            0x00,
            wire::CMD_DIRECT_WRITE_START as u8,
        ],
        &mut empty_ct,
        &mut h2d_tag,
    )
    .unwrap();
    h2d_frame.extend_from_slice(&h2d_tag);

    let mut plain_cmd = [0u8; 64];
    assert_eq!(
        dev_after.open_record(&aes, &h2d_frame, &mut plain_cmd),
        od_device::security::Sec2UnwrapOutcome::Decrypted { plain_len: 2 }
    );
    assert_eq!(&plain_cmd[..2], &[0x00, wire::CMD_DIRECT_WRITE_START as u8]);

    // Replaying counter 1 returns OD_SEC_NACK_REPLAY.
    assert_eq!(
        dev_after.open_record(&aes, &h2d_frame, &mut plain_cmd),
        od_device::security::Sec2UnwrapOutcome::Rejected {
            code: wire::OD_SEC_NACK_REPLAY as u8,
            teardown: false,
        }
    );

    // Device seals D->H ACK and client verifies via od_proto::crypto::open_sec2_record.
    let mut d2h_wire = [0u8; 64];
    let d2h_len = dev_after
        .seal_reply(
            &aes,
            &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8],
            &mut d2h_wire,
        )
        .expect("SEC2 D->H seal succeeds");
    let mut cli_backend: od_crypto_rust::RustCryptoBackend<DeterministicRng, 4> =
        od_crypto_rust::RustCryptoBackend::new(DeterministicRng(7));
    cli_backend
        .set_key::<()>(
            od_crypto_rust::handshake::D2H_KEY_SLOT,
            cli_auth.session_keys.k_d2h,
        )
        .unwrap();
    let mut cli_plain = [0u8; 32];
    let mut cli_last_ctr = 0u32;
    let opened = od_proto::crypto::open_sec2_record(
        &mut cli_backend,
        od_crypto_rust::handshake::D2H_KEY_SLOT,
        &d2h_wire[..d2h_len],
        &mut cli_plain,
        &mut cli_last_ctr,
    )
    .expect("client opens SEC2 D->H sealed ACK");
    assert_eq!(
        &cli_plain[..opened],
        &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
    );
    assert_eq!(cli_last_ctr, 1);

    // Three bad tags tear down the SEC2 session and wipe keys.
    for attempt in 1..=3u32 {
        let mut bad = h2d_frame.clone();
        bad[2..6].copy_from_slice(&(10 + attempt).to_le_bytes());
        *bad.last_mut().unwrap() ^= 0xFF;
        assert_eq!(
            dev_after.open_record(&aes, &bad, &mut plain_cmd),
            od_device::security::Sec2UnwrapOutcome::Rejected {
                code: wire::OD_SEC_NACK_INTEGRITY as u8,
                teardown: attempt == 3,
            }
        );
    }
    assert!(dev_after.session_keys().is_none());
}

#[test]
fn serve_tcp_connection_completes_sec2_auth_and_sealed_application_command_via_board_aes() {
    use embedded_io_async::{ErrorType, Read, Write};
    use od_device::ota::NoopOtaSink;
    use od_device::{DisplaySink, RefreshMode, SharedDevice};
    use od_device_net::cadence::{RadioCadence, RadioCadenceConfig};
    use od_device_net::framing::encode_framed;
    use od_device_net::session::serve_tcp_connection;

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

    struct MemStream {
        rx: Vec<u8>,
        rx_pos: usize,
        tx: Vec<u8>,
    }
    impl ErrorType for MemStream {
        type Error = embedded_io_async::ErrorKind;
    }
    impl Read for MemStream {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
            let rem = &self.rx[self.rx_pos..];
            if rem.is_empty() {
                return Ok(0);
            }
            let n = rem.len().min(buf.len());
            buf[..n].copy_from_slice(&rem[..n]);
            self.rx_pos += n;
            Ok(n)
        }
    }
    impl Write for MemStream {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
            self.tx.extend_from_slice(buf);
            Ok(buf.len())
        }
        async fn flush(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    struct CountingAes(std::rc::Rc<core::cell::Cell<usize>>);
    impl od_device::control::BlockCipher128 for CountingAes {
        fn encrypt_block(&self, key: &[u8; 16], block: &mut [u8; 16]) {
            self.0.set(self.0.get() + 1);
            od_crypto_rust::SoftwareAes128.encrypt_block(key, block);
        }
    }

    struct TcpSec2Control {
        display: DisplayConfiguration,
        stored: Vec<u8>,
        uid: [u8; 8],
        rng: DeterministicRng,
        aes: CountingAes,
    }
    impl od_device::control::BoardCrypto for TcpSec2Control {
        fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
            self.rng.fill_random(dest).is_ok()
        }
        fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
            &self.aes
        }
        fn p256_engine(&self) -> &dyn od_device::control::P256Provider {
            &od_crypto_rust::sec2::ecdh::SoftwareP256
        }
        fn sec2_uid(&self) -> [u8; 8] {
            self.uid
        }
    }
    impl DeviceControl for TcpSec2Control {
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
                panel_ic_type: 0,
                board: Some("x4"),
            }
        }
        fn current_config(&self) -> &[u8] {
            &self.stored
        }
        async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ControlCommitError> {
            self.stored = blob.to_vec();
            Ok(())
        }
        fn reboot(&mut self) -> ! {
            panic!("unexpected reboot")
        }
    }

    fn push_framed(dst: &mut Vec<u8>, payload: &[u8]) {
        let mut tmp = [0u8; 256];
        let n = encode_framed(payload, &mut tmp).unwrap();
        dst.extend_from_slice(&tmp[..n]);
    }
    fn pop_frames(bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos + 2 <= bytes.len() {
            let n = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]) as usize;
            pos += 2;
            out.push(bytes[pos..pos + n].to_vec());
            pos += n;
        }
        out
    }

    let display = DisplayConfiguration {
        width: 16,
        height: 16,
        color_scheme: 0,
        supports_partial: false,
    };
    let uid = [0xAA, 0xBB, 0xCC, 0xDD, 0x11, 0x22, 0x33, 0x44];
    let k_dev = [0x5Cu8; 16];
    let mut cfg_buf = [0u8; 256];
    let cfg = od_device::security::build_claimed_security_config(&k_dev, 120, &[], &mut cfg_buf)
        .unwrap()
        .to_vec();

    let aes_calls = std::rc::Rc::new(core::cell::Cell::new(0));
    let mut control = TcpSec2Control {
        display,
        stored: cfg,
        uid,
        rng: DeterministicRng(0x41),
        aes: CountingAes(std::rc::Rc::clone(&aes_calls)),
    };
    let mut device = SharedDevice::<64>::new(display).unwrap();
    let mut sink = NoopSink;
    let mut ota_sink = NoopOtaSink;
    let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut rx_buf = [0u8; 512];
    let mut chunk_buf = [0u8; 64];
    let mut scratch = [0u8; 512];

    let mut cli_rng = DeterministicRng(0x73);
    let auth_kp = EphemeralKeyPair::generate(&mut cli_rng).unwrap();
    let mut auth_nc = [0u8; 16];
    cli_rng.fill_random(&mut auth_nc).unwrap();
    let mut auth_cli = Sec2AuthClient::new(uid, &k_dev, auth_kp.public_xy(), auth_nc);

    // Step 1: Send 0x0056 AUTH_HELLO through real serve_tcp_connection.
    let mut body = [0u8; SEC2_MAX_BODY_LEN];
    let hello_len = auth_cli.encode_hello_body(100, &mut body).unwrap();
    let mut stream1 = MemStream {
        rx: Vec::new(),
        rx_pos: 0,
        tx: Vec::new(),
    };
    encode_sec2_fragments(
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_HELLO as u8,
        &body[..hello_len],
        100,
        |f| -> Result<(), ()> {
            push_framed(&mut stream1.rx, f);
            Ok(())
        },
    )
    .unwrap();
    // Run HELLO -> FINISH -> sealed CMD_DIRECT_WRITE_START on a single persistent TCP stream
    // by driving serve_tcp_connection with a fresh interactive step: verify HELLO reply first.
    let mut dev_probe = SharedDevice::<64>::new(display).unwrap();
    let mut probe_ctrl = TcpSec2Control {
        display,
        stored: control.stored.clone(),
        uid,
        rng: DeterministicRng(0x41),
        aes: CountingAes(std::rc::Rc::new(core::cell::Cell::new(0))),
    };
    futures::executor::block_on(serve_tcp_connection(
        &mut stream1,
        &mut dev_probe,
        &mut sink,
        &mut probe_ctrl,
        &mut ota_sink,
        &mut cadence,
        &mut rx_buf,
        &mut chunk_buf,
        &mut scratch,
        || 1_000,
    ))
    .unwrap();
    let hello_frames = pop_frames(&stream1.tx);
    let mut reasm = Sec2Reassembler::new();
    let mut hello_reply = Vec::new();
    for f in &hello_frames {
        if let Ok(Some(m)) = reasm.push(f) {
            hello_reply = m.body.to_vec();
        }
    }
    let finish_len = auth_cli
        .handle_hello_reply(&hello_reply, |peer| auth_kp.agree(peer), &mut body)
        .unwrap();

    // Now drive the FULL single-connection TCP sequence (HELLO + FINISH + sealed CMD_DIRECT_WRITE_START)
    // using the exact same deterministic RNG seed on `control`.
    let mut full_stream = MemStream {
        rx: stream1.rx.clone(),
        rx_pos: 0,
        tx: Vec::new(),
    };
    encode_sec2_fragments(
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_FINISH as u8,
        &body[..finish_len],
        100,
        |f| -> Result<(), ()> {
            push_framed(&mut full_stream.rx, f);
            Ok(())
        },
    )
    .unwrap();

    // Run HELLO + FINISH on probe to obtain finish_reply and session keys, then append sealed command!
    let mut stream2 = MemStream {
        rx: full_stream.rx.clone(),
        rx_pos: 0,
        tx: Vec::new(),
    };
    let mut probe_ctrl2 = TcpSec2Control {
        display,
        stored: control.stored.clone(),
        uid,
        rng: DeterministicRng(0x41),
        aes: CountingAes(std::rc::Rc::new(core::cell::Cell::new(0))),
    };
    futures::executor::block_on(serve_tcp_connection(
        &mut stream2,
        &mut dev_probe,
        &mut sink,
        &mut probe_ctrl2,
        &mut ota_sink,
        &mut cadence,
        &mut rx_buf,
        &mut chunk_buf,
        &mut scratch,
        || 1_000,
    ))
    .unwrap();
    let tx2 = pop_frames(&stream2.tx);
    let mut finish_reasm = Sec2Reassembler::new();
    let mut finish_reply = Vec::new();
    for f in tx2.iter().skip(hello_frames.len()) {
        if let Ok(Some(m)) = finish_reasm.push(f) {
            finish_reply = m.body.to_vec();
        }
    }
    let cli_auth = auth_cli.handle_finish_reply::<()>(&finish_reply).unwrap();

    // Seal H->D CMD_DIRECT_WRITE_START (counter = 1) and append to `full_stream`.
    let mut sealed_cmd = Vec::new();
    sealed_cmd.extend_from_slice(&(wire::CMD_DIRECT_WRITE_START as u16).to_be_bytes());
    sealed_cmd.extend_from_slice(&1u32.to_le_bytes());
    let mut empty_ct = [];
    let mut tag = [0u8; od_proto::crypto::CRYPTO_TAG_LEN];
    od_crypto_rust::ccm_seal_in_place(
        &od_crypto_rust::SoftwareAes128,
        &cli_auth.session_keys.k_h2d,
        &od_proto::crypto::sec2_nonce(false, 1),
        &[
            wire::OD_SEC2_VERSION as u8,
            0x00,
            wire::CMD_DIRECT_WRITE_START as u8,
        ],
        &mut empty_ct,
        &mut tag,
    )
    .unwrap();
    sealed_cmd.extend_from_slice(&tag);
    push_framed(&mut full_stream.rx, &sealed_cmd);

    // Execute full end-to-end serve_tcp_connection!
    let aes_before = aes_calls.get();
    futures::executor::block_on(serve_tcp_connection(
        &mut full_stream,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cadence,
        &mut rx_buf,
        &mut chunk_buf,
        &mut scratch,
        || 1_000,
    ))
    .unwrap();
    assert!(
        aes_calls.get() > aes_before,
        "serve_tcp_connection must route SEC2 open AND seal through control.aes_engine()"
    );

    let all_replies = pop_frames(&full_stream.tx);
    let sealed_ack = all_replies.last().expect("sealed D->H ACK emitted");
    let mut cli_backend: od_crypto_rust::RustCryptoBackend<DeterministicRng, 4> =
        od_crypto_rust::RustCryptoBackend::new(DeterministicRng(9));
    cli_backend
        .set_key::<()>(
            od_crypto_rust::handshake::D2H_KEY_SLOT,
            cli_auth.session_keys.k_d2h,
        )
        .unwrap();
    let mut plain_ack = [0u8; 32];
    let mut last_ctr = 0u32;
    let opened = od_proto::crypto::open_sec2_record(
        &mut cli_backend,
        od_crypto_rust::handshake::D2H_KEY_SLOT,
        sealed_ack,
        &mut plain_ack,
        &mut last_ctr,
    )
    .expect("client opens sealed D->H ACK from serve_tcp_connection");
    assert_eq!(
        &plain_ack[..opened],
        &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
    );
    assert_eq!(last_ctr, 1);
}

struct DispatchTestSession {
    gen_id: Option<u32>,
    ota_rx: od_device::ota::OtaReceiver,
    sec: Option<od_device::security::ConnectionSecurity>,
    tracker: od_device_net::session::NetTransferTracker,
    pipe_limits: od_device::PipeLimits,
}

impl DispatchTestSession {
    fn new(pipe_limits: od_device::PipeLimits) -> Self {
        Self {
            gen_id: None,
            ota_rx: od_device::ota::OtaReceiver::default(),
            sec: None,
            tracker: od_device_net::session::NetTransferTracker::new(
                od_device::control::TransferTransport::Tcp,
            ),
            pipe_limits,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn send<
        const CAP: usize,
        D: od_device::DisplaySink,
        C: DeviceControl,
        O: od_device::ota::OtaSink,
    >(
        &mut self,
        frame: &[u8],
        t_ms: u64,
        device: &mut od_device::SharedDevice<CAP>,
        sink: &mut D,
        control: &mut C,
        ota_sink: &mut O,
        cfg_writer: &mut od_device::storage::ConfigWriteReassembler,
        cadence: &mut od_device_net::cadence::RadioCadence,
        chunk_buf: &mut [u8],
        scratch: &mut [u8],
    ) -> (od_device_net::session::FrameOutcome, Vec<Vec<u8>>)
    where
        D::Error: core::fmt::Debug,
    {
        let gen_id = match self.gen_id {
            Some(g) => g,
            None => {
                let _ = device.set_pipe_limits(self.pipe_limits);
                let g = device.connect().expect("connect");
                self.gen_id = Some(g);
                g
            }
        };
        let sec = self.sec.get_or_insert_with(|| {
            od_device::security::ConnectionSecurity::new_from_control(control, 100)
        });
        let mut replies = Vec::new();
        let outcome = futures::executor::block_on(od_device_net::session::dispatch_frame(
            gen_id,
            frame,
            t_ms,
            device,
            sink,
            control,
            ota_sink,
            cfg_writer,
            &mut self.ota_rx,
            sec,
            cadence,
            &mut self.tracker,
            chunk_buf,
            scratch,
            || t_ms,
            async |r| -> Result<(), od_device_net::framing::StreamFrameError<()>> {
                replies.push(r.to_vec());
                Ok(())
            },
        ))
        .expect("dispatch_frame");
        (outcome, replies)
    }

    fn disconnect<
        const CAP: usize,
        D: od_device::DisplaySink,
        C: DeviceControl,
        O: od_device::ota::OtaSink,
    >(
        &mut self,
        now_ms: u64,
        device: &mut od_device::SharedDevice<CAP>,
        sink: &mut D,
        control: &mut C,
        ota_sink: &mut O,
        cfg_writer: &mut od_device::storage::ConfigWriteReassembler,
    ) {
        futures::executor::block_on(async {
            self.ota_rx.abort_if_active(ota_sink).await;
            cfg_writer.reset();
            if let Some(mut s) = self.sec.take() {
                s.on_disconnect();
            }
            if let Some(g) = self.gen_id.take() {
                if device.disconnect(g) {
                    sink.abort().await;
                }
            }
            self.tracker.on_abort(now_ms, control);
        });
    }
}

#[test]
fn tcp_dispatch_completes_sec2_auth_multi_chunk_config_read_and_upload_via_board_aes() {
    use od_device::ota::NoopOtaSink;
    use od_device::storage::ConfigWriteReassembler;
    use od_device::{DisplaySink, PartialRect, RefreshMode, SharedDevice, PIPE_BLE_LIMITS};
    use od_device_net::cadence::{RadioCadence, RadioCadenceConfig};
    use od_device_net::session::FrameOutcome;
    use od_proto::config::FlexBuilder;

    struct NoopSink;
    impl DisplaySink for NoopSink {
        type Error = ();
        async fn begin_frame(
            &mut self,
            _: DisplayConfiguration,
            _: Option<PartialRect>,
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

    struct CountingAes(std::rc::Rc<core::cell::Cell<usize>>);
    impl od_device::control::BlockCipher128 for CountingAes {
        fn encrypt_block(&self, key: &[u8; 16], block: &mut [u8; 16]) {
            self.0.set(self.0.get() + 1);
            od_crypto_rust::SoftwareAes128.encrypt_block(key, block);
        }
    }

    struct UdpSec2Control {
        display: DisplayConfiguration,
        stored: Vec<u8>,
        uid: [u8; 8],
        rng: DeterministicRng,
        aes: CountingAes,
    }
    impl od_device::control::BoardCrypto for UdpSec2Control {
        fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
            self.rng.fill_random(dest).is_ok()
        }
        fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
            &self.aes
        }
        fn p256_engine(&self) -> &dyn od_device::control::P256Provider {
            &od_crypto_rust::sec2::ecdh::SoftwareP256
        }
        fn sec2_uid(&self) -> [u8; 8] {
            self.uid
        }
    }
    impl DeviceControl for UdpSec2Control {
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
                panel_ic_type: 0,
                board: Some("x4"),
            }
        }
        fn current_config(&self) -> &[u8] {
            &self.stored
        }
        async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ControlCommitError> {
            self.stored = blob.to_vec();
            Ok(())
        }
        fn reboot(&mut self) -> ! {
            panic!("unexpected reboot")
        }
    }

    let uid = [0x99u8; 8];
    let key = [0x42u8; 16];
    let display = DisplayConfiguration {
        width: 16,
        height: 16,
        color_scheme: 0,
        supports_partial: false,
    };
    // Build a >200 B config blob so CMD_CONFIG_READ spans >= 3 sealed SEC2 chunks.
    let mut base_blob = [0u8; 256];
    let mut b = FlexBuilder::new(&mut base_blob).unwrap();
    let pad = [0x5Au8; 160];
    b.push_raw(0xF0, &pad).unwrap();
    let base_bytes = b.finish().unwrap();
    let mut cfg_buf = [0u8; 320];
    let stored =
        od_device::security::build_claimed_security_config(&key, 60, base_bytes, &mut cfg_buf)
            .unwrap()
            .to_vec();

    let aes_calls = std::rc::Rc::new(core::cell::Cell::new(0usize));
    let mut control = UdpSec2Control {
        display,
        stored,
        uid,
        rng: DeterministicRng(0x55),
        aes: CountingAes(aes_calls.clone()),
    };
    let mut device: SharedDevice<4096> = SharedDevice::new(display).unwrap();
    let mut sink = NoopSink;
    let mut ota_sink = NoopOtaSink;
    let mut cfg_writer = ConfigWriteReassembler::new();
    let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut chunk_buf = [0u8; 512];
    let mut scratch = [0u8; 512];
    let mut udp = DispatchTestSession::new(PIPE_BLE_LIMITS);

    let send_udp = |udp: &mut DispatchTestSession,
                    frame: &[u8],
                    t_ms: u64,
                    device: &mut SharedDevice<4096>,
                    sink: &mut NoopSink,
                    control: &mut UdpSec2Control,
                    ota_sink: &mut NoopOtaSink,
                    cfg_writer: &mut ConfigWriteReassembler,
                    cadence: &mut RadioCadence,
                    chunk_buf: &mut [u8],
                    scratch: &mut [u8]|
     -> (FrameOutcome, Vec<Vec<u8>>) {
        udp.send(
            frame, t_ms, device, sink, control, ota_sink, cfg_writer, cadence, chunk_buf, scratch,
        )
    };

    // 1. Unauthenticated CMD_DIRECT_WRITE_START is rejected with 0xFE AuthRequired,
    //    while CMD_READ_IDENT advertises SEC_V2 | CLAIMED and CMD_SEC_STATUS returns
    //    exact 19-byte CLAIMED status (and NACKs malformed length).
    let (_step, ident_replies) = send_udp(
        &mut udp,
        &[0x00, wire::CMD_READ_IDENT as u8],
        90,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut scratch,
    );
    let parsed_ident = od_proto::identity::DeviceIdentity::decode(&ident_replies[0])
        .expect("valid READ_IDENT reply");
    let ident_tail = parsed_ident.tail.expect("identity tail present");
    assert_ne!(ident_tail.flags & (wire::OD_IDENT_FLAG_SEC_V2 as u8), 0);
    assert_ne!(ident_tail.flags & (wire::OD_IDENT_FLAG_CLAIMED as u8), 0);
    assert_eq!(ident_tail.flags & (wire::OD_IDENT_FLAG_CLAIM_MODE as u8), 0);

    let (_step, status_replies) = send_udp(
        &mut udp,
        &[0x00, wire::CMD_SEC_STATUS as u8],
        95,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut scratch,
    );
    assert_eq!(status_replies.len(), 1);
    let st0 = &status_replies[0];
    assert_eq!(st0.len(), wire::OD_SEC2_STATUS_LEN as usize);
    assert_eq!(st0[0], wire::RESP_ACK as u8);
    assert_eq!(st0[1], wire::CMD_SEC_STATUS as u8);
    assert_eq!(st0[2], wire::OD_SEC2_VERSION as u8);
    assert_eq!(st0[3], wire::OD_SEC2_STATE_CLAIMED as u8);
    assert_eq!(st0[4], wire::OD_SEC2_SFLAG_CONFIG_LOCKED as u8);
    assert_eq!(&st0[5..7], &0u16.to_le_bytes());
    assert_eq!(&st0[7..15], &uid);
    assert_eq!(&st0[15..17], &60u16.to_le_bytes());
    assert_eq!(
        st0[17],
        od_device::control::BoardCrypto::sec2_dflags(control.board_crypto())
    );
    assert_eq!(st0[18], 0);

    let (_step, bad_status) = send_udp(
        &mut udp,
        &[0x00, wire::CMD_SEC_STATUS as u8, 0x01],
        98,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut scratch,
    );
    assert_eq!(
        bad_status,
        vec![vec![
            wire::RESP_NACK as u8,
            wire::CMD_SEC_STATUS as u8,
            wire::OD_SEC_ERR_MALFORMED as u8,
        ]]
    );

    let (_step, replies) = send_udp(
        &mut udp,
        &[0x00, wire::CMD_DIRECT_WRITE_START as u8],
        100,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut scratch,
    );
    assert_eq!(
        replies,
        vec![vec![
            wire::RESP_ACK as u8,
            wire::CMD_DIRECT_WRITE_START as u8,
            wire::RESP_AUTH_REQUIRED as u8,
        ]]
    );
    assert!(!device.is_upload_active());

    // 2. Complete live P-256 0x0056 AUTH over UDP datagrams.
    let mut cli_rng = DeterministicRng(0x66);
    let auth_kp = EphemeralKeyPair::generate(&mut cli_rng).unwrap();
    let mut nc = [0u8; 16];
    cli_rng.fill_random(&mut nc).unwrap();
    let mut auth_cli = Sec2AuthClient::new(uid, &key, auth_kp.public_xy(), nc);
    let mut body_buf = [0u8; 96];
    let hello_len = auth_cli.encode_hello_body(100, &mut body_buf).unwrap();

    let mut hello_replies: Vec<Vec<u8>> = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_HELLO as u8,
        &body_buf[..hello_len],
        100,
        |frag| {
            let (st, r) = send_udp(
                &mut udp,
                frag,
                200,
                &mut device,
                &mut sink,
                &mut control,
                &mut ota_sink,
                &mut cfg_writer,
                &mut cadence,
                &mut chunk_buf,
                &mut scratch,
            );
            assert_eq!(st, FrameOutcome::Continue);
            hello_replies.extend(r);
            Ok::<(), ()>(())
        },
    )
    .unwrap();
    let mut reasm = Sec2Reassembler::new();
    let mut hello_body = Vec::new();
    for f in &hello_replies {
        if let Ok(Some(m)) = reasm.push(f) {
            hello_body = m.body.to_vec();
        }
    }
    let finish_len = auth_cli
        .handle_hello_reply(&hello_body, |peer| auth_kp.agree(peer), &mut body_buf)
        .unwrap();

    let mut finish_replies: Vec<Vec<u8>> = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_FINISH as u8,
        &body_buf[..finish_len],
        100,
        |frag| {
            let (st, r) = send_udp(
                &mut udp,
                frag,
                300,
                &mut device,
                &mut sink,
                &mut control,
                &mut ota_sink,
                &mut cfg_writer,
                &mut cadence,
                &mut chunk_buf,
                &mut scratch,
            );
            assert_eq!(st, FrameOutcome::Continue);
            finish_replies.extend(r);
            Ok::<(), ()>(())
        },
    )
    .unwrap();
    let mut finish_reasm = Sec2Reassembler::new();
    let mut finish_body = Vec::new();
    for f in &finish_replies {
        if let Ok(Some(m)) = finish_reasm.push(f) {
            finish_body = m.body.to_vec();
        }
    }
    let cli_auth = auth_cli.handle_finish_reply::<()>(&finish_body).unwrap();

    // Post-auth CMD_SEC_STATUS sets OD_SEC2_SFLAG_SESSION_ACTIVE.
    let (_step, st_active_replies) = send_udp(
        &mut udp,
        &[0x00, wire::CMD_SEC_STATUS as u8],
        350,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut scratch,
    );
    assert_eq!(st_active_replies.len(), 1);
    assert_eq!(
        st_active_replies[0].len(),
        wire::OD_SEC2_STATUS_LEN as usize
    );
    assert_eq!(
        st_active_replies[0][4],
        (wire::OD_SEC2_SFLAG_CONFIG_LOCKED | wire::OD_SEC2_SFLAG_SESSION_ACTIVE) as u8
    );

    let seal_h2d = |cmd_lo: u8, ctr: u32| -> Vec<u8> {
        let mut frame = Vec::new();
        frame.extend_from_slice(&[0x00, cmd_lo]);
        frame.extend_from_slice(&ctr.to_le_bytes());
        let mut empty = [];
        let mut tag = [0u8; od_proto::crypto::CRYPTO_TAG_LEN];
        od_crypto_rust::ccm_seal_in_place(
            &od_crypto_rust::SoftwareAes128,
            &cli_auth.session_keys.k_h2d,
            &od_proto::crypto::sec2_nonce(false, ctr),
            &[wire::OD_SEC2_VERSION as u8, 0x00, cmd_lo],
            &mut empty,
            &mut tag,
        )
        .unwrap();
        frame.extend_from_slice(&tag);
        frame
    };

    let mut cli_backend: od_crypto_rust::RustCryptoBackend<DeterministicRng, 4> =
        od_crypto_rust::RustCryptoBackend::new(DeterministicRng(11));
    cli_backend
        .set_key::<()>(
            od_crypto_rust::handshake::D2H_KEY_SLOT,
            cli_auth.session_keys.k_d2h,
        )
        .unwrap();
    let mut cli_last_ctr = 0u32;

    // 3. Sealed CMD_CONFIG_READ streams all >= 3 chunks through control.aes_engine().
    let aes_before = aes_calls.get();
    let (st, cfg_replies) = send_udp(
        &mut udp,
        &seal_h2d(wire::CMD_CONFIG_READ as u8, 1),
        400,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut scratch,
    );
    assert_eq!(st, FrameOutcome::Continue);
    assert!(
        cfg_replies.len() >= 3,
        "expected >= 3 sealed config chunks, got {}",
        cfg_replies.len()
    );
    assert!(aes_calls.get() > aes_before);
    for (idx, sealed_chunk) in cfg_replies.iter().enumerate() {
        let mut plain = [0u8; 256];
        let n = od_proto::crypto::open_sec2_record(
            &mut cli_backend,
            od_crypto_rust::handshake::D2H_KEY_SLOT,
            sealed_chunk,
            &mut plain,
            &mut cli_last_ctr,
        )
        .expect("client opens sealed config chunk");
        assert_eq!(plain[0], wire::RESP_ACK as u8);
        assert_eq!(plain[1], wire::CMD_CONFIG_READ as u8);
        assert_eq!(plain[2], idx as u8);
        assert!(n > 3);
    }

    // 4. Sealed CMD_DIRECT_WRITE_START activates upload and returns sealed ACK.
    let (st, start_replies) = send_udp(
        &mut udp,
        &seal_h2d(wire::CMD_DIRECT_WRITE_START as u8, 2),
        500,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut scratch,
    );
    assert_eq!(st, FrameOutcome::Continue);
    assert!(device.is_upload_active());
    assert_eq!(start_replies.len(), 1);
    let mut plain_ack = [0u8; 32];
    let n = od_proto::crypto::open_sec2_record(
        &mut cli_backend,
        od_crypto_rust::handshake::D2H_KEY_SLOT,
        &start_replies[0],
        &mut plain_ack,
        &mut cli_last_ctr,
    )
    .expect("client opens sealed start ACK");
    assert_eq!(
        &plain_ack[..n],
        &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
    );

    // 5. Replaying counter 2 yields sealed OD_SEC_NACK_REPLAY.
    let (st, replay_replies) = send_udp(
        &mut udp,
        &seal_h2d(wire::CMD_DIRECT_WRITE_START as u8, 2),
        600,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut scratch,
    );
    assert_eq!(st, FrameOutcome::Continue);
    let n = od_proto::crypto::open_sec2_record(
        &mut cli_backend,
        od_crypto_rust::handshake::D2H_KEY_SLOT,
        &replay_replies[0],
        &mut plain_ack,
        &mut cli_last_ctr,
    )
    .expect("client opens sealed replay NACK");
    assert_eq!(
        &plain_ack[..n],
        &[
            wire::RESP_NACK as u8,
            wire::CMD_DIRECT_WRITE_START as u8,
            wire::OD_SEC_NACK_REPLAY as u8,
        ]
    );

    // 6. Disconnect tears down SEC2 session keys and re-locks the device.
    udp.disconnect(
        20_000,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
    );
    assert!(!device.is_upload_active());
    let (_st, post_expire) = send_udp(
        &mut udp,
        &[0x00, wire::CMD_DIRECT_WRITE_START as u8],
        20_100,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut scratch,
    );
    assert_eq!(
        post_expire,
        vec![vec![
            wire::RESP_ACK as u8,
            wire::CMD_DIRECT_WRITE_START as u8,
            wire::RESP_AUTH_REQUIRED as u8,
        ]]
    );
}

#[test]
fn a14_a15_claim_window_lifecycle_and_non_zero_uid_agreement() {
    use od_device::ota::NoopOtaSink;
    use od_device::security::{ClaimWindow, DEFAULT_CLAIM_WINDOW_SECS};
    use od_device::storage::ConfigWriteReassembler;
    use od_device::{DisplaySink, PartialRect, RefreshMode, SharedDevice, PIPE_BLE_LIMITS};
    use od_device_net::cadence::{RadioCadence, RadioCadenceConfig};
    use od_device_net::session::FrameOutcome;
    use od_proto::config::FlexBuilder;
    use od_proto::identity::DeviceIdentity;

    struct ClaimWindowControl {
        display: DisplayConfiguration,
        stored: Vec<u8>,
        uid: [u8; 8],
        window: ClaimWindow,
        now_secs: std::cell::Cell<u32>,
        fail_commit: bool,
        rng: DeterministicRng,
    }

    impl od_device::control::BoardCrypto for ClaimWindowControl {
        fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
            self.rng.fill_random(dest).is_ok()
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
            self.window.remaining_seconds(self.now_secs.get())
        }
        fn sec2_claim_generation(&self) -> Option<od_device::security::ClaimGeneration> {
            self.window.active_generation(self.now_secs.get())
        }
        fn try_reserve_sec2_claim(
            &mut self,
            generation: od_device::security::ClaimGeneration,
        ) -> Option<od_device::security::ClaimToken> {
            self.window.try_reserve(self.now_secs.get(), generation)
        }
        fn release_sec2_claim_reservation(&mut self, token: od_device::security::ClaimToken) {
            self.window.release_reservation(token);
        }
        fn consume_sec2_claim_reservation(&mut self, token: od_device::security::ClaimToken) {
            self.window.consume_reservation(token);
        }
    }

    impl DeviceControl for ClaimWindowControl {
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
                target: FirmwareTarget::Nrf52840,
                panel_ic_type: 1,
                board: Some("a14-test"),
            }
        }
        fn current_config(&self) -> &[u8] {
            &self.stored
        }
        async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ControlCommitError> {
            if self.fail_commit {
                return Err(ControlCommitError::Failed);
            }
            self.stored = blob.to_vec();
            Ok(())
        }
        fn reboot(&mut self) -> ! {
            unreachable!()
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

    let display = DisplayConfiguration {
        width: 32,
        height: 16,
        color_scheme: 0,
        supports_partial: false,
    };
    let mut base_blob = [0u8; 128];
    let mut b = FlexBuilder::new(&mut base_blob).unwrap();
    b.push_raw(0xF0, &[0x11; 16]).unwrap();
    let base_bytes = b.finish().unwrap().to_vec();

    let uid = [0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE, 0xBA, 0xBE];
    let mut control = ClaimWindowControl {
        display,
        stored: base_bytes,
        uid,
        window: ClaimWindow::new(),
        now_secs: std::cell::Cell::new(100),
        fail_commit: false,
        rng: DeterministicRng(0x42),
    };
    let mut device: SharedDevice<4096> = SharedDevice::new(display).unwrap();
    let mut sink = NoopSink;
    let mut ota_sink = NoopOtaSink;
    let mut cfg_writer = ConfigWriteReassembler::new();
    let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut chunk_buf = [0u8; 512];
    let mut scratch = [0u8; 512];
    let mut udp = DispatchTestSession::new(PIPE_BLE_LIMITS);

    let send_udp = |udp: &mut DispatchTestSession,
                    frame: &[u8],
                    t_ms: u64,
                    device: &mut SharedDevice<4096>,
                    sink: &mut NoopSink,
                    control: &mut ClaimWindowControl,
                    ota_sink: &mut NoopOtaSink,
                    cfg_writer: &mut ConfigWriteReassembler,
                    cadence: &mut RadioCadence,
                    chunk_buf: &mut [u8],
                    scratch: &mut [u8]|
     -> (FrameOutcome, Vec<Vec<u8>>) {
        udp.send(
            frame, t_ms, device, sink, control, ota_sink, cfg_writer, cadence, chunk_buf, scratch,
        )
    };

    // 1. Default closed: READ_IDENT and CMD_SEC_STATUS both report CLAIM_MODE=0, window_s=0;
    //    CLAIM_BEGIN (0x0055) is rejected with OD_SEC_ERR_NOT_IN_CLAIM_MODE.
    let (_, ident0) = send_udp(
        &mut udp,
        &[0x00, wire::CMD_READ_IDENT as u8],
        10,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut scratch,
    );
    let tail0 = DeviceIdentity::decode(&ident0[0]).unwrap().tail.unwrap();
    assert_eq!(tail0.flags & (wire::OD_IDENT_FLAG_CLAIM_MODE as u8), 0);
    assert_eq!(tail0.flags & (wire::OD_IDENT_FLAG_CLAIMED as u8), 0);

    let (_, st0) = send_udp(
        &mut udp,
        &[0x00, wire::CMD_SEC_STATUS as u8],
        20,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut scratch,
    );
    assert_eq!(st0[0][3], wire::OD_SEC2_STATE_UNCLAIMED as u8);
    assert_eq!(st0[0][4] & (wire::OD_SEC2_SFLAG_CLAIM_MODE as u8), 0);
    assert_eq!(u16::from_le_bytes([st0[0][5], st0[0][6]]), 0);
    assert_eq!(&st0[0][7..15], &uid);

    let claim_begin_closed = [
        0x00,
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_BEGIN as u8,
        wire::OD_SEC2_FRAG_LAST as u8,
        100,
    ];
    let (_, reject_closed) = send_udp(
        &mut udp,
        &claim_begin_closed,
        30,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut scratch,
    );
    assert_eq!(
        reject_closed,
        vec![vec![
            wire::RESP_NACK as u8,
            wire::CMD_SEC_CLAIM as u8,
            wire::OD_SEC_ERR_NOT_IN_CLAIM_MODE as u8,
        ]]
    );

    // 2. Physically open bounded claim window: READ_IDENT and CMD_SEC_STATUS agree, window_s=120.
    control.window.open(100, DEFAULT_CLAIM_WINDOW_SECS);
    let (_, ident1) = send_udp(
        &mut udp,
        &[0x00, wire::CMD_READ_IDENT as u8],
        40,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut scratch,
    );
    let tail1 = DeviceIdentity::decode(&ident1[0]).unwrap().tail.unwrap();
    assert_ne!(tail1.flags & (wire::OD_IDENT_FLAG_CLAIM_MODE as u8), 0);

    let (_, st1) = send_udp(
        &mut udp,
        &[0x00, wire::CMD_SEC_STATUS as u8],
        50,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut scratch,
    );
    assert_ne!(st1[0][4] & (wire::OD_SEC2_SFLAG_CLAIM_MODE as u8), 0);
    assert_eq!(
        u16::from_le_bytes([st1[0][5], st1[0][6]]),
        DEFAULT_CLAIM_WINDOW_SECS
    );

    // 3. Advance time past deadline: window expires automatically, IDENT & STATUS agree.
    control
        .now_secs
        .set(100 + u32::from(DEFAULT_CLAIM_WINDOW_SECS));
    let (_, st_exp) = send_udp(
        &mut udp,
        &[0x00, wire::CMD_SEC_STATUS as u8],
        60,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut scratch,
    );
    assert_eq!(st_exp[0][4] & (wire::OD_SEC2_SFLAG_CLAIM_MODE as u8), 0);
    assert_eq!(u16::from_le_bytes([st_exp[0][5], st_exp[0][6]]), 0);

    // 3b. Expiry DURING a pending claim (after BEGIN, before NONCE) invalidates the pending claim!
    control.now_secs.set(400);
    control.window.open(400, DEFAULT_CLAIM_WINDOW_SECS);
    let mut exp_rng = DeterministicRng(0x71);
    let exp_kp = EphemeralKeyPair::generate(&mut exp_rng).unwrap();
    let mut exp_nc = [0u8; 16];
    exp_rng.fill_random(&mut exp_nc).unwrap();
    let mut exp_cli = Sec2ClaimClient::new(uid, exp_kp.public_xy(), exp_nc);
    let mut exp_body = [0u8; 128];
    let exp_begin_len = exp_cli.encode_begin_body(100, &mut exp_body).unwrap();
    let mut exp_begin_replies = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_BEGIN as u8,
        &exp_body[..exp_begin_len],
        100,
        |frag| {
            let (_, r) = send_udp(
                &mut udp,
                frag,
                62,
                &mut device,
                &mut sink,
                &mut control,
                &mut ota_sink,
                &mut cfg_writer,
                &mut cadence,
                &mut chunk_buf,
                &mut scratch,
            );
            exp_begin_replies.extend(r);
            Ok::<(), ()>(())
        },
    )
    .unwrap();
    let mut exp_reasm = Sec2Reassembler::new();
    let mut exp_begin_body = Vec::new();
    for f in &exp_begin_replies {
        if let Ok(Some(m)) = exp_reasm.push(f) {
            exp_begin_body = m.body.to_vec();
        }
    }
    let exp_nonce_len = exp_cli
        .handle_begin_reply(&exp_begin_body, |p| exp_kp.agree(p), &mut exp_body)
        .unwrap();
    // Advance clock past deadline while claim is pending -> NONCE must be rejected!
    control
        .now_secs
        .set(400 + u32::from(DEFAULT_CLAIM_WINDOW_SECS));
    let mut exp_nonce_replies = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_NONCE as u8,
        &exp_body[..exp_nonce_len],
        100,
        |frag| {
            let (_, r) = send_udp(
                &mut udp,
                frag,
                65,
                &mut device,
                &mut sink,
                &mut control,
                &mut ota_sink,
                &mut cfg_writer,
                &mut cadence,
                &mut chunk_buf,
                &mut scratch,
            );
            exp_nonce_replies.extend(r);
            Ok::<(), ()>(())
        },
    )
    .unwrap();
    assert_eq!(
        exp_nonce_replies,
        vec![vec![
            wire::RESP_NACK as u8,
            wire::CMD_SEC_CLAIM as u8,
            wire::OD_SEC_ERR_NOT_IN_CLAIM_MODE as u8,
        ]]
    );

    // 4. Reopen window, complete live 0x0055 claim, verify durable commit consumes window,
    //    then simulate reboot and verify 0x0056 mutual auth with UID read from CMD_SEC_STATUS!
    control.now_secs.set(500);
    control.window.open(500, DEFAULT_CLAIM_WINDOW_SECS);
    let mut cli_rng = DeterministicRng(0x88);
    let claim_kp = EphemeralKeyPair::generate(&mut cli_rng).unwrap();
    let mut claim_nc = [0u8; 16];
    cli_rng.fill_random(&mut claim_nc).unwrap();
    let mut claim_cli = Sec2ClaimClient::new(uid, claim_kp.public_xy(), claim_nc);
    let mut body_buf = [0u8; 128];

    // BEGIN
    let begin_len = claim_cli.encode_begin_body(100, &mut body_buf).unwrap();
    let mut begin_replies = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_BEGIN as u8,
        &body_buf[..begin_len],
        100,
        |frag| {
            let (_, r) = send_udp(
                &mut udp,
                frag,
                70,
                &mut device,
                &mut sink,
                &mut control,
                &mut ota_sink,
                &mut cfg_writer,
                &mut cadence,
                &mut chunk_buf,
                &mut scratch,
            );
            begin_replies.extend(r);
            Ok::<(), ()>(())
        },
    )
    .unwrap();
    let mut reasm = Sec2Reassembler::new();
    let mut begin_body = Vec::new();
    for f in &begin_replies {
        if let Ok(Some(m)) = reasm.push(f) {
            begin_body = m.body.to_vec();
        }
    }
    let nonces_len = claim_cli
        .handle_begin_reply(&begin_body, |p| claim_kp.agree(p), &mut body_buf)
        .unwrap();

    // NONCES
    let mut nonces_replies = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_NONCE as u8,
        &body_buf[..nonces_len],
        100,
        |frag| {
            let (_, r) = send_udp(
                &mut udp,
                frag,
                80,
                &mut device,
                &mut sink,
                &mut control,
                &mut ota_sink,
                &mut cfg_writer,
                &mut cadence,
                &mut chunk_buf,
                &mut scratch,
            );
            nonces_replies.extend(r);
            Ok::<(), ()>(())
        },
    )
    .unwrap();
    let mut reasm2 = Sec2Reassembler::new();
    let mut nonces_body = Vec::new();
    for f in &nonces_replies {
        if let Ok(Some(m)) = reasm2.push(f) {
            nonces_body = m.body.to_vec();
        }
    }
    let (confirm_len, _sas_code) = claim_cli
        .handle_nonce_reply::<()>(&nonces_body, &mut body_buf)
        .unwrap();

    // First verify that a failed durable commit emits an error NACK and leaves ClaimWindow open.
    control.fail_commit = true;
    let mut fail_confirm_replies = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_CONFIRM as u8,
        &body_buf[..confirm_len],
        100,
        |frag| {
            let (_, r) = send_udp(
                &mut udp,
                frag,
                85,
                &mut device,
                &mut sink,
                &mut control,
                &mut ota_sink,
                &mut cfg_writer,
                &mut cadence,
                &mut chunk_buf,
                &mut scratch,
            );
            fail_confirm_replies.extend(r);
            Ok::<(), ()>(())
        },
    )
    .unwrap();
    assert_eq!(
        fail_confirm_replies,
        vec![vec![
            wire::RESP_NACK as u8,
            wire::CMD_SEC_CLAIM as u8,
            wire::OD_SEC_ERR_CRYPTO_ERROR as u8,
        ]]
    );
    assert!(
        control.window.remaining_seconds(500) > 0,
        "failed durable commit must NOT consume ClaimWindow"
    );

    // Retry claim with commit enabled -> commits new SecurityConfig & consumes ClaimWindow!
    control.fail_commit = false;
    let claim_kp2 = EphemeralKeyPair::generate(&mut cli_rng).unwrap();
    let mut claim_cli2 = Sec2ClaimClient::new(uid, claim_kp2.public_xy(), claim_nc);
    let begin_len2 = claim_cli2.encode_begin_body(100, &mut body_buf).unwrap();
    let mut begin_replies2 = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_BEGIN as u8,
        &body_buf[..begin_len2],
        100,
        |frag| {
            let (_, r) = send_udp(
                &mut udp,
                frag,
                86,
                &mut device,
                &mut sink,
                &mut control,
                &mut ota_sink,
                &mut cfg_writer,
                &mut cadence,
                &mut chunk_buf,
                &mut scratch,
            );
            begin_replies2.extend(r);
            Ok::<(), ()>(())
        },
    )
    .unwrap();
    let mut reasm_b2 = Sec2Reassembler::new();
    let mut begin_body2 = Vec::new();
    for f in &begin_replies2 {
        if let Ok(Some(m)) = reasm_b2.push(f) {
            begin_body2 = m.body.to_vec();
        }
    }
    let nonces_len2 = claim_cli2
        .handle_begin_reply(&begin_body2, |p| claim_kp2.agree(p), &mut body_buf)
        .unwrap();
    let mut nonces_replies2 = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_NONCE as u8,
        &body_buf[..nonces_len2],
        100,
        |frag| {
            let (_, r) = send_udp(
                &mut udp,
                frag,
                88,
                &mut device,
                &mut sink,
                &mut control,
                &mut ota_sink,
                &mut cfg_writer,
                &mut cadence,
                &mut chunk_buf,
                &mut scratch,
            );
            nonces_replies2.extend(r);
            Ok::<(), ()>(())
        },
    )
    .unwrap();
    let mut reasm_n2 = Sec2Reassembler::new();
    let mut nonces_body2 = Vec::new();
    for f in &nonces_replies2 {
        if let Ok(Some(m)) = reasm_n2.push(f) {
            nonces_body2 = m.body.to_vec();
        }
    }
    let (confirm_len, _sas2) = claim_cli2
        .handle_nonce_reply::<()>(&nonces_body2, &mut body_buf)
        .unwrap();
    let mut claim_cli = claim_cli2;

    // CONFIRM -> commits new SecurityConfig & consumes ClaimWindow!
    let mut confirm_replies = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_CONFIRM as u8,
        &body_buf[..confirm_len],
        100,
        |frag| {
            let (_, r) = send_udp(
                &mut udp,
                frag,
                90,
                &mut device,
                &mut sink,
                &mut control,
                &mut ota_sink,
                &mut cfg_writer,
                &mut cadence,
                &mut chunk_buf,
                &mut scratch,
            );
            confirm_replies.extend(r);
            Ok::<(), ()>(())
        },
    )
    .unwrap();
    let mut reasm3 = Sec2Reassembler::new();
    let mut confirm_body = Vec::new();
    for f in &confirm_replies {
        if let Ok(Some(m)) = reasm3.push(f) {
            confirm_body = m.body.to_vec();
        }
    }
    let claimed = claim_cli.handle_confirm_reply::<()>(&confirm_body).unwrap();
    assert_eq!(
        control.window.remaining_seconds(500),
        0,
        "durable claim must consume physical claim window"
    );

    // 5. Simulate reboot (fresh session): CMD_SEC_STATUS reports CLAIMED + live UID,
    //    and 0x0056 mutual auth succeeds with the newly claimed key!
    let mut post_boot_udp = DispatchTestSession::new(PIPE_BLE_LIMITS);
    let (_, st_post) = send_udp(
        &mut post_boot_udp,
        &[0x00, wire::CMD_SEC_STATUS as u8],
        1000,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut scratch,
    );
    assert_eq!(st_post[0][3], wire::OD_SEC2_STATE_CLAIMED as u8);
    assert_eq!(st_post[0][4] & (wire::OD_SEC2_SFLAG_CLAIM_MODE as u8), 0);
    let live_uid: [u8; 8] = st_post[0][7..15].try_into().unwrap();
    assert_eq!(live_uid, uid);

    let auth_kp = EphemeralKeyPair::generate(&mut cli_rng).unwrap();
    let mut auth_nc = [0u8; 16];
    cli_rng.fill_random(&mut auth_nc).unwrap();
    let mut auth_cli = Sec2AuthClient::new(live_uid, &claimed.k_new, auth_kp.public_xy(), auth_nc);
    let h_len = auth_cli.encode_hello_body(100, &mut body_buf).unwrap();
    let mut h_replies = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_HELLO as u8,
        &body_buf[..h_len],
        100,
        |frag| {
            let (_, r) = send_udp(
                &mut post_boot_udp,
                frag,
                1010,
                &mut device,
                &mut sink,
                &mut control,
                &mut ota_sink,
                &mut cfg_writer,
                &mut cadence,
                &mut chunk_buf,
                &mut scratch,
            );
            h_replies.extend(r);
            Ok::<(), ()>(())
        },
    )
    .unwrap();
    let mut h_reasm = Sec2Reassembler::new();
    let mut h_body = Vec::new();
    for f in &h_replies {
        if let Ok(Some(m)) = h_reasm.push(f) {
            h_body = m.body.to_vec();
        }
    }
    let f_len = auth_cli
        .handle_hello_reply(&h_body, |p| auth_kp.agree(p), &mut body_buf)
        .unwrap();
    let mut f_replies = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_FINISH as u8,
        &body_buf[..f_len],
        100,
        |frag| {
            let (_, r) = send_udp(
                &mut post_boot_udp,
                frag,
                1020,
                &mut device,
                &mut sink,
                &mut control,
                &mut ota_sink,
                &mut cfg_writer,
                &mut cadence,
                &mut chunk_buf,
                &mut scratch,
            );
            f_replies.extend(r);
            Ok::<(), ()>(())
        },
    )
    .unwrap();
    let mut f_reasm = Sec2Reassembler::new();
    let mut f_body = Vec::new();
    for f in &f_replies {
        if let Ok(Some(m)) = f_reasm.push(f) {
            f_body = m.body.to_vec();
        }
    }
    auth_cli.handle_finish_reply::<()>(&f_body).unwrap();
}

#[test]
#[ignore = "live hardware A4 validation; run with OD_LIVE_TCP_HOST=[addr]:2446"]
fn a4_live_tcp_locked_board_validation() {
    use std::io::{Read as _, Write as _};
    use std::net::TcpStream;
    use std::time::{Duration, Instant};

    use od_crypto_rust::handshake::{V1AuthClient, H2D_KEY_SLOT};
    use od_proto::config::{decode_config, FlexEnvelope, PacketReader};
    use od_proto::generated::tlv_schema::SecurityConfig;

    let host = std::env::var("OD_LIVE_TCP_HOST")
        .expect("set OD_LIVE_TCP_HOST, e.g. [fd05:e38:f42b:1:db2b:65ad:a757:ff46]:2446");

    fn connect_retry(host: &str, max_wait: Duration) -> TcpStream {
        let deadline = Instant::now() + max_wait;
        loop {
            match TcpStream::connect(host) {
                Ok(s) => {
                    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
                    s.set_write_timeout(Some(Duration::from_secs(20))).unwrap();
                    return s;
                }
                Err(e) => {
                    assert!(
                        Instant::now() < deadline,
                        "timed out connecting to {host}: {e}"
                    );
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
        }
    }

    fn send_f(s: &mut TcpStream, payload: &[u8]) {
        let len = (payload.len() as u16).to_le_bytes();
        s.write_all(&len).unwrap();
        s.write_all(payload).unwrap();
    }

    fn recv_f(s: &mut TcpStream) -> Vec<u8> {
        let mut hdr = [0u8; 2];
        s.read_exact(&mut hdr).unwrap();
        let n = u16::from_le_bytes(hdr) as usize;
        let mut buf = vec![0u8; n];
        s.read_exact(&mut buf).unwrap();
        buf
    }

    fn read_plain_config(s: &mut TcpStream) -> Vec<u8> {
        send_f(s, &[0x00, wire::CMD_CONFIG_READ as u8]);
        let first = recv_f(s);
        assert_eq!(&first[..4], &[0x00, wire::CMD_CONFIG_READ as u8, 0, 0]);
        let total = u16::from_le_bytes([first[4], first[5]]) as usize;
        let mut data = first[6..].to_vec();
        let mut idx = 1u16;
        while data.len() < total {
            let nxt = recv_f(s);
            assert_eq!(&nxt[..2], &[0x00, wire::CMD_CONFIG_READ as u8]);
            assert_eq!(u16::from_le_bytes([nxt[2], nxt[3]]), idx);
            data.extend_from_slice(&nxt[4..]);
            idx += 1;
        }
        data.truncate(total);
        data
    }

    fn write_plain_config(s: &mut TcpStream, blob: &[u8]) {
        let chunk_max = wire::CONFIG_CHUNK_SIZE as usize;
        let total_len = blob.len() as u16;
        let mut off = 0usize;
        while off < blob.len() {
            let is_first = off == 0;
            let op = if is_first {
                wire::CMD_CONFIG_WRITE as u8
            } else {
                wire::CMD_CONFIG_CHUNK as u8
            };
            let take = (blob.len() - off).min(chunk_max);
            let mut frame = Vec::with_capacity(2 + 2 + take);
            frame.extend_from_slice(&[0x00, op]);
            if is_first {
                frame.extend_from_slice(&total_len.to_le_bytes());
            }
            frame.extend_from_slice(&blob[off..off + take]);
            off += take;
            send_f(s, &frame);
            let r = recv_f(s);
            assert_eq!(
                r,
                vec![0x00, op],
                "config write op 0x{op:02x} failed: {r:02x?}"
            );
        }
    }

    // 1. Unlocked baseline + full config backup.
    let mut s = connect_retry(&host, Duration::from_secs(20));
    send_f(&mut s, &[0x00, wire::CMD_FIRMWARE_VERSION as u8]);
    let fw = recv_f(&mut s);
    assert_eq!(&fw[..2], &[0x00, wire::CMD_FIRMWARE_VERSION as u8]);
    eprintln!("A4 [1] fw_version={:?}", String::from_utf8_lossy(&fw[5..]));

    send_f(&mut s, &[0x00, wire::CMD_AUTHENTICATE as u8]);
    let st = recv_f(&mut s);
    assert_eq!(
        st,
        vec![0x00, wire::CMD_AUTHENTICATE as u8, 0x03],
        "expected unlocked baseline AUTH_STATUS_NOT_CONFIG (005003)"
    );
    let orig_cfg = read_plain_config(&mut s);
    std::fs::write("/tmp/a4-live-config-backup.bin", &orig_cfg).unwrap();
    eprintln!(
        "A4 [1] unlocked baseline verified (005003), backed up {} B config",
        orig_cfg.len()
    );

    // 2. Build locked Flex config with REWRITE_ALLOWED=1, SHOW_KEY_ON_SCREEN=0, reserved[0]=2.
    let test_key = [
        0x10, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF, 0xFE, 0xDC, 0xBA, 0x98, 0x76, 0x54, 0x32,
        0x10,
    ];
    let mut locked_buf = vec![0u8; orig_cfg.len() + 128];
    let locked_cfg = od_device::security::build_claimed_security_config(
        &test_key,
        60,
        &orig_cfg,
        &mut locked_buf,
    )
    .expect("build_claimed_security_config")
    .to_vec();
    // Set REWRITE_ALLOWED (bit 0) while keeping SHOW_KEY_ON_SCREEN (bit 1) = 0 so recovery is safe.
    let mut locked_with_rewrite = vec![0u8; locked_cfg.len() + 16];
    {
        let packets = decode_config(&locked_cfg).unwrap();
        let mut reader = PacketReader::new(packets);
        let mut b = od_proto::config::FlexBuilder::new(&mut locked_with_rewrite).unwrap();
        while let Some(pkt) = reader.next_packet().unwrap() {
            if pkt.id == 0x27 {
                let mut sec_bytes = pkt.body.to_vec();
                sec_bytes[19] |= 0x01; // REWRITE_ALLOWED = 1, SHOW_KEY_ON_SCREEN = 0
                b.push_raw(0x27, &sec_bytes).unwrap();
            } else {
                b.push_raw(pkt.id, pkt.body).unwrap();
            }
        }
        let n = b.finish().unwrap().len();
        locked_with_rewrite.truncate(n);
    }
    let env_check = FlexEnvelope::parse(&locked_with_rewrite).unwrap();
    let sec_check = env_check.tlvs().get::<SecurityConfig>().unwrap().unwrap();
    assert_eq!(sec_check.encryption_enabled(), 1);
    assert_eq!(sec_check.flags(), 0x01);
    assert_eq!(sec_check.reserved()[0], wire::OD_SEC27_AT_REST_SEC2 as u8);

    eprintln!(
        "A4 [2] writing locked config ({} B) and waiting for reboot...",
        locked_with_rewrite.len()
    );
    write_plain_config(&mut s, &locked_with_rewrite);
    drop(s);
    std::thread::sleep(Duration::from_secs(12));

    // 3. Reconnect to freshly rebooted LOCKED device!
    let mut s = connect_retry(&host, Duration::from_secs(45));
    // 3a. Bypass: 0x0043 still works unauthenticated.
    send_f(&mut s, &[0x00, wire::CMD_FIRMWARE_VERSION as u8]);
    let fw_locked = recv_f(&mut s);
    assert_eq!(&fw_locked[..2], &[0x00, wire::CMD_FIRMWARE_VERSION as u8]);

    // 3b. Unauthenticated mutation rejected with 0xFE AuthRequired.
    send_f(&mut s, &[0x00, wire::CMD_DIRECT_WRITE_START as u8]);
    let unauth = recv_f(&mut s);
    assert_eq!(
        unauth,
        vec![
            wire::RESP_ACK as u8,
            wire::CMD_DIRECT_WRITE_START as u8,
            wire::RESP_AUTH_REQUIRED as u8,
        ],
        "locked board must reject unauthenticated mutation with 0xFE"
    );
    eprintln!("A4 [3a/3b] locked board bypass + 0xFE AuthRequired verified!");

    // 3c. V1 0x0050 two-step mutual auth + v1 encrypted multi-chunk CMD_CONFIG_READ.
    send_f(&mut s, &[0x00, wire::CMD_AUTHENTICATE as u8]);
    let chal = recv_f(&mut s);
    assert_eq!(
        chal.len(),
        23,
        "expected 23-byte v1 challenge, got {}",
        chal.len()
    );
    let mut v1_cli = V1AuthClient::new(test_key);
    let mut step2 = [0u8; 40];
    let n2 = v1_cli
        .handle_challenge_with_nonce::<()>([0xA1; 16], &chal, &mut step2)
        .unwrap();
    send_f(&mut s, &step2[..n2]);
    let proof = recv_f(&mut s);
    let mut v1_session = v1_cli.verify_proof::<()>(&proof).unwrap();
    eprintln!("A4 [3c] live v1 0x0050 mutual auth succeeded!");

    let mut v1_backend: od_crypto_rust::RustCryptoBackend<DeterministicRng, 4> =
        od_crypto_rust::RustCryptoBackend::new(DeterministicRng(1));
    v1_backend
        .set_key::<()>(H2D_KEY_SLOT, v1_session.session_key)
        .unwrap();
    let mut enc_cmd = [0u8; 64];
    let enc_n = v1_session
        .seal_command(
            &mut v1_backend,
            wire::CMD_CONFIG_READ as u16,
            &[],
            &mut enc_cmd,
        )
        .unwrap();
    send_f(&mut s, &enc_cmd[..enc_n]);
    let mut v1_cfg = Vec::new();
    let mut expected_total = None;
    let mut chunk_idx = 0u16;
    loop {
        let sealed = recv_f(&mut s);
        let mut plain = [0u8; 256];
        let (rop, pn) = v1_session
            .open_response(&mut v1_backend, &sealed, &mut plain)
            .expect("decrypt v1 config chunk");
        assert_eq!(rop, wire::CMD_CONFIG_READ as u16);
        assert_eq!(&plain[..2], &[0x00, wire::CMD_CONFIG_READ as u8]);
        assert_eq!(u16::from_le_bytes([plain[2], plain[3]]), chunk_idx);
        if chunk_idx == 0 {
            expected_total = Some(u16::from_le_bytes([plain[4], plain[5]]) as usize);
            v1_cfg.extend_from_slice(&plain[6..pn]);
        } else {
            v1_cfg.extend_from_slice(&plain[4..pn]);
        }
        chunk_idx += 1;
        if v1_cfg.len() >= expected_total.unwrap() {
            v1_cfg.truncate(expected_total.unwrap());
            break;
        }
    }
    assert_eq!(v1_cfg, locked_with_rewrite);
    eprintln!(
        "A4 [3c] v1 encrypted multi-chunk CMD_CONFIG_READ verified ({} chunks, {} B)!",
        chunk_idx,
        v1_cfg.len()
    );

    // 3d. Tampered v1 ciphertext -> 0xFF IntegrityFailure.
    let mut tampered = enc_cmd[..enc_n].to_vec();
    *tampered.last_mut().unwrap() ^= 0xFF;
    send_f(&mut s, &tampered);
    let tamper_reply = recv_f(&mut s);
    assert_eq!(
        tamper_reply[0],
        wire::RESP_NACK as u8,
        "tampered v1 ciphertext must return 0xFF, got {:02x?}",
        tamper_reply
    );
    eprintln!("A4 [3d] tampered v1 ciphertext rejected with 0xFF!");

    // 3e. Disconnect + reconnect isolation (OD-102).
    drop(s);
    std::thread::sleep(Duration::from_millis(500));
    let mut s = connect_retry(&host, Duration::from_secs(20));
    send_f(&mut s, &[0x00, wire::CMD_DIRECT_WRITE_START as u8]);
    let after_reconn = recv_f(&mut s);
    assert_eq!(
        after_reconn,
        vec![
            wire::RESP_ACK as u8,
            wire::CMD_DIRECT_WRITE_START as u8,
            wire::RESP_AUTH_REQUIRED as u8,
        ],
        "reconnect must start locked (OD-102)"
    );
    eprintln!("A4 [3e] reconnect isolation (OD-102) verified!");

    // 4. Read live non-zero device UID from CMD_SEC_STATUS (0x0054, A15), then run
    //    live P-256 SEC2 0x0056 mutual auth + SECTION 10 sealed multi-chunk CMD_CONFIG_READ!
    send_f(&mut s, &[0x00, wire::CMD_SEC_STATUS as u8]);
    let status_reply = recv_f(&mut s);
    assert_eq!(status_reply.len(), wire::OD_SEC2_STATUS_LEN as usize);
    assert_eq!(status_reply[0], wire::RESP_ACK as u8);
    assert_eq!(status_reply[1], wire::CMD_SEC_STATUS as u8);
    assert_eq!(status_reply[3], wire::OD_SEC2_STATE_CLAIMED as u8);
    let live_uid: [u8; 8] = status_reply[7..15].try_into().unwrap();
    assert_ne!(live_uid, [0u8; 8], "A15: board UID must be non-zero");

    let mut cli_rng = DeterministicRng(0x99);
    let auth_kp = EphemeralKeyPair::generate(&mut cli_rng).unwrap();
    let mut nc = [0u8; 16];
    cli_rng.fill_random(&mut nc).unwrap();
    let mut auth_cli = Sec2AuthClient::new(live_uid, &test_key, auth_kp.public_xy(), nc);
    let mut body_buf = [0u8; 96];
    let hello_len = auth_cli.encode_hello_body(100, &mut body_buf).unwrap();
    encode_sec2_fragments(
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_HELLO as u8,
        &body_buf[..hello_len],
        100,
        |frag| {
            send_f(&mut s, frag);
            Ok::<(), ()>(())
        },
    )
    .unwrap();
    let mut reasm = Sec2Reassembler::new();
    let hello_reply = loop {
        let f = recv_f(&mut s);
        if let Ok(Some(m)) = reasm.push(&f) {
            break m.body.to_vec();
        }
    };
    let finish_len = auth_cli
        .handle_hello_reply(&hello_reply, |peer| auth_kp.agree(peer), &mut body_buf)
        .unwrap();
    encode_sec2_fragments(
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_FINISH as u8,
        &body_buf[..finish_len],
        100,
        |frag| {
            send_f(&mut s, frag);
            Ok::<(), ()>(())
        },
    )
    .unwrap();
    let mut finish_reasm = Sec2Reassembler::new();
    let finish_reply = loop {
        let f = recv_f(&mut s);
        if let Ok(Some(m)) = finish_reasm.push(&f) {
            break m.body.to_vec();
        }
    };
    let cli_auth = auth_cli.handle_finish_reply::<()>(&finish_reply).unwrap();
    eprintln!("A4 [4] LIVE P-256 SEC2 0x0056 mutual auth succeeded on real silicon!");

    let seal_sec2 = |cmd_lo: u8, ctr: u32| -> Vec<u8> {
        let mut frame = Vec::new();
        frame.extend_from_slice(&[0x00, cmd_lo]);
        frame.extend_from_slice(&ctr.to_le_bytes());
        let mut empty = [];
        let mut tag = [0u8; od_proto::crypto::CRYPTO_TAG_LEN];
        od_crypto_rust::ccm_seal_in_place(
            &od_crypto_rust::SoftwareAes128,
            &cli_auth.session_keys.k_h2d,
            &od_proto::crypto::sec2_nonce(false, ctr),
            &[wire::OD_SEC2_VERSION as u8, 0x00, cmd_lo],
            &mut empty,
            &mut tag,
        )
        .unwrap();
        frame.extend_from_slice(&tag);
        frame
    };

    let mut sec2_cli_backend: od_crypto_rust::RustCryptoBackend<DeterministicRng, 4> =
        od_crypto_rust::RustCryptoBackend::new(DeterministicRng(7));
    sec2_cli_backend
        .set_key::<()>(
            od_crypto_rust::handshake::D2H_KEY_SLOT,
            cli_auth.session_keys.k_d2h,
        )
        .unwrap();
    let mut sec2_last_ctr = 0u32;

    let read_rec = seal_sec2(wire::CMD_CONFIG_READ as u8, 1);
    send_f(&mut s, &read_rec);
    let mut sec2_cfg = Vec::new();
    let mut sec2_total = None;
    let mut sec2_idx = 0u16;
    loop {
        let sealed = recv_f(&mut s);
        let mut plain = [0u8; 256];
        let pn = od_proto::crypto::open_sec2_record(
            &mut sec2_cli_backend,
            od_crypto_rust::handshake::D2H_KEY_SLOT,
            &sealed,
            &mut plain,
            &mut sec2_last_ctr,
        )
        .expect("client opens live SEC2 sealed config chunk");
        assert_eq!(&plain[..2], &[0x00, wire::CMD_CONFIG_READ as u8]);
        assert_eq!(u16::from_le_bytes([plain[2], plain[3]]), sec2_idx);
        if sec2_idx == 0 {
            sec2_total = Some(u16::from_le_bytes([plain[4], plain[5]]) as usize);
            sec2_cfg.extend_from_slice(&plain[6..pn]);
        } else {
            sec2_cfg.extend_from_slice(&plain[4..pn]);
        }
        sec2_idx += 1;
        if sec2_cfg.len() >= sec2_total.unwrap() {
            sec2_cfg.truncate(sec2_total.unwrap());
            break;
        }
    }
    assert_eq!(sec2_cfg, locked_with_rewrite);
    eprintln!(
        "A4 [4] LIVE SEC2 SECTION 10 sealed multi-chunk CMD_CONFIG_READ verified ({} chunks)!",
        sec2_idx
    );

    // Replay counter 1 -> sealed OD_SEC_NACK_REPLAY.
    send_f(&mut s, &read_rec);
    let replay_sealed = recv_f(&mut s);
    let mut replay_plain = [0u8; 32];
    let rn = od_proto::crypto::open_sec2_record(
        &mut sec2_cli_backend,
        od_crypto_rust::handshake::D2H_KEY_SLOT,
        &replay_sealed,
        &mut replay_plain,
        &mut sec2_last_ctr,
    )
    .expect("client opens sealed replay NACK");
    assert_eq!(
        &replay_plain[..rn],
        &[
            wire::RESP_NACK as u8,
            wire::CMD_CONFIG_READ as u8,
            wire::OD_SEC_NACK_REPLAY as u8,
        ]
    );
    eprintln!("A4 [4] LIVE SEC2 replay rejection verified!");

    // 5. Restore original unlocked config via REWRITE_ALLOWED recovery write on a fresh connection.
    drop(s);
    std::thread::sleep(Duration::from_millis(500));
    let mut s = connect_retry(&host, Duration::from_secs(20));
    eprintln!(
        "A4 [5] restoring original unlocked config ({} B)...",
        orig_cfg.len()
    );
    write_plain_config(&mut s, &orig_cfg);
    drop(s);
    std::thread::sleep(Duration::from_secs(12));

    let mut s = connect_retry(&host, Duration::from_secs(45));
    send_f(&mut s, &[0x00, wire::CMD_AUTHENTICATE as u8]);
    let restored_st = recv_f(&mut s);
    assert_eq!(
        restored_st,
        vec![0x00, wire::CMD_AUTHENTICATE as u8, 0x03],
        "expected restored unlocked state (005003)"
    );
    let restored_cfg = read_plain_config(&mut s);
    assert_eq!(
        restored_cfg, orig_cfg,
        "restored config must match backup byte-for-byte"
    );
    eprintln!("A4 [5] original unlocked config restored and verified byte-for-byte!");
}

#[test]
fn g22_tcp_sec2_disconnect_retires_pending_auth_and_rotate() {
    use od_crypto_rust::handshake::{
        decode_sec2_key_empty_ack, decode_sec2_key_rotate_reply, encode_sec2_fragments,
        encode_sec2_key_rotate_confirm_req, encode_sec2_key_rotate_req, HandshakeError,
        Sec2AuthClient, Sec2Reassembler, D2H_KEY_SLOT,
    };
    use od_crypto_rust::sec2::ecdh::EphemeralKeyPair;
    use od_crypto_rust::{ccm_seal_in_place, RustCryptoBackend, SoftwareAes128};
    use od_device::control::TransferTransport;
    use od_device::ota::NoopOtaSink;
    use od_device::security::ConnectionSecurity;
    use od_device::storage::ConfigWriteReassembler;
    use od_device::{DisplaySink, PartialRect, RefreshMode, SharedDevice, PIPE_BLE_LIMITS};
    use od_device_net::cadence::{RadioCadence, RadioCadenceConfig};
    use od_device_net::session::{dispatch_frame, FrameOutcome, NetTransferTracker};
    use od_proto::config::FlexBuilder;
    use od_proto::crypto::{open_sec2_record, seal_sec2_h2d_with};
    use od_proto::generated::tlv_schema::SecurityConfig;

    struct NoopSink;
    impl DisplaySink for NoopSink {
        type Error = ();
        async fn begin_frame(
            &mut self,
            _: DisplayConfiguration,
            _: Option<PartialRect>,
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

    let uid = [0u8; 8];
    let master_key = [0x6Bu8; 16];
    let frag_max = 100usize;

    let mut cfg_buf = [0u8; 128];
    let cfg_len = {
        let mut sec_tlv = SecurityConfig::zeroed();
        sec_tlv.set_encryption_enabled(1);
        sec_tlv.set_encryption_key(&master_key);
        sec_tlv.set_session_timeout_seconds(300);
        let mut b = FlexBuilder::new(&mut cfg_buf).unwrap();
        b.push(&sec_tlv).unwrap();
        b.finish().unwrap().len()
    };

    let display = DisplayConfiguration {
        width: 16,
        height: 8,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: false,
    };
    let mut control = FakePersistentControl {
        display,
        stored: cfg_buf[..cfg_len].to_vec(),
        rng: DeterministicRng(19),
        fail_commit: false,
        claim_mode: false,
    };

    let mut device = SharedDevice::<256>::new(display).unwrap();
    let _ = device.set_pipe_limits(PIPE_BLE_LIMITS);
    let mut gen_id = device.connect().unwrap();
    let mut sink = NoopSink;
    let mut ota_sink = NoopOtaSink;
    let mut cfg_writer = ConfigWriteReassembler::new();
    let mut ota_rx = od_device::ota::OtaReceiver::new(256);
    let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut tracker = NetTransferTracker::new(TransferTransport::Tcp);
    let mut chunk_buf = [0u8; 256];
    let mut scratch = [0u8; 512];

    // Retained per-slot ConnectionSecurity exercised across TCP dispatch_frame + on_disconnect.
    let mut sec = ConnectionSecurity::new_from_control(&control, frag_max);

    macro_rules! tcp_send {
        ($frame:expr, $t_ms:expr) => {{
            let mut replies: Vec<Vec<u8>> = Vec::new();
            let outcome = futures::executor::block_on(dispatch_frame(
                gen_id,
                $frame,
                $t_ms,
                &mut device,
                &mut sink,
                &mut control,
                &mut ota_sink,
                &mut cfg_writer,
                &mut ota_rx,
                &mut sec,
                &mut cadence,
                &mut tracker,
                &mut chunk_buf,
                &mut scratch,
                || $t_ms,
                async |r| -> Result<(), od_device_net::framing::StreamFrameError<()>> {
                    replies.push(r.to_vec());
                    Ok(())
                },
            ))
            .expect("dispatch_frame");
            assert_eq!(outcome, FrameOutcome::Continue);
            replies
        }};
    }

    let mut cli_rng = DeterministicRng(0x41);
    let kp1 = EphemeralKeyPair::generate(&mut cli_rng).unwrap();
    let mut nc1 = [0u8; 16];
    cli_rng.fill_random(&mut nc1).unwrap();
    let mut cli1 = Sec2AuthClient::new(uid, &master_key, kp1.public_xy(), nc1);
    let mut buf = [0u8; 128];

    // 1. Send AUTH_HELLO over TCP dispatch_frame.
    let hello1_len = cli1.encode_hello_body(frag_max as u8, &mut buf).unwrap();
    let mut hello1_frags = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_HELLO as u8,
        &buf[..hello1_len],
        frag_max,
        |f| {
            hello1_frags.push(f.to_vec());
            Ok::<(), ()>(())
        },
    )
    .unwrap();
    let mut rx1 = Sec2Reassembler::new();
    let mut hello1_body = Vec::new();
    for f in &hello1_frags {
        for r in tcp_send!(f, 1000) {
            if let Some(m) = rx1.push(&r).unwrap() {
                hello1_body = m.body.to_vec();
            }
        }
    }
    assert!(!hello1_body.is_empty());
    assert!(sec.has_pending_sec2_auth());
    assert!(sec.is_session_busy(1000));

    let finish1_len = cli1
        .handle_hello_reply(&hello1_body, |peer| kp1.agree(peer), &mut buf)
        .unwrap();
    let mut finish1_frags = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_FINISH as u8,
        &buf[..finish1_len],
        frag_max,
        |f| {
            finish1_frags.push(f.to_vec());
            Ok::<(), ()>(())
        },
    )
    .unwrap();

    // 2. TCP disconnects mid-handshake, then reconnects with a new SharedDevice generation.
    sec.on_disconnect();
    let _ = device.disconnect(gen_id);
    gen_id = device.connect().unwrap();
    assert!(!sec.has_pending_sec2_auth());
    assert!(!sec.is_sec2_active());
    assert!(!sec.is_authenticated(1010));
    assert!(!sec.is_session_busy(1010));

    // 3. Replaying the stale AUTH_FINISH after reconnect must fail with exact
    // wire NACK [0xFF, 0x56, 0x02] (RESP_NACK, CMD_SEC_AUTH, OD_SEC_ERR_BAD_STATE).
    let mut stale_replies = Vec::new();
    for f in &finish1_frags {
        stale_replies.extend(tcp_send!(f, 1020));
    }
    assert_eq!(stale_replies, vec![vec![0xFF, 0x56, 0x02]]);
    assert!(!sec.is_sec2_active());
    assert!(!sec.has_pending_sec2_auth());

    // 4. Fresh AUTH_HELLO + AUTH_FINISH succeeds on reconnect.
    let kp2 = EphemeralKeyPair::generate(&mut cli_rng).unwrap();
    let mut nc2 = [0u8; 16];
    cli_rng.fill_random(&mut nc2).unwrap();
    let mut cli2 = Sec2AuthClient::new(uid, &master_key, kp2.public_xy(), nc2);
    let hello2_len = cli2.encode_hello_body(frag_max as u8, &mut buf).unwrap();
    let mut hello2_frags = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_HELLO as u8,
        &buf[..hello2_len],
        frag_max,
        |f| {
            hello2_frags.push(f.to_vec());
            Ok::<(), ()>(())
        },
    )
    .unwrap();
    let mut rx2 = Sec2Reassembler::new();
    let mut hello2_body = Vec::new();
    for f in &hello2_frags {
        for r in tcp_send!(f, 1030) {
            if let Some(m) = rx2.push(&r).unwrap() {
                hello2_body = m.body.to_vec();
            }
        }
    }
    let finish2_len = cli2
        .handle_hello_reply(&hello2_body, |peer| kp2.agree(peer), &mut buf)
        .unwrap();
    let mut finish2_frags = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_FINISH as u8,
        &buf[..finish2_len],
        frag_max,
        |f| {
            finish2_frags.push(f.to_vec());
            Ok::<(), ()>(())
        },
    )
    .unwrap();
    let mut rx2f = Sec2Reassembler::new();
    let mut finish2_body = Vec::new();
    for f in &finish2_frags {
        for r in tcp_send!(f, 1040) {
            if let Some(m) = rx2f.push(&r).unwrap() {
                finish2_body = m.body.to_vec();
            }
        }
    }
    let auth2 = cli2.handle_finish_reply::<()>(&finish2_body).unwrap();
    assert!(sec.is_sec2_active());
    assert!(sec.is_authenticated(1040));

    // 5. Stage a KEY_ROTATE candidate, disconnect mid-rotation, reconnect, and verify stale
    // KEY_ROTATE_CONFIRM is rejected with OD_SEC_ERR_BAD_STATE (0x02).
    let mut cli_backend: RustCryptoBackend<DeterministicRng, 4> =
        RustCryptoBackend::new(DeterministicRng(0x77));
    cli_backend
        .set_key::<()>(D2H_KEY_SLOT, auth2.session_keys.k_d2h)
        .unwrap();
    let mut tx_ctr = 0u32;
    let mut rx_ctr = 0u32;
    let rotate_req = encode_sec2_key_rotate_req();
    let mut sealed_req = [0u8; 64];
    let sealed_len = seal_sec2_h2d_with(&rotate_req, &mut sealed_req, &mut tx_ctr, |n, a, b, t| {
        ccm_seal_in_place(&SoftwareAes128, &auth2.session_keys.k_h2d, n, a, b, t)
    })
    .unwrap();
    let rot_replies = tcp_send!(&sealed_req[..sealed_len], 1050);
    assert_eq!(rot_replies.len(), 1);
    let mut rot_plain = [0u8; 64];
    let rot_len = open_sec2_record(
        &mut cli_backend,
        D2H_KEY_SLOT,
        &rot_replies[0],
        &mut rot_plain,
        &mut rx_ctr,
    )
    .unwrap();
    let k_new = decode_sec2_key_rotate_reply(&rot_plain[..rot_len]).unwrap();
    assert!(sec.has_pending_sec2_rotate());

    sec.on_disconnect();
    let _ = device.disconnect(gen_id);
    gen_id = device.connect().unwrap();
    assert!(!sec.has_pending_sec2_rotate());
    assert!(!sec.is_sec2_active());

    let kp3 = EphemeralKeyPair::generate(&mut cli_rng).unwrap();
    let mut nc3 = [0u8; 16];
    cli_rng.fill_random(&mut nc3).unwrap();
    let mut cli3 = Sec2AuthClient::new(uid, &master_key, kp3.public_xy(), nc3);
    let hello3_len = cli3.encode_hello_body(frag_max as u8, &mut buf).unwrap();
    let mut hello3_frags = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_HELLO as u8,
        &buf[..hello3_len],
        frag_max,
        |f| {
            hello3_frags.push(f.to_vec());
            Ok::<(), ()>(())
        },
    )
    .unwrap();
    let mut rx3 = Sec2Reassembler::new();
    let mut hello3_body = Vec::new();
    for f in &hello3_frags {
        for r in tcp_send!(f, 1060) {
            if let Some(m) = rx3.push(&r).unwrap() {
                hello3_body = m.body.to_vec();
            }
        }
    }
    let finish3_len = cli3
        .handle_hello_reply(&hello3_body, |peer| kp3.agree(peer), &mut buf)
        .unwrap();
    let mut finish3_frags = Vec::new();
    encode_sec2_fragments(
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_FINISH as u8,
        &buf[..finish3_len],
        frag_max,
        |f| {
            finish3_frags.push(f.to_vec());
            Ok::<(), ()>(())
        },
    )
    .unwrap();
    let mut rx3f = Sec2Reassembler::new();
    let mut finish3_body = Vec::new();
    for f in &finish3_frags {
        for r in tcp_send!(f, 1070) {
            if let Some(m) = rx3f.push(&r).unwrap() {
                finish3_body = m.body.to_vec();
            }
        }
    }
    let auth3 = cli3.handle_finish_reply::<()>(&finish3_body).unwrap();
    cli_backend
        .set_key::<()>(D2H_KEY_SLOT, auth3.session_keys.k_d2h)
        .unwrap();
    tx_ctr = 0;
    rx_ctr = 0;

    let stale_confirm = encode_sec2_key_rotate_confirm_req(&k_new, &uid, &auth3.session_keys.sid);
    let sealed_len = seal_sec2_h2d_with(
        &stale_confirm,
        &mut sealed_req,
        &mut tx_ctr,
        |n, a, b, t| ccm_seal_in_place(&SoftwareAes128, &auth3.session_keys.k_h2d, n, a, b, t),
    )
    .unwrap();
    let confirm_replies = tcp_send!(&sealed_req[..sealed_len], 1080);
    assert_eq!(confirm_replies.len(), 1);
    let mut conf_plain = [0u8; 64];
    let conf_len = open_sec2_record(
        &mut cli_backend,
        D2H_KEY_SLOT,
        &confirm_replies[0],
        &mut conf_plain,
        &mut rx_ctr,
    )
    .unwrap();
    assert_eq!(
        decode_sec2_key_empty_ack(
            wire::OD_SEC2_KEY_ROTATE_CONFIRM as u8,
            &conf_plain[..conf_len]
        ),
        Err(HandshakeError::Rejected(wire::OD_SEC_ERR_BAD_STATE as u8))
    );
}
