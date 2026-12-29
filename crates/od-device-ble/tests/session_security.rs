//! Integration traces for OD-178:
//! - Protected (`V1`) pipelined `begin_frame` staging and post-`begin_frame`
//!   `ConnectionSecurity::handle_ingress` replay with sealed SACK egress.
//! - Mid-`begin_frame` disconnect/timeout teardown and security/upload cleanup.

use core::cell::RefCell;
use core::future::Future;
use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
use od_crypto_rust::handshake::{V1AuthClient, V1SessionState};
use od_crypto_rust::{RandomSource, RustCryptoBackend, SoftwareAes128};
use od_device::command_dispatch::PreparedReply;
use od_device::control::{BoardCrypto, DeviceControl, DeviceIdentConfig};
use od_device::security::{
    ConnectionIngress, ConnectionSecurity, DeviceSecurityConfig, ReplyProtection,
};
use od_device::{DevicePacket, DisplayConfiguration, SharedDevice, MAX_DEVICE_REPLY_LEN};
use od_device_ble::staged_rx::{StagedPipeRx, StagedRxAction};
use od_proto::crypto::KeySlot;
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;

fn block_on<F: Future>(fut: F) -> F::Output {
    const VTABLE: RawWakerVTable =
        RawWakerVTable::new(|d| RawWaker::new(d, &VTABLE), |_| {}, |_| {}, |_| {});
    let waker = unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) };
    let mut cx = Context::from_waker(&waker);
    let mut fut = core::pin::pin!(fut);
    loop {
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

struct SeqRng(u8);
impl RandomSource for SeqRng {
    type Error = ();
    fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), ()> {
        for b in dest.iter_mut() {
            self.0 = self.0.wrapping_add(1);
            *b = self.0;
        }
        Ok(())
    }
}

struct TestCrypto {
    rng: u8,
}

impl BoardCrypto for TestCrypto {
    fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
        for b in dest.iter_mut() {
            self.rng = self.rng.wrapping_add(1);
            *b = self.rng;
        }
        true
    }
    fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
        &od_crypto_rust::SoftwareAes128
    }
    fn p256_engine(&self) -> &dyn od_device::control::P256Provider {
        &od_crypto_rust::sec2::ecdh::SoftwareP256
    }
}

struct TestControl {
    crypto: TestCrypto,
    ident: DeviceIdentConfig,
}

impl DeviceControl for TestControl {
    type Crypto = TestCrypto;

    fn board_crypto(&self) -> &Self::Crypto {
        &self.crypto
    }

    fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
        &mut self.crypto
    }

    fn ident(&self) -> DeviceIdentConfig {
        self.ident
    }

    fn current_config(&self) -> &[u8] {
        &[]
    }

    async fn commit_config(
        &mut self,
        _blob: &[u8],
    ) -> Result<(), od_device::control::ControlCommitError> {
        Ok(())
    }

    fn reboot(&mut self) -> ! {
        unreachable!("test does not reboot")
    }
}

fn make_v1_security_config(key: [u8; 16]) -> DeviceSecurityConfig {
    DeviceSecurityConfig {
        encryption_enabled: true,
        encryption_key: key,
        session_timeout_seconds: 300,
        flags: 0,
        reset_pin: 0xFF,
    }
}

