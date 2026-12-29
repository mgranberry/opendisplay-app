use od_imaging::odl::{
    OdlAnchor, OdlBackdrop, OdlBuiltinIcon, OdlColor, OdlCoord, OdlElement, OdlError, OdlIcon,
    OdlIconSource, OdlOverlayOptions, OdlPostDitherOverlay, OdlRect, OdlRenderLimits, OdlText,
};
use od_imaging::{
    ColorProfile, ColorScheme, FrameLayout, Framebuffer, ScanlinePacker, ScanlineShape,
};
use od_proto::{
    config::{FlexBuilder, FlexEnvelope},
    generated::tlv_schema::{DisplayConfig, DisplayMode},
};

/// Build a deterministic synthetic dithered photo backdrop (non-uniform halftone pattern).
fn synthetic_dithered_backdrop(w: u16, h: u16, scheme: ColorScheme) -> Vec<u8> {
    let palette_len = scheme.palette_len();
    let mut pixels = Vec::with_capacity(usize::from(w) * usize::from(h));
    for y in 0..h {
        for x in 0..w {
            let hash = (u32::from(x).wrapping_mul(37) ^ u32::from(y).wrapping_mul(91))
                .wrapping_add(u32::from(x + y));
            pixels.push((hash as u8) % palette_len);
        }
    }
    pixels
}

fn clock_weather_overlay<'a>(clock: &'a str, icon: OdlBuiltinIcon) -> [OdlElement<'a>; 4] {
    [
        // Crisp rounded white badge with solid black border in top-left corner.
        OdlElement::Rectangle(OdlRect {
            x_start: OdlCoord::Px(4),
            y_start: OdlCoord::Px(4),
            x_end: OdlCoord::Px(56),
            y_end: OdlCoord::Px(18),
            fill: OdlColor::White,
            outline: OdlColor::Black,
            width: 1,
            radius: 2,
            y_padding: 0,
        }),
        // Crisp clock text inside the badge.
        OdlElement::Text(OdlText {
            x: OdlCoord::Px(8),
            y: OdlCoord::Px(8),
            text: clock,
            scale: 1,
            color: OdlColor::Black,
            anchor: OdlAnchor::Lt,
            max_width: Some(34),
            ellipsis: false,
            y_padding: 0,
        }),
        // Crisp weather icon in accent color (must never speckle even on Mono1Bpp).
        OdlElement::Icon(OdlIcon {
            x: OdlCoord::Px(44),
            y: OdlCoord::Px(7),
            source: OdlIconSource::Builtin(icon),
            scale: 1,
            color: OdlColor::Accent,
            anchor: OdlAnchor::Lt,
            y_padding: 0,
        }),
        // Bottom-right weather temperature pill.
        OdlElement::Text(OdlText {
            x: OdlCoord::Px(60),
            y: OdlCoord::Px(52),
            text: "72F",
            scale: 1,
            color: OdlColor::HalfBlack,
            anchor: OdlAnchor::Rt,
            max_width: None,
            ellipsis: false,
            y_padding: 0,
        }),
    ]
}

fn pack_canonical_via_framebuffer(
    w: u16,
    h: u16,
    scheme: ColorScheme,
    layout: FrameLayout,
    canonical: &[u8],
) -> Vec<u8> {
    let req = scheme.required_len(w, h).unwrap();
    let mut fb_storage = vec![0u8; req];
    let mut fb = Framebuffer::new(&mut fb_storage, w, h, scheme).unwrap();
    for y in 0..h {
        for x in 0..w {
            fb.set_pixel(
                x,
                y,
                canonical[usize::from(y) * usize::from(w) + usize::from(x)],
            )
            .unwrap();
        }
    }
    let mut out = vec![0u8; req * 2];
    let len = fb.pack_layout(layout, &mut out).unwrap();
    out.truncate(len);
    out
}

