use core::num::NonZeroU16;
use od_proto::generated::wire_constants as wire;
use od_proto::lifecycle::{
    decode_lifecycle_reply, encode_lifecycle_command, map_session_outcome, LedFlashPattern,
    LifecycleCommand, LifecycleOutcome, OperationCapability,
};
use od_proto::response::{Response, ResponseDecoder, SessionPhase};
use od_proto::session::{EventResult, Outcome, PollResult, Session, StartError, TransportEvent};

#[test]
fn golden_vectors_for_lifecycle_and_peripheral_commands() {
    let mut out = [0u8; 32];

    let len = encode_lifecycle_command(LifecycleCommand::Reboot, &mut out).unwrap();
    assert_eq!(&out[..len], &[0x00, 0x0f]);
    let len = encode_lifecycle_command(LifecycleCommand::EnterDfu, &mut out).unwrap();
    assert_eq!(&out[..len], &[0x00, 0x51]);

    let len = encode_lifecycle_command(LifecycleCommand::PowerOff, &mut out).unwrap();
    assert_eq!(&out[..len], &[0x00, 0x52]);

    let len =
        encode_lifecycle_command(LifecycleCommand::DeepSleep { wake_seconds: None }, &mut out)
            .unwrap();
    assert_eq!(&out[..len], &[0x00, 0x53]);

    let len = encode_lifecycle_command(
        LifecycleCommand::DeepSleep {
            wake_seconds: Some(NonZeroU16::new(0x0102).unwrap()),
        },
        &mut out,
    )
    .unwrap();
    assert_eq!(&out[..len], &[0x00, 0x53, 0x01, 0x02]);

    let flash_pattern = LedFlashPattern {
        mode_brightness: 0x21,
        color1: 0xa2,
        loop1_delay_count: 0x34,
        inter_loop_delay1: 0x05,
        color2: 0xb6,
        loop2_delay_count: 0x78,
        inter_loop_delay2: 0x09,
        color3: 0xca,
        loop3_delay_count: 0xbc,
        inter_loop_delay3: 0x0d,
        group_repeats: 0xee,
    };
    let len = encode_lifecycle_command(
        LifecycleCommand::LedActivate {
            instance: 0,
            pattern: flash_pattern,
        },
        &mut out,
    )
    .unwrap();
    assert_eq!(
        &out[..len],
        &[
            0x00, 0x73, 0x00, 0x21, 0xa2, 0x34, 0x05, 0xb6, 0x78, 0x09, 0xca, 0xbc, 0x0d, 0xee,
            0x00,
        ]
    );
    let len =
        encode_lifecycle_command(LifecycleCommand::LedStop { instance: 1 }, &mut out).unwrap();
    assert_eq!(&out[..len], &[0x00, 0x75, 0x01]);

    let len = encode_lifecycle_command(
        LifecycleCommand::Buzzer {
            instance: 0,
            outer_repeats: 3,
            patterns: &[1, 120, 4],
        },
        &mut out,
    )
    .unwrap();
    assert_eq!(
        &out[..len],
        &[0x00, 0x77, 0x00, 0x03, 0x01, 0x01, 0x78, 0x04]
    );
}

#[test]
fn lifecycle_encoders_preflight_and_validate_variable_payloads() {
    let mut too_short = [0xa5; 3];
    assert_eq!(
        encode_lifecycle_command(
            LifecycleCommand::DeepSleep {
                wake_seconds: Some(NonZeroU16::new(258).unwrap()),
            },
            &mut too_short,
        ),
        Err(od_proto::lifecycle::LifecycleError::BufferTooShort)
    );
    assert_eq!(too_short, [0xa5; 3]);

    let mut output = [0xa5; 16];
    assert_eq!(
        encode_lifecycle_command(
            LifecycleCommand::Buzzer {
                instance: 0,
                outer_repeats: 1,
                patterns: &[2, 120, 4],
            },
            &mut output,
        ),
        Err(od_proto::lifecycle::LifecycleError::InvalidBuzzerPatterns)
    );
    assert_eq!(output, [0xa5; 16]);

    assert_eq!(
        encode_lifecycle_command(
            LifecycleCommand::Buzzer {
                instance: 0,
                outer_repeats: 1,
                patterns: &[1, 120, 4, 1, 0],
            },
            &mut output,
        ),
        Err(od_proto::lifecycle::LifecycleError::InvalidBuzzerPatterns)
    );
    assert_eq!(output, [0xa5; 16]);

    let oversized_patterns = [0; 254];
    assert_eq!(
        encode_lifecycle_command(
            LifecycleCommand::Buzzer {
                instance: 0,
                outer_repeats: 1,
                patterns: &oversized_patterns,
            },
            &mut output,
        ),
        Err(od_proto::lifecycle::LifecycleError::BuzzerMelodyTooLong)
    );
    assert_eq!(output, [0xa5; 16]);
}