/// Complete a real v1 challenge-response handshake (`0x0050`) between `V1AuthClient`
/// and `ConnectionSecurity::handle_ingress`, returning the client's `V1SessionState`.
fn authenticate_v1_session(
    sec: &mut ConnectionSecurity,
    ctrl: &mut TestControl,
    cli_backend: &mut RustCryptoBackend<SeqRng, 4>,
    master_key: [u8; 16],
) -> V1SessionState {
    let mut scratch = [0u8; 256];
    let mut plain_out = [0u8; 256];
    let mut auth_client = V1AuthClient::new(master_key);

    // Step 1: Request challenge (`0x0050`).
    let mut req1 = [0u8; 8];
    let req1_len = V1AuthClient::encode_challenge_request(&mut req1).unwrap();
    let mut challenge_reply = heapless::Vec::<u8, 64>::new();
    let res1 = block_on(sec.handle_ingress(
        &req1[..req1_len],
        1000,
        false,
        ctrl,
        &mut scratch,
        &mut plain_out,
        async |frag| -> Result<(), ()> {
            challenge_reply.extend_from_slice(frag).map_err(|_| ())?;
            Ok(())
        },
    ))
    .expect("challenge request succeeds");
    assert!(matches!(res1, ConnectionIngress::Consumed));

    // Step 2: Client computes response and sends verify request.
    let mut req2 = [0u8; 64];
    let req2_len = auth_client
        .handle_challenge(cli_backend, &challenge_reply, &mut req2)
        .expect("client handles challenge");

    let mut verify_reply = heapless::Vec::<u8, 64>::new();
    let res2 = block_on(sec.handle_ingress(
        &req2[..req2_len],
        1010,
        false,
        ctrl,
        &mut scratch,
        &mut plain_out,
        async |frag| -> Result<(), ()> {
            verify_reply.extend_from_slice(frag).map_err(|_| ())?;
            Ok(())
        },
    ))
    .expect("verify succeeds");
    assert!(matches!(res2, ConnectionIngress::Consumed));

    let session = auth_client
        .verify_proof::<()>(&verify_reply)
        .expect("client verifies server proof");
    cli_backend
        .set_key::<()>(KeySlot(0), session.session_key)
        .unwrap();
    cli_backend
        .set_key::<()>(KeySlot(1), session.session_key)
        .unwrap();
    session
}

