//! OD-137 loopback / in-process UDP fault-injection tests for `od-device-net`:
//! - Packet loss & out-of-order datagram reordering (Pipe SACK recovery)
//! - Duplicate control retries
//! - Busy-peer rejection & inactivity timeout handover
//! - SED fast/slow poll cadence (`RadioCadence`) driven through `UdpSession`
//! - Reliable unicast UDP button & telemetry push (`0x00A5`) bounded retry & ACK fencing
//! - USB-serial Thread dataset hex parsing & FlexTLV `0xF0` upsert round-trip

use core::convert::Infallible;

use od_device::control::{ControlCommitError, DeviceControl, DeviceIdentConfig};
use od_device::ota::NoopOtaSink;
use od_device::storage::ConfigWriteReassembler;
use od_device::{
    DisplayConfiguration, DisplaySink, PartialRect, PipeLimits, RefreshMode, SharedDevice,
};
use od_device_net::cadence::{RadioCadence, RadioCadenceConfig, RadioCadenceState};
use od_device_net::framing::StreamFrameError;
use od_device_net::session::{UdpSession, UdpStep, CMD_UPLOAD_ABORT, UDP_PEER_TIMEOUT_MS};
use od_device_net::telemetry_push::{
    decode_device_telemetry_control, encode_telemetry_push_ack, encode_telemetry_subscribe,
    TelemetryDeviceControl, TelemetryPushConfig, TelemetryPushDatagram, TelemetryPushReason,
    TelemetryPushState, CMD_TELEMETRY_PUSH, TELEMETRY_PUSH_ACK_LEN, TELEMETRY_PUSH_FRAME_LEN,
    TELEMETRY_SUBSCRIBE_LEN,
};
use od_device_net::thread_config::{
    parse_thread_dataset_hex, upsert_thread_dataset_in_flex_config, ThreadDatasetTlv,
    ThreadTransportFlags, THREAD_DATASET_TLV_ID,
};
use od_proto::config::{decode_config, ConfigError, FlexBuilder, FlexFraming, TlvView};
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;

const PANEL_W: u16 = 64;
const PANEL_H: u16 = 32;
const FRAME_BYTES: usize = (PANEL_W as usize * PANEL_H as usize) / 8; // 256 B (1bpp)

fn test_display() -> DisplayConfiguration {
    DisplayConfiguration {
        width: PANEL_W,
        height: PANEL_H,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: true,
    }
}

struct RecordingControl {
    display: DisplayConfiguration,
    config_blob: Vec<u8>,
}

impl od_device::control::BoardCrypto for RecordingControl {
    fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
        &od_crypto_rust::SoftwareAes128
    }
    fn p256_engine(&self) -> &dyn od_device::control::P256Provider {
        &od_crypto_rust::sec2::ecdh::SoftwareP256
    }
}

impl DeviceControl for RecordingControl {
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
            board: Some("od137-test"),
        }
    }

    fn current_config(&self) -> &[u8] {
        &self.config_blob
    }

    async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ControlCommitError> {
        self.config_blob = blob.to_vec();
        Ok(())
    }

    fn reboot(&mut self) -> ! {
        unreachable!("reboot not expected")
    }
}

struct RecordingSink {
    pixels: Vec<u8>,
    refreshes: usize,
    aborts: usize,
}

impl RecordingSink {
    fn new() -> Self {
        Self {
            pixels: vec![0u8; FRAME_BYTES],
            refreshes: 0,
            aborts: 0,
        }
    }
}

impl DisplaySink for RecordingSink {
    type Error = Infallible;

    async fn begin_frame(
        &mut self,
        _display: DisplayConfiguration,
        _partial_rect: Option<PartialRect>,
    ) -> Result<(), Self::Error> {
        self.pixels.fill(0);
        Ok(())
    }

    async fn write_chunk(&mut self, offset: usize, packed: &[u8]) -> Result<(), Self::Error> {
        self.pixels[offset..offset + packed.len()].copy_from_slice(packed);
        Ok(())
    }

