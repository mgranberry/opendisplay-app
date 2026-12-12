use embedded_graphics_core::{
    pixelcolor::{Gray8, IntoStorage},
    prelude::{DrawTarget, Point},
    Pixel,
};
use od_imaging::{ColorScheme, Framebuffer, FramebufferError};

const WIDTH: usize = 17;
const HEIGHT: usize = 3;
const BITS_PER_BYTE: usize = 8;

struct SchemeCase {
    scheme: ColorScheme,
    bits_per_pixel: usize,
    planes: usize,
    palette_len: usize,
    // Expected wire code indexed by palette index, then plane. Independent of
    // the production palette mapper and packing helpers.
    codes: Vec<[u8; 2]>,
}

fn cases() -> [SchemeCase; 8] {
    [
        SchemeCase {
            scheme: ColorScheme::Mono1Bpp,
            bits_per_pixel: 1,
            planes: 1,
            palette_len: 2,
            codes: vec![[0, 0], [1, 0]],
        },
        SchemeCase {
            scheme: ColorScheme::BwrDualPlane,
            bits_per_pixel: 1,
            planes: 2,
            palette_len: 4,
            codes: vec![[0, 0], [1, 0], [1, 1], [0, 0]],
        },
        SchemeCase {
            scheme: ColorScheme::BwyDualPlane,
            bits_per_pixel: 1,
            planes: 2,
            palette_len: 4,
            codes: vec![[0, 0], [1, 0], [0, 1], [0, 0]],
        },
        SchemeCase {
            scheme: ColorScheme::Bwry2Bpp,
            bits_per_pixel: 2,
            planes: 1,
            palette_len: 4,
            codes: vec![[0, 0], [1, 0], [2, 0], [3, 0]],
        },
        SchemeCase {
            scheme: ColorScheme::Spectra6Nibble,
            bits_per_pixel: 4,
            planes: 1,
            palette_len: 6,
            codes: vec![[0, 0], [1, 0], [2, 0], [3, 0], [5, 0], [6, 0]],
        },
        SchemeCase {
            scheme: ColorScheme::Gray4Bpp2,
            bits_per_pixel: 1,
            planes: 2,
            palette_len: 4,
            codes: vec![[1, 1], [1, 0], [0, 1], [0, 0]],
        },
        SchemeCase {
            scheme: ColorScheme::Gray16Bpp4,
            bits_per_pixel: 4,
            planes: 1,
            palette_len: 16,
            codes: vec![
                [0, 0],
                [1, 0],
                [2, 0],
                [3, 0],
                [4, 0],
                [5, 0],
                [6, 0],
                [7, 0],
                [8, 0],
                [9, 0],
                [10, 0],
                [11, 0],
                [12, 0],
                [13, 0],
                [14, 0],
                [15, 0],
            ],
        },
        SchemeCase {
            scheme: ColorScheme::SevenColor,
            bits_per_pixel: 4,
            planes: 1,
            palette_len: 7,
            codes: vec![[0, 0], [1, 0], [2, 0], [3, 0], [4, 0], [5, 0], [6, 0]],
        },
    ]
}

fn expected_frame(case: &SchemeCase, pixels: &[u8]) -> Vec<u8> {
    let row_bytes = (WIDTH * case.bits_per_pixel).div_ceil(BITS_PER_BYTE);
    let plane_bytes = row_bytes * HEIGHT;
    let mut expected = vec![0; plane_bytes * case.planes];
    let cells_per_byte = 8 / case.bits_per_pixel;
    let value_mask = (1u8 << case.bits_per_pixel) - 1;

    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let palette_index = usize::from(pixels[y * WIDTH + x]);
            for plane in 0..case.planes {
                let byte = plane * plane_bytes + y * row_bytes + x / cells_per_byte;
                let shift = 8 - case.bits_per_pixel * (x % cells_per_byte + 1);
                expected[byte] |= (case.codes[palette_index][plane] & value_mask) << shift;
            }
        }
    }
    expected
}

#[test]
fn all_schemes_match_independent_draw_and_storage_vectors() {
    for case in cases() {
        let required = (WIDTH * case.bits_per_pixel).div_ceil(BITS_PER_BYTE) * HEIGHT * case.planes;
        let pixels: Vec<u8> = (0..WIDTH * HEIGHT)
            .map(|i| (i % case.palette_len) as u8)
            .collect();

        let mut too_short = vec![0xa5; required - 1];
        assert!(
            matches!(
                Framebuffer::new(&mut too_short, WIDTH as u16, HEIGHT as u16, case.scheme),
                Err(FramebufferError::BufferTooSmall {
                    required: actual_required,
                    available
                }) if actual_required == required && available == required - 1
            ),
            "one-byte-short buffer for {:?}",
            case.scheme
        );
        assert!(too_short.iter().all(|byte| *byte == 0xa5));

        let mut exact = vec![0xa5; required];
        {
            let framebuffer =
                Framebuffer::new(&mut exact, WIDTH as u16, HEIGHT as u16, case.scheme).unwrap();
            assert_eq!(framebuffer.as_bytes().len(), required);
        }

        let mut storage = vec![0xa5; required + 3];
        {
            let mut framebuffer =
                Framebuffer::new(&mut storage, WIDTH as u16, HEIGHT as u16, case.scheme).unwrap();
            framebuffer
                .draw_target_with(|color: Gray8| color.into_storage())
                .draw_iter(pixels.iter().enumerate().map(|(i, index)| {
                    Pixel(
                        Point::new((i % WIDTH) as i32, (i / WIDTH) as i32),
                        Gray8::new(*index),
                    )
                }))
                .unwrap();

            // Negative and right/bottom edge points must be ignored safely.
            framebuffer
                .draw_target_with(|color: Gray8| color.into_storage())
                .draw_iter([
                    Pixel(Point::new(-1, 0), Gray8::new(u8::MAX)),
                    Pixel(Point::new(0, -1), Gray8::new(u8::MAX)),
                    Pixel(Point::new(WIDTH as i32, 0), Gray8::new(u8::MAX)),
                    Pixel(Point::new(0, HEIGHT as i32), Gray8::new(u8::MAX)),
                    Pixel(Point::new(i32::MIN, i32::MAX), Gray8::new(u8::MAX)),
                ])
                .unwrap();
            assert_eq!(framebuffer.as_bytes().len(), required);
            assert_eq!(
                framebuffer.as_bytes(),
                expected_frame(&case, &pixels),
                "packed pixels for {:?}",
                case.scheme
            );
        }
        assert!(
            storage[required..].iter().all(|byte| *byte == 0xa5),
            "oversized suffix for {:?}",
            case.scheme
        );
    }
}

#[test]
fn invalid_palette_mapping_returns_error_and_zero_dimensions_are_rejected() {
    let mut storage = [0xa5; 4];
    let mut framebuffer = Framebuffer::new(&mut storage, 2, 1, ColorScheme::Mono1Bpp).unwrap();
    let error = framebuffer
        .draw_target_with(|_: Gray8| 2)
        .draw_iter([Pixel(Point::new(0, 0), Gray8::new(0))])
        .unwrap_err();
    assert_eq!(
        error,
        FramebufferError::InvalidPaletteIndex {
            index: 2,
            scheme: ColorScheme::Mono1Bpp
        }
    );
    assert!(matches!(
        Framebuffer::new(&mut [], 0, 1, ColorScheme::Mono1Bpp),
        Err(FramebufferError::ZeroDimension)
    ));
}