#[test]
fn crisp_overlay_eliminates_halftone_speckling_and_preserves_untouched_photo_pixels() {
    let w = 64u16;
    let h = 64u16;
    let scheme = ColorScheme::Mono1Bpp;
    let photo = synthetic_dithered_backdrop(w, h, scheme);
    let mut composited = photo.clone();

    let elements = clock_weather_overlay("12:45", OdlBuiltinIcon::Sun);
    let overlay = OdlPostDitherOverlay::new(w, h, &elements).unwrap();
    overlay
        .composite_onto_canonical(scheme, &mut composited)
        .unwrap();

    // Every pixel in the middle photo band (y = 20..50) is outside all overlays and
    // must remain bit-for-bit identical to the dithered photo backdrop.
    for y in 20..50u16 {
        for x in 0..w {
            let idx = usize::from(y) * usize::from(w) + usize::from(x);
            assert_eq!(
                composited[idx], photo[idx],
                "untouched photo pixel ({x},{y}) was modified"
            );
        }
    }

    // Inside the Sun icon (x=44..52, y=7..15), every lit bitmap pixel must be solid
    // canonical Black (0) on Mono1Bpp with crisp_ink_only=true — zero checkerboard speckling!
    let sun_bits = OdlBuiltinIcon::Sun.bitmap_8x8();
    for row in 0..8u16 {
        for col in 0..8u16 {
            let lit = (sun_bits[usize::from(row)] & (1 << (7 - col))) != 0;
            let px = composited[usize::from(7 + row) * usize::from(w) + usize::from(44 + col)];
            if lit {
                assert_eq!(
                    px, 0,
                    "lit Sun icon pixel ({col},{row}) should be solid Black (0), not speckled"
                );
            } else {
                // Badge interior behind unlit icon pixels is solid White (1).
                assert_eq!(px, 1);
            }
        }
    }

    // All weather icons have non-empty 8x8 bitmaps.
    for icon in [
        OdlBuiltinIcon::Sun,
        OdlBuiltinIcon::Cloud,
        OdlBuiltinIcon::Rain,
        OdlBuiltinIcon::Thermometer,
    ] {
        assert!(icon.bitmap_8x8().iter().any(|&b| b != 0));
    }
}

#[test]
fn changing_clock_label_recomposites_without_modifying_backdrop_and_isolates_dirty_rect() {
    let w = 64u16;
    let h = 64u16;
    let scheme = ColorScheme::Spectra6Nibble;
    let photo = synthetic_dithered_backdrop(w, h, scheme);
    let backdrop = OdlBackdrop::new(w, h, scheme, &photo).unwrap();

    let el_a = clock_weather_overlay("12:45", OdlBuiltinIcon::Cloud);
    let el_b = clock_weather_overlay("12:46", OdlBuiltinIcon::Cloud);
    let ov_a = OdlPostDitherOverlay::new(w, h, &el_a).unwrap();
    let ov_b = OdlPostDitherOverlay::new(w, h, &el_b).unwrap();

    assert_eq!(ov_a.dirty_regions(&ov_a, 8).unwrap(), None);
    let dirty = ov_a.dirty_regions(&ov_b, 8).unwrap().unwrap();
    // Only the clock text region at (8,8) changed; bottom-right "72F" at y=52 is untouched!
    assert_eq!(dirty.x, 8);
    assert_eq!(dirty.y, 8);
    assert!(dirty.y_end() <= 20, "dirty rect must not cover y=52 label");

    let mut frame_a = photo.clone();
    let mut frame_b = photo.clone();
    ov_a.composite_onto_canonical(scheme, &mut frame_a).unwrap();
    ov_b.composite_onto_canonical(scheme, &mut frame_b).unwrap();
    assert_ne!(frame_a, frame_b);

    // Every pixel outside the dirty rect is identical between frame_a and frame_b.
    for y in 0..h {
        for x in 0..w {
            if !dirty.contains(x, y) {
                let idx = usize::from(y) * usize::from(w) + usize::from(x);
                assert_eq!(frame_a[idx], frame_b[idx]);
            }
        }
    }

    // Original immutable backdrop was never mutated.
    assert_eq!(backdrop.canonical_pixels(), photo.as_slice());
}