    async fn refresh(&mut self, _mode: RefreshMode) -> Result<(), Self::Error> {
        self.refreshes += 1;
        Ok(())
    }

    async fn abort(&mut self) {
        self.aborts += 1;
    }
}

fn build_pipe_start(total_len: u32, max_frame: u16, window: u8, ack_every: u8) -> Vec<u8> {
    let mut f = Vec::with_capacity(12);
    f.extend_from_slice(&(wire::CMD_PIPE_WRITE_START as u16).to_be_bytes());
    f.push(wire::PIPE_VERSION as u8);
    f.push(0); // flags: uncompressed, GBN
    f.push(window);
    f.push(ack_every);
    f.extend_from_slice(&max_frame.to_le_bytes());
    f.extend_from_slice(&total_len.to_le_bytes());
    f
}

fn build_pipe_data(seq: u8, chunk: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(3 + chunk.len());
    f.extend_from_slice(&(wire::CMD_PIPE_WRITE_DATA as u16).to_be_bytes());
    f.push(seq);
    f.extend_from_slice(chunk);
    f
}

#[test]
fn udp_pipe_sack_recovers_from_packet_loss_and_reordering() {
    let display = test_display();
    let mut device = SharedDevice::<FRAME_BYTES>::new(display).unwrap();
    let mut sink = RecordingSink::new();
    let mut control = RecordingControl {
        display,
        config_blob: Vec::new(),
    };
    let mut ota_sink = NoopOtaSink;
    let mut cfg_writer = ConfigWriteReassembler::new();
    let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut chunk_buf = [0u8; 512];
    let mut cfg_scratch = [0u8; 512];

    // 4 chunks of 64 bytes = 256 bytes total.
    let expected: Vec<u8> = (0..FRAME_BYTES).map(|i| ((i * 37) ^ 0xA5) as u8).collect();
    let pipe_limits = PipeLimits {
        max_window: 6,
        max_ack_every: 2,
        max_frame: 67, // 3-byte header + 64-byte payload
    };
    let mut session = UdpSession::<u16>::new(UDP_PEER_TIMEOUT_MS, pipe_limits);

    let send = |session: &mut UdpSession<u16>,
                peer: u16,
                frame: &[u8],
                now: u64,
                device: &mut SharedDevice<FRAME_BYTES>,
                sink: &mut RecordingSink,
                control: &mut RecordingControl,
                ota_sink: &mut NoopOtaSink,
                cfg_writer: &mut ConfigWriteReassembler,
                cadence: &mut RadioCadence,
                chunk_buf: &mut [u8],
                cfg_scratch: &mut [u8]|
     -> (UdpStep, Vec<Vec<u8>>) {
        let mut replies = Vec::new();
        let step = futures::executor::block_on(session.handle_datagram(
            peer,
            frame,
            now,
            device,
            sink,
            control,
            ota_sink,
            cfg_writer,
            cadence,
            chunk_buf,
            cfg_scratch,
            || now,
            async |r| -> Result<(), StreamFrameError<()>> {
                replies.push(r.to_vec());
                Ok(())
            },
        ));
        (step, replies)
    };

    // 1. Start Pipe upload.
    let start = build_pipe_start(FRAME_BYTES as u32, 67, 6, 2);
    let (step, replies) = send(
        &mut session,
        1,
        &start,
        100,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut cfg_scratch,
    );
    assert_eq!(step, UdpStep::Active);
    assert_eq!(replies.len(), 1);
    assert_eq!(&replies[0][..2], &[0x00, wire::CMD_PIPE_WRITE_START as u8]);
    assert!(device.is_upload_active());

    // 2. Send seq 0 cleanly.
    let d0 = build_pipe_data(0, &expected[0..64]);
    let (step, _) = send(
        &mut session,
        1,
        &d0,
        110,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut cfg_scratch,
    );
    assert_eq!(step, UdpStep::Active);

    // 3. Simulate packet loss of seq 1 AND out-of-order arrival of seq 3 then seq 2.
    let d3 = build_pipe_data(3, &expected[192..256]);
    let d2 = build_pipe_data(2, &expected[128..192]);
    let (_, r_ooo3) = send(
        &mut session,
        1,
        &d3,
        120,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut cfg_scratch,
    );
    let (_, r_ooo2) = send(
        &mut session,
        1,
        &d2,
        130,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut cfg_scratch,
    );
    // Out-of-order datagram must elicit a SACK reporting highest contiguous seq = 0.
    let sack = r_ooo3
        .last()
        .or_else(|| r_ooo2.last())
        .expect("out-of-order data must trigger SACK");
    assert_eq!(&sack[..2], &[0x00, wire::CMD_PIPE_WRITE_DATA as u8]);
    assert_eq!(
        sack[2], 0,
        "highest contiguous seq must remain 0 while seq 1 is missing"
    );

    // 4. Retransmit seq 1, then seq 2 and seq 3 in order (Go-Back-N recovery).
    // Note: uncompressed full-frame Pipe auto-refreshes when the final byte arrives (seq 3).
    let d1 = build_pipe_data(1, &expected[64..128]);
    let (st1, _) = send(
        &mut session,
        1,
        &d1,
        140,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut cfg_scratch,
    );
    assert_eq!(st1, UdpStep::Active);
    let (st2, _) = send(
        &mut session,
        1,
        &d2,
        150,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut cfg_scratch,
    );
    assert_eq!(st2, UdpStep::Active);
    let (st3, replies) = send(
        &mut session,
        1,
        &d3,
        160,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut cfg_scratch,
    );
    assert_eq!(st3, UdpStep::Idle);
    assert!(
        replies
            .iter()
            .any(|r| r == &[0x00, wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8]),
        "expected refresh success reply on final chunk, got {replies:?}"
    );
    assert_eq!(sink.refreshes, 1);
    assert_eq!(sink.pixels, expected);
    assert!(!session.is_busy());
}

