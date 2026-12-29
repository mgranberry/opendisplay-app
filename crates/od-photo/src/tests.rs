use super::*;

const REORDERED_BWR_JSON: &str = r##"{
  "format": "epaper-palette",
  "version": 1,
  "measured": false,
  "source": "reordered-test-bwr",
  "entries": [
    { "appearance": [53.24079183328088, 80.09246954480042, 67.20319253649728], "name": "red", "nominal": "#ff0000" },
    { "appearance": [100.0, 0.0, 0.0], "name": "white", "nominal": "#ffffff" },
    { "appearance": [0.0, 0.0, 0.0], "name": "black", "nominal": "#000000" }
  ]
}"##;

fn sample_asymmetric_5x3_rgb() -> Vec<u8> {
    // 5x3 asymmetric RGB sample:
    // Row 0: black, white, red, black, white
    // Row 1: red, mid-gray (128,128,128), white, black, red
    // Row 2: white, black, red, mid-gray (128,128,128), black
    let pixels: [[u8; 3]; 15] = [
        [0, 0, 0],
        [255, 255, 255],
        [255, 0, 0],
        [0, 0, 0],
        [255, 255, 255],
        [255, 0, 0],
        [128, 128, 128],
        [255, 255, 255],
        [0, 0, 0],
        [255, 0, 0],
        [255, 255, 255],
        [0, 0, 0],
        [255, 0, 0],
        [128, 128, 128],
        [0, 0, 0],
    ];
    pixels.into_iter().flatten().collect()
}

#[test]
fn all_builtin_palettes_load_and_map_cleanly() {
    for scheme in [
        ColorScheme::Mono1Bpp,
        ColorScheme::BwrDualPlane,
        ColorScheme::BwyDualPlane,
        ColorScheme::Bwry2Bpp,
        ColorScheme::Spectra6Nibble,
        ColorScheme::Gray4Bpp2,
        ColorScheme::Gray16Bpp4,
        ColorScheme::SevenColor,
    ] {
        let pal = DisplayPalette::builtin(scheme).expect("builtin palette");
        assert_eq!(pal.provenance().scheme, scheme);
        assert_eq!(
            pal.canonical_preview_srgb().len(),
            usize::from(scheme.palette_len())
        );
    }
    let bwgbry = DisplayPalette::builtin_by_name("ideal_bwgbry").expect("ideal_bwgbry");
    assert_eq!(bwgbry.provenance().scheme, ColorScheme::Spectra6Nibble);
}

#[test]
fn reordered_palette_produces_identical_canonical_pixels_preview_and_packed_bytes() {
    let rgb = sample_asymmetric_5x3_rgb();
    let builtin = DisplayPalette::builtin(ColorScheme::BwrDualPlane).unwrap();
    let reordered = DisplayPalette::from_json(
        "reordered_bwr",
        ColorScheme::BwrDualPlane,
        REORDERED_BWR_JSON,
    )
    .unwrap();

    let settings = RenderSettings {
        algorithm: DitherAlgorithm::None,
        ..Default::default()
    };
    let r1 = dither_rgb(5, 3, &rgb, &builtin, &settings).unwrap();
    let r2 = dither_rgb(5, 3, &rgb, &reordered, &settings).unwrap();

    // Independent canonical expectations for black=0, white=1, red=2:
    // mid-gray (128,128,128) maps to white (1) or black (0) consistently.
    assert_eq!(r1.canonical_pixels[0..5], [0, 1, 2, 0, 1]);
    assert_eq!(r1.canonical_pixels[5], 2);
    assert_eq!(r1.canonical_pixels[7..10], [1, 0, 2]);
    assert_eq!(r1.canonical_pixels[10..13], [1, 0, 2]);
    assert_eq!(r1.canonical_pixels[14], 0);

    assert_eq!(r1.canonical_pixels, r2.canonical_pixels);
    assert_eq!(r1.preview_rgb, r2.preview_rgb);
    assert_eq!(
        r1.pack_with_layout(FrameLayout::default()).unwrap(),
        r2.pack_with_layout(FrameLayout::default()).unwrap()
    );
}

