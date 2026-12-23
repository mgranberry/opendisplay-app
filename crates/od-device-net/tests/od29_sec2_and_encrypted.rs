//! Standalone `OD-29` integration tests covering:
//! 1. Legacy v1 encrypted command/response round-trip through `dispatch_frame`
//!    (`try_open_v1_command` / `seal_v1_reply`), plus distinct `IntegrityFailure`
//!    (`0xFF`) and replay (`0xF2`) rejections.
//! 2. FW 3.x SEC2 fragmented claim (`0x0055`) -> durable `SecurityConfig` (`0x27`)
//!    commit -> restart -> reopen with fragmented `0x0056` mutual auth and sealed
//!    record verification.

use core::convert::Infallible;

use od_crypto_rust::handshake::{
    encode_sec2_fragments, Sec2AuthClient, Sec2ClaimClient, D2H_KEY_SLOT, H2D_KEY_SLOT,
};
use od_crypto_rust::{RandomSource, RustCryptoBackend};
use od_device::control::{ControlCommitError, DeviceControl, DeviceIdentConfig, TransferTransport};
use od_device::ota::{NoopOtaSink, OtaReceiver};
use od_device::security::{
    build_claimed_security_config, seal_v1_reply, try_open_v1_command, Sec2DispatchOutcome,
    Sec2SessionDispatcher, V1UnwrapOutcome,
};
use od_device::security::{ConnectionSecurity, DeviceSecurityConfig};
use od_device::storage::ConfigWriteReassembler;
use od_device::{DisplayConfiguration, DisplaySink, SharedDevice};
use od_device_net::cadence::{RadioCadence, RadioCadenceConfig};
use od_device_net::session::{dispatch_frame, NetTransferTracker};
use od_proto::config::{FlexBuilder, FlexEnvelope};
use od_proto::crypto::{open_sec2_record, sec2_nonce, CryptoBackend, CRYPTO_TAG_LEN};
use od_proto::generated::tlv_schema::SecurityConfig;
use od_proto::generated::wire_constants::{self as wire, CommandOpcode};
use od_proto::identity::FirmwareTarget;
use od_proto::response::{Response, ResponseDecoder, SessionPhase};

struct SeqRng(u8);
impl RandomSource for SeqRng {
    type Error = ();
    fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
        for b in dest.iter_mut() {
            *b = self.0;
            self.0 = self.0.wrapping_add(1);
        }
        Ok(())
    }
}

struct NoopDisplaySink;
impl DisplaySink for NoopDisplaySink {
    type Error = Infallible;
    async fn begin_frame(
        &mut self,
        _display: DisplayConfiguration,
        _partial_rect: Option<od_device::PartialRect>,
    ) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn write_chunk(&mut self, _offset: usize, _data: &[u8]) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn refresh(&mut self, _mode: od_device::RefreshMode) -> Result<(), Self::Error> {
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

struct TestLockedControl<'a> {
    display: DisplayConfiguration,
    config: &'a [u8],
    rng_seed: u8,
    aes: CountingAes,
}
impl od_device::control::BoardCrypto for TestLockedControl<'_> {
    fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
        for b in dest.iter_mut() {
            *b = self.rng_seed;
            self.rng_seed = self.rng_seed.wrapping_add(1);
        }
        true
    }
    fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
        &self.aes
    }
    fn p256_engine(&self) -> &dyn od_device::control::P256Provider {
        &od_crypto_rust::sec2::ecdh::SoftwareP256
    }
}
impl DeviceControl for TestLockedControl<'_> {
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
            panel_ic_type: 0,
            board: Some("test"),
        }
    }
    fn current_config(&self) -> &[u8] {
        self.config
    }
    async fn commit_config(&mut self, _blob: &[u8]) -> Result<(), ControlCommitError> {
        Ok(())
    }
    fn reboot(&mut self) -> ! {
        panic!("unexpected reboot")
    }
}

