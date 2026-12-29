//! Shared BLE boundary isolation tests for `OD-102`.
//!
//! Exercises two simulated BLE clients sharing one `SharedDevice<6>` and
//! `SharedDisplayPool`, covering:
//! - Competing START/DATA/END and pinned busy NACK (`[0xFF, 0x70, OD_ERR_PANEL_BUSY]`)
//! - `StagedPipeRx` FIFO isolation across mid-`begin_frame` disconnect and handle reuse
//! - Per-connection `ConnectionSecurity` v1 isolation across BLE clients and reconnects

use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

use od_crypto_rust::handshake::{V1AuthClient, V1SessionState};
use od_crypto_rust::{RandomSource, RustCryptoBackend};
use od_device::control::{BoardCrypto, DeviceControl, DeviceIdentConfig};
use od_device::lease::SharedDisplayPool;
use od_device::security::{
    ConnectionIngress, ConnectionSecurity, DeviceSecurityConfig, ReplyProtection,
};
use od_device::{
    DeviceError, DevicePacket, DisplayConfiguration, DisplaySink, PartialRect, RefreshMode,
    SharedDevice, MAX_DEVICE_REPLY_LEN,
};
use od_device_ble::staged_rx::{StagedPipeRx, StagedRxAction};
use od_proto::crypto::KeySlot;
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;
use od_proto::pipe::{PipeEvent, PipeStartConfig, PipeTransfer};

const DISPLAY_6B: DisplayConfiguration = DisplayConfiguration {
    width: 9,
    height: 3,
    color_scheme: wire::ColorScheme::Mono as u8,
    supports_partial: false,
};

const INITIAL_COMMITTED: [u8; 6] = [9, 8, 7, 6, 5, 4];
const PAYLOAD_A: [u8; 6] = [1, 2, 3, 4, 5, 6];
const PAYLOAD_B: [u8; 6] = [11, 12, 13, 14, 15, 16];

