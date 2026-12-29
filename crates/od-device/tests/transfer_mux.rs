//! Integration tests for `TransferMux`, `DeviceCore`, `SharedDevice`, and
//! `CMD_DRIVE_WRITE_START` admission / inflater isolation.

use od_device::{
    DeviceCore, DeviceError, DisplayConfiguration, PartialRect, RefreshMode, SharedDevice,
    MAX_DEVICE_REPLY_LEN,
};
use od_proto::direct::DirectRefreshMode;
use od_proto::generated::wire_constants as wire;

#[test]
fn upload_streams_chunks_and_retires_connections() {
    let display = DisplayConfiguration {
        width: 640,
        height: 480,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: false,
    };
    let mut device = SharedDevice::<38400>::new(display).unwrap();
    #[cfg(all(
        not(all(feature = "bounded-inflate", not(feature = "zlib-rs"))),
        not(feature = "pipe-sr")
    ))]
    assert!(
        core::mem::size_of_val(&device) < 256,
        "SharedDevice size = {} bytes",
        core::mem::size_of_val(&device)
    );
    #[cfg(all(
        not(all(feature = "bounded-inflate", not(feature = "zlib-rs"))),
        feature = "pipe-sr"
    ))]
    assert!(core::mem::size_of_val(&device) <= 5120);
    #[cfg(all(
        feature = "bounded-inflate",
        feature = "inflate-wide-lut",
        not(feature = "zlib-rs")
    ))]
    assert!(core::mem::size_of_val(&device) <= 7168);
    #[cfg(all(
        feature = "bounded-inflate",
        feature = "inflate-compact",
        not(feature = "inflate-wide-lut"),
        not(feature = "zlib-rs")
    ))]
    assert!(core::mem::size_of_val(&device) <= 1600);
    #[cfg(all(
        feature = "bounded-inflate",
        not(feature = "inflate-compact"),
        not(feature = "inflate-wide-lut"),
        not(feature = "zlib-rs")
    ))]
    assert!(core::mem::size_of_val(&device) <= 2560);
    let a = device.connect().unwrap();
    let b = device.connect().unwrap();
    let start = [0, wire::CMD_DIRECT_WRITE_START as u8];
    let end = [0, wire::CMD_DIRECT_WRITE_END as u8];
    assert_eq!(
        device.on_request(a, &start).unwrap().response(),
        &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
    );
    assert_eq!(
        device.on_request(b, &start).unwrap().response(),
        &[
            wire::RESP_NACK as u8,
            wire::CMD_DIRECT_WRITE_START as u8,
            wire::OD_ERR_PANEL_BUSY as u8,
        ]
    );
    let mut packet = [0u8; 242];
    packet[1] = wire::CMD_DIRECT_WRITE_DATA as u8;
    for index in 0..160 {
        packet[2..].fill(index as u8);
        assert_eq!(
            device.on_request(a, &packet).unwrap().data_offset,
            Some(index * 240)
        );
    }
    let end_reply = device.on_request(a, &end).unwrap();
    assert!(end_reply.refresh_pending);
    assert!(!end_reply.image_complete);
    assert_eq!(
        end_reply.response(),
        &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8]
    );
    let refresh_reply = device.complete_refresh(a, true).unwrap();
    assert!(refresh_reply.image_complete);
    assert_eq!(
        refresh_reply.response(),
        &[
            wire::RESP_ACK as u8,
            wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8
        ]
    );
    device.disconnect(a);
    assert_eq!(
        device.on_request(a, &start),
        Err(DeviceError::RetiredConnection)
    );
}

#[test]
fn conflicting_and_invalid_packets_preserve_upload_progress() {
    let display = DisplayConfiguration {
        width: 9,
        height: 3,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: false,
    };
    let mut device = SharedDevice::<6>::new(display).unwrap();
    let a = device.connect().unwrap();
    let b = device.connect().unwrap();
    let start = [0, wire::CMD_DIRECT_WRITE_START as u8];
    let end = [0, wire::CMD_DIRECT_WRITE_END as u8];
    let data = wire::CMD_DIRECT_WRITE_DATA as u8;
    device.on_request(a, &start).unwrap();
    assert_eq!(
        device
            .on_request(a, &[0, data, 1, 2, 3])
            .unwrap()
            .data_offset,
        Some(0)
    );
    assert!(!device.on_request(b, &start).unwrap().is_ack());
    assert!(!device.on_request(b, &[0, data, 9]).unwrap().is_ack());
    assert!(!device
        .on_request(a, &[0, data, 4, 5, 6, 7])
        .unwrap()
        .is_ack());
    assert_eq!(
        device
            .on_request(a, &[0, data, 4, 5, 6])
            .unwrap()
            .data_offset,
        Some(3)
    );
    assert!(device.on_request(a, &end).unwrap().refresh_pending);
    // While refreshing, even the owning connection's START is rejected as busy (`OD-203` `R11`).
    assert!(!device.on_request(a, &start).unwrap().is_ack());
    assert!(device.complete_refresh(a, true).unwrap().image_complete);
    assert!(device.on_request(a, &start).is_ok());
    assert!(!device.abort_upload(b));
    assert!(device.abort_upload(a));
    assert!(device.on_request(b, &start).unwrap().is_ack());
    device.disconnect(b);
}

#[test]
fn failed_upload_releases_ownership_and_preserves_partial_nack_length() {
    use od_proto::direct::{
        DirectError, DirectEvent, DirectTransfer, PartialNack, PartialStartConfig,
    };

    let display = DisplayConfiguration {
        width: 16,
        height: 8,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: false,
    };
    let mut device = SharedDevice::<16>::new(display).unwrap();
    let a = device.connect().unwrap();
    let b = device.connect().unwrap();
    let start = [0, wire::CMD_DIRECT_WRITE_START as u8];
    let end = [0, wire::CMD_DIRECT_WRITE_END as u8];

    // 1. A starts, sends premature END -> NACK, ownership released for A retry and B acquire.
    assert!(device.on_request(a, &start).unwrap().is_ack());
    let bad_end = device.on_request(a, &end).unwrap();
    assert_eq!(
        bad_end.response(),
        &[wire::RESP_NACK as u8, wire::CMD_DIRECT_WRITE_END as u8]
    );
    assert!(device.on_request(b, &start).unwrap().is_ack());
    // Stale A cannot abort B's newly acquired upload.
    assert!(!device.abort_upload(a));
    assert!(device.abort_upload(b));
    // A can also re-acquire after failure recovery.
    assert!(device.on_request(a, &start).unwrap().is_ack());
    assert!(device.abort_upload(a));

    // 2. Partial START against device with partial disabled returns exact 3-byte FF 76 07.
    let mut dt = DirectTransfer::new();
    let mut pframe = [0u8; 32];
    let plen = dt
        .start_partial(
            PartialStartConfig {
                flags: 0,
                old_etag: 1,
                new_etag: 2,
                x: 0,
                y: 0,
                w: 8,
                h: 4,
                is_1bpp: true,
            },
            &[],
            &mut pframe,
        )
        .unwrap();
    let preply = device.on_request(a, &pframe[..plen]).unwrap();
    assert_eq!(preply.response(), &[0xFF, 0x76, 0x07]);
    assert_eq!(
        dt.handle_frame(preply.response()),
        Err(DirectError::PartialRejected(PartialNack::Unsupported))
    );

    // 3. Complete refresh ordering: exactly one END ACK then refresh timeout or success.
    let mut dt_ok = DirectTransfer::new();
    let mut buf = [0u8; 32];
    let n = dt_ok.start_direct(None, &[], &mut buf).unwrap();
    let r = device.on_request(a, &buf[..n]).unwrap();
    assert_eq!(dt_ok.handle_frame(r.response()), Ok(DirectEvent::Started));
    let n = dt_ok.encode_data(&[0xAA; 16], &mut buf).unwrap();
    let r = device.on_request(a, &buf[..n]).unwrap();
    assert_eq!(dt_ok.handle_frame(r.response()), Ok(DirectEvent::DataAcked));
    let n = dt_ok
        .encode_end(DirectRefreshMode::Full, None, &mut buf)
        .unwrap();
    let r = device.on_request(a, &buf[..n]).unwrap();
    assert!(r.refresh_pending);
    assert_eq!(dt_ok.handle_frame(r.response()), Ok(DirectEvent::EndAcked));
    // B cannot complete A's refresh or start during A's refresh.
    assert_eq!(
        device.complete_refresh(b, true),
        Err(DeviceError::InvalidRequest)
    );
    assert!(!device.on_request(b, &start).unwrap().is_ack());
    let fin = device.complete_refresh(a, true).unwrap();
    assert_eq!(fin.response(), &[0x00, 0x73]);
    assert_eq!(
        dt_ok.handle_frame(fin.response()),
        Ok(DirectEvent::Complete { new_etag: None })
    );
}

