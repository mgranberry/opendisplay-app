use crate::generated::wire_constants as wire;
use crate::virtual_tag::{
    ControllerLayout, SafetyBudget, StagedCommittedFrame, VirtualTagError, VirtualTagProfile,
};
use crate::virtual_tag_rx::BaselineVirtualTag;

fn small_budget() -> SafetyBudget {
    SafetyBudget {
        max_command_bytes: 256,
        max_config_bytes: 256,
        max_width: 32,
        max_height: 32,
        max_packed_bytes: 128,
        max_inflated_bytes: 128,
        max_encoded_input: 128,
        max_queued_events: 4,
        max_peers: 1,
        max_work_per_poll: 8,
        max_gatt_envelope: wire::OD_BLE_MAX_FRAME as usize,
        max_lan_envelope: wire::OD_LAN_MAX_FRAME as usize,
        timeout_ms: 5000,
        max_retries: 2,
    }
}

#[kani::proof]
fn proof_virtual_tag_profile_bounds() {
    let budget = small_budget();
    let layout = ControllerLayout {
        width: kani::any(),
        height: kani::any(),
        bits_per_pixel: kani::any(),
        planes: kani::any(),
    };
    let profile = VirtualTagProfile::mode0_readonly(layout, budget);
    match profile.validate() {
        Ok(exact) => {
            assert!(layout.width > 0 && layout.width <= budget.max_width);
            assert!(layout.height > 0 && layout.height <= budget.max_height);
            assert!(exact <= budget.max_packed_bytes);
            assert!(exact <= budget.max_inflated_bytes);
        }
        Err(_) => {}
    }
}

#[kani::proof]
fn proof_virtual_tag_staged_timeout_preserves_committed() {
    let budget = small_budget();
    let mut state = StagedCommittedFrame::new();
    let initial_etag: u32 = kani::any();
    kani::assume(initial_etag != 0);
    state.begin_upload(10, &budget).unwrap();
    state.commit(Some(initial_etag)).unwrap();

    let next_bytes: usize = kani::any();
    if state.begin_upload(next_bytes, &budget).is_ok() {
        assert!(next_bytes <= budget.max_encoded_input);
        let delta: u32 = kani::any();
        if let Err(err) = state.advance_time(delta, &budget) {
            assert!(err == VirtualTagError::Timeout);
            assert!(!state.staged_active());
        }
    }
    assert!(state.committed_etag() == Some(initial_etag));
}

#[kani::proof]
#[kani::unwind(18)]
fn proof_virtual_tag_rx_overflow_preserves_committed() {
    let layout = ControllerLayout {
        width: 16,
        height: 8,
        bits_per_pixel: 1,
        planes: 1,
    };
    let mut budget = small_budget();
    budget.max_packed_bytes = 16;
    budget.max_inflated_bytes = 16;
    budget.max_encoded_input = 16;
    let profile = VirtualTagProfile::mode0_readonly(layout, budget);
    let config = [5, 0, 1, 0xbd, 0xdc];
    let mut staging = [0u8; 16];
    let mut committed = [0x42u8; 16];
    let mut rx = BaselineVirtualTag::new(profile, &config, &mut staging, &mut committed).unwrap();

    let mut out = [0u8; 32];
    let mut refresh = [0u8; 8];
    rx.handle_command(&[0x00, 0x70], &mut out, &mut refresh)
        .unwrap();

    let mut cmd = [0u8; 22];
    cmd[0] = 0x00;
    cmd[1] = 0x71;
    let chunk_len: usize = kani::any();
    kani::assume(chunk_len <= 20);
    rx.handle_command(&cmd[..2 + chunk_len], &mut out, &mut refresh)
        .unwrap();
    if chunk_len > 16 {
        assert!(out[0] == 0xff && out[1] == 0x71);
    }
    assert!(rx.committed_snapshot().is_empty());
}
