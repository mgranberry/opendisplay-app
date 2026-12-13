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
    direct::{DirectRefreshMode, DirectSecurity, TransferCapabilities},
    direct_session::DirectStart,
    generated::wire_constants as wire,
    session::{Outcome, PollResult, Session, TransportEvent},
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
    let mut tx = [0; 32];
    let mut reply = [0; 16];
    let mut scratch = [0; 32];
    let mut session = Session::new(&mut tx, &mut reply);
    let mut direct = session
        .start_direct(
            DirectStart::Uncompressed,
            DirectSecurity::Plaintext,
            TransferCapabilities {
                supports_pipe: false,
                supports_compression: false,
                supports_partial: false,
                is_1bpp: true,
            },
            &mut scratch,
            0,
            1000,
        )
        .unwrap();
    let operation = direct.operation();
    assert!(matches!(direct.poll(0), PollResult::Transmit { .. }));
    direct.on_event(operation, 0, TransportEvent::Sent).unwrap();
    let start_ack = [
        wire::RESP_ACK as u8,
        wire::RESP_DIRECT_WRITE_START_ACK as u8,
    ];
    direct
        .on_event(
            operation,
            1,
            TransportEvent::Notification(core::hint::black_box(&start_ack)),
        )
        .unwrap();
    direct.queue_data(2, packed, &mut scratch).unwrap();
    let PollResult::Transmit { frame, .. } = direct.poll(2) else {
        panic!("missing Direct DATA")
    };
    let mut delivered = [0; EXPECTED.len()];
    delivered.copy_from_slice(&frame[2..]);
    direct.on_event(operation, 2, TransportEvent::Sent).unwrap();
    direct
        .on_event(
            operation,
            3,
            TransportEvent::Notification(&[
                wire::RESP_ACK as u8,
                wire::RESP_DIRECT_WRITE_DATA_ACK as u8,
            ]),
        )
        .unwrap();
    direct
        .queue_end(4, Some(DirectRefreshMode::Full), None, &mut scratch)
        .unwrap();
    assert!(matches!(direct.poll(4), PollResult::Transmit { .. }));
    direct.on_event(operation, 4, TransportEvent::Sent).unwrap();
    direct
        .on_event(
            operation,
            5,
            TransportEvent::Notification(&[
                wire::RESP_ACK as u8,
                wire::RESP_DIRECT_WRITE_END_ACK as u8,
            ]),
        )
        .unwrap();
    direct
        .on_event(
            operation,
            6,
            TransportEvent::Notification(&[
                wire::RESP_ACK as u8,
                wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
            ]),
        )
        .unwrap();
    assert_eq!(
        direct.poll(6),
        PollResult::Complete {
            operation,
            outcome: Outcome::Finished
        }
    );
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
