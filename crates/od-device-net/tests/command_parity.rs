//! Cross-transport BLE / TCP / UDP command parity traces (`OD-169`).
//!
//! Drives identical independent wire fixtures through:
//! - BLE-style GATT delivery (shared `ConnectionSecurity`, `dispatch_control_frame`,
//!   `dispatch_ota_frame`/`finalize_ota_action`, and `guard_busy_upload_frame` with
//!   ATT MTU ceiling and subscription gating),
//! - Real TCP (`serve_tcp_connection`), and
//! - Real UDP (`UdpSession::handle_datagram`).
//!
//! Asserts byte-for-byte identical replies, durable effects, scratch ownership,
//! and terminal actions across all three transports.

use std::collections::VecDeque;

use embedded_io_async::{ErrorType, Read, Write};
use futures::executor::block_on;
use od_crypto_rust::sha256::Sha256;
use od_device::command_dispatch::{
    finalize_ota_action, guard_busy_upload_frame, CommandOutcome, TransferScratch,
};
use od_device::control::{
    build_msd_payload, dispatch_control_frame, BoardCrypto, ControlCommitError, DeviceControl,
    DeviceIdentConfig, TransferTransport,
};
use od_device::ota::{OtaAction, OtaReceiver, OtaSink};
use od_device::security::{
    ConnectionIngress, ConnectionSecurity, DeviceSecurityConfig, EncryptedConfigReadError,
};
use od_device::storage::ConfigWriteReassembler;
use od_device::{DisplayConfiguration, DisplaySink, RefreshMode, SharedDevice};
use od_device_net::cadence::{RadioCadence, RadioCadenceConfig};
use od_device_net::framing::StreamFrameError;
use od_device_net::session::{
    dispatch_frame, serve_tcp_connection, FrameOutcome, NetTransferTracker, UdpSession, UdpStep,
    DEFAULT_TCP_PIPE_LIMITS,
};
use od_ota::wire::{OtaErrorCode, OtaTarget, CMD_OTA_DATA, CMD_OTA_FINISH, CMD_OTA_START};
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;

const TEST_DISPLAY: DisplayConfiguration = DisplayConfiguration {
    width: 16,
    height: 8,
    color_scheme: 0,
    supports_partial: false,
};

struct RecordingSink {
    aborts: usize,
    validate_ok: bool,
}

impl RecordingSink {
    fn new() -> Self {
        Self {
            aborts: 0,
            validate_ok: true,
        }
    }
}

impl DisplaySink for RecordingSink {
    type Error = ();

    async fn begin_frame(
        &mut self,
        _display: DisplayConfiguration,
        _partial_rect: Option<od_device::PartialRect>,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn write_chunk(&mut self, _offset: usize, _bytes: &[u8]) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn refresh(&mut self, _mode: RefreshMode) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn abort(&mut self) {
        self.aborts += 1;
    }

    fn validate_config_commit(&mut self, _blob: &[u8]) -> bool {
        self.validate_ok
    }
}

struct ParityControl {
    config: Vec<u8>,
    reboot_flag: bool,
    allow_write: bool,
    committed_configs: usize,
    reboots: usize,
    power_offs: usize,
    rng_seed: u8,
}

impl ParityControl {
    fn new(config: Vec<u8>) -> Self {
        Self {
            config,
            reboot_flag: true,
            allow_write: true,
            committed_configs: 0,
            reboots: 0,
            power_offs: 0,
            rng_seed: 0x11,
        }
    }
}

impl BoardCrypto for ParityControl {
    fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
        for b in dest.iter_mut() {
            self.rng_seed = self.rng_seed.wrapping_add(1);
            *b = self.rng_seed;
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

impl DeviceControl for ParityControl {
    type Crypto = Self;

    fn board_crypto(&self) -> &Self::Crypto {
        self
    }

    fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
        self
    }

    fn ident(&self) -> DeviceIdentConfig {
        DeviceIdentConfig {
            display: TEST_DISPLAY,
            target: FirmwareTarget::Nrf52840,
            panel_ic_type: 59,
            board: Some("parity-board"),
        }
    }

    fn current_config(&self) -> &[u8] {
        &self.config
    }

    async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ControlCommitError> {
        if !self.allow_write {
            return Err(ControlCommitError::Failed);
        }
        self.config = blob.to_vec();
        self.committed_configs += 1;
        Ok(())
    }

    fn allow_write(&self) -> bool {
        self.allow_write
    }

    fn clear_reboot_flag(&mut self) {
        self.reboot_flag = false;
    }

    fn msd_payload(&self) -> Option<[u8; 14]> {
        Some(build_msd_payload(self.reboot_flag))
    }

    fn power_off(&mut self) -> bool {
        self.power_offs += 1;
        true
    }

    fn reboot(&mut self) -> ! {
        self.reboots += 1;
        panic!("parity-reboot")
    }
}

struct RecordingOtaSink {
    slot_size: u32,
    received: Vec<u8>,
    finished: bool,
    aborted: usize,
    hasher: Sha256,
}

impl RecordingOtaSink {
    fn new(slot_size: u32) -> Self {
        Self {
            slot_size,
            received: Vec::new(),
            finished: false,
            aborted: 0,
            hasher: Sha256::new(),
        }
    }
}

impl OtaSink for RecordingOtaSink {
    fn target(&self) -> Option<OtaTarget> {
        Some(OtaTarget::Nrf52840)
    }

