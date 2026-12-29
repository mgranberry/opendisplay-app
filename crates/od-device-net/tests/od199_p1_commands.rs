//! End-to-end integration tests for `OD-199` everyday P1 firmware commands
//! (`CMD_DEEP_SLEEP`, `CMD_CONFIG_CLEAR`, `CMD_ENTER_DFU`, `CMD_LED_ACTIVATE`,
//! `CMD_LED_STOP`, `CMD_BUZZER`) exercised through real `od-device-net`
//! `dispatch_frame` and `ConnectionSecurity`.

use core::num::{NonZeroU16, NonZeroU32};

use futures::executor::block_on;
use od_device::control::{
    ControlCommitError, DeepSleepAck, DeepSleepCycleStatus, DeepSleepError, DeepSleepRequest,
    DeviceControl, DeviceIdentConfig, FeedbackOutcome, NoopBoardCrypto,
};
use od_device::ota::{NoopOtaSink, OtaReceiver};
use od_device::security::{ConnectionSecurity, DeviceSecurityConfig};
use od_device::storage::ConfigWriteReassembler;
use od_device::{
    DisplayConfiguration, DisplaySink, PartialRect, RefreshMode, SharedCommittedEtag, SharedDevice,
};
use od_device_net::cadence::{RadioCadence, RadioCadenceConfig};
use od_device_net::framing::StreamFrameError;
use od_device_net::session::{dispatch_frame, FrameOutcome, NetTransferTracker};
use od_proto::config::FlexBuilder;
use od_proto::direct::DisplayedBaselineState;
use od_proto::generated::tlv_schema::SecurityConfig;
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;
use od_proto::lifecycle::{encode_lifecycle_command, LedFlashPattern, LifecycleCommand};

const TEST_DISPLAY: DisplayConfiguration = DisplayConfiguration {
    width: 16,
    height: 8,
    color_scheme: 0,
    supports_partial: false,
};

#[derive(Default)]
struct NoopSink;

impl DisplaySink for NoopSink {
    type Error = ();

    async fn begin_frame(
        &mut self,
        _display: DisplayConfiguration,
        _partial: Option<PartialRect>,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn write_chunk(&mut self, _offset: usize, _chunk: &[u8]) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn refresh(&mut self, _mode: RefreshMode) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn abort(&mut self) {}
}

struct TestControl {
    config: Vec<u8>,
    allow_write: bool,
    dfu_supported: bool,
    clear_calls: usize,
    deep_sleep_calls: Vec<DeepSleepRequest>,
    led_activates: Vec<(u8, LedFlashPattern)>,
    led_stops: Vec<u8>,
    buzzer_plays: Vec<(u8, u8, Vec<u8>)>,
    crypto: NoopBoardCrypto,
}

impl Default for TestControl {
    fn default() -> Self {
        Self {
            config: Vec::new(),
            allow_write: true,
            dfu_supported: true,
            clear_calls: 0,
            deep_sleep_calls: Vec::new(),
            led_activates: Vec::new(),
            led_stops: Vec::new(),
            buzzer_plays: Vec::new(),
            crypto: NoopBoardCrypto,
        }
    }
}

impl DeviceControl for TestControl {
    type Crypto = NoopBoardCrypto;

    fn board_crypto(&self) -> &Self::Crypto {
        &self.crypto
    }

    fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
        &mut self.crypto
    }

    fn ident(&self) -> DeviceIdentConfig {
        DeviceIdentConfig {
            display: TEST_DISPLAY,
            target: FirmwareTarget::Nrf52840,
            panel_ic_type: 1,
            board: Some("od199-test"),
        }
    }

    fn current_config(&self) -> &[u8] {
        &self.config
    }

    async fn commit_config(&mut self, _blob: &[u8]) -> Result<(), ControlCommitError> {
        Ok(())
    }

    async fn clear_config(&mut self, _scratch: &mut [u8]) -> Result<(), ControlCommitError> {
        self.clear_calls += 1;
        Ok(())
    }

