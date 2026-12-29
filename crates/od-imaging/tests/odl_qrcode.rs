use od_imaging::odl::{OdlAnchor, OdlColor, OdlCoord, OdlElement, OdlQrCode, OdlQrEcc, OdlScene};
use od_imaging::{ColorScheme, FrameLayout, Framebuffer, ScanlinePacker, ScanlineShape};

const FINDER_7X7: [[bool; 7]; 7] = [
    [true, true, true, true, true, true, true],
    [true, false, false, false, false, false, true],
    [true, false, true, true, true, false, true],
    [true, false, true, true, true, false, true],
    [true, false, true, true, true, false, true],
    [true, false, false, false, false, false, true],
    [true, true, true, true, true, true, true],
];

const ALIGNMENT_5X5: [[bool; 5]; 5] = [
    [true, true, true, true, true],
    [true, false, false, false, true],
    [true, false, true, false, true],
    [true, false, false, false, true],
    [true, true, true, true, true],
];

fn pixel_is_dark(rgba: &[u8], width: u16, x: usize, y: usize) -> bool {
    let idx = (y * usize::from(width) + x) * 4;
    rgba[idx..idx + 4] == [0x17, 0x16, 0x15, 0xFF]
}

fn pixel_is_white(rgba: &[u8], width: u16, x: usize, y: usize) -> bool {
    let idx = (y * usize::from(width) + x) * 4;
    rgba[idx..idx + 4] == [0xF8, 0xF6, 0xF1, 0xFF]
}

#[derive(Clone, Copy)]
struct QrGrid {
    width: u16,
    ox: usize,
    oy: usize,
    module_px: usize,
}

fn assert_module_block(rgba: &[u8], grid: QrGrid, mx: usize, my: usize, expected_dark: bool) {
    for dy in 0..grid.module_px {
        for dx in 0..grid.module_px {
            let px = grid.ox + mx * grid.module_px + dx;
            let py = grid.oy + my * grid.module_px + dy;
            if expected_dark {
                assert!(
                    pixel_is_dark(rgba, grid.width, px, py),
                    "expected dark pixel at module ({mx},{my}) px ({px},{py})"
                );
            } else {
                assert!(
                    pixel_is_white(rgba, grid.width, px, py),
                    "expected light pixel at module ({mx},{my}) px ({px},{py})"
                );
            }
        }
    }
}

