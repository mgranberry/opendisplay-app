//! Integration tests for `CMD_DRIVE_WRITE_START` (`0x0085`) temperature policy
//! (`Advisory`, `Substitute`, `Reject`) and `DRIVE_WRITE_FLAG_INLINE_LUT` (`0x04`)
//! fail-closed admission through `DeviceCore::handle_drive_write_start`.

use od_device::{
    is_drive_temp_rejected, temp_c_from_half_c, DeviceCore, DisplayConfiguration,
    UNKNOWN_TEMPERATURE_C,
};
use od_proto::config::encode_config;
use od_proto::direct::{DirectRefreshMode, DirectTransfer, DriveStartConfig};
use od_proto::drive_modes::PartialRect;
use od_proto::generated::tlv_schema::DisplayConfig;
use od_proto::generated::wire_constants as wire;
use od_proto::pipe::PipeTransfer;

/// Wire flag bit 2 (`DRIVE_WRITE_FLAG_INLINE_LUT`, not supported by Rodie).
const FLAG_INLINE_LUT: u8 = 0x04;

/// 16x16 Mono panel: 32 bytes per 1-pass frame so full uploads are fast & exact.
const TEST_W: u16 = 16;
const TEST_H: u16 = 16;
const FRAME_BYTES: usize = 32;

struct ModeSpec {
    mode_index: u8,
    color_scheme: u8,
    passes: u8,
    temp_min_c: i8,
    temp_max_c: i8,
    temp_policy: u8,
    supports_rect: bool,
}

fn build_flex_config(modes: &[ModeSpec]) -> ([u8; 1024], usize) {
    let mut disp = DisplayConfig::zeroed();
    disp.set_pixel_width(TEST_W);
    disp.set_pixel_height(TEST_H);
    disp.set_color_scheme(wire::ColorScheme::Mono as u8);
    disp.set_partial_update_support(wire::PartialUpdateSupport::Supported as u8);

    let mut pkts = [0u8; 1024];
    let mut pos = 0usize;

    // 0x20 DisplayConfig
    pkts[pos] = 0;
    pkts[pos + 1] = DisplayConfig::<()>::ID;
    pkts[pos + 2..pos + 2 + disp.as_bytes().len()].copy_from_slice(disp.as_bytes());
    pos += 2 + disp.as_bytes().len();

    // 0xAE DisplayMode packets
    for (idx, m) in modes.iter().enumerate() {
        // Minimal 1-byte sequence: OD_SEQ_ESC_IMAGE (0xFF, 0x04) or window+image.
        // For rectangle modes, include OD_SEQ_ESC_WINDOW (0xFF, 0x07) + OD_SEQ_ESC_IMAGE (0xFF, 0x04).
        let seq: &[u8] = if m.supports_rect {
            &[0xFF, 0x07, 0xFF, 0x04]
        } else {
            &[0xFF, 0x04]
        };
        let ext_len = if m.supports_rect { 8usize } else { 0usize };
        let body_len = 37 + seq.len() + ext_len;

        pkts[pos] = idx as u8;
        pkts[pos + 1] = 0xAE;
        pkts[pos + 2..pos + 4].copy_from_slice(&(body_len as u16).to_le_bytes());

        let body_start = pos + 4;
        let body = &mut pkts[body_start..body_start + body_len];
        body.fill(0);
        body[0] = 0; // instance_number
        body[1] = m.mode_index;
        body[14] = m.color_scheme;
        body[15] = m.passes;
        body[16] = m.temp_min_c as u8;
        body[17] = m.temp_max_c as u8;
        body[18] = m.temp_policy;
        body[19..27].fill(0xFF); // lut_slot[8] = none
        body[35..37].copy_from_slice(&(seq.len() as u16).to_le_bytes());
        body[37..37 + seq.len()].copy_from_slice(seq);

        if m.supports_rect {
            let ext = &mut body[37 + seq.len()..];
            ext[0] = wire::OD_DRIVE_MODE_EXT_VERSION as u8;
            ext[wire::OD_DRIVE_MODE_EXT_OFF_FLAGS as usize] = wire::OD_DRIVE_MODE_FLAG_AREA as u8;
            ext[wire::OD_DRIVE_MODE_EXT_OFF_ALIGN as usize] = 8;
        }

        pos += 4 + body_len;
    }

    let mut blob = [0u8; 1024];
    let len = encode_config(&pkts[..pos], &mut blob).unwrap();
    (blob, len)
}

