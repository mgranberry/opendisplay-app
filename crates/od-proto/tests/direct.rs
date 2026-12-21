use od_proto::direct::{
    select_transfer_route, DirectError, DirectEvent, DirectRefreshMode, DirectSecurity,
    DirectTransfer, PartialNack, PartialStartConfig, TransferCapabilities, TransferRoute,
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
fn zero_compressed_size_is_rejected_without_changing_output() {
    let mut transfer = DirectTransfer::new();
    let mut out = [0xa5; 16];
    assert_eq!(
        transfer.start_direct(Some(0), &[], &mut out),
        Err(DirectError::InvalidSize)
    );
    assert_eq!(out, [0xa5; 16]);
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

#[test]
fn direct_data_enforces_plaintext_and_encrypted_payload_ceilings() {
    const MAX_PLAINTEXT_DATA: usize = 4092; // OD_LAN_MAX_PAYLOAD (4094) - 2-byte opcode
    let mut transfer = DirectTransfer::new();
    let mut out = [0xa5; MAX_PLAINTEXT_DATA + 2];
    transfer.start_direct(None, &[], &mut out).unwrap();
    transfer.handle_frame(&[0, 0x70]).unwrap();

    let ble_plaintext = [0x11; 230];
    assert_eq!(
        transfer
            .encode_data_with_security(&ble_plaintext, DirectSecurity::Plaintext, &mut out)
            .unwrap(),
        232
    );
    let lan_plaintext = [0x12; MAX_PLAINTEXT_DATA];
    assert_eq!(
        transfer
            .encode_data_with_security(&lan_plaintext, DirectSecurity::Plaintext, &mut out)
            .unwrap(),
        MAX_PLAINTEXT_DATA + 2
    );
    let too_much_plaintext = [0x22; MAX_PLAINTEXT_DATA + 1];
    out.fill(0xa5);
    assert_eq!(
        transfer.encode_data(&too_much_plaintext, &mut out),
        Err(DirectError::DataTooLarge)
    );
    assert!(out.iter().all(|&b| b == 0xa5));

    let encrypted = [0x33; 154];
    assert_eq!(
        transfer
            .encode_data_with_security(&encrypted, DirectSecurity::Encrypted, &mut out)
            .unwrap(),
        156
    );
    let too_much_encrypted = [0x44; 155];
    out.fill(0xa5);
    assert_eq!(
        transfer.encode_data_with_security(
            &too_much_encrypted,
            DirectSecurity::Encrypted,
            &mut out
        ),
        Err(DirectError::DataTooLarge)
    );
    assert!(out.iter().all(|&b| b == 0xa5));
    assert_eq!(
        transfer.encode_data(&[], &mut out),
        Err(DirectError::DataTooLarge)
    );
}

#[test]
fn bare_end_is_two_bytes_and_means_default_full_refresh() {
    let mut transfer = DirectTransfer::new();
    let mut out = [0xa5; 8];
    transfer.start_direct(None, &[], &mut out).unwrap();
    transfer.handle_frame(&[0, 0x70]).unwrap();
    assert_eq!(transfer.encode_bare_end(&mut out).unwrap(), 2);
    assert_eq!(&out[..2], &[0, 0x72]);
    assert_eq!(
        transfer.handle_frame(&[0, 0x72]).unwrap(),
        DirectEvent::EndAcked
    );
    assert_eq!(
        transfer.handle_frame(&[0, 0x73]).unwrap(),
        DirectEvent::Complete { new_etag: None }
    );
}

#[test]
fn bare_end_preserves_etag_staged_by_partial_start() {
    let mut transfer = DirectTransfer::new();
    let mut out = [0; 32];
    let partial = PartialStartConfig {
        flags: 0,
        old_etag: 1,
        new_etag: 0x1122_3344,
        x: 0,
        y: 0,
        w: 8,
        h: 1,
        is_1bpp: true,
    };
    transfer.start_partial(partial, &[], &mut out).unwrap();
    transfer.handle_frame(&[0, 0x76]).unwrap();
    assert_eq!(transfer.encode_bare_end(&mut out), Ok(2));
    assert_eq!(&out[..2], &[0, 0x72]);
    transfer.handle_frame(&[0, 0x72]).unwrap();
    assert_eq!(
        transfer.handle_frame(&[0, 0x73]),
        Ok(DirectEvent::Complete {
            new_etag: Some(0x1122_3344)
        })
    );
}

#[test]
fn drive_write_start_roundtrips_with_flags_and_nack() {
    use od_proto::command::{Command, CommandDecoder};
    use od_proto::direct::{DriveStartAck, DriveStartConfig};
    use od_proto::drive_modes::PartialRect;
    use od_proto::generated::wire_constants as wire;

    let mut transfer = DirectTransfer::new();
    let mut out = [0u8; 64];
    let cfg = DriveStartConfig {
        mode: 2,
        refresh: DirectRefreshMode::Full,
        flags: (wire::DRIVE_WRITE_FLAG_COMPRESSED
            | wire::DRIVE_WRITE_FLAG_ETAG
            | wire::DRIVE_WRITE_FLAG_RECT) as u8,
        reserved: 0,
        old_etag: Some(0x1234_5678),
        rect: Some(PartialRect {
            x: 8,
            y: 16,
            w: 80,
            h: 40,
        }),
        uncompressed_size: Some(96_000),
    };
    let len = transfer.start_drive(cfg, &[0x78, 0x9c], &mut out).unwrap();
    assert_eq!(
        CommandDecoder::decode_direct(&out[..len]),
        Ok(Command::DriveWriteStart {
            config: cfg,
            initial_data: &[0x78, 0x9c],
        })
    );
    assert_eq!(
        transfer.handle_frame(&[0x00, 0x85, 2, 1, (-5i8) as u8]),
        Ok(DirectEvent::DriveStartAccepted(DriveStartAck {
            mode: 2,
            passes: 1,
            temp_c: -5,
        }))
    );

    let mut bad = DirectTransfer::new();
    let bare_cfg = DriveStartConfig {
        mode: 9,
        refresh: DirectRefreshMode::Full,
        flags: 0,
        reserved: 0,
        old_etag: None,
        rect: None,
        uncompressed_size: None,
    };
    bad.start_drive(bare_cfg, &[], &mut out).unwrap();
    assert_eq!(
        bad.handle_frame(&[0xff, 0x85, wire::OD_ERR_DRIVE_BAD_MODE as u8, 9]),
        Err(DirectError::DriveRejected {
            err: wire::OD_ERR_DRIVE_BAD_MODE as u8,
            mode: 9,
        })
    );
}