    fn allow_write(&self) -> bool {
        self.allow_write
    }

    fn deep_sleep(&mut self, req: DeepSleepRequest) -> Result<DeepSleepAck, DeepSleepError> {
        self.deep_sleep_calls.push(req);
        match req {
            DeepSleepRequest::Short { .. } => Ok(DeepSleepAck::Short),
            DeepSleepRequest::Extended { cycle_seconds, .. } => Ok(DeepSleepAck::Extended {
                status: DeepSleepCycleStatus::Rtc,
                cycle_seconds: cycle_seconds.map_or(300, NonZeroU32::get),
            }),
        }
    }

    fn supports_dfu(&self) -> bool {
        self.dfu_supported
    }

    fn led_activate(&mut self, instance: u8, pattern: LedFlashPattern) -> FeedbackOutcome {
        self.led_activates.push((instance, pattern));
        FeedbackOutcome::Accepted
    }

    fn led_stop(&mut self, instance: u8) -> FeedbackOutcome {
        self.led_stops.push(instance);
        FeedbackOutcome::Accepted
    }

    fn buzzer_play(&mut self, instance: u8, outer_repeats: u8, patterns: &[u8]) -> FeedbackOutcome {
        self.buzzer_plays
            .push((instance, outer_repeats, patterns.to_vec()));
        FeedbackOutcome::Accepted
    }

    fn reboot(&mut self) -> ! {
        unreachable!("reboot")
    }
}

fn dispatch_one(
    frame: &[u8],
    device: &mut SharedDevice<256>,
    generation: u32,
    control: &mut TestControl,
    sec: &mut ConnectionSecurity,
) -> (FrameOutcome, Vec<Vec<u8>>) {
    let mut sink = NoopSink;
    let mut ota_sink = NoopOtaSink;
    let mut config_writer = ConfigWriteReassembler::new();
    let mut ota_rx = OtaReceiver::default();
    let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
    let mut tracker = NetTransferTracker::new(od_device::control::TransferTransport::Tcp);
    let mut chunk_buf = [0u8; 64];
    let mut config_scratch = [0u8; 256];
    let mut replies = Vec::new();
    let outcome = block_on(dispatch_frame(
        generation,
        frame,
        1_000,
        device,
        &mut sink,
        control,
        &mut ota_sink,
        &mut config_writer,
        &mut ota_rx,
        sec,
        &mut cadence,
        &mut tracker,
        &mut chunk_buf,
        &mut config_scratch,
        || 1_000,
        async |reply| -> Result<(), StreamFrameError<()>> {
            replies.push(reply.to_vec());
            Ok(())
        },
    ))
    .expect("dispatch_frame");
    (outcome, replies)
}