fn new_core() -> DeviceCore<256> {
    DeviceCore::<256>::new(DisplayConfiguration {
        width: TEST_W,
        height: TEST_H,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: true,
    })
    .unwrap()
}

fn encode_direct_start(cfg: DriveStartConfig, initial_data: &[u8]) -> ([u8; 128], usize) {
    let mut req = [0u8; 128];
    let mut tx = DirectTransfer::new();
    let n = tx.start_drive(cfg, initial_data, &mut req).unwrap();
    (req, n)
}

fn encode_pipelined_start(cfg: DriveStartConfig, total_bytes: u32) -> ([u8; 128], usize) {
    let mut req = [0u8; 128];
    let mut tx = PipeTransfer::new();
    let n = tx
        .start_drive_pipelined(cfg, total_bytes, 120, &mut req)
        .unwrap();
    (req, n)
}

#[test]
fn temp_policy_advisory_allows_in_and_out_of_window() {
    let (blob, len) = build_flex_config(&[
        ModeSpec {
            mode_index: 0,
            color_scheme: 0xFF,
            passes: 1,
            temp_min_c: 0,
            temp_max_c: 0,
            temp_policy: wire::DriveTempPolicy::Advisory as u8,
            supports_rect: false,
        },
        ModeSpec {
            mode_index: 1,
            color_scheme: 0xFF,
            passes: 2,
            temp_min_c: 15,
            temp_max_c: 30,
            temp_policy: wire::DriveTempPolicy::Advisory as u8,
            supports_rect: false,
        },
    ]);

    for temp_c in [-10, 14, 15, 22, 30, 31, 50, UNKNOWN_TEMPERATURE_C] {
        let mut core = new_core();
        core.set_temperature_c(temp_c);

        let cfg = DriveStartConfig {
            mode: 1,
            refresh: DirectRefreshMode::Full,
            flags: 0,
            reserved: 0,
            old_etag: None,
            rect: None,
            uncompressed_size: None,
        };
        let (req, n) = encode_direct_start(cfg, &[]);
        let (reply, _) = core
            .handle_drive_write_start(&req[..n], &blob[..len])
            .unwrap();
        assert!(
            reply.begin_frame_pending,
            "Advisory must accept at {temp_c}C"
        );
        assert_eq!(reply.drive_mode, Some(1));
        assert_eq!(
            reply.response(),
            &[
                wire::RESP_ACK as u8,
                wire::CMD_DRIVE_WRITE_START as u8,
                1,
                2,
                temp_c as u8,
            ]
        );
    }
}