#[test]
fn od178_v1_protected_pipelined_begin_frame_parks_and_replays_through_security() {
    let master_key = [0x42u8; 16];
    let display = DisplayConfiguration {
        width: 16,
        height: 8,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: false,
    };
    let mut ctrl = TestControl {
        crypto: TestCrypto { rng: 7 },
        ident: DeviceIdentConfig {
            display,
            target: FirmwareTarget::Nrf52840,
            panel_ic_type: 0x0027,
            board: Some("xiao-nrf52"),
        },
    };
    let mut sec = ConnectionSecurity::new(make_v1_security_config(master_key));
    let mut cli_backend: RustCryptoBackend<SeqRng, 4> = RustCryptoBackend::new(SeqRng(0x80));
    let mut cli_session =
        authenticate_v1_session(&mut sec, &mut ctrl, &mut cli_backend, master_key);

    let device = RefCell::new(SharedDevice::<16>::new(display).unwrap());
    let generation = {
        let mut dev = device.borrow_mut();
        let _ = dev.set_pipe_limits(od_device::PIPE_BLE_LIMITS);
        dev.connect().unwrap()
    };

    // Build PipeTransfer START and seal it under v1.
    let mut pt = od_proto::pipe::PipeTransfer::new();
    let mut start_plain = [0u8; 64];
    let start_len = pt
        .start(
            od_proto::pipe::PipeStartConfig {
                flags: 0,
                req_window: 8,
                req_ack_every: 1,
                client_max_frame: 16,
                total_size: 16,
                partial: None,
            },
            &mut start_plain,
        )
        .unwrap();
    let start_op = u16::from_be_bytes([start_plain[0], start_plain[1]]);
    let mut start_wrapped = [0u8; 128];
    let start_wrapped_len = cli_session
        .seal_command(
            &mut cli_backend,
            start_op,
            &start_plain[2..start_len],
            &mut start_wrapped,
        )
        .expect("seal v1 START");

    // Ingress START through ConnectionSecurity::handle_ingress.
    let mut scratch = [0u8; 256];
    let mut plain_out = [0u8; 256];
    let start_protection = {
        let ingress = block_on(sec.handle_ingress(
            &start_wrapped[..start_wrapped_len],
            1020,
            false,
            &mut ctrl,
            &mut scratch,
            &mut plain_out,
            async |_| -> Result<(), ()> { Ok(()) },
        ))
        .expect("v1 start ingress succeeds");
        match ingress {
            ConnectionIngress::Forward { slice, protection } => {
                assert!(protection.is_protected());
                assert_eq!(
                    protection,
                    ReplyProtection::V1(wire::CMD_PIPE_WRITE_START as u16)
                );
                let sreply = device.borrow_mut().on_request(generation, slice).unwrap();
                assert!(sreply.begin_frame_pending);
                assert!(device.borrow().is_upload_active());
                pt.handle_frame(sreply.response()).unwrap();
                protection
            }
            _ => panic!("expected Forward for v1 START"),
        }
    };

    // Now `begin_frame()` is active. Client pipelines v1-sealed CMD_PIPE_WRITE_DATA (seq 0).
    let mut data_plain = [0u8; 64];
    let (_, data_len) = pt.next_data_frame(&[0x55; 8], &mut data_plain).unwrap();
    let data_op = u16::from_be_bytes([data_plain[0], data_plain[1]]);
    let mut data_wrapped = [0u8; 128];
    let data_wrapped_len = cli_session
        .seal_command(
            &mut cli_backend,
            data_op,
            &data_plain[2..data_len],
            &mut data_wrapped,
        )
        .expect("seal v1 DATA");

    let mut stage_buf = [0xAAu8; 512];
    let mut sack_buf = [0xEEu8; MAX_DEVICE_REPLY_LEN];
    let mut staged_rx = StagedPipeRx::new(&mut stage_buf, Some(1), start_protection);
    assert!(staged_rx.can_rx());

    // During `begin_frame()`, StagedPipeRx MUST park the v1-wrapped frame without
    // emitting any unsealed SACK or mutating stage_buf.
    let wrapped_pkt = DevicePacket::copy_from(&data_wrapped[..data_wrapped_len]).unwrap();
    assert_eq!(
        staged_rx.record_packet(wrapped_pkt, &mut sack_buf),
        StagedRxAction::Parked
    );
    assert!(!staged_rx.can_rx());
    assert_eq!(sack_buf, [0xEEu8; MAX_DEVICE_REPLY_LEN]);
    let mut cursor = 0usize;
    assert_eq!(staged_rx.next_frame(&mut cursor), None);

    // After `begin_frame()` completes, the parked frame replays through `ConnectionSecurity::handle_ingress`,
    // is dispatched to `SharedDevice`, and its SACK reply is sealed via `seal_prepared_reply`.
    let parked = staged_rx.take_parked().expect("v1 frame parked for replay");
    let mut sealed_buf = [0u8; 288];
    let sealed_len = {
        let ingress = block_on(sec.handle_ingress(
            parked.as_slice(),
            1030,
            true,
            &mut ctrl,
            &mut scratch,
            &mut plain_out,
            async |_| -> Result<(), ()> { Ok(()) },
        ))
        .expect("replayed v1 DATA ingress succeeds");
        match ingress {
            ConnectionIngress::Forward { slice, protection } => {
                assert!(protection.is_protected());
                let dreply = device.borrow_mut().on_request(generation, slice).unwrap();
                assert!(dreply.is_ack());
                assert!(!dreply.response().is_empty());
                let sealed = sec
                    .seal_prepared_reply(
                        &SoftwareAes128,
                        protection,
                        PreparedReply::new(dreply.response()),
                        1030,
                        &mut sealed_buf,
                    )
                    .expect("v1 SACK reply seals cleanly");
                sealed.len()
            }
            _ => panic!("expected Forward for replayed v1 DATA"),
        }
    };

    // Verify the outbound SACK is v1-sealed (not 7-byte plaintext) and opens cleanly on the client!
    assert!(sealed_len > 31);
    let mut unwrapped_sack = [0u8; 64];
    let (resp_op, unwrapped_len) = cli_session
        .open_response(
            &mut cli_backend,
            &sealed_buf[..sealed_len],
            &mut unwrapped_sack,
        )
        .expect("client decrypts sealed v1 SACK");
    assert_eq!(resp_op, wire::CMD_PIPE_WRITE_DATA as u16);
    assert_eq!(unwrapped_sack[0], wire::RESP_ACK as u8);
    assert_eq!(unwrapped_sack[1], wire::CMD_PIPE_WRITE_DATA as u8);
    pt.handle_frame(&unwrapped_sack[..unwrapped_len])
        .expect("PipeTransfer accepts decrypted SACK");

    // Simulate mid-session disconnect teardown: `sec.on_disconnect()` wipes auth state so
    // any subsequent v1-wrapped frame is rejected (AuthRequired, never Forward).
    sec.on_disconnect();
    let mut data_plain2 = [0u8; 64];
    let (_, data_len2) = pt.next_data_frame(&[0x66; 8], &mut data_plain2).unwrap();
    let mut data_wrapped2 = [0u8; 128];
    let data_wrapped2_len = cli_session
        .seal_command(
            &mut cli_backend,
            data_op,
            &data_plain2[2..data_len2],
            &mut data_wrapped2,
        )
        .expect("seal second v1 DATA");
    let mut post_disc_reply = heapless::Vec::<u8, 64>::new();
    let post_disc = block_on(sec.handle_ingress(
        &data_wrapped2[..data_wrapped2_len],
        1040,
        false,
        &mut ctrl,
        &mut scratch,
        &mut plain_out,
        async |frag| -> Result<(), ()> {
            post_disc_reply.extend_from_slice(frag).map_err(|_| ())?;
            Ok(())
        },
    ))
    .expect("post-disconnect rejection returns cleanly");
    assert!(matches!(post_disc, ConnectionIngress::Consumed));
    assert_eq!(
        post_disc_reply.as_slice(),
        &[
            0x00,
            wire::CMD_PIPE_WRITE_DATA as u8,
            wire::RESP_AUTH_REQUIRED as u8
        ]
    );
}

