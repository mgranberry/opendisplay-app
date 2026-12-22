use od_proto::direct::{DirectSecurity, TransferCapabilities};
use od_proto::drive_modes::PartialRect;
use od_proto::upload_policy::{
    plan_upload, CompressionPolicy, UpdateKind, UploadBaseline, UploadEncoding, UploadPath,
    UploadPolicyError, UploadPolicyRequest,
};

fn base_req(kind: UpdateKind) -> UploadPolicyRequest {
    UploadPolicyRequest {
        kind,
        width: 32,
        height: 16,
        partial_rect: None,
        baseline: UploadBaseline::None,
        need_committed_etag: false,
        supports_fast_refresh: true,
        partial_requires_full_frame: false,
        compression: CompressionPolicy::Auto,
        max_payload: 244,
        security: DirectSecurity::Plaintext,
        require_auth: false,
    }
}

#[test]
fn upload_policy_decision_table() {
    let all_caps = TransferCapabilities {
        supports_pipe: true,
        supports_compression: true,
        supports_partial: true,
        is_1bpp: true,
    };

    // 1. Full without ETag on Pipe+Compression -> Pipe Compressed (explicit END).
    let p = plan_upload(&all_caps, &base_req(UpdateKind::Full)).unwrap();
    assert_eq!(p.path, UploadPath::Pipe);
    assert_eq!(p.encoding, UploadEncoding::Compressed);
    assert!(!p.uses_automatic_end);
    assert!(p.preserves_explicit_refresh);
    assert!(p.can_commit_etag);

    // 2. Full without ETag on Pipe without compression -> Pipe Uncompressed (auto END).
    let pipe_raw_caps = TransferCapabilities {
        supports_pipe: true,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: true,
    };
    let p = plan_upload(&pipe_raw_caps, &base_req(UpdateKind::Full)).unwrap();
    assert_eq!(p.path, UploadPath::Pipe);
    assert_eq!(p.encoding, UploadEncoding::Uncompressed);
    assert!(p.uses_automatic_end);
    assert!(!p.preserves_explicit_refresh);
    assert!(!p.can_commit_etag);

    // 3. Fast or need_committed_etag without compression -> falls back to Direct (explicit END).
    // Unsupported Fast -> UnsupportedRefreshMode.
    let mut fast_req = base_req(UpdateKind::Fast);
    let p = plan_upload(&pipe_raw_caps, &fast_req).unwrap();
    assert_eq!(p.path, UploadPath::Direct);
    assert_eq!(p.encoding, UploadEncoding::Uncompressed);
    assert!(!p.uses_automatic_end);
    assert!(p.preserves_explicit_refresh);

    let mut unsupported_fast = base_req(UpdateKind::Fast);
    unsupported_fast.supports_fast_refresh = false;
    assert_eq!(
        plan_upload(&all_caps, &unsupported_fast),
        Err(UploadPolicyError::UnsupportedRefreshMode)
    );
    assert_eq!(
        plan_upload(&pipe_raw_caps, &unsupported_fast),
        Err(UploadPolicyError::UnsupportedRefreshMode)
    );

    let mut etag_req = base_req(UpdateKind::Full);
    etag_req.need_committed_etag = true;
    etag_req.compression = CompressionPolicy::ForceUncompressed;
    let p = plan_upload(&all_caps, &etag_req).unwrap();
    assert_eq!(p.path, UploadPath::Direct);
    assert_eq!(p.encoding, UploadEncoding::Uncompressed);
    assert!(p.can_commit_etag);

    // 4. Encrypted Direct bypasses Pipe even when Pipe is supported.
    let mut enc_req = base_req(UpdateKind::Full);
    enc_req.security = DirectSecurity::Encrypted;
    let p = plan_upload(&all_caps, &enc_req).unwrap();
    assert_eq!(p.path, UploadPath::Direct);
    assert_eq!(p.encoding, UploadEncoding::Compressed);

    // 5. Partial requires supports_partial + is_1bpp + Verified(nonzero etag) + aligned rect.
    let valid_rect = Some(PartialRect {
        x: 8,
        y: 0,
        w: 16,
        h: 8,
    });
    let mut partial_req = base_req(UpdateKind::Partial);
    partial_req.partial_rect = valid_rect;
    assert_eq!(
        plan_upload(&all_caps, &partial_req),
        Err(UploadPolicyError::MissingBaseline)
    );

    partial_req.baseline = UploadBaseline::Verified { etag: 0 };
    assert_eq!(
        plan_upload(&all_caps, &partial_req),
        Err(UploadPolicyError::MissingBaseline)
    );

    partial_req.baseline = UploadBaseline::Verified { etag: 0x42 };
    let p = plan_upload(&all_caps, &partial_req).unwrap();
    assert_eq!(p.path, UploadPath::Pipe);
    assert_eq!(p.encoding, UploadEncoding::Compressed);
    assert_eq!(p.old_etag, Some(0x42));
    assert_eq!(p.partial_rect, valid_rect);

    // Non-1bpp or !supports_partial -> UnsupportedRefreshMode.
    let mut non_1bpp = all_caps;
    non_1bpp.is_1bpp = false;
    assert_eq!(
        plan_upload(&non_1bpp, &partial_req),
        Err(UploadPolicyError::UnsupportedRefreshMode)
    );
    let mut no_partial = all_caps;
    no_partial.supports_partial = false;
    assert_eq!(
        plan_upload(&no_partial, &partial_req),
        Err(UploadPolicyError::UnsupportedRefreshMode)
    );

    // Misaligned / OOB / empty rect -> InvalidPartialRect.
    for bad in [
        PartialRect {
            x: 1,
            y: 0,
            w: 8,
            h: 8,
        },
        PartialRect {
            x: 0,
            y: 0,
            w: 7,
            h: 8,
        },
        PartialRect {
            x: 24,
            y: 0,
            w: 16,
            h: 8,
        },
        PartialRect {
            x: 0,
            y: 0,
            w: 0,
            h: 8,
        },
    ] {
        let mut r = partial_req;
        r.partial_rect = Some(bad);
        assert_eq!(
            plan_upload(&all_caps, &r),
            Err(UploadPolicyError::InvalidPartialRect)
        );
    }

    // 6. Never reinterpret partial bytes as Full.
    fast_req.partial_rect = valid_rect;
    assert_eq!(
        plan_upload(&all_caps, &fast_req),
        Err(UploadPolicyError::PartialRectForFullUpdate)
    );

    // 7. Small MTU checks (including 5-byte payload uncompressed fallback and END ETag preflight).
    let mut tiny = base_req(UpdateKind::Full);
    tiny.max_payload = 2;
    assert_eq!(
        plan_upload(&all_caps, &tiny),
        Err(UploadPolicyError::MtuTooSmall)
    );
    let mut five_byte_direct = base_req(UpdateKind::Full);
    five_byte_direct.max_payload = 5;
    let direct_comp_caps = TransferCapabilities {
        supports_pipe: false,
        supports_compression: true,
        supports_partial: true,
        is_1bpp: true,
    };
    let p5 = plan_upload(&direct_comp_caps, &five_byte_direct).unwrap();
    assert_eq!(p5.path, UploadPath::Direct);
    assert_eq!(p5.encoding, UploadEncoding::Uncompressed);
    five_byte_direct.need_committed_etag = true;
    assert_eq!(
        plan_upload(&direct_comp_caps, &five_byte_direct),
        Err(UploadPolicyError::MtuTooSmall)
    );
    let mut tiny_partial = partial_req;
    tiny_partial.max_payload = 18;
    assert_eq!(
        plan_upload(&all_caps, &tiny_partial),
        Err(UploadPolicyError::MtuTooSmall)
    );

    // 8. Zero dimensions rejected.
    let mut zero_dim = base_req(UpdateKind::Full);
    zero_dim.width = 0;
    assert_eq!(
        plan_upload(&all_caps, &zero_dim),
        Err(UploadPolicyError::InvalidDimensions)
    );

    // 9. FullFrame-only partial panels accept full-frame (0, 0, w, h) partial and reject sub-rects.
    let mut full_only_req = base_req(UpdateKind::Partial);
    full_only_req.baseline = UploadBaseline::Verified { etag: 42 };
    full_only_req.partial_requires_full_frame = true;
    full_only_req.partial_rect = Some(PartialRect {
        x: 8,
        y: 0,
        w: 8,
        h: 8,
    });
    assert_eq!(
        plan_upload(&all_caps, &full_only_req),
        Err(UploadPolicyError::InvalidPartialRect)
    );
    let full_rect = PartialRect {
        x: 0,
        y: 0,
        w: 32,
        h: 16,
    };
    full_only_req.partial_rect = Some(full_rect);
    let full_pipe = plan_upload(&all_caps, &full_only_req).unwrap();
    assert_eq!(full_pipe.path, UploadPath::Pipe);
    assert_eq!(full_pipe.refresh_mode, UpdateKind::Partial);
    assert_eq!(full_pipe.partial_rect, Some(full_rect));
    assert_eq!(full_pipe.old_etag, Some(42));
    let full_direct = plan_upload(&direct_comp_caps, &full_only_req).unwrap();
    assert_eq!(full_direct.path, UploadPath::Direct);
    assert_eq!(full_direct.refresh_mode, UpdateKind::Partial);
    assert_eq!(full_direct.partial_rect, Some(full_rect));
}