#[test]
fn repeated_runs_are_deterministic_and_fingerprints_invalidate_on_changes() {
    let rgb = sample_asymmetric_5x3_rgb();
    let bwr = DisplayPalette::builtin(ColorScheme::BwrDualPlane).unwrap();
    let settings = RenderSettings::default();

    let a = dither_rgb(5, 3, &rgb, &bwr, &settings).unwrap();
    let b = dither_rgb(5, 3, &rgb, &bwr, &settings).unwrap();
    assert_eq!(a, b);

    let diff_algo = dither_rgb(
        5,
        3,
        &rgb,
        &bwr,
        &RenderSettings {
            algorithm: DitherAlgorithm::FloydSteinberg,
            ..Default::default()
        },
    )
    .unwrap();
    assert_ne!(a.fingerprint, diff_algo.fingerprint);

    let diff_exposure = dither_rgb(
        5,
        3,
        &rgb,
        &bwr,
        &RenderSettings {
            exposure: 1.5,
            ..Default::default()
        },
    )
    .unwrap();
    assert_ne!(a.fingerprint, diff_exposure.fingerprint);

    let reordered = DisplayPalette::from_json(
        "reordered_bwr",
        ColorScheme::BwrDualPlane,
        REORDERED_BWR_JSON,
    )
    .unwrap();
    let diff_palette = dither_rgb(5, 3, &rgb, &reordered, &settings).unwrap();
    assert_ne!(a.fingerprint, diff_palette.fingerprint);

    let rotated = dither_rgb(3, 5, &rgb, &bwr, &settings).unwrap();
    assert_ne!(a.fingerprint, rotated.fingerprint);
}

#[test]
fn dither_rgba_composites_alpha_over_white_and_builds_preview_rgba() {
    let mono = DisplayPalette::builtin(ColorScheme::Mono1Bpp).unwrap();
    let settings = RenderSettings {
        algorithm: DitherAlgorithm::None,
        ..Default::default()
    };
    // 2x1: opaque black, fully transparent (must composite to white = 1)
    let rgba = [0, 0, 0, 255, 0, 0, 0, 0];
    let res = dither_rgba(2, 1, &rgba, &mono, &settings).unwrap();
    assert_eq!(res.canonical_pixels, vec![0, 1]);
    let preview = res.preview_rgba();
    assert_eq!(preview.len(), 8);
    assert_eq!(preview[3], 255);
    assert_eq!(preview[7], 255);
    assert!(matches!(
        dither_rgba(2, 1, &[0; 4], &mono, &settings),
        Err(PhotoError::InvalidRgbLength {
            expected: 8,
            actual: 4
        })
    ));
}

#[test]
fn rejects_invalid_inputs_and_malformed_palettes() {
    let bwr = DisplayPalette::builtin(ColorScheme::BwrDualPlane).unwrap();
    let settings = RenderSettings::default();

    assert!(matches!(
        dither_rgb(0, 3, &[], &bwr, &settings),
        Err(PhotoError::ZeroDimension)
    ));
    assert!(matches!(
        dither_rgb(5, 3, &[0u8; 10], &bwr, &settings),
        Err(PhotoError::InvalidRgbLength {
            expected: 45,
            actual: 10
        })
    ));
    assert!(matches!(
        dither_rgb(
            5,
            3,
            &sample_asymmetric_5x3_rgb(),
            &bwr,
            &RenderSettings {
                exposure: f64::NAN,
                ..Default::default()
            }
        ),
        Err(PhotoError::InvalidSetting {
            name: "exposure",
            ..
        })
    ));
    assert!(matches!(
        DisplayPalette::from_json("bad", ColorScheme::BwrDualPlane, "{not json"),
        Err(PhotoError::InvalidPalette(_))
    ));
    // Wrong number of entries for BwrDualPlane (2 instead of 3).
    assert!(matches!(
        DisplayPalette::from_json("mono", ColorScheme::BwrDualPlane, IDEAL_MONO_JSON),
        Err(PhotoError::IncompatiblePalette { .. })
    ));
    // Wrong ink name for BwrDualPlane (yellow instead of red).
    assert!(matches!(
        DisplayPalette::from_json("bwy", ColorScheme::BwrDualPlane, IDEAL_BWY_JSON),
        Err(PhotoError::IncompatiblePalette { .. })
    ));
}

