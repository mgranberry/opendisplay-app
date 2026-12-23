//! Focused integration tests for `OD-29` (`A1`/`A2`) authentication dispatch
//! across TCP (`serve_tcp_connection`) and UDP (`UdpSession`).

use core::convert::Infallible;

use od_device::control::{ControlCommitError, DeviceControl, DeviceIdentConfig};
use od_device::ota::NoopOtaSink;
use od_device::storage::ConfigWriteReassembler;
use od_device::{DisplayConfiguration, DisplaySink, SharedDevice};
use od_device_net::cadence::{RadioCadence, RadioCadenceConfig};
use od_device_net::framing::{encode_framed, LAN_HEADER_LEN};
use od_device_net::session::{serve_tcp_connection, UdpSession, UdpStep, DEFAULT_TCP_PIPE_LIMITS};
use od_proto::config::FlexBuilder;
use od_proto::generated::tlv_schema::SecurityConfig;
use od_proto::generated::wire_constants::{self as wire, CommandOpcode};
use od_proto::identity::FirmwareTarget;
use od_proto::response::{Response, ResponseDecoder, SessionPhase};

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

struct ScriptedTcpStream {
    rx: Vec<u8>,
    rx_pos: usize,
    tx: Vec<u8>,
}

impl embedded_io_async::ErrorType for ScriptedTcpStream {
    type Error = Infallible;
}

impl embedded_io_async::Read for ScriptedTcpStream {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        let avail = self.rx.len().saturating_sub(self.rx_pos);
        let n = buf.len().min(avail);
        buf[..n].copy_from_slice(&self.rx[self.rx_pos..self.rx_pos + n]);
        self.rx_pos += n;
        Ok(n)
    }
}

impl embedded_io_async::Write for ScriptedTcpStream {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        self.tx.extend_from_slice(buf);
        Ok(buf.len())
    }
    async fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

struct LockedControl<'a> {
    display: DisplayConfiguration,
    config: &'a [u8],
    rng_seed: u8,
}

impl od_device::control::BoardCrypto for LockedControl<'_> {
    fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
        for b in dest.iter_mut() {
            *b = self.rng_seed;
            self.rng_seed = self.rng_seed.wrapping_add(1);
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

impl DeviceControl for LockedControl<'_> {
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

fn locked_config_blob<'a>(key: &[u8; 16], timeout_s: u16, buf: &'a mut [u8; 256]) -> &'a [u8] {
    let mut sec = SecurityConfig::zeroed();
    sec.set_encryption_enabled(1);
    sec.set_encryption_key(key);
    sec.set_session_timeout_seconds(timeout_s);
    let mut b = FlexBuilder::new(buf).unwrap();
    b.push(&sec).unwrap();
    b.finish().unwrap()
}

fn test_display() -> DisplayConfiguration {
    DisplayConfiguration {
        width: 8,
        height: 8,
        color_scheme: 0,
        supports_partial: false,
    }
}

#[test]
fn udp_auth_session_owns_peer_across_challenge_and_isolates_rival() {
    let key = [0x33u8; 16];
    let mut blob = [0u8; 256];
    let config = locked_config_blob(&key, 60, &mut blob);
    let display = test_display();
    let mut device = SharedDevice::<64>::new(display).unwrap();
    let mut sink = NoopDisplaySink;
    let mut control = LockedControl {
        display,
        config,
        rng_seed: 0x10,
    };
    let mut ota_sink = NoopOtaSink;
    let mut cfg_writer = ConfigWriteReassembler::new();
    let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut chunk_buf = [0u8; 64];
    let mut scratch = [0u8; 256];
    let mut session = UdpSession::<u16>::new(10_000, DEFAULT_TCP_PIPE_LIMITS);

    // Peer 1 sends Step 1 CMD_AUTHENTICATE: session MUST stay Active (A2).
    let mut replies = Vec::new();
    let step = futures::executor::block_on(session.handle_datagram::<64, _, _, _, (), _>(
        1,
        &[0x00, wire::CMD_AUTHENTICATE as u8],
        1_000,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut scratch,
        || 1_000,
        async |r| {
            replies.push(r.to_vec());
            Ok(())
        },
    ));
    assert_eq!(step, UdpStep::Active);
    assert_eq!(replies.len(), 1);
    let decoded = ResponseDecoder::decode(
        CommandOpcode(wire::CMD_AUTHENTICATE as u16),
        SessionPhase::AuthChallenge,
        &replies[0],
    )
    .unwrap();
    assert!(matches!(decoded, Response::AuthChallenge { .. }));

    // Competing peer 2 is blocked while peer 1's challenge is live.
    let mut rival_replies = Vec::new();
    let rival_step = futures::executor::block_on(session.handle_datagram::<64, _, _, _, (), _>(
        2,
        &[0x00, wire::CMD_AUTHENTICATE as u8],
        1_500,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut scratch,
        || 1_500,
        async |r| {
            rival_replies.push(r.to_vec());
            Ok(())
        },
    ));
    assert_eq!(rival_step, UdpStep::Busy);
    assert_eq!(
        rival_replies,
        vec![vec![wire::RESP_NACK as u8, wire::CMD_AUTHENTICATE as u8]]
    );

    // After explicit expiry, peer 2 can start a clean session and never sees peer 1's state.
    let expired = futures::executor::block_on(session.poll_expire(
        12_000,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
    ));
    assert!(expired);
    assert!(!session.is_busy());
}

