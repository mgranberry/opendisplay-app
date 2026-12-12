use od_proto::direct::{
    DirectError, DirectEvent, DirectRefreshMode, DirectSecurity, PartialStartConfig,
    TransferCapabilities, TransferRoute,
};
use od_proto::direct_session::{DirectSessionError, DirectSessionEvent, DirectStart};
use od_proto::generated::wire_constants as wire;
use od_proto::session::{Outcome, PollResult, Session, TransportEvent};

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
    let starts: [(DirectStart<'_>, &[u8]); 3] = [
        (DirectStart::Uncompressed, &[0x00, 0x70]),
        (
            DirectStart::Compressed {
                uncompressed_size: 8,
                initial_zlib: &[0x78, 0x01],
            },
            &[0x00, 0x70, 8, 0, 0, 0, 0x78, 0x01],
        ),
        (
            DirectStart::Partial {
                config: partial,
                initial_stream: &[0xaa],
                panel_width: 8,
                panel_height: 1,
            },
            &[
                0x00, 0x76, 1, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 0, 0, 8, 0, 1, 0xaa,
            ],
        ),
    ];
    for (start, expected) in starts {
        let mut tx = [0xa5; 32];
        let mut reply = [0; 16];
        let mut scratch = [0xa5; 32];
        let mut session = Session::new(&mut tx, &mut reply);
        assert!(matches!(
            session.start_direct(
                start,
                DirectSecurity::Plaintext,
                capabilities(true),
                &mut scratch[..expected.len() - 1],
                0,
                100
            ),
            Err(DirectSessionError::Direct(DirectError::BufferTooShort))
        ));
        assert_eq!(scratch, [0xa5; 32]);
        let mut direct = session
            .start_direct(
                start,
                DirectSecurity::Plaintext,
                capabilities(true),
                &mut scratch[..expected.len()],
                0,
                100,
            )
            .unwrap();
        assert!(matches!(direct.poll(0), PollResult::Transmit { frame, .. } if frame == expected));
    }
}

#[test]
fn compressed_refusal_rewinds_source_downgrades_and_completes_uncompressed() {
    for refusal in [[0xff, 0xff], [0xff, wire::CMD_DIRECT_WRITE_START as u8]] {
        let mut tx = [0; 232];
        let mut reply = [0; 16];
        let mut scratch = [0; 232];
        let source = *b"raw frame";
        let mut cursor = source.len();
        let mut session = Session::new(&mut tx, &mut reply);
        let mut direct = session
            .start_direct(
                DirectStart::Compressed {
                    uncompressed_size: source.len() as u32,
                    initial_zlib: &[0x78, 0x01],
                },
                DirectSecurity::Plaintext,
                capabilities(true),
                &mut scratch,
                0,
                100,
            )
            .unwrap();
        let operation = direct.operation();
        assert!(matches!(
            direct.poll(0),
            PollResult::Transmit {
                frame: [0, 0x70, ..],
                ..
            }
        ));
        direct.on_event(operation, 0, TransportEvent::Sent).unwrap();
        assert_eq!(
            direct
                .on_event(operation, 1, TransportEvent::Notification(&refusal))
                .unwrap(),
            DirectSessionEvent::CompressionRefused {
                route: TransferRoute::DirectUncompressed
            }
        );
        assert!(!direct.capabilities().supports_compression);

        // The source is external: the caller explicitly rewinds it before retrying.
        assert_eq!(cursor, source.len());
        cursor = 0;
        assert_eq!(&source[cursor..], b"raw frame");
        direct.restart_uncompressed(2, &mut scratch).unwrap();
        assert!(matches!(
            direct.poll(2),
            PollResult::Transmit {
                frame: [0, 0x70],
                ..
            }
        ));
        direct.on_event(operation, 2, TransportEvent::Sent).unwrap();
        direct
            .on_event(
                operation,
                3,
                TransportEvent::Notification(&[0, wire::CMD_DIRECT_WRITE_START as u8]),
            )
            .unwrap();

        direct
            .queue_data(4, &source[cursor..], &mut scratch)
            .unwrap();
        assert!(matches!(
            direct.poll(4),
            PollResult::Transmit {
                frame: [0, 0x71, b'r', b'a', b'w', ..],
                ..
            }
        ));
        direct.on_event(operation, 4, TransportEvent::Sent).unwrap();
        direct
            .on_event(
                operation,
                5,
                TransportEvent::Notification(&[0, wire::CMD_DIRECT_WRITE_DATA as u8]),
            )
            .unwrap();

        direct.queue_end(6, None, None, &mut scratch).unwrap();
        assert!(matches!(
            direct.poll(6),
            PollResult::Transmit {
                frame: [0, 0x72],
                ..
            }
        ));
        direct.on_event(operation, 6, TransportEvent::Sent).unwrap();
        assert_eq!(
            direct
                .on_event(
                    operation,
                    7,
                    TransportEvent::Notification(&[0, wire::RESP_DIRECT_WRITE_END_ACK as u8]),
                )
                .unwrap(),
            DirectSessionEvent::Direct(DirectEvent::EndAcked)
        );
        assert_eq!(
            direct
                .on_event(
                    operation,
                    8,
                    TransportEvent::Notification(&[
                        wire::RESP_ACK as u8,
                        wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
                    ]),
                )
                .unwrap(),
            DirectSessionEvent::Direct(DirectEvent::Complete { new_etag: None })
        );
        assert_eq!(
            direct.poll(8),
            PollResult::Complete {
                operation,
                outcome: Outcome::Finished,
            }
        );
        assert!(matches!(
            direct.restart_uncompressed(9, &mut scratch),
            Err(DirectSessionError::ReplayNotRequired)
        ));
    }
}

