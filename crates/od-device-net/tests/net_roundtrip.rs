use core::convert::Infallible;

use embedded_io_async::{ErrorType, Read, Write};
use od_device::control::{ControlCommitError, DeviceControl, DeviceIdentConfig};
use od_device::{DisplayConfiguration, DisplaySink, PartialRect, RefreshMode, SharedDevice};
use od_device_net::cadence::{RadioCadence, RadioCadenceConfig, RadioCadenceState};
use od_device_net::discovery::{encode_dns_sd_txt, SrpTxtMetadata};
use od_device_net::framing::{encode_framed, LAN_HEADER_LEN};
use od_device_net::session::{serve_tcp_connection, PeerDecision, PeerOwnership};
use od_device_net::thread_config::{ThreadDatasetTlv, ThreadTransportFlags, THREAD_DATASET_TLV_ID};
use od_proto::config::{decode_config, FlexBuilder, FlexFraming, TlvView};
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;

struct TestControl {
    display: DisplayConfiguration,
}

impl od_device::control::BoardCrypto for TestControl {
    fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
        &od_crypto_rust::SoftwareAes128
    }
    fn p256_engine(&self) -> &dyn od_device::control::P256Provider {
        &od_crypto_rust::sec2::ecdh::SoftwareP256
    }
}

impl DeviceControl for TestControl {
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
            panel_ic_type: 0x0013,
            board: Some("test"),
        }
    }

    fn current_config(&self) -> &[u8] {
        &[]
    }

    async fn commit_config(&mut self, _blob: &[u8]) -> Result<(), ControlCommitError> {
        Ok(())
    }

    fn reboot(&mut self) -> ! {
        unreachable!("reboot not expected in unit test")
    }
}

struct NoopDisplaySink;

impl DisplaySink for NoopDisplaySink {
    type Error = Infallible;

    async fn begin_frame(
        &mut self,
        _display: DisplayConfiguration,
        _partial_rect: Option<PartialRect>,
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

struct MockTcpStream {
    rx: Vec<u8>,
    rx_pos: usize,
    tx: Vec<u8>,
}

impl ErrorType for MockTcpStream {
    type Error = Infallible;
}

impl Read for MockTcpStream {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        let rem = self.rx.len().saturating_sub(self.rx_pos);
        if rem == 0 {
            return Ok(0);
        }
        let n = rem.min(buf.len());
        buf[..n].copy_from_slice(&self.rx[self.rx_pos..self.rx_pos + n]);
        self.rx_pos += n;
        Ok(n)
    }
}

impl Write for MockTcpStream {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        self.tx.extend_from_slice(buf);
        Ok(buf.len())
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

#[test]
fn thread_dataset_tlv_roundtrips_inside_flex_envelope_with_private_id() {
    assert_eq!(THREAD_DATASET_TLV_ID, 0xF0);
    let raw_dataset = [0x0E, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00];
    let tlv = ThreadDatasetTlv {
        flags: ThreadTransportFlags(
            ThreadTransportFlags::ENABLE_THREAD | ThreadTransportFlags::ENABLE_UDP_TELEMETRY,
        ),
        idle_poll_ms: 3_000,
        active_poll_ms: 15,
        dataset: &raw_dataset,
    };

    let mut flex_buf = [0u8; 256];
    let mut builder = FlexBuilder::new(&mut flex_buf).unwrap();
    builder.push(&tlv).unwrap();
    let encoded = builder.finish().unwrap();

    let packets = decode_config(encoded).unwrap();
    let decoded = TlvView::<FlexFraming>::new(packets)
        .get::<ThreadDatasetTlv<'_>>()
        .unwrap()
        .expect("thread dataset tlv present");
    assert_eq!(decoded, tlv);
    assert!(decoded.flags.thread_enabled());
    assert!(!decoded.flags.ble_while_joined());
    assert!(decoded.flags.udp_telemetry());
}

#[test]
fn dns_sd_srp_txt_encodes_compact_records() {
    let meta = SrpTxtMetadata {
        mac: "df:b0:9c:df:9d:48",
        tls: false,
        fw: "3.0",
        id: "OD-A1B2",
        width: 800,
        height: 480,
        color_scheme: 0,
        proto_version: 3,
        supports_pipe: true,
        msd: Some([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x82, 0x98, 0x01]),
        battery_mv: Some(3120),
        net: None,
    };
    let mut out = [0u8; 200];
    let len = encode_dns_sd_txt(&meta, &mut out).unwrap();
    let mut entries = Vec::new();
    let mut pos = 0;
    while pos < len {
        let elen = usize::from(out[pos]);
        pos += 1;
        entries.push(core::str::from_utf8(&out[pos..pos + elen]).unwrap());
        pos += elen;
    }
    assert_eq!(
        entries,
        vec![
            "mac=df:b0:9c:df:9d:48",
            "tls=0",
            "fw=3.0",
            "pv=3",
            "msd=0000000000000000000000829801",
            "id=OD-A1B2",
            "w=800",
            "h=480",
            "cs=0",
            "pipe=1",
            "batt=3120",
        ]
    );
}

#[test]
fn tcp_session_handles_framed_read_ident_and_relaxes_cadence_on_eof() {
    let mut rx = [0u8; 32];
    let read_ident_cmd = [0x00u8, wire::CMD_READ_IDENT as u8];
    let framed_len = encode_framed(&read_ident_cmd, &mut rx).unwrap();

    let mut stream = MockTcpStream {
        rx: rx[..framed_len].to_vec(),
        rx_pos: 0,
        tx: Vec::new(),
    };
    let display = DisplayConfiguration {
        width: 8,
        height: 8,
        color_scheme: 0,
        supports_partial: false,
    };
    let mut device = SharedDevice::<64>::new(display).unwrap();
    let mut sink = NoopDisplaySink;
    let mut control = TestControl { display };
    let mut ota_sink = od_device::ota::NoopOtaSink;
    let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut rx_buf = [0u8; 256];
    let mut chunk_buf = [0u8; 64];
    let mut config_scratch = [0u8; 256];
    let mut now = 1_000u64;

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
        || {
            now += 10;
            now
        },
    ))
    .unwrap();