#[test]
fn temp_policy_reject_enforces_exact_boundaries_and_negative_temps() {
    let (blob, len) = build_flex_config(&[
        ModeSpec {
            mode_index: 0,
            color_scheme: 0xFF,
            passes: 1,
            temp_min_c: 0,
            temp_max_c: 0,
            temp_policy: wire::DriveTempPolicy::Reject as u8,
            supports_rect: false,
        },
        ModeSpec {
            mode_index: 1,
            color_scheme: 0xFF,
            passes: 1,
            temp_min_c: -5,
            temp_max_c: 10,
            temp_policy: wire::DriveTempPolicy::Reject as u8,
            supports_rect: false,
        },
    ]);

    // Undeclared window (0, 0) on mode 0 accepts extreme temperatures.
    for temp_c in [-20, 0, 60, UNKNOWN_TEMPERATURE_C] {
        let mut core = new_core();
        core.set_temperature_c(temp_c);
        let cfg = DriveStartConfig {
            mode: 0,
            refresh: DirectRefreshMode::Full,
            flags: 0,
            reserved: 0,
            old_etag: None,
            rect: None,
            uncompressed_size: None,
        };
        let (req, n) = encode_direct_start(cfg, &[]);
        let (reply, _) = core
            .handle_drive_write_start(&req[..n], &blob[..len])
            .unwrap();
        assert!(reply.begin_frame_pending);
        assert_eq!(reply.response()[0], wire::RESP_ACK as u8);
    }

    // Mode 1 window [-5, 10]: boundaries inclusive, -6 and +11 rejected, 0x7f allowed.
    for (temp_c, expect_ok) in [
        (-6, false),
        (-5, true),
        (0, true),
        (10, true),
        (11, false),
        (UNKNOWN_TEMPERATURE_C, true),
    ] {
        assert_eq!(
            is_drive_temp_rejected(temp_c, wire::DriveTempPolicy::Reject as u8, -5, 10),
            !expect_ok
        );
        let mut core = new_core();
        core.set_temperature_c(temp_c);
        let cfg = DriveStartConfig {
            mode: 1,
            refresh: DirectRefreshMode::Full,
            flags: 0,
            reserved: 0,
            old_etag: None,
            rect: None,
            uncompressed_size: None,
        };
        let (req, n) = encode_direct_start(cfg, &[]);
        let (reply, _) = core
            .handle_drive_write_start(&req[..n], &blob[..len])
            .unwrap();
        if expect_ok {
            assert!(reply.begin_frame_pending);
            assert_eq!(reply.drive_mode, Some(1));
            assert_eq!(
                reply.response(),
                &[
                    wire::RESP_ACK as u8,
                    wire::CMD_DRIVE_WRITE_START as u8,
                    1,
                    1,
                    temp_c as u8,
                ]
            );
        } else {
            assert!(!reply.begin_frame_pending);
            assert_eq!(reply.drive_mode, None);
            assert_eq!(
                reply.response(),
                &[
                    wire::RESP_NACK as u8,
                    wire::CMD_DRIVE_WRITE_START as u8,
                    wire::OD_ERR_DRIVE_TEMP_RANGE as u8,
                    1,
                ]
            );
        }
    }
}