#[cfg(feature = "decode")]
#[test]
fn decodes_and_fits_png_with_cover_contain_and_stretch() {
    let mut img = image::RgbImage::new(8, 4);
    for (x, y, px) in img.enumerate_pixels_mut() {
        *px = if (x + y) % 2 == 0 {
            image::Rgb([0, 0, 0])
        } else {
            image::Rgb([255, 255, 255])
        };
    }
    let tmp_path =
        std::env::temp_dir().join(format!("od_photo_test_{}_{}.png", std::process::id(), 0));
    img.save(&tmp_path).expect("save temp png");

    let mono = DisplayPalette::builtin(ColorScheme::Mono1Bpp).unwrap();
    let settings = RenderSettings::default();
    for fit in [FitMode::Cover, FitMode::Contain, FitMode::Stretch] {
        let res = dither_image_file(&tmp_path, 6, 6, fit, &mono, &settings).unwrap();
        assert_eq!(res.width, 6);
        assert_eq!(res.height, 6);
        assert_eq!(res.canonical_pixels.len(), 36);
        assert_eq!(res.preview_rgb.len(), 36 * 3);
    }

    let _ = std::fs::remove_file(&tmp_path);
}

#[test]
fn golden_matrix_covers_every_palette_and_every_algorithm() {
    let rgb = sample_asymmetric_5x3_rgb();
    let palette_names = [
        "ideal_mono",
        "ideal_bwr",
        "ideal_bwy",
        "ideal_bwry",
        "ideal_bwgbry",
        "spectra_7_3_6color",
        "spectra_7_3_6color_v2",
        "spectra_7_3_6color_cr30",
        "ep397yr_bwry",
        "carta_4gray",
        "ideal_grayscale4",
        "ideal_grayscale16",
        "ideal_seven_color",
    ];
    let palettes: Vec<DisplayPalette> = palette_names
        .iter()
        .map(|name| DisplayPalette::builtin_by_name(name).unwrap())
        .collect();
    let algorithms = [
        DitherAlgorithm::None,
        DitherAlgorithm::Burkes,
        DitherAlgorithm::Ordered,
        DitherAlgorithm::FloydSteinberg,
        DitherAlgorithm::Atkinson,
        DitherAlgorithm::Stucki,
        DitherAlgorithm::Sierra,
        DitherAlgorithm::SierraLite,
        DitherAlgorithm::JarvisJudiceNinke,
        DitherAlgorithm::Dizzy,
    ];
    for pal in &palettes {
        let max_idx = pal.provenance().scheme.palette_len();
        let preview_lut = pal.canonical_preview_srgb();
        for &algo in &algorithms {
            let settings = RenderSettings {
                algorithm: algo,
                ..Default::default()
            };
            let res = dither_rgb(5, 3, &rgb, pal, &settings).unwrap();
            assert_eq!(res.canonical_pixels.len(), 15);
            assert_eq!(res.preview_rgb.len(), 45);
            assert!(
                res.canonical_pixels.iter().all(|&px| px < max_idx),
                "out-of-range canonical index for {} / {algo}",
                pal.provenance().id
            );
            // Non-vacuity: asymmetric black/white/red/gray sample must never collapse
            // to a single uniform index under any palette or algorithm.
            assert!(
                res.canonical_pixels
                    .iter()
                    .any(|&px| px != res.canonical_pixels[0]),
                "degenerate uniform output for {} / {algo}",
                pal.provenance().id
            );
            // Every preview RGB triplet must match canonical_preview_srgb[canonical_pixel].
            for (i, &canonical) in res.canonical_pixels.iter().enumerate() {
                let expected_rgb = preview_lut[usize::from(canonical)];
                assert_eq!(
                    &res.preview_rgb[i * 3..i * 3 + 3],
                    &expected_rgb,
                    "preview/canonical mismatch at pixel {i} for {} / {algo}",
                    pal.provenance().id
                );
            }
            let packed = res.pack_with_layout(FrameLayout::default()).unwrap();
            assert_eq!(
                packed.len(),
                pal.provenance().scheme.required_len(5, 3).unwrap()
            );
        }
    }
}