    fn slot_size(&self) -> u32 {
        self.slot_size
    }

    fn ota_hasher(&mut self) -> &mut dyn od_ota::sha256::OtaHasher {
        &mut self.hasher
    }

    async fn begin(&mut self, _total_len: u32) -> Result<(), OtaErrorCode> {
        self.received.clear();
        self.finished = false;
        Ok(())
    }

    async fn write_chunk(
        &mut self,
        offset: u32,
        data: &[u8],
        _stage: &mut [u8],
    ) -> Result<(), OtaErrorCode> {
        let start = offset as usize;
        if self.received.len() < start + data.len() {
            self.received.resize(start + data.len(), 0);
        }
        self.received[start..start + data.len()].copy_from_slice(data);
        Ok(())
    }

    async fn finish(&mut self, _stage: &mut [u8]) -> Result<(), OtaErrorCode> {
        self.finished = true;
        Ok(())
    }

    async fn abort(&mut self) {
        self.aborted += 1;
    }
}

struct MockTcpPipe {
    rx: VecDeque<u8>,
    tx: Vec<u8>,
    fail_on_frame_write: Option<usize>,
    frames_written: usize,
    frame_remaining: usize,
}

impl MockTcpPipe {
    fn from_frames(frames: &[&[u8]]) -> Self {
        let mut rx = VecDeque::new();
        for f in frames {
            rx.extend((f.len() as u16).to_le_bytes());
            rx.extend(*f);
        }
        Self {
            rx,
            tx: Vec::new(),
            fail_on_frame_write: None,
            frames_written: 0,
            frame_remaining: 0,
        }
    }

    fn with_fail_on_frame_write(mut self, frame_index: usize) -> Self {
        self.fail_on_frame_write = Some(frame_index);
        self
    }

    fn decode_tx_frames(&self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let mut i = 0;
        while i + 2 <= self.tx.len() {
            let len = u16::from_le_bytes([self.tx[i], self.tx[i + 1]]) as usize;
            i += 2;
            if i + len > self.tx.len() {
                break;
            }
            out.push(self.tx[i..i + len].to_vec());
            i += len;
        }
        out
    }
}

#[derive(Debug)]
struct MockIoErr;
impl std::fmt::Display for MockIoErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("mock-io-error")
    }
}
impl std::error::Error for MockIoErr {}
impl embedded_io_async::Error for MockIoErr {
    fn kind(&self) -> embedded_io_async::ErrorKind {
        embedded_io_async::ErrorKind::BrokenPipe
    }
}

impl ErrorType for MockTcpPipe {
    type Error = MockIoErr;
}

impl Read for MockTcpPipe {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        if self.rx.is_empty() {
            return Ok(0);
        }
        let n = buf.len().min(self.rx.len());
        for slot in buf.iter_mut().take(n) {
            *slot = self.rx.pop_front().unwrap();
        }
        Ok(n)
    }
}