#[test]
fn streaming_post_dither_matches_canonical_and_framebuffer_across_all_8_schemes_and_layouts() {
    let w = 64u16;
    let h = 64u16;
    let elements = clock_weather_overlay("09:15", OdlBuiltinIcon::Rain);
    let overlay = OdlPostDitherOverlay::new(w, h, &elements).unwrap();

    let schemes = [
        ColorScheme::Mono1Bpp,
        ColorScheme::BwrDualPlane,
        ColorScheme::BwyDualPlane,
        ColorScheme::Bwry2Bpp,
        ColorScheme::Spectra6Nibble,
        ColorScheme::Gray4Bpp2,
        ColorScheme::Gray16Bpp4,
        ColorScheme::SevenColor,
    ];
    let shapes = [
        ScanlineShape {
            byte_columns: 1,
            rows: 1,
        },
        ScanlineShape {
            byte_columns: 5,
            rows: 1,
        },
        ScanlineShape {
            byte_columns: 64,
            rows: 7,
        },
    ];

    for scheme in schemes {
        let photo = synthetic_dithered_backdrop(w, h, scheme);
        let backdrop = OdlBackdrop::new(w, h, scheme, &photo).unwrap();

        // Path 1: composite onto canonical buffer -> pack via Framebuffer.
        let mut canonical = photo.clone();
        overlay
            .composite_onto_canonical(scheme, &mut canonical)
            .unwrap();
        let expected_canonical =
            pack_canonical_via_framebuffer(w, h, scheme, FrameLayout::default(), &canonical);

        // Path 2: populate Framebuffer with photo, then composite_onto_framebuffer.
        let req = scheme.required_len(w, h).unwrap();
        let mut fb_buf = vec![0u8; req];
        let mut fb = Framebuffer::new(&mut fb_buf, w, h, scheme).unwrap();
        for y in 0..h {
            for x in 0..w {
                fb.set_pixel(
                    x,
                    y,
                    photo[usize::from(y) * usize::from(w) + usize::from(x)],
                )
                .unwrap();
            }
        }
        overlay.composite_onto_framebuffer(&mut fb).unwrap();
        let mut expected_fb = vec![0u8; req];
        let fb_len = fb
            .pack_layout(FrameLayout::default(), &mut expected_fb)
            .unwrap();
        expected_fb.truncate(fb_len);
        assert_eq!(
            expected_fb, expected_canonical,
            "fb mismatch for {scheme:?}"
        );

        // Path 3: zero-framebuffer streaming ScanlinePacker across multiple stripe shapes.
        for shape in shapes {
            let mut packer = ScanlinePacker::new(w, h, scheme, FrameLayout::default()).unwrap();
            let mut source = overlay.stream_over_backdrop(backdrop).unwrap();
            let mut streamed = vec![0u8; packer.total_bytes()];
            let mut scratch = vec![0u8; 4096];
            let mut cursor = 0usize;
            while cursor < streamed.len() {
                let n = packer
                    .write_next(&mut source, shape, &mut scratch, &mut streamed[cursor..])
                    .unwrap();
                assert!(n > 0);
                cursor += n;
            }
            assert_eq!(
                streamed, expected_canonical,
                "streaming mismatch for scheme={scheme:?} shape={shape:?}"
            );
            assert!(source.culled_elements() > 0);
            assert!(source.drawn_elements() > 0);
        }
    }

    // Verify non-trivial FrameLayout quirks (COLUMN_MAJOR, MIRROR_X/Y, FRAME_SPLIT_HALVES,
    // ROW_ORDER_FOLD, PIXEL_PACK_NIBBLE, plane_invert).
    let quirk_cases = [
        (
            ColorScheme::BwrDualPlane,
            FrameLayout {
                frame_scan: (1 << 1) | (1 << 2),
                plane_invert: 1,
                ..FrameLayout::default()
            },
        ),
        (
            ColorScheme::Mono1Bpp,
            FrameLayout {
                frame_split: 1,
                part_width: 32,
                part_stride: 32,
                ..FrameLayout::default()
            },
        ),
        (
            ColorScheme::Bwry2Bpp,
            FrameLayout {
                pixel_pack: 1,
                row_order: 1,
                ..FrameLayout::default()
            },
        ),
        (
            ColorScheme::Spectra6Nibble,
            FrameLayout {
                frame_scan: 1 << 0,
                ..FrameLayout::default()
            },
        ),
    ];

    for (scheme, layout) in quirk_cases {
        let photo = synthetic_dithered_backdrop(w, h, scheme);
        let backdrop = OdlBackdrop::new(w, h, scheme, &photo).unwrap();
        let mut canonical = photo.clone();
        overlay
            .composite_onto_canonical(scheme, &mut canonical)
            .unwrap();
        let expected = pack_canonical_via_framebuffer(w, h, scheme, layout, &canonical);

        let mut packer = ScanlinePacker::new(w, h, scheme, layout).unwrap();
        let mut source = overlay.stream_over_backdrop(backdrop).unwrap();
        let mut actual = vec![0u8; packer.total_bytes()];
        let mut scratch = vec![0u8; 4096];
        let mut cursor = 0usize;
        while cursor < actual.len() {
            let n = packer
                .write_next(
                    &mut source,
                    ScanlineShape {
                        byte_columns: 3,
                        rows: 1,
                    },
                    &mut scratch,
                    &mut actual[cursor..],
                )
                .unwrap();
            cursor += n;
        }
        assert_eq!(actual, expected, "layout quirk mismatch for {layout:?}");
    }
}