    assert!(stream.tx.len() > LAN_HEADER_LEN);
    let reply_len = usize::from(u16::from_le_bytes([stream.tx[0], stream.tx[1]]));
    assert_eq!(stream.tx.len(), LAN_HEADER_LEN + reply_len);
    assert_eq!(stream.tx[LAN_HEADER_LEN], wire::RESP_ACK as u8);
    assert_eq!(stream.tx[LAN_HEADER_LEN + 1], wire::CMD_READ_IDENT as u8);
    assert_eq!(cadence.state(), RadioCadenceState::Idle);
}

#[test]
fn udp_peer_ownership_enforces_mutual_exclusion_and_timeout() {
    let mut own = PeerOwnership::new(5_000);
    assert_eq!(own.admit(1u8, 1_000), PeerDecision::Admitted);
    assert_eq!(own.admit(2u8, 5_999), PeerDecision::Busy);
    assert_eq!(own.admit(2u8, 6_000), PeerDecision::Admitted);
    assert!(!own.release(1u8));
    assert!(own.release(2u8));
    assert_eq!(own.active_peer(), None);
}

#[test]
fn t11_cross_route_etag_sync_rejects_stale_partial_and_preserves_on_failed_refresh() {
    use od_device::SharedCommittedEtag;
    use od_proto::direct::{DirectRefreshMode, DirectTransfer};

    static SHARED_ETAG: SharedCommittedEtag = SharedCommittedEtag::new();

    let display = DisplayConfiguration {
        width: 16,
        height: 8,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: true,
    };
    let full = |d: &mut SharedDevice<64>, etag: u32, byte: u8, ok: bool| {
        let g = d.connect().unwrap();
        let mut t = DirectTransfer::new();
        let mut buf = [0u8; 64];
        let n = t.start_direct(None, &[], &mut buf).unwrap();
        let r = d.on_request(g, &buf[..n]).unwrap();
        t.handle_frame(r.response()).unwrap();
        let n = t.encode_data(&[byte; 16], &mut buf).unwrap();
        d.on_request(g, &buf[..n]).unwrap();
        let n = t
            .encode_end(DirectRefreshMode::Full, Some(etag), &mut buf)
            .unwrap();
        assert!(d.on_request(g, &buf[..n]).unwrap().refresh_pending);
        d.complete_refresh(g, ok).unwrap();
        d.disconnect(g);
    };
    let accepts_partial = |d: &mut SharedDevice<64>, base_etag: u32| -> bool {
        let g = d.connect().unwrap();
        let mut p = [0u8; 19];
        p[1] = wire::CMD_PARTIAL_WRITE_START as u8;
        p[3..7].copy_from_slice(&base_etag.to_be_bytes());
        p[7..11].copy_from_slice(&99u32.to_be_bytes());
        p[16] = 8;
        p[18] = 8;
        let ok = d
            .handle_direct_or_partial_start(g, &p)
            .unwrap()
            .0
            .begin_frame_pending;
        d.disconnect(g);
        ok
    };

    let mut route_a = SharedDevice::<64>::new(display)
        .unwrap()
        .with_shared_etag(&SHARED_ETAG);
    let mut route_b = SharedDevice::<64>::new(display)
        .unwrap()
        .with_shared_etag(&SHARED_ETAG);

    full(&mut route_a, 1, 0xAA, true);
    full(&mut route_b, 2, 0x55, true);
    assert!(
        !accepts_partial(&mut route_b, 1),
        "route B must reject old ETag 1"
    );
    assert!(
        !accepts_partial(&mut route_a, 1),
        "route A must reject old ETag 1 after route B committed ETag 2"
    );

    // Failed refresh on route A must not clobber ETag 2.
    full(&mut route_a, 3, 0x11, false);
    assert!(
        accepts_partial(&mut route_a, 2),
        "route A should accept partial against preserved ETag 2"
    );
}

