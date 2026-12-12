use od_proto::generated::wire_constants as wire;
use od_proto::virtual_tag::{
    ControllerLayout, SafetyBudget, StagedCommittedFrame, VirtualTagError, VirtualTagProfile,
};

fn sample_budget() -> SafetyBudget {
    SafetyBudget {
        max_command_bytes: 256,
        max_config_bytes: 1024,
        max_width: 296,
        max_height: 128,
        max_packed_bytes: 4736,
        max_inflated_bytes: 4736,
        max_encoded_input: 4736,
        max_queued_events: 8,
        max_peers: 2,
        max_work_per_poll: 16,
        max_gatt_envelope: wire::OD_BLE_MAX_FRAME as usize,
        max_lan_envelope: wire::OD_LAN_MAX_FRAME as usize,
        timeout_ms: 5000,
        max_retries: 3,
    }
}

fn sample_layout() -> ControllerLayout {
    ControllerLayout {
        width: 296,
        height: 128,
        bits_per_pixel: 1,
        planes: 1,
    }
}

#[test]
fn profile_validation_accepts_exact_bounds_and_rejects_past_limits() {
    let budget = sample_budget();
    let layout = sample_layout();
    assert_eq!(layout.exact_frame_bytes().unwrap(), 4736);

    let profile = VirtualTagProfile::compressed_pipe(layout, budget);
    assert_eq!(profile.validate().unwrap(), 4736);

    let mut over_width = layout;
    over_width.width = 297;
    assert_eq!(
        VirtualTagProfile::mode0_readonly(over_width, budget).validate(),
        Err(VirtualTagError::ExceedsBudget)
    );

    let mut over_gatt = budget;
    over_gatt.max_gatt_envelope = (wire::OD_BLE_MAX_FRAME as usize) + 1;
    assert_eq!(
        VirtualTagProfile::mode0_readonly(layout, over_gatt).validate(),
        Err(VirtualTagError::ExceedsBudget)
    );

    let mut bad_mode0 = VirtualTagProfile::mode0_readonly(layout, budget);
    bad_mode0.supports_pipe = true;
    assert_eq!(bad_mode0.validate(), Err(VirtualTagError::InvalidProfile));
}

#[test]
fn timeout_and_abort_preserve_last_valid_config_and_committed_snapshot() {
    let budget = sample_budget();
    let mut state = StagedCommittedFrame::new();
    state.set_committed_config_len(128, &budget).unwrap();

    state.begin_upload(100, &budget).unwrap();
    state.commit(Some(0x1122_3344)).unwrap();
    assert_eq!(state.committed_etag(), Some(0x1122_3344));
    assert_eq!(state.committed_config_len(), 128);
    assert!(state.partial_valid());

    // Start a second upload and time it out: committed state must be preserved.
    state.begin_upload(200, &budget).unwrap();
    assert_eq!(
        state.begin_upload(10, &budget),
        Err(VirtualTagError::UploadInProgress)
    );
    assert_eq!(
        state.advance_time(5001, &budget),
        Err(VirtualTagError::Timeout)
    );
    assert!(!state.staged_active());
    assert_eq!(state.committed_etag(), Some(0x1122_3344));
    assert_eq!(state.committed_config_len(), 128);

    // Reset invalidates partial continuity.
    state.reset();
    assert!(!state.partial_valid());
}