#[test]
fn temp_policy_substitute_falls_back_to_mode_0_and_completes_mode_0_upload() {
    let (blob, len) = build_flex_config(&[
        ModeSpec {
            mode_index: 0,
            color_scheme: wire::ColorScheme::Mono as u8,
            passes: 1,
            temp_min_c: 0,
            temp_max_c: 40,
            temp_policy: wire::DriveTempPolicy::Advisory as u8,
            supports_rect: false,
        },
        ModeSpec {
            mode_index: 2,
            color_scheme: wire::ColorScheme::Bwr as u8,
            passes: 2,
            temp_min_c: 15,
            temp_max_c: 30,
            temp_policy: wire::DriveTempPolicy::Substitute as u8,
            supports_rect: false,
        },
    ]);

    // 1) In-window boundaries (15C, 30C) and unknown temp (0x7f) keep requested mode 2.
    for temp_c in [15, 22, 30, UNKNOWN_TEMPERATURE_C] {
        let mut core = new_core();
        core.set_temperature_c(temp_c);
        let cfg = DriveStartConfig {
            mode: 2,
            refresh: DirectRefreshMode::Full,
            flags: 0,
            reserved: 0,
            old_etag: None,
            rect: None,
            uncompressed_size: None,
        };
        let (req, n) = encode_direct_start(cfg, &[]);
        let (reply, _) = core
            .handle_drive_write_start(&req[..n], &blob[..len])
            .unwrap();
        assert!(reply.begin_frame_pending);
        assert_eq!(reply.drive_mode, Some(2));
        assert_eq!(
            reply.active_display.unwrap().color_scheme,
            wire::ColorScheme::Bwr as u8
        );
        assert_eq!(
            reply.response(),
            &[
                wire::RESP_ACK as u8,
                wire::CMD_DRIVE_WRITE_START as u8,
                2,
                2,
                temp_c as u8,
            ]
        );
    }

    // 2) Out of mode 2's [15, 30] but inside mode 0's [0, 40] -> substitutes mode 0!
    for temp_c in [0, 14, 31, 40] {
        // Direct uncompressed upload: ACK reports mode=0, passes=1, Mono display, and completes with 32 bytes.
        let mut core = new_core();
        core.set_temperature_c(temp_c);
        let cfg = DriveStartConfig {
            mode: 2,
            refresh: DirectRefreshMode::Full,
            flags: 0,
            reserved: 0,
            old_etag: None,
            rect: None,
            uncompressed_size: None,
        };
        let (req, n) = encode_direct_start(cfg, &[]);
        let (reply, _) = core
            .handle_drive_write_start(&req[..n], &blob[..len])
            .unwrap();
        assert!(reply.begin_frame_pending);
        assert_eq!(reply.drive_mode, Some(0));
        assert_eq!(
            reply.active_display.unwrap().color_scheme,
            wire::ColorScheme::Mono as u8
        );
        assert_eq!(
            reply.response(),
            &[
                wire::RESP_ACK as u8,
                wire::CMD_DRIVE_WRITE_START as u8,
                0,
                1,
                temp_c as u8,
            ]
        );

        // Stream mode 0's 32-byte frame + END to verify receiver expected_bytes matches mode 0.
        let mut tx = DirectTransfer::new();
        let mut req_dummy = [0u8; 64];
        let _ = tx.start_drive(cfg, &[], &mut req_dummy).unwrap();
        tx.handle_frame(reply.response()).unwrap();

        let mut data_frame = [0u8; 64];
        let payload = [0xAAu8; FRAME_BYTES];
        let data_len = tx.encode_data(&payload, &mut data_frame).unwrap();
        let data_reply = core.on_request(&data_frame[..data_len]).unwrap();
        assert_eq!(
            data_reply.response(),
            &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_DATA as u8]
        );
        tx.handle_frame(data_reply.response()).unwrap();
        let mut end_frame = [0u8; 16];
        let end_len = tx
            .encode_end(DirectRefreshMode::Full, None, &mut end_frame)
            .unwrap();
        let end_reply = core.on_request(&end_frame[..end_len]).unwrap();
        assert!(end_reply.refresh_pending);
        tx.handle_frame(end_reply.response()).unwrap();
        let done = core.complete_refresh(true).unwrap();
        assert_eq!(
            done.response(),
            &[
                wire::RESP_ACK as u8,
                wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8
            ]
        );

        // Pipelined uncompressed upload also substitutes mode 0 cleanly.
        let mut core_pipe = new_core();
        core_pipe.set_temperature_c(temp_c);
        let pipe_cfg = DriveStartConfig {
            mode: 2,
            refresh: DirectRefreshMode::Full,
            flags: wire::DRIVE_WRITE_FLAG_PIPELINED as u8,
            reserved: 0,
            old_etag: None,
            rect: None,
            uncompressed_size: None,
        };
        let (preq, pn) = encode_pipelined_start(pipe_cfg, FRAME_BYTES as u32);
        let (preply, _) = core_pipe
            .handle_drive_write_start(&preq[..pn], &blob[..len])
            .unwrap();
        assert!(preply.begin_frame_pending);
        assert_eq!(preply.drive_mode, Some(0));
        assert_eq!(
            preply.response(),
            &[
                wire::RESP_ACK as u8,
                wire::CMD_DRIVE_WRITE_START as u8,
                0,
                1,
                temp_c as u8,
            ]
        );
    }

    // 3) Outside mode 0's [0, 40] window (-1C and 41C) -> NACK TEMP_RANGE naming requested mode 2.
    for temp_c in [-1, 41] {
        let mut core = new_core();
        core.set_temperature_c(temp_c);
        let cfg = DriveStartConfig {
            mode: 2,
            refresh: DirectRefreshMode::Full,
            flags: 0,
            reserved: 0,
            old_etag: None,
            rect: None,
            uncompressed_size: None,
        };
        let (req, n) = encode_direct_start(cfg, &[]);
        let (reply, _) = core
            .handle_drive_write_start(&req[..n], &blob[..len])
            .unwrap();
        assert!(!reply.begin_frame_pending);
        assert_eq!(reply.drive_mode, None);
        assert_eq!(
            reply.response(),
            &[
                wire::RESP_NACK as u8,
                wire::CMD_DRIVE_WRITE_START as u8,
                wire::OD_ERR_DRIVE_TEMP_RANGE as u8,
                2,
            ]
        );
    }
}

