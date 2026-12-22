use core::num::NonZeroU16;
use od_proto::command::{
    Command, CommandDecodeError, CommandDecoder, ConfigWritePayload, DirectEnd, DirectStart,
};
use od_proto::config::{FlexBuilder, FlexEnvelope};
use od_proto::config_read::{ConfigReader, ReadProgress};
use od_proto::direct::{
    DirectError, DirectRefreshMode, DirectTransfer, PartialNack, PartialStartConfig,
    TransferCapabilities, PARTIAL_FLAG_COMPRESSED,
};
use od_proto::drive_modes::{derive_primary_display_capabilities, DisplayCapabilitiesError};
use od_proto::generated::tlv_schema::DisplayConfig;
use od_proto::generated::wire_constants::{self as wire, CommandOpcode};
use od_proto::identity::{DeviceIdentity, DisplayIdentity, FirmwareTarget, IdentityTail};
use od_proto::lifecycle::{encode_lifecycle_command, LedFlashPattern, LifecycleCommand};
use od_proto::pipe::{
    PipeEvent, PipePartial, PipeRefreshMode, PipeStartConfig, PipeStartNack, PipeTransfer,
};
use od_proto::response::{
    ConfigReadChunk, EncodeError, PipeStartAck, Response, ResponseDecoder, ResponseEncoder,
    SessionPhase,
};

fn assert_encode_contract(
    expected: &[u8],
    encode: impl Fn(&mut [u8]) -> Result<usize, EncodeError>,
) {
    let mut empty = [];
    assert_eq!(encode(&mut empty), Err(EncodeError::BufferTooShort));

    if !expected.is_empty() {
        let mut short = vec![0xA5u8; expected.len() - 1];
        assert_eq!(encode(&mut short), Err(EncodeError::BufferTooShort));
        assert!(short.iter().all(|&b| b == 0xA5));
    }

    let mut exact = vec![0x00u8; expected.len()];
    assert_eq!(encode(&mut exact), Ok(expected.len()));
    assert_eq!(&exact[..], expected);

    let mut oversized = vec![0x5Au8; expected.len() + 4];
    assert_eq!(encode(&mut oversized), Ok(expected.len()));
    assert_eq!(&oversized[..expected.len()], expected);
    assert_eq!(&oversized[expected.len()..], &[0x5A; 4]);
}

#[test]
fn pipe_start_ack_partial_flags_and_negotiation_regression() {
    let cases = [
        (
            0x00u8,
            false,
            false,
            [0x00, 0x80, 0x01, 0x10, 0x04, 0xf0, 0x00, 0x00],
        ),
        (
            0x01u8,
            true,
            false,
            [0x00, 0x80, 0x01, 0x10, 0x04, 0xf0, 0x00, 0x01],
        ),
        (
            0x02u8,
            false,
            true,
            [0x00, 0x80, 0x01, 0x10, 0x04, 0xf0, 0x00, 0x02],
        ),
        (
            0x03u8,
            true,
            true,
            [0x00, 0x80, 0x01, 0x10, 0x04, 0xf0, 0x00, 0x03],
        ),
    ];

    for (resp_flags, want_sr, want_partial, expected) in cases {
        let ack = PipeStartAck {
            max_window: 16,
            max_ack_every: 4,
            max_frame: 240,
            resp_flags,
        };
        assert_encode_contract(&expected, |out| {
            ResponseEncoder::encode_pipe_start_ack(ack, out)
        });
        assert_eq!(
            ResponseDecoder::decode(
                CommandOpcode(wire::CMD_PIPE_WRITE_START as u16),
                SessionPhase::Reply,
                &expected,
            ),
            Ok(Response::Ack {
                opcode: CommandOpcode(wire::CMD_PIPE_WRITE_START as u16),
                data: &expected[2..],
            })
        );

        if want_partial {
            let mut pt = PipeTransfer::new();
            let mut start_buf = [0u8; 32];
            let cfg = PipeStartConfig {
                flags: wire::PIPE_FLAG_PARTIAL as u8,
                req_window: 16,
                req_ack_every: 4,
                client_max_frame: 240,
                total_size: 64,
                partial: Some(PipePartial {
                    old_etag: 0x1122_3344,
                    x: 8,
                    y: 0,
                    w: 16,
                    h: 16,
                }),
            };
            pt.start(cfg, &mut start_buf).unwrap();
            let event = pt.handle_frame(&expected).unwrap();
            match event {
                PipeEvent::Negotiated(neg) => {
                    assert_eq!(neg.resp_flags, resp_flags);
                    assert_ne!(
                        neg.resp_flags & wire::PIPE_RESP_FLAG_PARTIAL_ACCEPTED as u8,
                        0
                    );
                    assert_eq!(
                        (neg.resp_flags & wire::PIPE_RESP_FLAG_SELECTIVE_REPEAT as u8) != 0,
                        want_sr
                    );
                    assert_eq!(neg.effective_window, 16);
                    assert_eq!(neg.effective_ack_every, 4);
                    assert_eq!(neg.effective_max_frame, 240);
                }
                other => panic!("unexpected event: {other:?}"),
            }
            assert!(pt.can_send_new());
            let mut data_buf = [0u8; 16];
            assert!(matches!(
                pt.next_data_frame(&[0xaa, 0xbb], &mut data_buf),
                Ok((_, 5))
            ));
        }
    }

    // Reserved flag bits (0x04..=0xFF) and invalid parameters fail without mutating output.
    let mut sentinel = [0xA5u8; 10];
    for flags in 4u8..=255 {
        let ack = PipeStartAck {
            max_window: 16,
            max_ack_every: 4,
            max_frame: 240,
            resp_flags: flags,
        };
        assert_eq!(
            ResponseEncoder::encode_pipe_start_ack(ack, &mut sentinel),
            Err(EncodeError::InvalidParameter)
        );
        assert_eq!(sentinel, [0xA5u8; 10]);
    }
    let invalid_params = [
        PipeStartAck {
            max_window: 0,
            max_ack_every: 1,
            max_frame: 240,
            resp_flags: 0,
        },
        PipeStartAck {
            max_window: 33,
            max_ack_every: 1,
            max_frame: 240,
            resp_flags: 0,
        },
        PipeStartAck {
            max_window: 8,
            max_ack_every: 0,
            max_frame: 240,
            resp_flags: 0,
        },
        PipeStartAck {
            max_window: 8,
            max_ack_every: 9,
            max_frame: 240,
            resp_flags: 0,
        },
        PipeStartAck {
            max_window: 8,
            max_ack_every: 4,
            max_frame: 3,
            resp_flags: 0,
        },
        PipeStartAck {
            max_window: 8,
            max_ack_every: 4,
            max_frame: od_proto::pipe::PIPE_MAX_FRAME_IP + 1,
            resp_flags: 0,
        },
    ];
    for ack in invalid_params {
        assert_eq!(
            ResponseEncoder::encode_pipe_start_ack(ack, &mut sentinel),
            Err(EncodeError::InvalidParameter)
        );
        assert_eq!(sentinel, [0xA5u8; 10]);
    }
    // Extended IP Pipe frame size (e.g. 552 B = ~6 802.15.4 fragments) is allowed.
    let mut ip_ack_buf = [0u8; 8];
    assert_eq!(
        ResponseEncoder::encode_pipe_start_ack(
            PipeStartAck {
                max_window: 6,
                max_ack_every: 3,
                max_frame: 552,
                resp_flags: 0,
            },
            &mut ip_ack_buf,
        ),
        Ok(8)
    );
    assert_eq!(u16::from_le_bytes([ip_ack_buf[5], ip_ack_buf[6]]), 552);
}

