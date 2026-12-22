//! Framebuffer-free `od-imaging` (`OD-117`) -> `od-proto::image_upload::ImageUpload` (`OD-114`)
//! streaming integration tests across both `PipeReceiver` (with mid-stream packet loss) and
//! `DirectReceiver` (with compression refusal triggering `ScanlinePacker::reset` raw fallback).

use embedded_graphics_core::{
    geometry::{Point, Size},
    pixelcolor::BinaryColor,
    prelude::DrawTarget,
    primitives::Rectangle,
    Pixel,
};
use od_imaging::{
    ColorScheme, FrameLayout, Framebuffer, ReplayDrawTargetSource, ScanlinePacker, ScanlineShape,
    ScanlineUploadGenerator,
};
use od_proto::compress::{EncodeProgress, EncodeStatus, ZlibEncoder};
use od_proto::direct::{DirectSecurity, TransferCapabilities};
use od_proto::direct_receiver::{
    DirectReceiveEvent, DirectReceivePhase, DirectReceiver, DirectReceiverConfig,
};
use od_proto::image_upload::{
    ImageUpload, ImageUploadContext, ImageUploadRequest, SequentialUploadSource, UploadPoll,
    UploadSource,
};
use od_proto::inflate::BoundedZlibInflater;
use od_proto::pipe_receiver::{PipeReceiveEvent, PipeReceiver, PipeReceiverConfig};
use od_proto::upload_policy::{CompressionPolicy, UpdateKind, UploadBaseline};

/// Stored-block streaming `ZlibEncoder` emitting a valid `CINFO = 1` (512-byte window) zlib stream
/// so `od-imaging` can test streaming compression against `BoundedZlibInflater` without external
/// compression crates.
struct StoredZlibStreamEncoder {
    header_emitted: bool,
    buf: Vec<u8>,
    finalized: Vec<u8>,
    emit_pos: usize,
}

impl StoredZlibStreamEncoder {
    fn new() -> Self {
        Self {
            header_emitted: false,
            buf: Vec::new(),
            finalized: Vec::new(),
            emit_pos: 0,
        }
    }
}

impl ZlibEncoder for StoredZlibStreamEncoder {
    type Error = ();

    fn encode(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        finish: bool,
    ) -> Result<EncodeProgress, ()> {
        let mut consumed = 0;
        if self.finalized.is_empty() {
            self.buf.extend_from_slice(input);
            consumed = input.len();
            if !finish {
                return Ok(EncodeProgress {
                    consumed,
                    written: 0,
                    status: EncodeStatus::NeedInput,
                });
            }
            let raw = &self.buf;
            let len = raw.len() as u16;
            let nlen = !len;
            self.finalized.push(0x18);
            self.finalized.push(0x19);
            self.finalized.push(0x01);
            self.finalized.extend_from_slice(&len.to_le_bytes());
            self.finalized.extend_from_slice(&nlen.to_le_bytes());
            self.finalized.extend_from_slice(raw);
            let mut s1: u32 = 1;
            let mut s2: u32 = 0;
            for &b in raw {
                s1 = (s1 + u32::from(b)) % 65_521;
                s2 = (s2 + s1) % 65_521;
            }
            let adler = (s2 << 16) | s1;
            self.finalized.extend_from_slice(&adler.to_be_bytes());
            self.header_emitted = true;
        }

        let rem = self.finalized.len() - self.emit_pos;
        let n = rem.min(output.len());
        output[..n].copy_from_slice(&self.finalized[self.emit_pos..self.emit_pos + n]);
        self.emit_pos += n;
        let status = if self.emit_pos == self.finalized.len() {
            EncodeStatus::Finished
        } else {
            EncodeStatus::NeedOutput
        };
        Ok(EncodeProgress {
            consumed,
            written: n,
            status,
        })
    }
}

fn draw_scene<D: DrawTarget<Color = BinaryColor>>(target: &mut D) -> Result<(), D::Error> {
    target.clear(BinaryColor::Off)?;
    target.fill_solid(
        &Rectangle::new(Point::new(3, 2), Size::new(17, 9)),
        BinaryColor::On,
    )?;
    target.fill_solid(
        &Rectangle::new(Point::new(7, 4), Size::new(9, 5)),
        BinaryColor::Off,
    )?;
    target.draw_iter([
        Pixel(Point::new(11, 6), BinaryColor::On),
        Pixel(Point::new(-2, 0), BinaryColor::On),
    ])?;
    Ok(())
}

