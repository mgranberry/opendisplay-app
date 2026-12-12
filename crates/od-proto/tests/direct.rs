use od_proto::direct::{
    select_transfer_route, DirectError, DirectEvent, DirectRefreshMode, DirectTransfer,
    PartialNack, PartialStartConfig, TransferCapabilities, TransferRoute,
};

#[test]
fn route_selection_matches_capabilities() {
    let pipe_caps = TransferCapabilities {
        supports_pipe: true,
        supports_compression: true,
        supports_partial: true,
        is_1bpp: true,
    };
    assert_eq!(
        select_transfer_route(&pipe_caps, false),
        TransferRoute::Pipe
    );
    assert_eq!(select_transfer_route(&pipe_caps, true), TransferRoute::Pipe);

    let partial_caps = TransferCapabilities {
        supports_pipe: false,
        supports_compression: true,
        supports_partial: true,
        is_1bpp: true,
    };
    assert_eq!(
        select_transfer_route(&partial_caps, true),
        TransferRoute::Partial1bpp
    );
    assert_eq!(
        select_transfer_route(&partial_caps, false),
        TransferRoute::DirectCompressed
    );

    let legacy_caps = TransferCapabilities {
        supports_pipe: false,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: false,
    };
    assert_eq!(
        select_transfer_route(&legacy_caps, true),
        TransferRoute::DirectUncompressed
    );
}

#[test]
fn direct_compression_refusal_both_variants_restart_uncompressed() {
    for refusal in [[0xff, 0xff], [0xff, 0x70]] {
        let mut transfer = DirectTransfer::new();
        let mut out = [0u8; 64];

        // Compressed start: [0x00, 0x70, size:4 LE, initial_zlib...]
        let len = transfer
            .start_direct(Some(1024), &[0x78, 0x01], &mut out)
            .unwrap();
        assert_eq!(len, 8);
        assert_eq!(&out[..8], &[0x00, 0x70, 0x00, 0x04, 0x00, 0x00, 0x78, 0x01]);

        assert_eq!(
            transfer.handle_frame(&refusal).unwrap(),
            DirectEvent::CompressionRefused
        );

        // Restart uncompressed: bare [0x00, 0x70]
        let len = transfer.start_direct(None, &[], &mut out).unwrap();
        assert_eq!(len, 2);
        assert_eq!(&out[..2], &[0x00, 0x70]);
        assert_eq!(
            transfer.handle_frame(&[0x00, 0x70]).unwrap(),
            DirectEvent::Started
        );

        let dlen = transfer.encode_data(b"raw", &mut out).unwrap();
        assert_eq!(&out[..dlen], &[0x00, 0x71, b'r', b'a', b'w']);
        assert_eq!(
            transfer.handle_frame(&[0x00, 0x71]).unwrap(),
            DirectEvent::DataAcked
        );

        let elen = transfer
            .encode_end(DirectRefreshMode::Full, Some(0x1122_3344), &mut out)
            .unwrap();
        assert_eq!(&out[..elen], &[0x00, 0x72, 0x00, 0x11, 0x22, 0x33, 0x44]);
        assert_eq!(
            transfer.handle_frame(&[0x00, 0x72]).unwrap(),
            DirectEvent::EndAcked
        );
        assert_eq!(
            transfer.handle_frame(&[0x00, 0x73]).unwrap(),
            DirectEvent::Complete {
                new_etag: Some(0x1122_3344)
            }
        );
    }
}

#[test]
fn partial_write_validates_alignment_and_encodes_big_endian() {
    let mut transfer = DirectTransfer::new();
    let mut out = [0u8; 64];

    let bad_align = PartialStartConfig {
        flags: 0,
        old_etag: 1,
        new_etag: 2,
        x: 3,
        y: 0,
        w: 8,
        h: 8,
        is_1bpp: true,
    };
    assert_eq!(
        transfer.start_partial(bad_align, &[], &mut out),
        Err(DirectError::InvalidPartial)
    );

    let not_1bpp = PartialStartConfig {
        x: 8,
        is_1bpp: false,
        ..bad_align
    };
    assert_eq!(
        transfer.start_partial(not_1bpp, &[], &mut out),
        Err(DirectError::InvalidPartial)
    );

    let good = PartialStartConfig {
        flags: 0x01,
        old_etag: 0x0102_0304,
        new_etag: 0x0506_0708,
        x: 16,
        y: 32,
        w: 24,
        h: 40,
        is_1bpp: true,
    };
    let len = transfer
        .start_partial(good, &[0xaa, 0xbb], &mut out)
        .unwrap();
    assert_eq!(len, 21);
    assert_eq!(
        &out[..len],
        &[
            0x00, 0x76, 0x01, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x00, 0x10, 0x00,
            0x20, 0x00, 0x18, 0x00, 0x28, 0xaa, 0xbb
        ]
    );
    assert_eq!(
        transfer
            .handle_frame(&[0xff, 0x76, 0x04, 0x00])
            .unwrap_err(),
        DirectError::PartialRejected(PartialNack::RectAlign)
    );
}
