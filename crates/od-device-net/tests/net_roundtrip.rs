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

impl DeviceControl for TestControl {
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