#[test]
fn temp_policy_substitute_refuses_when_rect_or_mode0_missing_or_mode0_requested() {
    // Case A: Rectangle update under Substitute is NEVER substituted (refused naming requested mode 1).
    let (blob, len) = build_flex_config(&[
        ModeSpec {
            mode_index: 0,
            color_scheme: 0xFF,
            passes: 1,
            temp_min_c: 0,
            temp_max_c: 0,
            temp_policy: wire::DriveTempPolicy::Substitute as u8,
            supports_rect: false,
        },
        ModeSpec {
            mode_index: 1,
            color_scheme: 0xFF,
            passes: 1,
            temp_min_c: 15,
            temp_max_c: 30,
            temp_policy: wire::DriveTempPolicy::Substitute as u8,
            supports_rect: true,
        },
    ]);

    let mut core = new_core();
    core.set_temperature_c(10);
    let rect_cfg = DriveStartConfig {
        mode: 1,
        refresh: DirectRefreshMode::Partial,
        flags: (wire::DRIVE_WRITE_FLAG_ETAG | wire::DRIVE_WRITE_FLAG_RECT) as u8,
        reserved: 0,
        old_etag: Some(0x1122_3344),
        rect: Some(PartialRect {
            x: 0,
            y: 0,
            w: 8,
            h: 8,
        }),
        uncompressed_size: None,
    };
    let (req, n) = encode_direct_start(rect_cfg, &[]);
    let (reply, _) = core
        .handle_drive_write_start(&req[..n], &blob[..len])
        .unwrap();
    assert!(!reply.begin_frame_pending);
    assert_eq!(
        reply.response(),
        &[
            wire::RESP_NACK as u8,
            wire::CMD_DRIVE_WRITE_START as u8,
            wire::OD_ERR_DRIVE_TEMP_RANGE as u8,
            1,
        ]
    );

    // Case B: Mode 0 itself has Substitute policy and is out of window -> refuses TEMP_RANGE naming mode 0.
    let (blob_m0, len_m0) = build_flex_config(&[ModeSpec {
        mode_index: 0,
        color_scheme: 0xFF,
        passes: 1,
        temp_min_c: 15,
        temp_max_c: 30,
        temp_policy: wire::DriveTempPolicy::Substitute as u8,
        supports_rect: false,
    }]);
    let mut core_m0 = new_core();
    core_m0.set_temperature_c(10);
    let m0_cfg = DriveStartConfig {
        mode: 0,
        refresh: DirectRefreshMode::Full,
        flags: 0,
        reserved: 0,
        old_etag: None,
        rect: None,
        uncompressed_size: None,
    };
    let (req, n) = encode_direct_start(m0_cfg, &[]);
    let (reply, _) = core_m0
        .handle_drive_write_start(&req[..n], &blob_m0[..len_m0])
        .unwrap();
    assert!(!reply.begin_frame_pending);
    assert_eq!(
        reply.response(),
        &[
            wire::RESP_NACK as u8,
            wire::CMD_DRIVE_WRITE_START as u8,
            wire::OD_ERR_DRIVE_TEMP_RANGE as u8,
            0,
        ]
    );

    // Case C: Mode 0 absent from Flex config -> Substitute refuses TEMP_RANGE naming requested mode 2.
    let (blob_no0, len_no0) = build_flex_config(&[ModeSpec {
        mode_index: 2,
        color_scheme: 0xFF,
        passes: 1,
        temp_min_c: 15,
        temp_max_c: 30,
        temp_policy: wire::DriveTempPolicy::Substitute as u8,
        supports_rect: false,
    }]);
    let mut core_no0 = new_core();
    core_no0.set_temperature_c(10);
    let m2_cfg = DriveStartConfig {
        mode: 2,
        refresh: DirectRefreshMode::Full,
        flags: 0,
        reserved: 0,
        old_etag: None,
        rect: None,
        uncompressed_size: None,
    };
    let (req, n) = encode_direct_start(m2_cfg, &[]);
    let (reply, _) = core_no0
        .handle_drive_write_start(&req[..n], &blob_no0[..len_no0])
        .unwrap();
    assert!(!reply.begin_frame_pending);
    assert_eq!(
        reply.response(),
        &[
            wire::RESP_NACK as u8,
            wire::CMD_DRIVE_WRITE_START as u8,
            wire::OD_ERR_DRIVE_TEMP_RANGE as u8,
            2,
        ]
    );
}

