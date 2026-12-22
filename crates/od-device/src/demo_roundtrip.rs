// OD-70 mono_odd, from python_layout.tsv.
const WIDTH: u16 = 9;
const HEIGHT: u16 = 3;
const PIXELS: [u8; 27] = [
    0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0,
];
const EXPECTED: [u8; 6] = [0x55, 0, 0xff, 0x80, 0x55, 0];

use od_imaging::{
    ColorScheme, FrameLayout, ScanlinePacker, ScanlinePlan, ScanlineRequest, ScanlineShape,
    ScanlineSource,
};
use od_proto::{
    direct::{DirectSecurity, TransferCapabilities},
    generated::wire_constants as wire,
    image_upload::{
        ImageUpload, ImageUploadContext, ImageUploadRequest, RandomAccessSourceState, UploadPoll,
    },
    upload_policy::{CompressionPolicy, UpdateKind, UploadBaseline},
};

struct Raster<'a>(&'a [u8; 27]);

impl ScanlineSource for Raster<'_> {
    type Error = core::convert::Infallible;

    fn render_block(
        &mut self,
        plan: &ScanlinePlan,
        request: ScanlineRequest,
        output: &mut [u8],
    ) -> Result<(), Self::Error> {
        for (cell, pixel) in output.iter_mut().enumerate() {
            *pixel = request
                .source_pixel(plan, cell)
                .map_or(0, |(x, y)| self.0[y * usize::from(WIDTH) + x]);
        }
        Ok(())
    }
}

fn pack(pixels: &[u8; PIXELS.len()]) -> [u8; EXPECTED.len()] {
    let mut raster = Raster(pixels);
    let mut packer =
        ScanlinePacker::new(WIDTH, HEIGHT, ColorScheme::Mono1Bpp, FrameLayout::default()).unwrap();
    let mut packed = [0; EXPECTED.len()];
    let mut pixels = [0; 8];
    let mut written = 0;
    while !packer.is_complete() {
        let count = packer
            .write_next(
                &mut raster,
                ScanlineShape {
                    byte_columns: 1,
                    rows: 1,
                },
                &mut pixels,
                &mut packed[written..],
            )
            .unwrap();
        assert!(count > 0);
        written += count;
    }
    assert_eq!(written, packed.len());
    packed
}

fn send(packed: &[u8; EXPECTED.len()]) -> [u8; EXPECTED.len()] {
    let mut upload = ImageUpload::new(
        ImageUploadRequest {
            kind: UpdateKind::Full,
            width: WIDTH,
            height: HEIGHT,
            partial_rect: None,
            baseline: UploadBaseline::None,
            proposed_etag: None,
            compression: CompressionPolicy::ForceUncompressed,
            uncompressed_size: EXPECTED.len() as u32,
        },
        ImageUploadContext::new(
            TransferCapabilities {
                supports_pipe: false,
                supports_compression: false,
                supports_partial: false,
                is_1bpp: true,
            },
            false,
            32,
            DirectSecurity::Plaintext,
            1,
        ),
    )
    .unwrap();
    let mut source_state = RandomAccessSourceState::new();
    let mut scratch = [0u8; 32];

    let UploadPoll::Transmit { token, len, .. } = upload
        .poll_transmit(
            &mut source_state.bind_slices(Some(packed), None),
            &mut scratch,
        )
        .unwrap()
    else {
        panic!("missing Direct START")
    };
    assert_eq!(&scratch[..len], &[0x00, wire::CMD_DIRECT_WRITE_START as u8]);
    upload.on_write_completed(token, &mut source_state.bind_slices(Some(packed), None));
    let mut ack_buf = [0u8; 2];
    let n = od_proto::response::ResponseEncoder::encode_ack(
        wire::CommandOpcode(wire::CMD_DIRECT_WRITE_START as u16),
        &[],
        &mut ack_buf,
    )
    .unwrap();
    upload
        .on_notification(
            core::hint::black_box(&ack_buf[..n]),
            &mut source_state.bind_slices(Some(packed), None),
        )
        .unwrap();

    let UploadPoll::Transmit { token, len, .. } = upload
        .poll_transmit(
            &mut source_state.bind_slices(Some(packed), None),
            &mut scratch,
        )
        .unwrap()
    else {
        panic!("missing Direct DATA")
    };
    let mut delivered = [0; EXPECTED.len()];
    delivered.copy_from_slice(&scratch[2..len]);
    upload.on_write_completed(token, &mut source_state.bind_slices(Some(packed), None));
    let n = od_proto::response::ResponseEncoder::encode_ack(
        wire::CommandOpcode(wire::CMD_DIRECT_WRITE_DATA as u16),
        &[],
        &mut ack_buf,
    )
    .unwrap();
    upload
        .on_notification(
            &ack_buf[..n],
            &mut source_state.bind_slices(Some(packed), None),
        )
        .unwrap();

    let UploadPoll::Transmit { token, len, .. } = upload
        .poll_transmit(
            &mut source_state.bind_slices(Some(packed), None),
            &mut scratch,
        )
        .unwrap()
    else {
        panic!("missing Direct END")
    };
    assert_eq!(&scratch[..2], &[0x00, wire::CMD_DIRECT_WRITE_END as u8]);
    assert!(len >= 2);
    upload.on_write_completed(token, &mut source_state.bind_slices(Some(packed), None));
    let n = od_proto::response::ResponseEncoder::encode_ack(
        wire::CommandOpcode(wire::CMD_DIRECT_WRITE_END as u16),
        &[],
        &mut ack_buf,
    )
    .unwrap();
    upload
        .on_notification(
            &ack_buf[..n],
            &mut source_state.bind_slices(Some(packed), None),
        )
        .unwrap();
    let n = od_proto::response::ResponseEncoder::encode_refresh_success(&mut ack_buf).unwrap();
    let done = upload
        .on_notification(
            &ack_buf[..n],
            &mut source_state.bind_slices(Some(packed), None),
        )
        .unwrap();
    assert!(done.completed.is_some());
    delivered
}

/// Interpret the identity-layout, one-bit Direct payload as displayed pixels.
fn render(frame: &[u8; EXPECTED.len()]) -> [u8; PIXELS.len()] {
    let mut pixels = [0; PIXELS.len()];
    let row_bytes = usize::from(WIDTH).div_ceil(8);
    for y in 0..usize::from(HEIGHT) {
        for x in 0..usize::from(WIDTH) {
            pixels[y * usize::from(WIDTH) + x] = (frame[y * row_bytes + x / 8] >> (7 - x % 8)) & 1;
        }
    }
    pixels
}

pub struct RoundTrip {
    pub first: [u8; EXPECTED.len()],
    pub second: [u8; EXPECTED.len()],
    pub rendered: [u8; PIXELS.len()],
    pub matches: bool,
}

pub fn run() -> RoundTrip {
    let input = core::hint::black_box(&PIXELS);
    let first = send(&pack(input));
    let rendered = render(&first);
    let second = send(&pack(&rendered));
    let second_rendered = render(&second);
    let matches =
        first == EXPECTED && rendered == *input && second == first && second_rendered == rendered;
    RoundTrip {
        first,
        second,
        rendered,
        matches,
    }
}