#[cfg(any(feature = "bounded-inflate", feature = "zlib-rs"))]
#[test]
fn compressed_direct_upload_inflates_via_zlib_rs() {
    let display = DisplayConfiguration {
        width: 9,
        height: 3,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: false,
    };
    let mut device = SharedDevice::<6>::new(display).unwrap();
    let gen = device.connect().unwrap();
    let start = [0, wire::CMD_DIRECT_WRITE_START as u8, 6, 0, 0, 0];
    assert!(device.on_request(gen, &start).unwrap().is_ack());

    let zlib_stored = [
        0,
        wire::CMD_DIRECT_WRITE_DATA as u8,
        0x18,
        0x19,
        0x01,
        0x06,
        0x00,
        0xf9,
        0xff,
        0xaa,
        0xbb,
        0xcc,
        0xdd,
        0xee,
        0xff,
        0x10,
        0x4b,
        0x04,
        0xfc,
    ];
    let mut out = [0u8; 6];
    let mut written = 0usize;
    let reply = device
        .on_request_with_sink(gen, &zlib_stored, |offset, chunk| {
            let start = offset as usize;
            out[start..start + chunk.len()].copy_from_slice(chunk);
            written += chunk.len();
        })
        .unwrap();
    assert!(reply.is_ack());
    let end = [0, wire::CMD_DIRECT_WRITE_END as u8];
    let end_reply = device.on_request(gen, &end).unwrap();
    assert!(end_reply.refresh_pending);
    assert_eq!(written, 6);
    assert_eq!(out, [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);

    #[cfg(all(feature = "bounded-inflate", not(feature = "zlib-rs")))]
    {
        device.disconnect(gen);
        let gen2 = device.connect().unwrap();
        assert!(device.on_request(gen2, &start).unwrap().is_ack());
        let mut bad_cinfo = zlib_stored;
        bad_cinfo[2] = 0x78;
        bad_cinfo[3] = 0x01;
        let nack = device
            .on_request_with_sink(gen2, &bad_cinfo, |_, _| {})
            .unwrap();
        assert!(!nack.is_ack());
    }
}

#[test]
fn pipe_upload_idle_sack_mutual_exclusion_and_fallible_sink() {
    use od_proto::pipe::{PipeEvent, PipeStartConfig, PipeTransfer};

    let display = DisplayConfiguration {
        width: 16,
        height: 8,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: false,
    };
    let mut device = SharedDevice::<16>::new(display).unwrap();
    let a = device.connect().unwrap();
    let b = device.connect().unwrap();

    let mut pt = PipeTransfer::new();
    let mut frame = [0u8; 64];
    let start_len = pt
        .start(
            PipeStartConfig {
                flags: 0,
                req_window: 8,
                req_ack_every: 4,
                client_max_frame: 16,
                total_size: 16,
                partial: None,
            },
            &mut frame,
        )
        .unwrap();

    let start_reply = device.on_request(a, &frame[..start_len]).unwrap();
    assert!(start_reply.begin_frame_pending);
    assert!(matches!(
        pt.handle_frame(start_reply.response()),
        Ok(PipeEvent::Negotiated(_))
    ));

    // Direct DATA cannot interleave with an active Pipe upload.
    assert!(!device
        .on_request(a, &[0, wire::CMD_DIRECT_WRITE_DATA as u8, 0xAA])
        .unwrap()
        .is_ack());
    // Other connection B is also rejected.
    assert!(!device
        .on_request(b, &[0, wire::CMD_DIRECT_WRITE_START as u8])
        .unwrap()
        .is_ack());

    // Chunk 0 (5 of 16 bytes): emits an immediate SACK even with ack_every = 4.
    let payload = [0x5Au8; 16];
    let mut received = [0u8; 16];
    let mut rec_len = 0usize;
    let (_, dlen0) = pt.next_data_frame(&payload[..5], &mut frame).unwrap();
    let reply0 = device
        .on_request_with_sink(a, &frame[..dlen0], |off, bytes| {
            let s = off as usize;
            received[s..s + bytes.len()].copy_from_slice(bytes);
            rec_len += bytes.len();
        })
        .unwrap();
    assert!(!reply0.response().is_empty());
    assert!(!device.has_pending_sack(a));
    assert!(matches!(
        pt.handle_frame(reply0.response()),
        Ok(PipeEvent::Acked(_))
    ));

    // Chunk 1 (10 of 16 bytes, < ack_every = 4): reply is empty, has_pending_sack() is true.
    let (_, dlen1) = pt.next_data_frame(&payload[5..10], &mut frame).unwrap();
    let reply1 = device
        .on_request_with_sink(a, &frame[..dlen1], |off, bytes| {
            let s = off as usize;
            received[s..s + bytes.len()].copy_from_slice(bytes);
            rec_len += bytes.len();
        })
        .unwrap();
    assert!(reply1.response().is_empty());
    assert!(device.has_pending_sack(a));
    let mut sack_buf = [0u8; MAX_DEVICE_REPLY_LEN];
    let sack_len = device.encode_idle_sack(a, &mut sack_buf).unwrap();
    assert!(sack_len > 0);
    assert!(!device.has_pending_sack(a));
    assert!(matches!(
        pt.handle_frame(&sack_buf[..sack_len]),
        Ok(PipeEvent::Acked(_))
    ));

    // Chunk 2 (completes 16/16 bytes -> PipeReceiver auto-commits refresh).
    let (_, dlen2) = pt.next_data_frame(&payload[10..], &mut frame).unwrap();
    let reply2 = device
        .on_request_with_sink(a, &frame[..dlen2], |off, bytes| {
            let s = off as usize;
            received[s..s + bytes.len()].copy_from_slice(bytes);
            rec_len += bytes.len();
        })
        .unwrap();
    assert!(reply2.refresh_pending);
    assert_eq!(
        reply2.response(),
        &[wire::RESP_ACK as u8, wire::CMD_PIPE_WRITE_END as u8]
    );
    let fin = device.complete_refresh(a, true).unwrap();
    assert!(fin.image_complete);
    assert_eq!(
        fin.response(),
        &[
            wire::RESP_ACK as u8,
            wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8
        ]
    );
    assert_eq!(rec_len, 16);
    assert_eq!(received, payload);

    // Fallible sink failure aborts the upload and releases ownership.
    let mut pt2 = PipeTransfer::new();
    let slen = pt2
        .start(
            PipeStartConfig {
                flags: 0,
                req_window: 8,
                req_ack_every: 1,
                client_max_frame: 16,
                total_size: 16,
                partial: None,
            },
            &mut frame,
        )
        .unwrap();
    let sreply = device.on_request(a, &frame[..slen]).unwrap();
    assert!(sreply.begin_frame_pending);
    pt2.handle_frame(sreply.response()).unwrap();
    let (_, dlen) = pt2.next_data_frame(&payload[..8], &mut frame).unwrap();
    let fail_reply = device
        .on_request_with_fallible_sink(a, &frame[..dlen], |_, _| Err(()))
        .unwrap();
    assert!(fail_reply.abort_pending);
    assert!(!fail_reply.is_ack());
    // Ownership released, so B can start immediately.
    assert!(device
        .on_request(b, &[0, wire::CMD_DIRECT_WRITE_START as u8])
        .unwrap()
        .is_ack());
    assert!(device.disconnect(b));
}

#[test]
fn partial_and_fast_refresh_propagate_through_device_reply() {
    let display = DisplayConfiguration {
        width: 16,
        height: 8,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: true,
    };
    let mut device = SharedDevice::<16>::new(display).unwrap();
    let conn = device.connect().unwrap();

    // Fast full update via Direct: START -> DATA -> END(Fast=1).
    let start_reply = device
        .on_request(conn, &[0, wire::CMD_DIRECT_WRITE_START as u8])
        .unwrap();
    assert!(start_reply.begin_frame_pending);
    assert_eq!(start_reply.partial_rect, None);
    let mut data_frame = [0u8; 18];
    data_frame[1] = wire::CMD_DIRECT_WRITE_DATA as u8;
    data_frame[2..].fill(0xAA);
    assert!(device.on_request(conn, &data_frame).unwrap().is_ack());
    let end_frame = [
        0,
        wire::CMD_DIRECT_WRITE_END as u8,
        DirectRefreshMode::Fast as u8,
        0x11,
        0x22,
        0x33,
        0x44,
    ];
    let end_reply = device.on_request(conn, &end_frame).unwrap();
    assert!(end_reply.refresh_pending);
    assert_eq!(end_reply.refresh_mode, RefreshMode::Fast);
    assert!(device.complete_refresh(conn, true).unwrap().image_complete);

    // Partial update via Direct 0x0076 (8x4 rect at x=8, y=2).
    let old_etag = 0x1122_3344u32;
    let new_etag = 0x1234_5678u32;
    let mut partial_start = [0u8; 20];
    partial_start[0] = 0;
    partial_start[1] = wire::CMD_PARTIAL_WRITE_START as u8;
    partial_start[2] = 0;
    partial_start[3..7].copy_from_slice(&old_etag.to_be_bytes());
    partial_start[7..11].copy_from_slice(&new_etag.to_be_bytes());
    partial_start[11..13].copy_from_slice(&8u16.to_be_bytes());
    partial_start[13..15].copy_from_slice(&2u16.to_be_bytes());
    partial_start[15..17].copy_from_slice(&8u16.to_be_bytes());
    partial_start[17..19].copy_from_slice(&4u16.to_be_bytes());
    let p_start = device.on_request(conn, &partial_start[..19]).unwrap();
    assert!(p_start.is_ack());
    assert!(p_start.begin_frame_pending);
    assert_eq!(
        p_start.partial_rect,
        Some(PartialRect {
            x: 8,
            y: 2,
            w: 8,
            h: 4
        })
    );
    let p_data = [
        0,
        wire::CMD_DIRECT_WRITE_DATA as u8,
        0x55,
        0x55,
        0x55,
        0x55,
        0xAA,
        0xAA,
        0xAA,
        0xAA,
    ];
    assert!(device.on_request(conn, &p_data).unwrap().is_ack());
    let p_end = [
        0,
        wire::CMD_DIRECT_WRITE_END as u8,
        DirectRefreshMode::Partial as u8,
    ];
    let p_end_reply = device.on_request(conn, &p_end).unwrap();
    assert!(p_end_reply.refresh_pending);
    assert_eq!(p_end_reply.refresh_mode, RefreshMode::Partial);
    device.disconnect(conn);
}

#[test]
fn device_core_handles_drive_write_start_for_gray4_on_1bpp_default() {
    use od_proto::config::encode_config;
    use od_proto::direct::{DirectTransfer, DriveStartConfig};
    use od_proto::generated::tlv_schema::DisplayConfig;

    let mut disp = DisplayConfig::zeroed();
    disp.set_pixel_width(800);
    disp.set_pixel_height(480);
    disp.set_color_scheme(wire::ColorScheme::Mono as u8);
    disp.set_partial_update_support(1);

    let mut pkts = [0u8; 1024];
    let mut pos = 0usize;
    pkts[pos] = 0;
    pkts[pos + 1] = DisplayConfig::<()>::ID;
    pos += 2;
    pkts[pos..pos + disp.as_bytes().len()].copy_from_slice(disp.as_bytes());
    pos += disp.as_bytes().len();
    for pkt in od_device::generated::drive_presets::EP426_800X480.packets {
        pkts[pos] = pkt.number;
        pkts[pos + 1] = pkt.id;
        pkts[pos + 2..pos + 4].copy_from_slice(&(pkt.body.len() as u16).to_le_bytes());
        pos += 4;
        pkts[pos..pos + pkt.body.len()].copy_from_slice(pkt.body);
        pos += pkt.body.len();
    }
    let mut config_blob = [0u8; 1280];
    let cfg_len = encode_config(&pkts[..pos], &mut config_blob).unwrap();

    let mono_display = DisplayConfiguration {
        width: 800,
        height: 480,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: true,
    };
    let mut core = DeviceCore::<96_000>::new(mono_display).unwrap();

    let mut tx = DirectTransfer::new();
    let mut req = [0u8; 32];
    let bad_len = tx
        .start_drive(
            DriveStartConfig {
                mode: 9,
                refresh: DirectRefreshMode::Full,
                flags: 0,
                reserved: 0,
                old_etag: None,
                rect: None,
                uncompressed_size: None,
            },
            &[],
            &mut req,
        )
        .unwrap();
    let (bad_reply, _) = core
        .handle_drive_write_start(&req[..bad_len], &config_blob[..cfg_len])
        .unwrap();
    assert_eq!(
        bad_reply.response(),
        &[
            wire::RESP_NACK as u8,
            wire::CMD_DRIVE_WRITE_START as u8,
            wire::OD_ERR_DRIVE_BAD_MODE as u8,
            9
        ]
    );

    let mut tx2 = DirectTransfer::new();
    let ok_len = tx2
        .start_drive(
            DriveStartConfig {
                mode: 2,
                refresh: DirectRefreshMode::Full,
                flags: 0,
                reserved: 0,
                old_etag: None,
                rect: None,
                uncompressed_size: None,
            },
            &[],
            &mut req,
        )
        .unwrap();
    let (ok_reply, offset) = core
        .handle_drive_write_start(&req[..ok_len], &config_blob[..cfg_len])
        .unwrap();
    assert_eq!(offset, ok_len);
    assert!(ok_reply.begin_frame_pending);
    assert_eq!(ok_reply.drive_mode, Some(2));
    assert_eq!(
        ok_reply.active_display.map(|d| d.color_scheme),
        Some(wire::ColorScheme::Gray4 as u8)
    );
    assert_eq!(
        ok_reply.response(),
        &[
            wire::RESP_ACK as u8,
            wire::CMD_DRIVE_WRITE_START as u8,
            2,
            1,
            0x7f
        ]
    );
}

#[test]
fn device_core_handles_pipelined_drive_write_start_data_and_end_for_gray4_on_1bpp_default() {
    use od_proto::config::encode_config;
    use od_proto::direct::DriveStartConfig;
    use od_proto::generated::tlv_schema::DisplayConfig;
    use od_proto::pipe::{PipeEvent, PipeRefreshMode, PipeTransfer};

    let mut disp = DisplayConfig::zeroed();
    disp.set_pixel_width(800);
    disp.set_pixel_height(480);
    disp.set_color_scheme(wire::ColorScheme::Mono as u8);
    disp.set_partial_update_support(1);

    let mut pkts = [0u8; 1024];
    let mut pos = 0usize;
    pkts[pos] = 0;
    pkts[pos + 1] = DisplayConfig::<()>::ID;
    pos += 2;
    pkts[pos..pos + disp.as_bytes().len()].copy_from_slice(disp.as_bytes());
    pos += disp.as_bytes().len();
    for pkt in od_device::generated::drive_presets::EP426_800X480.packets {
        pkts[pos] = pkt.number;
        pkts[pos + 1] = pkt.id;
        pkts[pos + 2..pos + 4].copy_from_slice(&(pkt.body.len() as u16).to_le_bytes());
        pos += 4;
        pkts[pos..pos + pkt.body.len()].copy_from_slice(pkt.body);
        pos += pkt.body.len();
    }
    let mut config_blob = [0u8; 1280];
    let cfg_len = encode_config(&pkts[..pos], &mut config_blob).unwrap();

    let mono_display = DisplayConfiguration {
        width: 800,
        height: 480,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: true,
    };
    let mut core = DeviceCore::<96_000>::new(mono_display).unwrap();

    let mut tx = PipeTransfer::new();
    let mut req = [0u8; 256];
    let total_size = 96_000u32;
    let start_len = tx
        .start_drive_pipelined(
            DriveStartConfig {
                mode: 2,
                refresh: DirectRefreshMode::Full,
                flags: wire::DRIVE_WRITE_FLAG_PIPELINED as u8,
                reserved: 0,
                old_etag: None,
                rect: None,
                uncompressed_size: None,
            },
            total_size,
            wire::PIPE_MAX_FRAME as u16,
            &mut req,
        )
        .unwrap();

    let (start_reply, offset) = core
        .handle_drive_write_start(&req[..start_len], &config_blob[..cfg_len])
        .unwrap();
    assert_eq!(offset, start_len);
    assert!(start_reply.begin_frame_pending);
    assert_eq!(start_reply.drive_mode, Some(2));
    assert_eq!(
        start_reply.active_display.map(|d| d.color_scheme),
        Some(wire::ColorScheme::Gray4 as u8)
    );
    let ev = tx.handle_frame(start_reply.response()).unwrap();
    assert!(matches!(ev, PipeEvent::Negotiated(_)));

    let mut received = 0usize;
    let chunk_payload = [0xA5u8; 240];
    let mut sent = 0usize;
    while sent < total_size as usize {
        let n = (total_size as usize - sent).min(chunk_payload.len());
        let (_idx, frame_len) = tx.next_data_frame(&chunk_payload[..n], &mut req).unwrap();
        let reply = core
            .on_request_with_sink(&req[..frame_len], |_, data| {
                received += data.len();
            })
            .unwrap();
        if !reply.response().is_empty() {
            let ev = tx.handle_frame(reply.response()).unwrap();
            assert!(matches!(ev, PipeEvent::Acked(_)));
        }
        sent += n;
    }
    assert_eq!(received, total_size as usize);

    let end_len = tx
        .encode_end(PipeRefreshMode::Full, None, &mut req)
        .unwrap();
    let end_reply = core
        .on_request_with_sink(&req[..end_len], |_, _| {})
        .unwrap();
    assert!(end_reply.refresh_pending);
    assert_eq!(
        tx.handle_frame(end_reply.response()),
        Ok(PipeEvent::EndAcked)
    );
}

#[test]
fn all_upstream_mono_partial_presets_require_old_and_new_planes_in_drive_start() {
    use od_proto::config::{encode_config, FlexEnvelope};
    use od_proto::direct::DriveStartConfig;
    use od_proto::drive_modes::ConfiguredDriveMode;
    use od_proto::generated::tlv_schema::DisplayConfig;
    use od_proto::pipe::PipeTransfer;

    let mut mono_partial_count = 0usize;
    for preset in od_device::generated::drive_presets::ALL_PRESETS {
        let mut pkts = [0u8; 4096];
        let mut pos = 0usize;
        let mut disp = DisplayConfig::zeroed();
        disp.set_pixel_width(preset.width);
        disp.set_pixel_height(preset.height);
        disp.set_color_scheme(preset.color_scheme);
        disp.set_partial_update_support(wire::PartialUpdateSupport::Supported as u8);
        pkts[pos] = 0;
        pkts[pos + 1] = DisplayConfig::<()>::ID;
        pkts[pos + 2..pos + 2 + disp.as_bytes().len()].copy_from_slice(disp.as_bytes());
        pos += 2 + disp.as_bytes().len();
        for pkt in preset.packets {
            pkts[pos] = pkt.number;
            pkts[pos + 1] = pkt.id;
            pkts[pos + 2..pos + 4].copy_from_slice(&(pkt.body.len() as u16).to_le_bytes());
            pkts[pos + 4..pos + 4 + pkt.body.len()].copy_from_slice(pkt.body);
            pos += 4 + pkt.body.len();
        }
        let mut blob = [0u8; 4096];
        let len = encode_config(&pkts[..pos], &mut blob).unwrap();
        let env = FlexEnvelope::parse(&blob[..len]).unwrap();

        for item in env
            .tlvs()
            .iter_of::<od_proto::generated::tlv_schema::DisplayMode<'_>>()
        {
            let (_, mode) = item.unwrap();
            let name = mode.mode_name();
            let is_mono_partial = preset.color_scheme == wire::ColorScheme::Mono as u8
                && name.starts_with(b"partial");
            let meta = ConfiguredDriveMode::from_flex(&env, 0, mode.mode_index())
                .unwrap()
                .unwrap();
            if is_mono_partial {
                mono_partial_count += 1;
                assert!(
                    meta.requires_old_and_new_planes(),
                    "preset {} mode {} must require old+new planes",
                    preset.name,
                    mode.mode_index()
                );
                assert_eq!(meta.image_count(), 2);
            } else if name.starts_with(b"full") || name.starts_with(b"gray4") {
                assert!(
                    !meta.requires_old_and_new_planes(),
                    "preset {} mode {} must not require old+new planes",
                    preset.name,
                    mode.mode_index()
                );
            }
        }
    }
    assert!(
        mono_partial_count >= 9,
        "expected all 9 upstream mono partial presets, found {mono_partial_count}"
    );

    // Verify X4 (EP426_800X480) mode 1 ("partial") in handle_drive_write_start expects 96,000 B.
    let mut pkts = [0u8; 2048];
    let mut pos = 0usize;
    let mut disp = DisplayConfig::zeroed();
    disp.set_pixel_width(800);
    disp.set_pixel_height(480);
    disp.set_color_scheme(wire::ColorScheme::Mono as u8);
    disp.set_partial_update_support(wire::PartialUpdateSupport::Supported as u8);
    pkts[pos] = 0;
    pkts[pos + 1] = DisplayConfig::<()>::ID;
    pkts[pos + 2..pos + 2 + disp.as_bytes().len()].copy_from_slice(disp.as_bytes());
    pos += 2 + disp.as_bytes().len();
    for pkt in od_device::generated::drive_presets::EP426_800X480.packets {
        pkts[pos] = pkt.number;
        pkts[pos + 1] = pkt.id;
        pkts[pos + 2..pos + 4].copy_from_slice(&(pkt.body.len() as u16).to_le_bytes());
        pkts[pos + 4..pos + 4 + pkt.body.len()].copy_from_slice(pkt.body);
        pos += 4 + pkt.body.len();
    }
    let mut blob = [0u8; 2048];
    let len = encode_config(&pkts[..pos], &mut blob).unwrap();

    let mut core = DeviceCore::<96_000>::new(DisplayConfiguration {
        width: 800,
        height: 480,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: true,
    })
    .unwrap();
    let mut req = [0u8; 300];
    let mut tx = PipeTransfer::new();
    let cfg = DriveStartConfig {
        mode: 1,
        refresh: DirectRefreshMode::Partial,
        flags: wire::DRIVE_WRITE_FLAG_PIPELINED as u8,
        reserved: 0,
        old_etag: None,
        rect: None,
        uncompressed_size: None,
    };
    let start_len = tx
        .start_drive_pipelined(cfg, 96_000, 244, &mut req)
        .unwrap();
    let (reply, _) = core
        .handle_drive_write_start(&req[..start_len], &blob[..len])
        .unwrap();
    assert!(
        reply.begin_frame_pending,
        "unexpected reply={:02x?}",
        reply.response()
    );
    assert_eq!(reply.drive_mode, Some(1));
}

#[test]
fn committed_etag_syncs_across_direct_and_pipe_and_survives_failed_start() {
    use od_proto::direct::DirectTransfer;
    use od_proto::pipe::{PipeRefreshMode, PipeStartConfig, PipeTransfer};

    let disp = DisplayConfiguration {
        width: 16,
        height: 8,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: true,
    };
    let mut core = DeviceCore::<64>::new(disp).unwrap();
    let frame = [0xAAu8; 16];
    let mut req = [0u8; 64];

    // 1) Full Direct upload with etag = 0x1234_5678.
    let mut direct = DirectTransfer::new();
    let n = direct.start_direct(None, &[], &mut req).unwrap();
    let r = core.on_request(&req[..n]).unwrap();
    direct.handle_frame(r.response()).unwrap();
    let n = direct.encode_data(&frame, &mut req).unwrap();
    core.on_request(&req[..n]).unwrap();
    let n = direct
        .encode_end(DirectRefreshMode::Full, Some(0x1234_5678), &mut req)
        .unwrap();
    let r = core.on_request(&req[..n]).unwrap();
    assert!(r.refresh_pending);
    core.complete_refresh(true).unwrap();

    // 2) Pipe partial upload using the etag committed by Direct MUST succeed.
    let mut pipe = PipeTransfer::new();
    let n = pipe
        .start(
            PipeStartConfig {
                flags: wire::PIPE_FLAG_PARTIAL as u8,
                req_window: 4,
                req_ack_every: 1,
                client_max_frame: 64,
                total_size: 16,
                partial: Some(od_proto::pipe::PipePartial {
                    old_etag: 0x1234_5678,
                    x: 0,
                    y: 0,
                    w: 8,
                    h: 8,
                }),
            },
            &mut req,
        )
        .unwrap();
    let r = core.on_request(&req[..n]).unwrap();
    assert!(r.begin_frame_pending);
    pipe.handle_frame(r.response()).unwrap();
    let (_idx, n) = pipe.next_data_frame(&[0x55u8; 16], &mut req).unwrap();
    let r = core.on_request(&req[..n]).unwrap();
    if !r.response().is_empty() {
        pipe.handle_frame(r.response()).unwrap();
    }
    let n = pipe
        .encode_end(PipeRefreshMode::Partial, Some(0x9988_7766), &mut req)
        .unwrap();
    let r = core.on_request(&req[..n]).unwrap();
    assert!(r.refresh_pending);
    core.complete_refresh(true).unwrap();

    // 3) Direct partial start with the etag committed by Pipe MUST succeed.
    let mut partial_req = [0u8; 19];
    partial_req[0] = 0x00;
    partial_req[1] = wire::CMD_PARTIAL_WRITE_START as u8;
    partial_req[2] = 0; // uncompressed
    partial_req[3..7].copy_from_slice(&0x9988_7766u32.to_be_bytes());
    partial_req[7..11].copy_from_slice(&0xCAFE_BABEu32.to_be_bytes());
    partial_req[11..13].copy_from_slice(&0u16.to_be_bytes());
    partial_req[13..15].copy_from_slice(&0u16.to_be_bytes());
    partial_req[15..17].copy_from_slice(&8u16.to_be_bytes());
    partial_req[17..19].copy_from_slice(&8u16.to_be_bytes());
    let (r, _) = core.handle_direct_or_partial_start(&partial_req).unwrap();
    assert!(r.begin_frame_pending);
    core.abort();

    // 4) Invalid partial flags via begin_start_header MUST emit 3-byte scoped PartialNack.
    partial_req[2] = 0x80; // invalid flag bit
    let (r, _) = core.handle_direct_or_partial_start(&partial_req).unwrap();
    assert_eq!(r.response().len(), 3);
    assert_eq!(r.response()[0], wire::RESP_NACK as u8);
    assert_eq!(r.response()[1], wire::CMD_PARTIAL_WRITE_START as u8);
    assert_eq!(r.response()[2], wire::OD_ERR_PARTIAL_FLAGS as u8);
}

#[test]
fn drive_write_start_validates_rect_and_temp_range_and_echoes_live_temp() {
    use od_proto::config::encode_config;
    use od_proto::direct::{DirectTransfer, DriveStartConfig};
    use od_proto::generated::tlv_schema::DisplayConfig;
    use od_proto::pipe::PipeTransfer;

    let mut disp = DisplayConfig::zeroed();
    disp.set_pixel_width(800);
    disp.set_pixel_height(480);
    disp.set_color_scheme(wire::ColorScheme::Mono as u8);
    disp.set_partial_update_support(wire::PartialUpdateSupport::Supported as u8);

    let mut pkts = [0u8; 2048];
    let mut pos = 0usize;
    pkts[pos] = 0;
    pkts[pos + 1] = DisplayConfig::<()>::ID;
    pkts[pos + 2..pos + 2 + disp.as_bytes().len()].copy_from_slice(disp.as_bytes());
    pos += 2 + disp.as_bytes().len();
    for pkt in od_device::generated::drive_presets::EP426_800X480.packets {
        pkts[pos] = pkt.number;
        pkts[pos + 1] = pkt.id;
        pkts[pos + 2..pos + 4].copy_from_slice(&(pkt.body.len() as u16).to_le_bytes());
        pkts[pos + 4..pos + 4 + pkt.body.len()].copy_from_slice(pkt.body);
        if pkt.id == 0xAE && pkt.body[1] == 1 {
            let ext_start = pos + 4 + pkt.body.len() - 4;
            pkts[ext_start + wire::OD_DRIVE_MODE_EXT_OFF_FLAGS as usize] =
                (wire::OD_DRIVE_MODE_FLAG_AREA | wire::OD_DRIVE_MODE_FLAG_FAST) as u8;
        }
        if pkt.id == 0xAE && pkt.body[1] == 2 {
            pkts[pos + 4 + 18] = wire::DriveTempPolicy::Reject as u8;
        }
        pos += 4 + pkt.body.len();
    }
    let mut blob = [0u8; 2048];
    let len = encode_config(&pkts[..pos], &mut blob).unwrap();

    let mut core = DeviceCore::<96_000>::new(DisplayConfiguration {
        width: 800,
        height: 480,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: true,
    })
    .unwrap();
    core.set_temperature_c(22);

    let mut req = [0u8; 300];

    // Establish a known baseline ETag (0x1234_5678) before testing 0x0085 RECT (`OD-203` `R03`).
    {
        let mut init_tx = DirectTransfer::new();
        let init_cfg = DriveStartConfig {
            mode: 0,
            refresh: DirectRefreshMode::Full,
            flags: 0,
            reserved: 0,
            old_etag: None,
            rect: None,
            uncompressed_size: None,
        };
        let n = init_tx.start_drive(init_cfg, &[], &mut req).unwrap();
        let (r, _) = core
            .handle_drive_write_start(&req[..n], &blob[..len])
            .unwrap();
        assert!(r.begin_frame_pending);
        init_tx.handle_frame(r.response()).unwrap();
        let full_payload = vec![0x00u8; 48_000];
        for chunk in full_payload.chunks(240) {
            let dn = init_tx.encode_data(chunk, &mut req).unwrap();
            let dr = core.on_request(&req[..dn]).unwrap();
            init_tx.handle_frame(dr.response()).unwrap();
        }
        let en = init_tx
            .encode_end(DirectRefreshMode::Full, Some(0x1234_5678), &mut req)
            .unwrap();
        let er = core.on_request(&req[..en]).unwrap();
        assert!(er.refresh_pending);
        core.complete_refresh(true).unwrap();
    }

    // 1) Valid Direct rect on mode 1 with matching nonzero ETag succeeds and echoes live temp (22°C).
    let valid_rect = PartialRect {
        x: 8,
        y: 0,
        w: 80,
        h: 40,
    };
    let mut tx = DirectTransfer::new();
    let cfg = DriveStartConfig {
        mode: 1,
        refresh: DirectRefreshMode::Partial,
        flags: (wire::DRIVE_WRITE_FLAG_ETAG | wire::DRIVE_WRITE_FLAG_RECT) as u8,
        reserved: 0,
        old_etag: Some(0x1234_5678),
        rect: Some(valid_rect),
        uncompressed_size: None,
    };
    let n = tx.start_drive(cfg, &[], &mut req).unwrap();
    let (reply, _) = core
        .handle_drive_write_start(&req[..n], &blob[..len])
        .unwrap();
    assert!(
        reply.begin_frame_pending,
        "unexpected reply={:02x?}",
        reply.response()
    );
    assert_eq!(reply.partial_rect, Some(valid_rect));
    assert_eq!(
        reply.active_display.map(|d| (d.width, d.height)),
        Some((800, 480)),
        "active_display must retain full panel dimensions for Window mirror/Fill"
    );
    assert_eq!(reply.response()[4], 22u8);
    tx.handle_frame(reply.response()).unwrap();
    let payload = [0xAAu8; 800];
    for chunk in payload.chunks(240) {
        let frame_len = tx.encode_data(chunk, &mut req).unwrap();
        let r = core.on_request(&req[..frame_len]).unwrap();
        tx.handle_frame(r.response()).unwrap();
    }
    let end_len = tx
        .encode_end(DirectRefreshMode::Partial, Some(0x55AA_1234), &mut req)
        .unwrap();
    let r_end = core.on_request(&req[..end_len]).unwrap();
    assert!(r_end.refresh_pending);
    tx.handle_frame(r_end.response()).unwrap();
    let r_done = core.complete_refresh(true).unwrap();
    tx.handle_frame(r_done.response()).unwrap();

    // 2) OOB rect on mode 1 is rejected with OD_ERR_DRIVE_BAD_ARGS (`OD-203` `R09`, `G09`).
    let mut tx_bad = DirectTransfer::new();
    let mut bad_cfg = cfg;
    bad_cfg.old_etag = Some(0x55AA_1234);
    bad_cfg.rect = Some(PartialRect {
        x: 760,
        y: 0,
        w: 80,
        h: 40,
    });
    let n = tx_bad.start_drive(bad_cfg, &[], &mut req).unwrap();
    let (reply, _) = core
        .handle_drive_write_start(&req[..n], &blob[..len])
        .unwrap();
    assert!(!reply.begin_frame_pending);
    assert_eq!(reply.response(), &[0xFF, 0x85, 0x01, 0x01]);

    // 3) Out-of-range temperature (10°C < 15°C) on mode 2 with Reject policy returns OD_ERR_DRIVE_TEMP_RANGE.
    core.set_temperature_c(10);
    let mut tx_cold = PipeTransfer::new();
    let cold_cfg = DriveStartConfig {
        mode: 2,
        refresh: DirectRefreshMode::Full,
        flags: wire::DRIVE_WRITE_FLAG_PIPELINED as u8,
        reserved: 0,
        old_etag: None,
        rect: None,
        uncompressed_size: None,
    };
    let n = tx_cold
        .start_drive_pipelined(cold_cfg, 96_000, 244, &mut req)
        .unwrap();
    let (reply, _) = core
        .handle_drive_write_start(&req[..n], &blob[..len])
        .unwrap();
    assert!(!reply.begin_frame_pending);
    assert_eq!(reply.response()[0], wire::RESP_NACK as u8);
    assert_eq!(reply.response()[2], wire::OD_ERR_DRIVE_TEMP_RANGE as u8);

    // 4) FullFrameOnly mode (mode 0 with OD_DRIVE_MODE_FLAG_AREA but no Window escape).
    let mut ff_pkts = [0u8; 2048];
    let mut ff_pos = 0usize;
    ff_pkts[ff_pos] = 0;
    ff_pkts[ff_pos + 1] = DisplayConfig::<()>::ID;
    ff_pkts[ff_pos + 2..ff_pos + 2 + disp.as_bytes().len()].copy_from_slice(disp.as_bytes());
    ff_pos += 2 + disp.as_bytes().len();
    for pkt in od_device::generated::drive_presets::EP426_800X480.packets {
        ff_pkts[ff_pos] = pkt.number;
        ff_pkts[ff_pos + 1] = pkt.id;
        let extra_ext = if pkt.id == 0xAE && pkt.body[1] == 0 {
            8usize
        } else {
            0usize
        };
        let body_len = pkt.body.len() + extra_ext;
        ff_pkts[ff_pos + 2..ff_pos + 4].copy_from_slice(&(body_len as u16).to_le_bytes());
        ff_pkts[ff_pos + 4..ff_pos + 4 + pkt.body.len()].copy_from_slice(pkt.body);
        if extra_ext == 8 {
            let ext_start = ff_pos + 4 + pkt.body.len();
            ff_pkts[ext_start..ext_start + 8].fill(0);
            ff_pkts[ext_start] = wire::OD_DRIVE_MODE_EXT_VERSION as u8;
            ff_pkts[ext_start + wire::OD_DRIVE_MODE_EXT_OFF_FLAGS as usize] =
                wire::OD_DRIVE_MODE_FLAG_AREA as u8;
            ff_pkts[ext_start + wire::OD_DRIVE_MODE_EXT_OFF_ALIGN as usize] = 8;
        }
        ff_pos += 4 + body_len;
    }
    let mut ff_blob = [0u8; 2048];
    let ff_len = encode_config(&ff_pkts[..ff_pos], &mut ff_blob).unwrap();

    let sub_rect = PartialRect {
        x: 0,
        y: 0,
        w: 80,
        h: 40,
    };
    let full_rect = PartialRect {
        x: 0,
        y: 0,
        w: 800,
        h: 480,
    };
    // 4) Mode 0 lacks RECT support: sub-rect returns OD_ERR_DRIVE_UNSUPPORTED (`G10`),
    //    while full-frame diff rect is accepted over Direct with a matching nonzero ETag.
    {
        let flags = (wire::DRIVE_WRITE_FLAG_ETAG | wire::DRIVE_WRITE_FLAG_RECT) as u8;
        let sub_cfg = DriveStartConfig {
            mode: 0,
            refresh: DirectRefreshMode::Full,
            flags,
            reserved: 0,
            old_etag: Some(0x55AA_1234),
            rect: Some(sub_rect),
            uncompressed_size: None,
        };
        let mut tx = DirectTransfer::new();
        let n = tx.start_drive(sub_cfg, &[], &mut req).unwrap();
        let (reply, _) = core
            .handle_drive_write_start(&req[..n], &ff_blob[..ff_len])
            .unwrap();
        assert!(!reply.begin_frame_pending);
        assert_eq!(reply.response(), &[0xFF, 0x85, 0x05, 0x00]);

        let full_cfg = DriveStartConfig {
            rect: Some(full_rect),
            ..sub_cfg
        };
        let mut tx2 = DirectTransfer::new();
        let n = tx2.start_drive(full_cfg, &[], &mut req).unwrap();
        let (reply, _) = core
            .handle_drive_write_start(&req[..n], &ff_blob[..ff_len])
            .unwrap();
        assert!(reply.begin_frame_pending);
        assert_eq!(reply.response()[0], wire::RESP_ACK as u8);
        core.abort();
    }
}

#[test]
fn pipelined_drive_rect_receiver_rejects_absent_and_zero_etag_sync_and_async() {
    use core::future::Future;
    use core::pin::pin;
    use core::task::{Context, Poll, Waker};
    use od_proto::direct::DriveStartConfig;
    use od_proto::direct_receiver::NoInflater;
    use od_proto::pipe::PipeTransfer;
    use od_proto::pipe_receiver::{PipeReceiveEvent, PipeReceiver, PipeReceiverConfig};

    fn poll_ready<F: Future>(fut: F) -> F::Output {
        let mut fut = pin!(fut);
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(out) => out,
            Poll::Pending => panic!("unexpected Pending"),
        }
    }

    let mut req = [0u8; 64];
    let mut resp = [0u8; 64];
    // `RECT + PIPELINED` is forbidden (`OD-203` `R08`, `G11`): verify both PipeTransfer and PipeReceiver reject it.
    let bad_rect_pipe_cfg = DriveStartConfig {
        mode: 1,
        refresh: DirectRefreshMode::Partial,
        flags: (wire::DRIVE_WRITE_FLAG_PIPELINED
            | wire::DRIVE_WRITE_FLAG_ETAG
            | wire::DRIVE_WRITE_FLAG_RECT) as u8,
        reserved: 0,
        old_etag: Some(0x1111_2222),
        rect: Some(PartialRect {
            x: 0,
            y: 0,
            w: 8,
            h: 8,
        }),
        uncompressed_size: None,
    };
    let mut tx_bad = PipeTransfer::new();
    assert!(tx_bad
        .start_drive_pipelined(bad_rect_pipe_cfg, 8, 64, &mut req)
        .is_err());

    let rx_cfg = PipeReceiverConfig {
        panel_width: 8,
        panel_height: 8,
        expected_frame_bytes: 8,
        supports_compression: false,
        supports_partial: true,
        max_window: 8,
        max_ack_every: 1,
        max_frame: 64,
        supports_selective_repeat: true,
        is_1bpp: true,
        initial_etag: Some(0x1111_2222),
    };
    let mut rx_rect_pipe = PipeReceiver::new(rx_cfg).unwrap();
    let mut inf_rect_pipe = NoInflater;
    let rej_out = rx_rect_pipe
        .begin_drive_pipelined(bad_rect_pipe_cfg, 1, 8, 25, &mut inf_rect_pipe, &mut resp)
        .unwrap();
    assert_eq!(&resp[..rej_out.reply_len], &[0xFF, 0x85, 0x05, 0x01]);

    // Standard `0x0080` Pipe partial session rejects absent/zero ETag on `0x0082 END` in both sync & async.
    let end_absent = [0x00u8, wire::CMD_PIPE_WRITE_END as u8, 2];
    let end_zero = [0x00u8, wire::CMD_PIPE_WRITE_END as u8, 2, 0, 0, 0, 0];
    let partial_cfg = od_proto::pipe::PipeStartConfig {
        flags: wire::PIPE_FLAG_PARTIAL as u8,
        req_window: 8,
        req_ack_every: 1,
        client_max_frame: 64,
        total_size: 16,
        partial: Some(od_proto::pipe::PipePartial {
            old_etag: 0x1111_2222,
            x: 0,
            y: 0,
            w: 8,
            h: 8,
        }),
    };

    let mut reorder_buf = [0u8; 512];
    for bad_end in [&end_absent[..], &end_zero[..]] {
        let mut rx = PipeReceiver::new(rx_cfg).unwrap();
        let mut inf = NoInflater;
        let mut tx_local = PipeTransfer::new();
        let s_len = tx_local.start(partial_cfg, &mut req).unwrap();
        let mut sink = |_off: u32, _bytes: &[u8]| Ok::<(), ()>(());
        let o = rx
            .handle_frame(
                &req[..s_len],
                &mut inf,
                &mut reorder_buf,
                &mut resp,
                &mut sink,
            )
            .unwrap();
        tx_local.handle_frame(&resp[..o.reply_len]).unwrap();
        let (_idx, d_len) = tx_local.next_data_frame(&[0x55u8; 16], &mut req).unwrap();
        rx.handle_frame(
            &req[..d_len],
            &mut inf,
            &mut reorder_buf,
            &mut resp,
            &mut sink,
        )
        .unwrap();
        let end_out = rx
            .handle_frame(bad_end, &mut inf, &mut reorder_buf, &mut resp, &mut sink)
            .unwrap();
        assert!(!matches!(
            end_out.event,
            PipeReceiveEvent::RefreshRequested { .. }
        ));
        assert!(end_out.reply_len >= 2);
        assert_eq!(resp[0], wire::RESP_NACK as u8);
    }

    let mut chunk_buf = [0u8; 64];
    for bad_end in [&end_absent[..], &end_zero[..]] {
        let mut rx = PipeReceiver::new(rx_cfg).unwrap();
        let mut inf = NoInflater;
        let mut tx_local = PipeTransfer::new();
        let s_len = tx_local.start(partial_cfg, &mut req).unwrap();
        let o = poll_ready(rx.handle_frame_async(
            &req[..s_len],
            &mut inf,
            &mut reorder_buf,
            &mut resp,
            &mut chunk_buf,
            async |_off: u32, _bytes: &[u8]| Ok::<(), ()>(()),
        ))
        .unwrap();
        tx_local.handle_frame(&resp[..o.reply_len]).unwrap();
        let (_idx, d_len) = tx_local.next_data_frame(&[0x55u8; 16], &mut req).unwrap();
        poll_ready(rx.handle_frame_async(
            &req[..d_len],
            &mut inf,
            &mut reorder_buf,
            &mut resp,
            &mut chunk_buf,
            |_off: u32, _bytes: &[u8]| async { Ok::<(), ()>(()) },
        ))
        .unwrap();
        let end_out = poll_ready(rx.handle_frame_async(
            bad_end,
            &mut inf,
            &mut reorder_buf,
            &mut resp,
            &mut chunk_buf,
            |_off: u32, _bytes: &[u8]| async { Ok::<(), ()>(()) },
        ))
        .unwrap();
        assert!(!matches!(
            end_out.event,
            PipeReceiveEvent::RefreshRequested { .. }
        ));
        assert!(end_out.reply_len >= 2);
        assert_eq!(resp[0], wire::RESP_NACK as u8);
    }
}