fn block_on<F: Future>(fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    loop {
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

struct DoubleBufferedSink {
    committed: [u8; 6],
    staging: [u8; 6],
    refreshes: usize,
    aborts: usize,
}

impl DoubleBufferedSink {
    fn new() -> Self {
        Self {
            committed: INITIAL_COMMITTED,
            staging: [0u8; 6],
            refreshes: 0,
            aborts: 0,
        }
    }
}

impl DisplaySink for DoubleBufferedSink {
    type Error = ();

    async fn begin_frame(
        &mut self,
        _display: DisplayConfiguration,
        _partial_rect: Option<PartialRect>,
    ) -> Result<(), ()> {
        self.staging = [0u8; 6];
        Ok(())
    }

    async fn write_chunk(&mut self, offset: usize, packed: &[u8]) -> Result<(), ()> {
        let end = offset.checked_add(packed.len()).ok_or(())?;
        if end > self.staging.len() {
            return Err(());
        }
        self.staging[offset..end].copy_from_slice(packed);
        Ok(())
    }

    async fn refresh(&mut self, _mode: RefreshMode) -> Result<(), ()> {
        self.committed = self.staging;
        self.refreshes += 1;
        Ok(())
    }

    async fn abort(&mut self) {
        self.staging = [0u8; 6];
        self.aborts += 1;
    }
}

#[test]
fn ble_staged_pipe_rx_teardown_and_handle_reuse_isolates_clients() {
    let mut device = SharedDevice::<6>::new(DISPLAY_6B).unwrap();
    let _ = device.set_pipe_limits(od_device::PIPE_BLE_LIMITS);
    let pool = SharedDisplayPool::new(DoubleBufferedSink::new());
    let (mut sink_a, mut sink_b) = pool.try_split().expect("split once");

    // Client A connects, starts Pipe upload, and stages chunk 0 ([1, 2, 3]) in StagedPipeRx
    // during `begin_frame`.
    let gen_a = device.connect().unwrap();
    let mut pt_a = PipeTransfer::new();
    let mut frame = [0u8; 64];
    let slen = pt_a
        .start(
            PipeStartConfig {
                flags: 0,
                req_window: 4,
                req_ack_every: 1,
                client_max_frame: 16,
                total_size: 6,
                partial: None,
            },
            &mut frame,
        )
        .unwrap();
    let sreply = device.on_request(gen_a, &frame[..slen]).unwrap();
    assert!(sreply.begin_frame_pending);
    assert!(matches!(
        pt_a.handle_frame(sreply.response()),
        Ok(PipeEvent::Negotiated(_))
    ));
    block_on(sink_a.begin_frame(DISPLAY_6B, None)).unwrap();

    let mut stage_buf = [0u8; 256];
    let mut sack_buf = [0u8; MAX_DEVICE_REPLY_LEN];
    {
        let mut staged_rx = StagedPipeRx::new(&mut stage_buf, Some(1), ReplyProtection::Plain);
        let (_, dlen0) = pt_a.next_data_frame(&PAYLOAD_A[..3], &mut frame).unwrap();
        let pkt = DevicePacket::copy_from(&frame[..dlen0]).unwrap();
        assert!(matches!(
            staged_rx.record_packet(pkt, &mut sack_buf),
            StagedRxAction::SendSack(_)
        ));
        staged_rx.mark_sack_sent();

        // Competing client B cannot start while A holds device & display pool lease.
        let gen_b_early = device.connect().unwrap();
        let b_busy = device
            .on_request(gen_b_early, &[0x00, wire::CMD_DIRECT_WRITE_START as u8])
            .unwrap();
        assert_eq!(
            b_busy.response(),
            &[
                wire::RESP_NACK as u8,
                wire::CMD_DIRECT_WRITE_START as u8,
                wire::OD_ERR_PANEL_BUSY as u8
            ]
        );
        assert!(block_on(sink_b.begin_frame(DISPLAY_6B, None)).is_err());
        device.disconnect(gen_b_early);

        // Client A disconnects mid-`begin_frame`: drop staged_rx, abort device & sink.
    }
    assert!(device.disconnect(gen_a));
    block_on(sink_a.abort());

    // Stale A frame is rejected even while idle.
    assert_eq!(
        device.on_request(gen_a, &[0x00, wire::CMD_DIRECT_WRITE_START as u8]),
        Err(DeviceError::RetiredConnection)
    );

    // Client B connects on reused BLE handle, acquires clean StagedPipeRx + sink_b,
    // and commits PAYLOAD_B byte-exactly.
    let gen_b = device.connect().unwrap();
    assert_ne!(gen_a, gen_b);
    let mut pt_b = PipeTransfer::new();
    let slen_b = pt_b
        .start(
            PipeStartConfig {
                flags: 0,
                req_window: 4,
                req_ack_every: 1,
                client_max_frame: 16,
                total_size: 6,
                partial: None,
            },
            &mut frame,
        )
        .unwrap();
    let sreply_b = device.on_request(gen_b, &frame[..slen_b]).unwrap();
    assert!(sreply_b.begin_frame_pending);
    assert!(matches!(
        pt_b.handle_frame(sreply_b.response()),
        Ok(PipeEvent::Negotiated(_))
    ));
    block_on(sink_b.begin_frame(DISPLAY_6B, None)).unwrap();

    let mut chunk_buf = [0u8; 16];
    let mut staged_b = StagedPipeRx::new(&mut stage_buf, Some(1), ReplyProtection::Plain);
    let (_, d0_b) = pt_b.next_data_frame(&PAYLOAD_B[..3], &mut frame).unwrap();
    assert!(matches!(
        staged_b.record_packet(
            DevicePacket::copy_from(&frame[..d0_b]).unwrap(),
            &mut sack_buf
        ),
        StagedRxAction::SendSack(_)
    ));
    staged_b.mark_sack_sent();
    let mut cursor = 0usize;
    while let Some(staged_frame) = staged_b.next_frame(&mut cursor) {
        let r = block_on(device.on_request_with_display_sink(
            gen_b,
            staged_frame,
            &mut chunk_buf,
            &mut sink_b,
        ))
        .unwrap();
        assert!(r.is_ack());
    }

    let (_, d1_b) = pt_b.next_data_frame(&PAYLOAD_B[3..], &mut frame).unwrap();
    let end_reply = block_on(device.on_request_with_display_sink(
        gen_b,
        &frame[..d1_b],
        &mut chunk_buf,
        &mut sink_b,
    ))
    .unwrap();
    assert!(end_reply.refresh_pending);
    let ticket = device.take_refresh_ticket(gen_b).unwrap();
    block_on(sink_b.refresh(RefreshMode::Full)).unwrap();
    let fin = device
        .complete_refresh_with_ticket(ticket, od_device::RefreshOutcome::Completed)
        .unwrap();
    assert!(fin.image_complete);
    assert_eq!(
        fin.response(),
        &[
            wire::RESP_ACK as u8,
            wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8
        ]
    );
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

struct TestCrypto(u8);
impl BoardCrypto for TestCrypto {
    fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
        for b in dest.iter_mut() {
            self.0 = self.0.wrapping_add(1);
            *b = self.0;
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

fn auth_v1(
    sec: &mut ConnectionSecurity,
    ctrl: &mut TestControl,
    cli_backend: &mut RustCryptoBackend<SeqRng, 4>,
    master_key: [u8; 16],
) -> V1SessionState {
    let mut scratch = [0u8; 256];
    let mut plain_out = [0u8; 256];
    let mut auth_client = V1AuthClient::new(master_key);

    let mut req1 = [0u8; 8];
    let req1_len = V1AuthClient::encode_challenge_request(&mut req1).unwrap();
    let mut challenge_reply = Vec::new();
    block_on(sec.handle_ingress(
        &req1[..req1_len],
        1000,
        false,
        ctrl,
        &mut scratch,
        &mut plain_out,
        async |frag| -> Result<(), ()> {
            challenge_reply.extend_from_slice(frag);
            Ok(())
        },
    ))
    .unwrap();

    let mut req2 = [0u8; 64];
    let req2_len = auth_client
        .handle_challenge(cli_backend, &challenge_reply, &mut req2)
        .unwrap();
    let mut verify_reply = Vec::new();
    block_on(sec.handle_ingress(
        &req2[..req2_len],
        1010,
        false,
        ctrl,
        &mut scratch,
        &mut plain_out,
        async |frag| -> Result<(), ()> {
            verify_reply.extend_from_slice(frag);
            Ok(())
        },
    ))
    .unwrap();

    let session = auth_client.verify_proof::<()>(&verify_reply).unwrap();
    cli_backend
        .set_key::<()>(KeySlot(0), session.session_key)
        .unwrap();
    cli_backend
        .set_key::<()>(KeySlot(1), session.session_key)
        .unwrap();
    session
}

#[test]
fn ble_v1_auth_isolation_between_two_clients_and_reconnect() {
    let master_key = [0x3Cu8; 16];
    let sec_cfg = DeviceSecurityConfig {
        encryption_enabled: true,
        encryption_key: master_key,
        session_timeout_seconds: 120,
        flags: 0,
        reset_pin: 0xFF,
    };
    let mut ctrl = TestControl {
        crypto: TestCrypto(5),
        ident: DeviceIdentConfig {
            display: DISPLAY_6B,
            target: FirmwareTarget::Nrf52840,
            panel_ic_type: 0x0027,
            board: Some("od102-ble"),
        },
    };

    let mut sec_a = ConnectionSecurity::new(sec_cfg.clone());
    let mut sec_b = ConnectionSecurity::new(sec_cfg);
    let mut cli_a_backend: RustCryptoBackend<SeqRng, 4> = RustCryptoBackend::new(SeqRng(0x10));
    let mut cli_a_session = auth_v1(&mut sec_a, &mut ctrl, &mut cli_a_backend, master_key);

    // B cannot execute protected START even while A is authenticated and display is idle.
    let mut scratch = [0u8; 256];
    let mut plain_out = [0u8; 256];
    let mut b_reply = Vec::new();
    let b_res = block_on(sec_b.handle_ingress(
        &[0x00, wire::CMD_DIRECT_WRITE_START as u8],
        1020,
        false,
        &mut ctrl,
        &mut scratch,
        &mut plain_out,
        async |frag| -> Result<(), ()> {
            b_reply.extend_from_slice(frag);
            Ok(())
        },
    ))
    .unwrap();
    assert!(matches!(b_res, ConnectionIngress::Consumed));
    assert_eq!(
        b_reply,
        &[
            0x00,
            wire::CMD_DIRECT_WRITE_START as u8,
            wire::RESP_AUTH_REQUIRED as u8
        ]
    );

    // A disconnects: old sealed START replayed on reconnected handle is rejected.
    let mut sealed = [0u8; 128];
    let sealed_len = cli_a_session
        .seal_command(
            &mut cli_a_backend,
            wire::CMD_DIRECT_WRITE_START as u16,
            &[],
            &mut sealed,
        )
        .unwrap();
    sec_a.on_disconnect();
    let mut a_reply = Vec::new();
    let a_res = block_on(sec_a.handle_ingress(
        &sealed[..sealed_len],
        1030,
        false,
        &mut ctrl,
        &mut scratch,
        &mut plain_out,
        async |frag| -> Result<(), ()> {
            a_reply.extend_from_slice(frag);
            Ok(())
        },
    ))
    .unwrap();
    assert!(matches!(a_res, ConnectionIngress::Consumed));
    assert_eq!(
        a_reply,
        &[
            0x00,
            wire::CMD_DIRECT_WRITE_START as u8,
            wire::RESP_AUTH_REQUIRED as u8
        ]
    );
}
