use embedded_graphics_core::{
    pixelcolor::{Gray8, IntoStorage},
    prelude::{DrawTarget, Point},
    Pixel,
};
use od_imaging::{
    pack_plane, ColorScheme, FrameLayout, Framebuffer, PlanePackOptions, ScanlinePacker,
    ScanlineRequest, ScanlineShape, ScanlineSource,
};

fn decode_hex(value: &str) -> Vec<u8> {
    let (pairs, remainder) = value.as_bytes().as_chunks::<2>();
    assert!(remainder.is_empty());
    pairs
        .iter()
        .map(|pair| u8::from_str_radix(core::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

fn assert_wire_bytes(case: &str, path: &str, actual: &[u8], expected: &[u8]) {
    if let Some(index) = actual
        .iter()
        .zip(expected)
        .position(|(actual, expected)| actual != expected)
    {
        panic!(
            "{case} {path}: byte {index} expected {:#04x}, got {:#04x}",
            expected[index], actual[index]
        );
    }
    assert_eq!(actual.len(), expected.len(), "{case} {path}: byte length");
}

struct Raster {
    width: usize,
    pixels: Vec<u8>,
}

impl ScanlineSource for Raster {
    type Error = ();

    fn render_block(
        &mut self,
        plan: &od_imaging::ScanlinePlan,
        request: ScanlineRequest,
        output: &mut [u8],
    ) -> Result<(), Self::Error> {
        for (offset, pixel) in output.iter_mut().enumerate() {
            *pixel = match request.source_pixel(plan, offset) {
                Some((x, y)) => self.pixels[y * self.width + x],
                None => 0,
            };
        }
        Ok(())
    }
}

#[test]
fn pinned_python_encoder_layout_fixtures_match_rust_packer() {
    let fixtures = include_str!("fixtures/python_layout.tsv");
    let mut cases = 0;
    for line in fixtures
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
    {
        let fields: Vec<_> = line.split('\t').collect();
        assert_eq!(fields.len(), 7, "malformed fixture: {line}");
        let name = fields[0];
        let scheme_id: u8 = fields[1].parse().unwrap();
        let scheme = ColorScheme::from_display_config(scheme_id).unwrap();
        let width: usize = fields[2].parse().unwrap();
        let height: usize = fields[3].parse().unwrap();
        let layout_fields: Vec<u16> = fields[4].split(',').map(|n| n.parse().unwrap()).collect();
        assert_eq!(layout_fields.len(), 7, "{name}: layout field count");
        let layout = FrameLayout {
            frame_split: layout_fields[0] as u8,
            frame_scan: layout_fields[1] as u8,
            part_width: layout_fields[2],
            part_stride: layout_fields[3],
            plane_invert: layout_fields[4] as u8,
            pixel_pack: layout_fields[5] as u8,
            row_order: layout_fields[6] as u8,
            ..FrameLayout::default()
        };
        let pixels = decode_hex(fields[5]);
        let mut panel_codes = pixels.clone();
        if scheme == ColorScheme::Spectra6Nibble {
            for code in &mut panel_codes {
                *code = match *code {
                    4 => 5,
                    5 => 6,
                    other => other,
                };
            }
        }
        let expected = decode_hex(fields[6]);
        let (bits, white_code) = match scheme {
            ColorScheme::Mono1Bpp => (1, 1),
            ColorScheme::Bwry2Bpp => (2, 1),
            ColorScheme::Spectra6Nibble | ColorScheme::SevenColor => (4, 1),
            ColorScheme::Gray16Bpp4 => (4, 15),
            _ => panic!("{name}: unexpected fixture scheme {scheme:?}"),
        };
        let plane_bytes = expected.len();
        let mut actual = vec![0; expected.len()];
        let written = pack_plane(
            &panel_codes,
            width,
            height,
            PlanePackOptions {
                bits,
                layout,
                white_code,
                plane: 0,
                plane_count: 1,
            },
            &mut actual[..plane_bytes],
        )
        .unwrap_or_else(|error| panic!("{name}: {error:?}"));
        assert_eq!(written, plane_bytes, "{name}: plane length");
        assert_wire_bytes(name, "plane", &actual, &expected);

        let required = scheme.required_len(width as u16, height as u16).unwrap();
        let mut framebuffer_storage = vec![0; required];
        let mut framebuffer = Framebuffer::new(
            &mut framebuffer_storage,
            width as u16,
            height as u16,
            scheme,
        )
        .unwrap();
        framebuffer
            .draw_target_with(|color: Gray8| color.into_storage())
            .draw_iter(pixels.iter().enumerate().map(|(index, &palette_index)| {
                Pixel(
                    Point::new((index % width) as i32, (index / width) as i32),
                    Gray8::new(palette_index),
                )
            }))
            .unwrap();
        let mut framebuffer_output = vec![0; required];
        let framebuffer_len = framebuffer
            .pack_layout(layout, &mut framebuffer_output)
            .unwrap();
        assert_wire_bytes(
            name,
            "framebuffer output",
            &framebuffer_output[..framebuffer_len],
            &expected,
        );

        let mut source = Raster { width, pixels };
        let mut scanlines =
            ScanlinePacker::new(width as u16, height as u16, scheme, layout).unwrap();
        let cells_per_byte = 8 / scanlines.plan().geometry().cell_bits;
        let mut scratch = vec![0; cells_per_byte];
        let mut one_byte = [0u8; 1];
        let mut scanline_output = Vec::new();
        while !scanlines.is_complete() {
            let count = scanlines
                .write_next(
                    &mut source,
                    ScanlineShape {
                        byte_columns: 1,
                        rows: 1,
                    },
                    &mut scratch,
                    &mut one_byte,
                )
                .unwrap();
            assert!(count > 0, "{name}: scanline packer did not advance");
            scanline_output.extend_from_slice(&one_byte[..count]);
        }
        assert_wire_bytes(name, "scanline output", &scanline_output, &expected);
        cases += 1;
    }
    assert_eq!(cases, 6, "fixture corpus changed; review coverage update");
}

#[test]
fn pinned_python_dual_planes_match_framebuffer_and_scanline_paths() {
    let mut cases = 0;
    for line in include_str!("fixtures/python_dual_plane.tsv")
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
    {
        let fields: Vec<_> = line.split_whitespace().collect();
        assert_eq!(fields.len(), 7);
        let (name, width, height) = (
            fields[0],
            fields[2].parse::<usize>().unwrap(),
            fields[3].parse::<usize>().unwrap(),
        );
        let scheme = ColorScheme::from_display_config(fields[1].parse().unwrap()).unwrap();
        let pixels = decode_hex(fields[4]);
        let expected_plane0 = decode_hex(fields[5]);
        let expected_plane1 = decode_hex(fields[6]);
        assert_eq!(pixels.len(), width * height, "{name}: raster dimensions");

        let mut storage = vec![0; scheme.required_len(width as u16, height as u16).unwrap()];
        let mut framebuffer =
            Framebuffer::new(&mut storage, width as u16, height as u16, scheme).unwrap();
        framebuffer
            .draw_target_with(|color: Gray8| color.into_storage())
            .draw_iter(pixels.iter().enumerate().map(|(index, &palette_index)| {
                Pixel(
                    Point::new((index % width) as i32, (index / width) as i32),
                    Gray8::new(palette_index),
                )
            }))
            .unwrap();
        let mut packed = vec![0; expected_plane0.len() + expected_plane1.len()];
        let written = framebuffer
            .pack_layout(FrameLayout::default(), &mut packed)
            .unwrap();
        assert_eq!(written, packed.len(), "{name}: total plane bytes");
        assert_wire_bytes(
            name,
            "framebuffer plane 0",
            &packed[..expected_plane0.len()],
            &expected_plane0,
        );
        assert_wire_bytes(
            name,
            "framebuffer plane 1",
            &packed[expected_plane0.len()..],
            &expected_plane1,
        );

        let mut source = Raster { width, pixels };
        let mut packer =
            ScanlinePacker::new(width as u16, height as u16, scheme, FrameLayout::default())
                .unwrap();
        let mut scratch = [0; 8];
        let mut output = [0; 1];
        let mut streamed = Vec::new();
        while !packer.is_complete() {
            let count = packer
                .write_next(
                    &mut source,
                    ScanlineShape {
                        byte_columns: 1,
                        rows: 1,
                    },
                    &mut scratch,
                    &mut output,
                )
                .unwrap();
            assert!(count > 0, "{name}: scanline encoder did not advance");
            streamed.extend_from_slice(&output[..count]);
        }
        assert_wire_bytes(name, "scanline plane order", &streamed, &packed);
        cases += 1;
    }
    assert_eq!(cases, 3, "dual-plane Python fixture corpus changed");
}
