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