fn expected_oracle_bytes() -> [u8; 48] {
    let mut fb_bytes = [0u8; 48];
    let mut oracle = [0u8; 48]; // 24x16 @ 1bpp = 3 * 16 = 48 bytes
    let mut fb = Framebuffer::new(&mut fb_bytes, 24, 16, ColorScheme::Mono1Bpp).unwrap();
    let mut target = fb.draw_target_with(|c: BinaryColor| u8::from(c.is_on()));
    draw_scene(&mut target).unwrap();
    fb.pack_layout(FrameLayout::default(), &mut oracle).unwrap();
    oracle
}

#[test]
fn procedural_replay_draw_target_streams_through_image_upload_over_pipe_with_loss() {
    let oracle = expected_oracle_bytes();
    let packer =
        ScanlinePacker::new(24, 16, ColorScheme::Mono1Bpp, FrameLayout::default()).unwrap();
    let total_bytes = packer.total_bytes() as u32;
    assert_eq!(total_bytes, 48);

    let replay_draw = ReplayDrawTargetSource::new(
        0u8,
        |c: BinaryColor| Ok::<u8, ()>(u8::from(c.is_on())),
        |t| draw_scene(t),
    );
    let mut raw_scratch = [0u8; 6]; // tiny 2-row stripe scratch (no 48B framebuffer!)
    let mut pixel_scratch = [0u8; 24]; // 1 scanline of 24 pixels
    let gen = ScanlineUploadGenerator::new_compressed(
        packer,
        &mut raw_scratch,
        replay_draw,
        StoredZlibStreamEncoder::new(),
        ScanlineShape {
            byte_columns: 3,
            rows: 1,
        },
        &mut pixel_scratch,
        true,
    )
    .unwrap();
    // Only 3 replay slots of 12 bytes (`36 B` payload ring!) — `ImageUpload` clamps Pipe window to 3.
    let mut src: SequentialUploadSource<_, 3, 12> = SequentialUploadSource::new(gen);

    let mut engine = ImageUpload::new(
        ImageUploadRequest {
            kind: UpdateKind::Fast,
            width: 24,
            height: 16,
            partial_rect: None,
            baseline: UploadBaseline::None,
            proposed_etag: Some(0xB117),
            compression: CompressionPolicy::Auto,
            uncompressed_size: total_bytes,
        },
        ImageUploadContext::new(
            TransferCapabilities {
                supports_pipe: true,
                supports_compression: true,
                supports_partial: false,
                is_1bpp: true,
            },
            true,
            15, // max_frame = 15 -> 12B payload cap
            DirectSecurity::Plaintext,
            3,
        ),
    )
    .unwrap();

    let mut rx = PipeReceiver::new(PipeReceiverConfig {
        panel_width: 24,
        panel_height: 16,
        expected_frame_bytes: 48,
        max_window: 8,
        max_ack_every: 2,
        max_frame: 15,
        supports_selective_repeat: true,
        supports_compression: true,
        supports_partial: false,
        is_1bpp: true,
        initial_etag: None,
    })
    .unwrap();
    let mut inflater = BoundedZlibInflater::new();
    let mut reorder = [0u8; 128];
    let mut sink = [0u8; 48];
    let mut out = [0u8; 24];
    let mut data_arrivals = 0usize;

    loop {
        match engine.poll_transmit(&mut src, &mut out).unwrap() {
            UploadPoll::Transmit { token, len, .. } => {
                engine.on_write_completed(token, &mut src);
                // Drop the 2nd DATA packet on the wire to prove replay from `SequentialUploadSource`!
                if out[1] == 0x81 {
                    data_arrivals += 1;
                    if data_arrivals == 2 {
                        continue;
                    }
                }
                let mut reply = [0u8; 16];
                let res = rx
                    .handle_frame(
                        &out[..len],
                        &mut inflater,
                        &mut reorder,
                        &mut reply,
                        |off, b| {
                            let s = off as usize;
                            sink[s..s + b.len()].copy_from_slice(b);
                            Ok::<(), ()>(())
                        },
                    )
                    .unwrap();
                if res.reply_len > 0 {
                    engine
                        .on_notification(&reply[..res.reply_len], &mut src)
                        .unwrap();
                }
                if matches!(res.event, PipeReceiveEvent::RefreshRequested { .. }) {
                    let mut ref_reply = [0u8; 8];
                    let ref_res = rx.complete_refresh(true, &mut ref_reply).unwrap();
                    let done = engine
                        .on_notification(&ref_reply[..ref_res.reply_len], &mut src)
                        .unwrap();
                    assert_eq!(done.completed.unwrap().committed_etag, Some(0xB117));
                    break;
                }
            }
            UploadPoll::Wait(_) => {
                engine.on_ack_timeout::<()>().unwrap();
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    assert_eq!(sink, oracle);
}

#[test]
fn procedural_replay_draw_target_recovers_from_direct_compression_refusal_without_zlib_seek() {
    let oracle = expected_oracle_bytes();
    let packer =
        ScanlinePacker::new(24, 16, ColorScheme::Mono1Bpp, FrameLayout::default()).unwrap();
    let replay_draw = ReplayDrawTargetSource::new(
        0u8,
        |c: BinaryColor| Ok::<u8, ()>(u8::from(c.is_on())),
        |t| draw_scene(t),
    );
    let mut raw_scratch = [0u8; 6];
    let mut pixel_scratch = [0u8; 24];
    let gen = ScanlineUploadGenerator::new_compressed(
        packer,
        &mut raw_scratch,
        replay_draw,
        StoredZlibStreamEncoder::new(),
        ScanlineShape {
            byte_columns: 3,
            rows: 1,
        },
        &mut pixel_scratch,
        true, // deterministic ReplayDrawTargetSource supports raw fallback!
    )
    .unwrap();
    let mut src: SequentialUploadSource<_, 1, 16> = SequentialUploadSource::new(gen);
    assert_eq!(
        src.declared_len(od_proto::upload_policy::UploadEncoding::Compressed),
        None
    );
    assert_eq!(
        src.declared_len(od_proto::upload_policy::UploadEncoding::Uncompressed),
        Some(48)
    );

    let mut engine = ImageUpload::new(
        ImageUploadRequest {
            kind: UpdateKind::Full,
            width: 24,
            height: 16,
            partial_rect: None,
            baseline: UploadBaseline::None,
            proposed_etag: Some(0xD117),
            compression: CompressionPolicy::Auto,
            uncompressed_size: 48,
        },
        ImageUploadContext::new(
            TransferCapabilities {
                supports_pipe: false,
                supports_compression: true, // optimistic host fact -> device will refuse!
                supports_partial: false,
                is_1bpp: true,
            },
            true,
            18, // 16-byte raw chunks
            DirectSecurity::Plaintext,
            1,
        ),
    )
    .unwrap();

    // Receiver has `supports_compression: false` -> refuses compressed `CMD_DIRECT_WRITE_START`!
    let mut rx = DirectReceiver::new(DirectReceiverConfig {
        panel_width: 24,
        panel_height: 16,
        expected_frame_bytes: 48,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: true,
        initial_etag: None,
    })
    .unwrap();
    let mut inflater = BoundedZlibInflater::new();
    let mut sink = [0u8; 48];
    let mut out = [0u8; 24];

    loop {
        match engine.poll_transmit(&mut src, &mut out).unwrap() {
            UploadPoll::Transmit { token, len, .. } => {
                engine.on_write_completed(token, &mut src);
                if out[1] == 0x70 && rx.phase() == DirectReceivePhase::Failed {
                    rx.reset();
                }
                let mut reply = [0u8; 16];
                let res = rx
                    .handle_frame(&out[..len], &mut inflater, &mut reply, |off, b| {
                        let s = off as usize;
                        sink[s..s + b.len()].copy_from_slice(b);
                        Ok::<(), ()>(())
                    })
                    .unwrap();
                engine
                    .on_notification(&reply[..res.reply_len], &mut src)
                    .unwrap();
                if matches!(res.event, DirectReceiveEvent::RefreshRequested { .. }) {
                    let mut ref_reply = [0u8; 8];
                    let ref_res = rx.complete_refresh(true, &mut ref_reply).unwrap();
                    let done = engine
                        .on_notification(&ref_reply[..ref_res.reply_len], &mut src)
                        .unwrap()
                        .completed
                        .unwrap();
                    assert!(done.compression_downgraded);
                    assert_eq!(done.committed_etag, Some(0xD117));
                    break;
                }
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    assert_eq!(sink, oracle);
}