#[test]
fn tcp_auth_missing_rng_fails_closed_with_error_status() {
    let key = [0x77u8; 16];
    let mut blob = [0u8; 256];
    let config = locked_config_blob(&key, 60, &mut blob);
    let display = test_display();

    struct NoRngControl<'a> {
        display: DisplayConfiguration,
        config: &'a [u8],
    }
    impl od_device::control::BoardCrypto for NoRngControl<'_> {
        fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
            &od_crypto_rust::SoftwareAes128
        }
        fn p256_engine(&self) -> &dyn od_device::control::P256Provider {
            &od_crypto_rust::sec2::ecdh::SoftwareP256
        }
    }
    impl DeviceControl for NoRngControl<'_> {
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

    let mut device = SharedDevice::<64>::new(display).unwrap();
    let mut sink = NoopDisplaySink;
    let mut control = NoRngControl { display, config };
    let mut ota_sink = NoopOtaSink;
    let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut rx_buf = [0u8; 256];
    let mut chunk_buf = [0u8; 64];
    let mut config_scratch = [0u8; 256];
    let mut framed = [0u8; 32];
    let n = encode_framed(&[0x00, wire::CMD_AUTHENTICATE as u8], &mut framed).unwrap();
    let mut stream = ScriptedTcpStream {
        rx: framed[..n].to_vec(),
        rx_pos: 0,
        tx: Vec::new(),
    };
    futures::executor::block_on(serve_tcp_connection(
        &mut stream,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cadence,
        &mut rx_buf,
        &mut chunk_buf,
        &mut config_scratch,
        || 1_000,
    ))
    .unwrap();
    let reply_len = usize::from(u16::from_le_bytes([stream.tx[0], stream.tx[1]]));
    let reply = &stream.tx[LAN_HEADER_LEN..LAN_HEADER_LEN + reply_len];
    assert_eq!(
        ResponseDecoder::decode(
            CommandOpcode(wire::CMD_AUTHENTICATE as u16),
            SessionPhase::AuthChallenge,
            reply,
        ),
        Ok(Response::AuthStatus(wire::AUTH_STATUS_ERROR as u8))
    );
}