#[test]
fn locked_device_rejects_all_p1_commands_with_auth_required() {
    let mut sec_tlv = SecurityConfig::zeroed();
    sec_tlv.set_encryption_enabled(1);
    sec_tlv.set_encryption_key(&[0x42; 16]);
    // Even with rewrite_allowed (bit 0), none of the P1 commands bypass auth.
    sec_tlv.set_flags(0x01);
    let mut cfg_buf = [0u8; 96];
    let mut builder = FlexBuilder::new(&mut cfg_buf).expect("builder");
    builder.push(&sec_tlv).expect("push sec");
    let cfg_slice = builder.finish().expect("finish");

    let mut control = TestControl {
        config: cfg_slice.to_vec(),
        ..TestControl::default()
    };
    let mut device = SharedDevice::<256>::new(TEST_DISPLAY).expect("device");
    let gen = device.connect().expect("connect");
    let mut sec = ConnectionSecurity::new(DeviceSecurityConfig::from_blob(&control.config));

    let mut led_frame = [0u8; 32];
    let led_len = encode_lifecycle_command(
        LifecycleCommand::LedActivate {
            instance: 0,
            pattern: LedFlashPattern::default(),
        },
        &mut led_frame,
    )
    .expect("encode led");
    let mut buz_frame = [0u8; 32];
    let buz_len = encode_lifecycle_command(
        LifecycleCommand::Buzzer {
            instance: 0,
            outer_repeats: 1,
            patterns: &[1, 60, 10],
        },
        &mut buz_frame,
    )
    .expect("encode buzzer");

    let cases: &[(&[u8], u8)] = &[
        (
            &[0x00, wire::CMD_CONFIG_CLEAR as u8],
            wire::CMD_CONFIG_CLEAR as u8,
        ),
        (
            &[0x00, wire::CMD_ENTER_DFU as u8],
            wire::CMD_ENTER_DFU as u8,
        ),
        (
            &[0x00, wire::CMD_DEEP_SLEEP as u8],
            wire::CMD_DEEP_SLEEP as u8,
        ),
        (&led_frame[..led_len], wire::CMD_LED_ACTIVATE as u8),
        (
            &[0x00, wire::CMD_LED_STOP as u8, 0],
            wire::CMD_LED_STOP as u8,
        ),
        (&buz_frame[..buz_len], wire::CMD_BUZZER as u8),
    ];

    for &(frame, expected_op) in cases {
        let (outcome, replies) = dispatch_one(frame, &mut device, gen, &mut control, &mut sec);
        assert_eq!(outcome, FrameOutcome::Continue);
        assert_eq!(
            replies,
            vec![vec![
                wire::RESP_ACK as u8,
                expected_op,
                wire::RESP_AUTH_REQUIRED as u8,
            ]]
        );
    }
    assert_eq!(control.clear_calls, 0);
    assert!(control.deep_sleep_calls.is_empty());
    assert!(control.led_activates.is_empty());
    assert!(control.led_stops.is_empty());
    assert!(control.buzzer_plays.is_empty());
}

#[test]
fn config_clear_invalidates_displayed_baseline_and_triggers_reboot() {
    static SHARED_ETAG: SharedCommittedEtag = SharedCommittedEtag::new();
    SHARED_ETAG.store_state(DisplayedBaselineState::Known(
        NonZeroU32::new(0xDEAD_BEEF).expect("nonzero"),
    ));

    let mut control = TestControl::default();
    let mut device = SharedDevice::<256>::new(TEST_DISPLAY)
        .expect("device")
        .with_shared_etag(&SHARED_ETAG);
    let gen = device.connect().expect("connect");
    let mut sec = ConnectionSecurity::new(DeviceSecurityConfig::default());

    assert_eq!(
        device.baseline_state(),
        DisplayedBaselineState::Known(NonZeroU32::new(0xDEAD_BEEF).expect("nonzero"))
    );

    let (outcome, replies) = dispatch_one(
        &[0x00, wire::CMD_CONFIG_CLEAR as u8],
        &mut device,
        gen,
        &mut control,
        &mut sec,
    );
    assert_eq!(outcome, FrameOutcome::Reboot);
    assert_eq!(
        replies,
        vec![vec![wire::RESP_ACK as u8, wire::CMD_CONFIG_CLEAR as u8]]
    );
    assert_eq!(control.clear_calls, 1);
    assert_eq!(device.baseline_state(), DisplayedBaselineState::Unknown);
    assert_eq!(SHARED_ETAG.load_state(), DisplayedBaselineState::Unknown);
}

