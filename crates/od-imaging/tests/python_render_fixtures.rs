use embedded_graphics_core::{
    pixelcolor::{Gray8, IntoStorage},
    prelude::{DrawTarget, Point},
    Pixel,
};
use od_imaging::{
    pack_plane, resolve_layout, ColorProfile, ColorScheme, DisplayRect, FrameLayout, Framebuffer,
    PatchedScanlineSource, PlanePackOptions, RegionScope, ReplayDrawTargetSource, ScanlinePacker,
    ScanlineRequest, ScanlineShape, ScanlineSource,
};
use od_proto::{
    config::{encode_config, FlexEnvelope},
    generated::tlv_schema::{DisplayConfig, DisplayMode},
};

fn decode_hex(value: &str) -> Vec<u8> {
    let (pairs, remainder) = value.as_bytes().as_chunks::<2>();
    assert!(remainder.is_empty());
    pairs
        .iter()
        .map(|pair| u8::from_str_radix(core::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

fn format_wire_diff(case: &str, path: &str, actual: &[u8], expected: &[u8]) -> Option<String> {
    if let Some(index) = actual
        .iter()
        .zip(expected)
        .position(|(actual, expected)| actual != expected)
    {
        return Some(format!(
            "{case} {path}: byte {index} expected {:#04x}, got {:#04x}",
            expected[index], actual[index]
        ));
    }
    if actual.len() != expected.len() {
        return Some(format!(
            "{case} {path}: byte length expected {}, got {}",
            expected.len(),
            actual.len()
        ));
    }
    None
}

fn assert_wire_bytes(case: &str, path: &str, actual: &[u8], expected: &[u8]) {
    if let Some(msg) = format_wire_diff(case, path, actual, expected) {
        panic!("{msg}");
    }
}

fn parse_layout_csv(case: &str, csv: &str) -> FrameLayout {
    let layout_fields: Vec<u16> = csv.split(',').map(|n| n.parse().unwrap()).collect();
    assert_eq!(layout_fields.len(), 7, "{case}: layout field count");
    FrameLayout {
        frame_split: layout_fields[0] as u8,
        frame_scan: layout_fields[1] as u8,
        part_width: layout_fields[2],
        part_stride: layout_fields[3],
        plane_invert: layout_fields[4] as u8,
        pixel_pack: layout_fields[5] as u8,
        row_order: layout_fields[6] as u8,
        ..FrameLayout::default()
    }
}

#[derive(Clone)]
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

struct StripeSweepCase<'a> {
    case: &'a str,
    width: u16,
    height: u16,
    scheme: ColorScheme,
    layout: FrameLayout,
    profile: Option<ColorProfile<'a>>,
    pixels: &'a [u8],
    expected_wire: &'a [u8],
}

/// Sweep `ScanlinePacker` across 1-row, odd-row, prime-stripe, and full-plane
/// `(ScanlineShape, output_chunk_len)` boundaries and verify every pull stream
/// matches the pinned Python wire expectation byte-for-byte.
fn assert_multi_stripe_scanline_sweeps(spec: StripeSweepCase<'_>) {
    let StripeSweepCase {
        case,
        width,
        height,
        scheme,
        layout,
        profile,
        pixels,
        expected_wire,
    } = spec;
    let base_packer = match profile {
        Some(p) => ScanlinePacker::new_for_profile(p, 0).unwrap(),
        None => ScanlinePacker::new(width, height, scheme, layout).unwrap(),
    };
    let geo = base_packer.plan().geometry();
    let cells_per_byte = 8 / geo.cell_bits;
    let max_cols = geo.bytes_per_part.max(1);
    let max_rows = usize::from(height).max(1);

    let sweep_configs: &[(usize, usize, usize, &str)] = &[
        (1, 1, 1, "1x1_out1"),
        (max_cols, 1, 7, "1row_full_out7"),
        (2, 3, 5, "odd_2x3_out5"),
        (3, 5, 11, "prime_3x5_out11"),
        (5, 7, 13, "prime_5x7_out13"),
        (max_cols, max_rows, expected_wire.len().max(1), "full_plane"),
    ];

    for &(req_cols, req_rows, out_chunk, label) in sweep_configs {
        let mut packer = match profile {
            Some(p) => ScanlinePacker::new_for_profile(p, 0).unwrap(),
            None => ScanlinePacker::new(width, height, scheme, layout).unwrap(),
        };
        let shape = ScanlineShape {
            byte_columns: req_cols.max(1),
            rows: req_rows.max(1),
        };
        let mut scratch = vec![0u8; shape.byte_columns * shape.rows * cells_per_byte];
        let mut out_buf = vec![0u8; out_chunk.max(1)];
        let mut source = Raster {
            width: usize::from(width),
            pixels: pixels.to_vec(),
        };
        let mut streamed = Vec::with_capacity(expected_wire.len());
        while !packer.is_complete() {
            let count = packer
                .write_next(&mut source, shape, &mut scratch, &mut out_buf)
                .unwrap_or_else(|e| panic!("{case} {label}: {e:?}"));
            assert!(count > 0, "{case} {label}: scanline packer did not advance");
            streamed.extend_from_slice(&out_buf[..count]);
        }
        assert_wire_bytes(case, label, &streamed, expected_wire);
    }

    // Also exercise ReplayDrawTargetSource across a prime 3x5 stripe + 7-byte output buffer
    // to verify DrawTarget stripe replay matches the pinned Python wire output!
    if profile.is_none() {
        let w = usize::from(width);
        let mut replay_src = ReplayDrawTargetSource::new(
            0,
            |color: Gray8| Ok::<u8, ()>(color.into_storage()),
            |target| {
                target.draw_iter(pixels.iter().enumerate().map(|(index, &idx)| {
                    Pixel(
                        Point::new((index % w) as i32, (index / w) as i32),
                        Gray8::new(idx),
                    )
                }))
            },
        );
        let mut packer = ScanlinePacker::new(width, height, scheme, layout).unwrap();
        let shape = ScanlineShape {
            byte_columns: 3,
            rows: 5,
        };
        let mut scratch = vec![0u8; 3 * 5 * cells_per_byte];
        let mut out_buf = [0u8; 7];
        let mut streamed = Vec::with_capacity(expected_wire.len());
        while !packer.is_complete() {
            let count = packer
                .write_next(&mut replay_src, shape, &mut scratch, &mut out_buf)
                .unwrap();
            streamed.extend_from_slice(&out_buf[..count]);
        }
        assert!(replay_src.replay_count() > 0);
        assert_wire_bytes(
            case,
            "replay_draw_target_prime_3x5",
            &streamed,
            expected_wire,
        );
    }
}

fn build_profile_config(
    width: u16,
    height: u16,
    scheme_id: u8,
    panel_ic: u16,
    layout: FrameLayout,
    out_buf: &mut [u8; 160],
) -> usize {
    const CONFIG_ID: u8 = DisplayConfig::<[u8; 46]>::ID;
    const MODE_ID: u8 = DisplayMode::<'static>::ID;
    const DISPLAY_LEN: usize = DisplayConfig::<[u8; 46]>::HEAD_LEN;
    const MODE_LEN: usize = DisplayMode::<'static>::HEAD_LEN;

    let mut packets = [0u8; 128];
    let mut cursor = 0usize;
    packets[cursor + 1] = CONFIG_ID;
    let mut disp = DisplayConfig::zeroed_in(
        (&mut packets[cursor + 2..cursor + 2 + DISPLAY_LEN])
            .try_into()
            .unwrap(),
    );
    disp.set_instance_number(0);
    disp.set_panel_ic_type(panel_ic);
    disp.set_pixel_width(width);
    disp.set_pixel_height(height);
    disp.set_color_scheme(scheme_id);
    disp.set_frame_split(layout.frame_split);
    disp.set_frame_scan(layout.frame_scan);
    disp.set_part_width(layout.part_width);
    disp.set_part_stride(layout.part_stride);
    disp.set_plane_invert(layout.plane_invert);
    disp.set_pixel_pack(layout.pixel_pack);
    disp.set_row_order(layout.row_order);
    cursor += 2 + DISPLAY_LEN;

    let body_len = MODE_LEN + 2;
    packets[cursor + 1] = MODE_ID;
    packets[cursor + 2..cursor + 4].copy_from_slice(&(body_len as u16).to_le_bytes());
    let body = cursor + 4;
    packets[body] = 0; // instance 0
    packets[body + 1] = 0; // mode 0
    packets[body + 2..body + 6].copy_from_slice(b"full");
    packets[body + 14] = 0xff; // COLOR_SCHEME_INHERIT
    packets[body + 15] = 1; // 1 pass
    packets[body + 35..body + 37].copy_from_slice(&2u16.to_le_bytes());
    packets[body + MODE_LEN..body + MODE_LEN + 2].copy_from_slice(&[0x00, 0x03]); // Image escape
    cursor += 4 + body_len;

    encode_config(&packets[..cursor], out_buf).unwrap()
}

#[test]
fn pinned_python_encoder_layout_fixtures_match_rust_packer_and_multi_stripe_sweeps() {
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
        let layout = parse_layout_csv(name, fields[4]);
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
        let mut framebuffer_output = vec![0; expected.len()];
        let framebuffer_len = framebuffer
            .pack_layout(layout, &mut framebuffer_output)
            .unwrap();
        assert_wire_bytes(
            name,
            "framebuffer output",
            &framebuffer_output[..framebuffer_len],
            &expected,
        );

        assert_multi_stripe_scanline_sweeps(StripeSweepCase {
            case: name,
            width: width as u16,
            height: height as u16,
            scheme,
            layout,
            profile: None,
            pixels: &pixels,
            expected_wire: &expected,
        });
        cases += 1;
    }
    assert_eq!(cases, 11, "fixture corpus changed; review coverage update");
}

#[test]
fn pinned_python_dual_planes_match_framebuffer_profile_and_multi_stripe_sweeps() {
    let mut cases = 0;
    for line in include_str!("fixtures/python_dual_plane.tsv")
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
    {
        let fields: Vec<_> = line.split_whitespace().collect();
        assert!(
            fields.len() == 7 || fields.len() == 9,
            "malformed dual-plane fixture: {line}"
        );
        let (name, scheme_id, width, height) = (
            fields[0],
            fields[1].parse::<u8>().unwrap(),
            fields[2].parse::<usize>().unwrap(),
            fields[3].parse::<usize>().unwrap(),
        );
        let scheme = ColorScheme::from_display_config(scheme_id).unwrap();
        let pixels = decode_hex(fields[4]);
        let expected_plane0 = decode_hex(fields[5]);
        let expected_plane1 = decode_hex(fields[6]);
        let layout = if fields.len() == 9 {
            parse_layout_csv(name, fields[7])
        } else {
            FrameLayout::default()
        };
        let panel_ic = if fields.len() == 9 {
            fields[8].parse::<u16>().unwrap()
        } else {
            0
        };
        assert_eq!(pixels.len(), width * height, "{name}: raster dimensions");

        let mut expected_combined =
            Vec::with_capacity(expected_plane0.len() + expected_plane1.len());
        expected_combined.extend_from_slice(&expected_plane0);
        expected_combined.extend_from_slice(&expected_plane1);

        let mut cfg_buf = [0u8; 160];
        let profile_env = if panel_ic != 0 {
            let n = build_profile_config(
                width as u16,
                height as u16,
                scheme_id,
                panel_ic,
                layout,
                &mut cfg_buf,
            );
            Some(FlexEnvelope::parse_validated(&cfg_buf[..n]).unwrap())
        } else {
            None
        };
        let profile = profile_env
            .as_ref()
            .map(|env| ColorProfile::from_flex(env, 0, 0).unwrap());

        let mut storage = vec![0; scheme.required_len(width as u16, height as u16).unwrap()];
        let mut packed = vec![0; expected_combined.len()];
        let written = if let Some(prof) = profile {
            let mut framebuffer = Framebuffer::new_for_profile(&mut storage, prof).unwrap();
            framebuffer
                .draw_profile_target(prof, 0, |color: Gray8| color.into_storage())
                .unwrap()
                .draw_iter(pixels.iter().enumerate().map(|(index, &palette_index)| {
                    Pixel(
                        Point::new((index % width) as i32, (index / width) as i32),
                        Gray8::new(palette_index),
                    )
                }))
                .unwrap();
            framebuffer.pack_profile_layout(prof, &mut packed).unwrap()
        } else {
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
            framebuffer.pack_layout(layout, &mut packed).unwrap()
        };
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

        assert_multi_stripe_scanline_sweeps(StripeSweepCase {
            case: name,
            width: width as u16,
            height: height as u16,
            scheme,
            layout,
            profile,
            pixels: &pixels,
            expected_wire: &expected_combined,
        });
        cases += 1;
    }
    assert_eq!(cases, 6, "dual-plane Python fixture corpus changed");
}

#[test]
fn patched_scanline_source_and_rejected_layout_combinations_match_python_rules() {
    // 1. PatchedScanlineSource overlaying a sub-rectangle onto a zeroed base scene matches
    //    the pinned Python `spectra_odd_width` (9x3) wire output across prime 2x2 stripes!
    let line = include_str!("fixtures/python_layout.tsv")
        .lines()
        .find(|l| l.starts_with("spectra_odd_width\t"))
        .unwrap();
    let cols: Vec<_> = line.split('\t').collect();
    let pixels = decode_hex(cols[5]);
    let expected = decode_hex(cols[6]);

    let base = Raster {
        width: 9,
        pixels: vec![0u8; 27],
    };
    let patch_rect = DisplayRect {
        x: 0,
        y: 0,
        w: 9,
        h: 3,
    };
    let mut scope_buf = [patch_rect; 1];
    let scope = RegionScope::normalize(&[patch_rect], 9, 3, &mut scope_buf).unwrap();
    let patch = Raster { width: 9, pixels };
    let mut prior_scratch = [0u8; 2 * 2 * 2];
    let mut patched = PatchedScanlineSource::new(scope, patch, Some(base), &mut prior_scratch);
    let mut packer =
        ScanlinePacker::new(9, 3, ColorScheme::Spectra6Nibble, FrameLayout::default()).unwrap();
    let mut scratch = [0u8; 2 * 2 * 2];
    let mut out_buf = [0u8; 5];
    let mut streamed = Vec::new();
    while !packer.is_complete() {
        let n = packer
            .write_next(
                &mut patched,
                ScanlineShape {
                    byte_columns: 2,
                    rows: 2,
                },
                &mut scratch,
                &mut out_buf,
            )
            .unwrap();
        streamed.extend_from_slice(&out_buf[..n]);
    }
    assert_wire_bytes(
        "spectra_odd_width",
        "patched_scanline_2x2",
        &streamed,
        &expected,
    );

    // 2. Illegal layout combinations rejected by py-opendisplay are also rejected by Rust resolve_layout:
    // - row_order INTERLEAVE (2) + pixel_pack NIBBLE (1)
    assert!(resolve_layout(
        FrameLayout {
            pixel_pack: 1,
            row_order: 2,
            ..FrameLayout::default()
        },
        2,
        12,
        6,
        1,
    )
    .is_err());
    // - row_order INTERLEAVE (2) on 4-bit scheme
    assert!(resolve_layout(
        FrameLayout {
            row_order: 2,
            ..FrameLayout::default()
        },
        4,
        12,
        6,
        1,
    )
    .is_err());
    // - row_order INTERLEAVE (2) when width is not a multiple of 4 (`11x6`)
    assert!(resolve_layout(
        FrameLayout {
            row_order: 2,
            ..FrameLayout::default()
        },
        2,
        11,
        6,
        1,
    )
    .is_err());
    // - frame_split HALVES (1) on a 2-plane scheme (`planes = 2`)
    assert!(resolve_layout(
        FrameLayout {
            frame_split: 1,
            ..FrameLayout::default()
        },
        1,
        16,
        8,
        2,
    )
    .is_err());

    // 3. Diagnostic formatter pinpoints exact byte index and length mismatches (`OD-100` step 5).
    let mut perturbed = expected.clone();
    perturbed[3] ^= 0x01;
    let msg = format_wire_diff("spectra_odd_width", "probe", &perturbed, &expected)
        .expect("perturbed wire byte must report diagnostic");
    assert!(msg.contains("spectra_odd_width probe: byte 3 expected"));
    let msg_len = format_wire_diff("spectra_odd_width", "probe_len", &expected[..4], &expected)
        .expect("truncated wire slice must report length diagnostic");
    assert!(msg_len.contains("byte length expected"));
}