#[test]
fn temp_policy_substitute_compressed_size_mismatch_refuses_naming_mode_0() {
    let (blob, len) = build_flex_config(&[
        ModeSpec {
            mode_index: 0,
            color_scheme: wire::ColorScheme::Mono as u8,
            passes: 1, // 32 bytes
            temp_min_c: 0,
            temp_max_c: 0,
            temp_policy: wire::DriveTempPolicy::Advisory as u8,
            supports_rect: false,
        },
        ModeSpec {
            mode_index: 2,
            color_scheme: wire::ColorScheme::Mono as u8,
            passes: 2, // 64 bytes
            temp_min_c: 15,
            temp_max_c: 30,
            temp_policy: wire::DriveTempPolicy::Substitute as u8,
            supports_rect: false,
        },
    ]);

    let mut core = new_core();
    core.set_temperature_c(10); // out of mode 2's [15, 30]

    // Compressed START sized for asked mode 2 (64 B) while mode 0 is 32 B ->
    // NACK OD_ERR_DRIVE_TEMP_RANGE with mode byte = 0 (the substituted mode!).
    let cfg = DriveStartConfig {
        mode: 2,
        refresh: DirectRefreshMode::Full,
        flags: wire::DRIVE_WRITE_FLAG_COMPRESSED as u8,
        reserved: 0,
        old_etag: None,
        rect: None,
        uncompressed_size: Some((FRAME_BYTES * 2) as u32),
    };
    let (req, n) = encode_direct_start(cfg, &[]);
    let (reply, _) = core
        .handle_drive_write_start(&req[..n], &blob[..len])
        .unwrap();
    assert!(!reply.begin_frame_pending);
    assert_eq!(
        reply.response(),
        &[
            wire::RESP_NACK as u8,
            wire::CMD_DRIVE_WRITE_START as u8,
            wire::OD_ERR_DRIVE_TEMP_RANGE as u8,
            0, // differs from requested mode 2: signals compressed substitution refusal
        ]
    );
}