#[test]
fn partial_start_reserved_flags_regression_and_state_preservation() {
    // Reproduced invalid frame with reserved flag bit 0x02.
    let reproduced: [u8; 19] = [
        0x00, 0x76, 0x02, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x08, 0x00, 0x01,
    ];
    assert_eq!(
        CommandDecoder::decode(&reproduced),
        Err(CommandDecodeError::InvalidPartialStart(PartialNack::Flags))
    );

    // Exhaustively test all 256 flag values in both decoder and encoder.
    let mut dt = DirectTransfer::new();
    let mut out = [0xA5u8; 32];
    for flags in 0u8..=255 {
        let mut frame = reproduced;
        frame[2] = flags;
        let cfg = PartialStartConfig {
            flags,
            old_etag: 1,
            new_etag: 2,
            x: 0,
            y: 0,
            w: 8,
            h: 1,
            is_1bpp: true,
        };
        if flags == 0 || flags == PARTIAL_FLAG_COMPRESSED {
            assert_eq!(
                CommandDecoder::decode(&frame),
                Ok(Command::PartialWriteStart {
                    config: cfg,
                    initial_stream: &[],
                })
            );
            let mut valid_dt = DirectTransfer::new();
            let mut vbuf = [0u8; 32];
            let n = valid_dt.start_partial(cfg, &[], &mut vbuf).unwrap();
            assert_eq!(&vbuf[..n], &frame);
        } else {
            assert_eq!(
                CommandDecoder::decode(&frame),
                Err(CommandDecodeError::InvalidPartialStart(PartialNack::Flags))
            );
            assert_eq!(
                dt.start_partial(cfg, &[], &mut out),
                Err(DirectError::InvalidPartial)
            );
            assert_eq!(out, [0xA5u8; 32]);
            // Sender state remains Idle (cannot encode data, no committed ETag).
            let mut dbuf = [0u8; 16];
            assert_eq!(
                dt.encode_data(&[1], &mut dbuf),
                Err(DirectError::WrongPhase)
            );
            assert_eq!(dt.committed_etag(), None);
        }
    }

    // After repeated rejections, a valid start_partial still succeeds.
    let valid_cfg = PartialStartConfig {
        flags: PARTIAL_FLAG_COMPRESSED,
        old_etag: 1,
        new_etag: 2,
        x: 0,
        y: 0,
        w: 8,
        h: 1,
        is_1bpp: true,
    };
    assert_eq!(dt.start_partial(valid_cfg, &[], &mut out), Ok(19));
    assert_eq!(
        CommandDecoder::decode(&out[..19]),
        Ok(Command::PartialWriteStart {
            config: valid_cfg,
            initial_stream: &[],
        })
    );
}