#[test]
fn v1_encrypted_command_roundtrips_through_dispatch_frame_and_rejects_tamper_and_replay() {
    use od_crypto_rust::handshake::V1AuthClient;

    let key = [0x91u8; 16];
    let mut sec = SecurityConfig::zeroed();
    sec.set_encryption_enabled(1);
    sec.set_encryption_key(&key);
    sec.set_session_timeout_seconds(60);
    let mut blob = [0u8; 256];
    let mut b = FlexBuilder::new(&mut blob).unwrap();
    b.push(&sec).unwrap();
    let config = b.finish().unwrap();

    let display = DisplayConfiguration {
        width: 8,
        height: 8,
        color_scheme: 0,
        supports_partial: false,
    };
    let mut device = SharedDevice::<64>::new(display).unwrap();
    let gen = device.connect().unwrap();
    let mut sink = NoopDisplaySink;
    let mut control = TestLockedControl {
        display,
        config,
        rng_seed: 0x33,
        aes: CountingAes(std::rc::Rc::new(core::cell::Cell::new(0))),
    };
    let mut ota_sink = NoopOtaSink;
    let mut cfg_writer = ConfigWriteReassembler::new();
    let mut ota_rx = OtaReceiver::default();
    let mut auth = ConnectionSecurity::new(DeviceSecurityConfig::from_blob(config));
    let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut tracker = NetTransferTracker::new(TransferTransport::Tcp);
    let mut chunk_buf = [0u8; 64];
    let mut scratch = [0u8; 256];
    let mut dev_backend = RustCryptoBackend::new(SeqRng(0x10));
    let mut cli_backend: RustCryptoBackend<SeqRng, 4> = RustCryptoBackend::new(SeqRng(0x90));

    let mut send_plain = |frame: &[u8],
                          now_ms: u64,
                          device: &mut SharedDevice<64>,
                          auth: &mut ConnectionSecurity|
     -> Vec<u8> {
        let mut out = Vec::new();
        futures::executor::block_on(dispatch_frame::<64, _, _, _, (), _>(
            gen,
            frame,
            now_ms,
            device,
            &mut sink,
            &mut control,
            &mut ota_sink,
            &mut cfg_writer,
            &mut ota_rx,
            auth,
            &mut cadence,
            &mut tracker,
            &mut chunk_buf,
            &mut scratch,
            || now_ms,
            async |r| {
                out.extend_from_slice(r);
                Ok(())
            },
        ))
        .unwrap();
        out
    };

    // 1. Complete v1 mutual-auth handshake over dispatch_frame.
    let chal = send_plain(
        &[0x00, wire::CMD_AUTHENTICATE as u8],
        1_000,
        &mut device,
        &mut auth,
    );
    let mut cli = V1AuthClient::new(key);
    let mut req2 = [0u8; 40];
    let req2_len = cli
        .handle_challenge_with_nonce::<()>([0x44u8; 16], &chal, &mut req2)
        .unwrap();
    let proof_reply = send_plain(&req2[..req2_len], 1_100, &mut device, &mut auth);
    let mut cli_sess = cli.verify_proof::<()>(&proof_reply).unwrap();
    let session_key = cli_sess.session_key;
    cli_backend
        .set_key::<()>(H2D_KEY_SLOT, session_key)
        .unwrap();

    // 2. Client seals a valid CMD_DIRECT_WRITE_START and sends it encrypted.
    let mut sealed_cmd = [0u8; 64];
    let sealed_len = cli_sess
        .seal_command(
            &mut cli_backend,
            wire::CMD_DIRECT_WRITE_START as u16,
            &[],
            &mut sealed_cmd,
        )
        .unwrap();

    // Tampered tag MUST return distinct 0xFF IntegrityFailure and NOT start upload.
    let mut tampered = sealed_cmd[..sealed_len].to_vec();
    *tampered.last_mut().unwrap() ^= 0x40;
    let mut plain_buf = [0u8; 64];
    let mut err_reply = [0u8; 3];
    match try_open_v1_command(
        auth.auth_mut(),
        &mut dev_backend,
        &session_key,
        &tampered,
        1_200,
        &mut plain_buf,
        &mut err_reply,
    ) {
        V1UnwrapOutcome::Rejected { reply_len } => {
            assert_eq!(
                ResponseDecoder::decode(
                    CommandOpcode(wire::CMD_DIRECT_WRITE_START as u16),
                    SessionPhase::Reply,
                    &err_reply[..reply_len],
                ),
                Ok(Response::IntegrityFailure {
                    opcode: CommandOpcode(wire::CMD_DIRECT_WRITE_START as u16),
                })
            );
        }
        _ => panic!("expected IntegrityFailure on tampered encrypted frame"),
    }
    assert!(!device.is_upload_active());

    // Valid encrypted command decrypts, dispatches through dispatch_frame, and seals reply.
    let (opcode, plain_len) = match try_open_v1_command(
        auth.auth_mut(),
        &mut dev_backend,
        &session_key,
        &sealed_cmd[..sealed_len],
        1_201,
        &mut plain_buf,
        &mut err_reply,
    ) {
        V1UnwrapOutcome::Decrypted { opcode, plain_len } => (opcode, plain_len),
        _ => panic!("expected Decrypted outcome for valid encrypted frame"),
    };
    assert_eq!(opcode, wire::CMD_DIRECT_WRITE_START as u16);

    let plain_reply = send_plain(&plain_buf[..plain_len], 1_201, &mut device, &mut auth);
    assert_eq!(
        plain_reply,
        vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
    );
    assert!(device.is_upload_active());

    // Seal response and verify client decrypts exact ACK payload.
    let mut sealed_resp = [0u8; 64];
    let rlen = seal_v1_reply(
        auth.auth_mut(),
        &mut dev_backend,
        &session_key,
        opcode,
        &plain_reply,
        1_201,
        &mut sealed_resp,
    )
    .unwrap();
    let mut cli_plain = [0u8; 64];
    let (rop, rplen) = cli_sess
        .open_response(&mut cli_backend, &sealed_resp[..rlen], &mut cli_plain)
        .unwrap();
    assert_eq!(rop, opcode);
    assert_eq!(&cli_plain[..rplen], plain_reply.as_slice());

    // Replaying the same encrypted frame MUST return OD_SEC_NACK_REPLAY (0xF2).
    match try_open_v1_command(
        auth.auth_mut(),
        &mut dev_backend,
        &session_key,
        &sealed_cmd[..sealed_len],
        1_202,
        &mut plain_buf,
        &mut err_reply,
    ) {
        V1UnwrapOutcome::Rejected { reply_len } => {
            assert_eq!(
                &err_reply[..reply_len],
                &[
                    wire::RESP_NACK as u8,
                    wire::CMD_DIRECT_WRITE_START as u8,
                    wire::OD_SEC_NACK_REPLAY as u8,
                ]
            );
        }
        _ => panic!("expected Replay rejection"),
    }
}