#[cfg(any(feature = "zlib-rs", feature = "bounded-inflate"))]
#[test]
fn temp_policy_substitute_compressed_matching_mode0_size_accepted_and_bogus_size_bad_size() {
    let (blob, len) = build_flex_config(&[
        ModeSpec {
            mode_index: 0,
            color_scheme: wire::ColorScheme::Mono as u8,
            passes: 1, // 32 bytes
            temp_min_c: 0,
            temp_max_c: 0,
            temp_policy: wire::DriveTempPolicy::Advisory as u8,
            supports_rect: false,
        },
        ModeSpec {
            mode_index: 2,
            color_scheme: wire::ColorScheme::Mono as u8,
            passes: 2, // 64 bytes
            temp_min_c: 15,
            temp_max_c: 30,
            temp_policy: wire::DriveTempPolicy::Substitute as u8,
            supports_rect: false,
        },
    ]);

    // 1) Compressed START already sized for mode 0 (32 B) -> accepted as mode 0.
    let mut core = new_core();
    core.set_temperature_c(10);
    let ok_cfg = DriveStartConfig {
        mode: 2,
        refresh: DirectRefreshMode::Full,
        flags: wire::DRIVE_WRITE_FLAG_COMPRESSED as u8,
        reserved: 0,
        old_etag: None,
        rect: None,
        uncompressed_size: Some(FRAME_BYTES as u32),
    };
    let (req, n) = encode_direct_start(ok_cfg, &[]);
    let (reply, _) = core
        .handle_drive_write_start(&req[..n], &blob[..len])
        .unwrap();
    assert!(reply.begin_frame_pending);
    assert_eq!(reply.drive_mode, Some(0));
    assert_eq!(
        reply.response(),
        &[
            wire::RESP_ACK as u8,
            wire::CMD_DRIVE_WRITE_START as u8,
            0,
            1,
            10,
        ]
    );

    // 2) Compressed START with bogus size (neither 64 B nor 32 B) -> OD_ERR_DRIVE_BAD_SIZE.
    let mut core_bad = new_core();
    core_bad.set_temperature_c(10);
    let bad_cfg = DriveStartConfig {
        mode: 2,
        refresh: DirectRefreshMode::Full,
        flags: wire::DRIVE_WRITE_FLAG_COMPRESSED as u8,
        reserved: 0,
        old_etag: None,
        rect: None,
        uncompressed_size: Some(99),
    };
    let (req, n) = encode_direct_start(bad_cfg, &[]);
    let (reply, _) = core_bad
        .handle_drive_write_start(&req[..n], &blob[..len])
        .unwrap();
    assert!(!reply.begin_frame_pending);
    assert_eq!(
        reply.response(),
        &[
            wire::RESP_NACK as u8,
            wire::CMD_DRIVE_WRITE_START as u8,
            wire::OD_ERR_DRIVE_BAD_SIZE as u8,
            0,
        ]
    );
}