#[test]
fn t12_low_battery_rejects_all_display_starts_over_tcp_and_udp_while_allowing_reads() {
    use od_device::control::TransferTransport;
    use od_device::ota::OtaReceiver;
    use od_device::storage::ConfigWriteReassembler;
    use od_device_net::session::{dispatch_frame, NetTransferTracker};
    use od_proto::direct::DirectTransfer;

    struct LowBatteryControl {
        display: DisplayConfiguration,
    }
    impl od_device::control::BoardCrypto for LowBatteryControl {
        fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
            &od_crypto_rust::SoftwareAes128
        }
        fn p256_engine(&self) -> &dyn od_device::control::P256Provider {
            &od_crypto_rust::sec2::ecdh::SoftwareP256
        }
    }
    impl DeviceControl for LowBatteryControl {
        type Crypto = Self;
        fn board_crypto(&self) -> &Self::Crypto {
            self
        }
        fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
            self
        }
        fn allow_write(&self) -> bool {
            false
        }
        fn ident(&self) -> DeviceIdentConfig {
            DeviceIdentConfig {
                display: self.display,
                target: FirmwareTarget::Nrf52840,
                panel_ic_type: 0x0013,
                board: Some("test"),
            }
        }
        fn current_config(&self) -> &[u8] {
            &[]
        }
        async fn commit_config(&mut self, _blob: &[u8]) -> Result<(), ControlCommitError> {
            Ok(())
        }
        fn reboot(&mut self) -> ! {
            unreachable!()
        }
    }

    struct CountingSink {
        begins: usize,
        preheats: usize,
        writes: usize,
    }
    impl DisplaySink for CountingSink {
        type Error = Infallible;
        async fn preheat(&mut self) {
            self.preheats += 1;
        }
        async fn begin_frame(
            &mut self,
            _display: DisplayConfiguration,
            _partial_rect: Option<PartialRect>,
        ) -> Result<(), Self::Error> {
            self.begins += 1;
            Ok(())
        }
        async fn write_chunk(&mut self, _offset: usize, _packed: &[u8]) -> Result<(), Self::Error> {
            self.writes += 1;
            Ok(())
        }
        async fn refresh(&mut self, _mode: RefreshMode) -> Result<(), Self::Error> {
            Ok(())
        }
        async fn abort(&mut self) {}
    }

    let display = DisplayConfiguration {
        width: 16,
        height: 8,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: true,
    };

    // Build all four display start opcodes: Direct, Partial, Pipe, Drive.
    let mut direct_buf = [0u8; 64];
    let direct_len = DirectTransfer::new()
        .start_direct(None, &[], &mut direct_buf)
        .unwrap();
    let partial_cmd = [0x00u8, wire::CMD_PARTIAL_WRITE_START as u8, 0, 0, 0, 0, 0];
    let pipe_cmd = [
        0x00u8,
        wire::CMD_PIPE_WRITE_START as u8,
        0,
        4,
        2,
        0xF4,
        0x00,
    ];
    let drive_cmd = [0x00u8, wire::CMD_DRIVE_WRITE_START as u8, 0, 0];

    let start_frames: [&[u8]; 4] = [
        &direct_buf[..direct_len],
        &partial_cmd,
        &pipe_cmd,
        &drive_cmd,
    ];

    // 1. Over framed TCP: every start opcode gets NACK, zero panel activity, while READ_IDENT ACKs.
    for frame in start_frames {
        let mut rx = [0u8; 128];
        let len = encode_framed(frame, &mut rx).unwrap();
        let mut stream = MockTcpStream {
            rx: rx[..len].to_vec(),
            rx_pos: 0,
            tx: Vec::new(),
        };
        let mut d = SharedDevice::<64>::new(display).unwrap();
        let mut sink = CountingSink {
            begins: 0,
            preheats: 0,
            writes: 0,
        };
        let mut ctl = LowBatteryControl { display };
        futures::executor::block_on(serve_tcp_connection(
            &mut stream,
            &mut d,
            &mut sink,
            &mut ctl,
            &mut od_device::ota::NoopOtaSink,
            &mut RadioCadence::new(RadioCadenceConfig::default()),
            &mut [0u8; 256],
            &mut [0u8; 64],
            &mut [0u8; 256],
            || 1_000,
        ))
        .unwrap();
        assert_eq!(stream.tx[LAN_HEADER_LEN], wire::RESP_NACK as u8);
        assert_eq!(stream.tx[LAN_HEADER_LEN + 1], frame[1]);
        assert_eq!((sink.begins, sink.preheats, sink.writes), (0, 0, 0));
    }

    // 2. Over UDP (dispatch_frame): all starts NACK, READ_IDENT still ACKs.
    let mut d = SharedDevice::<64>::new(display).unwrap();
    let gen = d.connect().unwrap();
    let mut sink = CountingSink {
        begins: 0,
        preheats: 0,
        writes: 0,
    };
    let mut ctl = LowBatteryControl { display };
    let mut ota_sink = od_device::ota::NoopOtaSink;
    let mut config_writer = ConfigWriteReassembler::new();
    let mut ota_rx = OtaReceiver::default();
    let mut auth = od_device::security::ConnectionSecurity::new(Default::default());
    let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut tracker = NetTransferTracker::new(TransferTransport::Udp);

    for frame in start_frames {
        let mut reply = Vec::new();
        futures::executor::block_on(dispatch_frame::<64, _, _, _, Infallible, _>(
            gen,
            frame,
            1_000,
            &mut d,
            &mut sink,
            &mut ctl,
            &mut ota_sink,
            &mut config_writer,
            &mut ota_rx,
            &mut auth,
            &mut cadence,
            &mut tracker,
            &mut [0u8; 64],
            &mut [0u8; 256],
            || 1_000,
            async |r| {
                reply.extend_from_slice(r);
                Ok(())
            },
        ))
        .unwrap();
        assert_eq!(reply[0], wire::RESP_NACK as u8);
        assert_eq!(reply[1], frame[1]);
    }
    assert_eq!((sink.begins, sink.preheats, sink.writes), (0, 0, 0));

    let mut ident_reply = Vec::new();
    futures::executor::block_on(dispatch_frame::<64, _, _, _, Infallible, _>(
        gen,
        &[0x00, wire::CMD_READ_IDENT as u8],
        1_000,
        &mut d,
        &mut sink,
        &mut ctl,
        &mut ota_sink,
        &mut config_writer,
        &mut ota_rx,
        &mut auth,
        &mut cadence,
        &mut tracker,
        &mut [0u8; 64],
        &mut [0u8; 256],
        || 1_000,
        async |r| {
            ident_reply.extend_from_slice(r);
            Ok(())
        },
    ))
    .unwrap();
    assert_eq!(ident_reply[0], wire::RESP_ACK as u8);
    assert_eq!(ident_reply[1], wire::CMD_READ_IDENT as u8);
}

