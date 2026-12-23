//! End-to-end `ConnectionSecurity` provider-routing integration tests (`OD-193`).
//!
//! Verifies that every production security path in `ConnectionSecurity` —
//! v1 `0x0050` Step 1/Step 2, v1 sealed command ingress & reply egress,
//! `new_with_sec2_params_and_engine` connect-time `K_ext` derivation,
//! SEC2 `0x0055` claiming, SEC2 `0x0056` authentication, and SEC2 SECTION 10
//! record unwrapping/sealing — executes exclusively through the board's
//! injected `BlockCipher128` and `P256Provider` trait objects.

use core::cell::Cell;
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

use od_crypto_rust::handshake::{V1AuthClient, H2D_KEY_SLOT};
use od_crypto_rust::sec2::ecdh::{EcdhError, P256Provider, SoftwareP256};
use od_crypto_rust::{BlockCipher128, RandomSource, RustCryptoBackend, SoftwareAes128};
use od_device::control::{BoardCrypto, ControlCommitError, DeviceControl, DeviceIdentConfig};
use od_device::security::{
    build_claimed_security_config, ConnectionIngress, ConnectionSecurity, DeviceSecurityConfig,
    ReplyProtection,
};
use od_device::DisplayConfiguration;
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;

fn block_on<F: Future>(mut fut: F) -> F::Output {
    unsafe fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(core::ptr::null(), &VTABLE)
    }
    unsafe fn noop(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
    let waker = unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) };
    let mut cx = Context::from_waker(&waker);
    let mut fut = unsafe { Pin::new_unchecked(&mut fut) };
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(out) => out,
        Poll::Pending => panic!("synchronous test future returned Poll::Pending"),
    }
}

struct CountingAes {
    blocks: Cell<usize>,
}

impl CountingAes {
    const fn new() -> Self {
        Self {
            blocks: Cell::new(0),
        }
    }

    fn count(&self) -> usize {
        self.blocks.get()
    }
}

impl BlockCipher128 for CountingAes {
    fn encrypt_block(&self, key: &[u8; 16], block: &mut [u8; 16]) {
        self.blocks.set(self.blocks.get() + 1);
        SoftwareAes128.encrypt_block(key, block);
    }
}

struct CountingP256 {
    validates: Cell<usize>,
    pubs: Cell<usize>,
    agrees: Cell<usize>,
}

impl CountingP256 {
    const fn new() -> Self {
        Self {
            validates: Cell::new(0),
            pubs: Cell::new(0),
            agrees: Cell::new(0),
        }
    }
}

impl P256Provider for CountingP256 {
    fn is_valid_point(&self, pub_xy: &[u8; 64]) -> bool {
        self.validates.set(self.validates.get() + 1);
        SoftwareP256.is_valid_point(pub_xy)
    }

    fn public_from_scalar(&self, scalar: &[u8; 32]) -> Result<[u8; 64], EcdhError> {
        self.pubs.set(self.pubs.get() + 1);
        SoftwareP256.public_from_scalar(scalar)
    }

    fn agree_with_scalar(
        &self,
        scalar: &[u8; 32],
        peer_xy: &[u8; 64],
    ) -> Result<[u8; 32], EcdhError> {
        self.agrees.set(self.agrees.get() + 1);
        SoftwareP256.agree_with_scalar(scalar, peer_xy)
    }
}

struct DetRng(u8);

impl RandomSource for DetRng {
    type Error = ();

    fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), ()> {
        for b in dest.iter_mut() {
            self.0 = self.0.wrapping_add(17).wrapping_mul(3);
            *b = self.0 ^ 0x5A;
        }
        Ok(())
    }
}

struct CountingBoardCrypto<'a> {
    aes: &'a CountingAes,
    p256: &'a CountingP256,
    uid: [u8; 8],
    claim_mode: bool,
    rng_seed: u8,
}

impl BoardCrypto for CountingBoardCrypto<'_> {
    fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
        for b in dest.iter_mut() {
            self.rng_seed = self.rng_seed.wrapping_add(29);
            *b = self.rng_seed ^ 0xA5;
        }
        if dest.len() == 32 && dest.iter().all(|&b| b == 0) {
            dest[31] = 1;
        }
        true
    }

    fn aes_engine(&self) -> &dyn BlockCipher128 {
        self.aes
    }

    fn p256_engine(&self) -> &dyn P256Provider {
        self.p256
    }

    fn sec2_uid(&self) -> [u8; 8] {
        self.uid
    }

    fn sec2_claim_mode(&self) -> bool {
        self.claim_mode
    }

    fn sec2_claim_window_s(&self) -> u16 {
        if self.claim_mode {
            120
        } else {
            0
        }
    }

    fn consume_sec2_claim_mode(&mut self) {
        self.claim_mode = false;
    }
}

