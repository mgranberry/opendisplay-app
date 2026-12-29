use od_imaging::odl::{
    OdlAnchor, OdlBuiltinIcon, OdlCircle, OdlColor, OdlCoord, OdlElement, OdlError, OdlIcon,
    OdlIconSource, OdlImage, OdlImageFormat, OdlLine, OdlMultiline, OdlPlot, OdlPlotStyle,
    OdlProgressBar, OdlProgressDirection, OdlRect, OdlRenderLimits, OdlScene, OdlText,
};
use od_imaging::{
    ColorProfile, ColorScheme, DisplayRect, FrameLayout, Framebuffer, ScanlinePacker, ScanlineShape,
};
use od_proto::{
    config::{FlexBuilder, FlexEnvelope},
    generated::tlv_schema::{DisplayConfig, DisplayMode},
};

fn rich_scene_elements<'a>(plot_vals: &'a [i32], img_rgb: &'a [u8]) -> [OdlElement<'a>; 9] {
    [
        OdlElement::Rectangle(OdlRect {
            x_start: OdlCoord::Px(0),
            y_start: OdlCoord::Px(0),
            x_end: OdlCoord::percent(100),
            y_end: OdlCoord::Px(14),
            fill: OdlColor::Black,
            outline: OdlColor::Transparent,
            width: 0,
            radius: 0,
            y_padding: 2,
        }),
        OdlElement::Text(OdlText {
            x: OdlCoord::Px(4),
            y: OdlCoord::Px(3),
            text: "RODIE 72F",
            scale: 1,
            color: OdlColor::White,
            anchor: OdlAnchor::Lt,
            max_width: Some(56),
            ellipsis: true,
            y_padding: 2,
        }),
        OdlElement::Icon(OdlIcon {
            x: OdlCoord::Px(54),
            y: OdlCoord::Px(3),
            source: OdlIconSource::Builtin(OdlBuiltinIcon::Bell),
            scale: 1,
            color: OdlColor::Accent,
            anchor: OdlAnchor::Lt,
            y_padding: 0,
        }),
        OdlElement::Multiline(OdlMultiline {
            x: OdlCoord::Px(2),
            y: OdlCoord::Auto,
            text: "Line 1\nLine 2",
            scale: 1,
            color: OdlColor::Black,
            anchor: OdlAnchor::Lt,
            max_width: Some(40),
            line_spacing: 1,
            max_lines: Some(2),
            y_padding: 2,
        }),
        OdlElement::ProgressBar(OdlProgressBar {
            x_start: OdlCoord::Px(2),
            y_start: OdlCoord::Px(32),
            x_end: OdlCoord::Px(30),
            y_end: OdlCoord::Px(40),
            percent: 65,
            direction: OdlProgressDirection::Right,
            background: OdlColor::White,
            fill: OdlColor::Accent,
            outline: OdlColor::Black,
            width: 1,
            show_percentage: true,
            y_padding: 0,
        }),
        OdlElement::Circle(OdlCircle {
            x: OdlCoord::Px(50),
            y: OdlCoord::Px(26),
            radius: 6,
            fill: OdlColor::HalfRed,
            outline: OdlColor::Black,
            width: 1,
            y_padding: 0,
        }),
        OdlElement::Line(OdlLine {
            x_start: OdlCoord::Px(2),
            y_start: OdlCoord::Px(42),
            x_end: OdlCoord::Px(60),
            y_end: OdlCoord::Px(42),
            fill: OdlColor::HalfBlack,
            width: 1,
            y_padding: 0,
        }),
        OdlElement::Plot(OdlPlot {
            x_start: OdlCoord::Px(2),
            y_start: OdlCoord::Px(44),
            x_end: OdlCoord::Px(42),
            y_end: OdlCoord::Px(60),
            values: plot_vals,
            min_val: Some(0),
            max_val: Some(100),
            style: OdlPlotStyle::Line,
            color: OdlColor::Black,
            accent_color: OdlColor::Accent,
            accent_threshold: Some(80),
            grid_color: OdlColor::Gray,
            show_grid: true,
            line_width: 1,
            y_padding: 0,
        }),
        OdlElement::Image(OdlImage {
            x: OdlCoord::Px(46),
            y: OdlCoord::Px(46),
            width: 4,
            height: 4,
            format: OdlImageFormat::Rgb888,
            data: img_rgb,
            anchor: OdlAnchor::Lt,
            y_padding: 0,
        }),
    ]
}