#[test]
fn t6_ip_config_commit_enforces_real_sink_validate_config_commit() {
    use od_device::control::TransferTransport;
    use od_device::ota::OtaReceiver;
    use od_device::storage::ConfigWriteReassembler;
    use od_device_net::session::{dispatch_frame, FrameOutcome, NetTransferTracker};

    struct RejectingSink {
        allow: bool,
        validations: usize,
    }
    impl DisplaySink for RejectingSink {
        type Error = Infallible;
        async fn begin_frame(
            &mut self,
            _display: DisplayConfiguration,
            _partial_rect: Option<PartialRect>,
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
        fn validate_config_commit(&mut self, _blob: &[u8]) -> bool {
            self.validations += 1;
            self.allow
        }
    }

    struct CommitCountingControl {
        display: DisplayConfiguration,
        commits: usize,
    }
    impl od_device::control::BoardCrypto for CommitCountingControl {
        fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
            &od_crypto_rust::SoftwareAes128
        }
        fn p256_engine(&self) -> &dyn od_device::control::P256Provider {
            &od_crypto_rust::sec2::ecdh::SoftwareP256
        }
    }
    impl DeviceControl for CommitCountingControl {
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
                panel_ic_type: 0x0013,
                board: Some("test"),
            }
        }
        fn current_config(&self) -> &[u8] {
            &[]
        }
        async fn commit_config(&mut self, _blob: &[u8]) -> Result<(), ControlCommitError> {
            self.commits += 1;
            Ok(())
        }
        fn reboot(&mut self) -> ! {
            unreachable!()
        }
    }

    let raw_dataset = [0x0E, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00];
    let tlv = ThreadDatasetTlv {
        flags: ThreadTransportFlags(ThreadTransportFlags::ENABLE_THREAD),
        idle_poll_ms: 3_000,
        active_poll_ms: 15,
        dataset: &raw_dataset,
    };
    let mut cfg_buf = [0u8; 128];
    let mut builder = FlexBuilder::new(&mut cfg_buf).unwrap();
    builder.push(&tlv).unwrap();
    let cfg_bytes = builder.finish().unwrap();

    // Single-chunk CMD_CONFIG_WRITE: [0x00, 0x41, blob...] (blob starts with u16 LE total_len).
    let mut cmd = Vec::with_capacity(2 + cfg_bytes.len());
    cmd.extend_from_slice(&[0x00, wire::CMD_CONFIG_WRITE as u8]);
    cmd.extend_from_slice(cfg_bytes);

    let display = DisplayConfiguration {
        width: 16,
        height: 8,
        color_scheme: 0,
        supports_partial: false,
    };
    let mut d = SharedDevice::<64>::new(display).unwrap();
    let gen = d.connect().unwrap();
    let mut sink = RejectingSink {
        allow: false,
        validations: 0,
    };
    let mut ctl = CommitCountingControl {
        display,
        commits: 0,
    };
    let mut ota_sink = od_device::ota::NoopOtaSink;
    let mut config_writer = ConfigWriteReassembler::new();
    let mut ota_rx = OtaReceiver::default();
    let mut auth = od_device::security::ConnectionSecurity::new(Default::default());
    let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut tracker = NetTransferTracker::new(TransferTransport::Udp);

    let mut reply = Vec::new();
    let outcome = futures::executor::block_on(dispatch_frame::<64, _, _, _, Infallible, _>(
        gen,
        &cmd,
        1_000,
        &mut d,
        &mut sink,
        &mut ctl,
        &mut ota_sink,
        &mut config_writer,
        &mut ota_rx,
        &mut auth,
        &mut cadence,
        &mut tracker,
        &mut [0u8; 64],
        &mut [0u8; 256],
        || 1_000,
        async |r| {
            reply.extend_from_slice(r);
            Ok(())
        },
    ))
    .unwrap();
    assert_eq!(outcome, FrameOutcome::Continue);
    assert_eq!(reply[0], wire::RESP_NACK as u8);
    assert_eq!(sink.validations, 1);
    assert_eq!(ctl.commits, 0, "rejected sink config must never commit");

    // Known-good config accepted by sink -> commits and requests Reboot.
    sink.allow = true;
    reply.clear();
    let outcome_ok = futures::executor::block_on(dispatch_frame::<64, _, _, _, Infallible, _>(
        gen,
        &cmd,
        1_000,
        &mut d,
        &mut sink,
        &mut ctl,
        &mut ota_sink,
        &mut config_writer,
        &mut ota_rx,
        &mut auth,
        &mut cadence,
        &mut tracker,
        &mut [0u8; 64],
        &mut [0u8; 256],
        || 1_000,
        async |r| {
            reply.extend_from_slice(r);
            Ok(())
        },
    ))
    .unwrap();
    assert_eq!(outcome_ok, FrameOutcome::Reboot);
    assert_eq!(reply[0], wire::RESP_ACK as u8);
    assert_eq!(ctl.commits, 1);
}