#[test]
fn post_dither_overlay_matches_color_profile_raw_panel_codes_and_rgba_lut() {
    let w = 16u16;
    let h = 16u16;
    let mut display = DisplayConfig::zeroed();
    display.set_instance_number(0);
    display.set_pixel_width(w);
    display.set_pixel_height(h);
    display.set_color_scheme(ColorScheme::Gray4Bpp2 as u8);

    let mut mode_bytes = [0u8; DisplayMode::HEAD_LEN];
    mode_bytes[0] = 0;
    mode_bytes[1] = 1;
    mode_bytes[14] = 0xFF;
    mode_bytes[15] = 1;
    let mode = DisplayMode::decode(&mode_bytes).unwrap();

    let mut wire = [0u8; 160];
    let mut builder = FlexBuilder::new(&mut wire).unwrap();
    builder.push(&display).unwrap();
    builder.push(&mode).unwrap();
    let bytes = builder.finish().unwrap();
    let env = FlexEnvelope::parse_validated(bytes).unwrap();
    let profile = ColorProfile::from_flex(&env, 0, 1).unwrap();

    let photo = synthetic_dithered_backdrop(w, h, ColorScheme::Gray4Bpp2);
    let backdrop = OdlBackdrop::new(w, h, ColorScheme::Gray4Bpp2, &photo).unwrap();
    let elements = [OdlElement::Text(OdlText {
        x: OdlCoord::Px(2),
        y: OdlCoord::Px(4),
        text: "HI",
        scale: 1,
        color: OdlColor::Black,
        anchor: OdlAnchor::Lt,
        max_width: None,
        ellipsis: false,
        y_padding: 0,
    })];
    let overlay = OdlPostDitherOverlay::new(w, h, &elements).unwrap();

    // Populate profile Framebuffer with photo, then composite overlay on top.
    let req = ColorScheme::Gray4Bpp2.required_len(w, h).unwrap();
    let mut fb_buf = vec![0u8; req];
    let mut fb = Framebuffer::new_for_profile(&mut fb_buf, profile).unwrap();
    {
        use embedded_graphics_core::{
            pixelcolor::{Gray8, IntoStorage},
            prelude::{DrawTarget, Point},
            Pixel,
        };
        let mut target = fb
            .draw_profile_target(profile, 0, |idx: Gray8| idx.into_storage())
            .unwrap();
        for y in 0..h {
            for x in 0..w {
                let idx = photo[usize::from(y) * usize::from(w) + usize::from(x)];
                target
                    .draw_iter([Pixel(
                        Point::new(i32::from(x), i32::from(y)),
                        Gray8::new(idx),
                    )])
                    .unwrap();
            }
        }
    }
    overlay
        .composite_onto_profile_framebuffer(&mut fb, &profile)
        .unwrap();
    let mut expected = vec![0u8; req];
    let len = fb.pack_profile_layout(profile, &mut expected).unwrap();
    expected.truncate(len);

    // Compare against streaming ScanlinePacker::new_for_profile.
    let mut packer = ScanlinePacker::new_for_profile(profile, 0).unwrap();
    let mut source = overlay.stream_over_backdrop(backdrop).unwrap();
    let mut actual = vec![0u8; packer.total_bytes()];
    let mut scratch = vec![0u8; 256];
    let written = packer
        .write_next(
            &mut source,
            ScanlineShape {
                byte_columns: 2,
                rows: 1,
            },
            &mut scratch,
            &mut actual,
        )
        .unwrap();
    assert_eq!(written, actual.len());
    assert_eq!(actual, expected);

    // Verify RGBA8888 preview with custom measured palette LUT matches canonical expansion.
    let custom_lut = [[10, 11, 12], [70, 71, 72], [150, 151, 152], [235, 236, 237]];
    let mut rgba_from_backdrop = vec![0u8; usize::from(w) * usize::from(h) * 4];
    overlay
        .render_backdrop_with_overlay_rgba8888(
            &backdrop,
            Some(&custom_lut),
            &mut rgba_from_backdrop,
        )
        .unwrap();

    let mut canonical = photo.clone();
    overlay
        .composite_onto_canonical(ColorScheme::Gray4Bpp2, &mut canonical)
        .unwrap();
    let mut expected_rgba = Vec::with_capacity(rgba_from_backdrop.len());
    for &idx in &canonical {
        let [r, g, b] = custom_lut[usize::from(idx)];
        expected_rgba.extend_from_slice(&[r, g, b, 255]);
    }
    assert_eq!(rgba_from_backdrop, expected_rgba);
}

