use od_proto::generated::wire_constants as wire;
use od_proto::pipe::{PipePartial, PipeRefreshMode, PipeStartConfig, PipeTransfer};
use od_proto::virtual_tag::{ControllerLayout, SafetyBudget, VirtualTagProfile};
use od_proto::virtual_tag_pipe::{inflate_zlib_stored, InflateError, PipeVirtualTag};
use od_proto::virtual_tag_rx::RxReply;

fn zlib_stored_wrap(data: &[u8]) -> std::vec::Vec<u8> {
    let mut out = std::vec![0x78, 0x01, 0x01];
    let len = data.len() as u16;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&(!len).to_le_bytes());
    out.extend_from_slice(data);
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in data {
        s1 = (s1 + u32::from(b)) % 65521;
        s2 = (s2 + s1) % 65521;
    }
    out.extend_from_slice(&((s2 << 16) | s1).to_be_bytes());
    out
}

fn pipe_profile() -> VirtualTagProfile {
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
        max_encoded_input: 64,
        max_queued_events: 4,
        max_peers: 1,
        max_work_per_poll: 8,
        max_gatt_envelope: wire::OD_BLE_MAX_FRAME as usize,
        max_lan_envelope: wire::OD_LAN_MAX_FRAME as usize,
        timeout_ms: 5000,
        max_retries: 2,
    };
    VirtualTagProfile::partial_support(layout, budget)
}

