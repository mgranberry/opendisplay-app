use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

use od_proto::compress::{RawDeflateDecoder, RawDeflateProgress, RawDeflateStatus};
use od_proto::config::{
    encode_config, CalibrationRecordEntry, ConfigError, ConfigWriter, FlexBuilder, FlexEnvelope,
};
use od_proto::config_read::{
    ChunkSlot, ConfigReader, ConfigReaderState, ConfigReaderStorage, ReadError, ReadProgress,
};
use od_proto::direct::{
    DirectRefreshMode, DirectSecurity, DriveStartConfig, PartialNack, TransferCapabilities,
    TransferRoute, PARTIAL_FLAG_COMPRESSED,
};
use od_proto::direct_receiver::{
    DirectInflater, DirectReceiveError, DirectReceiveEvent, DirectReceiveMode, DirectReceivePhase,
    DirectReceiveReject, DirectReceiver, DirectReceiverConfig, InflateError, NoInflater,
};
use od_proto::drive_modes::sequence::{
    compute_plane_bytes, is_differential_two_plane, stored_mode_sequence, summarize_sequence,
    FillBpp, FillSpec, FlexSeqCursor, FlexSeqError, FlexSeqStep, SequenceSummary, SetPinState,
    SubstItem, WindowGeometry, WindowGeometrySelector, WindowItem, DRIVE_SEQ_MAX_PAIRS,
    DRIVE_SEQ_SCRATCH_LEN, SUBST_LUT_VCOM_OFFSET,
};
use od_proto::drive_modes::{
    ConfiguredDriveMode, DriveModeCapabilities, DriveModeError, DriveModeKind,
    FastStreamRequirement, InvalidationReason, ModeResolveError, PartialRect, PartialState,
    RectangleModeSupport, RectanglePlanError,
};
use od_proto::generated::tlv_schema::{DisplayCalibration, DisplayConfig, DisplayMode};
use od_proto::generated::wire_constants as wire;
use od_proto::image_upload::{
    EarlyBufferPushError, EarlyNotificationBuffer, ImageUpload, ImageUploadContext,
    ImageUploadError, ImageUploadInitError, ImageUploadRequest, NonSeekableUploadGenerator,
    NotificationGate, PhaseTimerEffect, RandomAccessBytes, RandomAccessSourceState,
    RandomAccessUploadSource, SequentialUploadSource, SliceUploadSource, UploadPoll, UploadSource,
    UploadSourceError, UploadTimeoutKind, UploadTimers, UploadWait,
};
use od_proto::inflate::BoundedZlibInflater;
use od_proto::pipe::PipeStartNack;
use od_proto::pipe_receiver::{
    PipeLimits, PipeReceiveError, PipeReceiveEvent, PipeReceiveReject, PipeReceiver,
    PipeReceiverConfig,
};
use od_proto::pipe_sender::PullChunk;
use od_proto::response::ResponseEncoder;
use od_proto::sack::SackWindow;
use od_proto::upload_policy::{CompressionPolicy, UpdateKind, UploadBaseline, UploadEncoding};

fn block_on<F: Future>(fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    loop {
        if let Poll::Ready(val) = fut.as_mut().poll(&mut cx) {
            return val;
        }
    }
}