#[test]
fn calibration_palette_and_auto_contrast_stretch_midtones() {
    let entries = [
        CalibrationEntry {
            code: 3,
            l_x100: 1800,
            a_x100: 0,
            b_x100: 0,
        },
        CalibrationEntry {
            code: 1,
            l_x100: 5200,
            a_x100: 0,
            b_x100: 0,
        },
        CalibrationEntry {
            code: 2,
            l_x100: 7600,
            a_x100: 0,
            b_x100: 0,
        },
        CalibrationEntry {
            code: 0,
            l_x100: 10000,
            a_x100: 0,
            b_x100: 0,
        },
    ];
    let cal =
        DisplayPalette::from_calibration("x4_cal_gray4", ColorScheme::Gray4Bpp2, true, &entries)
            .unwrap();
    assert!(cal.provenance().measured);

    // Low-contrast 8x2 gradient spanning only [80..=170].
    let mut rgb = Vec::with_capacity(16 * 3);
    for i in 0..16u8 {
        let v = 80 + i * 6;
        rgb.extend_from_slice(&[v, v, v]);
    }
    let plain = dither_rgb(
        8,
        2,
        &rgb,
        &cal,
        &RenderSettings {
            algorithm: DitherAlgorithm::None,
            ..Default::default()
        },
    )
    .unwrap();
    let stretched = dither_rgb(
        8,
        2,
        &rgb,
        &cal,
        &RenderSettings {
            algorithm: DitherAlgorithm::None,
            auto_contrast: true,
            contrast: 1.2,
            ..Default::default()
        },
    )
    .unwrap();
    assert_ne!(plain.fingerprint, stretched.fingerprint);
    // Auto-contrast pulls dark end (80) down to canonical black (0) and bright end (170) to white (3).
    assert_eq!(stretched.canonical_pixels[0], 0);
    assert_eq!(*stretched.canonical_pixels.last().unwrap(), 3);
}

#[test]
fn oklab_tone_adjustments_preserve_hue_and_neutral_gray() {
    let srgb_lut = tone::srgb_u8_to_linear_lut();
    let settings = RenderSettings {
        contrast: 1.4,
        auto_contrast: false,
        ..Default::default()
    };
    let params = ToneParams::from_render_settings(&settings);

    // Neutral gray must remain neutral (R == G == B), with darks (< L=0.5) darkened and lights (> L=0.5) lightened.
    let gray_out = tone::apply_studio_tone_rgb(2, 1, &[70, 70, 70, 180, 180, 180], &params);
    assert_eq!(gray_out[0], gray_out[1]);
    assert_eq!(gray_out[1], gray_out[2]);
    assert_eq!(gray_out[3], gray_out[4]);
    assert_eq!(gray_out[4], gray_out[5]);
    assert!(gray_out[0] < 70);
    assert!(gray_out[3] > 180);

    // Chromatic colors (terracotta and blue) must preserve OKLab hue atan2(b, a).
    for src in [[168u8, 108, 76], [80u8, 110, 180]] {
        let out = tone::apply_studio_tone_rgb(1, 1, &src, &params);
        let (l_in, a_in, b_in) = tone::linear_srgb_to_oklab(
            srgb_lut[usize::from(src[0])],
            srgb_lut[usize::from(src[1])],
            srgb_lut[usize::from(src[2])],
        );
        let (l_out, a_out, b_out) = tone::linear_srgb_to_oklab(
            srgb_lut[usize::from(out[0])],
            srgb_lut[usize::from(out[1])],
            srgb_lut[usize::from(out[2])],
        );
        let hue_diff = (b_in.atan2(a_in) - b_out.atan2(a_out)).abs();
        assert!(
            hue_diff < 0.03,
            "OKLab hue drifted by {hue_diff} rad for {src:?} -> {out:?}"
        );
        // Lightness moved away from 0.5 when contrast = 1.4.
        assert!((l_out - 0.5).abs() >= (l_in - 0.5).abs() - 0.01);
    }
}