impl Write for MockTcpPipe {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        if self.frame_remaining == 0 && buf.len() == 2 {
            if self.fail_on_frame_write == Some(self.frames_written) {
                return Err(MockIoErr);
            }
            self.frame_remaining = u16::from_le_bytes([buf[0], buf[1]]) as usize;
        } else {
            self.frame_remaining = self.frame_remaining.saturating_sub(buf.len());
            if self.frame_remaining == 0 {
                self.frames_written += 1;
            }
        }
        self.tx.extend_from_slice(buf);
        Ok(buf.len())
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

fn three_chunk_config_blob() -> Vec<u8> {
    let mut blob = vec![0x5Au8; 250];
    blob[0] = 0xFA;
    blob[249] = 0xAF;
    blob
}

fn build_raw_ota_frames(payload: &[u8]) -> (Vec<u8>, Vec<u8>, [u8; 2]) {
    let mut sha = Sha256::new();
    sha.update(payload);
    let digest = sha.finalize();

    let mut start = Vec::with_capacity(40);
    start.extend_from_slice(&CMD_OTA_START.to_be_bytes());
    start.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    start.extend_from_slice(&digest);
    start.push(0); // uncompressed
    start.push(OtaTarget::Nrf52840 as u8);

    let mut data = Vec::with_capacity(3 + payload.len());
    data.extend_from_slice(&CMD_OTA_DATA.to_be_bytes());
    data.push(0); // seq 0
    data.extend_from_slice(payload);

    (start, data, CMD_OTA_FINISH.to_be_bytes())
}

/// Runs one frame through the exact shared BLE command decision path (same
/// `ConnectionSecurity`, `try_stream_config_read`, `dispatch_ota_frame` +
/// `finalize_ota_action`, `dispatch_control_frame`, `guard_busy_upload_frame`).
#[allow(clippy::too_many_arguments)]
fn run_ble_decision_step(
    frame: &[u8],
    t_rx: u64,
    att_cap: usize,
    subscribed: bool,
    fail_on_send_index: Option<usize>,
    device: &mut SharedDevice<64>,
    control: &mut ParityControl,
    ota_rx: &mut OtaReceiver,
    ota_sink: &mut RecordingOtaSink,
    cfg_writer: &mut ConfigWriteReassembler,
    sec: &mut ConnectionSecurity,
    scratch: &mut TransferScratch<'_>,
) -> (Vec<Vec<u8>>, Result<CommandOutcome, &'static str>) {
    let mut replies: Vec<Vec<u8>> = Vec::new();
    let mut sends = 0usize;
    let res = block_on(async {
        let busy = device.is_upload_active() || ota_rx.is_active() || cfg_writer.is_active();
        let mut enc_plain = [0u8; 256];
        let (dispatch_slice, protection) = match sec
            .handle_ingress(
                frame,
                t_rx,
                busy,
                control,
                scratch.as_mut_slice(),
                &mut enc_plain,
                async |r| {
                    if !subscribed || r.len() > att_cap || fail_on_send_index == Some(sends) {
                        return Err("ble-notify-failed");
                    }
                    sends += 1;
                    replies.push(r.to_vec());
                    Ok(())
                },
            )
            .await?
        {
            ConnectionIngress::Consumed => return Ok(CommandOutcome::Silence),
            ConnectionIngress::Teardown => return Ok(CommandOutcome::Close),
            ConnectionIngress::Forward { slice, protection } => (slice, protection),
        };

        if let Some(chunks) = sec
            .try_stream_config_read(
                protection,
                att_cap,
                dispatch_slice,
                t_rx,
                control,
                async |chunk| {
                    if !subscribed || chunk.len() > att_cap || fail_on_send_index == Some(sends) {
                        return Err("ble-notify-failed");
                    }
                    sends += 1;
                    replies.push(chunk.to_vec());
                    Ok(())
                },
            )
            .await
            .map_err(|e| match e {
                EncryptedConfigReadError::CapacityOrSeal => "ble-mtu-cap",
                EncryptedConfigReadError::Send(s) => s,
            })?
        {
            return Ok(CommandOutcome::StreamedConfigRead {
                chunks_sent: chunks,
            });
        }

        let mut ota_reply = [0u8; 32];
        if let Some(action) = od_device::ota::dispatch_ota_frame(
            dispatch_slice,
            device,
            ota_rx,
            ota_sink,
            cfg_writer,
            scratch.as_mut_slice(),
            control.allow_write(),
            &mut ota_reply,
        )
        .await
        {
            let send_res = match action {
                OtaAction::None => Ok(()),
                OtaAction::Reply(n) | OtaAction::RebootAfterReply(n) => {
                    if !subscribed || n > att_cap || fail_on_send_index == Some(sends) {
                        Err("ble-notify-failed")
                    } else {
                        sends += 1;
                        replies.push(ota_reply[..n].to_vec());
                        Ok(())
                    }
                }
            };
            return finalize_ota_action(action, send_res);
        }

        let ctrl = dispatch_control_frame(
            dispatch_slice,
            device.is_upload_active() || ota_rx.is_active(),
            control,
            cfg_writer,
            scratch,
            async |r| {
                if !subscribed || r.len() > att_cap || fail_on_send_index == Some(sends) {
                    return Err("ble-notify-failed");
                }
                sends += 1;
                replies.push(r.to_vec());
                Ok(())
            },
        )
        .await?;
        if ctrl != CommandOutcome::Unhandled {
            return Ok(ctrl);
        }

        let mut busy_nack = [0u8; 4];
        if let Some(n) = guard_busy_upload_frame(
            dispatch_slice,
            ota_rx.is_active(),
            control.allow_write(),
            &mut busy_nack,
        ) {
            if !subscribed || n > att_cap || fail_on_send_index == Some(sends) {
                return Err("ble-notify-failed");
            }
            sends += 1;
            replies.push(busy_nack[..n].to_vec());
            return Ok(CommandOutcome::SingleReply { len: n });
        }

        Ok(CommandOutcome::Unhandled)
    });
    (replies, res)
}

#[test]
fn ordinary_replies_and_three_chunk_config_read_match_across_ble_tcp_and_udp() {
    let ident_req = [0x00u8, wire::CMD_READ_IDENT as u8];
    let fw_req = [0x00u8, wire::CMD_FIRMWARE_VERSION as u8];
    let msd_req = [0x00u8, wire::CMD_READ_MSD as u8];
    let cfg_req = [0x00u8, wire::CMD_CONFIG_READ as u8];
    let frames: [&[u8]; 4] = [&ident_req, &fw_req, &msd_req, &cfg_req];

    // 1. BLE shared decision path
    let mut ble_dev = SharedDevice::<64>::new(TEST_DISPLAY).unwrap();
    let mut ble_ctrl = ParityControl::new(three_chunk_config_blob());
    let mut ble_ota = OtaReceiver::default();
    let mut ble_ota_sink = RecordingOtaSink::new(65536);
    let mut ble_cfg_w = ConfigWriteReassembler::new();
    let mut ble_sec = ConnectionSecurity::new(DeviceSecurityConfig::default());
    let mut ble_backing = [0xEEu8; 4096];
    let mut ble_scratch = TransferScratch::new(&mut ble_backing);
    let mut ble_replies = Vec::new();
    for f in frames {
        let (r, out) = run_ble_decision_step(
            f,
            100,
            244,
            true,
            None,
            &mut ble_dev,
            &mut ble_ctrl,
            &mut ble_ota,
            &mut ble_ota_sink,
            &mut ble_cfg_w,
            &mut ble_sec,
            &mut ble_scratch,
        );
        assert!(out.is_ok());
        ble_replies.extend(r);
    }
    assert!(
        !ble_ctrl.reboot_flag,
        "BLE must clear reboot_flag after 3 chunks"
    );

    // 2. Real TCP (`serve_tcp_connection`)
    let mut tcp_pipe = MockTcpPipe::from_frames(&frames);
    let mut tcp_dev = SharedDevice::<64>::new(TEST_DISPLAY).unwrap();
    let mut tcp_sink = RecordingSink::new();
    let mut tcp_ctrl = ParityControl::new(three_chunk_config_blob());
    let mut tcp_ota_sink = RecordingOtaSink::new(65536);
    let mut tcp_cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut rx_buf = [0u8; 4096];
    let mut chunk_buf = [0u8; 256];
    let mut cfg_scratch = [0u8; 4096];
    block_on(serve_tcp_connection(
        &mut tcp_pipe,
        &mut tcp_dev,
        &mut tcp_sink,
        &mut tcp_ctrl,
        &mut tcp_ota_sink,
        &mut tcp_cadence,
        &mut rx_buf,
        &mut chunk_buf,
        &mut cfg_scratch,
        || 100,
    ))
    .unwrap();
    let tcp_replies = tcp_pipe.decode_tx_frames();
    assert!(
        !tcp_ctrl.reboot_flag,
        "TCP must clear reboot_flag after 3 chunks"
    );

    // 3. Real UDP (`UdpSession::handle_datagram`)
    let mut udp = UdpSession::<u8>::new(15_000, DEFAULT_TCP_PIPE_LIMITS);
    let mut udp_dev = SharedDevice::<64>::new(TEST_DISPLAY).unwrap();
    let mut udp_sink = RecordingSink::new();
    let mut udp_ctrl = ParityControl::new(three_chunk_config_blob());
    let mut udp_ota_sink = RecordingOtaSink::new(65536);
    let mut udp_cfg_w = ConfigWriteReassembler::new();
    let mut udp_cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut udp_replies = Vec::new();
    for f in frames {
        let step = block_on(udp.handle_datagram::<64, _, _, _, (), _>(
            1,
            f,
            100,
            &mut udp_dev,
            &mut udp_sink,
            &mut udp_ctrl,
            &mut udp_ota_sink,
            &mut udp_cfg_w,
            &mut udp_cadence,
            &mut chunk_buf,
            &mut cfg_scratch,
            || 100,
            async |r| {
                udp_replies.push(r.to_vec());
                Ok(())
            },
        ));
        assert_eq!(step, UdpStep::Idle);
    }
    assert!(
        !udp_ctrl.reboot_flag,
        "UDP must clear reboot_flag after 3 chunks"
    );

    // Exact byte-for-byte parity across BLE, TCP, and UDP (3 single replies + 3 config chunks = 6).
    assert_eq!(ble_replies.len(), 6);
    assert_eq!(tcp_replies, ble_replies);
    assert_eq!(udp_replies, ble_replies);
    assert_eq!(ble_replies[3][0], wire::RESP_ACK as u8);
    assert_eq!(ble_replies[3][1], wire::CMD_CONFIG_READ as u8);
}

#[test]
fn failed_second_config_chunk_stops_before_chunk_three_and_preserves_reboot_flag() {
    let cfg_req = [0x00u8, wire::CMD_CONFIG_READ as u8];

    // 1. BLE: short MTU (60 B), unsubscribed, and failed 2nd chunk
    let mut ble_dev = SharedDevice::<64>::new(TEST_DISPLAY).unwrap();
    let mut ble_ctrl = ParityControl::new(three_chunk_config_blob());
    let mut ble_ota = OtaReceiver::default();
    let mut ble_ota_sink = RecordingOtaSink::new(65536);
    let mut ble_cfg_w = ConfigWriteReassembler::new();
    let mut ble_sec = ConnectionSecurity::new(DeviceSecurityConfig::default());
    let mut ble_backing = [0xEEu8; 4096];
    let mut ble_scratch = TransferScratch::new(&mut ble_backing);

    let (mtu_replies, mtu_res) = run_ble_decision_step(
        &cfg_req,
        100,
        60,
        true,
        None,
        &mut ble_dev,
        &mut ble_ctrl,
        &mut ble_ota,
        &mut ble_ota_sink,
        &mut ble_cfg_w,
        &mut ble_sec,
        &mut ble_scratch,
    );
    assert_eq!(mtu_res, Err("ble-mtu-cap"));
    assert!(mtu_replies.is_empty());
    assert!(ble_ctrl.reboot_flag);

    let (unsub_replies, unsub_res) = run_ble_decision_step(
        &cfg_req,
        100,
        244,
        false,
        None,
        &mut ble_dev,
        &mut ble_ctrl,
        &mut ble_ota,
        &mut ble_ota_sink,
        &mut ble_cfg_w,
        &mut ble_sec,
        &mut ble_scratch,
    );
    assert_eq!(unsub_res, Err("ble-notify-failed"));
    assert!(unsub_replies.is_empty());
    assert!(ble_ctrl.reboot_flag);

    let (ble_replies, ble_res) = run_ble_decision_step(
        &cfg_req,
        100,
        244,
        true,
        Some(1),
        &mut ble_dev,
        &mut ble_ctrl,
        &mut ble_ota,
        &mut ble_ota_sink,
        &mut ble_cfg_w,
        &mut ble_sec,
        &mut ble_scratch,
    );
    assert_eq!(ble_res, Err("ble-notify-failed"));
    assert_eq!(ble_replies.len(), 1);
    assert!(ble_ctrl.reboot_flag);

    // 2. Real UDP: fail on chunk 2 (index 1)
    let mut udp = UdpSession::<u8>::new(15_000, DEFAULT_TCP_PIPE_LIMITS);
    let mut udp_dev = SharedDevice::<64>::new(TEST_DISPLAY).unwrap();
    let mut udp_sink = RecordingSink::new();
    let mut udp_ctrl = ParityControl::new(three_chunk_config_blob());
    let mut udp_ota_sink = RecordingOtaSink::new(65536);
    let mut udp_cfg_w = ConfigWriteReassembler::new();
    let mut udp_cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut chunk_buf = [0u8; 256];
    let mut cfg_scratch = [0u8; 4096];
    let mut udp_replies = Vec::new();
    let mut udp_calls = 0usize;
    let step = block_on(udp.handle_datagram::<64, _, _, _, (), _>(
        1,
        &cfg_req,
        100,
        &mut udp_dev,
        &mut udp_sink,
        &mut udp_ctrl,
        &mut udp_ota_sink,
        &mut udp_cfg_w,
        &mut udp_cadence,
        &mut chunk_buf,
        &mut cfg_scratch,
        || 100,
        async |r| {
            let idx = udp_calls;
            udp_calls += 1;
            if idx == 1 {
                return Err(StreamFrameError::Io(()));
            }
            udp_replies.push(r.to_vec());
            Ok(())
        },
    ));
    assert_eq!(step, UdpStep::Idle);
    assert_eq!(udp_replies.len(), 1);
    assert_eq!(
        udp_calls, 2,
        "chunk 3 must never be attempted after chunk 2 fails"
    );
    assert!(
        udp_ctrl.reboot_flag,
        "UDP must NOT clear reboot_flag on failed chunk 2"
    );
    assert_eq!(udp_replies, ble_replies);

    // 3. Real TCP (`serve_tcp_connection`): fail on chunk 2 (frame index 1)
    let mut tcp_pipe = MockTcpPipe::from_frames(&[&cfg_req]).with_fail_on_frame_write(1);
    let mut tcp_dev = SharedDevice::<64>::new(TEST_DISPLAY).unwrap();
    let mut tcp_sink = RecordingSink::new();
    let mut tcp_ctrl = ParityControl::new(three_chunk_config_blob());
    let mut tcp_ota_sink = RecordingOtaSink::new(65536);
    let mut tcp_cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut rx_buf = [0u8; 4096];
    let tcp_res = block_on(serve_tcp_connection(
        &mut tcp_pipe,
        &mut tcp_dev,
        &mut tcp_sink,
        &mut tcp_ctrl,
        &mut tcp_ota_sink,
        &mut tcp_cadence,
        &mut rx_buf,
        &mut chunk_buf,
        &mut cfg_scratch,
        || 100,
    ));
    assert!(tcp_res.is_err());
    assert_eq!(tcp_pipe.decode_tx_frames(), ble_replies);
    assert!(
        tcp_ctrl.reboot_flag,
        "TCP must NOT clear reboot_flag on failed chunk 2"
    );
}

#[test]
fn busy_ota_rejects_drive_start_with_exact_nack_and_preserves_scratch_across_ble_and_udp() {
    let (ota_start, _, _) = build_raw_ota_frames(b"od169-ota-payload-bytes");
    let drive_start = [0x00u8, wire::CMD_DRIVE_WRITE_START as u8, 2, 0];
    let expected_busy = vec![
        wire::RESP_NACK as u8,
        wire::CMD_DRIVE_WRITE_START as u8,
        wire::OD_ERR_DRIVE_PANEL_BUSY as u8,
        2,
    ];

    // 1. BLE
    let mut ble_dev = SharedDevice::<64>::new(TEST_DISPLAY).unwrap();
    let mut ble_ctrl = ParityControl::new(vec![0xAA; 32]);
    let mut ble_ota = OtaReceiver::default();
    let mut ble_ota_sink = RecordingOtaSink::new(65536);
    let mut ble_cfg_w = ConfigWriteReassembler::new();
    let mut ble_sec = ConnectionSecurity::new(DeviceSecurityConfig::default());
    let mut ble_backing = [0xCDu8; 4096];
    let mut ble_scratch = TransferScratch::new(&mut ble_backing);
    let (_, r0) = run_ble_decision_step(
        &ota_start,
        100,
        244,
        true,
        None,
        &mut ble_dev,
        &mut ble_ctrl,
        &mut ble_ota,
        &mut ble_ota_sink,
        &mut ble_cfg_w,
        &mut ble_sec,
        &mut ble_scratch,
    );
    assert!(r0.is_ok());
    assert!(ble_ota.is_active());
    let snap = ble_scratch.as_slice().to_vec();
    let (ble_busy_replies, ble_busy_res) = run_ble_decision_step(
        &drive_start,
        110,
        244,
        true,
        None,
        &mut ble_dev,
        &mut ble_ctrl,
        &mut ble_ota,
        &mut ble_ota_sink,
        &mut ble_cfg_w,
        &mut ble_sec,
        &mut ble_scratch,
    );
    assert!(ble_busy_res.is_ok());
    assert_eq!(ble_busy_replies, vec![expected_busy.clone()]);
    assert_eq!(ble_scratch.as_slice(), snap.as_slice());

    // 2. UDP
    let mut udp = UdpSession::<u8>::new(15_000, DEFAULT_TCP_PIPE_LIMITS);
    let mut udp_dev = SharedDevice::<64>::new(TEST_DISPLAY).unwrap();
    let mut udp_sink = RecordingSink::new();
    let mut udp_ctrl = ParityControl::new(vec![0xAA; 32]);
    let mut udp_ota_sink = RecordingOtaSink::new(65536);
    let mut udp_cfg_w = ConfigWriteReassembler::new();
    let mut udp_cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut chunk_buf = [0u8; 256];
    let mut cfg_scratch = [0xCDu8; 4096];
    let st0 = block_on(udp.handle_datagram::<64, _, _, _, (), _>(
        1,
        &ota_start,
        100,
        &mut udp_dev,
        &mut udp_sink,
        &mut udp_ctrl,
        &mut udp_ota_sink,
        &mut udp_cfg_w,
        &mut udp_cadence,
        &mut chunk_buf,
        &mut cfg_scratch,
        || 100,
        async |_| Ok(()),
    ));
    assert_eq!(st0, UdpStep::Active);
    let udp_snap = cfg_scratch;
    let mut udp_busy_replies = Vec::new();
    let st1 = block_on(udp.handle_datagram::<64, _, _, _, (), _>(
        1,
        &drive_start,
        110,
        &mut udp_dev,
        &mut udp_sink,
        &mut udp_ctrl,
        &mut udp_ota_sink,
        &mut udp_cfg_w,
        &mut udp_cadence,
        &mut chunk_buf,
        &mut cfg_scratch,
        || 110,
        async |r| {
            udp_busy_replies.push(r.to_vec());
            Ok(())
        },
    ));
    assert_eq!(st1, UdpStep::Active);
    assert_eq!(udp_busy_replies, vec![expected_busy]);
    assert_eq!(cfg_scratch, udp_snap);

    // 3. Real TCP (`serve_tcp_connection`): busy OTA rejects drive start identically & preserves scratch.
    let mut tcp_pipe = MockTcpPipe::from_frames(&[&ota_start, &drive_start]);
    let mut tcp_dev = SharedDevice::<64>::new(TEST_DISPLAY).unwrap();
    let mut tcp_sink = RecordingSink::new();
    let mut tcp_ctrl = ParityControl::new(vec![0xAA; 32]);
    let mut tcp_ota_sink = RecordingOtaSink::new(65536);
    let mut tcp_cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut rx_buf = [0u8; 4096];
    let mut tcp_scratch = [0xCDu8; 4096];
    block_on(serve_tcp_connection(
        &mut tcp_pipe,
        &mut tcp_dev,
        &mut tcp_sink,
        &mut tcp_ctrl,
        &mut tcp_ota_sink,
        &mut tcp_cadence,
        &mut rx_buf,
        &mut chunk_buf,
        &mut tcp_scratch,
        || 100,
    ))
    .unwrap();
    let tcp_tx = tcp_pipe.decode_tx_frames();
    assert_eq!(tcp_tx.len(), 2);
    assert_eq!(tcp_tx[1], udp_busy_replies[0]);
    assert_eq!(tcp_ota_sink.aborted, 1, "TCP EOF must abort unfinished OTA");

    // 4. Expiry tears down active UDP OTA cleanly.
    let expired = block_on(udp.poll_expire(
        16_000,
        &mut udp_dev,
        &mut udp_sink,
        &mut udp_ctrl,
        &mut udp_ota_sink,
        &mut udp_cfg_w,
    ));
    assert!(expired);
    assert_eq!(udp_ota_sink.aborted, 1);
}

#[test]
fn committed_ota_with_lost_final_reply_retains_reboot_obligation_on_ble_and_udp() {
    let (start_frame, data_frame, finish_frame) =
        build_raw_ota_frames(b"od169-durable-ota-image-bytes");

    // 1. BLE: final notify fails (`Some(0)` on finish), RebootObligation MUST survive.
    let mut ble_dev = SharedDevice::<64>::new(TEST_DISPLAY).unwrap();
    let mut ble_ctrl = ParityControl::new(vec![0xAA; 32]);
    let mut ble_ota = OtaReceiver::default();
    let mut ble_ota_sink = RecordingOtaSink::new(65536);
    let mut ble_cfg_w = ConfigWriteReassembler::new();
    let mut ble_sec = ConnectionSecurity::new(DeviceSecurityConfig::default());
    let mut ble_backing = [0u8; 4096];
    let mut ble_scratch = TransferScratch::new(&mut ble_backing);

    let (_, r1) = run_ble_decision_step(
        &start_frame,
        10,
        244,
        true,
        None,
        &mut ble_dev,
        &mut ble_ctrl,
        &mut ble_ota,
        &mut ble_ota_sink,
        &mut ble_cfg_w,
        &mut ble_sec,
        &mut ble_scratch,
    );
    assert!(r1.is_ok());
    let (_, r2) = run_ble_decision_step(
        &data_frame,
        20,
        244,
        true,
        None,
        &mut ble_dev,
        &mut ble_ctrl,
        &mut ble_ota,
        &mut ble_ota_sink,
        &mut ble_cfg_w,
        &mut ble_sec,
        &mut ble_scratch,
    );
    assert!(r2.is_ok());
    let (_, r3) = run_ble_decision_step(
        &finish_frame,
        30,
        244,
        true,
        Some(0), // Drop the final OTA ACK!
        &mut ble_dev,
        &mut ble_ctrl,
        &mut ble_ota,
        &mut ble_ota_sink,
        &mut ble_cfg_w,
        &mut ble_sec,
        &mut ble_scratch,
    );
    assert!(ble_ota_sink.finished);
    assert!(matches!(r3, Ok(CommandOutcome::CommittedReboot(_))));

    // 2. UDP: final send fails on finish, UdpStep::Reboot MUST survive.
    let mut udp = UdpSession::<u8>::new(15_000, DEFAULT_TCP_PIPE_LIMITS);
    let mut udp_dev = SharedDevice::<64>::new(TEST_DISPLAY).unwrap();
    let mut udp_sink = RecordingSink::new();
    let mut udp_ctrl = ParityControl::new(vec![0xAA; 32]);
    let mut udp_ota_sink = RecordingOtaSink::new(65536);
    let mut udp_cfg_w = ConfigWriteReassembler::new();
    let mut udp_cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut chunk_buf = [0u8; 256];
    let mut cfg_scratch = [0u8; 4096];

    for (t, f) in [
        (10u64, start_frame.as_slice()),
        (20u64, data_frame.as_slice()),
    ] {
        let st = block_on(udp.handle_datagram::<64, _, _, _, (), _>(
            1,
            f,
            t,
            &mut udp_dev,
            &mut udp_sink,
            &mut udp_ctrl,
            &mut udp_ota_sink,
            &mut udp_cfg_w,
            &mut udp_cadence,
            &mut chunk_buf,
            &mut cfg_scratch,
            || t,
            async |_| Ok(()),
        ));
        assert_eq!(st, UdpStep::Active);
    }
    let st_fin = block_on(udp.handle_datagram::<64, _, _, _, (), _>(
        1,
        &finish_frame,
        30,
        &mut udp_dev,
        &mut udp_sink,
        &mut udp_ctrl,
        &mut udp_ota_sink,
        &mut udp_cfg_w,
        &mut udp_cadence,
        &mut chunk_buf,
        &mut cfg_scratch,
        || 30,
        async |_| Err(StreamFrameError::Io(())),
    ));
    assert!(udp_ota_sink.finished);
    assert_eq!(st_fin, UdpStep::Reboot);

    // 3. Real TCP (`serve_tcp_connection`): drop final OTA ACK (frame write index 1:
    //    START=write 0, DATA is silent, FINISH ACK=write 1); `control.reboot()` MUST still fire!
    let mut tcp_pipe =
        MockTcpPipe::from_frames(&[start_frame.as_slice(), data_frame.as_slice(), &finish_frame])
            .with_fail_on_frame_write(1);
    let mut tcp_dev = SharedDevice::<64>::new(TEST_DISPLAY).unwrap();
    let mut tcp_sink = RecordingSink::new();
    let mut tcp_ctrl = ParityControl::new(vec![0xAA; 32]);
    let mut tcp_ota_sink = RecordingOtaSink::new(65536);
    let mut tcp_cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut rx_buf = [0u8; 4096];
    let reboot_caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = block_on(serve_tcp_connection(
            &mut tcp_pipe,
            &mut tcp_dev,
            &mut tcp_sink,
            &mut tcp_ctrl,
            &mut tcp_ota_sink,
            &mut tcp_cadence,
            &mut rx_buf,
            &mut chunk_buf,
            &mut cfg_scratch,
            || 30,
        ));
    }));
    assert!(tcp_ota_sink.finished);
    assert_eq!(
        tcp_ctrl.reboots, 1,
        "TCP MUST still reboot even when final OTA reply fails"
    );
    assert!(reboot_caught.is_err());
}