#[test]
fn drive_sequence_cursor_geometry_subst_fill_and_error_arms_exhaustive() {
    let rect = PartialRect {
        x: 16,
        y: 32,
        w: 80,
        h: 48,
    };
    let (dw, dh) = (800u16, 480u16);

    // 1. WindowGeometry::eval & WindowItem::eval across all 8 selectors, div8, mirror, and hi_byte.
    let expected_raw = [
        (WindowGeometrySelector::RectX, 16u16, 800 - 1 - 16),
        (WindowGeometrySelector::RectXEnd, 95u16, 800 - 1 - 95),
        (WindowGeometrySelector::RectY, 32u16, 480 - 1 - 32),
        (WindowGeometrySelector::RectYEnd, 79u16, 480 - 1 - 79),
        (WindowGeometrySelector::DisplayWidthMinus1, 799u16, 0),
        (WindowGeometrySelector::DisplayHeightMinus1, 479u16, 0),
        (WindowGeometrySelector::RectWidth, 80u16, 480 - 1 - 80),
        (WindowGeometrySelector::RectHeight, 48u16, 480 - 1 - 48),
    ];
    for (selector, normal, mirrored) in expected_raw {
        let lo = WindowItem::Geometry(WindowGeometry {
            selector,
            div8: false,
            mirror: false,
            hi_byte: false,
        })
        .eval(dw, dh, rect);
        let hi = WindowItem::Geometry(WindowGeometry {
            selector,
            div8: false,
            mirror: false,
            hi_byte: true,
        })
        .eval(dw, dh, rect);
        assert_eq!(u16::from_le_bytes([lo, hi]), normal);

        let div8_lo = WindowGeometry {
            selector,
            div8: true,
            mirror: false,
            hi_byte: false,
        }
        .eval(dw, dh, rect);
        assert_eq!(div8_lo, ((normal >> 3) & 0xFF) as u8);

        let mir_lo = WindowGeometry {
            selector,
            div8: false,
            mirror: true,
            hi_byte: false,
        }
        .eval(dw, dh, rect);
        let mir_hi = WindowGeometry {
            selector,
            div8: false,
            mirror: true,
            hi_byte: true,
        }
        .eval(dw, dh, rect);
        assert_eq!(u16::from_le_bytes([mir_lo, mir_hi]), mirrored);
    }
    assert_eq!(WindowItem::Literal(0x4E).eval(dw, dh, rect), 0x4E);

    // 2. FillSpec::byte_count across 1/2/4 bpp, full-display vs window, and odd widths.
    let odd_rect = PartialRect {
        x: 0,
        y: 0,
        w: 9,
        h: 3,
    };
    assert_eq!(
        FillSpec {
            command: 0x24,
            fill_byte: 0xFF,
            bpp: FillBpp::Bpp1,
            use_window: true,
        }
        .byte_count(17, 5, odd_rect),
        Some(2 * 3)
    );
    assert_eq!(
        FillSpec {
            command: 0x24,
            fill_byte: 0x00,
            bpp: FillBpp::Bpp2,
            use_window: false,
        }
        .byte_count(9, 4, odd_rect),
        Some(3 * 4)
    );
    assert_eq!(
        FillSpec {
            command: 0x24,
            fill_byte: 0x11,
            bpp: FillBpp::Bpp4,
            use_window: true,
        }
        .byte_count(17, 5, odd_rect),
        Some(5 * 3)
    );

    // 3. Valid multi-step sequence exercising every single FlexSeqStep variant + End termination.
    let mut seq = Vec::new();
    // Command (cmd=0x12, data=[0xAA, 0xBB])
    seq.extend_from_slice(&[3, 0x12, 0xAA, 0xBB]);
    // Busy
    seq.extend_from_slice(&[0, wire::DriveSeqEscape::Busy as u8]);
    // Subst (3 pairs: Literal(0x3C), Temperature, Lut(0xFF -> VCOM 5), plus Lut(0x02))
    seq.extend_from_slice(&[
        0,
        wire::DriveSeqEscape::Subst as u8,
        4,
        0,
        0x3C,
        1,
        0x00,
        0xFF,
        0xFF,
        0xFF,
        0x02,
    ]);
    // Window (3 pairs: Literal(0x44), Geometry RectX div8, Geometry DisplayWidthMinus1 hi_byte)
    seq.extend_from_slice(&[
        0,
        wire::DriveSeqEscape::Window as u8,
        3,
        0,
        0x44,
        1,
        0x08, // RectX | div8
        1,
        0x04 | 0x20, // DisplayWidthMinus1 | hi_byte
    ]);
    // Image & ImageSlice
    seq.extend_from_slice(&[0, wire::DriveSeqEscape::Image as u8]);
    seq.extend_from_slice(&[0, wire::DriveSeqEscape::ImageSlice as u8, 1, 2]);
    // Lut & LutSlice
    seq.extend_from_slice(&[0, wire::DriveSeqEscape::Lut as u8]);
    seq.extend_from_slice(&[
        0,
        wire::DriveSeqEscape::LutSlice as u8,
        0x10,
        0x00,
        0x40,
        0x01,
    ]);
    // DelayMs(0x0234)
    seq.extend_from_slice(&[0, wire::DriveSeqEscape::Delay as u8, 0x34, 0x02]);
    // SetPin Low, High, HighZ
    seq.extend_from_slice(&[0, wire::DriveSeqEscape::SetPin as u8, 1, 0]);
    seq.extend_from_slice(&[0, wire::DriveSeqEscape::SetPin as u8, 2, 1]);
    seq.extend_from_slice(&[0, wire::DriveSeqEscape::SetPin as u8, 3, 2]);
    // CsSelect(0) and CsSelect(1)
    seq.extend_from_slice(&[0, wire::DriveSeqEscape::CsSelect as u8, 0]);
    seq.extend_from_slice(&[0, wire::DriveSeqEscape::CsSelect as u8, 1]);
    // ReadScratch(Aux1=0, len=4) and WriteScratch(cmd=0x2C, offset=2, len=14)
    seq.extend_from_slice(&[
        0,
        wire::DriveSeqEscape::ReadScratch as u8,
        wire::DriveSeqPinRef::Aux1 as u8,
        4,
    ]);
    seq.extend_from_slice(&[0, wire::DriveSeqEscape::WriteScratch as u8, 0x2C, 2, 14]);
    // Fill Bpp1, Bpp2, Bpp4+window
    seq.extend_from_slice(&[0, wire::DriveSeqEscape::Fill as u8, 0x24, 0xFF, 0x00]);
    seq.extend_from_slice(&[0, wire::DriveSeqEscape::Fill as u8, 0x24, 0xAA, 0x01]);
    seq.extend_from_slice(&[0, wire::DriveSeqEscape::Fill as u8, 0x26, 0x11, 0x82]);
    // End escape followed by trailing bytes that must be skipped once End jumps to end-of-slice.
    seq.extend_from_slice(&[0, wire::DriveSeqEscape::End as u8, 0xFF, 0xFF]);

    let summary = summarize_sequence(&seq).unwrap();
    assert_eq!(
        summary,
        SequenceSummary {
            image_count: 2,
            has_window: true,
        }
    );

    let clamped = FlexSeqCursor::new_at(&seq, seq.len() + 99);
    assert_eq!(clamped.position(), seq.len());
    assert!(clamped.remaining().is_empty());

    let mut cur = FlexSeqCursor::new_at(&seq, 0);
    assert_eq!(cur.remaining().len(), seq.len());

    assert_eq!(
        cur.next_step(),
        Ok(Some(FlexSeqStep::Command {
            cmd: 0x12,
            data: &[0xAA, 0xBB]
        }))
    );
    assert_eq!(cur.next_step(), Ok(Some(FlexSeqStep::Busy)));

    let Ok(Some(FlexSeqStep::Subst(subst))) = cur.next_step() else {
        panic!("expected Subst");
    };
    assert_eq!(subst.len(), 4);
    assert!(!subst.is_empty());
    assert_eq!(subst.get(0), Some(SubstItem::Literal(0x3C)));
    assert_eq!(subst.get(1), Some(SubstItem::Temperature));
    assert_eq!(
        subst.get(2),
        Some(SubstItem::LutByte(SUBST_LUT_VCOM_OFFSET))
    );
    assert_eq!(subst.get(3), Some(SubstItem::LutByte(2)));
    assert_eq!(subst.get(4), None);

    let Ok(Some(FlexSeqStep::Window(win))) = cur.next_step() else {
        panic!("expected Window");
    };
    assert_eq!(win.len(), 3);
    assert!(!win.is_empty());
    assert_eq!(win.eval(0, dw, dh, rect), Some(0x44));
    assert_eq!(win.eval(1, dw, dh, rect), Some(2)); // 16 >> 3
    assert_eq!(win.eval(2, dw, dh, rect), Some((799 >> 8) as u8));
    assert_eq!(win.eval(3, dw, dh, rect), None);

    assert_eq!(cur.next_step(), Ok(Some(FlexSeqStep::Image)));
    assert_eq!(
        cur.next_step(),
        Ok(Some(FlexSeqStep::ImageSlice {
            slice: 1,
            slice_of: 2
        }))
    );
    assert_eq!(cur.next_step(), Ok(Some(FlexSeqStep::Lut)));
    assert_eq!(
        cur.next_step(),
        Ok(Some(FlexSeqStep::LutSlice {
            offset: 0x0010,
            length: 0x0140
        }))
    );
    assert_eq!(cur.next_step(), Ok(Some(FlexSeqStep::DelayMs(0x0234))));
    assert_eq!(
        cur.next_step(),
        Ok(Some(FlexSeqStep::SetPin {
            pin_id: 1,
            state: SetPinState::Low
        }))
    );
    assert_eq!(
        cur.next_step(),
        Ok(Some(FlexSeqStep::SetPin {
            pin_id: 2,
            state: SetPinState::High
        }))
    );
    assert_eq!(
        cur.next_step(),
        Ok(Some(FlexSeqStep::SetPin {
            pin_id: 3,
            state: SetPinState::HighZ
        }))
    );
    assert_eq!(cur.next_step(), Ok(Some(FlexSeqStep::CsSelect(0))));
    assert_eq!(cur.next_step(), Ok(Some(FlexSeqStep::CsSelect(1))));
    assert_eq!(
        cur.next_step(),
        Ok(Some(FlexSeqStep::ReadScratch {
            pin_ref: wire::DriveSeqPinRef::Aux1,
            length: 4
        }))
    );
    assert_eq!(
        cur.next_step(),
        Ok(Some(FlexSeqStep::WriteScratch {
            command: 0x2C,
            offset: 2,
            length: 14
        }))
    );
    assert_eq!(
        cur.next_step(),
        Ok(Some(FlexSeqStep::Fill(FillSpec {
            command: 0x24,
            fill_byte: 0xFF,
            bpp: FillBpp::Bpp1,
            use_window: false
        })))
    );
    assert_eq!(
        cur.next_step(),
        Ok(Some(FlexSeqStep::Fill(FillSpec {
            command: 0x24,
            fill_byte: 0xAA,
            bpp: FillBpp::Bpp2,
            use_window: false
        })))
    );
    assert_eq!(
        cur.next_step(),
        Ok(Some(FlexSeqStep::Fill(FillSpec {
            command: 0x26,
            fill_byte: 0x11,
            bpp: FillBpp::Bpp4,
            use_window: true
        })))
    );
    assert_eq!(cur.next_step(), Ok(None));
    assert_eq!(cur.position(), seq.len());

    // 4. Negative cursor rejection arms (every error preserves cursor.position() == 0!).
    let mut over_subst = vec![
        0,
        wire::DriveSeqEscape::Subst as u8,
        (DRIVE_SEQ_MAX_PAIRS + 1) as u8,
    ];
    over_subst.resize(3 + (DRIVE_SEQ_MAX_PAIRS + 1) * 2, 0);
    let mut over_win = vec![
        0,
        wire::DriveSeqEscape::Window as u8,
        (DRIVE_SEQ_MAX_PAIRS + 1) as u8,
    ];
    over_win.resize(3 + (DRIVE_SEQ_MAX_PAIRS + 1) * 2, 0);

    let invalid_cases: &[&[u8]] = &[
        &[3, 0x12, 0xAA], // truncated normal command
        &[0],             // lone escape prefix
        &[0, wire::DriveSeqEscape::Subst as u8],
        &[0, wire::DriveSeqEscape::Subst as u8, 0],
        &over_subst,
        &[0, wire::DriveSeqEscape::Subst as u8, 1, 0], // truncated pair
        &[0, wire::DriveSeqEscape::Subst as u8, 1, 2, 0x00], // invalid subst kind 2
        &[0, wire::DriveSeqEscape::Delay as u8, 0x01],
        &[0, wire::DriveSeqEscape::SetPin as u8, 1],
        &[0, wire::DriveSeqEscape::SetPin as u8, 1, 3], // invalid pin state 3
        &[0, wire::DriveSeqEscape::ImageSlice as u8, 0],
        &[0, wire::DriveSeqEscape::ImageSlice as u8, 0, 0], // slice_of == 0
        &[0, wire::DriveSeqEscape::ImageSlice as u8, 2, 2], // slice >= slice_of
        &[0, wire::DriveSeqEscape::CsSelect as u8],
        &[0, wire::DriveSeqEscape::CsSelect as u8, 2], // select > 1
        &[0, wire::DriveSeqEscape::ReadScratch as u8, 1],
        &[0, wire::DriveSeqEscape::ReadScratch as u8, 0xFE, 1], // invalid DriveSeqPinRef
        &[
            0,
            wire::DriveSeqEscape::ReadScratch as u8,
            wire::DriveSeqPinRef::Aux1 as u8,
            0,
        ],
        &[
            0,
            wire::DriveSeqEscape::ReadScratch as u8,
            wire::DriveSeqPinRef::Aux1 as u8,
            (DRIVE_SEQ_SCRATCH_LEN + 1) as u8,
        ],
        &[0, wire::DriveSeqEscape::WriteScratch as u8, 0x2C, 0],
        &[
            0,
            wire::DriveSeqEscape::WriteScratch as u8,
            0x2C,
            10,
            7, // 10 + 7 > 16
        ],
        &[0, wire::DriveSeqEscape::LutSlice as u8, 0, 0, 1],
        &[0, wire::DriveSeqEscape::Window as u8],
        &[0, wire::DriveSeqEscape::Window as u8, 0],
        &over_win,
        &[0, wire::DriveSeqEscape::Window as u8, 1, 0], // truncated pair
        &[0, wire::DriveSeqEscape::Window as u8, 1, 2, 0], // invalid window kind 2
        &[0, wire::DriveSeqEscape::Window as u8, 1, 1, 0x40], // reserved window bit
        &[0, wire::DriveSeqEscape::Window as u8, 1, 1, 0x16], // mirror forbidden on RectWidth (6)
        &[0, wire::DriveSeqEscape::Window as u8, 1, 1, 0x17], // mirror forbidden on RectHeight (7)
        &[0, wire::DriveSeqEscape::Fill as u8, 0x24, 0xFF],
        &[0, wire::DriveSeqEscape::Fill as u8, 0x24, 0xFF, 0x04], // reserved fill bit
        &[0, wire::DriveSeqEscape::Fill as u8, 0x24, 0xFF, 0x03], // invalid fill bpp 3
    ];
    for &bad in invalid_cases {
        let mut c = FlexSeqCursor::new(bad);
        assert_eq!(
            c.next_step(),
            Err(FlexSeqError::InvalidSequence),
            "case {bad:?}"
        );
        assert_eq!(c.position(), 0);
        assert_eq!(summarize_sequence(bad), Err(FlexSeqError::InvalidSequence));
    }

    let mut unk = FlexSeqCursor::new(&[0, 0x7F, 0, 0]);
    assert_eq!(unk.next_step(), Err(FlexSeqError::UnknownEscape(0x7F)));
    assert_eq!(unk.position(), 0);

    // 5. Differential plane-byte helpers.
    assert!(is_differential_two_plane(
        wire::ColorScheme::Mono as u8,
        2,
        true,
        false
    ));
    assert!(is_differential_two_plane(
        wire::ColorScheme::Mono as u8,
        2,
        false,
        true
    ));
    assert!(!is_differential_two_plane(
        wire::ColorScheme::Bwr as u8,
        2,
        true,
        true
    ));
    assert_eq!(compute_plane_bytes(0, 1, false), None);
    assert_eq!(compute_plane_bytes(100, 0, false), None);
    assert_eq!(compute_plane_bytes(48000, 2, true), Some(48000));
    assert_eq!(compute_plane_bytes(48000, 2, false), Some(24000));
    assert_eq!(compute_plane_bytes(48001, 2, false), None);
}