#[test]
fn command_decoder_pinned_vectors_and_negative_boundaries() {
    // 1. Simple zero-arg commands + truncation + trailing byte rejection + unknown opcodes.
    let zero_arg = [
        (&[0x00, 0x40][..], Command::ReadConfig),
        (&[0x00, 0x45][..], Command::ConfigClear),
        (&[0x00, 0x46][..], Command::ReadIdent),
        (&[0x00, 0x44][..], Command::ReadMsd),
    ];
    for (bytes, expected) in zero_arg {
        assert_eq!(CommandDecoder::decode(bytes), Ok(expected));
        assert_eq!(
            CommandDecoder::decode(&bytes[..1]),
            Err(CommandDecodeError::Truncated)
        );
        let mut with_extra = bytes.to_vec();
        with_extra.push(0x99);
        assert_eq!(
            CommandDecoder::decode(&with_extra),
            Err(CommandDecodeError::TrailingBytes)
        );
    }
    assert_eq!(
        CommandDecoder::decode(&[]),
        Err(CommandDecodeError::Truncated)
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00]),
        Err(CommandDecodeError::Truncated)
    );
    assert_eq!(
        CommandDecoder::decode(&[0x12, 0x34]),
        Err(CommandDecodeError::UnknownOpcode)
    );

    // 2. Pipe START (12B base + 24B partial): pinned BE opcode + LE body.
    let pinned_pipe_start: [u8; 12] = [
        0x00, 0x80, // CMD_PIPE_WRITE_START BE
        0x01, // PIPE_VERSION = 1
        0x01, // PIPE_FLAG_COMPRESSED
        0x10, // req_window = 16
        0x04, // req_ack_every = 4
        0xf0, 0x00, // client_max_frame = 240 LE
        0x00, 0x04, 0x00, 0x00, // total_size = 1024 LE
    ];
    let expected_cfg = PipeStartConfig {
        flags: 0x01,
        req_window: 16,
        req_ack_every: 4,
        client_max_frame: 240,
        total_size: 1024,
        partial: None,
    };
    assert_eq!(
        CommandDecoder::decode(&pinned_pipe_start),
        Ok(Command::PipeWriteStart(expected_cfg))
    );
    for len in 0..pinned_pipe_start.len() {
        assert_eq!(
            CommandDecoder::decode(&pinned_pipe_start[..len]),
            Err(CommandDecodeError::Truncated)
        );
    }
    let mut bad_pipe = pinned_pipe_start.to_vec();
    bad_pipe.push(0x00);
    assert_eq!(
        CommandDecoder::decode(&bad_pipe),
        Err(CommandDecodeError::TrailingBytes)
    );

    // Invalid Pipe START config fields.
    for &(idx, val, err) in &[
        (2usize, 0x02u8, CommandDecodeError::InvalidConfig), // version != 1
        (3, 0x80, CommandDecodeError::InvalidConfig),        // reserved flag
        (4, 0x00, CommandDecodeError::InvalidConfig),        // req_window == 0
        (4, 33, CommandDecodeError::InvalidConfig),          // req_window > 32
        (5, 0x00, CommandDecodeError::InvalidConfig),        // req_ack_every == 0
        (5, 33, CommandDecodeError::InvalidConfig),          // req_ack_every > 32
    ] {
        let mut frame = pinned_pipe_start;
        frame[idx] = val;
        assert_eq!(CommandDecoder::decode(&frame), Err(err));
    }
    let mut bad_size = pinned_pipe_start;
    bad_size[8..12].copy_from_slice(&0u32.to_le_bytes());
    assert_eq!(
        CommandDecoder::decode(&bad_size),
        Err(CommandDecodeError::InvalidConfig)
    );
    for bad_frame in [3u16, od_proto::pipe::PIPE_MAX_FRAME_IP + 1] {
        let mut frame = pinned_pipe_start;
        frame[6..8].copy_from_slice(&bad_frame.to_le_bytes());
        assert_eq!(
            CommandDecoder::decode(&frame),
            Err(CommandDecodeError::InvalidConfig)
        );
    }
    // Extended IP Pipe frame size (552 B) decodes cleanly.
    let mut ip_frame = pinned_pipe_start;
    ip_frame[6..8].copy_from_slice(&552u16.to_le_bytes());
    assert!(matches!(
        CommandDecoder::decode(&ip_frame),
        Ok(Command::PipeWriteStart(cfg)) if cfg.client_max_frame == 552
    ));

    // Partial Pipe START (24B) pinned + cross-checked against PipeTransfer::start.
    let pinned_pipe_partial: [u8; 24] = [
        0x00, 0x80, 0x01, 0x02, // opcode, v1, PIPE_FLAG_PARTIAL
        0x08, 0x02, 0x80, 0x00, // win=8, ack=2, max_frame=128 LE
        0x40, 0x00, 0x00, 0x00, // total_size=64 LE
        0x44, 0x33, 0x22, 0x11, // old_etag=0x11223344 LE
        0x08, 0x00, 0x04, 0x00, // x=8, y=4 LE
        0x10, 0x00, 0x10, 0x00, // w=16, h=16 LE
    ];
    let partial_cfg = PipeStartConfig {
        flags: wire::PIPE_FLAG_PARTIAL as u8,
        req_window: 8,
        req_ack_every: 2,
        client_max_frame: 128,
        total_size: 64,
        partial: Some(PipePartial {
            old_etag: 0x1122_3344,
            x: 8,
            y: 4,
            w: 16,
            h: 16,
        }),
    };
    assert_eq!(
        CommandDecoder::decode(&pinned_pipe_partial),
        Ok(Command::PipeWriteStart(partial_cfg))
    );
    let mut pbuf = [0u8; 32];
    let mut pt = PipeTransfer::new();
    let plen = pt.start(partial_cfg, &mut pbuf).unwrap();
    assert_eq!(&pbuf[..plen], &pinned_pipe_partial);
    for len in 12..pinned_pipe_partial.len() {
        assert_eq!(
            CommandDecoder::decode(&pinned_pipe_partial[..len]),
            Err(CommandDecodeError::Truncated)
        );
    }
    let mut bad_pp_trailing = pinned_pipe_partial.to_vec();
    bad_pp_trailing.push(0x00);
    assert_eq!(
        CommandDecoder::decode(&bad_pp_trailing),
        Err(CommandDecodeError::TrailingBytes)
    );
    let mut bad_pp_align = pinned_pipe_partial;
    bad_pp_align[16] = 0x03; // x = 3 (misaligned)
    assert_eq!(
        CommandDecoder::decode(&bad_pp_align),
        Err(CommandDecodeError::InvalidPipePartial(
            od_proto::pipe::PipeStartNack::RectInvalid
        ))
    );

    // 3. Pipe DATA & END.
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x81, 0x2a, 0xde, 0xad]),
        Ok(Command::PipeWriteData {
            seq: 0x2a,
            data: &[0xde, 0xad],
        })
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x81]),
        Err(CommandDecodeError::Truncated)
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x81, 0x2a]),
        Err(CommandDecodeError::InvalidPayload)
    );
    let mut oversized_pipe_data = vec![0x00, 0x81, 0x00];
    let max_ip_payload = (od_proto::pipe::PIPE_MAX_FRAME_IP as usize) - 3;
    oversized_pipe_data.extend_from_slice(&vec![0xee; max_ip_payload + 1]);
    assert_eq!(
        CommandDecoder::decode(&oversized_pipe_data),
        Err(CommandDecodeError::InvalidPayload)
    );

    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x82, 0x00]),
        Ok(Command::PipeWriteEnd {
            refresh: PipeRefreshMode::Full,
            new_etag: None,
        })
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x82, 0x01]),
        Ok(Command::PipeWriteEnd {
            refresh: PipeRefreshMode::Fast,
            new_etag: None,
        })
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x82, 0x02, 0x12, 0x34, 0x56, 0x78]),
        Ok(Command::PipeWriteEnd {
            refresh: PipeRefreshMode::Partial,
            new_etag: Some(0x1234_5678),
        })
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x82]),
        Err(CommandDecodeError::Truncated)
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x82, 0x03]),
        Err(CommandDecodeError::InvalidRefreshMode)
    );
    for len in [4usize, 5, 6, 8] {
        let frame = vec![0x00u8; len];
        let mut f = frame;
        f[1] = 0x82;
        assert_eq!(
            CommandDecoder::decode(&f),
            Err(CommandDecodeError::InvalidPayload)
        );
    }

    // 4. Direct START (bare + compressed), Partial START (BE), DATA, END (bare + refresh + etag).
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x70]),
        Ok(Command::DirectWriteStart(DirectStart::Bare))
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x70, 0x00, 0x01, 0x00, 0x00, 0x78, 0x9c]),
        Ok(Command::DirectWriteStart(DirectStart::Compressed {
            uncompressed_size: 256,
            initial_zlib: &[0x78, 0x9c],
        }))
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x70, 0x00, 0x00, 0x00, 0x00]),
        Err(CommandDecodeError::InvalidConfig)
    );
    for len in 3..=5 {
        assert_eq!(
            CommandDecoder::decode(&[0x00, 0x70, 0x01, 0x02, 0x03][..len]),
            Err(CommandDecodeError::Truncated)
        );
    }
    let mut lan_dstart = vec![0x00, 0x70];
    lan_dstart.extend_from_slice(&[0x01; 4092]); // == OD_LAN_MAX_PAYLOAD - 2
    assert!(matches!(
        CommandDecoder::decode(&lan_dstart),
        Ok(Command::DirectWriteStart(DirectStart::Compressed { .. }))
    ));
    let mut oversized_dstart = vec![0x00, 0x70];
    oversized_dstart.extend_from_slice(&[0x01; 4093]); // > OD_LAN_MAX_PAYLOAD - 2
    assert_eq!(
        CommandDecoder::decode(&oversized_dstart),
        Err(CommandDecodeError::InvalidPayload)
    );

    // Pinned Partial START BE vector + negative geometry/etag/truncation/oversize.
    let pinned_partial: [u8; 21] = [
        0x00, 0x76, // CMD_PARTIAL_WRITE_START BE
        0x01, // flags = COMPRESSED
        0xaa, 0xaa, 0xbb, 0xbb, // old_etag BE
        0xcc, 0xcc, 0xdd, 0xdd, // new_etag BE
        0x00, 0x10, // x = 16 BE
        0x00, 0x03, // y = 3 BE
        0x00, 0x18, // w = 24 BE
        0x00, 0x0c, // h = 12 BE
        0x11, 0x22, // initial_stream
    ];
    let p_cfg = PartialStartConfig {
        flags: 0x01,
        old_etag: 0xaaaa_bbbb,
        new_etag: 0xcccc_dddd,
        x: 16,
        y: 3,
        w: 24,
        h: 12,
        is_1bpp: true,
    };
    assert_eq!(
        CommandDecoder::decode(&pinned_partial),
        Ok(Command::PartialWriteStart {
            config: p_cfg,
            initial_stream: &[0x11, 0x22],
        })
    );
    for len in 2..19 {
        assert_eq!(
            CommandDecoder::decode(&pinned_partial[..len]),
            Err(CommandDecodeError::Truncated)
        );
    }
    let mut lan_partial = pinned_partial[..19].to_vec();
    lan_partial.extend_from_slice(&[0x00; 4075]); // payload = 17 + 4075 = 4092 == OD_LAN_MAX_PAYLOAD - 2
    assert!(matches!(
        CommandDecoder::decode(&lan_partial),
        Ok(Command::PartialWriteStart { .. })
    ));
    let mut oversized_partial = pinned_partial[..19].to_vec();
    oversized_partial.extend_from_slice(&[0x00; 4076]); // payload = 17 + 4076 = 4093 > 4092
    assert_eq!(
        CommandDecoder::decode(&oversized_partial),
        Err(CommandDecodeError::InvalidPayload)
    );
    // Invalid partial fields: old_etag=0, new_etag=0, x misaligned, w misaligned, w=0, h=0, x+w overflow, y+h overflow.
    let mut bad_p = pinned_partial;
    bad_p[3..7].copy_from_slice(&0u32.to_be_bytes());
    assert_eq!(
        CommandDecoder::decode(&bad_p),
        Err(CommandDecodeError::InvalidPartialStart(
            PartialNack::EtagMismatch
        ))
    );
    let mut bad_p = pinned_partial;
    bad_p[7..11].copy_from_slice(&0u32.to_be_bytes());
    assert_eq!(
        CommandDecoder::decode(&bad_p),
        Err(CommandDecodeError::InvalidPartialStart(
            PartialNack::EtagMismatch
        ))
    );
    let mut bad_p = pinned_partial;
    bad_p[12] = 0x09; // x = 9
    assert_eq!(
        CommandDecoder::decode(&bad_p),
        Err(CommandDecodeError::InvalidPartialStart(
            PartialNack::RectAlign
        ))
    );
    let mut bad_p = pinned_partial;
    bad_p[16] = 0x09; // w = 9
    assert_eq!(
        CommandDecoder::decode(&bad_p),
        Err(CommandDecodeError::InvalidPartialStart(
            PartialNack::RectAlign
        ))
    );
    let mut bad_p = pinned_partial;
    bad_p[15..17].copy_from_slice(&0u16.to_be_bytes()); // w = 0
    assert_eq!(
        CommandDecoder::decode(&bad_p),
        Err(CommandDecodeError::InvalidPartialStart(
            PartialNack::RectOob
        ))
    );
    let mut bad_p = pinned_partial;
    bad_p[17..19].copy_from_slice(&0u16.to_be_bytes()); // h = 0
    assert_eq!(
        CommandDecoder::decode(&bad_p),
        Err(CommandDecodeError::InvalidPartialStart(
            PartialNack::RectOob
        ))
    );
    let mut bad_p = pinned_partial;
    bad_p[11..13].copy_from_slice(&0xfff8u16.to_be_bytes()); // x + w > u16::MAX
    assert_eq!(
        CommandDecoder::decode(&bad_p),
        Err(CommandDecodeError::InvalidPartialStart(
            PartialNack::RectOob
        ))
    );
    let mut bad_p = pinned_partial;
    bad_p[13..15].copy_from_slice(&0xfff8u16.to_be_bytes()); // y + h > u16::MAX
    assert_eq!(
        CommandDecoder::decode(&bad_p),
        Err(CommandDecodeError::InvalidPartialStart(
            PartialNack::RectOob
        ))
    );

    // Direct DATA & END.
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x71, 0xfe, 0xed]),
        Ok(Command::DirectWriteData(&[0xfe, 0xed]))
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x71]),
        Err(CommandDecodeError::InvalidPayload)
    );
    let mut lan_ddata = vec![0x00, 0x71];
    lan_ddata.extend_from_slice(&[0xaa; 4092]); // max LAN direct data = 4092 (OD_LAN_MAX_PAYLOAD - 2)
    assert!(matches!(
        CommandDecoder::decode(&lan_ddata),
        Ok(Command::DirectWriteData(d)) if d.len() == 4092
    ));
    let mut oversized_ddata = vec![0x00, 0x71];
    oversized_ddata.extend_from_slice(&[0xaa; 4093]); // > OD_LAN_MAX_PAYLOAD - 2
    assert_eq!(
        CommandDecoder::decode(&oversized_ddata),
        Err(CommandDecodeError::InvalidPayload)
    );

    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x72]),
        Ok(Command::DirectWriteEnd(DirectEnd {
            refresh: DirectRefreshMode::Full,
            new_etag: None,
            bare: true,
        }))
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x72, 0x01]),
        Ok(Command::DirectWriteEnd(DirectEnd {
            refresh: DirectRefreshMode::Fast,
            new_etag: None,
            bare: false,
        }))
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x72, 0x02, 0xde, 0xad, 0xbe, 0xef]),
        Ok(Command::DirectWriteEnd(DirectEnd {
            refresh: DirectRefreshMode::Partial,
            new_etag: Some(0xdead_beef),
            bare: false,
        }))
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x72, 0x04]),
        Err(CommandDecodeError::InvalidRefreshMode)
    );
    for len in [4usize, 5, 6, 8] {
        let mut f = vec![0x00u8; len];
        f[1] = 0x72;
        assert_eq!(
            CommandDecoder::decode(&f),
            Err(CommandDecodeError::InvalidPayload)
        );
    }

    // 5. ConfigWrite & ConfigChunk.
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x41, 0x01, 0x02]),
        Ok(Command::ConfigWrite(ConfigWritePayload::Single {
            data: &[0x01, 0x02],
        }))
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x41]),
        Err(CommandDecodeError::InvalidPayload)
    );
    let mut first_chunk = vec![0x00, 0x41];
    first_chunk.extend_from_slice(&300u16.to_le_bytes());
    first_chunk.extend_from_slice(&[0xab; wire::CONFIG_CHUNK_SIZE as usize]);
    assert_eq!(
        CommandDecoder::decode(&first_chunk),
        Ok(Command::ConfigWrite(ConfigWritePayload::FirstChunk {
            total_len: 300,
            data: &[0xab; wire::CONFIG_CHUNK_SIZE as usize],
        }))
    );
    // payload len 201 (neither <= 200 nor 202) rejected.
    assert_eq!(
        CommandDecoder::decode(&first_chunk[..203]),
        Err(CommandDecodeError::InvalidPayload)
    );
    // trailing byte (> 202 payload) rejected.
    let mut first_chunk_extra = first_chunk.clone();
    first_chunk_extra.push(0xff);
    assert_eq!(
        CommandDecoder::decode(&first_chunk_extra),
        Err(CommandDecodeError::InvalidPayload)
    );
    // total_len <= CONFIG_CHUNK_SIZE in FirstChunk is invalid.
    first_chunk[2..4].copy_from_slice(&200u16.to_le_bytes());
    assert_eq!(
        CommandDecoder::decode(&first_chunk),
        Err(CommandDecodeError::InvalidPayload)
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x42, 0xcd]),
        Ok(Command::ConfigChunk(&[0xcd]))
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x42]),
        Err(CommandDecodeError::InvalidPayload)
    );
    let mut oversized_chunk = vec![0x00, 0x42];
    oversized_chunk.extend_from_slice(&[0xcd; 201]);
    assert_eq!(
        CommandDecoder::decode(&oversized_chunk),
        Err(CommandDecodeError::InvalidPayload)
    );

    // 6. Lifecycle pinned wire vectors + round-trips + invalid boundaries.
    let pattern = LedFlashPattern {
        mode_brightness: 0x22,
        color1: 0x01,
        loop1_delay_count: 3,
        inter_loop_delay1: 4,
        color2: 0x02,
        loop2_delay_count: 5,
        inter_loop_delay2: 6,
        color3: 0x03,
        loop3_delay_count: 7,
        inter_loop_delay3: 8,
        group_repeats: 2,
    };
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x0f]),
        Ok(Command::Lifecycle(LifecycleCommand::Reboot))
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x51]),
        Ok(Command::Lifecycle(LifecycleCommand::EnterDfu))
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x52]),
        Ok(Command::Lifecycle(LifecycleCommand::PowerOff))
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x53]),
        Ok(Command::Lifecycle(LifecycleCommand::DeepSleep {
            wake_seconds: None
        }))
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x53, 0x00, 0x5a]),
        Ok(Command::Lifecycle(LifecycleCommand::DeepSleep {
            wake_seconds: NonZeroU16::new(90)
        }))
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x53, 0x00, 0x00]),
        Err(CommandDecodeError::InvalidPayload)
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x53, 0x01]),
        Err(CommandDecodeError::InvalidPayload)
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x0f, 0x00]),
        Err(CommandDecodeError::InvalidPayload)
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x73, 0x01, 0x22, 1, 3, 4, 2, 5, 6, 3, 7, 8, 2, 0]),
        Ok(Command::Lifecycle(LifecycleCommand::LedActivate {
            instance: 1,
            pattern,
        }))
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x75, 0x01]),
        Ok(Command::Lifecycle(LifecycleCommand::LedStop {
            instance: 1
        }))
    );
    assert_eq!(
        CommandDecoder::decode(&[0x00, 0x77, 0x00, 0x02, 0x01, 0x01, 0x10, 0x20]),
        Ok(Command::Lifecycle(LifecycleCommand::Buzzer {
            instance: 0,
            outer_repeats: 2,
            patterns: &[1, 0x10, 0x20],
        }))
    );

    let cmds = [
        LifecycleCommand::Reboot,
        LifecycleCommand::EnterDfu,
        LifecycleCommand::PowerOff,
        LifecycleCommand::DeepSleep { wake_seconds: None },
        LifecycleCommand::DeepSleep {
            wake_seconds: NonZeroU16::new(90),
        },
        LifecycleCommand::LedActivate {
            instance: 1,
            pattern,
        },
        LifecycleCommand::LedStop { instance: 1 },
        LifecycleCommand::Buzzer {
            instance: 0,
            outer_repeats: 2,
            patterns: &[1, 0x10, 0x20],
        },
    ];
    for cmd in cmds {
        let mut lbuf = [0u8; 64];
        let n = encode_lifecycle_command(cmd, &mut lbuf).unwrap();
        assert_eq!(
            CommandDecoder::decode(&lbuf[..n]),
            Ok(Command::Lifecycle(cmd))
        );
    }
    let mut bad_led = [0u8; 15];
    let n = encode_lifecycle_command(
        LifecycleCommand::LedActivate {
            instance: 0,
            pattern,
        },
        &mut bad_led,
    )
    .unwrap();
    bad_led[n - 1] = 1;
    assert_eq!(
        CommandDecoder::decode(&bad_led[..n]),
        Err(CommandDecodeError::InvalidPayload)
    );
}