#[test]
fn qrcode_hello_world_exact_finders_timing_dark_module_and_quiet_zone() {
    // "HELLO WORLD" at ECC Medium encodes as ISO/IEC 18004 Version 1 (21×21 modules).
    // With quiet_zone = 4, total logical modules = 29; box_size = 58 gives exact module_px = 2
    // and an exact 8 px (4-module) quiet zone on all four sides.
    let elements = [OdlElement::QrCode(OdlQrCode {
        x: OdlCoord::Px(4),
        y: OdlCoord::Px(6),
        data: "HELLO WORLD",
        box_size: 58,
        quiet_zone: 4,
        color: OdlColor::Black,
        background: OdlColor::White,
        ecc: OdlQrEcc::Medium,
        anchor: OdlAnchor::Lt,
        y_padding: 0,
    })];
    let width = 72u16;
    let height = 72u16;
    let scene = OdlScene::new(width, height, OdlColor::White, &elements).unwrap();
    let mut rgba = vec![0u8; usize::from(width) * usize::from(height) * 4];
    scene
        .render_to_rgba8888(ColorScheme::Mono1Bpp, &mut rgba)
        .unwrap();

    let box_ox = 4usize;
    let box_oy = 6usize;
    let module_px = 2usize;
    let quiet_px = 4 * module_px;
    let matrix_ox = box_ox + quiet_px;
    let matrix_oy = box_oy + quiet_px;
    let modules = 21usize;

    // 1. Verify full 4-module quiet zone around all 4 edges is light.
    for y in box_oy..(box_oy + 58) {
        for x in box_ox..(box_ox + 58) {
            let in_matrix = x >= matrix_ox
                && x < matrix_ox + modules * module_px
                && y >= matrix_oy
                && y < matrix_oy + modules * module_px;
            if !in_matrix {
                assert!(
                    pixel_is_white(&rgba, width, x, y),
                    "quiet zone pixel ({x},{y}) must be light"
                );
            }
        }
    }

    let grid = QrGrid {
        width,
        ox: matrix_ox,
        oy: matrix_oy,
        module_px,
    };

    // 2. Verify exact 7×7 finder patterns at top-left, top-right, bottom-left.
    let finder_origins = [(0usize, 0usize), (modules - 7, 0), (0, modules - 7)];
    for (fx, fy) in finder_origins {
        for (dy, row) in FINDER_7X7.iter().enumerate() {
            for (dx, &dark) in row.iter().enumerate() {
                assert_module_block(&rgba, grid, fx + dx, fy + dy, dark);
            }
        }
    }

    // 3. Verify 1-module light separators adjacent to all 3 finder patterns.
    for i in 0..8 {
        assert_module_block(&rgba, grid, 7, i, false);
        assert_module_block(&rgba, grid, i, 7, false);
        assert_module_block(&rgba, grid, modules - 8, i, false);
        assert_module_block(&rgba, grid, modules - 1 - i, 7, false);
        assert_module_block(&rgba, grid, 7, modules - 1 - i, false);
        assert_module_block(&rgba, grid, i, modules - 8, false);
    }

    // 4. Verify alternating timing patterns along row 6 and col 6 (indices 8..=12).
    for i in 8..(modules - 8) {
        let expected_dark = i % 2 == 0;
        assert_module_block(&rgba, grid, i, 6, expected_dark);
        assert_module_block(&rgba, grid, 6, i, expected_dark);
    }

    // 5. Verify ISO/IEC 18004 fixed dark module at (8, 4*version + 9) = (8, 13).
    assert_module_block(&rgba, grid, 8, 13, true);
}

#[test]
fn qrcode_opendisplay_url_has_v2_alignment_pattern_and_differs_from_other_payloads() {
    // "https://opendisplay.org" (23 bytes) at ECC Medium encodes as Version 2 (25×25 modules),
    // which includes a 5×5 alignment pattern centered at (18, 18) (spanning 16..=20).
    // box_size = 66 = 33 * 2 -> exact module_px = 2 and 4-module quiet zone.
    let render = |data: &str| {
        let elements = [OdlElement::QrCode(OdlQrCode {
            x: OdlCoord::Px(0),
            y: OdlCoord::Px(0),
            data,
            box_size: 66,
            quiet_zone: 4,
            color: OdlColor::Black,
            background: OdlColor::White,
            ecc: OdlQrEcc::Medium,
            anchor: OdlAnchor::Lt,
            y_padding: 0,
        })];
        let scene = OdlScene::new(66, 66, OdlColor::White, &elements).unwrap();
        let mut rgba = vec![0u8; 66 * 66 * 4];
        scene
            .render_to_rgba8888(ColorScheme::Mono1Bpp, &mut rgba)
            .unwrap();
        rgba
    };

    let url_rgba = render("https://opendisplay.org");
    let other_rgba = render("https://example.org/test");
    assert_ne!(
        url_rgba, other_rgba,
        "distinct QR payloads must render distinct module matrices"
    );

    // Verify 5×5 alignment pattern at (16..=20, 16..=20) with module_px = 2, matrix_origin = 8.
    let grid = QrGrid {
        width: 66,
        ox: 8,
        oy: 8,
        module_px: 2,
    };
    for (dy, row) in ALIGNMENT_5X5.iter().enumerate() {
        for (dx, &dark) in row.iter().enumerate() {
            assert_module_block(&url_rgba, grid, 16 + dx, 16 + dy, dark);
        }
    }
}