#[test]
fn udp_duplicate_control_retries_and_busy_peer_handover() {
    let display = test_display();
    let mut device = SharedDevice::<FRAME_BYTES>::new(display).unwrap();
    let mut sink = RecordingSink::new();
    let mut control = RecordingControl {
        display,
        config_blob: Vec::new(),
    };
    let mut ota_sink = NoopOtaSink;
    let mut cfg_writer = ConfigWriteReassembler::new();
    let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut chunk_buf = [0u8; 512];
    let mut cfg_scratch = [0u8; 512];
    let mut session = UdpSession::<u16>::new(
        UDP_PEER_TIMEOUT_MS,
        PipeLimits {
            max_window: 6,
            max_ack_every: 2,
            max_frame: 67,
        },
    );

    // 1. Duplicate stateless control retries (`CMD_READ_FW_VERSION`) succeed idempotently.
    let fw_cmd = (wire::CMD_FIRMWARE_VERSION as u16).to_be_bytes();
    for t in [10u64, 20] {
        let mut replies = Vec::new();
        let step = futures::executor::block_on(session.handle_datagram(
            10,
            &fw_cmd,
            t,
            &mut device,
            &mut sink,
            &mut control,
            &mut ota_sink,
            &mut cfg_writer,
            &mut cadence,
            &mut chunk_buf,
            &mut cfg_scratch,
            || t,
            async |r| -> Result<(), StreamFrameError<()>> {
                replies.push(r.to_vec());
                Ok(())
            },
        ));
        assert_eq!(step, UdpStep::Idle);
        assert_eq!(replies.len(), 1);
        assert_eq!(&replies[0][..2], &[0x00, wire::CMD_FIRMWARE_VERSION as u8]);
    }

    // 2. Peer 10 starts a Pipe upload, then sends a duplicate CMD_PIPE_WRITE_START retry.
    // The duplicate START while active must be rejected with exact RESP_NACK without
    // aborting or corrupting Peer 10's active upload session.
    let start = build_pipe_start(FRAME_BYTES as u32, 67, 6, 2);
    let mut start_replies = Vec::new();
    let step = futures::executor::block_on(session.handle_datagram(
        10,
        &start,
        100,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut cfg_scratch,
        || 100,
        async |r| -> Result<(), StreamFrameError<()>> {
            start_replies.push(r.to_vec());
            Ok(())
        },
    ));
    assert_eq!(step, UdpStep::Active);
    assert_eq!(
        &start_replies[0][..2],
        &[0x00, wire::CMD_PIPE_WRITE_START as u8]
    );

    let mut dup_replies = Vec::new();
    let step = futures::executor::block_on(session.handle_datagram(
        10,
        &start,
        150,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut cfg_scratch,
        || 150,
        async |r| -> Result<(), StreamFrameError<()>> {
            dup_replies.push(r.to_vec());
            Ok(())
        },
    ));
    assert_eq!(step, UdpStep::Active);
    assert_eq!(
        dup_replies,
        vec![vec![
            wire::RESP_NACK as u8,
            wire::CMD_PIPE_WRITE_START as u8,
            wire::OD_ERR_PANEL_BUSY as u8,
        ]]
    );
    assert!(session.is_busy());

    // 3. Competing Peer 20 is rejected with exact busy NACK (standard + OTA).
    let mut busy_replies = Vec::new();
    let step = futures::executor::block_on(session.handle_datagram(
        20,
        &fw_cmd,
        200,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut cfg_scratch,
        || 200,
        async |r| -> Result<(), StreamFrameError<()>> {
            busy_replies.push(r.to_vec());
            Ok(())
        },
    ));
    assert_eq!(step, UdpStep::Busy);
    assert_eq!(
        busy_replies,
        vec![vec![
            wire::RESP_NACK as u8,
            wire::CMD_FIRMWARE_VERSION as u8
        ]]
    );

    // 4. After UDP_PEER_TIMEOUT_MS without activity from Peer 10, Peer 20 is admitted cleanly.
    let after_timeout = 150 + UDP_PEER_TIMEOUT_MS;
    let mut handover_replies = Vec::new();
    let step = futures::executor::block_on(session.handle_datagram(
        20,
        &fw_cmd,
        after_timeout,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut cfg_scratch,
        || after_timeout,
        async |r| -> Result<(), StreamFrameError<()>> {
            handover_replies.push(r.to_vec());
            Ok(())
        },
    ));
    assert_eq!(step, UdpStep::Idle);
    assert_eq!(sink.aborts, 1, "expired Peer 10 upload must abort cleanly");
    assert_eq!(
        &handover_replies[0][..2],
        &[0x00, wire::CMD_FIRMWARE_VERSION as u8]
    );
}