#[test]
fn migration_busy_and_claim_mode_are_not_compression_downgrades() {
    for reason in [
        wire::OD_ERR_NEEDS_MIGRATION as u8,
        wire::OD_ERR_PANEL_BUSY as u8,
        wire::OD_GATE_CLAIM_MODE as u8,
    ] {
        let mut transfer = od_proto::direct::DirectTransfer::new();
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
fn migration_busy_and_claim_nacks_through_session_keep_compression_capability() {
    for reason in [
        wire::OD_ERR_NEEDS_MIGRATION as u8,
        wire::OD_ERR_PANEL_BUSY as u8,
        wire::OD_GATE_CLAIM_MODE as u8,
    ] {
        let mut tx = [0; 64];
        let mut reply = [0; 16];
        let mut scratch = [0; 64];
        let mut session = Session::new(&mut tx, &mut reply);
        let mut direct = session
            .start_direct(
                DirectStart::Compressed {
                    uncompressed_size: 8,
                    initial_zlib: &[0x78, 0x01],
                },
                DirectSecurity::Plaintext,
                capabilities(true),
                &mut scratch,
                0,
                100,
            )
            .unwrap();
        let operation = direct.operation();
        direct.poll(0);
        direct.on_event(operation, 0, TransportEvent::Sent).unwrap();
        let nack = [
            wire::RESP_NACK as u8,
            wire::CMD_DIRECT_WRITE_START as u8,
            reason,
            0,
        ];
        assert_eq!(
            direct.on_event(operation, 1, TransportEvent::Notification(&nack)),
            Err(DirectSessionError::Direct(DirectError::StartRejected))
        );
        assert!(direct.capabilities().supports_compression);
        assert!(matches!(
            direct.restart_uncompressed(2, &mut scratch),
            Err(DirectSessionError::ReplayNotRequired)
        ));
    }
}

#[test]
fn legacy_ff_ff_before_sent_or_after_start_ack_is_not_a_compression_downgrade() {
    let mut tx = [0; 64];
    let mut reply = [0; 16];
    let mut scratch = [0; 64];
    let mut session = Session::new(&mut tx, &mut reply);
    let mut direct = session
        .start_direct(
            DirectStart::Compressed {
                uncompressed_size: 8,
                initial_zlib: &[0x78, 0x01],
            },
            DirectSecurity::Plaintext,
            capabilities(true),
            &mut scratch,
            0,
            100,
        )
        .unwrap();
    let operation = direct.operation();
    assert_eq!(
        direct.on_event(
            operation,
            0,
            TransportEvent::Notification(&[wire::RESP_NACK as u8, wire::RESP_NACK as u8]),
        ),
        Ok(DirectSessionEvent::Ignored)
    );
    direct.poll(0);
    direct.on_event(operation, 0, TransportEvent::Sent).unwrap();
    direct
        .on_event(
            operation,
            1,
            TransportEvent::Notification(&[0, wire::CMD_DIRECT_WRITE_START as u8]),
        )
        .unwrap();
    assert_eq!(
        direct.on_event(
            operation,
            2,
            TransportEvent::Notification(&[wire::RESP_NACK as u8, wire::RESP_NACK as u8]),
        ),
        Ok(DirectSessionEvent::Rejected(
            od_proto::response::DecodeError::UnexpectedResponse
        ))
    );
    assert!(direct.capabilities().supports_compression);
}

#[test]
fn direct_session_enforces_transport_chunk_limit_and_preflights_capacity() {
    let mut tx = [0; 232];
    let mut reply = [0; 16];
    let mut scratch = [0; 232];
    let mut session = Session::new(&mut tx, &mut reply);
    let mut direct = session
        .start_direct(
            DirectStart::Uncompressed,
            DirectSecurity::Encrypted,
            capabilities(false),
            &mut scratch,
            0,
            100,
        )
        .unwrap();
    let operation = direct.operation();
    direct.poll(0);
    direct.on_event(operation, 0, TransportEvent::Sent).unwrap();
    direct
        .on_event(
            operation,
            1,
            TransportEvent::Notification(&[0, wire::CMD_DIRECT_WRITE_START as u8]),
        )
        .unwrap();
    let payload = [0x55; 155];
    assert_eq!(
        direct.queue_data(2, &payload, &mut scratch),
        Err(DirectSessionError::Direct(DirectError::DataTooLarge))
    );
    let max_payload = [0x66; 154];
    direct.queue_data(2, &max_payload, &mut scratch).unwrap();
    assert!(matches!(
        direct.poll(2),
        PollResult::Transmit { frame, .. } if frame.len() == 156
    ));
}

#[test]
fn encrypted_start_must_fit_the_smaller_plaintext_budget() {
    let mut tx = [0; 232];
    let mut reply = [0; 16];
    let mut scratch = [0; 232];
    let mut session = Session::new(&mut tx, &mut reply);
    assert!(matches!(
        session.start_direct(
            DirectStart::Compressed {
                uncompressed_size: 64,
                initial_zlib: &[0; 151],
            },
            DirectSecurity::Encrypted,
            capabilities(true),
            &mut scratch,
            0,
            100,
        ),
        Err(DirectSessionError::Direct(DirectError::StartTooLarge))
    ));
}

#[test]
fn partial_route_validates_panel_and_etags_before_start() {
    let mut tx = [0; 32];
    let mut reply = [0; 8];
    let mut scratch = [0; 64];
    let mut session = Session::new(&mut tx, &mut reply);
    let config = od_proto::direct::PartialStartConfig {
        flags: 0,
        old_etag: 1,
        new_etag: 2,
        x: 8,
        y: 4,
        w: 8,
        h: 4,
        is_1bpp: true,
    };
    assert!(matches!(
        session.start_direct(
            DirectStart::Partial {
                config,
                initial_stream: &[],
                panel_width: 15,
                panel_height: 8,
            },
            DirectSecurity::Plaintext,
            capabilities(false),
            &mut scratch,
            0,
            100,
        ),
        Err(DirectSessionError::Direct(DirectError::InvalidPartial))
    ));
}

#[test]
fn bare_end_signature_is_available_alongside_refresh_and_etag_form() {
    let mut transfer = od_proto::direct::DirectTransfer::new();
    let mut out = [0; 16];
    transfer.start_direct(None, &[], &mut out).unwrap();
    transfer.handle_frame(&[0, 0x70]).unwrap();
    assert_eq!(
        transfer.encode_end(DirectRefreshMode::Fast, Some(0x1234_5678), &mut out),
        Ok(7)
    );
    assert_eq!(&out[..7], &[0, 0x72, 1, 0x12, 0x34, 0x56, 0x78]);
}