#[test]
fn qrcode_scanline_streaming_matches_framebuffer_and_dirty_regions() {
    let make_el = |data| {
        [OdlElement::QrCode(OdlQrCode {
            x: OdlCoord::Px(8),
            y: OdlCoord::Px(8),
            data,
            box_size: 66,
            quiet_zone: 4,
            color: OdlColor::Red,
            background: OdlColor::White,
            ecc: OdlQrEcc::Medium,
            anchor: OdlAnchor::Lt,
            y_padding: 4,
        })]
    };

    let elems_a = make_el("https://opendisplay.org");
    let elems_b = make_el("https://opendisplay.org/v2");
    let scene_a = OdlScene::new(88, 88, OdlColor::White, &elems_a).unwrap();
    let scene_b = OdlScene::new(88, 88, OdlColor::White, &elems_b).unwrap();

    // Framebuffer wire output vs striped OdlScanlineSource wire output must be byte-identical.
    let scheme = ColorScheme::BwrDualPlane;
    let layout = FrameLayout::default();
    let req = scheme.required_len(88, 88).unwrap();
    let mut fb_buf = vec![0u8; req];
    let mut fb = Framebuffer::new(&mut fb_buf, 88, 88, scheme).unwrap();
    scene_a.render_to_framebuffer(&mut fb).unwrap();
    let mut expected_wire = vec![0u8; req];
    let packed_len = fb.pack_layout(layout, &mut expected_wire).unwrap();
    expected_wire.truncate(packed_len);

    let shapes = [
        ScanlineShape {
            byte_columns: 1,
            rows: 1,
        },
        ScanlineShape {
            byte_columns: 7,
            rows: 3,
        },
        ScanlineShape {
            byte_columns: 11,
            rows: 16,
        },
    ];
    for shape in shapes {
        let mut packer = ScanlinePacker::new(88, 88, scheme, layout).unwrap();
        let mut source = scene_a.scanline_source();
        let mut scratch = vec![0u8; 4096];
        let mut streamed_wire = vec![0u8; packer.total_bytes()];
        let mut offset = 0usize;
        while offset < streamed_wire.len() {
            let n = packer
                .write_next(
                    &mut source,
                    shape,
                    &mut scratch,
                    &mut streamed_wire[offset..],
                )
                .unwrap();
            assert!(n > 0);
            offset += n;
        }
        assert_eq!(
            streamed_wire, expected_wire,
            "streaming QR scanline wire bytes must match framebuffer for shape={shape:?}"
        );
    }

    // Dirty-region diffing: identical scene -> None; payload change -> QR bounding box.
    assert_eq!(scene_a.dirty_regions(&scene_a, 8).unwrap(), None);
    let dirty = scene_a
        .dirty_regions(&scene_b, 8)
        .unwrap()
        .expect("payload change must mark QR box dirty");
    assert_eq!(dirty.x, 8);
    assert_eq!(dirty.y, 8);
    assert!(dirty.w >= 66 && dirty.h >= 66);
}

#[test]
fn qrcode_fails_closed_on_empty_oversized_and_undersized_box() {
    let long_payload = "A".repeat(400);
    let cases = [
        ("", 64u16),
        (long_payload.as_str(), 128),
        ("HELLO WORLD", 0),
        ("HELLO WORLD", 10), // smaller than 21×21 Version 1 modules
    ];

    for (data, box_size) in cases {
        let elements = [OdlElement::QrCode(OdlQrCode {
            x: OdlCoord::Px(4),
            y: OdlCoord::Px(4),
            data,
            box_size,
            quiet_zone: 4,
            color: OdlColor::Black,
            background: OdlColor::White,
            ecc: OdlQrEcc::Medium,
            anchor: OdlAnchor::Lt,
            y_padding: 0,
        })];
        let scene = OdlScene::new(140, 140, OdlColor::White, &elements).unwrap();
        let mut rgba = vec![0u8; 140 * 140 * 4];
        scene
            .render_to_rgba8888(ColorScheme::Mono1Bpp, &mut rgba)
            .unwrap();

        let dark_count = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| **px == [0x17, 0x16, 0x15, 0xFF])
            .count();
        assert_eq!(
            dark_count,
            0,
            "fail-closed QR case (len={}, box_size={}) must not draw corrupted dark modules",
            data.len(),
            box_size
        );
    }
}