#[test]
fn busy_upload_rejects_p1_commands_without_disturbing_transfer() {
    let mut control = TestControl::default();
    let mut device = SharedDevice::<256>::new(TEST_DISPLAY).expect("device");
    let gen = device.connect().expect("connect");
    let mut sec = ConnectionSecurity::new(DeviceSecurityConfig::default());

    // Start a bare Direct upload so `device.is_upload_active() == true`.
    let (start_out, start_replies) = dispatch_one(
        &[0x00, wire::CMD_DIRECT_WRITE_START as u8],
        &mut device,
        gen,
        &mut control,
        &mut sec,
    );
    assert_eq!(start_out, FrameOutcome::Continue);
    assert_eq!(
        start_replies,
        vec![vec![
            wire::RESP_ACK as u8,
            wire::CMD_DIRECT_WRITE_START as u8
        ]]
    );
    assert!(device.is_upload_active());

    // Deep sleep, Enter DFU, Config Clear, LED Stop must all NACK busy without aborting upload.
    let (out, rep) = dispatch_one(
        &[0x00, wire::CMD_DEEP_SLEEP as u8],
        &mut device,
        gen,
        &mut control,
        &mut sec,
    );
    assert_eq!(out, FrameOutcome::Continue);
    // Busy on CMD_DEEP_SLEEP emits bare [0xFF, 0x53] (never OD_ERR_PANEL_BUSY in 0x53 namespace).
    assert_eq!(
        rep,
        vec![vec![wire::RESP_NACK as u8, wire::CMD_DEEP_SLEEP as u8]]
    );

    let (out, rep) = dispatch_one(
        &[0x00, wire::CMD_ENTER_DFU as u8],
        &mut device,
        gen,
        &mut control,
        &mut sec,
    );
    assert_eq!(out, FrameOutcome::Continue);
    assert_eq!(
        rep,
        vec![vec![
            wire::RESP_NACK as u8,
            wire::CMD_ENTER_DFU as u8,
            wire::OD_ERR_PANEL_BUSY as u8,
        ]]
    );

    let (out, rep) = dispatch_one(
        &[0x00, wire::CMD_CONFIG_CLEAR as u8],
        &mut device,
        gen,
        &mut control,
        &mut sec,
    );
    assert_eq!(out, FrameOutcome::Continue);
    // CMD_CONFIG_CLEAR failures emit bare [0xFF, 0x45] per opendisplay_protocol.h:557.
    assert_eq!(
        rep,
        vec![vec![wire::RESP_NACK as u8, wire::CMD_CONFIG_CLEAR as u8]]
    );

    let (out, rep) = dispatch_one(
        &[0x00, wire::CMD_LED_STOP as u8, 0],
        &mut device,
        gen,
        &mut control,
        &mut sec,
    );
    assert_eq!(out, FrameOutcome::Continue);
    assert_eq!(
        rep,
        vec![vec![
            wire::RESP_NACK as u8,
            wire::CMD_LED_STOP as u8,
            wire::OD_ERR_PANEL_BUSY as u8,
        ]]
    );

    // Upload is still active and undisturbed.
    assert!(device.is_upload_active());
}

#[test]
fn enter_dfu_deep_sleep_and_feedback_happy_paths_through_dispatch_frame() {
    let mut control = TestControl::default();
    let mut device = SharedDevice::<256>::new(TEST_DISPLAY).expect("device");
    let gen = device.connect().expect("connect");
    let mut sec = ConnectionSecurity::new(DeviceSecurityConfig::default());

    let (out, rep) = dispatch_one(
        &[0x00, wire::CMD_ENTER_DFU as u8],
        &mut device,
        gen,
        &mut control,
        &mut sec,
    );
    assert_eq!(out, FrameOutcome::EnterDfu);
    assert_eq!(
        rep,
        vec![vec![wire::RESP_ACK as u8, wire::CMD_ENTER_DFU as u8]]
    );

    let (out, rep) = dispatch_one(
        &[0x00, wire::CMD_DEEP_SLEEP as u8, 0x00, 0x3C],
        &mut device,
        gen,
        &mut control,
        &mut sec,
    );
    assert_eq!(out, FrameOutcome::Close);
    assert_eq!(
        rep,
        vec![vec![wire::RESP_ACK as u8, wire::CMD_DEEP_SLEEP as u8]]
    );
    assert_eq!(
        control.deep_sleep_calls,
        vec![DeepSleepRequest::Short {
            wake_seconds: NonZeroU16::new(60)
        }]
    );

    let mut buz_frame = [0u8; 32];
    let buz_len = encode_lifecycle_command(
        LifecycleCommand::Buzzer {
            instance: 0,
            outer_repeats: 2,
            patterns: &[1, 80, 15],
        },
        &mut buz_frame,
    )
    .expect("encode buzzer");
    let (out, rep) = dispatch_one(
        &buz_frame[..buz_len],
        &mut device,
        gen,
        &mut control,
        &mut sec,
    );
    assert_eq!(out, FrameOutcome::Continue);
    assert_eq!(
        rep,
        vec![vec![wire::RESP_ACK as u8, wire::CMD_BUZZER as u8]]
    );
    assert_eq!(control.buzzer_plays, vec![(0, 2, vec![1, 80, 15])]);
}