#[test]
fn shared_inflater_is_unavailable_during_active_upload() {
    let cfg = DisplayConfiguration {
        width: 8,
        height: 8,
        color_scheme: 0,
        supports_partial: false,
    };
    let mut dev = SharedDevice::<16>::new(cfg).unwrap();
    let gen = dev.connect().unwrap();
    assert!(dev.inflater_mut().is_some());

    let start = [0x00, wire::CMD_DIRECT_WRITE_START as u8];
    let reply = dev.on_request(gen, &start).unwrap();
    assert!(reply.is_ack());
    assert!(dev.is_upload_active());
    assert!(dev.inflater_mut().is_none());

    assert!(dev.abort_upload(gen));
    assert!(!dev.is_upload_active());
    assert!(dev.inflater_mut().is_some());
}

#[cfg(feature = "bounded-inflate")]
#[test]
fn drive_write_start_for_compressed_mode_does_not_clobber_active_compressed_upload() {
    extern crate alloc;
    use alloc::vec::Vec;
    use od_proto::config::encode_config;
    use od_proto::direct::{DirectTransfer, DriveStartConfig};
    use od_proto::generated::tlv_schema::{DisplayConfig, DisplayMode};

    let mut disp = DisplayConfig::zeroed();
    disp.set_pixel_width(8);
    disp.set_pixel_height(8);
    disp.set_color_scheme(wire::ColorScheme::Mono as u8);

    let raw_seq = [
        1u8,
        0x24,
        0x00,
        wire::DriveSeqEscape::Image as u8,
        0x00,
        0x00,
    ];
    let mut comp_seq = Vec::new();
    comp_seq.push(0x01); // stored raw DEFLATE block
    let slen = raw_seq.len() as u16;
    comp_seq.extend_from_slice(&slen.to_le_bytes());
    comp_seq.extend_from_slice(&(!slen).to_le_bytes());
    comp_seq.extend_from_slice(&raw_seq);

    let mut mode_body = Vec::new();
    mode_body.push(0); // instance_number
    mode_body.push(0); // mode_index
    let mut name = [0u8; 12];
    name[..4].copy_from_slice(b"full");
    mode_body.extend_from_slice(&name);
    mode_body.push(wire::ColorScheme::Mono as u8);
    mode_body.push(1); // passes
    mode_body.extend_from_slice(&[0u8; 3]);
    mode_body.extend_from_slice(&[0xFF; 8]);
    mode_body.extend_from_slice(&[0u8; 8]);
    let wire_seq_len = (comp_seq.len() as u16) | 0x8000;
    mode_body.extend_from_slice(&wire_seq_len.to_le_bytes());
    mode_body.extend_from_slice(&comp_seq);

    let mut pkts = Vec::new();
    pkts.push(0);
    pkts.push(DisplayConfig::<()>::ID);
    pkts.extend_from_slice(disp.as_bytes());
    pkts.push(0);
    pkts.push(DisplayMode::ID);
    pkts.extend_from_slice(&(mode_body.len() as u16).to_le_bytes());
    pkts.extend_from_slice(&mode_body);
    let mut cfg_buf = [0u8; 256];
    let cfg_len = encode_config(&pkts, &mut cfg_buf).unwrap();

    let payload = [0xA5u8; 8];
    let mut zlib = Vec::new();
    zlib.extend_from_slice(&[0x18, 0x19]);
    zlib.push(0x01); // BFINAL=1, BTYPE=00
    let plen = payload.len() as u16;
    zlib.extend_from_slice(&plen.to_le_bytes());
    zlib.extend_from_slice(&(!plen).to_le_bytes());
    zlib.extend_from_slice(&payload);
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in &payload {
        s1 = (s1 + u32::from(b)) % 65521;
        s2 = (s2 + s1) % 65521;
    }
    zlib.extend_from_slice(&((s2 << 16) | s1).to_be_bytes());

    let dcfg = DisplayConfiguration {
        width: 8,
        height: 8,
        color_scheme: 0,
        supports_partial: false,
    };
    let mut dev = SharedDevice::<64>::new(dcfg).unwrap();
    let conn_a = dev.connect().unwrap();
    let conn_b = dev.connect().unwrap();
    let mut out = [0u8; 8];
    let mut written = 0usize;
    let mut start = Vec::new();
    start.extend_from_slice(&[0x00, wire::CMD_DIRECT_WRITE_START as u8]);
    start.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    start.extend_from_slice(&zlib[..6]);
    let r0 = dev
        .on_request_with_sink(conn_a, &start, |off, chunk| {
            out[off as usize..off as usize + chunk.len()].copy_from_slice(chunk);
            written += chunk.len();
        })
        .unwrap();
    assert!(r0.is_ack());

    let mut tx = DirectTransfer::new();
    let mut drive_req = [0u8; 32];
    let drive_len = tx
        .start_drive(
            DriveStartConfig {
                mode: 0,
                refresh: DirectRefreshMode::Full,
                flags: 0,
                reserved: 0,
                old_etag: None,
                rect: None,
                uncompressed_size: None,
            },
            &[],
            &mut drive_req,
        )
        .unwrap();
    let mut scratch = [0u8; 256];
    let (drive_reply, _) = dev
        .handle_drive_write_start_with_scratch(
            conn_b,
            &drive_req[..drive_len],
            &cfg_buf[..cfg_len],
            Some(&mut scratch),
        )
        .unwrap();
    assert!(!drive_reply.is_ack());
    assert_eq!(
        drive_reply.response()[2],
        wire::OD_ERR_DRIVE_PANEL_BUSY as u8
    );

    let mut data_pkt = Vec::new();
    data_pkt.extend_from_slice(&[0x00, wire::CMD_DIRECT_WRITE_DATA as u8]);
    data_pkt.extend_from_slice(&zlib[6..]);
    let r1 = dev
        .on_request_with_sink(conn_a, &data_pkt, |off, chunk| {
            out[off as usize..off as usize + chunk.len()].copy_from_slice(chunk);
            written += chunk.len();
        })
        .unwrap();
    assert!(r1.is_ack());
    let r2 = dev
        .on_request_with_sink(
            conn_a,
            &[0x00, wire::CMD_DIRECT_WRITE_END as u8],
            |off, chunk| {
                out[off as usize..off as usize + chunk.len()].copy_from_slice(chunk);
                written += chunk.len();
            },
        )
        .unwrap();
    assert!(r2.is_ack());
    assert_eq!(written, payload.len());
    assert_eq!(out, payload);
}

