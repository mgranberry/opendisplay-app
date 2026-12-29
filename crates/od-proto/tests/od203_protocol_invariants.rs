//! Independent external golden vectors for `OD-203` (`R02`, `R03`, `R04`, `R08`, `R10`).
//!
//! Expected wire bytes are pinned as independent hex literals (never production constants).

use core::num::NonZeroU32;

use od_proto::command::{CommandDecodeError, CommandDecoder};
use od_proto::direct::{
    validate_drive_acceptance, DirectError, DirectRefreshMode, DirectSecurity,
    DisplayedBaselineState, DriveAcceptanceMismatch, DriveStartAck, DriveStartConfig,
    TransferCapabilities,
};
use od_proto::direct_receiver::{
    DirectReceivePhase, DirectReceiver, DirectReceiverConfig, NoInflater,
};
use od_proto::drive_modes::PartialRect;
use od_proto::image_upload::{
    ImageUpload, ImageUploadContext, ImageUploadError, ImageUploadRequest, SliceUploadSource,
    UploadPoll,
};
use od_proto::pipe::{PipeError, PipeTransfer};
use od_proto::pipe_receiver::{PipeReceivePhase, PipeReceiver, PipeReceiverConfig};
use od_proto::upload_policy::{CompressionPolicy, UpdateKind, UploadBaseline};

#[test]
fn g01_g02_reserved_drive_flags_preserve_mode_in_decode_error_and_receiver_nack() {
    // G01: flags = 0x20, mode = 0x01 -> FF 85 01 01
    let g01 = [0x00, 0x85, 0x01, 0x00, 0x20, 0x00, 0x00];
    assert_eq!(
        CommandDecoder::decode_direct(&g01),
        Err(CommandDecodeError::InvalidDriveStart {
            mode: 0x01,
            code: 0x01,
        })
    );

    // G02: flags = 0x80, mode = 0x02 -> FF 85 01 02
    let g02 = [0x00, 0x85, 0x02, 0x00, 0x80, 0x00, 0x00];
    assert_eq!(
        CommandDecoder::decode_direct(&g02),
        Err(CommandDecodeError::InvalidDriveStart {
            mode: 0x02,
            code: 0x01,
        })
    );

    // DirectReceiver::handle_frame echoes the exact mode-preserving 4-byte drive NACK.
    let mut rx = DirectReceiver::new(DirectReceiverConfig {
        panel_width: 64,
        panel_height: 64,
        expected_frame_bytes: 512,
        supports_compression: false,
        supports_partial: true,
        is_1bpp: true,
        initial_etag: Some(0x1122_3344),
    })
    .unwrap();
    let mut inf = NoInflater;
    let mut out = [0u8; 8];
    let o1 = rx
        .handle_frame(&g01, &mut inf, &mut out, |_, _| Ok::<(), ()>(()))
        .unwrap();
    assert_eq!(&out[..o1.reply_len], &[0xFF, 0x85, 0x01, 0x01]);
    assert_eq!(rx.phase(), DirectReceivePhase::Idle);
    assert_eq!(rx.committed_etag(), Some(0x1122_3344));

    let o2 = rx
        .handle_frame(&g02, &mut inf, &mut out, |_, _| Ok::<(), ()>(()))
        .unwrap();
    assert_eq!(&out[..o2.reply_len], &[0xFF, 0x85, 0x01, 0x02]);
    assert_eq!(rx.phase(), DirectReceivePhase::Idle);
    assert_eq!(rx.committed_etag(), Some(0x1122_3344));
}