struct TestControl<'a> {
    crypto: CountingBoardCrypto<'a>,
    config: Vec<u8>,
}

impl<'a> DeviceControl for TestControl<'a> {
    type Crypto = CountingBoardCrypto<'a>;

    fn board_crypto(&self) -> &Self::Crypto {
        &self.crypto
    }

    fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
        &mut self.crypto
    }

    fn ident(&self) -> DeviceIdentConfig {
        DeviceIdentConfig {
            display: DisplayConfiguration {
                width: 200,
                height: 200,
                color_scheme: 0,
                supports_partial: false,
            },
            target: FirmwareTarget::Nrf52840,
            panel_ic_type: 0,
            board: Some("test-od193"),
        }
    }

    fn current_config(&self) -> &[u8] {
        &self.config
    }

    async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ControlCommitError> {
        self.config.clear();
        self.config.extend_from_slice(blob);
        Ok(())
    }

    fn reboot(&mut self) -> ! {
        panic!("unexpected reboot in test")
    }
}

#[test]
fn od193_connection_security_v1_handshake_and_records_route_through_counting_aes() {
    let aes = CountingAes::new();
    let p256 = CountingP256::new();
    let master_key = [0x3Cu8; 16];
    let uid = [0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80];

    let mut cfg_buf = [0u8; 256];
    let blob = build_claimed_security_config(&master_key, 120, &[], &mut cfg_buf)
        .expect("build locked security config")
        .to_vec();
    let sec_cfg = DeviceSecurityConfig::from_blob(&blob);
    assert!(sec_cfg.is_locked());
    let v1_key = sec_cfg.encryption_key;

    // DeviceSecurityConfig::from_blob derives K_v1_at_rest on SEC2 blobs via SoftwareAes128 on host;
    // verify our device-side ConnectionSecurity routes 100% of runtime AES blocks through `aes`.
    let mut control = TestControl {
        crypto: CountingBoardCrypto {
            aes: &aes,
            p256: &p256,
            uid,
            claim_mode: false,
            rng_seed: 7,
        },
        config: blob,
    };

    let mut sec = ConnectionSecurity::new(sec_cfg);
    assert_eq!(aes.count(), 0);

    // 0. Unauthenticated protected command (CMD_DIRECT_WRITE_START = 0x0070) must be rejected with 0xFE.
    let mut replies: Vec<Vec<u8>> = Vec::new();
    let mut scratch = [0u8; 512];
    let mut plain_out = [0u8; 256];
    let unauth_res = block_on(sec.handle_ingress(
        &[0x00, 0x70],
        1_000,
        false,
        &mut control,
        &mut scratch,
        &mut plain_out,
        async |pkt: &[u8]| {
            replies.push(pkt.to_vec());
            Ok::<(), ()>(())
        },
    ))
    .unwrap();
    assert!(matches!(unauth_res, ConnectionIngress::Consumed));
    assert_eq!(replies, vec![vec![0x00, 0x70, 0xFE]]);
    assert_eq!(aes.count(), 0);

    // 1. v1 Step 1 (`0x0050` empty challenge request) issues 23-byte challenge without AES.
    replies.clear();
    let mut step1_req = [0u8; 2];
    let n1 = V1AuthClient::encode_challenge_request(&mut step1_req).unwrap();
    let step1_res = block_on(sec.handle_ingress(
        &step1_req[..n1],
        1_100,
        false,
        &mut control,
        &mut scratch,
        &mut plain_out,
        async |pkt: &[u8]| {
            replies.push(pkt.to_vec());
            Ok::<(), ()>(())
        },
    ))
    .unwrap();
    assert!(matches!(step1_res, ConnectionIngress::Consumed));
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].len(), 23);
    assert_eq!(
        replies[0][0..3],
        [0x00, 0x50, wire::AUTH_STATUS_CHALLENGE as u8]
    );
    assert_eq!(aes.count(), 0);

    // 2. v1 Step 2 (`0x0050` challenge response) authenticates and increments `CountingAes`.
    let mut host_cli = V1AuthClient::new(v1_key);
    let mut step2_req = [0u8; 34];
    let n2 = host_cli
        .handle_challenge_with_nonce::<()>([0x77u8; 16], &replies[0], &mut step2_req)
        .unwrap();
    replies.clear();
    let step2_res = block_on(sec.handle_ingress(
        &step2_req[..n2],
        1_200,
        false,
        &mut control,
        &mut scratch,
        &mut plain_out,
        async |pkt: &[u8]| {
            replies.push(pkt.to_vec());
            Ok::<(), ()>(())
        },
    ))
    .unwrap();
    assert!(matches!(step2_res, ConnectionIngress::Consumed));
    assert!(sec.is_authenticated(1_200));
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].len(), 19);
    assert_eq!(
        replies[0][0..3],
        [0x00, 0x50, wire::AUTH_STATUS_SUCCESS as u8]
    );
    let blocks_after_step2 = aes.count();
    assert!(
        blocks_after_step2 >= 8,
        "v1 Step 2 KDF + proof must execute through CountingAes (got {blocks_after_step2})"
    );

    let mut host_sess = host_cli.verify_proof::<()>(&replies[0]).unwrap();
    let mut host_backend = RustCryptoBackend::<_, 4>::new(DetRng(3));
    host_backend
        .set_key::<()>(H2D_KEY_SLOT, host_sess.session_key)
        .unwrap();

    // 3. Sealed v1 command ingress + sealed v1 reply egress increment `CountingAes` and round-trip.
    let mut sealed_cmd = [0u8; 64];
    let cmd_len = host_sess
        .seal_command(
            &mut host_backend,
            wire::CMD_DIRECT_WRITE_START as u16,
            &[0xDE, 0xAD, 0xBE, 0xEF],
            &mut sealed_cmd,
        )
        .unwrap();
    let fwd = block_on(sec.handle_ingress(
        &sealed_cmd[..cmd_len],
        1_300,
        false,
        &mut control,
        &mut scratch,
        &mut plain_out,
        async |_: &[u8]| Ok::<(), ()>(()),
    ))
    .unwrap();
    let (plain_slice, protection) = match fwd {
        ConnectionIngress::Forward { slice, protection } => (slice, protection),
        _ => panic!("expected forwarded decrypted v1 command"),
    };
    assert_eq!(plain_slice, &[0x00, 0x70, 0xDE, 0xAD, 0xBE, 0xEF]);
    assert_eq!(
        protection,
        ReplyProtection::V1(wire::CMD_DIRECT_WRITE_START as u16)
    );
    let blocks_after_unwrap = aes.count();
    assert!(blocks_after_unwrap > blocks_after_step2);

    let mut egress_buf = [0u8; 64];
    let sealed_reply = sec
        .seal_reply(
            control.board_crypto().aes_engine(),
            protection,
            &[0x00, 0x70, 0xAA, 0x55],
            1_300,
            &mut egress_buf,
        )
        .expect("seal v1 reply");
    let blocks_after_seal = aes.count();
    assert!(blocks_after_seal > blocks_after_unwrap);

    let mut host_plain = [0u8; 32];
    let (op, plen) = host_sess
        .open_response(&mut host_backend, sealed_reply.as_bytes(), &mut host_plain)
        .unwrap();
    assert_eq!(op, wire::CMD_DIRECT_WRITE_START as u16);
    assert_eq!(&host_plain[..plen], &[0x00, 0x70, 0xAA, 0x55]);
    assert_eq!(p256.pubs.get(), 0);
    assert_eq!(p256.agrees.get(), 0);
}