#[test]
fn response_encoder_pinned_vectors_non_mutation_and_cross_checks() {
    // 1. Generic envelopes: encode_ack, encode_nack, encode_auth_required.
    assert_encode_contract(&[0x00, 0x41], |out| {
        ResponseEncoder::encode_ack(CommandOpcode(wire::CMD_CONFIG_WRITE as u16), &[], out)
    });
    assert_encode_contract(&[0x00, 0x70, 0xab, 0xcd], |out| {
        ResponseEncoder::encode_ack(
            CommandOpcode(wire::CMD_DIRECT_WRITE_START as u16),
            &[0xab, 0xcd],
            out,
        )
    });
    assert_eq!(
        ResponseDecoder::decode(
            CommandOpcode(wire::CMD_DIRECT_WRITE_START as u16),
            SessionPhase::Reply,
            &[0x00, 0x70, 0xab, 0xcd],
        ),
        Ok(Response::Ack {
            opcode: CommandOpcode(wire::CMD_DIRECT_WRITE_START as u16),
            data: &[0xab, 0xcd],
        })
    );

    assert_encode_contract(&[0xff, 0x45], |out| {
        ResponseEncoder::encode_nack(CommandOpcode(wire::CMD_CONFIG_CLEAR as u16), &[], out)
    });
    assert_encode_contract(&[0xff, 0x70, 0xff, 0xff], |out| {
        ResponseEncoder::encode_nack(
            CommandOpcode(wire::CMD_DIRECT_WRITE_START as u16),
            &[0xff, 0xff],
            out,
        )
    });
    assert_eq!(
        ResponseDecoder::decode(
            CommandOpcode(wire::CMD_DIRECT_WRITE_START as u16),
            SessionPhase::Reply,
            &[0xff, 0x70, 0xff, 0xff],
        ),
        Ok(Response::Nack {
            opcode: CommandOpcode(wire::CMD_DIRECT_WRITE_START as u16),
            data: &[0xff, 0xff],
        })
    );

    assert_encode_contract(&[0xfe, 0x40], |out| {
        ResponseEncoder::encode_auth_required(CommandOpcode(wire::CMD_CONFIG_READ as u16), out)
    });
    assert_eq!(
        ResponseDecoder::decode(
            CommandOpcode(wire::CMD_CONFIG_READ as u16),
            SessionPhase::Reply,
            &[0xfe, 0x40],
        ),
        Ok(Response::AuthRequired {
            opcode: CommandOpcode(wire::CMD_CONFIG_READ as u16),
        })
    );

    let mut sentinel = [0xA5u8; 8];
    assert_eq!(
        ResponseEncoder::encode_ack(CommandOpcode(0x0100), &[1], &mut sentinel),
        Err(EncodeError::InvalidOpcode)
    );
    assert_eq!(sentinel, [0xA5u8; 8]);
    assert_eq!(
        ResponseEncoder::encode_nack(CommandOpcode(0x0100), &[1], &mut sentinel),
        Err(EncodeError::InvalidOpcode)
    );
    assert_eq!(sentinel, [0xA5u8; 8]);
    assert_eq!(
        ResponseEncoder::encode_auth_required(CommandOpcode(0x0100), &mut sentinel),
        Err(EncodeError::InvalidOpcode)
    );
    assert_eq!(sentinel, [0xA5u8; 8]);

    // 2. PipeStartNack (all variants), PipeDataAck, PipeEndAck, PartialStartNack (all variants), Refresh.
    let pipe_nacks = [
        (PipeStartNack::BadHeader, 1u8),
        (PipeStartNack::UnknownFlag, 2),
        (PipeStartNack::SizeMismatch, 3),
        (PipeStartNack::EtagMismatch, 5),
        (PipeStartNack::PartialUnsupported, 6),
        (PipeStartNack::RectInvalid, 7),
        (PipeStartNack::NeedsMigration, 8),
        (PipeStartNack::PanelBusy, 9),
        (PipeStartNack::Other(0x2a), 0x2a),
    ];
    for (nack, code) in pipe_nacks {
        let expected = [0xff, 0x80, code, 0x00];
        assert_encode_contract(&expected, |out| {
            ResponseEncoder::encode_pipe_start_nack(nack, out)
        });
    }

    let sack_expected = [0x00, 0x81, 0xfe, 0x78, 0x56, 0x34, 0x12];
    assert_encode_contract(&sack_expected, |out| {
        ResponseEncoder::encode_pipe_data_ack(0xfe, 0x1234_5678, out)
    });
    assert_eq!(
        ResponseDecoder::decode(
            CommandOpcode(wire::CMD_PIPE_WRITE_DATA as u16),
            SessionPhase::Reply,
            &sack_expected,
        ),
        Ok(Response::PipeDataAck {
            highest: 0xfe,
            mask: 0x1234_5678,
        })
    );

    assert_encode_contract(&[0x00, 0x82], ResponseEncoder::encode_pipe_end_ack);

    let partial_nacks = [
        (PartialNack::EtagMismatch, 1u8),
        (PartialNack::RectOob, 3),
        (PartialNack::RectAlign, 4),
        (PartialNack::Flags, 5),
        (PartialNack::Stream, 6),
        (PartialNack::Unsupported, 7),
        (PartialNack::Other(0x1f), 0x1f),
    ];
    for (nack, code) in partial_nacks {
        let expected = [0xff, 0x76, code];
        assert_encode_contract(&expected, |out| {
            ResponseEncoder::encode_partial_start_nack(nack, out)
        });
    }

    assert_encode_contract(&[0x00, 0x73], ResponseEncoder::encode_refresh_success);
    assert_eq!(
        ResponseDecoder::decode(
            CommandOpcode(wire::CMD_DIRECT_WRITE_END as u16),
            SessionPhase::Refresh,
            &[0x00, 0x73],
        ),
        Ok(Response::RefreshSuccess)
    );

    assert_encode_contract(&[0x00, 0x74], ResponseEncoder::encode_refresh_timeout);
    assert_eq!(
        ResponseDecoder::decode(
            CommandOpcode(wire::CMD_PIPE_WRITE_END as u16),
            SessionPhase::Refresh,
            &[0x00, 0x74],
        ),
        Ok(Response::RefreshTimeout)
    );

    // 3. ConfigReadChunk -> ConfigReader round-trip + invalid parameter non-mutation.
    let noconfig_expected = [0x00, 0x40, 0x00, 0x00, 0x00, 0x00];
    assert_encode_contract(&noconfig_expected, |out| {
        ResponseEncoder::encode_config_read_chunk(
            ConfigReadChunk {
                chunk_index: 0,
                total_len: Some(0),
                data: &[],
            },
            out,
        )
    });
    let mut staging = [0u8; 32];
    let mut slots = [Default::default(); 2];
    let mut reader = ConfigReader::new(&mut staging, &mut slots);
    assert_eq!(reader.push(&noconfig_expected), Ok(ReadProgress::NoConfig));

    let invalid_chunks = [
        ConfigReadChunk {
            chunk_index: 0,
            total_len: None,
            data: &[1],
        },
        ConfigReadChunk {
            chunk_index: 0,
            total_len: Some(0),
            data: &[1],
        },
        ConfigReadChunk {
            chunk_index: 0,
            total_len: Some(4),
            data: &[1, 2, 3, 4],
        },
        ConfigReadChunk {
            chunk_index: 0,
            total_len: Some(5),
            data: &[],
        },
        ConfigReadChunk {
            chunk_index: 0,
            total_len: Some(5),
            data: &[1, 2, 3, 4, 5, 6],
        },
        ConfigReadChunk {
            chunk_index: 1,
            total_len: Some(10),
            data: &[1],
        },
        ConfigReadChunk {
            chunk_index: 1,
            total_len: None,
            data: &[],
        },
    ];
    let mut chunk_sentinel = [0xA5u8; 16];
    for bad in invalid_chunks {
        assert_eq!(
            ResponseEncoder::encode_config_read_chunk(bad, &mut chunk_sentinel),
            Err(EncodeError::InvalidParameter)
        );
        assert_eq!(chunk_sentinel, [0xA5u8; 16]);
    }

    let mut raw_flex = [0u8; 16];
    let flex_bytes = FlexBuilder::new(&mut raw_flex).unwrap().finish().unwrap();
    let total_u16 = flex_bytes.len() as u16;
    let split = flex_bytes.len() - 1;
    let mut expected_c0 = vec![0x00, 0x40, 0x00, 0x00];
    expected_c0.extend_from_slice(&total_u16.to_le_bytes());
    expected_c0.extend_from_slice(&flex_bytes[..split]);
    assert_encode_contract(&expected_c0, |out| {
        ResponseEncoder::encode_config_read_chunk(
            ConfigReadChunk {
                chunk_index: 0,
                total_len: Some(total_u16),
                data: &flex_bytes[..split],
            },
            out,
        )
    });
    let mut expected_c1 = vec![0x00, 0x40, 0x01, 0x00];
    expected_c1.extend_from_slice(&flex_bytes[split..]);
    assert_encode_contract(&expected_c1, |out| {
        ResponseEncoder::encode_config_read_chunk(
            ConfigReadChunk {
                chunk_index: 1,
                total_len: None,
                data: &flex_bytes[split..],
            },
            out,
        )
    });
    let mut reader2 = ConfigReader::new(&mut staging, &mut slots);
    assert_eq!(reader2.push(&expected_c0), Ok(ReadProgress::Pending));
    assert_eq!(reader2.push(&expected_c1), Ok(ReadProgress::Complete));
    assert_eq!(reader2.completed(), Some(flex_bytes));

    // 4. DeviceIdentity encode -> decode round-trips (minimal, tail+board, tail+extra) + invalid rejection.
    let minimal_ident = DeviceIdentity::new(
        9,
        FirmwareTarget::Nrf54,
        &[DisplayIdentity {
            panel_ic_type: 0x1234,
            pixel_width: 296,
            pixel_height: 128,
            color_scheme: 2,
        }],
        None,
    )
    .unwrap();
    let minimal_expected: [u8; 12] = [
        0x00, 0x46, // RESP_ACK + CMD_READ_IDENT
        9, 2, 1, // minor=9, Nrf54=2, count=1
        0x34, 0x12, // panel_ic_type LE
        0x28, 0x01, // pixel_width=296 LE
        0x80, 0x00, // pixel_height=128 LE
        0x02, // color_scheme
    ];
    assert_encode_contract(&minimal_expected, |out| {
        ResponseEncoder::encode_read_ident(&minimal_ident, out)
    });
    let dec_min = DeviceIdentity::decode(&minimal_expected).unwrap();
    assert_eq!(dec_min.protocol_minor, 9);
    assert_eq!(dec_min.target, FirmwareTarget::Nrf54);
    assert_eq!(dec_min.displays().len(), 1);
    assert_eq!(dec_min.primary_panel(), Some((296, 128)));
    assert_eq!(dec_min.tail, None);

    let ident = DeviceIdentity::new(
        9,
        FirmwareTarget::Esp32,
        &[DisplayIdentity {
            panel_ic_type: 0x1234,
            pixel_width: 296,
            pixel_height: 128,
            color_scheme: 2,
        }],
        Some(IdentityTail {
            flags: 0x03,
            max_config: 4096,
            max_seq_steps: 128,
            escapes: 1,
            board: Some("esp32-s3_dev"),
            extra: &[],
        }),
    )
    .unwrap();
    let extended_expected: [u8; 31] = [
        0x00, 0x46, // RESP_ACK + CMD_READ_IDENT
        9, 1, 1, // minor=9, Esp32=1, count=1
        0x34, 0x12, // panel_ic_type LE
        0x28, 0x01, // pixel_width=296 LE
        0x80, 0x00, // pixel_height=128 LE
        0x02, // color_scheme
        0x03, // flags
        0x00, 0x10, // max_config=4096 LE
        0x80, 0x00, // max_seq_steps=128 LE
        0x01, // escapes
        12,   // board_len
        b'e', b's', b'p', b'3', b'2', b'-', b's', b'3', b'_', b'd', b'e', b'v',
    ];
    assert_encode_contract(&extended_expected, |out| {
        ResponseEncoder::encode_read_ident(&ident, out)
    });
    let decoded_ident = DeviceIdentity::decode(&extended_expected).unwrap();
    assert_eq!(decoded_ident.protocol_minor, 9);
    assert_eq!(decoded_ident.target, FirmwareTarget::Esp32);
    assert_eq!(decoded_ident.primary_panel(), Some((296, 128)));
    assert_eq!(
        decoded_ident.tail,
        Some(IdentityTail {
            flags: 0x03,
            max_config: 4096,
            max_seq_steps: 128,
            escapes: 1,
            board: Some("esp32-s3_dev"),
            extra: &[],
        })
    );

    // Tail without board + extra bytes (encodes board_len=0 followed by extra).
    let ident_extra = DeviceIdentity::new(
        9,
        FirmwareTarget::ThirdParty,
        &[DisplayIdentity {
            panel_ic_type: 0x0001,
            pixel_width: 800,
            pixel_height: 480,
            color_scheme: 3,
        }],
        Some(IdentityTail {
            flags: 0x00,
            max_config: 2048,
            max_seq_steps: 16,
            escapes: 0,
            board: None,
            extra: &[0xde, 0xad],
        }),
    )
    .unwrap();
    let extra_expected: [u8; 21] = [
        0x00, 0x46, // RESP_ACK + CMD_READ_IDENT
        9, 0x80, 1, // minor=9, ThirdParty=0x80, count=1
        0x01, 0x00, // panel_ic_type=1 LE
        0x20, 0x03, // pixel_width=800 LE
        0xe0, 0x01, // pixel_height=480 LE
        0x03, // color_scheme
        0x00, // flags
        0x00, 0x08, // max_config=2048 LE
        0x10, 0x00, // max_seq_steps=16 LE
        0x00, // escapes
        0x00, // board_len=0
        0xde, 0xad, // extra
    ];
    assert_encode_contract(&extra_expected, |out| {
        ResponseEncoder::encode_read_ident(&ident_extra, out)
    });
    let dec_extra = DeviceIdentity::decode(&extra_expected).unwrap();
    assert_eq!(dec_extra.target, FirmwareTarget::ThirdParty);
    assert_eq!(dec_extra.primary_panel(), Some((800, 480)));
    assert_eq!(
        dec_extra.tail,
        Some(IdentityTail {
            flags: 0x00,
            max_config: 2048,
            max_seq_steps: 16,
            escapes: 0,
            board: None,
            extra: &[0xde, 0xad],
        })
    );

    // ThirdParty + board or invalid board chars rejected without mutating out.
    let bad_ident = DeviceIdentity::new(
        9,
        FirmwareTarget::ThirdParty,
        &[DisplayIdentity {
            panel_ic_type: 1,
            pixel_width: 100,
            pixel_height: 100,
            color_scheme: 1,
        }],
        Some(IdentityTail {
            flags: 0,
            max_config: 1024,
            max_seq_steps: 8,
            escapes: 0,
            board: Some("esp32"),
            extra: &[],
        }),
    )
    .unwrap();
    let mut id_sentinel = [0xA5u8; 64];
    assert_eq!(
        ResponseEncoder::encode_read_ident(&bad_ident, &mut id_sentinel),
        Err(EncodeError::InvalidParameter)
    );
    assert_eq!(id_sentinel, [0xA5u8; 64]);
}