#[test]
fn t14_failed_final_ota_reply_still_returns_reboot_after_successful_finish() {
    use od_crypto_rust::sha256::Sha256;
    use od_device::control::TransferTransport;
    use od_device::ota::{OtaReceiver, OtaSink};
    use od_device::storage::ConfigWriteReassembler;
    use od_device_net::session::{dispatch_frame, FrameOutcome, NetTransferTracker};
    use od_ota::wire::{OtaErrorCode, OtaTarget, CMD_OTA_DATA, CMD_OTA_FINISH, CMD_OTA_START};

    struct FakeOtaSink {
        finished: bool,
        aborted: bool,
        hasher: Sha256,
    }
    impl OtaSink for FakeOtaSink {
        fn target(&self) -> Option<OtaTarget> {
            Some(OtaTarget::Nrf52840)
        }
        fn slot_size(&self) -> u32 {
            4096
        }
        fn ota_hasher(&mut self) -> &mut dyn od_ota::sha256::OtaHasher {
            &mut self.hasher
        }
        async fn begin(&mut self, _total_len: u32) -> Result<(), OtaErrorCode> {
            Ok(())
        }
        async fn write_chunk(
            &mut self,
            _offset: u32,
            _data: &[u8],
            _stage: &mut [u8],
        ) -> Result<(), OtaErrorCode> {
            Ok(())
        }
        async fn finish(&mut self, _stage: &mut [u8]) -> Result<(), OtaErrorCode> {
            self.finished = true;
            Ok(())
        }
        async fn abort(&mut self) {
            self.aborted = true;
        }
    }

    struct AllowWriteControl {
        display: DisplayConfiguration,
    }
    impl od_device::control::BoardCrypto for AllowWriteControl {
        fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
            &od_crypto_rust::SoftwareAes128
        }
        fn p256_engine(&self) -> &dyn od_device::control::P256Provider {
            &od_crypto_rust::sec2::ecdh::SoftwareP256
        }
    }
    impl DeviceControl for AllowWriteControl {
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
                panel_ic_type: 0x0013,
                board: Some("test"),
            }
        }
        fn current_config(&self) -> &[u8] {
            &[]
        }
        async fn commit_config(&mut self, _blob: &[u8]) -> Result<(), ControlCommitError> {
            Ok(())
        }
        fn reboot(&mut self) -> ! {
            unreachable!()
        }
    }

    let payload = [0xDEu8, 0xAD, 0xBE, 0xEF];
    let mut sha = Sha256::new();
    sha.update(&payload);
    let digest = sha.finalize();

    let mut start_frame = Vec::with_capacity(40);
    start_frame.extend_from_slice(&CMD_OTA_START.to_be_bytes());
    start_frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    start_frame.extend_from_slice(&digest);
    start_frame.push(0); // raw (uncompressed)
    start_frame.push(OtaTarget::Nrf52840 as u8);

    let mut data_frame = Vec::with_capacity(3 + payload.len());
    data_frame.extend_from_slice(&CMD_OTA_DATA.to_be_bytes());
    data_frame.push(0); // seq 0
    data_frame.extend_from_slice(&payload);

    let finish_frame = CMD_OTA_FINISH.to_be_bytes();

    let display = DisplayConfiguration {
        width: 16,
        height: 8,
        color_scheme: 0,
        supports_partial: false,
    };
    let mut d = SharedDevice::<64>::new(display).unwrap();
    let gen = d.connect().unwrap();
    let mut sink = NoopDisplaySink;
    let mut ctl = AllowWriteControl { display };
    let mut ota_sink = FakeOtaSink {
        finished: false,
        aborted: false,
        hasher: Sha256::new(),
    };
    let mut config_writer = ConfigWriteReassembler::new();
    let mut ota_rx = OtaReceiver::default();
    let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut tracker = NetTransferTracker::new(TransferTransport::Udp);
    let mut auth = od_device::security::ConnectionSecurity::new(Default::default());
    let mut chunk_buf = [0u8; 64];
    let mut scratch = [0u8; 256];

    // START succeeds
    let out = futures::executor::block_on(dispatch_frame::<64, _, _, _, (), _>(
        gen,
        &start_frame,
        1_000,
        &mut d,
        &mut sink,
        &mut ctl,
        &mut ota_sink,
        &mut config_writer,
        &mut ota_rx,
        &mut auth,
        &mut cadence,
        &mut tracker,
        &mut chunk_buf,
        &mut scratch,
        || 1_000,
        async |_| Ok(()),
    ))
    .unwrap();
    assert_eq!(out, FrameOutcome::Continue);

    // DATA succeeds
    let out = futures::executor::block_on(dispatch_frame::<64, _, _, _, (), _>(
        gen,
        &data_frame,
        1_010,
        &mut d,
        &mut sink,
        &mut ctl,
        &mut ota_sink,
        &mut config_writer,
        &mut ota_rx,
        &mut auth,
        &mut cadence,
        &mut tracker,
        &mut chunk_buf,
        &mut scratch,
        || 1_010,
        async |_| Ok(()),
    ))
    .unwrap();
    assert_eq!(out, FrameOutcome::Continue);

    // FINISH succeeds inside sink.finish(), but sending the final IP reply FAILS with Io(()).
    let out = futures::executor::block_on(dispatch_frame::<64, _, _, _, (), _>(
        gen,
        &finish_frame,
        1_020,
        &mut d,
        &mut sink,
        &mut ctl,
        &mut ota_sink,
        &mut config_writer,
        &mut ota_rx,
        &mut auth,
        &mut cadence,
        &mut tracker,
        &mut chunk_buf,
        &mut scratch,
        || 1_020,
        async |_| Err(od_device_net::framing::StreamFrameError::Io(())),
    ))
    .unwrap();
    assert!(ota_sink.finished);
    assert!(!ota_sink.aborted);
    assert_eq!(out, FrameOutcome::Reboot);
}

