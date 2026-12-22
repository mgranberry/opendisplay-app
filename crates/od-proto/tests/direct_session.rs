//! Direct transfer protocol invariants verified through `DirectTransfer` and `ImageUpload`
//! (ported from the retired `direct_session` test suite in `OD-115`).

use od_proto::direct::{
    DirectError, DirectRefreshMode, DirectSecurity, DirectTransfer, PartialStartConfig,
    TransferCapabilities,
};
use od_proto::drive_modes::PartialRect;
use od_proto::generated::wire_constants as wire;
use od_proto::image_upload::{
    ImageUpload, ImageUploadContext, ImageUploadError, ImageUploadInitError, ImageUploadRequest,
    NotificationGate, RandomAccessSourceState, UploadPoll,
};
use od_proto::upload_policy::{
    CompressionPolicy, UpdateKind, UploadBaseline, UploadEncoding, UploadPolicyError,
};

fn capabilities(compression: bool) -> TransferCapabilities {
    TransferCapabilities {
        supports_pipe: false,
        supports_compression: compression,
        supports_partial: true,
        is_1bpp: true,
    }
}

#[test]
fn start_preflight_preserves_storage_and_accepts_exact_frame_capacity() {
    let partial = PartialStartConfig {
        flags: 1,
        old_etag: 1,
        new_etag: 2,
        x: 0,
        y: 0,
        w: 8,
        h: 1,
        is_1bpp: true,
    };

    // Uncompressed bare START
    {
        let expected = [0x00u8, 0x70];
        let mut scratch = [0xa5u8; 32];
        let mut t = DirectTransfer::new();
        assert_eq!(
            t.start_direct(None, &[], &mut scratch[..expected.len() - 1]),
            Err(DirectError::BufferTooShort)
        );
        assert_eq!(scratch, [0xa5; 32]);
        let n = t
            .start_direct(None, &[], &mut scratch[..expected.len()])
            .unwrap();
        assert_eq!(&scratch[..n], &expected);
    }

    // Compressed START
    {
        let expected = [0x00u8, 0x70, 8, 0, 0, 0, 0x78, 0x01];
        let mut scratch = [0xa5u8; 32];
        let mut t = DirectTransfer::new();
        assert_eq!(
            t.start_direct(Some(8), &[0x78, 0x01], &mut scratch[..expected.len() - 1]),
            Err(DirectError::BufferTooShort)
        );
        assert_eq!(scratch, [0xa5; 32]);
        let n = t
            .start_direct(Some(8), &[0x78, 0x01], &mut scratch[..expected.len()])
            .unwrap();
        assert_eq!(&scratch[..n], &expected);
    }

    // Partial START
    {
        let expected = [
            0x00u8, 0x76, 1, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 0, 0, 8, 0, 1, 0xaa,
        ];
        let mut scratch = [0xa5u8; 32];
        let mut t = DirectTransfer::new();
        assert_eq!(
            t.start_partial(partial, &[0xaa], &mut scratch[..expected.len() - 1]),
            Err(DirectError::BufferTooShort)
        );
        assert_eq!(scratch, [0xa5; 32]);
        let n = t
            .start_partial(partial, &[0xaa], &mut scratch[..expected.len()])
            .unwrap();
        assert_eq!(&scratch[..n], &expected);
    }
}