#[test]
fn udp_sed_radio_cadence_fast_slow_transitions() {
    let display = test_display();
    let mut device = SharedDevice::<FRAME_BYTES>::new(display).unwrap();
    let mut sink = RecordingSink::new();
    let mut control = RecordingControl {
        display,
        config_blob: Vec::new(),
    };
    let mut ota_sink = NoopOtaSink;
    let mut cfg_writer = ConfigWriteReassembler::new();
    let cfg = RadioCadenceConfig {
        idle_poll_ms: 3_000,
        active_poll_ms: 15,
        grace_ms: 2_000,
    };
    let mut cadence = RadioCadence::new(cfg);
    let mut chunk_buf = [0u8; 512];
    let mut cfg_scratch = [0u8; 512];
    let mut session = UdpSession::<u16>::new(
        UDP_PEER_TIMEOUT_MS,
        PipeLimits {
            max_window: 6,
            max_ack_every: 1,
            max_frame: 260,
        },
    );

    // Initially Idle (3000 ms slow SED poll).
    assert_eq!(cadence.state(), RadioCadenceState::Idle);
    assert_eq!(cadence.poll_interval_ms(1_000), 3_000);

    // CMD_PIPE_WRITE_START -> Active (15 ms fast SED poll).
    let start = build_pipe_start(FRAME_BYTES as u32, 260, 4, 1);
    let step = futures::executor::block_on(session.handle_datagram(
        1,
        &start,
        1_000,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut cfg_scratch,
        || 1_000,
        async |_| -> Result<(), StreamFrameError<()>> { Ok(()) },
    ));
    assert_eq!(step, UdpStep::Active);
    assert_eq!(cadence.state(), RadioCadenceState::Active);
    assert_eq!(cadence.poll_interval_ms(5_000), 15);

    // Send chunk 0 (half frame) -> remains Active (15 ms); chunk 1 (final bytes) -> auto-refresh
    // and enters Grace (15 ms for 2000 ms), then relaxes to Idle (3000 ms) at exact deadline.
    let data0 = build_pipe_data(0, &[0x55u8; FRAME_BYTES / 2]);
    let step0 = futures::executor::block_on(session.handle_datagram(
        1,
        &data0,
        5_050,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut cfg_scratch,
        || 5_050,
        async |_| -> Result<(), StreamFrameError<()>> { Ok(()) },
    ));
    assert_eq!(step0, UdpStep::Active);
    assert_eq!(cadence.state(), RadioCadenceState::Active);

    let data1 = build_pipe_data(1, &[0xAAu8; FRAME_BYTES / 2]);
    let step1 = futures::executor::block_on(session.handle_datagram(
        1,
        &data1,
        5_100,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut cfg_scratch,
        || 5_100,
        async |_| -> Result<(), StreamFrameError<()>> { Ok(()) },
    ));
    assert_eq!(step1, UdpStep::Idle);
    assert_eq!(
        cadence.state(),
        RadioCadenceState::Grace {
            until_ms: 5_100 + 2_000
        }
    );
    assert_eq!(cadence.poll_interval_ms(7_099), 15);
    assert_eq!(cadence.poll_interval_ms(7_100), 3_000);
    assert_eq!(cadence.state(), RadioCadenceState::Idle);
}