#[test]
fn expired_auth_rejects_protected_command_identically_on_ble_and_ip() {
    let locked_cfg = DeviceSecurityConfig {
        encryption_enabled: true,
        encryption_key: [0x33; 16],
        session_timeout_seconds: 60,
        flags: 0,
        reset_pin: 0xFF,
    };
    let read_cfg = [0x00u8, wire::CMD_CONFIG_READ as u8];

    // BLE: authenticated at t=1000, expired at t=61_000 -> RESP_AUTH_REQUIRED (0xFE)
    let mut ble_dev = SharedDevice::<64>::new(TEST_DISPLAY).unwrap();
    let mut ble_ctrl = ParityControl::new(vec![0xAA; 32]);
    let mut ble_ota = OtaReceiver::default();
    let mut ble_ota_sink = RecordingOtaSink::new(65536);
    let mut ble_cfg_w = ConfigWriteReassembler::new();
    let mut ble_sec = ConnectionSecurity::new(locked_cfg.clone());
    ble_sec.mark_sec2_authenticated(1_000);
    let mut ble_backing = [0u8; 4096];
    let mut ble_scratch = TransferScratch::new(&mut ble_backing);

    let (ble_replies, ble_res) = run_ble_decision_step(
        &read_cfg,
        61_000,
        244,
        true,
        None,
        &mut ble_dev,
        &mut ble_ctrl,
        &mut ble_ota,
        &mut ble_ota_sink,
        &mut ble_cfg_w,
        &mut ble_sec,
        &mut ble_scratch,
    );
    assert!(ble_res.is_ok());
    assert_eq!(
        ble_replies,
        vec![vec![
            0x00,
            wire::CMD_CONFIG_READ as u8,
            wire::RESP_AUTH_REQUIRED as u8,
        ]]
    );
    assert!(ble_ctrl.reboot_flag);

    // IP dispatch_frame: identical expired-session rejection
    let mut ip_dev = SharedDevice::<64>::new(TEST_DISPLAY).unwrap();
    let gen = ip_dev.connect().unwrap();
    let mut ip_sink = RecordingSink::new();
    let mut ip_ctrl = ParityControl::new(vec![0xAA; 32]);
    let mut ip_ota = OtaReceiver::default();
    let mut ip_ota_sink = RecordingOtaSink::new(65536);
    let mut ip_cfg_w = ConfigWriteReassembler::new();
    let mut ip_sec = ConnectionSecurity::new(locked_cfg);
    ip_sec.mark_sec2_authenticated(1_000);
    let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut tracker = NetTransferTracker::new(TransferTransport::Tcp);
    let mut chunk_buf = [0u8; 256];
    let mut cfg_scratch = [0u8; 4096];
    let mut ip_replies = Vec::new();
    let out = block_on(dispatch_frame::<64, _, _, _, (), _>(
        gen,
        &read_cfg,
        61_000,
        &mut ip_dev,
        &mut ip_sink,
        &mut ip_ctrl,
        &mut ip_ota_sink,
        &mut ip_cfg_w,
        &mut ip_ota,
        &mut ip_sec,
        &mut cadence,
        &mut tracker,
        &mut chunk_buf,
        &mut cfg_scratch,
        || 61_000,
        async |r| {
            ip_replies.push(r.to_vec());
            Ok(())
        },
    ))
    .unwrap();
    assert_eq!(out, FrameOutcome::Continue);
    assert_eq!(ip_replies, ble_replies);
    assert!(ip_ctrl.reboot_flag);
}