#[cfg(feature = "decode")]
#[test]
fn bounded_decode_normalizes_alpha_rotates_and_enforces_limits() {
    // 4x2 RGBA PNG: top-left opaque red, top-right transparent (must composite over bg).
    let mut rgba = image::RgbaImage::new(4, 2);
    for (x, y, px) in rgba.enumerate_pixels_mut() {
        *px = if x == 0 && y == 0 {
            image::Rgba([0, 0, 0, 255])
        } else {
            image::Rgba([0, 0, 0, 0])
        };
    }
    let mut png_bytes = Vec::new();
    image::DynamicImage::ImageRgba8(rgba)
        .write_to(
            &mut std::io::Cursor::new(&mut png_bytes),
            image::ImageFormat::Png,
        )
        .expect("encode png");

    // Enforce max_width = 2 rejects 4x2 PNG cleanly.
    let tight = DecodeLimits {
        max_width: 2,
        max_height: 2,
        max_alloc_bytes: 1024 * 1024,
    };
    assert!(matches!(
        decode_and_fit_bytes(&png_bytes, 2, 4, SourceTransform::default(), tight),
        Err(PhotoError::ImageDecode { .. })
    ));

    // Rotate 90 deg CW: 4x2 becomes 2x4; (0,0) black moves to top-right (1,0), transparent -> white.
    let transform = SourceTransform {
        device_rotation: Rotation::Deg0,
        user_rotation: Rotation::Deg90,
        fit: FitMode::Stretch,
        background_rgb: [255, 255, 255],
    };
    let norm = decode_and_fit_bytes(&png_bytes, 2, 4, transform, DecodeLimits::default()).unwrap();
    assert_eq!(&norm.rgb[0..3], &[255, 255, 255]); // (0,0) white
    assert_eq!(&norm.rgb[3..6], &[0, 0, 0]); // (1,0) rotated black

    // Also verify real JPEG decode path.
    let mut jpg_bytes = Vec::new();
    let jpg_src = image::RgbImage::from_pixel(6, 4, image::Rgb([120, 120, 120]));
    image::DynamicImage::ImageRgb8(jpg_src)
        .write_to(
            &mut std::io::Cursor::new(&mut jpg_bytes),
            image::ImageFormat::Jpeg,
        )
        .expect("encode jpeg");
    let mono = DisplayPalette::builtin(ColorScheme::Mono1Bpp).unwrap();
    let (norm_jpg, res_jpg) = dither_image_bytes(
        &jpg_bytes,
        9,
        3,
        SourceTransform {
            fit: FitMode::Contain,
            ..SourceTransform::default()
        },
        DecodeLimits::default(),
        &mono,
        &RenderSettings {
            algorithm: DitherAlgorithm::Ordered,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(norm_jpg.rgb.len(), 9 * 3 * 3);
    assert_eq!(res_jpg.canonical_pixels.len(), 27);
}

#[test]
fn calibration_spectra6_maps_panel_codes_and_adapts_d50_to_d65() {
    // Spectra 6 panel codes: 0=black, 1=white, 2=yellow, 3=red, 5=blue, 6=green.
    // Deliberately pass green (6) and blue (5) out of canonical order to verify code mapping.
    let entries = [
        CalibrationEntry {
            code: 0,
            l_x100: 2500,
            a_x100: 1500,
            b_x100: -1300,
        },
        CalibrationEntry {
            code: 1,
            l_x100: 10000,
            a_x100: 0,
            b_x100: 0,
        },
        CalibrationEntry {
            code: 2,
            l_x100: 9700,
            a_x100: -1200,
            b_x100: 9500,
        },
        CalibrationEntry {
            code: 3,
            l_x100: 4200,
            a_x100: 5300,
            b_x100: 3800,
        },
        CalibrationEntry {
            code: 6,
            l_x100: 5200,
            a_x100: -3100,
            b_x100: 900,
        },
        CalibrationEntry {
            code: 5,
            l_x100: 5100,
            a_x100: 600,
            b_x100: -5200,
        },
    ];
    let pal = DisplayPalette::from_calibration(
        "test-spectra6-0xb0",
        ColorScheme::Spectra6Nibble,
        true,
        &entries,
    )
    .unwrap();
    let preview = pal.canonical_preview_srgb();
    assert_eq!(preview.len(), 6);
    // Canonical index 1 (white) remains pure white after D50 -> D65 Bradford adaptation.
    assert_eq!(preview[1], [255, 255, 255]);
    // Canonical index 4 (panel code 5 = blue) has B > R and B > G.
    assert!(preview[4][2] > preview[4][0] && preview[4][2] > preview[4][1]);
    // Canonical index 5 (panel code 6 = green) has G > R and G > B.
    assert!(preview[5][1] > preview[5][0] && preview[5][1] > preview[5][2]);
}

#[cfg(feature = "decode")]
#[test]
fn decode_and_fit_bytes_applies_exif_orientation_rotate90() {
    // 4x2 image where top row is black and bottom row is white; with EXIF Orientation=6
    // (Rotate90 CW), it becomes 2x4 with the black column on the right (x=1) and white on left (x=0).
    let mut src = image::RgbImage::new(4, 2);
    for y in 0..2 {
        for x in 0..4 {
            let px = if y == 0 { [0, 0, 0] } else { [255, 255, 255] };
            src.put_pixel(x, y, image::Rgb(px));
        }
    }
    let mut raw_jpg = Vec::new();
    src.write_to(
        &mut std::io::Cursor::new(&mut raw_jpg),
        image::ImageFormat::Jpeg,
    )
    .expect("encode jpeg");
    // Insert a minimal JPEG APP1 Exif segment right after SOI (0xFF 0xD8) with Orientation = 6.
    let tiff_exif: [u8; 26] = [
        b'M', b'M', 0x00, 0x2A, 0x00, 0x00, 0x00, 0x08, // TIFF header, IFD0 at offset 8
        0x00, 0x01, // 1 IFD entry
        0x01, 0x12, 0x00, 0x03, 0x00, 0x00, 0x00, 0x01, 0x00, 0x06, 0x00,
        0x00, // Orientation=6
        0x00, 0x00, 0x00, 0x00, // next IFD = 0
    ];
    let seg_len = (2 + 6 + tiff_exif.len()) as u16;
    let mut exif_jpg = Vec::with_capacity(raw_jpg.len() + usize::from(seg_len) + 2);
    exif_jpg.extend_from_slice(&raw_jpg[..2]); // FF D8
    exif_jpg.extend_from_slice(&[0xFF, 0xE1]);
    exif_jpg.extend_from_slice(&seg_len.to_be_bytes());
    exif_jpg.extend_from_slice(b"Exif\0\0");
    exif_jpg.extend_from_slice(&tiff_exif);
    exif_jpg.extend_from_slice(&raw_jpg[2..]);

    let norm = decode_and_fit_bytes(
        &exif_jpg,
        2,
        4,
        SourceTransform {
            fit: FitMode::Stretch,
            ..SourceTransform::default()
        },
        DecodeLimits::default(),
    )
    .unwrap();
    // Left pixel (x=0, y=0) should be white (~255), right pixel (x=1, y=0) should be black (~0).
    assert!(
        norm.rgb[0] > 200,
        "expected left column white, got {}",
        norm.rgb[0]
    );
    assert!(
        norm.rgb[3] < 55,
        "expected right column black, got {}",
        norm.rgb[3]
    );
}

#[cfg(feature = "decode")]
#[test]
fn cover_extreme_aspect_ratio_does_not_oom() {
    let dyn_img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
        1,
        16_384,
        image::Rgb([42, 84, 126]),
    ));
    let norm = normalize_and_fit_dynamic(
        dyn_img,
        100,
        100,
        SourceTransform {
            fit: FitMode::Cover,
            ..SourceTransform::default()
        },
    )
    .unwrap();
    assert_eq!(norm.width, 100);
    assert_eq!(norm.height, 100);
    assert_eq!(norm.rgb.len(), 100 * 100 * 3);
}