#[test]
fn drive_modes_decoder_errors_capabilities_and_partial_state_boundaries() {
    struct StubDecoder(Result<RawDeflateProgress, &'static str>);
    impl RawDeflateDecoder for StubDecoder {
        type Error = &'static str;
        fn decode_raw(
            &mut self,
            _input: &[u8],
            output: &mut [u8],
        ) -> Result<RawDeflateProgress, Self::Error> {
            let p = self.0?;
            if p.written <= output.len() && p.written > 0 {
                // Write a valid 2-byte Image escape so EmptySequence vs Valid is distinct.
                output[0] = 0x00;
                if p.written > 1 {
                    output[1] = wire::DriveSeqEscape::Image as u8;
                }
            }
            Ok(p)
        }
    }

    const CONFIG_ID: u8 = DisplayConfig::<[u8; 46]>::ID;
    const MODE_ID: u8 = DisplayMode::<'static>::ID;
    const DISPLAY_BODY_LEN: usize = DisplayConfig::<[u8; 46]>::HEAD_LEN;
    const MODE_HEAD_LEN: usize = DisplayMode::<'static>::HEAD_LEN;

    let mut packets = [0u8; 160];
    let mut cursor = 0usize;
    packets[cursor + 1] = CONFIG_ID;
    let mut disp = DisplayConfig::zeroed_in(
        (&mut packets[cursor + 2..cursor + 2 + DISPLAY_BODY_LEN])
            .try_into()
            .unwrap(),
    );
    disp.set_instance_number(0);
    disp.set_pixel_width(160);
    disp.set_pixel_height(80);
    disp.set_partial_update_support(wire::PartialUpdateSupport::FullFrame as u8);
    disp.set_color_scheme(wire::ColorScheme::Mono as u8);
    cursor += 2 + DISPLAY_BODY_LEN;

    // Mode 0: compressed 4-byte stored payload, FullFrameOnly (no window), temp -10..=50.
    let body_len = MODE_HEAD_LEN + 4 + 7;
    packets[cursor + 1] = MODE_ID;
    packets[cursor + 2..cursor + 4].copy_from_slice(&(body_len as u16).to_le_bytes());
    let body = cursor + 4;
    packets[body] = 0;
    packets[body + 1] = 0;
    packets[body + 2..body + 7].copy_from_slice(b"fast\0");
    packets[body + 14] = wire::ColorScheme::Mono as u8;
    packets[body + 15] = 1;
    packets[body + 16] = (-10i8) as u8;
    packets[body + 17] = 50;
    packets[body + 18] = 2; // temp_policy
    let seq_len_compressed = 4u16 | (wire::OD_MODE_SEQ_COMPRESSED as u16);
    packets[body + 35..body + 37].copy_from_slice(&seq_len_compressed.to_le_bytes());
    packets[body + MODE_HEAD_LEN..body + MODE_HEAD_LEN + 4].copy_from_slice(&[1, 2, 3, 4]);
    let ext = body + MODE_HEAD_LEN + 4;
    packets[ext] = 1;
    packets[ext + 1] = (wire::OD_DRIVE_MODE_FLAG_AREA | wire::OD_DRIVE_MODE_FLAG_FAST) as u8;
    packets[ext + 6] = 8;
    cursor += 4 + body_len;

    let mut cfg_buf = [0u8; 192];
    let cfg_len = encode_config(&packets[..cursor], &mut cfg_buf).unwrap();
    let env = FlexEnvelope::parse_validated(&cfg_buf[..cfg_len]).unwrap();

    // Check stored_mode_sequence directly on the parsed DisplayMode TLV.
    let (_, parsed_mode) = env
        .tlvs()
        .iter_of::<DisplayMode<'_>>()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(
        stored_mode_sequence(&parsed_mode),
        Some((&[1u8, 2, 3, 4][..], true))
    );

    // Exercise every inflate_mode_sequence error arm!
    let mut empty_scratch = [];
    assert_eq!(
        ConfiguredDriveMode::from_flex_with_decoder(
            &env,
            0,
            0,
            &mut StubDecoder(Ok(RawDeflateProgress {
                consumed: 4,
                written: 2,
                status: RawDeflateStatus::Finished
            })),
            Some(&mut empty_scratch),
        ),
        Err(ModeResolveError::OutputBufferTooSmall)
    );
    let mut scratch = [0u8; 32];
    assert_eq!(
        ConfiguredDriveMode::from_flex_with_decoder(
            &env,
            0,
            0,
            &mut StubDecoder(Err("boom")),
            Some(&mut scratch),
        ),
        Err(ModeResolveError::Decoder("boom"))
    );
    assert_eq!(
        ConfiguredDriveMode::from_flex_with_decoder(
            &env,
            0,
            0,
            &mut StubDecoder(Ok(RawDeflateProgress {
                consumed: 5, // > stored.len() (4)
                written: 2,
                status: RawDeflateStatus::Finished
            })),
            Some(&mut scratch),
        ),
        Err(ModeResolveError::InvalidDecoderProgress)
    );
    assert_eq!(
        ConfiguredDriveMode::from_flex_with_decoder(
            &env,
            0,
            0,
            &mut StubDecoder(Ok(RawDeflateProgress {
                consumed: 4,
                written: 2,
                status: RawDeflateStatus::NeedOutput
            })),
            Some(&mut scratch),
        ),
        Err(ModeResolveError::OutputBufferTooSmall)
    );
    assert_eq!(
        ConfiguredDriveMode::from_flex_with_decoder(
            &env,
            0,
            0,
            &mut StubDecoder(Ok(RawDeflateProgress {
                consumed: 2,
                written: 2,
                status: RawDeflateStatus::NeedInput
            })),
            Some(&mut scratch),
        ),
        Err(ModeResolveError::IncompleteStream)
    );
    assert_eq!(
        ConfiguredDriveMode::from_flex_with_decoder(
            &env,
            0,
            0,
            &mut StubDecoder(Ok(RawDeflateProgress {
                consumed: 3, // < 4
                written: 2,
                status: RawDeflateStatus::Finished
            })),
            Some(&mut scratch),
        ),
        Err(ModeResolveError::TrailingInput)
    );
    assert_eq!(
        ConfiguredDriveMode::from_flex_with_decoder(
            &env,
            0,
            0,
            &mut StubDecoder(Ok(RawDeflateProgress {
                consumed: 4,
                written: 0,
                status: RawDeflateStatus::Finished
            })),
            Some(&mut scratch),
        ),
        Err(ModeResolveError::EmptySequence)
    );

    // Valid decode -> FullFrameOnly (no window escape in [0x00, Image]), verify all accessors!
    let mode = ConfiguredDriveMode::from_flex_with_decoder(
        &env,
        0,
        0,
        &mut StubDecoder(Ok(RawDeflateProgress {
            consumed: 4,
            written: 2,
            status: RawDeflateStatus::Finished,
        })),
        Some(&mut scratch),
    )
    .unwrap()
    .unwrap();
    assert_eq!(mode.mode_index(), 0);
    assert_eq!(mode.color_scheme(), wire::ColorScheme::Mono as u8);
    assert_eq!(mode.passes(), 1);
    assert!(mode.is_fast());
    assert_eq!(
        mode.fast_stream_requirement(),
        FastStreamRequirement::OldAndNewPlanes
    );
    assert!(!mode.sequence_has_window());
    assert_eq!(mode.image_count(), 1);
    assert!(mode.requires_old_and_new_planes());
    assert!(mode.supports_rectangle());
    assert_eq!(
        mode.rectangle_support(),
        RectangleModeSupport::FullFrameOnly
    );
    assert_eq!(mode.width(), 160);
    assert_eq!(mode.height(), 80);
    assert_eq!(mode.temp_min_c(), -10);
    assert_eq!(mode.temp_max_c(), 50);
    assert_eq!(mode.temp_policy(), 2);
    // FullFrameOnly rejects sub-rectangles and accepts full-panel rectangle:
    assert_eq!(
        mode.validate_rectangle(PartialRect {
            x: 0,
            y: 0,
            w: 80,
            h: 80
        }),
        Err(DriveModeError::UnsupportedMode)
    );
    assert_eq!(
        mode.validate_rectangle(PartialRect {
            x: 0,
            y: 0,
            w: 160,
            h: 80
        }),
        Ok(())
    );

    // PartialState::plan_rectangle_with_decoder without scratch returns CompressedSequenceUninspected.
    let mut ps = PartialState::default();
    assert_eq!(ps.displayed_etag(), None);
    assert_eq!(ps.last_invalidation(), None);
    ps.record_partial_commit(0); // zero ETag ignored
    assert_eq!(ps.displayed_etag(), None);
    ps.record_partial_commit(0x1234);
    assert_eq!(ps.displayed_etag(), Some(0x1234));
    assert_eq!(
        ps.plan_rectangle_with_decoder(
            &env,
            0,
            0,
            PartialRect {
                x: 0,
                y: 0,
                w: 160,
                h: 80
            },
            &mut StubDecoder(Err("unused")),
            None,
        ),
        Err(RectanglePlanError::CompressedSequenceUninspected)
    );
    ps.invalidate(InvalidationReason::Reconnect);
    assert_eq!(ps.last_invalidation(), Some(InvalidationReason::Reconnect));

    // DriveModeCapabilities::from_parts & all accessors + supports_mode.
    let caps =
        DriveModeCapabilities::from_parts(true, true, false, true, true, true, 0, 160, 80, true);
    assert!(caps.supports_fast_mono());
    assert!(caps.supports_colour16());
    assert!(!caps.supports_rectangle());
    assert!(caps.supports_hold_code());
    assert!(caps.supports_partial_update());
    assert!(caps.is_1bpp());
    assert_eq!(caps.color_scheme(), 0);
    assert_eq!(caps.width(), 160);
    assert_eq!(caps.height(), 80);
    assert!(caps.partial_requires_full_frame());
    assert!(caps.supports_mode(DriveModeKind::Full));
    assert!(caps.supports_mode(DriveModeKind::FastMono));
    assert!(caps.supports_mode(DriveModeKind::Colour16));
    assert!(!caps.supports_mode(DriveModeKind::Rectangle));
    assert!(caps.supports_mode(DriveModeKind::HoldCode));
}