#[cfg(feature = "sec2-ecdh")]
#[test]
fn g22_ble_sec2_disconnect_retires_pending_auth_and_rotate() {
    use od_crypto_rust::ccm_seal_in_place;
    use od_crypto_rust::handshake::{
        decode_sec2_key_empty_ack, decode_sec2_key_rotate_reply, encode_sec2_fragments,
        encode_sec2_key_rotate_confirm_req, encode_sec2_key_rotate_req, HandshakeError,
        Sec2AuthClient, Sec2Reassembler, D2H_KEY_SLOT,
    };
    use od_crypto_rust::sec2::ecdh::EphemeralKeyPair;
    use od_proto::config::FlexBuilder;
    use od_proto::crypto::{open_sec2_record, seal_sec2_h2d_with};
    use od_proto::generated::tlv_schema::SecurityConfig;

    let master_key = [0x5Au8; 16];
    let uid = [0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0];
    let frag_max = 100usize;

    // Build a valid claimed Flex config blob so `handle_key_command` recognizes the locked device.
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

    struct Sec2BleCrypto {
        rng: u8,
        uid: [u8; 8],
    }
    impl BoardCrypto for Sec2BleCrypto {
        fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
            for b in dest.iter_mut() {
                self.rng = self.rng.wrapping_add(13);
                *b = self.rng;
            }
            true
        }
        fn sec2_uid(&self) -> [u8; 8] {
            self.uid
        }
        fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
            &od_crypto_rust::SoftwareAes128
        }
        fn p256_engine(&self) -> &dyn od_device::control::P256Provider {
            &od_crypto_rust::sec2::ecdh::SoftwareP256
        }
    }

    struct Sec2BleControl {
        crypto: Sec2BleCrypto,
        ident: DeviceIdentConfig,
        cfg: [u8; 128],
        cfg_len: usize,
    }
    impl DeviceControl for Sec2BleControl {
        type Crypto = Sec2BleCrypto;
        fn board_crypto(&self) -> &Self::Crypto {
            &self.crypto
        }
        fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
            &mut self.crypto
        }
        fn ident(&self) -> DeviceIdentConfig {
            self.ident
        }
        fn current_config(&self) -> &[u8] {
            &self.cfg[..self.cfg_len]
        }
        async fn commit_config(
            &mut self,
            blob: &[u8],
        ) -> Result<(), od_device::control::ControlCommitError> {
            self.cfg[..blob.len()].copy_from_slice(blob);
            self.cfg_len = blob.len();
            Ok(())
        }
        fn reboot(&mut self) -> ! {
            unreachable!("test does not reboot")
        }
    }

    let display = DisplayConfiguration {
        width: 16,
        height: 8,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: false,
    };
    let mut ctrl = Sec2BleControl {
        crypto: Sec2BleCrypto { rng: 11, uid },
        ident: DeviceIdentConfig {
            display,
            target: FirmwareTarget::Nrf52840,
            panel_ic_type: 0x0027,
            board: Some("xiao-nrf52"),
        },
        cfg: cfg_buf,
        cfg_len,
    };
    let mut sec = ConnectionSecurity::new_from_control(&ctrl, frag_max);
    let mut scratch = [0u8; 256];
    let mut plain_out = [0u8; 256];

    // Helper: send a SEC2 handshake message (fragmented) through BLE's ConnectionSecurity::handle_ingress.
    let send_sec2 = |sec: &mut ConnectionSecurity,
                     ctrl: &mut Sec2BleControl,
                     scratch: &mut [u8; 256],
                     plain_out: &mut [u8; 256],
                     sub_op: u8,
                     body: &[u8],
                     t_ms: u64|
     -> Vec<Vec<u8>> {
        let mut frags: Vec<Vec<u8>> = Vec::new();
        encode_sec2_fragments(wire::CMD_SEC_AUTH as u8, sub_op, body, frag_max, |f| {
            frags.push(f.to_vec());
            Ok::<(), ()>(())
        })
        .unwrap();
        let mut replies: Vec<Vec<u8>> = Vec::new();
        for f in frags {
            let res = block_on(sec.handle_ingress(
                &f,
                t_ms,
                false,
                ctrl,
                scratch,
                plain_out,
                async |r| -> Result<(), ()> {
                    replies.push(r.to_vec());
                    Ok(())
                },
            ))
            .unwrap();
            assert!(matches!(res, ConnectionIngress::Consumed));
        }
        replies
    };

    // 1. Begin a real P-256 SEC2 AUTH_HELLO handshake on the BLE session.
    let mut cli_rng = SeqRng(0x31);
    let kp1 = EphemeralKeyPair::generate(&mut cli_rng).unwrap();
    let mut nc1 = [0u8; 16];
    cli_rng.fill_random(&mut nc1).unwrap();
    let mut cli1 = Sec2AuthClient::new(uid, &master_key, kp1.public_xy(), nc1);
    let mut buf = [0u8; 128];
    let hello1_len = cli1.encode_hello_body(frag_max as u8, &mut buf).unwrap();
    let hello1_replies = send_sec2(
        &mut sec,
        &mut ctrl,
        &mut scratch,
        &mut plain_out,
        wire::OD_SEC2_AUTH_HELLO as u8,
        &buf[..hello1_len],
        1000,
    );
    let mut rx1 = Sec2Reassembler::new();
    let mut hello1_body = Vec::new();
    for r in &hello1_replies {
        if let Some(m) = rx1.push(r).unwrap() {
            hello1_body = m.body.to_vec();
        }
    }
    assert!(!hello1_body.is_empty());
    assert!(sec.has_pending_sec2_auth());
    assert!(sec.is_session_busy(1000));

    // Client computes the valid AUTH_FINISH tag_c for handshake 1.
    let finish1_len = cli1
        .handle_hello_reply(&hello1_body, |peer| kp1.agree(peer), &mut buf)
        .unwrap();
    let finish1_body = buf[..finish1_len].to_vec();

    // 2. BLE disconnects mid-handshake!
    sec.on_disconnect();
    assert!(!sec.has_pending_sec2_auth());
    assert!(!sec.is_sec2_active());
    assert!(!sec.is_authenticated(1010));
    assert!(!sec.is_session_busy(1010));

    // 3. Reconnect: attempting to replay/finish the stale AUTH_FINISH must be rejected with
    // exact wire NACK [0xFF, 0x56, 0x02] (RESP_NACK, CMD_SEC_AUTH, OD_SEC_ERR_BAD_STATE).
    let stale_replies = send_sec2(
        &mut sec,
        &mut ctrl,
        &mut scratch,
        &mut plain_out,
        wire::OD_SEC2_AUTH_FINISH as u8,
        &finish1_body,
        1020,
    );
    assert_eq!(stale_replies, vec![vec![0xFF, 0x56, 0x02]]);
    assert!(!sec.is_sec2_active());
    assert!(!sec.is_authenticated(1020));
    assert!(!sec.has_pending_sec2_auth());

    // 4. Fresh AUTH_HELLO + AUTH_FINISH on the retained BLE ConnectionSecurity succeeds.
    let kp2 = EphemeralKeyPair::generate(&mut cli_rng).unwrap();
    let mut nc2 = [0u8; 16];
    cli_rng.fill_random(&mut nc2).unwrap();
    let mut cli2 = Sec2AuthClient::new(uid, &master_key, kp2.public_xy(), nc2);
    let hello2_len = cli2.encode_hello_body(frag_max as u8, &mut buf).unwrap();
    let hello2_replies = send_sec2(
        &mut sec,
        &mut ctrl,
        &mut scratch,
        &mut plain_out,
        wire::OD_SEC2_AUTH_HELLO as u8,
        &buf[..hello2_len],
        1030,
    );
    let mut rx2 = Sec2Reassembler::new();
    let mut hello2_body = Vec::new();
    for r in &hello2_replies {
        if let Some(m) = rx2.push(r).unwrap() {
            hello2_body = m.body.to_vec();
        }
    }
    let finish2_len = cli2
        .handle_hello_reply(&hello2_body, |peer| kp2.agree(peer), &mut buf)
        .unwrap();
    let finish2_replies = send_sec2(
        &mut sec,
        &mut ctrl,
        &mut scratch,
        &mut plain_out,
        wire::OD_SEC2_AUTH_FINISH as u8,
        &buf[..finish2_len],
        1040,
    );
    let mut rx2f = Sec2Reassembler::new();
    let mut finish2_body = Vec::new();
    for r in &finish2_replies {
        if let Some(m) = rx2f.push(r).unwrap() {
            finish2_body = m.body.to_vec();
        }
    }
    let auth2 = cli2.handle_finish_reply::<()>(&finish2_body).unwrap();
    assert!(sec.is_sec2_active());
    assert!(sec.is_authenticated(1040));

    // 5. Stage a KEY_ROTATE candidate inside the active session, then disconnect mid-rotation.
    let mut cli_backend: RustCryptoBackend<SeqRng, 4> = RustCryptoBackend::new(SeqRng(0x99));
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
    let mut rotate_replies: Vec<Vec<u8>> = Vec::new();
    let res = block_on(sec.handle_ingress(
        &sealed_req[..sealed_len],
        1050,
        false,
        &mut ctrl,
        &mut scratch,
        &mut plain_out,
        async |r| -> Result<(), ()> {
            rotate_replies.push(r.to_vec());
            Ok(())
        },
    ))
    .unwrap();
    assert!(matches!(res, ConnectionIngress::Consumed));
    assert_eq!(rotate_replies.len(), 1);
    let mut rot_plain = [0u8; 64];
    let rot_len = open_sec2_record(
        &mut cli_backend,
        D2H_KEY_SLOT,
        &rotate_replies[0],
        &mut rot_plain,
        &mut rx_ctr,
    )
    .unwrap();
    let k_new = decode_sec2_key_rotate_reply(&rot_plain[..rot_len]).unwrap();
    assert!(sec.has_pending_sec2_rotate());

    // Disconnect mid-rotation: staged k_new must be cleared and zeroized.
    sec.on_disconnect();
    assert!(!sec.has_pending_sec2_rotate());
    assert!(!sec.is_sec2_active());

    // Re-authenticate on a third session and prove the stale KEY_ROTATE_CONFIRM is rejected
    // with OD_SEC_ERR_BAD_STATE (0x02).
    let kp3 = EphemeralKeyPair::generate(&mut cli_rng).unwrap();
    let mut nc3 = [0u8; 16];
    cli_rng.fill_random(&mut nc3).unwrap();
    let mut cli3 = Sec2AuthClient::new(uid, &master_key, kp3.public_xy(), nc3);
    let hello3_len = cli3.encode_hello_body(frag_max as u8, &mut buf).unwrap();
    let hello3_replies = send_sec2(
        &mut sec,
        &mut ctrl,
        &mut scratch,
        &mut plain_out,
        wire::OD_SEC2_AUTH_HELLO as u8,
        &buf[..hello3_len],
        1060,
    );
    let mut rx3 = Sec2Reassembler::new();
    let mut hello3_body = Vec::new();
    for r in &hello3_replies {
        if let Some(m) = rx3.push(r).unwrap() {
            hello3_body = m.body.to_vec();
        }
    }
    let finish3_len = cli3
        .handle_hello_reply(&hello3_body, |peer| kp3.agree(peer), &mut buf)
        .unwrap();
    let finish3_replies = send_sec2(
        &mut sec,
        &mut ctrl,
        &mut scratch,
        &mut plain_out,
        wire::OD_SEC2_AUTH_FINISH as u8,
        &buf[..finish3_len],
        1070,
    );
    let mut rx3f = Sec2Reassembler::new();
    let mut finish3_body = Vec::new();
    for r in &finish3_replies {
        if let Some(m) = rx3f.push(r).unwrap() {
            finish3_body = m.body.to_vec();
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
    let mut confirm_replies: Vec<Vec<u8>> = Vec::new();
    let res = block_on(sec.handle_ingress(
        &sealed_req[..sealed_len],
        1080,
        false,
        &mut ctrl,
        &mut scratch,
        &mut plain_out,
        async |r| -> Result<(), ()> {
            confirm_replies.push(r.to_vec());
            Ok(())
        },
    ))
    .unwrap();
    assert!(matches!(res, ConnectionIngress::Consumed));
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