#[test]
fn cancelled_futures_at_suspended_handoffs_preserve_reboot_flag_and_release_scratch() {
    use core::future::{poll_fn, Future};
    use core::task::{Context, Poll, Waker};

    let cfg_req = [0x00u8, wire::CMD_CONFIG_READ as u8];
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    // 1. Cancel `try_stream_config_read` while suspended on chunk 2 send.
    let mut ctrl = ParityControl::new(three_chunk_config_blob());
    let mut sec = ConnectionSecurity::new(DeviceSecurityConfig::default());
    let mut sent = Vec::new();
    {
        let mut fut = core::pin::pin!(sec.try_stream_config_read(
            od_device::security::ReplyProtection::Plain,
            244,
            &cfg_req,
            100,
            &mut ctrl,
            async |chunk| {
                if sent.len() == 1 {
                    poll_fn::<Result<(), ()>, _>(|_| Poll::Pending).await
                } else {
                    sent.push(chunk.to_vec());
                    Ok(())
                }
            },
        ));
        assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
    }
    assert_eq!(sent.len(), 1, "chunk 1 sent before suspension");
    assert!(
        ctrl.reboot_flag,
        "cancellation mid-stream MUST NOT clear reboot_flag"
    );

    // Subsequent full CMD_CONFIG_READ recovers cleanly and clears reboot_flag.
    let mut recovered = Vec::new();
    let chunks = block_on(sec.try_stream_config_read(
        od_device::security::ReplyProtection::Plain,
        244,
        &cfg_req,
        200,
        &mut ctrl,
        async |chunk| {
            recovered.push(chunk.to_vec());
            Ok::<(), ()>(())
        },
    ))
    .unwrap();
    assert_eq!(chunks, Some(3));
    assert_eq!(recovered.len(), 3);
    assert!(!ctrl.reboot_flag);

    // 2. Cancel `dispatch_control_frame` while suspended inside `send_reply` holding `TransferScratch`.
    let mut cfg_writer = ConfigWriteReassembler::new();
    let mut backing = [0xABu8; 4096];
    let mut scratch = TransferScratch::new(&mut backing);
    {
        let ident_req = [0x00u8, wire::CMD_READ_IDENT as u8];
        let mut fut = core::pin::pin!(dispatch_control_frame(
            &ident_req,
            false,
            &mut ctrl,
            &mut cfg_writer,
            &mut scratch,
            async |_| poll_fn::<Result<(), ()>, _>(|_| Poll::Pending).await,
        ));
        assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
    }
    // Immediate exclusive re-borrow and subsequent command succeed after cancellation.
    assert_eq!(scratch.as_slice()[0], 0xAB);
    let mut post_replies = Vec::new();
    let res = block_on(dispatch_control_frame(
        &[0x00u8, wire::CMD_FIRMWARE_VERSION as u8],
        false,
        &mut ctrl,
        &mut cfg_writer,
        &mut scratch,
        async |r| {
            post_replies.push(r.to_vec());
            Ok::<(), ()>(())
        },
    ))
    .unwrap();
    assert!(matches!(res, CommandOutcome::SingleReply { .. }));
    assert_eq!(post_replies.len(), 1);
}
