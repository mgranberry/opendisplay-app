//! Large-frame integration coverage for the pull renderer. The image backing and
//! round-trip oracle are deliberately test-only "cheater" buffers; the measured
//! sender workspace is the explicit scratch passed to the production APIs.

use od_host::zlib::ZlibRsEncoder;
use od_imaging::{
    ColorScheme, CompressedFrameStream, FrameLayout, ScanlinePacker, ScanlinePlan, ScanlineRequest,
    ScanlineShape, ScanlineSource,
};

const WIDTH: usize = 640;
const HEIGHT: usize = 480;
const ROW_BYTES: usize = WIDTH / 8;
const FRAME_BYTES: usize = ROW_BYTES * HEIGHT;
const STRIPE_BYTE_COLUMNS: usize = 10;
const STRIPE_PIXELS: usize = STRIPE_BYTE_COLUMNS * 8;
const PAYLOAD_BYTES: usize = 128;

struct CheaterImage<'a> {
    pixels: &'a [u8],
    max_requested_pixels: usize,
}

impl ScanlineSource for CheaterImage<'_> {
    type Error = ();

    fn render_block(
        &mut self,
        plan: &ScanlinePlan,
        request: ScanlineRequest,
        pixels: &mut [u8],
    ) -> Result<(), Self::Error> {
        self.max_requested_pixels = self.max_requested_pixels.max(request.pixel_count());
        for (index, pixel) in pixels.iter_mut().enumerate() {
            *pixel = request
                .source_pixel(plan, index)
                .map_or(0, |(x, y)| self.pixels[y * WIDTH + x]);
        }
        Ok(())
    }
}

#[test]
fn large_mono_frame_scanline_compresses_and_roundtrips_with_bounded_workspace() {
    // Test-only backing models an image held in external storage. It is not
    // copied into the scanline packer or stream.
    let image: Vec<u8> = (0..WIDTH * HEIGHT)
        .map(|index| ((index * 17 + index / WIDTH * 3) % 11 < 5) as u8)
        .collect();
    let mut source = CheaterImage {
        pixels: &image,
        max_requested_pixels: 0,
    };
    let packer = ScanlinePacker::new(
        WIDTH as u16,
        HEIGHT as u16,
        ColorScheme::Mono1Bpp,
        FrameLayout::default(),
    )
    .unwrap();

    // Sender-owned data workspaces: one packed row, one row of palette values,
    // and a small transport payload. The encoder's backend state is separate.
    let mut raw_scratch = [0; STRIPE_BYTE_COLUMNS];
    let mut pixel_scratch = [0; STRIPE_PIXELS];
    let mut payload = [0; PAYLOAD_BYTES];
    let mut stream = CompressedFrameStream::new(packer, &mut raw_scratch).unwrap();
    assert_eq!(stream.total_size(), FRAME_BYTES as u32);
    let mut encoder = ZlibRsEncoder::new();
    let mut compressed_oracle = Vec::new();

    loop {
        let progress = stream
            .next_payload(
                &mut source,
                &mut encoder,
                ScanlineShape {
                    byte_columns: STRIPE_BYTE_COLUMNS,
                    rows: 1,
                },
                &mut pixel_scratch,
                &mut payload,
            )
            .unwrap();
        compressed_oracle.extend_from_slice(&payload[..progress.written]);
        if progress.finished {
            break;
        }
    }

    assert_eq!(source.max_requested_pixels, STRIPE_PIXELS);
    assert_eq!(raw_scratch.len() + pixel_scratch.len() + payload.len(), 218);

    // Test-only receiver/oracle buffer checks that the streamed compressed bytes
    // reconstruct the exact packed panel frame.
    let mut decoded_oracle = vec![0; FRAME_BYTES];
    let mut inflater = zlib_rs::Inflate::new(true, 15);
    assert_eq!(
        inflater
            .decompress(
                &compressed_oracle,
                &mut decoded_oracle,
                zlib_rs::InflateFlush::Finish,
            )
            .unwrap(),
        zlib_rs::Status::StreamEnd
    );
    assert_eq!(inflater.total_out(), FRAME_BYTES as u64);

    let mut expected = vec![0; FRAME_BYTES];
    for y in 0..HEIGHT {
        for x_byte in 0..ROW_BYTES {
            for bit in 0..8 {
                let x = x_byte * 8 + bit;
                expected[y * ROW_BYTES + x_byte] |= image[y * WIDTH + x] << (7 - bit);
            }
        }
    }
    assert_eq!(decoded_oracle, expected);
}