#[test]
fn unsupported_deep_sleep_and_led_modes_return_exact_nack_frames() {
    struct UnsupportedControl {
        crypto: NoopBoardCrypto,
    }
    impl DeviceControl for UnsupportedControl {
        type Crypto = NoopBoardCrypto;
        fn board_crypto(&self) -> &Self::Crypto {
            &self.crypto
        }
        fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
            &mut self.crypto
        }
        fn ident(&self) -> DeviceIdentConfig {
            DeviceIdentConfig {
                display: TEST_DISPLAY,
                target: FirmwareTarget::Nrf52840,
                panel_ic_type: 1,
                board: Some("nrf52-test"),
            }
        }
        fn current_config(&self) -> &[u8] {
            &[]
        }
        async fn commit_config(&mut self, _blob: &[u8]) -> Result<(), ControlCommitError> {
            Ok(())
        }
        fn deep_sleep(&mut self, _req: DeepSleepRequest) -> Result<DeepSleepAck, DeepSleepError> {
            Err(DeepSleepError::Unsupported)
        }
        fn led_activate(&mut self, _instance: u8, pattern: LedFlashPattern) -> FeedbackOutcome {
            match od_device::control::LedFlashStepper::classify(pattern) {
                od_device::control::LedPatternDecision::Off
                | od_device::control::LedPatternDecision::Flash(_) => FeedbackOutcome::Accepted,
                od_device::control::LedPatternDecision::Unsupported => FeedbackOutcome::Unsupported,
            }
        }
        fn reboot(&mut self) -> ! {
            unreachable!("reboot")
        }
    }

    let mut device = SharedDevice::<256>::new(TEST_DISPLAY).expect("device");
    let gen = device.connect().expect("connect");
    let mut sec = ConnectionSecurity::new(DeviceSecurityConfig::default());
    let mut ctrl = UnsupportedControl {
        crypto: NoopBoardCrypto,
    };

    let run = |frame: &[u8],
               device: &mut SharedDevice<256>,
               ctrl: &mut UnsupportedControl,
               sec: &mut ConnectionSecurity| {
        let mut sink = NoopSink;
        let mut ota_sink = NoopOtaSink;
        let mut config_writer = ConfigWriteReassembler::new();
        let mut ota_rx = OtaReceiver::default();
        let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
        let mut tracker = NetTransferTracker::new(od_device::control::TransferTransport::Tcp);
        let mut chunk_buf = [0u8; 64];
        let mut config_scratch = [0u8; 256];
        let mut replies = Vec::new();
        let outcome = block_on(dispatch_frame(
            gen,
            frame,
            1_000,
            device,
            &mut sink,
            ctrl,
            &mut ota_sink,
            &mut config_writer,
            &mut ota_rx,
            sec,
            &mut cadence,
            &mut tracker,
            &mut chunk_buf,
            &mut config_scratch,
            || 1_000,
            async |reply| -> Result<(), StreamFrameError<()>> {
                replies.push(reply.to_vec());
                Ok(())
            },
        ))
        .expect("dispatch_frame");
        (outcome, replies)
    };

    // P1-4: Every nRF52 deep-sleep form (empty, 1-byte malformed, 0x0000, timed) -> [0xFF, 0x53, 0x00, 0x00].
    for frame in [
        &[0x00u8, wire::CMD_DEEP_SLEEP as u8][..],
        &[0x00u8, wire::CMD_DEEP_SLEEP as u8, 0x01][..],
        &[0x00u8, wire::CMD_DEEP_SLEEP as u8, 0x00, 0x00][..],
        &[0x00u8, wire::CMD_DEEP_SLEEP as u8, 0x00, 0x3C][..],
    ] {
        let (out, rep) = run(frame, &mut device, &mut ctrl, &mut sec);
        assert_eq!(out, FrameOutcome::Continue);
        assert_eq!(
            rep,
            vec![vec![
                wire::RESP_NACK as u8,
                wire::CMD_DEEP_SLEEP as u8,
                wire::OD_ERR_DEEP_SLEEP_UNSUPPORTED as u8,
                0x00,
            ]]
        );
    }

    // P1-5: Unsupported LED mode (mode == 2) -> NACK [0xFF, 0x73, 0x00].
    let mut led_frame = [0u8; 32];
    let len = encode_lifecycle_command(
        LifecycleCommand::LedActivate {
            instance: 0,
            pattern: LedFlashPattern {
                mode_brightness: 0x02,
                color1: 0x01,
                ..LedFlashPattern::default()
            },
        },
        &mut led_frame,
    )
    .expect("encode");
    let (out, rep) = run(&led_frame[..len], &mut device, &mut ctrl, &mut sec);
    assert_eq!(out, FrameOutcome::Continue);
    assert_eq!(
        rep,
        vec![vec![
            wire::RESP_NACK as u8,
            wire::CMD_LED_ACTIVATE as u8,
            0x00,
        ]]
    );

    // P1-3 (R2): Dimmed repeating LED program on binary GPIO (`mode_brightness = 0x01` =>
    // 1/16 brightness, infinite repeats) MUST return Unsupported `[0xFF, 0x73, 0x00]`,
    // while full brightness (`0xF1`) succeeds with `[0x00, 0x73]`.
    let dimmed_wire: [u8; 15] = [
        0x00, 0x73, 0x00, 0x01, 0x01, 0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFF, 0x00,
    ];
    let (out, rep) = run(&dimmed_wire, &mut device, &mut ctrl, &mut sec);
    assert_eq!(out, FrameOutcome::Continue);
    assert_eq!(
        rep,
        vec![vec![
            wire::RESP_NACK as u8,
            wire::CMD_LED_ACTIVATE as u8,
            0x00,
        ]]
    );

    let mut full_wire = dimmed_wire;
    full_wire[3] = 0xF1;
    let (out, rep) = run(&full_wire, &mut device, &mut ctrl, &mut sec);
    assert_eq!(out, FrameOutcome::Continue);
    assert_eq!(
        rep,
        vec![vec![wire::RESP_ACK as u8, wire::CMD_LED_ACTIVATE as u8]]
    );
}