#[test]
fn direct_receiver_no_inflater_begin_start_header_and_drive_write_boundaries() {
    // 1. NoInflater default trait & inherent impl behavior.
    let mut no_inf = NoInflater;
    assert_eq!(no_inf.begin(16), Err(InflateError::Refused));
    assert_eq!(
        no_inf.push(&[1, 2], &mut |_| Ok(())),
        Err(InflateError::Refused)
    );
    assert_eq!(
        no_inf.push_chunk(&[1, 2], &mut [0u8; 4]),
        Err(InflateError::Refused)
    );
    assert_eq!(no_inf.finish(&mut |_| Ok(())), Err(InflateError::Refused));
    assert_eq!(no_inf.finish_chunk(&mut [0u8; 4]), Ok(0));
    no_inf.reset();

    // 2. Invalid DirectReceiverConfig rejected.
    assert_eq!(
        DirectReceiver::new(DirectReceiverConfig {
            panel_width: 0,
            panel_height: 8,
            expected_frame_bytes: 8,
            supports_compression: true,
            supports_partial: true,
            is_1bpp: true,
            initial_etag: None,
        }),
        Err(DirectReceiveError::InvalidConfig)
    );

    let mut rx = DirectReceiver::new(DirectReceiverConfig {
        panel_width: 16,
        panel_height: 8,
        expected_frame_bytes: 16,
        supports_compression: true,
        supports_partial: true,
        is_1bpp: true,
        initial_etag: Some(0xAAAA_BBBB),
    })
    .unwrap();
    let mut out = [0u8; 16];

    // Invalid frames on begin_start_header.
    assert_eq!(
        rx.begin_start_header(&[], &mut no_inf, &mut out),
        Err(DirectReceiveError::InvalidFrame)
    );
    assert_eq!(
        rx.begin_start_header(&[0x01, 0x70], &mut no_inf, &mut out),
        Err(DirectReceiveError::InvalidFrame)
    );

    // Unknown opcode & non-start opcode on begin_start_header.
    let (unk_out, _) = rx
        .begin_start_header(&[0x00, 0xEE], &mut no_inf, &mut out)
        .unwrap();
    assert_eq!(
        unk_out.event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::UnsupportedCommand
        }
    );
    let (non_start_out, _) = rx
        .begin_start_header(
            &[0x00, wire::CMD_DIRECT_WRITE_DATA as u8, 1],
            &mut no_inf,
            &mut out,
        )
        .unwrap();
    assert_eq!(
        non_start_out.event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::UnsupportedCommand
        }
    );

    // Compressed START refused when NoInflater refuses begin().
    let mut comp_start = [0u8; 6];
    comp_start[1] = wire::CMD_DIRECT_WRITE_START as u8;
    comp_start[2..6].copy_from_slice(&16u32.to_le_bytes());
    let (cref, _) = rx
        .begin_start_header(&comp_start, &mut no_inf, &mut out)
        .unwrap();
    assert_eq!(
        cref.event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::CompressionRefused
        }
    );

    // Truncated PartialWriteStart -> Partial(Stream); EtagMismatch; RectOob; compressed Partial with NoInflater -> Partial(Flags).
    let (ptrunc, _) = rx
        .begin_start_header(
            &[0x00, wire::CMD_PARTIAL_WRITE_START as u8, 0],
            &mut no_inf,
            &mut out,
        )
        .unwrap();
    assert_eq!(
        ptrunc.event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::Partial(PartialNack::Stream)
        }
    );

    let build_partial_hdr =
        |flags: u8, old_etag: u32, x: u16, y: u16, w: u16, h: u16| -> [u8; 19] {
            let mut f = [0u8; 19];
            f[1] = wire::CMD_PARTIAL_WRITE_START as u8;
            f[2] = flags;
            f[3..7].copy_from_slice(&old_etag.to_be_bytes());
            f[7..11].copy_from_slice(&0x2222u32.to_be_bytes());
            f[11..13].copy_from_slice(&x.to_be_bytes());
            f[13..15].copy_from_slice(&y.to_be_bytes());
            f[15..17].copy_from_slice(&w.to_be_bytes());
            f[17..19].copy_from_slice(&h.to_be_bytes());
            f
        };

    let (pmis, _) = rx
        .begin_start_header(
            &build_partial_hdr(0, 0x9999, 0, 0, 8, 4),
            &mut no_inf,
            &mut out,
        )
        .unwrap();
    assert_eq!(
        pmis.event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::Partial(PartialNack::EtagMismatch)
        }
    );

    let (poob, _) = rx
        .begin_start_header(
            &build_partial_hdr(0, 0xAAAA_BBBB, 16, 0, 8, 4),
            &mut no_inf,
            &mut out,
        )
        .unwrap();
    assert_eq!(
        poob.event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::Partial(PartialNack::RectOob)
        }
    );

    let (pflags, _) = rx
        .begin_start_header(
            &build_partial_hdr(PARTIAL_FLAG_COMPRESSED, 0xAAAA_BBBB, 0, 0, 8, 4),
            &mut no_inf,
            &mut out,
        )
        .unwrap();
    assert_eq!(
        pflags.event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::Partial(PartialNack::Flags)
        }
    );

    // Bare START succeeds; second begin_start_header while Receiving rejects with WrongPhase;
    // begin_drive_write while Receiving returns Err(WrongPhase).
    let (bare_ok, off) = rx
        .begin_start_header(
            &[0x00, wire::CMD_DIRECT_WRITE_START as u8],
            &mut no_inf,
            &mut out,
        )
        .unwrap();
    assert_eq!(off, 2);
    assert_eq!(
        bare_ok.event,
        DirectReceiveEvent::Started {
            mode: DirectReceiveMode::Uncompressed,
            expected_bytes: 16,
        }
    );
    assert_eq!(rx.expected_bytes(), 16);
    assert_eq!(rx.received_bytes(), 0);
    assert_eq!(rx.active_partial_rect(), None);

    let (wrong_phase, _) = rx
        .begin_start_header(
            &[0x00, wire::CMD_DIRECT_WRITE_START as u8],
            &mut no_inf,
            &mut out,
        )
        .unwrap();
    assert_eq!(
        wrong_phase.event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::WrongPhase
        }
    );

    let base_drive = DriveStartConfig {
        mode: 1,
        refresh: DirectRefreshMode::Full,
        flags: 0,
        reserved: 0,
        old_etag: None,
        rect: None,
        uncompressed_size: None,
    };
    assert_eq!(
        rx.begin_drive_write(base_drive, 1, 16, 22, &mut no_inf, &mut out),
        Err(DirectReceiveError::WrongPhase)
    );

    // feed_initial_drive_data_async: empty is Ok, overflow transitions to Failed!
    assert_eq!(
        block_on(rx.feed_initial_drive_data_async(
            &[],
            &mut no_inf,
            &mut [0u8; 4],
            async |_, _| { Ok::<(), ()>(()) }
        )),
        Ok(())
    );
    assert_eq!(
        block_on(rx.feed_initial_drive_data_async(
            &[0u8; 17],
            &mut no_inf,
            &mut [0u8; 4],
            async |_, _| Ok::<(), ()>(())
        )),
        Err(DirectReceiveReject::Overflow)
    );
    assert_eq!(rx.phase(), DirectReceivePhase::Failed);
    // feed_initial_drive_data_async while Failed rejects with WrongPhase.
    assert_eq!(
        block_on(rx.feed_initial_drive_data_async(
            &[1],
            &mut no_inf,
            &mut [0u8; 4],
            async |_, _| Ok::<(), ()>(())
        )),
        Err(DirectReceiveReject::WrongPhase)
    );

    // 3. begin_drive_write (`0x0085`) rejection & acceptance matrix from Failed/Idle.
    rx.set_committed_etag(Some(0x5555_6666));
    assert_eq!(rx.committed_etag(), Some(0x5555_6666));

    // Bad args (ETAG flag set without old_etag -> !cfg.is_valid()):
    let mut bad_args = base_drive;
    bad_args.flags = wire::DRIVE_WRITE_FLAG_ETAG as u8;
    assert_eq!(
        rx.begin_drive_write(bad_args, 1, 16, 22, &mut no_inf, &mut out)
            .unwrap()
            .event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::Drive(wire::OD_ERR_DRIVE_BAD_ARGS as u8)
        }
    );

    // Unsupported pipelined flag on DirectReceiver:
    let mut bad_pipe = base_drive;
    bad_pipe.flags = wire::DRIVE_WRITE_FLAG_PIPELINED as u8;
    assert_eq!(
        rx.begin_drive_write(bad_pipe, 1, 16, 22, &mut no_inf, &mut out)
            .unwrap()
            .event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::Drive(wire::OD_ERR_DRIVE_UNSUPPORTED as u8)
        }
    );

    // ETag mismatch:
    let mut bad_etag = base_drive;
    bad_etag.flags = wire::DRIVE_WRITE_FLAG_ETAG as u8;
    bad_etag.old_etag = Some(0x9999_0000);
    assert_eq!(
        rx.begin_drive_write(bad_etag, 1, 16, 22, &mut no_inf, &mut out)
            .unwrap()
            .event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::Drive(wire::OD_ERR_DRIVE_ETAG_MISMATCH as u8)
        }
    );

    // Compressed bad size / refused inflater:
    let mut bad_sz = base_drive;
    bad_sz.flags = wire::DRIVE_WRITE_FLAG_COMPRESSED as u8;
    bad_sz.uncompressed_size = Some(16);
    assert_eq!(
        rx.begin_drive_write(bad_sz, 1, 16, 22, &mut no_inf, &mut out)
            .unwrap()
            .event,
        DirectReceiveEvent::Rejected {
            reason: DirectReceiveReject::Drive(wire::OD_ERR_DRIVE_BAD_SIZE as u8)
        }
    );

    // Valid uncompressed drive write + rect + sink failure on feed_initial_drive_data_async:
    let mut ok_drive = base_drive;
    ok_drive.flags = (wire::DRIVE_WRITE_FLAG_ETAG | wire::DRIVE_WRITE_FLAG_RECT) as u8;
    ok_drive.old_etag = Some(0x5555_6666);
    ok_drive.rect = Some(PartialRect {
        x: 0,
        y: 0,
        w: 8,
        h: 4,
    });
    let started = rx
        .begin_drive_write(ok_drive, 2, 8, 23, &mut no_inf, &mut out)
        .unwrap();
    assert_eq!(
        started.event,
        DirectReceiveEvent::Started {
            mode: DirectReceiveMode::Uncompressed,
            expected_bytes: 8,
        }
    );
    assert_eq!(rx.active_partial_rect(), ok_drive.rect);
    assert_eq!(
        block_on(rx.feed_initial_drive_data_async(
            &[1, 2, 3, 4],
            &mut no_inf,
            &mut [0u8; 4],
            async |_, _| Err::<(), ()>(())
        )),
        Err(DirectReceiveReject::SinkFailed)
    );
}