fn stream_pack_scene(
    scene: &OdlScene<'_>,
    scheme: ColorScheme,
    layout: FrameLayout,
    shape: ScanlineShape,
) -> (Vec<u8>, usize, usize) {
    let mut packer =
        ScanlinePacker::new(scene.width(), scene.height(), scheme, layout).expect("packer");
    let mut source = scene.scanline_source();
    let total = packer.total_bytes();
    let mut out = vec![0u8; total];
    let mut pixel_scratch = vec![0u8; 4096];
    let mut cursor = 0usize;
    while cursor < total {
        let written = packer
            .write_next(&mut source, shape, &mut pixel_scratch, &mut out[cursor..])
            .expect("write_next");
        assert!(written > 0);
        cursor += written;
    }
    (out, source.culled_elements(), source.drawn_elements())
}

#[test]
fn streaming_odl_matches_framebuffer_across_all_8_schemes_and_stripe_shapes() {
    let plot_vals = [15, 35, 55, 85, 92, 60, 40];
    let img_rgb = [
        0, 0, 0, 255, 255, 255, 220, 30, 30, 235, 200, 0, 30, 90, 180, 36, 122, 69, 0, 0, 0, 255,
        255, 255, 220, 30, 30, 235, 200, 0, 30, 90, 180, 36, 122, 69, 0, 0, 0, 255, 255, 255, 220,
        30, 30, 235, 200, 0,
    ];
    let elements = rich_scene_elements(&plot_vals, &img_rgb);
    let scene = OdlScene::new(64, 64, OdlColor::White, &elements).unwrap();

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
            byte_columns: 3,
            rows: 1,
        },
        ScanlineShape {
            byte_columns: 7,
            rows: 1,
        },
        ScanlineShape {
            byte_columns: 64,
            rows: 5,
        },
    ];

    for scheme in schemes {
        let req = scheme.required_len(64, 64).unwrap();
        let mut fb_storage = vec![0u8; req];
        let mut fb = Framebuffer::new(&mut fb_storage, 64, 64, scheme).unwrap();
        scene.render_to_framebuffer(&mut fb).unwrap();
        let mut expected = vec![0u8; req];
        let packed_len = fb
            .pack_layout(FrameLayout::default(), &mut expected)
            .unwrap();
        expected.truncate(packed_len);

        for shape in shapes {
            let (actual, culled, drawn) =
                stream_pack_scene(&scene, scheme, FrameLayout::default(), shape);
            assert_eq!(
                actual, expected,
                "wire mismatch for scheme={scheme:?} shape={shape:?}"
            );
            assert!(culled > 0, "expected spatial culling for shape={shape:?}");
            assert!(drawn > 0);
        }
    }
}

