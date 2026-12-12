use od_host::zlib::ZlibRsEncoder;
use od_imaging::{
    ColorScheme, CompressedFrameStream, FrameLayout, Framebuffer, ScanlinePacker, ScanlinePlan,
    ScanlineRequest, ScanlineShape, ScanlineSource,
};
use od_proto::generated::wire_constants as wire;
use od_proto::pipe::{PipeEvent, PipeRefreshMode, PipeStartConfig};
use od_proto::pipe_session::PipeSessionEvent;
use od_proto::session::{Outcome, PollResult, Session, TransportEvent};

struct Pattern;
impl ScanlineSource for Pattern {
    type Error = ();
    fn render_block(
        &mut self,
        plan: &ScanlinePlan,
        request: ScanlineRequest,
        pixels: &mut [u8],
    ) -> Result<(), ()> {
        for (index, pixel) in pixels.iter_mut().enumerate() {
            *pixel = request
                .source_pixel(plan, index)
                .map_or(0, |(x, y)| ((x / 3 + y * 5) % 2) as u8);
        }
        Ok(())
    }
}

#[test]
fn pull_render_compress_and_session_upload_match_framebuffer() {
    const WIDTH: u16 = 64;
    const HEIGHT: u16 = 32;
    let layouts = [
        FrameLayout::default(),
        FrameLayout {
            frame_scan: 0b0110,
            ..FrameLayout::default()
        },
        FrameLayout {
            frame_scan: 1,
            ..FrameLayout::default()
        },
    ];
    for layout in layouts {
        let mut framebuffer_bytes = vec![0; usize::from(WIDTH) * usize::from(HEIGHT) / 8];
        let mut framebuffer =
            Framebuffer::new(&mut framebuffer_bytes, WIDTH, HEIGHT, ColorScheme::Mono1Bpp).unwrap();
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                framebuffer
                    .set_pixel(x, y, ((usize::from(x) / 3 + usize::from(y) * 5) % 2) as u8)
                    .unwrap();
            }
        }
        let mut expected = vec![0; usize::from(WIDTH) * usize::from(HEIGHT) / 8];
        let expected_len = framebuffer.pack_layout(layout, &mut expected).unwrap();
        expected.truncate(expected_len);
        let packer = ScanlinePacker::new(WIDTH, HEIGHT, ColorScheme::Mono1Bpp, layout).unwrap();
        let mut raw_scratch = [0; 5];
        let mut pixel_scratch = [0; 32];
        let mut payload = [0; 5];
        let mut source = Pattern;
        let mut encoder = ZlibRsEncoder::new();
        let mut stream = CompressedFrameStream::new(packer, &mut raw_scratch).unwrap();
        let config = PipeStartConfig {
            flags: wire::PIPE_FLAG_COMPRESSED as u8,
            req_window: 4,
            req_ack_every: 1,
            client_max_frame: 8,
            total_size: stream.total_size(),
            partial: None,
        };
        let mut tx = [0; 64];
        let mut reply = [0; 32];
        let mut frame = [0; 64];
        let mut session = Session::new(&mut tx, &mut reply);
        let mut pipe = session
            .start_pipe(config, None, &mut frame, 0, 10_000)
            .unwrap();
        let operation = pipe.operation();
        assert!(matches!(
            pipe.poll(0),
            PollResult::Transmit {
                frame: [0, 0x80, ..],
                ..
            }
        ));
        pipe.on_event(operation, 0, TransportEvent::Sent).unwrap();
        pipe.on_event(
            operation,
            1,
            TransportEvent::Notification(&[0, 0x80, 1, 4, 1, 8, 0, 1]),
        )
        .unwrap();
        let mut encoded = Vec::new();
        let mut now = 2;
        loop {
            let progress = stream
                .next_payload(
                    &mut source,
                    &mut encoder,
                    ScanlineShape {
                        byte_columns: 2,
                        rows: 1,
                    },
                    &mut pixel_scratch,
                    &mut payload,
                )
                .unwrap();
            if progress.written != 0 {
                let index = pipe
                    .queue_data(now, &payload[..progress.written], &mut frame)
                    .unwrap();
                match pipe.poll(now) {
                    PollResult::Transmit { frame, .. } => {
                        assert_eq!(&frame[..3], &[0, 0x81, index.sequence()]);
                        encoded.extend_from_slice(&frame[3..]);
                    }
                    other => panic!("unexpected {other:?}"),
                }
                pipe.on_event(operation, now, TransportEvent::Sent).unwrap();
                let ack = [0, 0x81, index.sequence(), 0xff, 0xff, 0xff, 0xff];
                pipe.on_event(operation, now, TransportEvent::Notification(&ack))
                    .unwrap();
                now += 1;
            }
            if progress.finished {
                break;
            }
        }
        pipe.finish_input();
        pipe.queue_end(now, PipeRefreshMode::Full, Some(77), &mut frame)
            .unwrap();
        assert!(matches!(
            pipe.poll(now),
            PollResult::Transmit {
                frame: [0, 0x82, ..],
                ..
            }
        ));
        pipe.on_event(operation, now, TransportEvent::Sent).unwrap();
        pipe.on_event(operation, now, TransportEvent::Notification(&[0, 0x82]))
            .unwrap();
        assert_eq!(
            pipe.on_event(operation, now, TransportEvent::Notification(&[0, 0x73]))
                .unwrap(),
            PipeSessionEvent::Pipe(PipeEvent::Complete { new_etag: Some(77) })
        );
        assert_eq!(
            pipe.poll(now),
            PollResult::Complete {
                operation,
                outcome: Outcome::Finished
            }
        );
        let mut decoded = vec![0; expected.len() + 1];
        let mut inflater = zlib_rs::Inflate::new(true, 15);
        assert_eq!(
            inflater
                .decompress(&encoded, &mut decoded, zlib_rs::InflateFlush::Finish)
                .unwrap(),
            zlib_rs::Status::StreamEnd
        );
        decoded.truncate(inflater.total_out() as usize);
        assert_eq!(decoded, expected, "layout {layout:?}");
    }
}

#[test]
fn compressed_stream_rejects_an_already_started_packer() {
    let mut packer =
        ScanlinePacker::new(16, 2, ColorScheme::Mono1Bpp, FrameLayout::default()).unwrap();
    let mut pixels = [0; 8];
    let mut packed = [0; 1];
    assert_eq!(
        packer
            .write_next(
                &mut Pattern,
                ScanlineShape {
                    byte_columns: 1,
                    rows: 1
                },
                &mut pixels,
                &mut packed
            )
            .unwrap(),
        1
    );
    assert_eq!(packer.bytes_written(), 1);
    let mut raw = [0; 4];
    assert!(matches!(
        CompressedFrameStream::new(packer, &mut raw),
        Err(od_imaging::CompressedStreamInitError::PackerAlreadyStarted)
    ));
}
