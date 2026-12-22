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

impl DeviceControl for FakePersistentControl {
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
    fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
        self.rng.fill_random(dest).is_ok()
    }
    fn sec2_claim_mode(&self) -> bool {
        self.claim_mode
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
    let mut dev = LiveSec2Session::new(uid, dflags, timeout_s, None, frag_max);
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
    let mut dev = LiveSec2Session::new(uid, dflags, timeout_s, None, frag_max);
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
    let mut dev_after = LiveSec2Session::new(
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
    let aes = od_device::control::SoftwareAes128;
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
            od_device::control::SoftwareAes128.encrypt_block(key, block);
        }
    }

    struct TcpSec2Control {
        display: DisplayConfiguration,
        stored: Vec<u8>,
        uid: [u8; 8],
        rng: DeterministicRng,
        aes: CountingAes,
    }
    impl DeviceControl for TcpSec2Control {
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
        fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
            self.rng.fill_random(dest).is_ok()
        }
        fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
            &self.aes
        }
        fn sec2_uid(&self) -> [u8; 8] {
            self.uid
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
        &od_device::control::SoftwareAes128,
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