#[test]
fn pipe_compressed_full_and_partial_commit_preserves_outer_pixels() {
    let profile = pipe_profile();
    let mut enc = [0u8; 64];
    let mut inf = [0u8; 16];
    let mut com = [0u8; 16];
    let mut rx = PipeVirtualTag::new(profile, &mut enc, &mut inf, &mut com).unwrap();

    let mut tx = PipeTransfer::new();
    let mut cmd = [0u8; 64];
    let mut reply = [0u8; 32];
    let mut refresh = [0u8; 8];

    // 1. Compressed full commit (16 bytes of 0x11)
    let full_raw = [0x11u8; 16];
    let full_zlib = zlib_stored_wrap(&full_raw);

    let clen = tx
        .start(
            PipeStartConfig {
                flags: wire::PIPE_FLAG_COMPRESSED as u8,
                req_window: 4,
                req_ack_every: 1,
                client_max_frame: 64,
                total_size: 16,
                partial: None,
            },
            &mut cmd,
        )
        .unwrap();
    let RxReply::Single { len: rlen } = rx
        .handle_command(&cmd[..clen], &mut reply, &mut refresh)
        .unwrap()
    else {
        panic!("expected Single");
    };
    tx.handle_frame(&reply[..rlen]).unwrap();

    let (_, dlen) = tx.next_data_frame(&full_zlib, &mut cmd).unwrap();
    let RxReply::Single { len: rlen } = rx
        .handle_command(&cmd[..dlen], &mut reply, &mut refresh)
        .unwrap()
    else {
        panic!("expected Single");
    };
    tx.handle_frame(&reply[..rlen]).unwrap();

    let elen = tx
        .encode_end(PipeRefreshMode::Full, Some(0xaaaa_0001), &mut cmd)
        .unwrap();
    let RxReply::EndWithRefresh {
        end_len,
        refresh_len,
    } = rx
        .handle_command(&cmd[..elen], &mut reply, &mut refresh)
        .unwrap()
    else {
        panic!("expected EndWithRefresh");
    };
    tx.handle_frame(&reply[..end_len]).unwrap();
    tx.handle_frame(&refresh[..refresh_len]).unwrap();

    assert_eq!(rx.committed_etag(), Some(0xaaaa_0001));
    assert_eq!(rx.committed_snapshot(), &full_raw);

    // 2. Partial commit: 8x4 rectangle at (8, 2) with 0x99, preserving outer 0x11 pixels.
    let mut tx2 = PipeTransfer::new();
    let partial_raw = [0x99u8; 4];
    let partial_zlib = zlib_stored_wrap(&partial_raw);
    let clen = tx2
        .start(
            PipeStartConfig {
                flags: (wire::PIPE_FLAG_COMPRESSED | wire::PIPE_FLAG_PARTIAL) as u8,
                req_window: 4,
                req_ack_every: 1,
                client_max_frame: 64,
                total_size: 4,
                partial: Some(PipePartial {
                    old_etag: 0xaaaa_0001,
                    x: 8,
                    y: 2,
                    w: 8,
                    h: 4,
                }),
            },
            &mut cmd,
        )
        .unwrap();
    let RxReply::Single { len: rlen } = rx
        .handle_command(&cmd[..clen], &mut reply, &mut refresh)
        .unwrap()
    else {
        panic!("expected Single");
    };
    tx2.handle_frame(&reply[..rlen]).unwrap();
    let (_, dlen) = tx2.next_data_frame(&partial_zlib, &mut cmd).unwrap();
    let RxReply::Single { len: rlen } = rx
        .handle_command(&cmd[..dlen], &mut reply, &mut refresh)
        .unwrap()
    else {
        panic!("expected Single");
    };
    tx2.handle_frame(&reply[..rlen]).unwrap();
    let elen = tx2
        .encode_end(PipeRefreshMode::Partial, Some(0xbbbb_0002), &mut cmd)
        .unwrap();
    let RxReply::EndWithRefresh {
        end_len,
        refresh_len,
    } = rx
        .handle_command(&cmd[..elen], &mut reply, &mut refresh)
        .unwrap()
    else {
        panic!("expected EndWithRefresh");
    };
    tx2.handle_frame(&reply[..end_len]).unwrap();
    tx2.handle_frame(&refresh[..refresh_len]).unwrap();

    assert_eq!(rx.committed_etag(), Some(0xbbbb_0002));
    let snap = rx.committed_snapshot();
    // Row 0..2 untouched (0x11), rows 2..6 have byte 1 = 0x99, byte 0 = 0x11
    assert_eq!(snap[0], 0x11);
    assert_eq!(snap[1], 0x11);
    assert_eq!(snap[4], 0x11);
    assert_eq!(snap[5], 0x99);
    assert_eq!(snap[12], 0x11);
    assert_eq!(snap[13], 0x11);

    // 3. Stale ETag is rejected with OD_ERR_PIPE_START_ETAG_MISMATCH and preserves snapshot.
    let mut tx3 = PipeTransfer::new();
    let clen = tx3
        .start(
            PipeStartConfig {
                flags: (wire::PIPE_FLAG_COMPRESSED | wire::PIPE_FLAG_PARTIAL) as u8,
                req_window: 4,
                req_ack_every: 1,
                client_max_frame: 64,
                total_size: 4,
                partial: Some(PipePartial {
                    old_etag: 0xaaaa_0001, // stale!
                    x: 8,
                    y: 2,
                    w: 8,
                    h: 4,
                }),
            },
            &mut cmd,
        )
        .unwrap();
    let RxReply::Single { len: rlen } = rx
        .handle_command(&cmd[..clen], &mut reply, &mut refresh)
        .unwrap()
    else {
        panic!("expected Single");
    };
    assert_eq!(
        &reply[..rlen],
        &[
            0xff,
            0x80,
            wire::OD_ERR_PIPE_START_ETAG_MISMATCH as u8,
            0x00
        ]
    );
    assert_eq!(rx.committed_etag(), Some(0xbbbb_0002));
}

#[test]
fn inflate_rejects_malformed_overflow_length_and_adler_mismatch() {
    let mut out = [0u8; 4];
    assert_eq!(
        inflate_zlib_stored(&[0x00, 0x00, 0, 0, 0, 0], &mut out, 4),
        Err(InflateError::InvalidHeader)
    );
    let too_big = zlib_stored_wrap(&[1, 2, 3, 4, 5]);
    assert_eq!(
        inflate_zlib_stored(&too_big, &mut out, 4),
        Err(InflateError::OutputOverflow)
    );
    let valid3 = zlib_stored_wrap(&[1, 2, 3]);
    assert_eq!(
        inflate_zlib_stored(&valid3, &mut out, 4),
        Err(InflateError::LengthMismatch)
    );
    let mut bad_adler = zlib_stored_wrap(&[1, 2, 3, 4]);
    let last = bad_adler.len() - 1;
    bad_adler[last] ^= 0xff;
    assert_eq!(
        inflate_zlib_stored(&bad_adler, &mut out, 4),
        Err(InflateError::AdlerMismatch)
    );
}