#[test]
fn g05_g06_g07_drive_rect_requires_nonzero_verified_baseline_claim() {
    let mut rx = DirectReceiver::new(DirectReceiverConfig {
        panel_width: 64,
        panel_height: 64,
        expected_frame_bytes: 512,
        supports_compression: false,
        supports_partial: true,
        is_1bpp: true,
        initial_etag: Some(0xCAFE_BABE),
    })
    .unwrap();
    let rect = PartialRect {
        x: 0,
        y: 0,
        w: 16,
        h: 8,
    };
    let mut inf = NoInflater;
    let mut out = [0u8; 8];

    // G05: RECT without ETAG (flags = 0x10) -> FF 85 01 01 (BAD_ARGS), baseline preserved.
    let g05 = DriveStartConfig {
        mode: 1,
        refresh: DirectRefreshMode::Fast,
        flags: 0x10,
        reserved: 0,
        old_etag: None,
        rect: Some(rect),
        uncompressed_size: None,
    };
    assert!(!g05.is_valid());
    let o5 = rx
        .begin_drive_write(g05, 1, 32, 20, &mut inf, &mut out)
        .unwrap();
    assert_eq!(&out[..o5.reply_len], &[0xFF, 0x85, 0x01, 0x01]);
    assert_eq!(rx.phase(), DirectReceivePhase::Idle);
    assert_eq!(
        rx.baseline_state(),
        DisplayedBaselineState::Known(NonZeroU32::new(0xCAFE_BABE).unwrap())
    );

    // G06: RECT with ETAG == 0 (flags = 0x18, old_etag = 0) -> FF 85 01 01 (BAD_ARGS).
    let g06 = DriveStartConfig {
        mode: 1,
        refresh: DirectRefreshMode::Fast,
        flags: 0x18,
        reserved: 0,
        old_etag: Some(0),
        rect: Some(rect),
        uncompressed_size: None,
    };
    assert!(!g06.is_valid());
    let o6 = rx
        .begin_drive_write(g06, 1, 32, 20, &mut inf, &mut out)
        .unwrap();
    assert_eq!(&out[..o6.reply_len], &[0xFF, 0x85, 0x01, 0x01]);
    assert_eq!(rx.phase(), DirectReceivePhase::Idle);
    assert_eq!(rx.committed_etag(), Some(0xCAFE_BABE));

    // G07: RECT with stale nonzero ETAG -> FF 85 09 01 (ETAG_MISMATCH).
    let g07 = DriveStartConfig {
        mode: 1,
        refresh: DirectRefreshMode::Fast,
        flags: 0x18,
        reserved: 0,
        old_etag: Some(0xDEAD_BEEF),
        rect: Some(rect),
        uncompressed_size: None,
    };
    assert!(g07.is_valid());
    let o7 = rx
        .begin_drive_write(g07, 1, 32, 20, &mut inf, &mut out)
        .unwrap();
    assert_eq!(&out[..o7.reply_len], &[0xFF, 0x85, 0x09, 0x01]);
    assert_eq!(rx.phase(), DirectReceivePhase::Idle);
    assert_eq!(rx.committed_etag(), Some(0xCAFE_BABE));

    // Matching nonzero ETAG -> admitted, baseline immediately transitions to Updating (`R02`).
    let ok_cfg = DriveStartConfig {
        old_etag: Some(0xCAFE_BABE),
        ..g07
    };
    let o_ok = rx
        .begin_drive_write(ok_cfg, 1, 32, 20, &mut inf, &mut out)
        .unwrap();
    assert_eq!(&out[..o_ok.reply_len], &[0x00, 0x85, 0x01, 0x01, 20]);
    assert_eq!(rx.phase(), DirectReceivePhase::Receiving);
    assert_eq!(rx.baseline_state(), DisplayedBaselineState::Updating);
    assert_eq!(rx.committed_etag(), None);
}

