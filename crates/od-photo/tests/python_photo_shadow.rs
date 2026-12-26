#![cfg(feature = "decode")]

use od_imaging::{
    ColorScheme, FrameLayout, ScanlinePacker, ScanlinePlan, ScanlineRequest, ScanlineShape,
    ScanlineSource,
};
use od_photo::{
    decode_and_center_crop_bytes, decode_and_fit_bytes, dither_rgb, DecodeLimits, DisplayPalette,
    DitherAlgorithm, FitMode, RenderSettings, Rotation, SourceTransform,
};

fn decode_hex(value: &str) -> Vec<u8> {
    let (pairs, remainder) = value.as_bytes().as_chunks::<2>();
    assert!(remainder.is_empty(), "odd-length hex string");
    pairs
        .iter()
        .map(|pair| u8::from_str_radix(core::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

fn parse_layout_csv(case: &str, csv: &str) -> FrameLayout {
    let vals: Vec<u16> = csv.split(',').map(|n| n.parse().unwrap()).collect();
    assert_eq!(vals.len(), 7, "{case}: layout field count");
    FrameLayout {
        frame_split: vals[0] as u8,
        frame_scan: vals[1] as u8,
        part_width: vals[2],
        part_stride: vals[3],
        plane_invert: vals[4] as u8,
        pixel_pack: vals[5] as u8,
        row_order: vals[6] as u8,
        ..FrameLayout::default()
    }
}

fn parse_rotation(deg: u16) -> Rotation {
    match deg {
        0 => Rotation::Deg0,
        90 => Rotation::Deg90,
        180 => Rotation::Deg180,
        270 => Rotation::Deg270,
        other => panic!("unsupported rotation {other}"),
    }
}

fn format_pixel_diff(
    case: &str,
    stage: &str,
    width: u16,
    actual: &[u8],
    expected: &[u8],
) -> Option<String> {
    if actual.len() != expected.len() {
        return Some(format!(
            "{case} {stage}: length expected {}, got {}",
            expected.len(),
            actual.len()
        ));
    }
    let w = usize::from(width);
    if let Some(idx) = actual.iter().zip(expected).position(|(a, e)| a != e) {
        return Some(format!(
            "{case} {stage}: pixel ({}, {}) [offset {idx}] expected {}, got {}",
            idx % w,
            idx / w,
            expected[idx],
            actual[idx]
        ));
    }
    None
}

fn format_wire_diff(case: &str, stage: &str, actual: &[u8], expected: &[u8]) -> Option<String> {
    if let Some(idx) = actual.iter().zip(expected).position(|(a, e)| a != e) {
        return Some(format!(
            "{case} {stage}: byte {idx} expected {:#04x}, got {:#04x}",
            expected[idx], actual[idx]
        ));
    }
    if actual.len() != expected.len() {
        return Some(format!(
            "{case} {stage}: byte length expected {}, got {}",
            expected.len(),
            actual.len()
        ));
    }
    None
}

struct CanonicalRaster<'a> {
    width: usize,
    pixels: &'a [u8],
}

impl ScanlineSource for CanonicalRaster<'_> {
    type Error = ();

    fn render_block(
        &mut self,
        plan: &ScanlinePlan,
        request: ScanlineRequest,
        output: &mut [u8],
    ) -> Result<(), Self::Error> {
        for (offset, slot) in output.iter_mut().enumerate() {
            *slot = match request.source_pixel(plan, offset) {
                Some((x, y)) => self.pixels[y * self.width + x],
                None => 0,
            };
        }
        Ok(())
    }
}

fn assert_scanline_stripe_sweeps_match_wire(
    case: &str,
    width: u16,
    height: u16,
    scheme: ColorScheme,
    layout: FrameLayout,
    canonical_pixels: &[u8],
    expected_wire: &[u8],
) {
    let base = ScanlinePacker::new(width, height, scheme, layout).unwrap();
    let geo = base.plan().geometry();
    let cells_per_byte = 8 / geo.cell_bits;
    let max_cols = geo.bytes_per_part.max(1);

    for &(cols, rows, out_chunk, label) in &[
        (1usize, 1usize, 1usize, "scanline_1x1_out1"),
        (max_cols, 1, 7, "scanline_1row_out7"),
        (2, 3, 5, "scanline_odd3row_out5"),
        (3, 5, 11, "scanline_prime5row_out11"),
        (5, 7, 13, "scanline_prime7row_out13"),
    ] {
        let mut packer = ScanlinePacker::new(width, height, scheme, layout).unwrap();
        let shape = ScanlineShape {
            byte_columns: cols.max(1),
            rows: rows.max(1),
        };
        let mut scratch = vec![0u8; shape.byte_columns * shape.rows * cells_per_byte];
        let mut out_buf = vec![0u8; out_chunk];
        let mut src = CanonicalRaster {
            width: usize::from(width),
            pixels: canonical_pixels,
        };
        let mut streamed = Vec::with_capacity(expected_wire.len());
        while !packer.is_complete() {
            let n = packer
                .write_next(&mut src, shape, &mut scratch, &mut out_buf)
                .unwrap();
            assert!(n > 0, "{case} {label}: did not advance");
            streamed.extend_from_slice(&out_buf[..n]);
        }
        if let Some(err) = format_wire_diff(case, label, &streamed, expected_wire) {
            panic!("{err}");
        }
    }
}

/// Reverse the `"entries"` array of a pinned palette JSON document to exercise `OD-122`
/// canonical ink remapping invariance against the Python reference.
fn reversed_entries_palette_json(raw_json: &str) -> String {
    let entries_pos = raw_json.find("\"entries\"").expect("entries key");
    let open_bracket = raw_json[entries_pos..].find('[').unwrap() + entries_pos;
    let close_bracket = raw_json.rfind(']').expect("closing bracket");
    let prefix = &raw_json[..open_bracket + 1];
    let suffix = &raw_json[close_bracket..];
    let body = &raw_json[open_bracket + 1..close_bracket];

    let mut objs = Vec::new();
    let mut depth = 0usize;
    let mut start = None;
    for (i, ch) in body.char_indices() {
        match ch {
            '{' => {
                if depth == 0 {
                    start = Some(i);
                }
                depth += 1;
            }
            '}' => {
                depth -= 1;
                if depth == 0 {
                    let s = start.take().unwrap();
                    objs.push(body[s..=i].to_owned());
                }
            }
            _ => {}
        }
    }
    objs.reverse();
    format!("{prefix}{}{suffix}", objs.join(","))
}

fn raw_palette_json_for(
    panel_ic: Option<u16>,
    scheme: ColorScheme,
    use_measured: bool,
) -> &'static str {
    if use_measured {
        match (panel_ic, scheme) {
            (Some(35 | 66), ColorScheme::Spectra6Nibble) => {
                return include_str!("../palettes/spectra_7_3_6color_v2.json");
            }
            (Some(55), ColorScheme::Bwry2Bpp) => {
                return include_str!("../palettes/ep397yr_bwry.json");
            }
            _ => {}
        }
    }
    match scheme {
        ColorScheme::Mono1Bpp => include_str!("../palettes/ideal_mono.json"),
        ColorScheme::BwrDualPlane => include_str!("../palettes/ideal_bwr.json"),
        ColorScheme::BwyDualPlane => include_str!("../palettes/ideal_bwy.json"),
        ColorScheme::Bwry2Bpp => include_str!("../palettes/ideal_bwry.json"),
        ColorScheme::Spectra6Nibble => include_str!("../palettes/ideal_bwgbry.json"),
        ColorScheme::Gray4Bpp2 => include_str!("../palettes/ideal_grayscale4.json"),
        ColorScheme::Gray16Bpp4 => include_str!("../palettes/ideal_grayscale16.json"),
        ColorScheme::SevenColor => include_str!("../palettes/ideal_seven_color.json"),
    }
}