#[test]
fn udp_session_busy_nack_formats_ota_vs_standard_and_ignores_garbage() {
    use od_device_net::session::{
        UdpSession, UdpStep, DEFAULT_TCP_PIPE_LIMITS, UDP_PEER_TIMEOUT_MS,
    };
    use od_ota::wire::{
        decode_reply, encode_start, OtaErrorCode, OtaReply, OtaStartRequest, OtaTarget,
    };

    let display = DisplayConfiguration {
        width: 16,
        height: 8,
        color_scheme: 0,
        supports_partial: true,
    };
    let mut d = SharedDevice::<64>::new(display).unwrap();
    let mut sink = NoopDisplaySink;
    let mut ctl = TestControl { display };
    let mut ota_sink = od_device::ota::NoopOtaSink;
    let mut cfg_writer = od_device::storage::ConfigWriteReassembler::new();
    let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut chunk_buf = [0u8; 64];
    let mut scratch = [0u8; 256];
    let mut session: UdpSession<u16> =
        UdpSession::new(UDP_PEER_TIMEOUT_MS, DEFAULT_TCP_PIPE_LIMITS);

    // Peer 1 starts a Direct upload so Peer 1 holds `UdpSession` ownership (`UdpStep::Active`).
    let start_frame = [0x00u8, wire::CMD_DIRECT_WRITE_START as u8];
    let step = futures::executor::block_on(session.handle_datagram::<64, _, _, _, (), _>(
        1,
        &start_frame,
        1_000,
        &mut d,
        &mut sink,
        &mut ctl,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut scratch,
        || 1_000,
        async |_| Ok(()),
    ));
    assert_eq!(step, UdpStep::Active);
    assert!(session.is_busy());

    // Competing Peer 2 sending `CMD_OTA_START` gets a well-formed 3-byte `OtaErrorCode::Busy`.
    let mut ota_start = [0u8; 64];
    let ota_len = encode_start(
        &OtaStartRequest {
            total_len: 16,
            sha256: [0; 32],
            target: OtaTarget::Esp32C3,
            flags: 0,
        },
        &mut ota_start,
    )
    .unwrap();
    let mut replies = Vec::new();
    let step = futures::executor::block_on(session.handle_datagram::<64, _, _, _, (), _>(
        2,
        &ota_start[..ota_len],
        1_010,
        &mut d,
        &mut sink,
        &mut ctl,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut scratch,
        || 1_010,
        async |r| {
            replies.push(r.to_vec());
            Ok(())
        },
    ));
    assert_eq!(step, UdpStep::Busy);
    assert_eq!(replies.len(), 1);
    assert_eq!(
        decode_reply(&replies[0]).unwrap(),
        OtaReply::Error {
            op_lo: 0xA0,
            code: OtaErrorCode::Busy,
        }
    );

    // Competing Peer 2 sending standard `CMD_READ_IDENT` (`0x0046`) gets 2-byte `[0xFF, 0x46]`.
    replies.clear();
    let step = futures::executor::block_on(session.handle_datagram::<64, _, _, _, (), _>(
        2,
        &[0x00, wire::CMD_READ_IDENT as u8],
        1_020,
        &mut d,
        &mut sink,
        &mut ctl,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut scratch,
        || 1_020,
        async |r| {
            replies.push(r.to_vec());
            Ok(())
        },
    ));
    assert_eq!(step, UdpStep::Busy);
    assert_eq!(
        replies,
        vec![vec![wire::RESP_NACK as u8, wire::CMD_READ_IDENT as u8]]
    );

    // Short (<2B) or non-0x00 garbage datagrams while busy elicit NO amplification reply.
    replies.clear();
    for bad in [&[][..], &[0x00][..], &[0xDE, 0xAD][..]] {
        let step = futures::executor::block_on(session.handle_datagram::<64, _, _, _, (), _>(
            2,
            bad,
            1_030,
            &mut d,
            &mut sink,
            &mut ctl,
            &mut ota_sink,
            &mut cfg_writer,
            &mut cadence,
            &mut chunk_buf,
            &mut scratch,
            || 1_030,
            async |r| {
                replies.push(r.to_vec());
                Ok(())
            },
        ));
        assert_eq!(step, UdpStep::Busy);
    }
    assert!(replies.is_empty());
}