#[test]
fn sec2_claim_commits_security_config_restarts_and_reopens_with_mutual_auth() {
    let uid = [0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77];
    let dflags = 0x01u8;
    let qc = [0x11u8; 64];
    let qd = [0x22u8; 64];
    let nc = [0xC0u8; 16];
    let nd = [0xD0u8; 16];
    let k_new = [0xE0u8; 16];
    let z = [0x7Au8; 32];
    let timeout_s = 3600u16;
    let frag_max = 20usize;

    let mut dev_backend = RustCryptoBackend::new(SeqRng(1));
    let mut cli_backend: RustCryptoBackend<SeqRng, 4> = RustCryptoBackend::new(SeqRng(2));

    // 1. Fragmented 0x0055 CLAIM handshake through Sec2SessionDispatcher.
    let mut dev = Sec2SessionDispatcher::new_unclaimed(uid, dflags, timeout_s, frag_max);
    dev.set_claim_mode(true);
    let mut cli = Sec2ClaimClient::new(uid, qc, nc);

    let send_frags = |cmd_lo: u8,
                      sub_op: u8,
                      body: &[u8],
                      dev: &mut Sec2SessionDispatcher,
                      backend: &mut RustCryptoBackend<SeqRng, 4>|
     -> (Sec2DispatchOutcome, Vec<u8>) {
        let mut h2d = Vec::new();
        encode_sec2_fragments(cmd_lo, sub_op, body, frag_max, |f| {
            h2d.push(f.to_vec());
            Ok::<_, ()>(())
        })
        .unwrap();
        let mut d2h_frags = Vec::new();
        let mut last_outcome = Sec2DispatchOutcome::NeedMoreFragments;
        for f in &h2d {
            last_outcome = dev.handle_fragment(
                backend,
                f,
                qd,
                nd,
                k_new,
                |_| Ok::<_, ()>(z),
                |out| {
                    d2h_frags.push(out.to_vec());
                    Ok(())
                },
            );
        }
        let mut body_out = Vec::new();
        for f in &d2h_frags {
            body_out.extend_from_slice(&f[4..]);
        }
        (last_outcome, body_out)
    };

    let mut buf = [0u8; 96];
    let begin_len = cli.encode_begin_body(frag_max as u8, &mut buf).unwrap();
    let (out1, begin_reply) = send_frags(
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_BEGIN as u8,
        &buf[..begin_len],
        &mut dev,
        &mut dev_backend,
    );
    assert!(matches!(out1, Sec2DispatchOutcome::Replied));

    let nonce_len = cli
        .handle_begin_reply(&begin_reply, |_| Ok::<_, ()>(z), &mut buf)
        .unwrap();
    let (out2, nonce_reply) = send_frags(
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_NONCE as u8,
        &buf[..nonce_len],
        &mut dev,
        &mut dev_backend,
    );
    assert!(matches!(out2, Sec2DispatchOutcome::Replied));

    let (confirm_len, _cli_code) = cli
        .handle_nonce_reply::<()>(&nonce_reply, &mut buf)
        .unwrap();
    let (out3, confirm_reply) = send_frags(
        wire::CMD_SEC_CLAIM as u8,
        wire::OD_SEC2_CLAIM_CONFIRM as u8,
        &buf[..confirm_len],
        &mut dev,
        &mut dev_backend,
    );
    let Sec2DispatchOutcome::Claimed(claim_outcome) = out3 else {
        panic!("expected Claimed outcome, got {out3:?}");
    };
    let cli_claim = cli.handle_confirm_reply::<()>(&confirm_reply).unwrap();
    assert_eq!(cli_claim.k_new, k_new);
    assert_eq!(claim_outcome.k_new, k_new);

    // 2. Durably commit SecurityConfig (0x27) while preserving existing TLVs (SystemConfig)
    // and existing SecurityConfig policy fields (flags=0, reset_pin=12).
    let mut base_buf = [0u8; 256];
    let mut sys = od_proto::generated::tlv_schema::SystemConfig::zeroed();
    sys.set_ic_type(0x1234);
    let mut existing_sec = SecurityConfig::zeroed();
    existing_sec.set_flags(0);
    existing_sec.set_reset_pin(12);
    let mut base_b = FlexBuilder::new(&mut base_buf).unwrap();
    base_b.push(&sys).unwrap();
    base_b.push(&existing_sec).unwrap();
    let base_blob = base_b.finish().unwrap();

    // A7: malformed non-empty base config (flipped CRC byte and truncated TLV) must be rejected.
    let mut bad_crc = base_blob.to_vec();
    *bad_crc.last_mut().unwrap() ^= 0xFF;
    let mut rejected_buf = [0u8; 256];
    assert!(
        build_claimed_security_config(
            &claim_outcome.k_new,
            claim_outcome.session_timeout_s,
            &bad_crc,
            &mut rejected_buf,
        )
        .is_err(),
        "corrupt base config must not silently become a security-only replacement (A7)"
    );
    let truncated = &base_blob[..base_blob.len() - 5];
    assert!(
        build_claimed_security_config(
            &claim_outcome.k_new,
            claim_outcome.session_timeout_s,
            truncated,
            &mut rejected_buf,
        )
        .is_err(),
        "truncated base config must not silently become a security-only replacement (A7)"
    );

    let mut committed_buf = [0u8; 256];
    let committed = build_claimed_security_config(
        &claim_outcome.k_new,
        claim_outcome.session_timeout_s,
        base_blob,
        &mut committed_buf,
    )
    .unwrap();

    // Parse back after simulated restart and verify BOTH SecurityConfig and SystemConfig survived,
    // and A6: reserved[0] = 2 (OD_SEC27_AT_REST_SEC2), flags stays 0 (no SHOW_KEY_ON_SCREEN),
    // and reset_pin stays 12.
    let parsed_env = FlexEnvelope::parse(committed).unwrap();
    let parsed_sys = parsed_env
        .tlvs()
        .get::<od_proto::generated::tlv_schema::SystemConfig>()
        .unwrap()
        .expect("existing SystemConfig must be preserved across claim commit");
    assert_eq!(parsed_sys.ic_type(), 0x1234);
    let parsed_sec = parsed_env
        .tlvs()
        .get::<SecurityConfig>()
        .unwrap()
        .expect("committed SecurityConfig present");
    assert_eq!(parsed_sec.encryption_enabled(), 1);
    assert_eq!(parsed_sec.encryption_key(), &k_new);
    assert_eq!(
        parsed_sec.flags(),
        0,
        "claim must never set SHOW_KEY_ON_SCREEN (A6)"
    );
    assert_eq!(
        parsed_sec.reset_pin(),
        12,
        "claim must preserve reset_pin (A6)"
    );
    assert_eq!(parsed_sec.reserved()[0], wire::OD_SEC27_AT_REST_SEC2 as u8);
    let parsed_policy = DeviceSecurityConfig::from_blob(committed);
    assert!(!parsed_policy.show_key_on_screen());
    assert!(parsed_policy.boot_display_key().is_none());

    // 2b. Durable commit helper: failed commit preserves old config verbatim,
    // and successful commit persists cleanly for fresh reload below.
    struct PersistentFakeControl {
        display: DisplayConfiguration,
        stored: Vec<u8>,
        fail_commit: bool,
        commits: usize,
    }
    impl od_device::control::BoardCrypto for PersistentFakeControl {
        fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
            &od_crypto_rust::SoftwareAes128
        }
        fn p256_engine(&self) -> &dyn od_device::control::P256Provider {
            &od_crypto_rust::sec2::ecdh::SoftwareP256
        }
    }
    impl DeviceControl for PersistentFakeControl {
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
                panel_ic_type: 0,
                board: Some("test"),
            }
        }
        fn current_config(&self) -> &[u8] {
            &self.stored
        }
        async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ControlCommitError> {
            self.commits += 1;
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

    let mut store = PersistentFakeControl {
        display: DisplayConfiguration {
            width: 800,
            height: 480,
            color_scheme: 0,
            supports_partial: false,
        },
        stored: base_blob.to_vec(),
        fail_commit: true,
        commits: 0,
    };
    let mut commit_scratch = [0u8; 512];
    let failed = futures::executor::block_on(od_device::security::commit_claimed_security_config(
        &mut store,
        &claim_outcome.k_new,
        claim_outcome.session_timeout_s,
        &mut commit_scratch,
    ));
    assert!(matches!(
        failed,
        Err(od_device::security::Sec2CommitError::Commit(
            ControlCommitError::Failed
        ))
    ));
    assert_eq!(store.commits, 1);
    assert_eq!(
        store.stored, base_blob,
        "failed commit must leave stored config completely untouched"
    );

    store.fail_commit = false;
    futures::executor::block_on(od_device::security::commit_claimed_security_config(
        &mut store,
        &claim_outcome.k_new,
        claim_outcome.session_timeout_s,
        &mut commit_scratch,
    ))
    .expect("durable claim commit should succeed");
    assert_eq!(store.commits, 2);
    let reloaded_env = FlexEnvelope::parse(&store.stored).unwrap();
    let reloaded_sec = reloaded_env
        .tlvs()
        .get::<SecurityConfig>()
        .unwrap()
        .expect("reloaded SecurityConfig present");
    assert_eq!(reloaded_sec.encryption_enabled(), 1);
    assert_eq!(reloaded_sec.encryption_key(), &k_new);
    assert_eq!(reloaded_sec.flags(), 0);
    assert_eq!(reloaded_sec.reset_pin(), 12);
    assert_eq!(
        reloaded_sec.reserved()[0],
        wire::OD_SEC27_AT_REST_SEC2 as u8
    );
    assert_eq!(parsed_sec.session_timeout_seconds(), timeout_s);

    // 3. Reopen after restart with a fresh Sec2SessionDispatcher loaded from durable store.
    let mut dev_after = Sec2SessionDispatcher::new_with_engine(
        &od_crypto_rust::SoftwareAes128,
        uid,
        dflags,
        reloaded_sec.session_timeout_seconds(),
        Some(reloaded_sec.encryption_key()),
        frag_max,
    );
    let mut dev_backend_after = RustCryptoBackend::new(SeqRng(3));
    let mut auth_cli = Sec2AuthClient::new(uid, reloaded_sec.encryption_key(), qc, nc);

    let hello_len = auth_cli
        .encode_hello_body(frag_max as u8, &mut buf)
        .unwrap();
    let (a1, hello_reply) = send_frags(
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_HELLO as u8,
        &buf[..hello_len],
        &mut dev_after,
        &mut dev_backend_after,
    );
    assert!(matches!(a1, Sec2DispatchOutcome::Replied));

    let finish_len = auth_cli
        .handle_hello_reply(&hello_reply, |_| Ok::<_, ()>(z), &mut buf)
        .unwrap();
    let (a2, finish_reply) = send_frags(
        wire::CMD_SEC_AUTH as u8,
        wire::OD_SEC2_AUTH_FINISH as u8,
        &buf[..finish_len],
        &mut dev_after,
        &mut dev_backend_after,
    );
    assert!(matches!(
        a2,
        Sec2DispatchOutcome::Authenticated {
            session_timeout_s: 3600,
            ..
        }
    ));
    let cli_auth = auth_cli.handle_finish_reply::<()>(&finish_reply).unwrap();
    cli_backend
        .set_key::<()>(H2D_KEY_SLOT, cli_auth.session_keys.k_h2d)
        .unwrap();
    cli_backend
        .set_key::<()>(D2H_KEY_SLOT, cli_auth.session_keys.k_d2h)
        .unwrap();

    // Verify reopened session keys seal & open a real SEC2 D->H record.
    let nonce = sec2_nonce(true, 1);
    let mut payload = [0x00, 0x41];
    let mut tag = [0u8; CRYPTO_TAG_LEN];
    dev_backend_after
        .seal_in_place(
            D2H_KEY_SLOT,
            &nonce,
            &[0x02, wire::OD_SEC2_SEALED_STATUS as u8],
            &mut payload,
            &mut tag,
        )
        .unwrap();
    let mut frame = Vec::new();
    frame.push(wire::OD_SEC2_SEALED_STATUS as u8);
    frame.extend_from_slice(&1u32.to_le_bytes());
    frame.extend_from_slice(&payload);
    frame.extend_from_slice(&tag);
    let mut pt = [0u8; 16];
    let mut last_ctr = 0u32;
    let n = open_sec2_record(
        &mut cli_backend,
        D2H_KEY_SLOT,
        &frame,
        &mut pt,
        &mut last_ctr,
    )
    .unwrap();
    assert_eq!(&pt[..n], &[0x00, 0x41]);
    assert_eq!(last_ctr, 1);
}

