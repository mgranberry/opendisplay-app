use super::*;

#[test]
fn connection_capacity_and_exhaustion_fail_closed() {
    let display = DisplayConfiguration {
        width: 9,
        height: 3,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: false,
    };
    let mut device = SharedDevice::<6>::new(display).unwrap();
    for generation in 1..=4 {
        assert_eq!(device.connect(), Ok(generation));
    }
    assert_eq!(device.connect(), Err(DeviceError::ConnectionCapacity));
    device.disconnect(2);
    assert_eq!(device.connect(), Ok(5));
    device.disconnect(5);
    device.next_generation = od_proto::obligations::TransferGen::new(u32::MAX);
    assert_eq!(device.connect(), Err(DeviceError::GenerationExhausted));
    assert_eq!(
        device.on_request(2, &[0, wire::CMD_DIRECT_WRITE_START as u8]),
        Err(DeviceError::RetiredConnection)
    );
}

#[test]
#[should_panic(expected = "ArmedTimerGuard dropped without disarm/fire/cancel")]
fn armed_timer_guard_drop_bomb_panics_when_undisarmed() {
    let _guard = od_proto::obligations::ArmedTimerGuard::arm_backstop(100);
}