#[test]
fn udp_telemetry_push_bounded_retries_ack_fencing_and_thresholds() {
    let mut state = TelemetryPushState::<u16>::new(TelemetryPushConfig {
        max_attempts: 3,
        initial_retry_ms: 500,
        max_retry_ms: 2_000,
        battery_delta_mv: 100,
        temp_delta_half_c: 4,
    });
    let mac = [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF];
    let msd = [0x11; 14];

    // Subscribe wire control round-trip.
    let mut sub_wire = [0u8; TELEMETRY_SUBSCRIBE_LEN];
    assert_eq!(
        encode_telemetry_subscribe(true, &mut sub_wire),
        Ok(TELEMETRY_SUBSCRIBE_LEN)
    );
    assert_eq!(
        decode_device_telemetry_control(&sub_wire),
        Ok(Some(TelemetryDeviceControl::Subscribe))
    );
    state.set_subscriber(Some(42));

    // Initial baseline sample without button edge does NOT trigger a push.
    assert!(!state.on_telemetry_sample(1_000, false, 3_900, 44, msd));
    assert_eq!(state.next_deadline_ms(), None);

    // Sub-threshold drift does NOT trigger a push.
    assert!(!state.on_telemetry_sample(2_000, false, 3_850, 46, msd));
    assert_eq!(state.next_deadline_ms(), None);

    // Button edge triggers push immediately with seq = 1.
    assert!(state.on_telemetry_sample(3_000, true, 3_850, 46, msd));
    let mut tx_buf = [0u8; TELEMETRY_PUSH_FRAME_LEN];
    let (dst1, n1) = state.poll_tx(3_000, mac, &mut tx_buf).unwrap();
    assert_eq!((dst1, n1), (42, TELEMETRY_PUSH_FRAME_LEN));
    let d1 = TelemetryPushDatagram::decode(&tx_buf).unwrap();
    assert_eq!(d1.seq, 1);
    assert_eq!(
        d1.reason,
        TelemetryPushReason(TelemetryPushReason::BUTTON_EDGE)
    );
    assert_eq!(d1.mac, mac);
    assert_eq!(d1.msd, msd);

    // Before backoff deadline, poll_tx returns None.
    assert!(state.poll_tx(3_499, mac, &mut tx_buf).is_none());

    // Simulate packet loss -> retry 2 fires at 3500 ms with identical seq = 1.
    let (dst2, _) = state.poll_tx(3_500, mac, &mut tx_buf).unwrap();
    assert_eq!(dst2, 42);
    let d2 = TelemetryPushDatagram::decode(&tx_buf).unwrap();
    assert_eq!(d2.seq, 1);

    // Wrong-peer and wrong-seq ACKs are rejected.
    assert!(!state.on_ack(99, 1));
    assert!(!state.on_ack(42, 2));
    assert!(state.has_in_flight());

    // Valid ACK clears in-flight and restores sleep deadline = None.
    let mut ack_buf = [0u8; TELEMETRY_PUSH_ACK_LEN];
    assert_eq!(
        encode_telemetry_push_ack(1, &mut ack_buf),
        Ok(TELEMETRY_PUSH_ACK_LEN)
    );
    assert_eq!(
        decode_device_telemetry_control(&ack_buf),
        Ok(Some(TelemetryDeviceControl::Ack { seq: 1 }))
    );
    assert!(state.on_ack(42, 1));
    assert!(!state.has_in_flight());
    assert_eq!(state.next_deadline_ms(), None);

    // Battery threshold crossing (-120 mV) + temp crossing (+4 half-C) triggers seq = 2
    // and exhausts cleanly after 3 unacked attempts.
    assert!(state.on_telemetry_sample(10_000, false, 3_730, 50, msd));
    assert!(state.poll_tx(10_000, mac, &mut tx_buf).is_some()); // attempt 1 -> +500
    assert!(state.poll_tx(10_500, mac, &mut tx_buf).is_some()); // attempt 2 -> +1000
    assert!(state.poll_tx(11_500, mac, &mut tx_buf).is_some()); // attempt 3 -> +2000
    assert!(state.poll_tx(13_500, mac, &mut tx_buf).is_none()); // exhausted
    assert!(!state.has_in_flight());
    assert_eq!(state.next_deadline_ms(), None);
    let _ = CMD_TELEMETRY_PUSH;
}