#[test]
fn post_dither_validation_and_error_boundaries_fail_closed() {
    assert_eq!(
        OdlBackdrop::new(0, 8, ColorScheme::Mono1Bpp, &[]),
        Err(OdlError::ZeroDimension)
    );
    assert_eq!(
        OdlBackdrop::new(4, 4, ColorScheme::Mono1Bpp, &[0u8; 10]),
        Err(OdlError::InvalidBackdropLength {
            expected: 16,
            actual: 10,
        })
    );
    assert_eq!(
        OdlBackdrop::new(2, 2, ColorScheme::Mono1Bpp, &[0, 1, 2, 0]),
        Err(OdlError::InvalidBackdropIndex {
            index: 2,
            palette_len: 2,
        })
    );
    assert_eq!(
        OdlPostDitherOverlay::with_limits_and_options(
            32,
            32,
            &[],
            OdlRenderLimits {
                max_canvas_dim: 16,
                ..OdlRenderLimits::default()
            },
            OdlOverlayOptions::default(),
        ),
        Err(OdlError::CanvasTooLarge {
            width: 32,
            height: 32,
            max: 16,
        })
    );

    let backdrop = OdlBackdrop::new(8, 8, ColorScheme::Mono1Bpp, &[1u8; 64]).unwrap();
    let overlay = OdlPostDitherOverlay::new(16, 8, &[]).unwrap();
    assert_eq!(
        overlay.stream_over_backdrop(backdrop).err(),
        Some(OdlError::DimensionsMismatch {
            expected_w: 16,
            expected_h: 8,
            actual_w: 8,
            actual_h: 8,
        })
    );
    let mut short_rgba = [0u8; 8];
    assert_eq!(
        overlay.composite_onto_rgba8888(ColorScheme::Mono1Bpp, &mut short_rgba, None),
        Err(OdlError::BufferTooSmall {
            required: 16 * 8 * 4,
            available: 8,
        })
    );
}

#[test]
fn stroke_limit_changes_invalidate_scene_and_overlay() {
    use od_imaging::odl::OdlScene;
    let elements = clock_weather_overlay("12:45", OdlBuiltinIcon::Sun);
    let scene = |limits| OdlScene::with_limits(96, 32, OdlColor::White, &elements, limits).unwrap();
    let overlay = |limits| {
        OdlPostDitherOverlay::with_limits_and_options(
            96,
            32,
            &elements,
            limits,
            OdlOverlayOptions::default(),
        )
        .unwrap()
    };
    let normal = OdlRenderLimits::default();
    let thin = OdlRenderLimits {
        max_stroke_width: 0,
        ..normal
    };
    let full = Ok(Some(od_imaging::DisplayRect {
        x: 0,
        y: 0,
        w: 96,
        h: 32,
    }));
    assert_eq!(scene(normal).dirty_regions(&scene(thin), 8), full);
    assert_eq!(overlay(normal).dirty_regions(&overlay(thin), 8), full);
}