#[test]
fn x4_deep_sleep_rejects_zero_power_mode_and_clamps_configured_cycle() {
    use od_device::config::DevicePowerConfig;
    use od_device::power::BoardTelemetry;

    struct TelemetryControl {
        telemetry: BoardTelemetry,
        crypto: NoopBoardCrypto,
    }

    impl DeviceControl for TelemetryControl {
        type Crypto = NoopBoardCrypto;
        fn board_crypto(&self) -> &Self::Crypto {
            &self.crypto
        }
        fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
            &mut self.crypto
        }
        fn ident(&self) -> DeviceIdentConfig {
            DeviceIdentConfig {
                display: TEST_DISPLAY,
                target: FirmwareTarget::Esp32,
                panel_ic_type: 1,
                board: Some("x4-test"),
            }
        }
        fn current_config(&self) -> &[u8] {
            &[]
        }
        async fn commit_config(&mut self, _blob: &[u8]) -> Result<(), ControlCommitError> {
            Ok(())
        }
        fn deep_sleep(&mut self, req: DeepSleepRequest) -> Result<DeepSleepAck, DeepSleepError> {
            self.telemetry.evaluate_deep_sleep(req).map(|(ack, _)| ack)
        }
        fn reboot(&mut self) -> ! {
            unreachable!("reboot")
        }
    }

    let mut device = SharedDevice::<256>::new(TEST_DISPLAY).expect("device");
    let gen = device.connect().expect("connect");
    let mut sec = ConnectionSecurity::new(DeviceSecurityConfig::default());
    let mut ctrl = TelemetryControl {
        telemetry: BoardTelemetry::new(),
        crypto: NoopBoardCrypto,
    };

    let run = |frame: &[u8],
               device: &mut SharedDevice<256>,
               ctrl: &mut TelemetryControl,
               sec: &mut ConnectionSecurity| {
        let mut sink = NoopSink;
        let mut ota_sink = NoopOtaSink;
        let mut config_writer = ConfigWriteReassembler::new();
        let mut ota_rx = OtaReceiver::default();
        let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
        let mut tracker = NetTransferTracker::new(od_device::control::TransferTransport::Tcp);
        let mut chunk_buf = [0u8; 64];
        let mut config_scratch = [0u8; 256];
        let mut replies = Vec::new();
        let outcome = block_on(dispatch_frame(
            gen,
            frame,
            1_000,
            device,
            &mut sink,
            ctrl,
            &mut ota_sink,
            &mut config_writer,
            &mut ota_rx,
            sec,
            &mut cadence,
            &mut tracker,
            &mut chunk_buf,
            &mut config_scratch,
            || 1_000,
            async |reply| -> Result<(), StreamFrameError<()>> {
                replies.push(reply.to_vec());
                Ok(())
            },
        ))
        .expect("dispatch_frame");
        (outcome, replies)
    };

    // P1-1 (R2): power_mode = 0 with usb_powered = false MUST reject with NOT_BATTERY (0x02).
    ctrl.telemetry.apply_config(&DevicePowerConfig {
        power_mode: 0,
        deep_sleep_time_seconds: 300,
        ..DevicePowerConfig::default()
    });
    ctrl.telemetry.update_usb_powered(false);
    let (out, rep) = run(&[0x00, 0x53, 0x00, 0x78], &mut device, &mut ctrl, &mut sec);
    assert_eq!(out, FrameOutcome::Continue);
    assert_eq!(
        rep,
        vec![vec![
            wire::RESP_NACK as u8,
            wire::CMD_DEEP_SLEEP as u8,
            wire::OD_ERR_DEEP_SLEEP_NOT_BATTERY as u8,
            0x00,
        ]]
    );

    // P1-2 (R2): configured deep_sleep_time_seconds = 1 with power_mode = Battery (1) MUST
    // clamp both `00 53` and `00 53 00 00` to 60 seconds (never 1 s).
    ctrl.telemetry.apply_config(&DevicePowerConfig {
        power_mode: wire::PowerMode::Battery as u8,
        deep_sleep_time_seconds: 1,
        ..DevicePowerConfig::default()
    });
    ctrl.telemetry.update_usb_powered(false);
    for frame in [&[0x00u8, 0x53][..], &[0x00u8, 0x53, 0x00, 0x00][..]] {
        let (out, rep) = run(frame, &mut device, &mut ctrl, &mut sec);
        assert_eq!(out, FrameOutcome::Close);
        assert_eq!(
            rep,
            vec![vec![wire::RESP_ACK as u8, wire::CMD_DEEP_SLEEP as u8]]
        );
        assert_eq!(
            ctrl.telemetry.take_deep_sleep_requested(),
            Some(NonZeroU32::new(60))
        );
    }
}