#[test]
fn compressed_refusal_rewinds_source_downgrades_and_completes_uncompressed() {
    for refusal in [[0xffu8, 0xff], [0xff, wire::CMD_DIRECT_WRITE_START as u8]] {
        let raw = *b"raw frame";
        let comp = [0x78u8, 0x01, 0x02, 0x03];
        let mut upload = ImageUpload::new(
            ImageUploadRequest {
                kind: UpdateKind::Full,
                width: 8,
                height: 9,
                partial_rect: None,
                baseline: UploadBaseline::None,
                proposed_etag: None,
                compression: CompressionPolicy::Auto,
                uncompressed_size: raw.len() as u32,
            },
            ImageUploadContext::new(capabilities(true), false, 232, DirectSecurity::Plaintext, 1),
        )
        .unwrap();
        assert_eq!(upload.active_encoding(), UploadEncoding::Compressed);

        let mut source_state = RandomAccessSourceState::new();
        let mut scratch = [0u8; 232];

        // 1. Send compressed START
        let UploadPoll::Transmit { token, len, .. } = upload
            .poll_transmit(
                &mut source_state.bind_slices(Some(&raw), Some(&comp)),
                &mut scratch,
            )
            .unwrap()
        else {
            panic!("expected compressed Direct START");
        };
        assert_eq!(&scratch[..2], &[0, 0x70]);
        assert!(len >= 6);
        upload.on_write_completed(
            token,
            &mut source_state.bind_slices(Some(&raw), Some(&comp)),
        );

        // 2. Device refuses compression -> engine rewinds source and downgrades to uncompressed
        let ev = upload
            .on_notification(
                &refusal,
                &mut source_state.bind_slices(Some(&raw), Some(&comp)),
            )
            .unwrap();
        assert!(ev.completed.is_none());
        assert_eq!(upload.active_encoding(), UploadEncoding::Uncompressed);
        assert!(ev.progress.unwrap().compression_downgraded);

        // 3. Engine emits bare uncompressed START [0, 0x70]
        let UploadPoll::Transmit { token, len, .. } = upload
            .poll_transmit(
                &mut source_state.bind_slices(Some(&raw), Some(&comp)),
                &mut scratch,
            )
            .unwrap()
        else {
            panic!("expected bare uncompressed Direct START");
        };
        assert_eq!(&scratch[..len], &[0, 0x70]);
        upload.on_write_completed(
            token,
            &mut source_state.bind_slices(Some(&raw), Some(&comp)),
        );
        upload
            .on_notification(
                &[0, wire::CMD_DIRECT_WRITE_START as u8],
                &mut source_state.bind_slices(Some(&raw), Some(&comp)),
            )
            .unwrap();

        // 4. Engine emits raw DATA payload starting with b"raw frame"
        let UploadPoll::Transmit { token, len, .. } = upload
            .poll_transmit(
                &mut source_state.bind_slices(Some(&raw), Some(&comp)),
                &mut scratch,
            )
            .unwrap()
        else {
            panic!("expected raw Direct DATA");
        };
        assert_eq!(&scratch[..2], &[0, 0x71]);
        assert_eq!(&scratch[2..len], &raw);
        upload.on_write_completed(
            token,
            &mut source_state.bind_slices(Some(&raw), Some(&comp)),
        );
        upload
            .on_notification(
                &[0, wire::CMD_DIRECT_WRITE_DATA as u8],
                &mut source_state.bind_slices(Some(&raw), Some(&comp)),
            )
            .unwrap();

        // 5. Engine emits END and completes on refresh success
        let UploadPoll::Transmit { token, len, .. } = upload
            .poll_transmit(
                &mut source_state.bind_slices(Some(&raw), Some(&comp)),
                &mut scratch,
            )
            .unwrap()
        else {
            panic!("expected Direct END");
        };
        assert_eq!(&scratch[..2], &[0, 0x72]);
        assert!(len >= 2);
        upload.on_write_completed(
            token,
            &mut source_state.bind_slices(Some(&raw), Some(&comp)),
        );
        let end_ev = upload
            .on_notification(
                &[0, wire::RESP_DIRECT_WRITE_END_ACK as u8],
                &mut source_state.bind_slices(Some(&raw), Some(&comp)),
            )
            .unwrap();
        assert!(end_ev.completed.is_none());
        let done = upload
            .on_notification(
                &[
                    wire::RESP_ACK as u8,
                    wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
                ],
                &mut source_state.bind_slices(Some(&raw), Some(&comp)),
            )
            .unwrap();
        let completion = done.completed.expect("completion after refresh success");
        assert_eq!(completion.committed_etag, None);
    }
}

#[test]
fn migration_busy_and_claim_mode_are_not_compression_downgrades() {
    for reason in [
        wire::OD_ERR_NEEDS_MIGRATION as u8,
        wire::OD_ERR_PANEL_BUSY as u8,
        wire::OD_GATE_CLAIM_MODE as u8,
    ] {
        let mut transfer = DirectTransfer::new();
        let mut frame = [0; 32];
        transfer
            .start_direct(Some(8), &[0x78, 0x01], &mut frame)
            .unwrap();
        let nack = [
            wire::RESP_NACK as u8,
            wire::CMD_DIRECT_WRITE_START as u8,
            reason,
            0,
        ];
        assert_eq!(
            transfer.handle_frame(&nack),
            Err(DirectError::StartRejected)
        );
    }
}

#[test]
fn migration_busy_and_claim_nacks_through_image_upload_do_not_downgrade() {
    for reason in [
        wire::OD_ERR_NEEDS_MIGRATION as u8,
        wire::OD_ERR_PANEL_BUSY as u8,
        wire::OD_GATE_CLAIM_MODE as u8,
    ] {
        let raw = [0x11u8; 8];
        let comp = [0x78u8, 0x01];
        let mut upload = ImageUpload::new(
            ImageUploadRequest {
                kind: UpdateKind::Full,
                width: 8,
                height: 8,
                partial_rect: None,
                baseline: UploadBaseline::None,
                proposed_etag: None,
                compression: CompressionPolicy::Auto,
                uncompressed_size: 8,
            },
            ImageUploadContext::new(capabilities(true), false, 64, DirectSecurity::Plaintext, 1),
        )
        .unwrap();
        let mut source_state = RandomAccessSourceState::new();
        let mut scratch = [0u8; 64];
        let UploadPoll::Transmit { token, .. } = upload
            .poll_transmit(
                &mut source_state.bind_slices(Some(&raw), Some(&comp)),
                &mut scratch,
            )
            .unwrap()
        else {
            panic!("expected START");
        };
        upload.on_write_completed(
            token,
            &mut source_state.bind_slices(Some(&raw), Some(&comp)),
        );
        let nack = [
            wire::RESP_NACK as u8,
            wire::CMD_DIRECT_WRITE_START as u8,
            reason,
            0,
        ];
        let err = upload
            .on_notification(
                &nack,
                &mut source_state.bind_slices(Some(&raw), Some(&comp)),
            )
            .unwrap_err();
        assert_eq!(
            err.error,
            ImageUploadError::Direct(DirectError::StartRejected)
        );
        assert_eq!(upload.active_encoding(), UploadEncoding::Compressed);
    }
}