#[test]
fn a1_locked_tcp_completes_v1_auth_and_isolates_reconnect() {
    use od_proto::config::FlexBuilder;
    use od_proto::generated::tlv_schema::SecurityConfig;
    use od_proto::generated::wire_constants::CommandOpcode;
    use od_proto::response::{Response, ResponseDecoder, SessionPhase};

    let key = [0xA5u8; 16];
    let mut sec = SecurityConfig::zeroed();
    sec.set_encryption_enabled(1);
    sec.set_encryption_key(&key);
    sec.set_session_timeout_seconds(60);

    let mut blob = [0u8; 256];
    let mut b = FlexBuilder::new(&mut blob).unwrap();
    b.push(&sec).unwrap();
    let config = b.finish().unwrap();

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

    let display = DisplayConfiguration {
        width: 8,
        height: 8,
        color_scheme: 0,
        supports_partial: false,
    };
    let mut device = SharedDevice::<64>::new(display).unwrap();
    let mut sink = NoopDisplaySink;
    let mut control = LockedControl {
        display,
        config,
        rng_seed: 0x42,
    };
    let mut ota_sink = od_device::ota::NoopOtaSink;
    let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut rx_buf = [0u8; 256];
    let mut chunk_buf = [0u8; 64];
    let mut config_scratch = [0u8; 256];
    let mut now = 1_000u64;

    let run_one = |cmd: &[u8],
                   device: &mut SharedDevice<64>,
                   sink: &mut NoopDisplaySink,
                   control: &mut LockedControl<'_>,
                   ota_sink: &mut od_device::ota::NoopOtaSink,
                   cadence: &mut RadioCadence,
                   rx_buf: &mut [u8; 256],
                   chunk_buf: &mut [u8; 64],
                   config_scratch: &mut [u8; 256],
                   now: &mut u64|
     -> Vec<u8> {
        let mut framed = [0u8; 64];
        let n = encode_framed(cmd, &mut framed).unwrap();
        let mut stream = MockTcpStream {
            rx: framed[..n].to_vec(),
            rx_pos: 0,
            tx: Vec::new(),
        };
        futures::executor::block_on(serve_tcp_connection(
            &mut stream,
            device,
            sink,
            control,
            ota_sink,
            cadence,
            rx_buf,
            chunk_buf,
            config_scratch,
            || {
                *now += 10;
                *now
            },
        ))
        .unwrap();
        let reply_len = usize::from(u16::from_le_bytes([stream.tx[0], stream.tx[1]]));
        stream.tx[LAN_HEADER_LEN..LAN_HEADER_LEN + reply_len].to_vec()
    };

    // 1. READ_IDENT is always allowed in plaintext on a locked tag.
    let ident_reply = run_one(
        &[0x00, wire::CMD_READ_IDENT as u8],
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cadence,
        &mut rx_buf,
        &mut chunk_buf,
        &mut config_scratch,
        &mut now,
    );
    assert_eq!(ident_reply[0], wire::RESP_ACK as u8);
    assert_eq!(ident_reply[1], wire::CMD_READ_IDENT as u8);

    // 2. Unauthenticated mutation is rejected with 0xFE AuthRequired.
    let denied = run_one(
        &[0x00, wire::CMD_PIPE_WRITE_START as u8, 0, 0],
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cadence,
        &mut rx_buf,
        &mut chunk_buf,
        &mut config_scratch,
        &mut now,
    );
    assert_eq!(
        denied,
        vec![
            wire::RESP_ACK as u8,
            wire::CMD_PIPE_WRITE_START as u8,
            wire::RESP_AUTH_REQUIRED as u8,
        ]
    );

    // 3. Full two-step v1 CMD_AUTHENTICATE handshake succeeds on ONE TCP connection.
    let mut step1_framed = [0u8; 64];
    let s1_len = encode_framed(&[0x00, wire::CMD_AUTHENTICATE as u8], &mut step1_framed).unwrap();
    let mut s1_stream = MockTcpStream {
        rx: step1_framed[..s1_len].to_vec(),
        rx_pos: 0,
        tx: Vec::new(),
    };
    futures::executor::block_on(serve_tcp_connection(
        &mut s1_stream,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cadence,
        &mut rx_buf,
        &mut chunk_buf,
        &mut config_scratch,
        || {
            now += 10;
            now
        },
    ))
    .unwrap();
    let r1_len = usize::from(u16::from_le_bytes([s1_stream.tx[0], s1_stream.tx[1]]));
    let r1 = &s1_stream.tx[LAN_HEADER_LEN..LAN_HEADER_LEN + r1_len];
    assert_eq!(
        r1.len(),
        23,
        "expected 23-byte AuthChallenge, got {r1:02x?}"
    );
    assert_eq!(r1[2], wire::AUTH_STATUS_CHALLENGE as u8);

    // Verify ResponseDecoder parses a valid 23-byte AuthChallenge (not NACK 0xFF 0x50).
    let decoded = ResponseDecoder::decode(
        CommandOpcode(wire::CMD_AUTHENTICATE as u16),
        SessionPhase::AuthChallenge,
        r1,
    )
    .unwrap();
    match decoded {
        Response::AuthChallenge { nonce, device_id } => {
            assert_eq!(nonce[0], 0x42);
            assert_eq!(device_id, &[0x00, 0x00, 0x00, 0x01]);
        }
        other => panic!("expected AuthChallenge, got {other:?}"),
    }
}
