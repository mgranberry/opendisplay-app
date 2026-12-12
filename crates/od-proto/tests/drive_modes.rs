use od_proto::drive_modes::{
    DriveModeCapabilities, DriveModeError, DriveModeKind, InvalidationReason, PartialOutcome,
    PartialRect, PartialState,
};

fn sample_caps() -> DriveModeCapabilities {
    DriveModeCapabilities {
        supports_fast_mono: true,
        supports_colour16: false,
        supports_rectangle: true,
        supports_hold_code: false,
        is_1bpp: true,
        width: 296,
        height: 128,
    }
}

#[test]
fn two_devices_maintain_independent_partial_state_and_stale_etag_cannot_survive() {
    let caps = sample_caps();
    let rect = PartialRect {
        x: 8,
        y: 16,
        w: 32,
        h: 24,
    };

    let mut dev_a = PartialState::new();
    let mut dev_b = PartialState::new();

    dev_a.record_full_refresh(Some(0xaaaa_0001));
    dev_b.record_full_refresh(Some(0xbbbb_0001));

    // Invalidate dev_a (e.g. stale ETag); dev_b remains unaffected.
    dev_a.invalidate(InvalidationReason::StaleEtag);
    assert_eq!(
        dev_a
            .plan_partial(&caps, rect, true, DriveModeKind::FastMono)
            .unwrap(),
        PartialOutcome::FullRefreshRequired(InvalidationReason::StaleEtag)
    );
    assert_eq!(
        dev_b
            .plan_partial(&caps, rect, true, DriveModeKind::FastMono)
            .unwrap(),
        PartialOutcome::PartialSupported {
            old_etag: 0xbbbb_0001,
            mode: DriveModeKind::FastMono
        }
    );

    // Full refresh recovery restores partial capability with the new ETag.
    dev_a.record_full_refresh(Some(0xaaaa_0002));
    assert_eq!(
        dev_a
            .plan_partial(&caps, rect, true, DriveModeKind::Rectangle)
            .unwrap(),
        PartialOutcome::PartialSupported {
            old_etag: 0xaaaa_0002,
            mode: DriveModeKind::Rectangle
        }
    );
}

#[test]
fn mode_selection_rectangle_validation_and_invalidations() {
    let caps = sample_caps();
    let mut state = PartialState::new();
    state.record_full_refresh(Some(0x1234_5678));

    let valid_rect = PartialRect {
        x: 0,
        y: 0,
        w: 16,
        h: 16,
    };
    assert_eq!(
        state.plan_partial(&caps, valid_rect, true, DriveModeKind::Colour16),
        Err(DriveModeError::UnsupportedMode)
    );

    let unaligned = PartialRect {
        x: 4,
        y: 0,
        w: 16,
        h: 16,
    };
    assert_eq!(
        state.plan_partial(&caps, unaligned, true, DriveModeKind::FastMono),
        Err(DriveModeError::RectUnaligned)
    );

    let oob = PartialRect {
        x: 288,
        y: 0,
        w: 16,
        h: 16,
    };
    assert_eq!(
        state.plan_partial(&caps, oob, true, DriveModeKind::FastMono),
        Err(DriveModeError::RectOutOfBounds)
    );

    for reason in [
        InvalidationReason::ExternalUpdate,
        InvalidationReason::Reboot,
        InvalidationReason::Reconnect,
        InvalidationReason::DeviceChanged,
    ] {
        state.record_partial_commit(0x9999_0001);
        state.invalidate(reason);
        assert_eq!(
            state
                .plan_partial(&caps, valid_rect, true, DriveModeKind::FastMono)
                .unwrap(),
            PartialOutcome::FullRefreshRequired(reason)
        );
    }
}