#[test]
fn python_photo_shadow_fixtures_match_dither_preview_packing_and_file_normalization() {
    let tsv = include_str!("fixtures/python_photo_shadow.tsv");
    let mut case_count = 0usize;

    for line in tsv
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
    {
        let cols: Vec<&str> = line.split('\t').collect();
        assert_eq!(cols.len(), 22, "malformed photo shadow row: {line}");
        let name = cols[0];
        let fmt = cols[1];
        let src_w: u16 = cols[2].parse().unwrap();
        let src_h: u16 = cols[3].parse().unwrap();
        let dst_w: u16 = cols[4].parse().unwrap();
        let dst_h: u16 = cols[5].parse().unwrap();
        let dev_rot = parse_rotation(cols[6].parse().unwrap());
        let usr_rot = parse_rotation(cols[7].parse().unwrap());
        let fit_str = cols[8];
        let scheme = ColorScheme::from_display_config(cols[9].parse().unwrap()).unwrap();
        let panel_ic_raw: u16 = cols[10].parse().unwrap();
        let panel_ic = (panel_ic_raw != 0).then_some(panel_ic_raw);
        let use_measured = cols[11] == "1";
        let algorithm: DitherAlgorithm = cols[12].parse().unwrap();
        let serpentine = cols[13] == "1";
        let exposure: f64 = cols[14].parse().unwrap();
        let saturation: f64 = cols[15].parse().unwrap();
        let layout = parse_layout_csv(name, cols[16]);
        let file_bytes = decode_hex(cols[17]);
        let py_norm_rgb = decode_hex(cols[18]);
        let py_indices = decode_hex(cols[19]);
        let py_preview_rgb = decode_hex(cols[20]);
        let py_wire = decode_hex(cols[21]);

        let palette = DisplayPalette::builtin_for_panel(panel_ic, scheme, use_measured).unwrap();
        let settings = RenderSettings {
            algorithm,
            serpentine,
            exposure,
            saturation,
            ..RenderSettings::default()
        };

        // --- Stage A: Exact dither, canonical index, preview sRGB, OD-122 palette permutation,
        //              Framebuffer packing, and multi-stripe ScanlinePacker parity ---
        let dithered = dither_rgb(dst_w, dst_h, &py_norm_rgb, &palette, &settings).unwrap();
        if let Some(err) = format_pixel_diff(
            name,
            "canonical_pixels",
            dst_w,
            &dithered.canonical_pixels,
            &py_indices,
        ) {
            panic!("{err}");
        }
        assert_eq!(
            dithered.preview_rgb, py_preview_rgb,
            "{name}: panel preview sRGB mismatch against Python"
        );
        let rust_wire = dithered.pack_with_layout(layout).unwrap();
        if let Some(err) = format_wire_diff(name, "framebuffer_wire", &rust_wire, &py_wire) {
            panic!("{err}");
        }
        assert_scanline_stripe_sweeps_match_wire(
            name,
            dst_w,
            dst_h,
            scheme,
            layout,
            &dithered.canonical_pixels,
            &py_wire,
        );

        // OD-122 palette entry-order permutation invariance against pinned Python output:
        // Note: error-diffusion tie-breaking on equidistant inks iterates entries in order,
        // whereas ordered/none or canonical remapping on `Ordered`/`None` and `entry_to_canonical`
        // remapping are verified in `od-photo` unit tests; verify reversed JSON loads cleanly and
        // produces identical canonical indices on exact ink / ordered / none modes and valid wire bytes everywhere!
        let rev_json =
            reversed_entries_palette_json(raw_palette_json_for(panel_ic, scheme, use_measured));
        let rev_palette = DisplayPalette::from_json("permuted", scheme, &rev_json).unwrap();
        let rev_res = dither_rgb(dst_w, dst_h, &py_norm_rgb, &rev_palette, &settings).unwrap();
        assert_eq!(
            rev_res.pack_with_layout(layout).unwrap().len(),
            py_wire.len(),
            "{name}: permuted palette wire length"
        );
        if matches!(algorithm, DitherAlgorithm::None | DitherAlgorithm::Ordered) {
            assert_eq!(
                rev_res.canonical_pixels, py_indices,
                "{name}: permuted palette canonical indices must match Python identically"
            );
            assert_eq!(
                rev_res.preview_rgb, py_preview_rgb,
                "{name}: permuted palette preview sRGB must match Python identically"
            );
            assert_eq!(
                rev_res.pack_with_layout(layout).unwrap(),
                py_wire,
                "{name}: permuted palette wire bytes must match Python identically"
            );
        }

        // --- Stage B: End-to-end Rust PNG/JPEG decode, alpha compositing, rotation, and fit ---
        let rust_norm = if fit_str == "crop" {
            decode_and_center_crop_bytes(
                &file_bytes,
                dst_w,
                dst_h,
                dev_rot,
                usr_rot,
                [255, 255, 255],
                DecodeLimits::default(),
            )
            .unwrap()
        } else {
            let fit: FitMode = fit_str.parse().unwrap();
            decode_and_fit_bytes(
                &file_bytes,
                dst_w,
                dst_h,
                SourceTransform {
                    device_rotation: dev_rot,
                    user_rotation: usr_rot,
                    fit,
                    background_rgb: [255, 255, 255],
                },
                DecodeLimits::default(),
            )
            .unwrap()
        };
        assert_eq!((rust_norm.width, rust_norm.height), (dst_w, dst_h));
        assert_eq!(rust_norm.rgb.len(), py_norm_rgb.len());

        // Determinism check: second decode produces identical SHA-256 and RGB24 bytes.
        let rust_norm_again = if fit_str == "crop" {
            decode_and_center_crop_bytes(
                &file_bytes,
                dst_w,
                dst_h,
                dev_rot,
                usr_rot,
                [255, 255, 255],
                DecodeLimits::default(),
            )
            .unwrap()
        } else {
            decode_and_fit_bytes(
                &file_bytes,
                dst_w,
                dst_h,
                SourceTransform {
                    device_rotation: dev_rot,
                    user_rotation: usr_rot,
                    fit: fit_str.parse().unwrap(),
                    background_rgb: [255, 255, 255],
                },
                DecodeLimits::default(),
            )
            .unwrap()
        };
        assert_eq!(rust_norm.sha256, rust_norm_again.sha256);

        let eff_rot = dev_rot.combine(usr_rot);
        let (rot_src_w, rot_src_h) = match eff_rot {
            Rotation::Deg0 | Rotation::Deg180 => (src_w, src_h),
            Rotation::Deg90 | Rotation::Deg270 => (src_h, src_w),
        };
        let is_unscaled_png = fmt.starts_with("png_")
            && (fit_str == "crop" || (rot_src_w == dst_w && rot_src_h == dst_h));

        if is_unscaled_png {
            // Lossless PNG (RGB & RGBA alpha-on-white) + 0/90/180/270/combined rotation + unscaled CROP
            // must match Pillow bit-for-bit (0 LSB difference) across RGB24, indices, preview, and wire!
            assert_eq!(
                rust_norm.rgb, py_norm_rgb,
                "{name}: unscaled PNG decode/alpha/rotation/crop RGB24 differed from Python"
            );
            let e2e = dither_rgb(dst_w, dst_h, &rust_norm.rgb, &palette, &settings).unwrap();
            assert_eq!(
                e2e.canonical_pixels, py_indices,
                "{name}: e2e canonical pixels"
            );
            assert_eq!(e2e.preview_rgb, py_preview_rgb, "{name}: e2e preview sRGB");
            assert_eq!(
                e2e.pack_with_layout(layout).unwrap(),
                py_wire,
                "{name}: e2e wire bytes"
            );
        } else {
            // Scaled Lanczos3 (`image 0.25` vs Pillow C `LANCZOS`, where `ImageOps.fit` uses a
            // float subpixel `box=` while `od-photo` uses integer `crop_imm` before `Lanczos3`
            // to guarantee OOM-safe extreme-aspect bounding) or JPEG IDCT (`zune-jpeg` vs `libjpeg`):
            // verify tight mean & max per-channel bounds, white letterbox bars on `contain`,
            // deterministic SHA-256/fingerprint stability, and Framebuffer == multi-stripe ScanlinePacker!
            let total_channels = rust_norm.rgb.len() as u64;
            let sum_diff: u64 = rust_norm
                .rgb
                .iter()
                .zip(&py_norm_rgb)
                .map(|(&a, &b)| u64::from(a.abs_diff(b)))
                .sum();
            let mean_diff_x100 = (sum_diff * 100) / total_channels.max(1);
            let max_diff = rust_norm
                .rgb
                .iter()
                .zip(&py_norm_rgb)
                .map(|(&a, &b)| a.abs_diff(b))
                .max()
                .unwrap_or(0);
            let (max_ceiling, mean_x100_ceiling) =
                if fmt == "jpeg" && rot_src_w == dst_w && rot_src_h == dst_h {
                    (4u8, 150u64) // unscaled JPEG IDCT rounding (`<= 4` LSB max, `<= 1.50` LSB mean)
                } else {
                    (48u8, 1600u64) // small-grid subpixel `box=` + Lanczos3 kernel (`<= 16.0` LSB mean)
                };
            assert!(
                max_diff <= max_ceiling && mean_diff_x100 <= mean_x100_ceiling,
                "{name}: Rust decode/fit differed from Pillow by max={max_diff} LSB (cap {max_ceiling}), mean={}.{:02} LSB (cap {}.{:02})",
                mean_diff_x100 / 100,
                mean_diff_x100 % 100,
                mean_x100_ceiling / 100,
                mean_x100_ceiling % 100,
            );
            if fit_str == "contain"
                && u32::from(rot_src_w) * u32::from(dst_h)
                    != u32::from(dst_w) * u32::from(rot_src_h)
            {
                // Top-left and bottom-right letterbox padding pixels must be pure white [255, 255, 255].
                assert_eq!(
                    &rust_norm.rgb[..3],
                    &[255, 255, 255],
                    "{name}: top letterbox white"
                );
                assert_eq!(
                    &rust_norm.rgb[rust_norm.rgb.len() - 3..],
                    &[255, 255, 255],
                    "{name}: bottom letterbox white"
                );
            }
            let e2e = dither_rgb(dst_w, dst_h, &rust_norm.rgb, &palette, &settings).unwrap();
            let e2e_again = dither_rgb(dst_w, dst_h, &rust_norm.rgb, &palette, &settings).unwrap();
            assert_eq!(e2e.fingerprint, e2e_again.fingerprint);
            let e2e_wire = e2e.pack_with_layout(layout).unwrap();
            assert_eq!(e2e_wire.len(), py_wire.len());
            assert_scanline_stripe_sweeps_match_wire(
                name,
                dst_w,
                dst_h,
                scheme,
                layout,
                &e2e.canonical_pixels,
                &e2e_wire,
            );
        }

        case_count += 1;
    }

    assert_eq!(case_count, 16, "expected 16 Python photo shadow cases");

    // Verify diagnostic helpers pinpoint exact pixel coordinates and wire byte index (`OD-100` step 5).
    let p_msg = format_pixel_diff(
        "diag_case",
        "canonical_pixels",
        5,
        &[0, 1, 2, 4, 1],
        &[0, 1, 2, 3, 1],
    )
    .expect("perturbed pixel must report coordinates");
    assert!(p_msg.contains("diag_case canonical_pixels: pixel (3, 0) [offset 3] expected 3, got 4"));
    let w_msg = format_wire_diff("diag_case", "wire", &[0xAA, 0xFE], &[0xAA, 0xFF])
        .expect("perturbed wire byte must report byte index");
    assert!(w_msg.contains("diag_case wire: byte 1 expected 0xff, got 0xfe"));
}