#[test]
fn tcp_full_v1_handshake_post_auth_expiry_and_reconnect_isolation() {
    use od_crypto_rust::handshake::V1AuthClient;
    use od_device::security::{ConnectionSecurity, DeviceSecurityConfig};
    use od_device_net::session::dispatch_frame;

    let key = [0x5Cu8; 16];
    let mut blob = [0u8; 256];
    let config = locked_config_blob(&key, 60, &mut blob);
    let display = test_display();

    let mut device = SharedDevice::<64>::new(display).unwrap();
    let gen = device.connect().unwrap();
    let mut sink = NoopDisplaySink;
    let mut control = LockedControl {
        display,
        config,
        rng_seed: 0x20,
    };
    let mut ota_sink = NoopOtaSink;
    let mut cfg_writer = ConfigWriteReassembler::new();
    let mut ota_rx = od_device::ota::OtaReceiver::default();
    let mut auth = ConnectionSecurity::new(DeviceSecurityConfig::from_blob(config));
    let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut tracker =
        od_device_net::session::NetTransferTracker::new(od_device::control::TransferTransport::Tcp);
    let mut chunk_buf = [0u8; 64];
    let mut scratch = [0u8; 256];

    let mut send = |frame: &[u8], now_ms: u64| -> Vec<u8> {
        let mut out = Vec::new();
        futures::executor::block_on(dispatch_frame::<64, _, _, _, (), _>(
            gen,
            frame,
            now_ms,
            &mut device,
            &mut sink,
            &mut control,
            &mut ota_sink,
            &mut cfg_writer,
            &mut ota_rx,
            &mut auth,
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

    // Valid uncompressed direct-write start command (returns ACK once authorized).
    let direct_start = [0x00, wire::CMD_DIRECT_WRITE_START as u8];

    // 1. Before auth: valid mutation is rejected with 0xFE AuthRequired.
    assert_eq!(
        send(&direct_start, 1_000),
        vec![
            wire::RESP_ACK as u8,
            wire::CMD_DIRECT_WRITE_START as u8,
            wire::RESP_AUTH_REQUIRED as u8,
        ]
    );

    // 2. Step 1 challenge + wrong-key Step 2 rejected; mutation still denied.
    let chal = send(&[0x00, wire::CMD_AUTHENTICATE as u8], 1_100);
    assert_eq!(chal.len(), 23);
    let mut bad_cli = V1AuthClient::new([0xFFu8; 16]);
    let mut bad_req2 = [0u8; 40];
    let bad_len = bad_cli
        .handle_challenge_with_nonce::<()>([0x01u8; 16], &chal, &mut bad_req2)
        .unwrap();
    let bad_reply = send(&bad_req2[..bad_len], 1_200);
    assert_eq!(
        ResponseDecoder::decode(
            CommandOpcode(wire::CMD_AUTHENTICATE as u16),
            SessionPhase::AuthProof,
            &bad_reply,
        ),
        Ok(Response::AuthStatus(wire::AUTH_STATUS_FAILED as u8))
    );
    assert_eq!(
        send(&direct_start, 1_201),
        vec![
            wire::RESP_ACK as u8,
            wire::CMD_DIRECT_WRITE_START as u8,
            wire::RESP_AUTH_REQUIRED as u8,
        ]
    );

    // 3. Valid Step 1 -> Step 2 completes mutual auth (19-byte AuthProof).
    let chal2 = send(&[0x00, wire::CMD_AUTHENTICATE as u8], 2_000);
    let mut cli = V1AuthClient::new(key);
    let mut req2 = [0u8; 40];
    let req2_len = cli
        .handle_challenge_with_nonce::<()>([0x88u8; 16], &chal2, &mut req2)
        .unwrap();
    let proof_reply = send(&req2[..req2_len], 2_100);
    assert_eq!(proof_reply.len(), 19);
    cli.verify_proof::<()>(&proof_reply)
        .expect("server mutual-auth proof must verify");

    // 4. Post-auth: valid mutation MUST actually succeed with RESP_ACK (not just != 0xFE).
    let post_auth = send(&direct_start, 2_200);
    assert_eq!(
        post_auth,
        vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8],
        "expected RESP_ACK for authorized direct write start, got {post_auth:02x?}"
    );

    // 5. After 60s timeout: mutation is denied again with 0xFE AuthRequired.
    assert_eq!(
        send(&direct_start, 2_100 + 60_000),
        vec![
            wire::RESP_ACK as u8,
            wire::CMD_DIRECT_WRITE_START as u8,
            wire::RESP_AUTH_REQUIRED as u8,
        ]
    );
    assert!(device.is_upload_active());

    // 6. Reconnect via a real serve_tcp_connection after EOF starts unauthenticated (OD-102).
    let mut framed = [0u8; 32];
    let flen = encode_framed(&direct_start, &mut framed).unwrap();
    let mut reconnect_stream = ScriptedTcpStream {
        rx: framed[..flen].to_vec(),
        rx_pos: 0,
        tx: Vec::new(),
    };
    futures::executor::block_on(serve_tcp_connection(
        &mut reconnect_stream,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cadence,
        &mut chunk_buf,
        &mut [0u8; 64],
        &mut scratch,
        || 2_200,
    ))
    .unwrap();
    let rlen = usize::from(u16::from_le_bytes([
        reconnect_stream.tx[0],
        reconnect_stream.tx[1],
    ]));
    assert_eq!(
        &reconnect_stream.tx[LAN_HEADER_LEN..LAN_HEADER_LEN + rlen],
        &[
            wire::RESP_ACK as u8,
            wire::CMD_DIRECT_WRITE_START as u8,
            wire::RESP_AUTH_REQUIRED as u8,
        ]
    );
}

#[test]
fn tcp_two_stream_eof_cleans_up_first_upload_and_rejects_second_stream() {
    use od_crypto_rust::handshake::V1AuthClient;

    struct CountingAbortSink {
        aborts: usize,
    }
    impl DisplaySink for CountingAbortSink {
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
        async fn abort(&mut self) {
            self.aborts += 1;
        }
    }

    let key = [0x5Cu8; 16];
    let mut blob = [0u8; 256];
    let config = locked_config_blob(&key, 60, &mut blob);
    let display = test_display();
    let mut device = SharedDevice::<64>::new(display).unwrap();
    let mut sink = CountingAbortSink { aborts: 0 };
    let mut control = LockedControl {
        display,
        config,
        rng_seed: 0x20,
    };
    let mut ota_sink = NoopOtaSink;
    let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut rx_buf = [0u8; 256];
    let mut chunk_buf = [0u8; 64];
    let mut scratch = [0u8; 256];

    // Precompute the valid Step 2 message for deterministic RNG seed 0x20..0x30.
    let mut expected_chal = [0u8; 23];
    expected_chal[0] = wire::RESP_ACK as u8;
    expected_chal[1] = wire::CMD_AUTHENTICATE as u8;
    expected_chal[2] = wire::AUTH_STATUS_CHALLENGE as u8;
    for (i, b) in expected_chal[3..19].iter_mut().enumerate() {
        *b = 0x20u8.wrapping_add(i as u8);
    }
    expected_chal[19..23].copy_from_slice(&[0x00, 0x00, 0x00, 0x01]);
    let mut cli = V1AuthClient::new(key);
    let mut req2 = [0u8; 40];
    let req2_len = cli
        .handle_challenge_with_nonce::<()>([0x88u8; 16], &expected_chal, &mut req2)
        .unwrap();

    // Stream 1: Step 1 -> Step 2 -> valid Direct Write Start -> EOF.
    let direct_start = [0x00, wire::CMD_DIRECT_WRITE_START as u8];
    let mut s1_rx = Vec::new();
    for msg in [
        &[0x00, wire::CMD_AUTHENTICATE as u8][..],
        &req2[..req2_len],
        &direct_start[..],
    ] {
        let mut f = [0u8; 64];
        let n = encode_framed(msg, &mut f).unwrap();
        s1_rx.extend_from_slice(&f[..n]);
    }
    let mut s1 = ScriptedTcpStream {
        rx: s1_rx,
        rx_pos: 0,
        tx: Vec::new(),
    };
    futures::executor::block_on(serve_tcp_connection(
        &mut s1,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cadence,
        &mut rx_buf,
        &mut chunk_buf,
        &mut scratch,
        || 2_100,
    ))
    .unwrap();

    // Verify exact 3 framed replies: 23B challenge, 19B proof, 2B Direct Write Start ACK.
    let mut pos = 0usize;
    let mut replies = Vec::new();
    while pos < s1.tx.len() {
        let rlen = usize::from(u16::from_le_bytes([s1.tx[pos], s1.tx[pos + 1]]));
        replies.push(&s1.tx[pos + LAN_HEADER_LEN..pos + LAN_HEADER_LEN + rlen]);
        pos += LAN_HEADER_LEN + rlen;
    }
    assert_eq!(replies.len(), 3);
    assert_eq!(replies[0], &expected_chal[..]);
    assert!(cli.verify_proof::<()>(replies[1]).is_ok());
    assert_eq!(
        replies[2],
        &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
    );
    // EOF cleanup MUST abort the active upload on stream 1.
    assert!(!device.is_upload_active());
    assert_eq!(sink.aborts, 1);

    // Stream 2 (before natural 60s expiry): MUST require fresh auth on the same device.
    let mut f2 = [0u8; 32];
    let n2 = encode_framed(&direct_start, &mut f2).unwrap();
    let mut s2 = ScriptedTcpStream {
        rx: f2[..n2].to_vec(),
        rx_pos: 0,
        tx: Vec::new(),
    };
    futures::executor::block_on(serve_tcp_connection(
        &mut s2,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cadence,
        &mut rx_buf,
        &mut chunk_buf,
        &mut scratch,
        || 2_200,
    ))
    .unwrap();
    let r2_len = usize::from(u16::from_le_bytes([s2.tx[0], s2.tx[1]]));
    assert_eq!(
        &s2.tx[LAN_HEADER_LEN..LAN_HEADER_LEN + r2_len],
        &[
            wire::RESP_ACK as u8,
            wire::CMD_DIRECT_WRITE_START as u8,
            wire::RESP_AUTH_REQUIRED as u8,
        ]
    );
}