#[test]
fn derive_primary_display_capabilities_handles_valid_missing_and_duplicate() {
    let mut buf = [0u8; 128];
    let mut b = FlexBuilder::new(&mut buf).unwrap();
    let mut d = DisplayConfig::zeroed();
    d.set_instance_number(0);
    d.set_pixel_width(296);
    d.set_pixel_height(128);
    d.set_partial_update_support(1);
    d.set_transmission_modes(
        (wire::OD_TRANSMISSION_MODE_PIPE_WRITE | wire::OD_TRANSMISSION_MODE_STREAMING_DECOMPRESSION)
            as u8,
    );
    b.push(&d).unwrap();
    let bytes = b.finish().unwrap();
    let env = FlexEnvelope::parse(bytes).unwrap();
    let caps = derive_primary_display_capabilities(&env).unwrap().unwrap();
    assert_eq!(caps.panel, Some((296, 128)));
    assert_eq!(
        caps.transfer_caps,
        TransferCapabilities {
            supports_pipe: true,
            supports_compression: true,
            supports_partial: true,
            is_1bpp: true,
        }
    );
    assert!(!caps.drive_caps.partial_requires_full_frame());

    // PartialUpdateSupport::FullFrame (2) keeps supports_partial = true with partial_requires_full_frame = true.
    let mut ff_buf = [0u8; 128];
    let mut ffb = FlexBuilder::new(&mut ff_buf).unwrap();
    let mut ff_d = d;
    ff_d.set_partial_update_support(wire::PartialUpdateSupport::FullFrame as u8);
    ffb.push(&ff_d).unwrap();
    let ff_bytes = ffb.finish().unwrap();
    let ff_env = FlexEnvelope::parse(ff_bytes).unwrap();
    let ff_caps = derive_primary_display_capabilities(&ff_env)
        .unwrap()
        .unwrap();
    assert!(ff_caps.transfer_caps.supports_partial);
    assert!(ff_caps.drive_caps.partial_requires_full_frame());

    let mut empty_buf = [0u8; 32];
    let empty_bytes = FlexBuilder::new(&mut empty_buf).unwrap().finish().unwrap();
    let empty_env = FlexEnvelope::parse(empty_bytes).unwrap();
    assert_eq!(derive_primary_display_capabilities(&empty_env), Ok(None));

    let mut dup_buf = [0u8; 128];
    let mut db = FlexBuilder::new(&mut dup_buf).unwrap();
    db.push(&d).unwrap();
    db.push(&d).unwrap();
    let dup_bytes = db.finish().unwrap();
    let dup_env = FlexEnvelope::parse(dup_bytes).unwrap();
    assert_eq!(
        derive_primary_display_capabilities(&dup_env),
        Err(DisplayCapabilitiesError::DuplicatePrimaryDisplay)
    );
}