#[cfg(feature = "sec2-ecdh")]
#[test]
fn od193_connection_security_sec2_claim_auth_and_records_route_through_counting_providers() {
    use od_crypto_rust::handshake::{
        encode_sec2_fragments, Sec2AuthClient, Sec2ClaimClient, Sec2Reassembler,
    };
    use od_crypto_rust::sec2::ecdh::EphemeralKeyPair;
    use od_proto::crypto::{open_sec2_d2h_with, seal_sec2_h2d_with};

    let aes = CountingAes::new();
    let p256 = CountingP256::new();
    let uid = [0xA1, 0xB2, 0xC3, 0xD4, 0xE5, 0xF6, 0x07, 0x18];

    let mut control = TestControl {
        crypto: CountingBoardCrypto {
            aes: &aes,
            p256: &p256,
            uid,
            claim_mode: true,
            rng_seed: 19,
        },
        config: Vec::new(),
    };

    // 1. Unclaimed BLE-style `new_with_sec2_params_and_engine` does not invoke AES on connect.
    let unclaimed_cfg = DeviceSecurityConfig::from_blob(control.current_config());
    let mut sec = ConnectionSecurity::new_with_sec2_params_and_engine(
        control.board_crypto().aes_engine(),
        unclaimed_cfg,
        uid,
        0,
        true,
        100,
    );
    assert_eq!(aes.count(), 0);
    assert_eq!(p256.pubs.get(), 0);

    // Helper feeding host SEC2 body fragments into `sec.handle_ingress` and reassembling reply body.
    let mut rng = DetRng(41);
    let host_claim_kp = EphemeralKeyPair::generate(&mut rng).unwrap();
    let mut claim_cli = Sec2ClaimClient::new(uid, host_claim_kp.public_xy(), [0x51u8; 16]);

    let run_sec2_step = |sec: &mut ConnectionSecurity,
                         control: &mut TestControl<'_>,
                         cmd_lo: u8,
                         sub_op: u8,
                         body: &[u8]|
     -> Vec<u8> {
        let mut frags = Vec::new();
        encode_sec2_fragments(cmd_lo, sub_op, body, 64, |f| {
            frags.push(f.to_vec());
            Ok::<(), ()>(())
        })
        .unwrap();
        let mut reply_frags = Vec::new();
        let mut scratch = [0u8; 512];
        let mut plain_out = [0u8; 256];
        for f in &frags {
            let res = block_on(sec.handle_ingress(
                f,
                2_000,
                false,
                control,
                &mut scratch,
                &mut plain_out,
                async |pkt: &[u8]| {
                    reply_frags.push(pkt.to_vec());
                    Ok::<(), ()>(())
                },
            ))
            .unwrap();
            assert!(matches!(res, ConnectionIngress::Consumed));
        }
        let mut rx = Sec2Reassembler::new();
        let mut out = None;
        for rf in &reply_frags {
            if let Some(msg) = rx.push(rf).unwrap() {
                assert_eq!(msg.cmd_lo, cmd_lo);
                assert_eq!(msg.sub_op, sub_op);
                out = Some(msg.body.to_vec());
            }
        }
        out.expect("complete SEC2 reply")
    };

    // 2. SEC2 `0x0055` Claim: BEGIN -> NONCE -> CONFIRM routes through `CountingAes` + `CountingP256`.
    let mut begin_body = [0u8; 66];
    let bl = claim_cli.encode_begin_body(100, &mut begin_body).unwrap();
    let begin_reply = run_sec2_step(
        &mut sec,
        &mut control,
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_BEGIN as u8,
        &begin_body[..bl],
    );
    assert_eq!(p256.pubs.get(), 1);
    assert_eq!(p256.agrees.get(), 1);
    let aes_after_begin = aes.count();
    assert!(aes_after_begin > 0);

    let mut nonce_body = [0u8; 16];
    let nl = claim_cli
        .handle_begin_reply(
            &begin_reply,
            |qd| host_claim_kp.agree(qd).map_err(|_| ()),
            &mut nonce_body,
        )
        .unwrap();
    let nonce_reply = run_sec2_step(
        &mut sec,
        &mut control,
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_NONCE as u8,
        &nonce_body[..nl],
    );
    let aes_after_nonce = aes.count();
    assert!(aes_after_nonce > aes_after_begin);

    let mut confirm_body = [0u8; 16];
    let (cl, _code) = claim_cli
        .handle_nonce_reply::<()>(&nonce_reply, &mut confirm_body)
        .unwrap();
    let confirm_reply = run_sec2_step(
        &mut sec,
        &mut control,
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_CONFIRM as u8,
        &confirm_body[..cl],
    );
    let claim_out = claim_cli
        .handle_confirm_reply::<()>(&confirm_reply)
        .unwrap();
    assert!(sec.is_sec2_active());
    assert!(sec.is_authenticated(2_000));
    assert!(!control.board_crypto().sec2_claim_mode());
    assert!(!control.current_config().is_empty());

    // 3. Reconnect with `new_with_sec2_params_and_engine` on claimed config:
    //    connect-time `K_ext` derivation must increment `CountingAes` before any frame arrives!
    sec.on_disconnect();
    assert!(!sec.is_sec2_active());
    let claimed_cfg = DeviceSecurityConfig::from_blob(control.current_config());
    assert!(claimed_cfg.is_locked());
    let aes_before_connect = aes.count();
    let mut sec2_conn = ConnectionSecurity::new_with_sec2_params_and_engine(
        control.board_crypto().aes_engine(),
        claimed_cfg,
        uid,
        0,
        false,
        100,
    );
    let aes_after_connect = aes.count();
    assert!(
        aes_after_connect > aes_before_connect,
        "new_with_sec2_params_and_engine must derive K_ext via CountingAes"
    );

    // 4. SEC2 `0x0056` Auth: HELLO -> FINISH increments both `CountingP256` and `CountingAes`.
    let pubs_before_auth = p256.pubs.get();
    let agrees_before_auth = p256.agrees.get();
    let host_auth_kp = EphemeralKeyPair::generate(&mut rng).unwrap();
    let mut auth_cli = Sec2AuthClient::new(
        uid,
        &claim_out.k_new,
        host_auth_kp.public_xy(),
        [0x62u8; 16],
    );
    let mut hello_body = [0u8; 82];
    let hl = auth_cli.encode_hello_body(100, &mut hello_body).unwrap();
    let hello_reply = run_sec2_step(
        &mut sec2_conn,
        &mut control,
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_HELLO as u8,
        &hello_body[..hl],
    );
    assert_eq!(p256.pubs.get(), pubs_before_auth + 1);
    assert_eq!(p256.agrees.get(), agrees_before_auth + 1);
    let aes_after_hello = aes.count();
    assert!(aes_after_hello > aes_after_connect);

    let mut fin_body = [0u8; 16];
    let fl = auth_cli
        .handle_hello_reply(
            &hello_reply,
            |qd| host_auth_kp.agree(qd).map_err(|_| ()),
            &mut fin_body,
        )
        .unwrap();
    let fin_reply = run_sec2_step(
        &mut sec2_conn,
        &mut control,
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_FINISH as u8,
        &fin_body[..fl],
    );
    let auth_out = auth_cli.handle_finish_reply::<()>(&fin_reply).unwrap();
    assert!(sec2_conn.is_sec2_active());
    assert!(sec2_conn.is_authenticated(2_000));

    // 5. SEC2 SECTION 10 sealed H->D command ingress & D->H reply egress increment `CountingAes`.
    let mut host_tx_ctr = 0u32;
    let mut sealed_h2d = [0u8; 64];
    let h2d_len = seal_sec2_h2d_with(
        &[0x00, 0x70, 0x11, 0x22, 0x33],
        &mut sealed_h2d,
        &mut host_tx_ctr,
        |nonce, aad, buf, tag| {
            od_crypto_rust::ccm_seal_in_place(
                &SoftwareAes128,
                &auth_out.session_keys.k_h2d,
                nonce,
                aad,
                buf,
                tag,
            )
        },
    )
    .unwrap();

    let aes_before_record = aes.count();
    let mut scratch = [0u8; 512];
    let mut plain_out = [0u8; 256];
    let fwd = block_on(sec2_conn.handle_ingress(
        &sealed_h2d[..h2d_len],
        2_100,
        false,
        &mut control,
        &mut scratch,
        &mut plain_out,
        async |_: &[u8]| Ok::<(), ()>(()),
    ))
    .unwrap();
    let (plain_slice, protection) = match fwd {
        ConnectionIngress::Forward { slice, protection } => (slice, protection),
        _ => panic!("expected forwarded decrypted SEC2 command"),
    };
    assert_eq!(plain_slice, &[0x00, 0x70, 0x11, 0x22, 0x33]);
    assert_eq!(protection, ReplyProtection::Sec2);
    let aes_after_open = aes.count();
    assert!(aes_after_open > aes_before_record);

    let mut d2h_buf = [0u8; 64];
    let sealed_d2h = sec2_conn
        .seal_reply(
            control.board_crypto().aes_engine(),
            ReplyProtection::Sec2,
            &[0x00, 0x70, 0xFE, 0xED],
            2_100,
            &mut d2h_buf,
        )
        .expect("seal SEC2 reply");
    assert!(aes.count() > aes_after_open);

    let mut host_rx_ctr = 0u32;
    let mut host_plain = [0u8; 32];
    let d2h_plain_len = open_sec2_d2h_with(
        sealed_d2h.as_bytes(),
        &mut host_plain,
        &mut host_rx_ctr,
        |nonce, aad, buf, tag| {
            od_crypto_rust::ccm_open_in_place(
                &SoftwareAes128,
                &auth_out.session_keys.k_d2h,
                nonce,
                aad,
                buf,
                tag,
            )
        },
    )
    .unwrap();
    assert_eq!(&host_plain[..d2h_plain_len], &[0x00, 0x70, 0xFE, 0xED]);
}