#[test]
fn streaming_odl_matches_framebuffer_across_panel_flex_layout_quirks() {
    let plot_vals = [10, 45, 90, 25];
    let img_rgb = [210u8; 48];
    let elements = rich_scene_elements(&plot_vals, &img_rgb);
    let scene = OdlScene::new(64, 64, OdlColor::White, &elements).unwrap();

    let layouts = [
        (
            ColorScheme::BwrDualPlane,
            FrameLayout {
                frame_scan: (1 << 1) | (1 << 2),
                plane_invert: 1,
                ..FrameLayout::default()
            },
        ),
        (
            ColorScheme::BwrDualPlane,
            FrameLayout {
                frame_scan: 1 << 0,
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
            ColorScheme::Mono1Bpp,
            FrameLayout {
                row_order: 1,
                ..FrameLayout::default()
            },
        ),
        (
            ColorScheme::BwrDualPlane,
            FrameLayout {
                frame_scan: 1 << 3, // LSB_FIRST
                ..FrameLayout::default()
            },
        ),
        (
            ColorScheme::Bwry2Bpp,
            FrameLayout {
                row_order: 2,
                ..FrameLayout::default()
            },
        ),
    ];

    for (scheme, layout) in layouts {
        let req = scheme.required_len(64, 64).unwrap();
        let mut fb_storage = vec![0u8; req];
        let mut fb = Framebuffer::new(&mut fb_storage, 64, 64, scheme).unwrap();
        scene.render_to_framebuffer(&mut fb).unwrap();
        let mut expected = vec![0u8; req * 2];
        let packed_len = fb.pack_layout(layout, &mut expected).unwrap();
        expected.truncate(packed_len);

        let shape = ScanlineShape {
            byte_columns: 3,
            rows: 1,
        };
        let (actual, culled, _) = stream_pack_scene(&scene, scheme, layout, shape);
        assert_eq!(actual, expected, "layout quirk mismatch for {layout:?}");
        assert!(culled > 0);
    }

    let nibble_layout = FrameLayout {
        pixel_pack: 1, // 2-bit-code NIBBLE
        ..FrameLayout::default()
    };
    let scheme = ColorScheme::Bwry2Bpp;
    let req = scheme.required_len(64, 64).unwrap();
    let mut fb_storage = vec![0u8; req];
    let mut fb = Framebuffer::new(&mut fb_storage, 64, 64, scheme).unwrap();
    scene.render_to_framebuffer(&mut fb).unwrap();
    let mut expected = vec![0u8; req * 2];
    let packed_len = fb.pack_layout(nibble_layout, &mut expected).unwrap();
    expected.truncate(packed_len);
    let (actual, _, _) = stream_pack_scene(
        &scene,
        scheme,
        nibble_layout,
        ScanlineShape {
            byte_columns: 5,
            rows: 1,
        },
    );
    assert_eq!(actual, expected);
}

#[test]
fn streaming_odl_matches_color_profile_raw_panel_codes() {
    let mut display = DisplayConfig::zeroed();
    display.set_instance_number(0);
    display.set_pixel_width(16);
    display.set_pixel_height(16);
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

    let elements = [
        OdlElement::Rectangle(OdlRect {
            x_start: OdlCoord::Px(0),
            y_start: OdlCoord::Px(0),
            x_end: OdlCoord::Px(16),
            y_end: OdlCoord::Px(8),
            fill: OdlColor::Gray,
            outline: OdlColor::Black,
            width: 1,
            radius: 0,
            y_padding: 0,
        }),
        OdlElement::Text(OdlText {
            x: OdlCoord::Px(2),
            y: OdlCoord::Px(1),
            text: "OK",
            scale: 1,
            color: OdlColor::White,
            anchor: OdlAnchor::Lt,
            max_width: None,
            ellipsis: false,
            y_padding: 0,
        }),
    ];
    let scene = OdlScene::new(16, 16, OdlColor::White, &elements).unwrap();

    let req = ColorScheme::Gray4Bpp2.required_len(16, 16).unwrap();
    let mut fb_storage = vec![0u8; req];
    let mut fb = Framebuffer::new_for_profile(&mut fb_storage, profile).unwrap();
    scene
        .render_to_profile_framebuffer(&mut fb, &profile)
        .unwrap();
    let mut expected = vec![0u8; req];
    let len = fb.pack_profile_layout(profile, &mut expected).unwrap();
    expected.truncate(len);

    let mut packer = ScanlinePacker::new_for_profile(profile, 0).unwrap();
    let mut source = scene.scanline_source();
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
}

#[test]
fn rgba8888_preview_and_dirty_regions_and_bar_plot_work() {
    let vals_a = [20, 40, 60, 85];
    let vals_b = [20, 40, 60, 95];
    let base_a = [
        OdlElement::Text(OdlText {
            x: OdlCoord::Px(4),
            y: OdlCoord::Px(4),
            text: "TEMP",
            scale: 1,
            color: OdlColor::Black,
            anchor: OdlAnchor::Lt,
            max_width: None,
            ellipsis: false,
            y_padding: 2,
        }),
        OdlElement::Plot(OdlPlot {
            x_start: OdlCoord::Px(10),
            y_start: OdlCoord::Px(20),
            x_end: OdlCoord::Px(42),
            y_end: OdlCoord::Px(44),
            values: &vals_a,
            min_val: Some(0),
            max_val: Some(100),
            style: OdlPlotStyle::Bar,
            color: OdlColor::Black,
            accent_color: OdlColor::Red,
            accent_threshold: Some(80),
            grid_color: OdlColor::Transparent,
            show_grid: false,
            line_width: 1,
            y_padding: 0,
        }),
    ];
    let base_b = [
        base_a[0],
        OdlElement::Plot(OdlPlot {
            values: &vals_b,
            ..match base_a[1] {
                OdlElement::Plot(p) => p,
                _ => unreachable!(),
            }
        }),
    ];

    let scene_a = OdlScene::new(64, 64, OdlColor::White, &base_a).unwrap();
    let scene_b = OdlScene::new(64, 64, OdlColor::White, &base_b).unwrap();

    assert_eq!(scene_a.dirty_regions(&scene_a, 8).unwrap(), None);

    let dirty = scene_a.dirty_regions(&scene_b, 8).unwrap().unwrap();
    assert_eq!(
        dirty,
        DisplayRect {
            x: 8,
            y: 20,
            w: 40,
            h: 24,
        }
    );

    let mut rgba = vec![0u8; 64 * 64 * 4];
    scene_a
        .render_to_rgba8888(ColorScheme::BwrDualPlane, &mut rgba)
        .unwrap();
    assert_eq!(&rgba[0..4], &[0xF8, 0xF6, 0xF1, 0xFF]);
    let has_red = rgba.as_chunks::<4>().0.contains(&[0xC8, 0x28, 0x29, 0xFF]);
    assert!(has_red);
}

#[test]
fn hardening_limits_and_malformed_elements_never_panic() {
    assert_eq!(
        OdlScene::new(0, 64, OdlColor::White, &[]),
        Err(OdlError::ZeroDimension)
    );
    assert_eq!(
        OdlScene::with_limits(
            300,
            64,
            OdlColor::White,
            &[],
            OdlRenderLimits {
                max_canvas_dim: 256,
                ..OdlRenderLimits::default()
            }
        ),
        Err(OdlError::CanvasTooLarge {
            width: 300,
            height: 64,
            max: 256,
        })
    );

    let bad = [
        OdlElement::Rectangle(OdlRect {
            x_start: OdlCoord::Px(40),
            y_start: OdlCoord::Px(40),
            x_end: OdlCoord::Px(10),
            y_end: OdlCoord::Px(10),
            fill: OdlColor::Black,
            outline: OdlColor::Red,
            width: 5,
            radius: 4,
            y_padding: 0,
        }),
        OdlElement::Line(OdlLine {
            x_start: OdlCoord::Px(i32::MIN),
            y_start: OdlCoord::Px(i32::MAX),
            x_end: OdlCoord::Px(i32::MAX),
            y_end: OdlCoord::Px(i32::MIN),
            fill: OdlColor::Black,
            width: 2,
            y_padding: 0,
        }),
        OdlElement::Image(OdlImage {
            x: OdlCoord::Px(-10),
            y: OdlCoord::Px(-10),
            width: 8,
            height: 8,
            format: OdlImageFormat::Indexed,
            data: &[0u8; 2],
            anchor: OdlAnchor::Lt,
            y_padding: 0,
        }),
    ];
    let scene = OdlScene::new(32, 32, OdlColor::White, &bad).unwrap();
    let mut rgba = vec![0u8; 32 * 32 * 4];
    scene
        .render_to_rgba8888(ColorScheme::Mono1Bpp, &mut rgba)
        .unwrap();

    assert_eq!(OdlColor::parse("hb"), Some(OdlColor::HalfBlack));
    assert_eq!(OdlColor::parse("accent"), Some(OdlColor::Accent));
    assert_eq!(
        OdlColor::parse("#f0a"),
        Some(OdlColor::Rgb(0xFF, 0x00, 0xAA))
    );
    assert_eq!(
        OdlColor::parse("#123456"),
        Some(OdlColor::Rgb(0x12, 0x34, 0x56))
    );
    assert_eq!(OdlColor::parse("nope"), None);
    assert_eq!(OdlAnchor::parse("mm"), Some(OdlAnchor::Mm));
    assert_eq!(OdlAnchor::parse("la"), Some(OdlAnchor::La));
    assert_eq!(OdlAnchor::parse("zz"), None);

    // Out-of-range indexed image pixels clamp to palette index 0 across both
    // Framebuffer and RGBA8888 WYSIWYG preview backends.
    let oob_elems = [OdlElement::Image(OdlImage {
        x: OdlCoord::Px(0),
        y: OdlCoord::Px(0),
        width: 2,
        height: 1,
        format: OdlImageFormat::Indexed,
        data: &[99, 1],
        anchor: OdlAnchor::Lt,
        y_padding: 0,
    })];
    let ref_elems = [OdlElement::Image(OdlImage {
        x: OdlCoord::Px(0),
        y: OdlCoord::Px(0),
        width: 2,
        height: 1,
        format: OdlImageFormat::Indexed,
        data: &[0, 1],
        anchor: OdlAnchor::Lt,
        y_padding: 0,
    })];
    let oob_scene = OdlScene::new(2, 1, OdlColor::White, &oob_elems).unwrap();
    let ref_scene = OdlScene::new(2, 1, OdlColor::White, &ref_elems).unwrap();
    let req = ColorScheme::Mono1Bpp.required_len(2, 1).unwrap();
    let mut oob_fb_buf = vec![0u8; req];
    let mut ref_fb_buf = vec![0u8; req];
    let mut oob_fb = Framebuffer::new(&mut oob_fb_buf, 2, 1, ColorScheme::Mono1Bpp).unwrap();
    let mut ref_fb = Framebuffer::new(&mut ref_fb_buf, 2, 1, ColorScheme::Mono1Bpp).unwrap();
    oob_scene.render_to_framebuffer(&mut oob_fb).unwrap();
    ref_scene.render_to_framebuffer(&mut ref_fb).unwrap();
    assert_eq!(oob_fb_buf, ref_fb_buf);

    let mut oob_rgba = [0u8; 8];
    oob_scene
        .render_to_rgba8888(ColorScheme::Mono1Bpp, &mut oob_rgba)
        .unwrap();
    assert_eq!(
        &oob_rgba[0..4],
        &OdlColor::palette_index_to_rgba(ColorScheme::Mono1Bpp, 0)
    );
    assert_eq!(
        &oob_rgba[4..8],
        &OdlColor::palette_index_to_rgba(ColorScheme::Mono1Bpp, 1)
    );
    assert_eq!(OdlColor::parse("orange"), Some(OdlColor::Rgb(224, 108, 31)));
}

#[test]
fn stripes_and_dirty_bounds_cover_overhanging_ink() {
    let mut elements = rich_scene_elements(&[100, 0], &[]);
    let OdlElement::Plot(plot) = &mut elements[7] else {
        unreachable!()
    };
    plot.line_width = 5;
    let OdlElement::ProgressBar(bar) = &mut elements[4] else {
        unreachable!()
    };
    bar.x_end = OdlCoord::Px(10);
    bar.y_end = OdlCoord::Px(34);
    bar.fill = OdlColor::White;
    let scheme = ColorScheme::Mono1Bpp;
    let empty = OdlScene::new(64, 64, OdlColor::White, &[]).unwrap();
    for element in [elements[7], elements[4]] {
        let single = [element];
        let scene = OdlScene::new(64, 64, OdlColor::White, &single).unwrap();
        let mut bytes = [0; 512];
        let mut fb = Framebuffer::new(&mut bytes, 64, 64, scheme).unwrap();
        scene.render_to_framebuffer(&mut fb).unwrap();
        let (stream, _, _) = stream_pack_scene(
            &scene,
            scheme,
            FrameLayout::default(),
            ScanlineShape {
                rows: 1,
                byte_columns: 1,
            },
        );
        let dirty = empty.dirty_regions(&scene, 1).unwrap().unwrap();
        for (i, &byte) in bytes.iter().enumerate() {
            assert_eq!(stream[i], byte, "byte {i}");
            for bit in 0..8 {
                if byte & (128 >> bit) == 0 {
                    assert!(dirty.contains((i % 8 * 8 + bit) as u16, (i / 8) as u16));
                }
            }
        }
    }
}

#[test]
fn extreme_shape_coordinates_and_zero_stroke_limit() {
    let mut elements = rich_scene_elements(&[100, 0], &[]);
    let OdlElement::ProgressBar(bar) = &mut elements[4] else {
        unreachable!()
    };
    bar.x_start = OdlCoord::Px(0);
    bar.x_end = OdlCoord::Px(i32::MAX);
    bar.show_percentage = false;
    bar.fill = OdlColor::Black;
    let OdlElement::Rectangle(rect) = &mut elements[0] else {
        unreachable!()
    };
    rect.x_start = OdlCoord::Px(0);
    rect.y_start = OdlCoord::Px(0);
    rect.x_end = OdlCoord::Px(i32::MAX);
    rect.y_end = OdlCoord::Px(i32::MAX);
    rect.radius = u16::MAX;
    rect.fill = OdlColor::Black;
    let shapes = [elements[0], elements[4], elements[6], elements[7]];
    let scene = OdlScene::with_limits(
        64,
        64,
        OdlColor::White,
        &shapes,
        OdlRenderLimits {
            max_stroke_width: 0,
            ..Default::default()
        },
    )
    .unwrap();
    let mut bytes = [0; 512];
    let mut fb = Framebuffer::new(&mut bytes, 64, 64, ColorScheme::Mono1Bpp).unwrap();
    scene.render_to_framebuffer(&mut fb).unwrap();
    assert_eq!(bytes[0], 0xff);
    assert_eq!(bytes[32 * 8], 0);
    assert_eq!(bytes[42 * 8], 0xff);
}