#[test]
fn read_ident_target_canonicalization_and_board_regression() {
    // 1. Reproduced bug: Unknown(0x80) aliases ThirdParty and previously bypassed board rejection.
    let reproduced = DeviceIdentity::new(
        9,
        FirmwareTarget::Unknown(0x80),
        &[],
        Some(IdentityTail {
            flags: 3,
            max_config: 4096,
            max_seq_steps: 128,
            escapes: 1,
            board: Some("a"),
            extra: &[],
        }),
    )
    .unwrap();
    let mut sentinel = [0xA5u8; 32];
    assert_eq!(
        ResponseEncoder::encode_read_ident(&reproduced, &mut sentinel),
        Err(EncodeError::InvalidParameter)
    );
    assert_eq!(sentinel, [0xA5u8; 32]);

    // 2. All known target wire codes wrapped in Unknown(raw) must be rejected without mutating out.
    for raw in [0x01u8, 0x02, 0x03, 0x04, 0x05, 0x06, 0x80] {
        let bare_alias = DeviceIdentity::new(9, FirmwareTarget::Unknown(raw), &[], None).unwrap();
        assert_eq!(
            ResponseEncoder::encode_read_ident(&bare_alias, &mut sentinel),
            Err(EncodeError::InvalidParameter)
        );
        assert_eq!(sentinel, [0xA5u8; 32]);

        let tail_alias = DeviceIdentity::new(
            9,
            FirmwareTarget::Unknown(raw),
            &[],
            Some(IdentityTail {
                flags: 1,
                max_config: 512,
                max_seq_steps: 4,
                escapes: 0,
                board: Some("a"),
                extra: &[],
            }),
        )
        .unwrap();
        assert_eq!(
            ResponseEncoder::encode_read_ident(&tail_alias, &mut sentinel),
            Err(EncodeError::InvalidParameter)
        );
        assert_eq!(sentinel, [0xA5u8; 32]);
    }

    // 3. Genuine unknown target (0x7F) succeeds both without a board and with a valid board.
    let unknown_bare = DeviceIdentity::new(9, FirmwareTarget::Unknown(0x7F), &[], None).unwrap();
    let unknown_bare_expected: [u8; 5] = [0x00, 0x46, 9, 0x7F, 0];
    assert_encode_contract(&unknown_bare_expected, |out| {
        ResponseEncoder::encode_read_ident(&unknown_bare, out)
    });
    let dec_ub = DeviceIdentity::decode(&unknown_bare_expected).unwrap();
    assert_eq!(dec_ub.target, FirmwareTarget::Unknown(0x7F));
    assert_eq!(dec_ub.displays().len(), 0);
    assert_eq!(dec_ub.tail, None);

    let unknown_board = DeviceIdentity::new(
        9,
        FirmwareTarget::Unknown(0x7F),
        &[],
        Some(IdentityTail {
            flags: 0x03,
            max_config: 4096,
            max_seq_steps: 128,
            escapes: 1,
            board: Some("custom-1"),
            extra: &[],
        }),
    )
    .unwrap();
    let unknown_board_expected: [u8; 20] = [
        0x00, 0x46, 9, 0x7F, 0, // header
        0x03, 0x00, 0x10, 0x80, 0x00, 0x01, // tail
        8, b'c', b'u', b's', b't', b'o', b'm', b'-', b'1', // board
    ];
    assert_encode_contract(&unknown_board_expected, |out| {
        ResponseEncoder::encode_read_ident(&unknown_board, out)
    });
    let dec_uboard = DeviceIdentity::decode(&unknown_board_expected).unwrap();
    assert_eq!(dec_uboard.target, FirmwareTarget::Unknown(0x7F));
    assert_eq!(
        dec_uboard.tail,
        Some(IdentityTail {
            flags: 0x03,
            max_config: 4096,
            max_seq_steps: 128,
            escapes: 1,
            board: Some("custom-1"),
            extra: &[],
        })
    );

    // 4. ThirdParty rejects any board name without mutation, and accepts board: None.
    let tp_with_board = DeviceIdentity::new(
        9,
        FirmwareTarget::ThirdParty,
        &[],
        Some(IdentityTail {
            flags: 3,
            max_config: 4096,
            max_seq_steps: 128,
            escapes: 1,
            board: Some("a"),
            extra: &[],
        }),
    )
    .unwrap();
    assert_eq!(
        ResponseEncoder::encode_read_ident(&tp_with_board, &mut sentinel),
        Err(EncodeError::InvalidParameter)
    );
    assert_eq!(sentinel, [0xA5u8; 32]);

    let tp_no_board = DeviceIdentity::new(
        9,
        FirmwareTarget::ThirdParty,
        &[],
        Some(IdentityTail {
            flags: 3,
            max_config: 4096,
            max_seq_steps: 128,
            escapes: 1,
            board: None,
            extra: &[],
        }),
    )
    .unwrap();
    let tp_expected: [u8; 11] = [
        0x00, 0x46, 9, 0x80, 0, // header
        0x03, 0x00, 0x10, 0x80, 0x00, 0x01, // tail
    ];
    assert_encode_contract(&tp_expected, |out| {
        ResponseEncoder::encode_read_ident(&tp_no_board, out)
    });
    let dec_tp = DeviceIdentity::decode(&tp_expected).unwrap();
    assert_eq!(dec_tp.target, FirmwareTarget::ThirdParty);
    assert_eq!(
        dec_tp.tail,
        Some(IdentityTail {
            flags: 3,
            max_config: 4096,
            max_seq_steps: 128,
            escapes: 1,
            board: None,
            extra: &[],
        })
    );
}