#[test]
fn thread_dataset_hex_and_flex_upsert_roundtrip() {
    let mut ds = [0u8; 32];
    assert_eq!(
        parse_thread_dataset_hex(b"  0e080000000000010000\r\n", &mut ds),
        Ok(10)
    );
    assert_eq!(
        &ds[..10],
        &[0x0e, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00]
    );

    // Invalid hex inputs rejected cleanly.
    assert_eq!(
        parse_thread_dataset_hex(b"", &mut ds),
        Err(ConfigError::InvalidBody)
    );
    assert_eq!(
        parse_thread_dataset_hex(b"0e0", &mut ds),
        Err(ConfigError::InvalidBody)
    );
    assert_eq!(
        parse_thread_dataset_hex(b"0eZZ", &mut ds),
        Err(ConfigError::InvalidBody)
    );
    let mut tiny = [0u8; 4];
    assert_eq!(
        parse_thread_dataset_hex(b"0e08000000", &mut tiny),
        Err(ConfigError::BufferTooShort)
    );

    // Build a base Flex config and upsert 0xF0 twice (insert then replace).
    let mut base = [0u8; 256];
    let mut b = FlexBuilder::new(&mut base).unwrap();
    let initial_tlv = ThreadDatasetTlv {
        flags: ThreadTransportFlags(ThreadTransportFlags::ENABLE_THREAD),
        idle_poll_ms: 4_000,
        active_poll_ms: 20,
        dataset: &[0xAA, 0xBB],
    };
    b.push(&initial_tlv).unwrap();
    let base_blob = b.finish().unwrap();

    let updated_tlv = ThreadDatasetTlv {
        flags: ThreadTransportFlags(
            ThreadTransportFlags::ENABLE_THREAD | ThreadTransportFlags::ENABLE_UDP_TELEMETRY,
        ),
        idle_poll_ms: 3_000,
        active_poll_ms: 15,
        dataset: &ds[..10],
    };
    let mut scratch = [0u8; 512];
    let mut out = [0u8; 512];
    let out_len =
        upsert_thread_dataset_in_flex_config(base_blob, &updated_tlv, &mut scratch, &mut out)
            .unwrap();
    let packets = decode_config(&out[..out_len]).unwrap();
    let decoded = TlvView::<FlexFraming>::new(packets)
        .get::<ThreadDatasetTlv<'_>>()
        .unwrap()
        .expect("0xF0 TLV present");
    assert_eq!(decoded, updated_tlv);
    assert_eq!(THREAD_DATASET_TLV_ID, 0xF0);
}