#[test]
fn buzzer_accepts_exact_firmware_payload_limit_without_partial_writes() {
    let mut patterns = [0u8; 253];
    patterns[0] = 126;
    let command = LifecycleCommand::Buzzer {
        instance: 0,
        outer_repeats: 1,
        patterns: &patterns,
    };

    let mut short = [0xa5; 257];
    assert_eq!(
        encode_lifecycle_command(command, &mut short),
        Err(od_proto::lifecycle::LifecycleError::BufferTooShort)
    );
    assert_eq!(short, [0xa5; 257]);

    let mut exact = [0xa5; 258];
    assert_eq!(encode_lifecycle_command(command, &mut exact), Ok(258));
    assert_eq!(&exact[..5], &[0x00, 0x77, 0x00, 0x01, 0x01]);
    assert_eq!(&exact[5..], &patterns);
}

#[test]
fn led_0x73_and_refresh_0x73_disambiguate_by_session_context() {
    let led_cmd = LifecycleCommand::LedActivate {
        instance: 0,
        pattern: LedFlashPattern {
            mode_brightness: 1,
            ..LedFlashPattern::default()
        },
    };
    assert_eq!(
        decode_lifecycle_reply(led_cmd, &[0x00, 0x73]).unwrap(),
        LifecycleOutcome::Acked
    );

    // Same [0x00, 0x73] frame in Refresh phase is RefreshSuccess.
    let refresh = ResponseDecoder::decode(
        wire::CommandOpcode(wire::CMD_DIRECT_WRITE_END as u16),
        SessionPhase::Refresh,
        &[0x00, 0x73],
    )
    .unwrap();
    assert_eq!(refresh, Response::RefreshSuccess);
}

#[test]
fn typed_lifecycle_session_checks_capability_and_maps_disconnect_context() {
    let (mut tx, mut rx) = ([0xa5; 15], [0; 16]);
    let mut session = Session::new(&mut tx, &mut rx);
    let deep_sleep = LifecycleCommand::DeepSleep {
        wake_seconds: Some(NonZeroU16::new(258).unwrap()),
    };

    assert_eq!(
        session.start_lifecycle(deep_sleep, OperationCapability::Unknown, 0, 20),
        Err(StartError::CapabilityUnknown)
    );
    assert_eq!(
        session.start_lifecycle(deep_sleep, OperationCapability::Unsupported, 0, 20),
        Err(StartError::UnsupportedOperation)
    );
    assert_eq!(session.poll(0), PollResult::Idle);

    let operation = session
        .start_lifecycle(deep_sleep, OperationCapability::Supported, 0, 20)
        .unwrap();
    assert_eq!(
        session.poll(0),
        PollResult::Transmit {
            operation,
            frame: &[0x00, 0x53, 0x01, 0x02],
        }
    );
    assert_eq!(
        session.on_event(operation, 1, TransportEvent::Sent),
        EventResult::Applied
    );
    let PollResult::Complete { outcome, .. } = session.poll(1) else {
        panic!("fire-and-forget sleep should finish when the transport accepts it")
    };
    assert_eq!(outcome, Outcome::Sent);
    assert_eq!(
        map_session_outcome(deep_sleep, Outcome::Disconnected { frame_sent: true }).unwrap(),
        LifecycleOutcome::DisconnectedExpected
    );
    assert_eq!(
        map_session_outcome(deep_sleep, Outcome::Disconnected { frame_sent: false }).unwrap(),
        LifecycleOutcome::TransportFailed
    );

    let led = LifecycleCommand::LedStop { instance: 1 };
    let operation = session
        .start_lifecycle(led, OperationCapability::Supported, 3, 20)
        .unwrap();
    assert!(matches!(session.poll(3), PollResult::Transmit { .. }));
    assert_eq!(
        session.on_event(operation, 4, TransportEvent::SendFailed),
        EventResult::Applied
    );
    let PollResult::Complete { outcome, .. } = session.poll(4) else {
        panic!("failed send should complete the lifecycle operation")
    };
    assert_eq!(outcome, Outcome::TransportFailed);
    assert_eq!(
        map_session_outcome(led, outcome).unwrap(),
        LifecycleOutcome::TransportFailed
    );
}

