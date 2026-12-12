use od_proto::generated::wire_constants as wire;
use od_proto::lifecycle::{
    decode_lifecycle_reply, encode_lifecycle_command, handle_disconnect, LifecycleCommand,
    LifecycleOutcome,
};
use od_proto::response::{Response, ResponseDecoder, SessionPhase};

#[test]
fn golden_vectors_for_lifecycle_and_peripheral_commands() {
    let mut out = [0u8; 32];

    let len = encode_lifecycle_command(LifecycleCommand::Reboot, &mut out).unwrap();
    assert_eq!(&out[..len], &[0x00, 0x0f]);
    assert_eq!(
        handle_disconnect(LifecycleCommand::Reboot),
        LifecycleOutcome::DisconnectedExpected
    );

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
            wake_seconds: Some(0x0102_0304),
        },
        &mut out,
    )
    .unwrap();
    assert_eq!(&out[..len], &[0x00, 0x53, 0x04, 0x03, 0x02, 0x01]);

    let len = encode_lifecycle_command(
        LifecycleCommand::LedActivate {
            instance: 0,
            mode: 2,
            duration_s: 10,
        },
        &mut out,
    )
    .unwrap();
    assert_eq!(&out[..len], &[0x00, 0x73, 0x00, 0x02, 0x0a, 0x00]);
    assert_eq!(
        handle_disconnect(LifecycleCommand::LedActivate {
            instance: 0,
            mode: 2,
            duration_s: 10
        }),
        LifecycleOutcome::TransportFailed
    );

    let len =
        encode_lifecycle_command(LifecycleCommand::LedStop { instance: 1 }, &mut out).unwrap();
    assert_eq!(&out[..len], &[0x00, 0x75, 0x01]);

    let len = encode_lifecycle_command(
        LifecycleCommand::Buzzer {
            instance: 0,
            outer_repeats: 3,
            patterns: &[0xaa, 0xbb],
        },
        &mut out,
    )
    .unwrap();
    assert_eq!(&out[..len], &[0x00, 0x77, 0x00, 0x03, 0x02, 0xaa, 0xbb]);
}

#[test]
fn led_0x73_and_refresh_0x73_disambiguate_by_session_context() {
    let led_cmd = LifecycleCommand::LedActivate {
        instance: 0,
        mode: 1,
        duration_s: 5,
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
