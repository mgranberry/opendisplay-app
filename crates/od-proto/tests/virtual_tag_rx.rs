use od_proto::generated::wire_constants as wire;
use od_proto::virtual_tag::{ControllerLayout, SafetyBudget, VirtualTagProfile};
use od_proto::virtual_tag_rx::{BaselineVirtualTag, RxReply};

fn small_profile() -> VirtualTagProfile {
    let layout = ControllerLayout {
        width: 16,
        height: 8,
        bits_per_pixel: 1,
        planes: 1,
    };
    let budget = SafetyBudget {
        max_command_bytes: 256,
        max_config_bytes: 256,
        max_width: 16,
        max_height: 8,
        max_packed_bytes: 16,
        max_inflated_bytes: 16,
        max_encoded_input: 16,
        max_queued_events: 4,
        max_peers: 1,
        max_work_per_poll: 8,
        max_gatt_envelope: wire::OD_BLE_MAX_FRAME as usize,
        max_lan_envelope: wire::OD_LAN_MAX_FRAME as usize,
        timeout_ms: 5000,
        max_retries: 2,
    };
    VirtualTagProfile::mode0_readonly(layout, budget)
}

#[test]
fn baseline_mode0_upload_config_read_and_recovery() {
    let profile = small_profile();
    let config = [5, 0, 1, 0xbd, 0xdc];
    let mut staging = [0u8; 16];
    let mut committed = [0u8; 16];
    let mut rx = BaselineVirtualTag::new(profile, &config, &mut staging, &mut committed).unwrap();

    let mut out = [0u8; 128];
    let mut refresh = [0u8; 8];

    // Config read returns chunk 0 with total_len = 5.
    assert_eq!(
        rx.handle_command(&[0x00, 0x40], &mut out, &mut refresh)
            .unwrap(),
        RxReply::Single { len: 11 }
    );
    assert_eq!(&out[..11], &[0x00, 0x40, 0, 0, 5, 0, 5, 0, 1, 0xbd, 0xdc]);

    // Unsupported compressed start is NACKed.
    assert_eq!(
        rx.handle_command(&[0x00, 0x70, 1, 2, 3, 4], &mut out, &mut refresh)
            .unwrap(),
        RxReply::Single { len: 2 }
    );
    assert_eq!(&out[..2], &[0xff, 0x70]);

    // Successful mode 0 upload: 16 bytes in two 8-byte chunks.
    rx.handle_command(&[0x00, 0x70], &mut out, &mut refresh)
        .unwrap();
    assert_eq!(&out[..2], &[0x00, 0x70]);
    rx.handle_command(
        &[0x00, 0x71, 1, 2, 3, 4, 5, 6, 7, 8],
        &mut out,
        &mut refresh,
    )
    .unwrap();
    rx.handle_command(
        &[0x00, 0x71, 9, 10, 11, 12, 13, 14, 15, 16],
        &mut out,
        &mut refresh,
    )
    .unwrap();
    assert_eq!(
        rx.handle_command(&[0x00, 0x72], &mut out, &mut refresh)
            .unwrap(),
        RxReply::EndWithRefresh {
            end_len: 2,
            refresh_len: 2
        }
    );
    assert_eq!(&out[..2], &[0x00, 0x72]);
    assert_eq!(&refresh[..2], &[0x00, 0x73]);
    assert_eq!(
        rx.committed_snapshot(),
        &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
    );

    // Incomplete upload fails END and preserves previous committed snapshot.
    rx.handle_command(&[0x00, 0x70], &mut out, &mut refresh)
        .unwrap();
    rx.handle_command(&[0x00, 0x71, 0xaa, 0xbb], &mut out, &mut refresh)
        .unwrap();
    rx.handle_command(&[0x00, 0x72], &mut out, &mut refresh)
        .unwrap();
    assert_eq!(&out[..2], &[0xff, 0x72]);
    assert_eq!(
        rx.committed_snapshot(),
        &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
    );
}