#[test]
fn g11_rect_plus_pipelined_rejected_at_every_core_boundary() {
    let rect = PartialRect {
        x: 0,
        y: 0,
        w: 16,
        h: 8,
    };
    let cfg = DriveStartConfig {
        mode: 1,
        refresh: DirectRefreshMode::Partial,
        flags: 0x1A, // PIPELINED (0x02) | ETAG (0x08) | RECT (0x10)
        reserved: 0,
        old_etag: Some(0x1111_2222),
        rect: Some(rect),
        uncompressed_size: None,
    };
    assert!(!cfg.is_valid());
    assert_eq!(cfg.preflight_wire_flags(true), Err(0x05));

    // PipeTransfer refuses to serialize RECT + PIPELINED.
    let mut pipe_tx = PipeTransfer::new();
    let mut wire_buf = [0u8; 64];
    assert_eq!(
        pipe_tx.start_drive_pipelined(cfg, 32, 244, &mut wire_buf),
        Err(PipeError::InvalidConfig)
    );

    // PipeReceiver rejects RECT + PIPELINED with FF 85 05 01 (OD_ERR_DRIVE_UNSUPPORTED).
    let mut pipe_rx = PipeReceiver::new(PipeReceiverConfig {
        panel_width: 64,
        panel_height: 64,
        expected_frame_bytes: 512,
        max_window: 8,
        max_ack_every: 2,
        max_frame: 244,
        supports_selective_repeat: false,
        supports_compression: false,
        supports_partial: true,
        is_1bpp: true,
        initial_etag: Some(0x1111_2222),
    })
    .unwrap();
    let mut inf = NoInflater;
    let mut out = [0u8; 8];
    let o = pipe_rx
        .begin_drive_pipelined(cfg, 1, 32, 20, &mut inf, &mut out)
        .unwrap();
    assert_eq!(&out[..o.reply_len], &[0xFF, 0x85, 0x05, 0x01]);
    assert_eq!(pipe_rx.phase(), PipeReceivePhase::Idle);
    assert_eq!(pipe_rx.committed_etag(), Some(0x1111_2222));

    // ImageUpload::new_with_drive_mode never chooses Pipe when emitting RECT, even if
    // caller passes `drive_pipe_unsupported = false`.
    let caps = TransferCapabilities {
        supports_pipe: true,
        supports_compression: false,
        supports_partial: true,
        is_1bpp: true,
    };
    let ctx = ImageUploadContext::new(caps, true, 244, DirectSecurity::Plaintext, 2);
    let req = ImageUploadRequest {
        kind: UpdateKind::Partial,
        width: 64,
        height: 64,
        partial_rect: Some(rect),
        baseline: UploadBaseline::Verified { etag: 0x1111_2222 },
        proposed_etag: Some(0x2222_3333),
        compression: CompressionPolicy::ForceUncompressed,
        uncompressed_size: 32,
    };
    let mut upload = ImageUpload::new_with_drive_mode(req, 1, false, ctx).unwrap();
    let raw = [0xAAu8; 32];
    let mut src = SliceUploadSource::raw(&raw);
    let mut tx_frame = [0u8; 64];
    let poll = upload.poll_transmit(&mut src, &mut tx_frame).unwrap();
    let UploadPoll::Transmit { len, .. } = poll else {
        panic!("expected START transmit");
    };
    // Opcode 0x0085, mode=1, flags must NOT have PIPELINED (0x02) set!
    assert_eq!(&tx_frame[..3], &[0x00, 0x85, 0x01]);
    assert_eq!(
        tx_frame[4] & 0x02,
        0,
        "RECT upload must never set PIPELINED"
    );
    assert_ne!(tx_frame[4] & 0x10, 0, "RECT upload must set RECT");
    let _ = len;
}

#[test]
fn g15_g16_drive_acceptance_mismatch_emits_zero_data_bytes_in_direct_and_pipe() {
    // Pure validator check.
    assert_eq!(
        validate_drive_acceptance(
            1,
            1,
            DriveStartAck {
                mode: 0,
                passes: 1,
                temp_c: 20
            }
        ),
        Err(DriveAcceptanceMismatch::ModeSubstituted {
            planned_mode: 1,
            accepted_mode: 0,
            accepted_passes: 1,
            temp_c: 20,
        })
    );
    assert_eq!(
        validate_drive_acceptance(
            1,
            1,
            DriveStartAck {
                mode: 1,
                passes: 3,
                temp_c: 20
            }
        ),
        Err(DriveAcceptanceMismatch::PassCountMismatch {
            mode: 1,
            planned_passes: 1,
            accepted_passes: 3,
            temp_c: 20,
        })
    );

    // G15 (Direct): host requests mode 1 (1 pass), receives `00 85 00 01 14` (mode 0 substituted) ->
    // fails closed and emits ZERO DATA bytes.
    let caps_direct = TransferCapabilities {
        supports_pipe: false,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: true,
    };
    let ctx_direct = ImageUploadContext::new(caps_direct, true, 244, DirectSecurity::Plaintext, 1);
    let req = ImageUploadRequest {
        kind: UpdateKind::Full,
        width: 16,
        height: 8,
        partial_rect: None,
        baseline: UploadBaseline::None,
        proposed_etag: Some(0x1111_2222),
        compression: CompressionPolicy::ForceUncompressed,
        uncompressed_size: 16,
    };
    let raw = [0x55u8; 16];
    for (ack_wire, expected_mismatch) in [
        (
            [0x00u8, 0x85, 0x00, 0x01, 0x14], // G15: mode substituted 1 -> 0
            DriveAcceptanceMismatch::ModeSubstituted {
                planned_mode: 1,
                accepted_mode: 0,
                accepted_passes: 1,
                temp_c: 20,
            },
        ),
        (
            [0x00u8, 0x85, 0x01, 0x03, 0x14], // G16: pass count mismatch 1 -> 3
            DriveAcceptanceMismatch::PassCountMismatch {
                mode: 1,
                planned_passes: 1,
                accepted_passes: 3,
                temp_c: 20,
            },
        ),
    ] {
        // Direct sender
        let mut upload = ImageUpload::new_with_drive_mode(req, 1, true, ctx_direct).unwrap();
        let mut src = SliceUploadSource::raw(&raw);
        let mut tx_buf = [0u8; 64];
        let UploadPoll::Transmit { token, .. } =
            upload.poll_transmit(&mut src, &mut tx_buf).unwrap()
        else {
            panic!("expected Direct START");
        };
        let _ = upload.on_write_completed(token, &mut src);
        let err = upload.on_notification(&ack_wire, &mut src).unwrap_err();
        assert_eq!(
            err.error,
            ImageUploadError::Direct(DirectError::DriveAcceptanceMismatch(expected_mismatch))
        );
        // Zero DATA bytes emitted after mismatch!
        assert!(upload.poll_transmit(&mut src, &mut tx_buf).is_err());

        // Pipe sender (pipelined 0x0085)
        let caps_pipe = TransferCapabilities {
            supports_pipe: true,
            ..caps_direct
        };
        let ctx_pipe = ImageUploadContext::new(caps_pipe, true, 244, DirectSecurity::Plaintext, 2);
        let mut pipe_upload = ImageUpload::new_with_drive_mode(req, 1, false, ctx_pipe).unwrap();
        let mut src_p = SliceUploadSource::raw(&raw);
        let UploadPoll::Transmit { token, .. } =
            pipe_upload.poll_transmit(&mut src_p, &mut tx_buf).unwrap()
        else {
            panic!("expected Pipe START");
        };
        let _ = pipe_upload.on_write_completed(token, &mut src_p);
        let err_p = pipe_upload
            .on_notification(&ack_wire, &mut src_p)
            .unwrap_err();
        assert_eq!(
            err_p.error,
            ImageUploadError::Pipe(PipeError::DriveAcceptanceMismatch(expected_mismatch))
        );
        assert!(pipe_upload.poll_transmit(&mut src_p, &mut tx_buf).is_err());
    }
}