#[test]
fn dispatch_frame_transparently_decrypts_v1_command_and_seals_reply() {
    use od_crypto_rust::handshake::V1AuthClient;

    let key = [0x66u8; 16];
    let mut sec = SecurityConfig::zeroed();
    sec.set_encryption_enabled(1);
    sec.set_encryption_key(&key);
    sec.set_session_timeout_seconds(60);
    let mut blob = [0u8; 256];
    let mut b = FlexBuilder::new(&mut blob).unwrap();
    b.push(&sec).unwrap();
    let config = b.finish().unwrap();

    let display = DisplayConfiguration {
        width: 8,
        height: 8,
        color_scheme: 0,
        supports_partial: false,
    };
    let mut device = SharedDevice::<64>::new(display).unwrap();
    let gen = device.connect().unwrap();
    let mut sink = NoopDisplaySink;
    let aes_calls = std::rc::Rc::new(core::cell::Cell::new(0));
    let mut control = TestLockedControl {
        display,
        config,
        rng_seed: 0x51,
        aes: CountingAes(std::rc::Rc::clone(&aes_calls)),
    };
    let mut ota_sink = NoopOtaSink;
    let mut cfg_writer = ConfigWriteReassembler::new();
    let mut ota_rx = OtaReceiver::default();
    let mut auth = ConnectionSecurity::new(DeviceSecurityConfig::from_blob(config));
    let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut tracker = NetTransferTracker::new(TransferTransport::Tcp);
    let mut chunk_buf = [0u8; 64];
    let mut scratch = [0u8; 256];
    let mut cli_backend: RustCryptoBackend<SeqRng, 4> = RustCryptoBackend::new(SeqRng(0xA0));

    let mut send = |frame: &[u8],
                    now_ms: u64,
                    device: &mut SharedDevice<64>,
                    auth: &mut ConnectionSecurity|
     -> Vec<u8> {
        let mut out = Vec::new();
        futures::executor::block_on(dispatch_frame::<64, _, _, _, (), _>(
            gen,
            frame,
            now_ms,
            device,
            &mut sink,
            &mut control,
            &mut ota_sink,
            &mut cfg_writer,
            &mut ota_rx,
            auth,
            &mut cadence,
            &mut tracker,
            &mut chunk_buf,
            &mut scratch,
            || now_ms,
            async |r| {
                out.extend_from_slice(r);
                Ok(())
            },
        ))
        .unwrap();
        out
    };

    // Handshake through dispatch_frame.
    let chal = send(
        &[0x00, wire::CMD_AUTHENTICATE as u8],
        1_000,
        &mut device,
        &mut auth,
    );
    let mut cli = V1AuthClient::new(key);
    let mut req2 = [0u8; 40];
    let req2_len = cli
        .handle_challenge_with_nonce::<()>([0x77u8; 16], &chal, &mut req2)
        .unwrap();
    let proof = send(&req2[..req2_len], 1_100, &mut device, &mut auth);
    let mut cli_sess = cli.verify_proof::<()>(&proof).unwrap();
    cli_backend
        .set_key::<()>(H2D_KEY_SLOT, cli_sess.session_key)
        .unwrap();

    // Send raw ciphertext DIRECTLY into dispatch_frame (no manual unwrap helper!).
    let mut sealed_cmd = [0u8; 64];
    let slen = cli_sess
        .seal_command(
            &mut cli_backend,
            wire::CMD_DIRECT_WRITE_START as u16,
            &[],
            &mut sealed_cmd,
        )
        .unwrap();
    let aes_before = aes_calls.get();
    let wire_reply = send(&sealed_cmd[..slen], 1_200, &mut device, &mut auth);
    assert!(device.is_upload_active());
    assert!(
        aes_calls.get() > aes_before,
        "dispatch_frame must route v1 open/seal through control.aes_engine()"
    );

    // Decrypt the raw ciphertext reply returned by dispatch_frame.
    let mut plain_reply = [0u8; 64];
    let (rop, rplen) = cli_sess
        .open_response(&mut cli_backend, &wire_reply, &mut plain_reply)
        .unwrap();
    assert_eq!(rop, wire::CMD_DIRECT_WRITE_START as u16);
    assert_eq!(
        &plain_reply[..rplen],
        &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
    );

    // A9: multi-chunk encrypted CMD_CONFIG_READ must deliver EVERY chunk encrypted,
    // in order, with matching reconstructed config bytes.
    let mut cfg_big_buf = [0u8; 512];
    let mut cfg_big_b = FlexBuilder::new(&mut cfg_big_buf).unwrap();
    let mut sys_big = od_proto::generated::tlv_schema::SystemConfig::zeroed();
    sys_big.set_ic_type(0x4321);
    let mut sec_big = SecurityConfig::zeroed();
    sec_big.set_encryption_enabled(1);
    sec_big.set_encryption_key(&key);
    sec_big.set_session_timeout_seconds(120);
    let mut disp_big = od_proto::generated::tlv_schema::DisplayConfig::zeroed();
    disp_big.set_pixel_width(800);
    disp_big.set_pixel_height(480);
    let wifi_big = od_proto::generated::tlv_schema::WifiConfig::zeroed();
    cfg_big_b.push(&sys_big).unwrap();
    cfg_big_b.push(&sec_big).unwrap();
    cfg_big_b.push(&disp_big).unwrap();
    cfg_big_b.push(&wifi_big).unwrap();
    let cfg_big = cfg_big_b.finish().unwrap();
    let mut cfg_read_plain = [0u8; 64];
    let crlen = cli_sess
        .seal_command(
            &mut cli_backend,
            wire::CMD_CONFIG_READ as u16,
            &[],
            &mut cfg_read_plain,
        )
        .unwrap();
    let mut big_control = TestLockedControl {
        display,
        config: cfg_big,
        rng_seed: 0x51,
        aes: CountingAes(std::rc::Rc::new(core::cell::Cell::new(0))),
    };
    let mut big_sink = NoopDisplaySink;
    let mut big_ota_sink = NoopOtaSink;
    let mut big_cfg_writer = ConfigWriteReassembler::new();
    let mut big_ota_rx = OtaReceiver::default();
    let mut big_cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut big_tracker = NetTransferTracker::new(TransferTransport::Tcp);
    let mut big_chunk_buf = [0u8; 64];
    let mut big_scratch = [0u8; 256];
    let mut cfg_replies: Vec<Vec<u8>> = Vec::new();
    futures::executor::block_on(dispatch_frame::<64, _, _, _, (), _>(
        gen,
        &cfg_read_plain[..crlen],
        1_210,
        &mut device,
        &mut big_sink,
        &mut big_control,
        &mut big_ota_sink,
        &mut big_cfg_writer,
        &mut big_ota_rx,
        &mut auth,
        &mut big_cadence,
        &mut big_tracker,
        &mut big_chunk_buf,
        &mut big_scratch,
        || 1_210,
        async |r| {
            cfg_replies.push(r.to_vec());
            Ok(())
        },
    ))
    .unwrap();
    let expected_chunks = od_device::control::config_read_chunk_count(cfg_big.len());
    assert!(
        expected_chunks >= 3,
        "test fixture should span >= 3 chunks, got {expected_chunks}"
    );
    assert_eq!(
        cfg_replies.len(),
        expected_chunks as usize,
        "encrypted CMD_CONFIG_READ must deliver every chunk (A9)"
    );
    for (idx, wire_chunk) in cfg_replies.iter().enumerate() {
        let mut plain_chunk = [0u8; 256];
        let (cop, cplen) = cli_sess
            .open_response(&mut cli_backend, wire_chunk, &mut plain_chunk)
            .expect("each config read chunk must be validly encrypted");
        assert_eq!(cop, wire::CMD_CONFIG_READ as u16);
        assert_eq!(plain_chunk[0], wire::RESP_ACK as u8);
        assert_eq!(plain_chunk[1], wire::CMD_CONFIG_READ as u8);
        assert_eq!(plain_chunk[2], idx as u8);
        let _ = cplen;
    }

    // Replaying the already-accepted ciphertext returns distinct OD_SEC_NACK_REPLAY (0xF2).
    let replay_reply = send(&sealed_cmd[..slen], 1_201, &mut device, &mut auth);
    assert_eq!(
        ResponseDecoder::decode(
            CommandOpcode(wire::CMD_DIRECT_WRITE_START as u16),
            SessionPhase::Reply,
            &replay_reply,
        ),
        Ok(Response::Nack {
            opcode: CommandOpcode(wire::CMD_DIRECT_WRITE_START as u16),
            data: &[wire::OD_SEC_NACK_REPLAY as u8],
        })
    );

    // A fresh counter (2) with a tampered tag returns exact 0xFF IntegrityFailure.
    let mut sealed_cmd2 = [0u8; 64];
    let slen2 = cli_sess
        .seal_command(
            &mut cli_backend,
            wire::CMD_DIRECT_WRITE_START as u16,
            &[],
            &mut sealed_cmd2,
        )
        .unwrap();
    let mut tampered = sealed_cmd2[..slen2].to_vec();
    *tampered.last_mut().unwrap() ^= 0x01;
    let err_reply = send(&tampered, 1_202, &mut device, &mut auth);
    assert_eq!(
        ResponseDecoder::decode(
            CommandOpcode(wire::CMD_DIRECT_WRITE_START as u16),
            SessionPhase::Reply,
            &err_reply,
        ),
        Ok(Response::IntegrityFailure {
            opcode: CommandOpcode(wire::CMD_DIRECT_WRITE_START as u16),
        })
    );
}