#[test]
fn udp_upload_abort_releases_active_peer_immediately_and_rejects_foreign_peer() {
    let display = test_display();
    let mut device = SharedDevice::<FRAME_BYTES>::new(display).unwrap();
    let mut sink = RecordingSink::new();
    let mut control = RecordingControl {
        display,
        config_blob: Vec::new(),
    };
    let mut ota_sink = NoopOtaSink;
    let mut cfg_writer = ConfigWriteReassembler::new();
    let mut cadence = RadioCadence::new(RadioCadenceConfig {
        idle_poll_ms: 3_000,
        active_poll_ms: 15,
        grace_ms: 2_000,
    });
    let mut chunk_buf = [0u8; 512];
    let mut cfg_scratch = [0u8; 512];
    let mut session = UdpSession::<u16>::new(
        UDP_PEER_TIMEOUT_MS,
        PipeLimits {
            max_window: 6,
            max_ack_every: 1,
            max_frame: 260,
        },
    );

    // Peer 1 starts a Pipe upload -> holds session & SharedDevice upload.
    let start = build_pipe_start(FRAME_BYTES as u32, 260, 4, 1);
    let step = futures::executor::block_on(session.handle_datagram(
        1,
        &start,
        1_000,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut cfg_scratch,
        || 1_000,
        async |_| -> Result<(), StreamFrameError<()>> { Ok(()) },
    ));
    assert_eq!(step, UdpStep::Active);
    assert!(session.is_busy());
    assert!(device.is_upload_active());

    // Foreign peer 2 sending CMD_UPLOAD_ABORT is rejected with Busy NACK and does NOT abort Peer 1.
    let abort_frame = [0x00u8, CMD_UPLOAD_ABORT];
    let mut foreign_reply = Vec::new();
    let step_foreign = futures::executor::block_on(session.handle_datagram(
        2,
        &abort_frame,
        1_050,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut cfg_scratch,
        || 1_050,
        async |reply| -> Result<(), StreamFrameError<()>> {
            foreign_reply.extend_from_slice(reply);
            Ok(())
        },
    ));
    assert_eq!(step_foreign, UdpStep::Busy);
    assert_eq!(foreign_reply, [wire::RESP_NACK as u8, CMD_UPLOAD_ABORT]);
    assert!(session.is_busy());
    assert!(device.is_upload_active());

    // Active peer 1 sending CMD_UPLOAD_ABORT immediately tears down the upload and releases ownership.
    let mut owner_reply = Vec::new();
    let step_abort = futures::executor::block_on(session.handle_datagram(
        1,
        &abort_frame,
        1_100,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut cfg_scratch,
        || 1_100,
        async |reply| -> Result<(), StreamFrameError<()>> {
            owner_reply.extend_from_slice(reply);
            Ok(())
        },
    ));
    assert_eq!(step_abort, UdpStep::Idle);
    assert_eq!(owner_reply, [0x00, CMD_UPLOAD_ABORT]);
    assert!(!session.is_busy());
    assert!(!device.is_upload_active());

    // Duplicate abort datagram (2nd best-effort copy) is a harmless Idle no-op.
    let mut dup_reply = Vec::new();
    let step_dup = futures::executor::block_on(session.handle_datagram(
        1,
        &abort_frame,
        1_115,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota_sink,
        &mut cfg_writer,
        &mut cadence,
        &mut chunk_buf,
        &mut cfg_scratch,
        || 1_115,
        async |reply| -> Result<(), StreamFrameError<()>> {
            dup_reply.extend_from_slice(reply);
            Ok(())
        },
    ));
    assert_eq!(step_dup, UdpStep::Idle);
    assert!(dup_reply.is_empty());
    assert!(!session.is_busy());
}