#[cfg(any(feature = "bounded-inflate", feature = "zlib-rs"))]
#[test]
fn compressed_ota_crossing_4k_stage_interrupted_then_display_upload_then_fresh_ota() {
    use core::future::Future;
    use core::pin::pin;
    use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
    use od_crypto_rust::sha256::Sha256;
    use od_device::ota::{OtaAction, OtaReceiver, OtaSink};
    use od_ota::sha256::OtaHasher;
    use od_ota::wire::{
        decode_reply, encode_abort, encode_data, encode_finish, encode_start, OtaErrorCode,
        OtaReply, OtaStartRequest, OtaTarget, OTA_FLAG_ZLIB,
    };

    fn block_on<F: Future>(fut: F) -> F::Output {
        const VTABLE: RawWakerVTable =
            RawWakerVTable::new(|d| RawWaker::new(d, &VTABLE), |_| {}, |_| {}, |_| {});
        let waker = unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) };
        let mut cx = Context::from_waker(&waker);
        let mut fut = pin!(fut);
        loop {
            if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
                return v;
            }
        }
    }

    fn zlib_compress_stored(input: &[u8], out: &mut [u8]) -> usize {
        let mut pos = 0usize;
        out[pos] = 0x18;
        out[pos + 1] = 0x19;
        pos += 2;
        let mut s1: u32 = 1;
        let mut s2: u32 = 0;
        for &b in input {
            s1 = (s1 + u32::from(b)) % 65521;
            s2 = (s2 + s1) % 65521;
        }
        let total_chunks = if input.is_empty() {
            1
        } else {
            input.len().div_ceil(1024)
        };
        for idx in 0..total_chunks {
            let start = idx * 1024;
            let end = (start + 1024).min(input.len());
            let chunk = &input[start..end];
            out[pos] = u8::from(idx + 1 == total_chunks);
            pos += 1;
            let len = chunk.len() as u16;
            out[pos..pos + 2].copy_from_slice(&len.to_le_bytes());
            out[pos + 2..pos + 4].copy_from_slice(&(!len).to_le_bytes());
            pos += 4;
            out[pos..pos + chunk.len()].copy_from_slice(chunk);
            pos += chunk.len();
        }
        let adler = (s2 << 16) | s1;
        out[pos..pos + 4].copy_from_slice(&adler.to_be_bytes());
        pos + 4
    }

    const PAGE_LEN: usize = 4096;
    struct PagedMemOtaSink {
        flash: [u8; 8192],
        stage_len: usize,
        stage_base: usize,
        total_len: usize,
        flushes: usize,
        finished: bool,
        aborted: bool,
        hasher: Sha256,
    }
    impl PagedMemOtaSink {
        fn new() -> Self {
            Self {
                flash: [0xFF; 8192],
                stage_len: 0,
                stage_base: 0,
                total_len: 0,
                flushes: 0,
                finished: false,
                aborted: false,
                hasher: Sha256::new(),
            }
        }
        fn flush_page(&mut self, stage: &mut [u8]) -> Result<(), OtaErrorCode> {
            if self.stage_len == 0 {
                return Ok(());
            }
            if stage.len() < PAGE_LEN || self.stage_len > PAGE_LEN {
                return Err(OtaErrorCode::BadState);
            }
            let end = self.stage_base + self.stage_len;
            self.flash[self.stage_base..end].copy_from_slice(&stage[..self.stage_len]);
            self.stage_base = end;
            self.stage_len = 0;
            self.flushes += 1;
            Ok(())
        }
    }
    impl OtaSink for PagedMemOtaSink {
        fn target(&self) -> Option<OtaTarget> {
            Some(OtaTarget::Nrf52840)
        }
        fn slot_size(&self) -> u32 {
            self.flash.len() as u32
        }
        fn ota_hasher(&mut self) -> &mut dyn OtaHasher {
            &mut self.hasher
        }
        async fn begin(&mut self, total_len: u32) -> Result<(), OtaErrorCode> {
            self.total_len = total_len as usize;
            self.flash[..self.total_len].fill(0xFF);
            self.stage_len = 0;
            self.stage_base = 0;
            self.flushes = 0;
            self.finished = false;
            self.aborted = false;
            Ok(())
        }
        async fn write_chunk(
            &mut self,
            offset: u32,
            mut data: &[u8],
            stage: &mut [u8],
        ) -> Result<(), OtaErrorCode> {
            if stage.len() < PAGE_LEN || offset as usize != self.stage_base + self.stage_len {
                return Err(OtaErrorCode::BadState);
            }
            while !data.is_empty() {
                let take = (PAGE_LEN - self.stage_len).min(data.len());
                stage[self.stage_len..self.stage_len + take].copy_from_slice(&data[..take]);
                self.stage_len += take;
                data = &data[take..];
                if self.stage_len == PAGE_LEN {
                    self.flush_page(stage)?;
                }
            }
            Ok(())
        }
        async fn finish(&mut self, stage: &mut [u8]) -> Result<(), OtaErrorCode> {
            self.flush_page(stage)?;
            self.finished = true;
            Ok(())
        }
        async fn abort(&mut self) {
            self.stage_len = 0;
            self.stage_base = 0;
            self.aborted = true;
        }
    }

    let display_cfg = DisplayConfiguration {
        width: 32,
        height: 16,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: false,
    };
    let mut dev = SharedDevice::<128>::new(display_cfg).unwrap();
    let gen = dev.connect().unwrap();
    let mut ota_rx = OtaReceiver::default();
    let mut ota_sink = PagedMemOtaSink::new();
    let mut session_scratch = [0u8; PAGE_LEN];
    let mut cmd = [0u8; 256];
    let mut reply = [0u8; 64];

    // 1. Start compressed OTA #1 (5,100 B > 4 KiB stage), cross the 4 KiB page boundary, then abort.
    let mut image1 = [0u8; 5100];
    for (i, b) in image1.iter_mut().enumerate() {
        *b = ((i * 37) ^ 0xA5) as u8;
    }
    let mut z1_buf = [0u8; 5400];
    let z1_len = zlib_compress_stored(&image1, &mut z1_buf);
    let z1 = &z1_buf[..z1_len];
    let mut h1 = Sha256::new();
    h1.update(&image1);
    let req1 = OtaStartRequest {
        total_len: image1.len() as u32,
        sha256: h1.finalize(),
        flags: OTA_FLAG_ZLIB,
        target: OtaTarget::Nrf52840,
    };
    let n = encode_start(&req1, &mut cmd).unwrap();
    let act = block_on(ota_rx.handle_frame(
        &cmd[..n],
        &mut ota_sink,
        dev.inflater_mut().unwrap(),
        &mut session_scratch,
        true,
        &mut reply,
    ));
    assert!(matches!(act, OtaAction::Reply(_)));

    let total_chunks1 = z1.len().div_ceil(200);
    for (seq, chunk) in z1.chunks(200).take(total_chunks1 - 2).enumerate() {
        let n = encode_data(seq as u8, chunk, &mut cmd).unwrap();
        let _ = block_on(ota_rx.handle_frame(
            &cmd[..n],
            &mut ota_sink,
            dev.inflater_mut().unwrap(),
            &mut session_scratch,
            true,
            &mut reply,
        ));
    }
    assert!(
        ota_sink.flushes >= 1,
        "OTA #1 must cross 4 KiB page boundary"
    );
    assert!(
        ota_sink.stage_len > 0,
        "OTA #1 must have partial tail staged"
    );
    assert_eq!(&ota_sink.flash[..PAGE_LEN], &image1[..PAGE_LEN]);

    let n = encode_abort(&mut cmd).unwrap();
    let OtaAction::Reply(rlen) = block_on(ota_rx.handle_frame(
        &cmd[..n],
        &mut ota_sink,
        dev.inflater_mut().unwrap(),
        &mut session_scratch,
        true,
        &mut reply,
    )) else {
        panic!("expected abort reply");
    };
    assert_eq!(decode_reply(&reply[..rlen]).unwrap(), OtaReply::AbortOk);
    assert!(ota_sink.aborted);

    // 2. Run a compressed display upload on the SAME SharedDevice + session_scratch.
    let mut frame_bytes = [0u8; 64];
    for (i, b) in frame_bytes.iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(13);
    }
    let mut z_frame_buf = [0u8; 128];
    let z_frame_len = zlib_compress_stored(&frame_bytes, &mut z_frame_buf);
    let z_frame = &z_frame_buf[..z_frame_len];
    let mut display_out = [0u8; 64];
    let mut start_pkt = [0u8; 6];
    start_pkt[0] = 0x00;
    start_pkt[1] = wire::CMD_DIRECT_WRITE_START as u8;
    start_pkt[2..6].copy_from_slice(&(frame_bytes.len() as u32).to_le_bytes());
    let r_start = block_on(dev.on_request_with_async_sink(
        gen,
        &start_pkt,
        &mut session_scratch,
        async |_, _| Ok::<(), ()>(()),
    ))
    .unwrap();
    assert!(r_start.is_ack());
    assert!(
        dev.inflater_mut().is_none(),
        "inflater must be unavailable while display upload owns it"
    );
    for chunk in z_frame.chunks(32) {
        let mut data_pkt = [0u8; 34];
        data_pkt[0] = 0x00;
        data_pkt[1] = wire::CMD_DIRECT_WRITE_DATA as u8;
        data_pkt[2..2 + chunk.len()].copy_from_slice(chunk);
        let r_data = block_on(dev.on_request_with_async_sink(
            gen,
            &data_pkt[..2 + chunk.len()],
            &mut session_scratch,
            async |offset, bytes| {
                let start = offset as usize;
                display_out[start..start + bytes.len()].copy_from_slice(bytes);
                Ok::<(), ()>(())
            },
        ))
        .unwrap();
        assert!(r_data.is_ack());
    }
    let end_pkt = [0x00, wire::CMD_DIRECT_WRITE_END as u8];
    let r_end = block_on(dev.on_request_with_async_sink(
        gen,
        &end_pkt,
        &mut session_scratch,
        async |offset, bytes| {
            let start = offset as usize;
            display_out[start..start + bytes.len()].copy_from_slice(bytes);
            Ok::<(), ()>(())
        },
    ))
    .unwrap();
    assert!(r_end.refresh_pending);
    dev.complete_refresh(gen, true).unwrap();
    assert_eq!(display_out, frame_bytes);
    assert!(dev.inflater_mut().is_some());

    // 3. Run a fresh compressed OTA #2 (5,300 B > 4 KiB) on the SAME device, receiver, and scratch.
    let mut image2 = [0u8; 5300];
    for (i, b) in image2.iter_mut().enumerate() {
        *b = ((i * 53) ^ 0x5A) as u8;
    }
    let mut z2_buf = [0u8; 5600];
    let z2_len = zlib_compress_stored(&image2, &mut z2_buf);
    let z2 = &z2_buf[..z2_len];
    let mut h2 = Sha256::new();
    h2.update(&image2);
    let req2 = OtaStartRequest {
        total_len: image2.len() as u32,
        sha256: h2.finalize(),
        flags: OTA_FLAG_ZLIB,
        target: OtaTarget::Nrf52840,
    };
    let n = encode_start(&req2, &mut cmd).unwrap();
    let OtaAction::Reply(rlen) = block_on(ota_rx.handle_frame(
        &cmd[..n],
        &mut ota_sink,
        dev.inflater_mut().unwrap(),
        &mut session_scratch,
        true,
        &mut reply,
    )) else {
        panic!("expected Ready reply for OTA #2");
    };
    assert!(matches!(
        decode_reply(&reply[..rlen]).unwrap(),
        OtaReply::Ready(_)
    ));
    for (seq, chunk) in z2.chunks(200).enumerate() {
        let n = encode_data(seq as u8, chunk, &mut cmd).unwrap();
        let _ = block_on(ota_rx.handle_frame(
            &cmd[..n],
            &mut ota_sink,
            dev.inflater_mut().unwrap(),
            &mut session_scratch,
            true,
            &mut reply,
        ));
    }
    let n = encode_finish(&mut cmd).unwrap();
    let OtaAction::RebootAfterReply(rlen) = block_on(ota_rx.handle_frame(
        &cmd[..n],
        &mut ota_sink,
        dev.inflater_mut().unwrap(),
        &mut session_scratch,
        true,
        &mut reply,
    )) else {
        panic!("expected RebootAfterReply for OTA #2");
    };
    assert_eq!(decode_reply(&reply[..rlen]).unwrap(), OtaReply::FinishOk);
    assert!(ota_sink.finished);
    assert!(ota_sink.flushes >= 2);
    assert_eq!(&ota_sink.flash[..image2.len()], &image2[..]);
}