#[test]
fn capability_nack_is_reported_as_unsupported_not_generic_rejection() {
    assert_eq!(
        decode_lifecycle_reply(LifecycleCommand::PowerOff, &[0xff, 0x52, 0x00, 0x00]),
        Ok(LifecycleOutcome::Unsupported)
    );
    assert_eq!(
        decode_lifecycle_reply(LifecycleCommand::PowerOff, &[0xff, 0x52]),
        Err(od_proto::lifecycle::LifecycleError::MissingNackCode)
    );
    assert_eq!(
        decode_lifecycle_reply(LifecycleCommand::LedStop { instance: 0 }, &[0xff, 0x75]),
        Ok(LifecycleOutcome::RejectedWithoutCode)
    );
    assert_eq!(
        decode_lifecycle_reply(
            LifecycleCommand::DeepSleep { wake_seconds: None },
            &[0xff, 0x53, 0x00, 0x00]
        ),
        Ok(LifecycleOutcome::Unsupported)
    );
    assert_eq!(
        decode_lifecycle_reply(
            LifecycleCommand::DeepSleep { wake_seconds: None },
            &[0xff, 0x53, 0x01, 0x00]
        ),
        Ok(LifecycleOutcome::Rejected(1))
    );
}

#[test]
fn lifecycle_timeout_marks_whether_the_command_was_sent() {
    let (mut tx, mut rx) = ([0; 4], []);
    let mut session = Session::new(&mut tx, &mut rx);
    let command = LifecycleCommand::LedStop { instance: 0 };
    let operation = session
        .start_lifecycle(command, OperationCapability::Supported, 0, 10)
        .unwrap();
    assert!(matches!(session.poll(0), PollResult::Transmit { .. }));
    assert_eq!(
        session.on_event(operation, 1, TransportEvent::Sent),
        EventResult::Applied
    );
    let PollResult::Complete { outcome, .. } = session.poll(10) else {
        panic!("sent request should time out")
    };
    assert_eq!(outcome, Outcome::TimedOut { frame_sent: true });
    assert_eq!(
        map_session_outcome(command, outcome).unwrap(),
        LifecycleOutcome::TransportFailed
    );

    session
        .start_lifecycle(command, OperationCapability::Supported, 20, 30)
        .unwrap();
    let PollResult::Complete { outcome, .. } = session.poll(30) else {
        panic!("unsent request should time out")
    };
    assert_eq!(outcome, Outcome::TimedOut { frame_sent: false });
    assert_eq!(
        map_session_outcome(command, outcome).unwrap(),
        LifecycleOutcome::TransportFailed
    );
}

#[test]
fn send_only_lifecycle_commands_complete_when_transport_accepts_them() {
    let (mut tx, mut rx) = ([0; 2], []);
    let mut session = Session::new(&mut tx, &mut rx);
    let command = LifecycleCommand::PowerOff;
    let operation = session
        .start_lifecycle(command, OperationCapability::Supported, 0, 10_000)
        .unwrap();
    assert!(matches!(session.poll(0), PollResult::Transmit { .. }));
    assert_eq!(
        session.on_event(operation, 1, TransportEvent::Sent),
        EventResult::Applied
    );
    let PollResult::Complete { outcome, .. } = session.poll(1) else {
        panic!("send-only command should complete on transport acceptance")
    };
    assert_eq!(outcome, Outcome::Sent);
    assert_eq!(
        map_session_outcome(command, outcome).unwrap(),
        LifecycleOutcome::SentUnconfirmed
    );
}