#[test]
fn image_upload_sources_early_notifications_drive_fallback_and_timeout_precedence() {
    // 1. EarlyNotificationBuffer capacity, frame-size bounds, and stale-epoch pruning.
    let mut early = EarlyNotificationBuffer::<2, 4>::default();
    assert!(early.is_empty());
    assert_eq!(early.len(), 0);
    let e0 = od_proto::obligations::TransferGen::new(0);
    let e1 = od_proto::obligations::TransferGen::new(1);
    assert_eq!(
        early.push(e0, &[1, 2, 3, 4, 5]),
        Err(EarlyBufferPushError::FrameTooLarge)
    );
    early.push(e0, &[0x00, 0x70]).unwrap();
    early.push(e1, &[0x00, 0x71]).unwrap();
    assert_eq!(early.len(), 2);
    assert_eq!(
        early.push(e1, &[0x00, 0x72]),
        Err(EarlyBufferPushError::QueueFull)
    );
    early.prune_stale_epochs(e1);
    assert_eq!(early.len(), 1);
    early.clear();
    assert!(early.is_empty());

    // 2. RandomAccessSourceState & RandomAccessUploadSource stability/short-read/OOB checks.
    struct MutableReader {
        len: Option<u32>,
        short: bool,
    }
    impl RandomAccessBytes for MutableReader {
        type Error = &'static str;
        fn byte_len(&self, encoding: UploadEncoding) -> Option<u32> {
            (encoding == UploadEncoding::Uncompressed)
                .then_some(self.len)
                .flatten()
        }
        fn read_at(
            &mut self,
            _encoding: UploadEncoding,
            _offset: u32,
            out: &mut [u8],
        ) -> Result<usize, Self::Error> {
            if self.short {
                Ok(out.len().saturating_sub(1))
            } else {
                out.fill(0xAB);
                Ok(out.len())
            }
        }
    }

    let mut ra = RandomAccessUploadSource::with_replay_capacity(
        MutableReader {
            len: Some(8),
            short: true,
        },
        0, // clamps to 1
    );
    assert_eq!(ra.replay_capacity_frames(), 1);
    assert_eq!(ra.active_encoding(), UploadEncoding::Uncompressed);
    assert_eq!(ra.cursor(), 0);
    assert_eq!(ra.reader().len, Some(8));
    assert_eq!(
        ra.select_encoding(UploadEncoding::Compressed),
        Err(UploadSourceError::EncodingUnavailable(
            UploadEncoding::Compressed
        ))
    );
    let mut chunk_out = [0u8; 4];
    assert_eq!(
        ra.pull_direct_chunk(4, &mut chunk_out),
        Err(UploadSourceError::ShortRead {
            expected: 4,
            actual: 3
        })
    );
    ra.reader_mut().short = false;
    assert_eq!(
        ra.pull_direct_chunk(4, &mut [0u8; 2]),
        Err(UploadSourceError::OutputTooSmall)
    );
    assert_eq!(
        ra.pull_direct_chunk(4, &mut chunk_out),
        Ok(PullChunk::Chunk {
            len: 4,
            final_chunk: false
        })
    );
    assert_eq!(ra.cursor(), 4);
    ra.reader_mut().len = Some(12);
    assert_eq!(
        ra.pull_direct_chunk(4, &mut chunk_out),
        Err(UploadSourceError::ChangedLength {
            initial: 8,
            observed: 12
        })
    );

    // BoundRandomAccessSource via RandomAccessSourceState::bind_slices + replay slot read/release.
    let mut sack = SackWindow::new(4, 8).unwrap();
    let idx0 = sack.reserve_next().unwrap().unwrap();
    let idx1 = sack.reserve_next().unwrap().unwrap();
    let mut state = RandomAccessSourceState::default();
    {
        let mut bound = state.bind_slices(None, Some(&[1, 2, 3, 4, 5, 6]));
        assert!(!bound.has_encoding(UploadEncoding::Uncompressed));
        assert!(bound.has_encoding(UploadEncoding::Compressed));
        assert_eq!(
            bound.restart_raw_fallback(),
            Err(UploadSourceError::RawFallbackUnsupported)
        );
        assert_eq!(
            bound.pipe_pull_next(idx0, 4, &mut chunk_out),
            Ok(PullChunk::Chunk {
                len: 4,
                final_chunk: false
            })
        );
        let mut replay_buf = [0u8; 4];
        assert_eq!(bound.pipe_read_retained(idx0, &mut replay_buf), Ok(4));
        assert_eq!(&replay_buf, &[1, 2, 3, 4]);
        bound.pipe_release_below(idx1);
        assert_eq!(
            bound.pipe_read_retained(idx0, &mut replay_buf),
            Err(UploadSourceError::ReplayUnavailable(idx0))
        );
    }

    // 3. SequentialUploadSource over NonSeekableUploadGenerator (compressed -> raw fallback).
    struct MiniGen {
        enc: UploadEncoding,
        can_fallback: bool,
        pos: usize,
    }
    impl NonSeekableUploadGenerator for MiniGen {
        type Error = &'static str;
        fn active_encoding(&self) -> UploadEncoding {
            self.enc
        }
        fn supports_raw_fallback(&self) -> bool {
            self.can_fallback
        }
        fn declared_len(&self, encoding: UploadEncoding) -> Option<u32> {
            (encoding == UploadEncoding::Uncompressed).then_some(4)
        }
        fn reset_to_raw(&mut self) -> Result<(), Self::Error> {
            self.enc = UploadEncoding::Uncompressed;
            self.pos = 0;
            Ok(())
        }
        fn pull_bytes(&mut self, out: &mut [u8]) -> Result<PullChunk, Self::Error> {
            let data: &[u8] = match self.enc {
                UploadEncoding::Compressed => &[0x78, 0x01],
                UploadEncoding::Uncompressed => &[10, 20, 30, 40],
            };
            if self.pos >= data.len() {
                return Ok(PullChunk::Eof);
            }
            let n = (data.len() - self.pos).min(out.len());
            out[..n].copy_from_slice(&data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(PullChunk::Chunk {
                len: n,
                final_chunk: self.pos == data.len(),
            })
        }
    }

    let mut seq_src = SequentialUploadSource::<_, 2, 8>::new(MiniGen {
        enc: UploadEncoding::Compressed,
        can_fallback: true,
        pos: 0,
    });
    assert!(seq_src.has_encoding(UploadEncoding::Compressed));
    assert!(seq_src.has_encoding(UploadEncoding::Uncompressed));
    assert_eq!(seq_src.declared_len(UploadEncoding::Uncompressed), Some(4));

    // Direct compressed upload refused by device -> automatic rewind to raw via reset_to_raw!
    let direct_ctx = ImageUploadContext::new(
        TransferCapabilities {
            supports_pipe: false,
            supports_compression: true,
            supports_partial: false,
            is_1bpp: true,
        },
        false,
        64,
        DirectSecurity::Plaintext,
        1,
    );
    let req = ImageUploadRequest {
        kind: UpdateKind::Full,
        width: 8,
        height: 4,
        partial_rect: None,
        baseline: UploadBaseline::None,
        proposed_etag: Some(0xABCD_EF01),
        compression: CompressionPolicy::PreferCompressed,
        uncompressed_size: 4,
    };
    let mut empty_req = req;
    empty_req.uncompressed_size = 0;
    assert_eq!(
        ImageUpload::new(empty_req, direct_ctx).unwrap_err(),
        ImageUploadInitError::EmptyPayload
    );
    let mut upload = ImageUpload::new(req, direct_ctx).unwrap();
    assert_eq!(upload.diagnostic_route(), TransferRoute::DirectCompressed);
    assert!(upload.needs_raw_fallback());
    assert!(!upload.is_partial());
    assert_eq!(upload.max_in_flight_writes(), 1);
    assert_eq!(upload.available_write_credits(), 1);
    assert!(upload.required_scratch_len() >= 64);

    let mut wire_buf = [0u8; 64];
    let mut early_q = EarlyNotificationBuffer::<4, 16>::new();
    let UploadPoll::Transmit {
        token: start_tok,
        len: start_len,
        ..
    } = upload.poll_transmit(&mut seq_src, &mut wire_buf).unwrap()
    else {
        panic!("expected Direct compressed START");
    };
    assert!(start_tok.raw() > 0);
    assert_eq!(start_len, 6);
    assert_eq!(
        upload.poll_transmit(&mut seq_src, &mut wire_buf).unwrap(),
        UploadPoll::Wait(UploadWait::WriteCreditsFull)
    );
    assert_eq!(
        upload.notification_gate(),
        NotificationGate::GateUntilWriteComplete {
            epoch: od_proto::obligations::TransferGen::new(0)
        }
    );

    // Early refusal arrives BEFORE write completion -> gated into early_q, then drained on write complete!
    upload
        .on_notification_buffered(&[0xFF, 0x70], &mut seq_src, &mut early_q)
        .unwrap();
    assert_eq!(early_q.len(), 1);
    upload
        .on_write_completed_buffered(start_tok, &mut seq_src, &mut early_q)
        .unwrap();
    assert_eq!(upload.control_epoch(), 1);
    assert_eq!(upload.active_encoding(), UploadEncoding::Uncompressed);
    assert_eq!(upload.diagnostic_route(), TransferRoute::DirectUncompressed);

    // Poll restarted raw START -> ACK -> DATA -> ACK -> END -> ACK -> PhaseTimeout(Inactivity ignored during Refresh, Refresh fails uncertain!)
    let UploadPoll::Transmit { token: t2, .. } =
        upload.poll_transmit(&mut seq_src, &mut wire_buf).unwrap()
    else {
        panic!("expected raw START");
    };
    upload.on_write_completed(t2, &mut seq_src);
    upload.on_notification(&[0x00, 0x70], &mut seq_src).unwrap();

    let UploadPoll::Transmit {
        token: t_data,
        len: d_len,
        ..
    } = upload.poll_transmit(&mut seq_src, &mut wire_buf).unwrap()
    else {
        panic!("expected raw DATA");
    };
    assert_eq!(&wire_buf[..d_len], &[0x00, 0x71, 10, 20, 30, 40]);
    upload.on_write_completed(t_data, &mut seq_src);
    upload.on_notification(&[0x00, 0x71], &mut seq_src).unwrap();

    let UploadPoll::Transmit { token: t_end, .. } =
        upload.poll_transmit(&mut seq_src, &mut wire_buf).unwrap()
    else {
        panic!("expected END");
    };
    assert!(upload.is_outcome_uncertain());
    upload.on_write_completed(t_end, &mut seq_src);
    let end_ev = upload.on_notification(&[0x00, 0x72], &mut seq_src).unwrap();
    assert_eq!(end_ev.timers.phase, PhaseTimerEffect::EnterRefresh);

    // Inactivity timeout while awaiting refresh is ignored (strict phase precedence),
    // whereas Refresh timeout fails with outcome_uncertain == true!
    assert_eq!(
        upload.on_phase_timeout::<&'static str>(UploadTimeoutKind::Inactivity),
        Ok(())
    );
    let fail = upload
        .on_phase_timeout::<&'static str>(UploadTimeoutKind::Refresh)
        .unwrap_err();
    assert_eq!(
        fail.error,
        ImageUploadError::TimedOut(UploadTimeoutKind::Refresh)
    );
    assert!(fail.outcome_uncertain);
    assert!(upload.is_terminal());

    // 4. Compressed-only source without raw fallback fails closed with CompressionRefusedNoRawFallback.
    let mut comp_only =
        SliceUploadSource::compressed_only(&[0x78, 0x01, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]);
    let mut u_nofb = ImageUpload::new(req, direct_ctx).unwrap();
    let UploadPoll::Transmit { token: tok_nf, .. } =
        u_nofb.poll_transmit(&mut comp_only, &mut wire_buf).unwrap()
    else {
        panic!("expected START");
    };
    u_nofb.on_write_completed(tok_nf, &mut comp_only);
    let nofb_err = u_nofb
        .on_notification(&[0xFF, 0xFF], &mut comp_only)
        .unwrap_err();
    assert_eq!(
        nofb_err.error,
        ImageUploadError::CompressionRefusedNoRawFallback
    );
    assert!(!nofb_err.outcome_uncertain);

    // 5. Pipelined FW 3.x drive mode (`new_with_drive_mode`) refused with OD_ERR_DRIVE_UNSUPPORTED
    //    signals `DrivePipeUnsupported` pre-commit (`outcome_uncertain == false`), and retry with
    //    `drive_pipe_unsupported = true` routes to Direct `0x0085`!
    let pipe_ctx = ImageUploadContext::new(
        TransferCapabilities {
            supports_pipe: true,
            supports_compression: true,
            supports_partial: false,
            is_1bpp: true,
        },
        true,
        64,
        DirectSecurity::Plaintext,
        4,
    );
    let mut u_drive_pipe = ImageUpload::new_with_drive_mode(req, 2, false, pipe_ctx).unwrap();
    assert_eq!(u_drive_pipe.diagnostic_route(), TransferRoute::Pipe);
    let mut dual_src = SliceUploadSource::prepared(&[1, 2, 3, 4], &[0x78, 0x01, 0x03, 0x00]);
    let UploadPoll::Transmit { token: dp_tok, .. } = u_drive_pipe
        .poll_transmit(&mut dual_src, &mut wire_buf)
        .unwrap()
    else {
        panic!("expected DrivePipe START");
    };
    u_drive_pipe.on_write_completed(dp_tok, &mut dual_src);
    let mut nack_buf = [0u8; 8];
    let nack_len = ResponseEncoder::encode_drive_start_nack(
        wire::OD_ERR_DRIVE_UNSUPPORTED as u8,
        2,
        &mut nack_buf,
    )
    .unwrap();
    let dp_fail = u_drive_pipe
        .on_notification(&nack_buf[..nack_len], &mut dual_src)
        .unwrap_err();
    assert_eq!(dp_fail.error, ImageUploadError::DrivePipeUnsupported);
    assert!(!dp_fail.outcome_uncertain);

    let mut u_drive_direct = ImageUpload::new_with_drive_mode(req, 2, true, pipe_ctx).unwrap();
    assert_eq!(
        u_drive_direct.diagnostic_route(),
        TransferRoute::DirectCompressed
    );
    let (uncertain, timers) = u_drive_direct.cancel();
    assert!(!uncertain);
    assert_eq!(timers, UploadTimers::CANCEL_ALL);
}

#[test]
fn config_reader_pause_resume_snapshot_and_partition_validation_boundaries() {
    // Build a valid 2-chunk Flex config envelope.
    let mut display = DisplayConfig::zeroed();
    display.set_pixel_width(296);
    display.set_pixel_height(128);
    let mut pkt = [0u8; 2 + DisplayConfig::<[u8; 46]>::HEAD_LEN];
    pkt[0] = 0;
    pkt[1] = DisplayConfig::<[u8; 46]>::ID;
    pkt[2..].copy_from_slice(display.as_bytes());
    let mut full_cfg = [0u8; 64];
    let cfg_len = encode_config(&pkt, &mut full_cfg).unwrap();

    // Split into chunk 1 (arriving out of order first!) and chunk 0.
    let split = 20usize;
    let mut frame1 = Vec::with_capacity(4 + (cfg_len - split));
    frame1.extend_from_slice(&[0x00, wire::CMD_CONFIG_READ as u8]);
    frame1.extend_from_slice(&1u16.to_le_bytes()); // index = 1
    frame1.extend_from_slice(&full_cfg[split..cfg_len]);

    let mut frame0 = Vec::with_capacity(6 + split);
    frame0.extend_from_slice(&[0x00, wire::CMD_CONFIG_READ as u8]);
    frame0.extend_from_slice(&0u16.to_le_bytes()); // index = 0
    frame0.extend_from_slice(&(cfg_len as u16).to_le_bytes()); // total
    frame0.extend_from_slice(&full_cfg[..split]);

    // 1. Default ConfigReaderStorage & ConfigReaderState pause/resume mid-reassembly (chunk 1 first,
    //    pause -> resume -> chunk 0 -> Complete -> pause -> resume Complete!).
    let _empty_state = ConfigReaderState::default();
    let mut storage = ConfigReaderStorage::<128, 8>::default();
    let state_after_1 = {
        let mut reader = storage.reader();
        assert_eq!(reader.push(&frame1), Ok(ReadProgress::Pending));
        assert_eq!(reader.completed(), None);
        reader.into_state()
    };

    // Resuming into undersized staging buffer must reject with Capacity!
    let mut tiny_staging = [0u8; 4];
    let mut tiny_slots = [ChunkSlot::default(); 8];
    assert!(matches!(
        ConfigReader::resume(state_after_1, &mut tiny_staging, &mut tiny_slots),
        Err(ReadError::Capacity)
    ));

    // Re-run chunk 1 on fresh storage, snapshot, resume cleanly, push chunk 0 -> Complete!
    let mut staging = [0u8; 128];
    let mut slots = [ChunkSlot::default(); 8];
    let saved_mid = {
        let mut reader = ConfigReader::new(&mut staging, &mut slots);
        assert_eq!(reader.push(&frame1), Ok(ReadProgress::Pending));
        reader.into_state()
    };
    let saved_complete = {
        let mut resumed = ConfigReader::resume(saved_mid, &mut staging, &mut slots).unwrap();
        assert_eq!(resumed.push(&frame0), Ok(ReadProgress::Complete));
        assert_eq!(resumed.completed(), Some(&full_cfg[..cfg_len]));
        assert_eq!(resumed.push(&frame0), Err(ReadError::Terminal));
        resumed.into_state()
    };
    {
        let resumed_done = ConfigReader::resume(saved_complete, &mut staging, &mut slots).unwrap();
        assert_eq!(resumed_done.completed(), Some(&full_cfg[..cfg_len]));
    }

    // Corrupting CRC in staging before resuming a Complete snapshot must reject!
    let mut staging_corrupt = staging;
    staging_corrupt[cfg_len - 1] ^= 0xFF;
    let saved_complete_2 = {
        let mut s2 = [0u8; 128];
        let mut sl2 = [ChunkSlot::default(); 8];
        let mut r = ConfigReader::new(&mut s2, &mut sl2);
        r.push(&frame0).unwrap();
        r.push(&frame1).unwrap();
        r.into_state()
    };
    assert!(matches!(
        ConfigReader::resume(saved_complete_2, &mut staging_corrupt, &mut slots),
        Err(ReadError::Config(_))
    ));

    // 2. NoConfig snapshot resume (clean vs polluted slots rejection).
    let mut nc_staging = [0u8; 32];
    let mut nc_slots = [ChunkSlot::default(); 4];
    let nc_state = {
        let mut r = ConfigReader::new(&mut nc_staging, &mut nc_slots);
        assert_eq!(
            r.push(&[0xFF, wire::CMD_CONFIG_READ as u8, 0, 0]),
            Ok(ReadProgress::NoConfig)
        );
        r.into_state()
    };
    assert!(ConfigReader::resume(nc_state, &mut nc_staging, &mut nc_slots).is_ok());

    let nc_state_2 = {
        let mut r = ConfigReader::new(&mut nc_staging, &mut nc_slots);
        let _ = r.push(&[0xFF, wire::CMD_CONFIG_READ as u8, 0, 0]);
        r.into_state()
    };
    // Pollute slots[0] from another reader and confirm NoConfig resume rejects InvalidChunk!
    let _ = ConfigReader::new(&mut staging, &mut slots).push(&frame1);
    assert!(matches!(
        ConfigReader::resume(nc_state_2, &mut staging, &mut slots),
        Err(ReadError::InvalidChunk)
    ));
}

#[test]
fn config_calibration_writer_pause_and_push_raw_invariants() {
    // 1. FlexBuilder::push_raw (legacy + extended + ordering + body-len + unknown-id + running_crc)
    //    and DisplayCalibration::{entry, absolute_white_lab_x100}.
    let mut buf = [0u8; 256];
    let mut fb = FlexBuilder::new(&mut buf).unwrap();

    // Unknown legacy ID & wrong legacy body length fail without mutating cursor or running_crc!
    let crc0 = fb.running_crc();
    assert_eq!(fb.push_raw(0x7E, &[1, 2]), Err(ConfigError::UnknownPacket));
    assert_eq!(
        fb.push_raw(DisplayConfig::<[u8; 46]>::ID, &[0u8; 4]),
        Err(ConfigError::InvalidBody)
    );
    assert_eq!(fb.running_crc(), crc0);

    let mut disp = DisplayConfig::zeroed();
    disp.set_pixel_width(400);
    disp.set_pixel_height(300);
    assert_eq!(
        fb.push_raw(DisplayConfig::<[u8; 46]>::ID, disp.as_bytes()),
        Ok(0)
    );

    // Build a 0xB0 DisplayCalibration with 2 entries + 6-byte ABS WHITE Lab tail (`cal_flags = 1 << 3`).
    const CAL_HEAD: usize = DisplayCalibration::<'static>::HEAD_LEN;
    let mut cal_body = [0u8; CAL_HEAD + 2 * 8 + 6];
    cal_body[0] = 0; // instance_number
    cal_body[1] = 0; // mode_index
    cal_body[2] = 1 << 3; // cal_flags: ABS WHITE present
    cal_body[3] = 2; // entry_count = 2
                     // Entry 0: code=1, Lab=(9500, -120, 450)
    cal_body[CAL_HEAD..CAL_HEAD + 2].copy_from_slice(&1u16.to_le_bytes());
    cal_body[CAL_HEAD + 2..CAL_HEAD + 4].copy_from_slice(&9500i16.to_le_bytes());
    cal_body[CAL_HEAD + 4..CAL_HEAD + 6].copy_from_slice(&(-120i16).to_le_bytes());
    cal_body[CAL_HEAD + 6..CAL_HEAD + 8].copy_from_slice(&450i16.to_le_bytes());
    // Entry 1: code=5, Lab=(4534, 1765, -5292)
    cal_body[CAL_HEAD + 8..CAL_HEAD + 10].copy_from_slice(&5u16.to_le_bytes());
    cal_body[CAL_HEAD + 10..CAL_HEAD + 12].copy_from_slice(&4534i16.to_le_bytes());
    cal_body[CAL_HEAD + 12..CAL_HEAD + 14].copy_from_slice(&1765i16.to_le_bytes());
    cal_body[CAL_HEAD + 14..CAL_HEAD + 16].copy_from_slice(&(-5292i16).to_le_bytes());
    // ABS WHITE: (9200, 15, -80)
    let w_off = CAL_HEAD + 16;
    cal_body[w_off..w_off + 2].copy_from_slice(&9200i16.to_le_bytes());
    cal_body[w_off + 2..w_off + 4].copy_from_slice(&15i16.to_le_bytes());
    cal_body[w_off + 4..w_off + 6].copy_from_slice(&(-80i16).to_le_bytes());

    assert_eq!(
        fb.push_raw(DisplayCalibration::<'static>::ID, &cal_body),
        Ok(1)
    );
    // Legacy packet after extended packet is rejected with InvalidPacketOrder!
    assert_eq!(
        fb.push_raw(DisplayConfig::<[u8; 46]>::ID, disp.as_bytes()),
        Err(ConfigError::InvalidPacketOrder)
    );

    let encoded = fb.finish().unwrap();
    let env = FlexEnvelope::parse_validated(encoded).unwrap();
    let (_, cal) = env
        .tlvs()
        .iter_of::<DisplayCalibration<'_>>()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(
        cal.entry(0),
        Some(CalibrationRecordEntry {
            codes: 1,
            lab_x100: [9500, -120, 450],
        })
    );
    assert_eq!(
        cal.entry(1),
        Some(CalibrationRecordEntry {
            codes: 5,
            lab_x100: [4534, 1765, -5292],
        })
    );
    assert_eq!(cal.entry(2), None);
    assert_eq!(cal.absolute_white_lab_x100(), Some([9200, 15, -80]));

    // 2. ConfigWriter::pause and ConfigWriter::resume (valid + shorter buffer InvalidLength rejection).
    let mut writer = ConfigWriter::new(encoded).unwrap();
    let mut frame_buf = [0u8; 256];
    let f0 = writer.next_frame(&mut frame_buf).unwrap().unwrap();
    let f0_op = f0.opcode;
    let paused = writer.pause();
    assert!(matches!(
        ConfigWriter::resume(&encoded[..4], paused),
        Err(ConfigError::InvalidLength)
    ));
    let mut resumed = ConfigWriter::resume(encoded, paused).unwrap();
    let mut ack = [0u8; 4];
    let ack_len = ResponseEncoder::encode_ack(wire::CommandOpcode(f0_op), &[], &mut ack).unwrap();
    let _ = resumed.accept_response(&ack[..ack_len]).unwrap();
    while let Some(fr) = resumed.next_frame(&mut frame_buf).unwrap() {
        let op = fr.opcode;
        let alen = ResponseEncoder::encode_ack(wire::CommandOpcode(op), &[], &mut ack).unwrap();
        let _ = resumed.accept_response(&ack[..alen]).unwrap();
    }
    assert!(resumed.next_frame(&mut frame_buf).unwrap().is_none());
}

#[test]
fn pipe_receiver_drive_pipelined_limits_idle_sack_and_upload_faults() {
    // 1. PipeReceiver::set_limits, begin_drive_pipelined (all error + success arms),
    //    has_pending_sack, effective_ack_every, and encode_idle_sack.
    let mut prx = PipeReceiver::new(PipeReceiverConfig {
        panel_width: 200,
        panel_height: 100,
        expected_frame_bytes: 8,
        max_window: 8,
        max_ack_every: 4,
        max_frame: 64,
        supports_selective_repeat: true,
        supports_compression: true,
        supports_partial: true,
        is_1bpp: true,
        initial_etag: Some(0x1357_2468),
    })
    .unwrap();
    assert_eq!(prx.effective_ack_every(), 0);
    assert!(!prx.has_pending_sack());
    assert!(!prx.is_drive_pipelined());
    let mut reply = [0u8; 16];
    assert_eq!(prx.encode_idle_sack(&mut reply), Ok(0));

    // Invalid limits rejected without mutating receiver.
    assert_eq!(
        prx.set_limits(PipeLimits {
            max_window: 0,
            max_ack_every: 1,
            max_frame: 64,
        }),
        Err(PipeReceiveError::InvalidConfig)
    );
    assert_eq!(
        prx.set_limits(PipeLimits {
            max_window: 16,
            max_ack_every: 4,
            max_frame: 128,
        }),
        Ok(())
    );
    prx.set_committed_etag(Some(0x2468_1357));
    assert_eq!(prx.committed_etag(), Some(0x2468_1357));

    let mut no_inf = NoInflater;
    let base_cfg = DriveStartConfig {
        mode: 3,
        refresh: DirectRefreshMode::Fast,
        flags: wire::DRIVE_WRITE_FLAG_PIPELINED as u8,
        reserved: 0,
        old_etag: None,
        rect: None,
        uncompressed_size: None,
    };

    // Missing PIPELINED flag -> InvalidCommand NACK.
    let mut non_pipe = base_cfg;
    non_pipe.flags = 0;
    assert_eq!(
        prx.begin_drive_pipelined(non_pipe, 1, 8, 21, &mut no_inf, &mut reply)
            .unwrap()
            .event,
        PipeReceiveEvent::Rejected {
            reason: PipeReceiveReject::InvalidCommand
        }
    );

    // INLINE_LUT (0x04) with reserved == 0 -> InvalidCommand (OD_ERR_DRIVE_BAD_ARGS);
    // INLINE_LUT (0x04) with reserved > 0 -> UnsupportedCommand (OD_ERR_DRIVE_UNSUPPORTED).
    let mut inline_zero = base_cfg;
    inline_zero.flags |= od_proto::direct::DRIVE_WRITE_FLAG_INLINE_LUT;
    assert_eq!(
        prx.begin_drive_pipelined(inline_zero, 1, 8, 21, &mut no_inf, &mut reply)
            .unwrap()
            .event,
        PipeReceiveEvent::Rejected {
            reason: PipeReceiveReject::InvalidCommand
        }
    );
    let mut inline_nonzero = inline_zero;
    inline_nonzero.reserved = 16;
    assert_eq!(
        prx.begin_drive_pipelined(inline_nonzero, 1, 8, 21, &mut no_inf, &mut reply)
            .unwrap()
            .event,
        PipeReceiveEvent::Rejected {
            reason: PipeReceiveReject::UnsupportedCommand
        }
    );

    // ETag mismatch -> Start(EtagMismatch) NACK.
    let mut bad_etag = base_cfg;
    bad_etag.flags |= wire::DRIVE_WRITE_FLAG_ETAG as u8;
    bad_etag.old_etag = Some(0xDEAD_BEEF);
    assert_eq!(
        prx.begin_drive_pipelined(bad_etag, 1, 8, 21, &mut no_inf, &mut reply)
            .unwrap()
            .event,
        PipeReceiveEvent::Rejected {
            reason: PipeReceiveReject::Start(PipeStartNack::EtagMismatch)
        }
    );

    // Compressed with NoInflater -> InvalidCommand (OD_ERR_DRIVE_BAD_SIZE).
    let mut bad_comp = base_cfg;
    bad_comp.flags |= wire::DRIVE_WRITE_FLAG_COMPRESSED as u8;
    bad_comp.uncompressed_size = Some(8);
    assert_eq!(
        prx.begin_drive_pipelined(bad_comp, 1, 8, 21, &mut no_inf, &mut reply)
            .unwrap()
            .event,
        PipeReceiveEvent::Rejected {
            reason: PipeReceiveReject::InvalidCommand
        }
    );

    // Valid begin_drive_pipelined -> enters Receiving, set_limits rejected with WrongPhase!
    let mut z_inf = BoundedZlibInflater::new();
    let started = prx
        .begin_drive_pipelined(base_cfg, 1, 12, 21, &mut z_inf, &mut reply)
        .unwrap();
    assert!(matches!(started.event, PipeReceiveEvent::Started { .. }));
    assert!(prx.is_drive_pipelined());
    assert_eq!(prx.effective_ack_every(), 4);
    assert_eq!(prx.expected_bytes(), 12);
    assert_eq!(prx.expected_seq(), 0);
    assert_eq!(
        prx.set_limits(PipeLimits {
            max_window: 8,
            max_ack_every: 2,
            max_frame: 64,
        }),
        Err(PipeReceiveError::WrongPhase)
    );

    // Frame 0 emits initial SACK; Frame 1 (< ack_every=4 and < expected_bytes=12) leaves has_pending_sack() == true!
    let mut sr_buf = vec![0u8; prx.required_reorder_len()];
    let d0 = prx
        .handle_frame(
            &[0x00, wire::CMD_PIPE_WRITE_DATA as u8, 0, 10, 20, 30, 40],
            &mut z_inf,
            &mut sr_buf,
            &mut reply,
            |_, _| Ok::<(), ()>(()),
        )
        .unwrap();
    assert_eq!(d0.reply_len, 7);
    let d1 = prx
        .handle_frame(
            &[0x00, wire::CMD_PIPE_WRITE_DATA as u8, 1, 50, 60, 70, 80],
            &mut z_inf,
            &mut sr_buf,
            &mut reply,
            |_, _| Ok::<(), ()>(()),
        )
        .unwrap();
    assert_eq!(d1.reply_len, 0);
    assert!(prx.has_pending_sack());
    assert_eq!(prx.written_bytes(), 8);
    assert_eq!(
        prx.encode_idle_sack(&mut [0u8; 2]),
        Err(PipeReceiveError::BufferTooShort)
    );
    assert!(
        prx.has_pending_sack(),
        "failed idle SACK must not clear pending flag"
    );
    let sack_len = prx.encode_idle_sack(&mut reply).unwrap();
    assert!(sack_len >= 7);
    assert!(!prx.has_pending_sack());

    // 2. ImageUpload raw-only source automatic downgrade, SourceSizeMismatch, on_write_failed, and on_transport_failure.
    let ctx = ImageUploadContext::new(
        TransferCapabilities {
            supports_pipe: true,
            supports_compression: true,
            supports_partial: false,
            is_1bpp: true,
        },
        false,
        64,
        DirectSecurity::Plaintext,
        4,
    );
    let req = ImageUploadRequest {
        kind: UpdateKind::Full,
        width: 8,
        height: 4,
        partial_rect: None,
        baseline: UploadBaseline::None,
        proposed_etag: Some(0x9999_AAAA),
        compression: CompressionPolicy::PreferCompressed,
        uncompressed_size: 4,
    };

    // SourceSizeMismatch rejected on first poll:
    let mut wrong_len_src = SliceUploadSource::raw(&[1, 2, 3]);
    let mut u_mismatch = ImageUpload::new(req, ctx).unwrap();
    let mut tx_buf = [0u8; 64];
    let mm_err = u_mismatch
        .poll_transmit(&mut wrong_len_src, &mut tx_buf)
        .unwrap_err();
    assert_eq!(
        mm_err.error,
        ImageUploadError::Init(ImageUploadInitError::SourceSizeMismatch {
            expected: 4,
            actual: 3
        })
    );

    // Raw-only source with PreferCompressed + proposed_etag replans automatically to DirectUncompressed!
    let mut raw_only = SliceUploadSource::raw(&[1, 2, 3, 4]);
    let mut u_replan = ImageUpload::new(req, ctx).unwrap();
    let UploadPoll::Transmit { token: r_tok, .. } =
        u_replan.poll_transmit(&mut raw_only, &mut tx_buf).unwrap()
    else {
        panic!("expected replanned START");
    };
    assert_eq!(u_replan.active_encoding(), UploadEncoding::Uncompressed);
    assert_eq!(
        u_replan.diagnostic_route(),
        TransferRoute::DirectUncompressed
    );
    // on_ack_timeout on Direct is a safe no-op:
    assert_eq!(
        u_replan
            .on_ack_timeout::<core::convert::Infallible>()
            .unwrap(),
        UploadTimers::UNCHANGED
    );
    // on_write_failed on active token fails pre-commit (`outcome_uncertain == false`):
    let wf = u_replan
        .on_write_failed::<core::convert::Infallible>(r_tok)
        .unwrap_err();
    assert_eq!(wf.error, ImageUploadError::WriteFailed);
    assert!(!wf.outcome_uncertain);

    // on_transport_failure aborts active Pipe upload cleanly:
    let mut u_pipe = ImageUpload::new(req, ctx).unwrap();
    let tf = u_pipe.on_transport_failure::<core::convert::Infallible>();
    assert_eq!(tf.error, ImageUploadError::WriteFailed);
    assert!(!tf.outcome_uncertain);
}