#[test]
fn g17_g18_refresh_timeout_and_abort_invalidate_baseline_to_unknown() {
    let mut rx = DirectReceiver::new(DirectReceiverConfig {
        panel_width: 16,
        panel_height: 8,
        expected_frame_bytes: 16,
        supports_compression: false,
        supports_partial: true,
        is_1bpp: true,
        initial_etag: Some(0xAAAA_BBBB),
    })
    .unwrap();
    let mut inf = NoInflater;
    let mut out = [0u8; 8];

    // G17: Accepted START -> Updating -> DATA -> END -> refresh timeout -> Unknown!
    let o = rx
        .handle_frame(&[0x00, 0x70], &mut inf, &mut out, |_, _| Ok::<(), ()>(()))
        .unwrap();
    assert_eq!(&out[..o.reply_len], &[0x00, 0x70]);
    assert_eq!(rx.baseline_state(), DisplayedBaselineState::Updating);

    let mut data = [0u8; 18];
    data[1] = 0x71;
    rx.handle_frame(&data, &mut inf, &mut out, |_, _| Ok::<(), ()>(()))
        .unwrap();
    rx.handle_frame(
        &[0x00, 0x72, 0x00, 0x11, 0x22, 0x33, 0x44],
        &mut inf,
        &mut out,
        |_, _| Ok::<(), ()>(()),
    )
    .unwrap();
    rx.complete_refresh(false, &mut out).unwrap();
    assert_eq!(rx.baseline_state(), DisplayedBaselineState::Unknown);
    assert_eq!(rx.committed_etag(), None);

    // G18: Re-seed Known(E), admit START, then disconnect/reset mid-transfer -> Unknown!
    rx.reset();
    rx.set_committed_etag(Some(0xCCCC_DDDD));
    assert_eq!(
        rx.baseline_state(),
        DisplayedBaselineState::Known(NonZeroU32::new(0xCCCC_DDDD).unwrap())
    );
    rx.handle_frame(&[0x00, 0x70], &mut inf, &mut out, |_, _| Ok::<(), ()>(()))
        .unwrap();
    assert_eq!(rx.baseline_state(), DisplayedBaselineState::Updating);
    rx.reset();
    assert_eq!(rx.baseline_state(), DisplayedBaselineState::Unknown);
    assert_eq!(rx.committed_etag(), None);
}