#[test]
fn legacy_ff_ff_before_sent_or_after_start_ack_is_not_a_compression_downgrade() {
    let raw = [0x11u8; 8];
    let comp = [0x78u8, 0x01];
    let mut upload = ImageUpload::new(
        ImageUploadRequest {
            kind: UpdateKind::Full,
            width: 8,
            height: 8,
            partial_rect: None,
            baseline: UploadBaseline::None,
            proposed_etag: None,
            compression: CompressionPolicy::Auto,
            uncompressed_size: 8,
        },
        ImageUploadContext::new(capabilities(true), false, 64, DirectSecurity::Plaintext, 1),
    )
    .unwrap();
    let mut source_state = RandomAccessSourceState::new();
    let mut scratch = [0u8; 64];

    // Before START write completes, notification gate buffers early frames instead of downgrading.
    let UploadPoll::Transmit { token, .. } = upload
        .poll_transmit(
            &mut source_state.bind_slices(Some(&raw), Some(&comp)),
            &mut scratch,
        )
        .unwrap()
    else {
        panic!("expected START");
    };
    assert!(matches!(
        upload.notification_gate(),
        NotificationGate::GateUntilWriteComplete { .. }
    ));
    upload.on_write_completed(
        token,
        &mut source_state.bind_slices(Some(&raw), Some(&comp)),
    );
    assert_eq!(upload.notification_gate(), NotificationGate::Accept);
    upload
        .on_notification(
            &[0, wire::CMD_DIRECT_WRITE_START as u8],
            &mut source_state.bind_slices(Some(&raw), Some(&comp)),
        )
        .unwrap();

    // After START ACK, legacy [0xFF, 0xFF] is a protocol error, NOT a compression downgrade.
    let err = upload
        .on_notification(
            &[wire::RESP_NACK as u8, wire::RESP_NACK as u8],
            &mut source_state.bind_slices(Some(&raw), Some(&comp)),
        )
        .unwrap_err();
    assert!(matches!(err.error, ImageUploadError::Direct(_)));
    assert_eq!(upload.active_encoding(), UploadEncoding::Compressed);
}

#[test]
fn direct_transfer_enforces_encrypted_chunk_limit() {
    let mut t = DirectTransfer::new();
    let mut scratch = [0u8; 232];
    t.start_direct(None, &[], &mut scratch).unwrap();
    t.handle_frame(&[0, wire::CMD_DIRECT_WRITE_START as u8])
        .unwrap();

    let payload_over = [0x55u8; 155];
    assert_eq!(
        t.encode_data_with_security(&payload_over, DirectSecurity::Encrypted, &mut scratch),
        Err(DirectError::DataTooLarge)
    );
    let payload_exact = [0x66u8; 154];
    let n = t
        .encode_data_with_security(&payload_exact, DirectSecurity::Encrypted, &mut scratch)
        .unwrap();
    assert_eq!(n, 156);
}

#[test]
fn encrypted_start_must_fit_the_smaller_plaintext_budget() {
    let max_start = DirectSecurity::Encrypted.max_start_payload();
    let mut t = DirectTransfer::new();
    let mut scratch = [0u8; 232];
    let n = t.start_direct(Some(64), &[0u8; 151], &mut scratch).unwrap();
    assert!(n > max_start);
}

#[test]
fn partial_route_validates_panel_and_etags_before_start() {
    let res = ImageUpload::new(
        ImageUploadRequest {
            kind: UpdateKind::Partial,
            width: 15,
            height: 8,
            partial_rect: Some(PartialRect {
                x: 8,
                y: 4,
                w: 8,
                h: 4,
            }),
            baseline: UploadBaseline::Verified { etag: 1 },
            proposed_etag: Some(2),
            compression: CompressionPolicy::ForceUncompressed,
            uncompressed_size: 8,
        },
        ImageUploadContext::new(capabilities(false), false, 64, DirectSecurity::Plaintext, 1),
    );
    assert_eq!(
        res.unwrap_err(),
        ImageUploadInitError::Policy(UploadPolicyError::InvalidPartialRect)
    );
}

#[test]
fn bare_end_signature_is_available_alongside_refresh_and_etag_form() {
    let mut transfer = DirectTransfer::new();
    let mut out = [0; 16];
    transfer.start_direct(None, &[], &mut out).unwrap();
    transfer.handle_frame(&[0, 0x70]).unwrap();
    assert_eq!(
        transfer.encode_end(DirectRefreshMode::Fast, Some(0x1234_5678), &mut out),
        Ok(7)
    );
    assert_eq!(&out[..7], &[0, 0x72, 1, 0x12, 0x34, 0x56, 0x78]);
}