#[test]
fn inline_lut_flag_fails_closed_with_unsupported_before_mode_or_temp_checks() {
    let (blob, len) = build_flex_config(&[
        ModeSpec {
            mode_index: 0,
            color_scheme: 0xFF,
            passes: 1,
            temp_min_c: 0,
            temp_max_c: 0,
            temp_policy: wire::DriveTempPolicy::Advisory as u8,
            supports_rect: false,
        },
        ModeSpec {
            mode_index: 2,
            color_scheme: 0xFF,
            passes: 1,
            temp_min_c: 15,
            temp_max_c: 30,
            temp_policy: wire::DriveTempPolicy::Substitute as u8,
            supports_rect: false,
        },
    ]);

    // 1) Direct with INLINE_LUT + reserved=64 (even when mode 2 is out of temp range -> must
    //    reject UNSUPPORTED naming requested mode 2, NOT TEMP_RANGE and NOT mode 0).
    let mut core = new_core();
    core.set_temperature_c(10);
    let cfg_inline = DriveStartConfig {
        mode: 2,
        refresh: DirectRefreshMode::Full,
        flags: FLAG_INLINE_LUT,
        reserved: 64,
        old_etag: None,
        rect: None,
        uncompressed_size: None,
    };
    let (req, n) = encode_direct_start(cfg_inline, &[0x00, 0x01, 0x02]);
    let (reply, _) = core
        .handle_drive_write_start(&req[..n], &blob[..len])
        .unwrap();
    assert!(!reply.begin_frame_pending);
    assert_eq!(reply.drive_mode, None);
    assert_eq!(
        reply.response(),
        &[
            wire::RESP_NACK as u8,
            wire::CMD_DRIVE_WRITE_START as u8,
            wire::OD_ERR_DRIVE_UNSUPPORTED as u8,
            2,
        ]
    );

    // 2) Direct with INLINE_LUT + reserved=0 (inline_len == 0) fails closed with BAD_ARGS
    //    per upstream Firmware_Unified/shared/core/od_cmd_drive.c:329-334.
    let cfg_inline_zero = DriveStartConfig {
        mode: 0,
        refresh: DirectRefreshMode::Full,
        flags: FLAG_INLINE_LUT,
        reserved: 0,
        old_etag: None,
        rect: None,
        uncompressed_size: None,
    };
    let (req, n) = encode_direct_start(cfg_inline_zero, &[]);
    let (reply, _) = core
        .handle_drive_write_start(&req[..n], &blob[..len])
        .unwrap();
    assert!(!reply.begin_frame_pending);
    assert_eq!(
        reply.response(),
        &[
            wire::RESP_NACK as u8,
            wire::CMD_DRIVE_WRITE_START as u8,
            wire::OD_ERR_DRIVE_BAD_ARGS as u8,
            0,
        ]
    );

    // 3) Pipelined with INLINE_LUT fails closed with UNSUPPORTED.
    let cfg_pipe_inline = DriveStartConfig {
        mode: 2,
        refresh: DirectRefreshMode::Full,
        flags: (wire::DRIVE_WRITE_FLAG_PIPELINED as u8) | FLAG_INLINE_LUT,
        reserved: 32,
        old_etag: None,
        rect: None,
        uncompressed_size: None,
    };
    let (req, n) = encode_direct_start(cfg_pipe_inline, &[]);
    let (reply, _) = core
        .handle_drive_write_start(&req[..n], &blob[..len])
        .unwrap();
    assert!(!reply.begin_frame_pending);
    assert_eq!(
        reply.response(),
        &[
            wire::RESP_NACK as u8,
            wire::CMD_DRIVE_WRITE_START as u8,
            wire::OD_ERR_DRIVE_UNSUPPORTED as u8,
            2,
        ]
    );

    // 4) Non-zero reserved WITHOUT INLINE_LUT fails closed with BAD_ARGS.
    let cfg_bad_rsv = DriveStartConfig {
        mode: 0,
        refresh: DirectRefreshMode::Full,
        flags: 0,
        reserved: 1,
        old_etag: None,
        rect: None,
        uncompressed_size: None,
    };
    let (req, n) = encode_direct_start(cfg_bad_rsv, &[]);
    let (reply, _) = core
        .handle_drive_write_start(&req[..n], &blob[..len])
        .unwrap();
    assert!(!reply.begin_frame_pending);
    assert_eq!(
        reply.response(),
        &[
            wire::RESP_NACK as u8,
            wire::CMD_DRIVE_WRITE_START as u8,
            wire::OD_ERR_DRIVE_BAD_ARGS as u8,
            0,
        ]
    );

    // 5) Device remains completely idle after all rejections: a subsequent valid START succeeds.
    let cfg_ok = DriveStartConfig {
        mode: 0,
        refresh: DirectRefreshMode::Full,
        flags: 0,
        reserved: 0,
        old_etag: None,
        rect: None,
        uncompressed_size: None,
    };
    let (req, n) = encode_direct_start(cfg_ok, &[]);
    let (reply, _) = core
        .handle_drive_write_start(&req[..n], &blob[..len])
        .unwrap();
    assert!(reply.begin_frame_pending);
    assert_eq!(reply.drive_mode, Some(0));
    assert_eq!(reply.response()[0], wire::RESP_ACK as u8);
}

#[test]
fn temp_c_from_half_c_never_aliases_unknown_sentinel() {
    assert_eq!(temp_c_from_half_c(i16::MIN), i8::MIN);
    assert_eq!(temp_c_from_half_c(-256), -128);
    assert_eq!(temp_c_from_half_c(45), 22);
    assert_eq!(temp_c_from_half_c(252), 126);
    assert_eq!(temp_c_from_half_c(254), 126);
    assert_eq!(temp_c_from_half_c(i16::MAX), 126);
    assert_ne!(temp_c_from_half_c(254), UNKNOWN_TEMPERATURE_C);
}
