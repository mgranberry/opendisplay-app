use od_imaging::{pack_plane, FrameLayout, PlanePackOptions};

fn decode_hex(hex: &str) -> Vec<u8> {
    let (pairs, remainder) = hex.as_bytes().as_chunks::<2>();
    assert!(remainder.is_empty());
    pairs
        .iter()
        .map(|pair| u8::from_str_radix(core::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

#[test]
fn firmware_unified_320_frame_layout_vectors_match() {
    struct Vector {
        width: usize,
        height: usize,
        bits: usize,
        scheme: usize,
        plane: usize,
        white: u8,
        layout: FrameLayout,
        expected: &'static str,
    }
    let vectors = [
        Vector { width: 13, height: 5, bits: 2, scheme: 3, plane: 0, white: 1, layout: FrameLayout { frame_split: 0, frame_scan: 0, part_width: 0, part_stride: 0, plane_invert: 0, pixel_pack: 0, row_order: 0, reserved: [0; 4] }, expected: "396c93c04e1be48093c63940e4b14e00396c93c0" },
        Vector { width: 32, height: 6, bits: 2, scheme: 3, plane: 0, white: 1, layout: FrameLayout { frame_split: 1, frame_scan: 0, part_width: 0, part_stride: 0, plane_invert: 0, pixel_pack: 0, row_order: 1, reserved: [0; 4] }, expected: "4e1be4b1396c93c6396c93c64e1be4b1e4b14e1b93c6396c4e1be4b1396c93c6396c93c64e1be4b1e4b14e1b93c6396c" },
        Vector { width: 8, height: 7, bits: 2, scheme: 3, plane: 0, white: 1, layout: FrameLayout { frame_split: 0, frame_scan: 0, part_width: 0, part_stride: 0, plane_invert: 0, pixel_pack: 0, row_order: 1, reserved: [0; 4] }, expected: "93c6396c4e1b4e1b396c93c6e4b1" },
        Vector { width: 24, height: 5, bits: 1, scheme: 0, plane: 0, white: 1, layout: FrameLayout { frame_split: 1, frame_scan: 1, part_width: 16, part_stride: 8, plane_invert: 0, pixel_pack: 0, row_order: 0, reserved: [0; 4] }, expected: "5aa55aa55a5aa55aa55a5aa55aa55a5aa55aa55a" },
        Vector { width: 20, height: 4, bits: 1, scheme: 0, plane: 0, white: 1, layout: FrameLayout { frame_split: 1, frame_scan: 0, part_width: 16, part_stride: 8, plane_invert: 0, pixel_pack: 0, row_order: 0, reserved: [0; 4] }, expected: "5a5aa5a55a5aa5a55a5fa5af5a5fa5af" },
        Vector { width: 12, height: 4, bits: 2, scheme: 3, plane: 0, white: 1, layout: FrameLayout { frame_split: 0, frame_scan: 6, part_width: 0, part_stride: 0, plane_invert: 0, pixel_pack: 0, row_order: 0, reserved: [0; 4] }, expected: "b14e1b6c93c61be4b1c6396c" },
        Vector { width: 16, height: 3, bits: 4, scheme: 4, plane: 0, white: 1, layout: FrameLayout { frame_split: 1, frame_scan: 2, part_width: 0, part_stride: 0, plane_invert: 0, pixel_pack: 0, row_order: 0, reserved: [0; 4] }, expected: "0b2d5e70f6182b4da5c7f81aa187f4da5cb281e70f6d52b0" },
        Vector { width: 20, height: 3, bits: 1, scheme: 0, plane: 0, white: 1, layout: FrameLayout { frame_split: 0, frame_scan: 8, part_width: 0, part_stride: 0, plane_invert: 0, pixel_pack: 0, row_order: 0, reserved: [0; 4] }, expected: "5a5a0aa5a5055a5a0a" },
        Vector { width: 16, height: 5, bits: 1, scheme: 0, plane: 0, white: 1, layout: FrameLayout { frame_split: 0, frame_scan: 5, part_width: 0, part_stride: 0, plane_invert: 0, pixel_pack: 0, row_order: 0, reserved: [0; 4] }, expected: "5aa55aa55a5aa55aa55a" },
        Vector { width: 10, height: 3, bits: 2, scheme: 3, plane: 0, white: 1, layout: FrameLayout { frame_split: 0, frame_scan: 0, part_width: 0, part_stride: 0, plane_invert: 0, pixel_pack: 1, row_order: 0, reserved: [0; 4] }, expected: "032112302110320123322103301203" },
        Vector { width: 12, height: 4, bits: 2, scheme: 3, plane: 0, white: 1, layout: FrameLayout { frame_split: 0, frame_scan: 0, part_width: 0, part_stride: 0, plane_invert: 0, pixel_pack: 0, row_order: 2, reserved: [0; 4] }, expected: "43e916bce943e943bc1643e9" },
        Vector { width: 8, height: 6, bits: 2, scheme: 3, plane: 0, white: 1, layout: FrameLayout { frame_split: 0, frame_scan: 4, part_width: 0, part_stride: 0, plane_invert: 0, pixel_pack: 0, row_order: 2, reserved: [0; 4] }, expected: "1cb649e3b61ce3491cb649e3" },
        Vector { width: 13, height: 3, bits: 1, scheme: 0, plane: 0, white: 1, layout: FrameLayout { frame_split: 0, frame_scan: 0, part_width: 0, part_stride: 0, plane_invert: 1, pixel_pack: 0, row_order: 0, reserved: [0; 4] }, expected: "a5a75a5fa5a7" },
        Vector { width: 16, height: 3, bits: 1, scheme: 1, plane: 0, white: 0, layout: FrameLayout { frame_split: 0, frame_scan: 0, part_width: 0, part_stride: 0, plane_invert: 2, pixel_pack: 0, row_order: 0, reserved: [0; 4] }, expected: "5a5aa5a55a5a" },
        Vector { width: 16, height: 3, bits: 1, scheme: 1, plane: 1, white: 0, layout: FrameLayout { frame_split: 0, frame_scan: 0, part_width: 0, part_stride: 0, plane_invert: 2, pixel_pack: 0, row_order: 0, reserved: [0; 4] }, expected: "5a5aa5a55a5a" },
        Vector { width: 16, height: 4, bits: 4, scheme: 4, plane: 0, white: 1, layout: FrameLayout { frame_split: 1, frame_scan: 0, part_width: 0, part_stride: 0, plane_invert: 0, pixel_pack: 0, row_order: 0, reserved: [0; 4] }, expected: "07e5d2b0d4b2816fa18f7c5a7e5c2b09ad4f781a7e182bc50b25d6f0d4f681a3" },
    ];
    for vector in vectors {
        let codes: Vec<u8> = (0..vector.width * vector.height)
            .map(|i| {
                let x = i % vector.width;
                let y = i / vector.width;
                (((x * 7 + y * 13 + vector.plane * 5) ^ (x >> 2)) & ((1 << vector.bits) - 1)) as u8
            })
            .collect();
        let mut actual = vec![0; vector.expected.len() / 2];
        let plane_count = if vector.scheme == 1 || vector.scheme == 2 || vector.scheme == 5 {
            2
        } else {
            1
        };
        let written = pack_plane(
            &codes,
            vector.width,
            vector.height,
            PlanePackOptions {
                bits: vector.bits as u8,
                layout: vector.layout,
                white_code: vector.white,
                plane: vector.plane as u8,
                plane_count: plane_count as u8,
            },
            &mut actual,
        )
        .unwrap();
        assert_eq!(written, actual.len());
        let expected = decode_hex(vector.expected);
        assert_eq!(actual, expected);
    }
}

#[test]
fn additional_supported_schemes_match_upstream_layout_encoders() {
    // These upstream encoder outputs cover schemes absent from the Firmware_Unified vector file.
    let cases = [
        (
            11,
            3,
            1,
            0,
            1,
            2,
            FrameLayout {
                frame_scan: 10,
                plane_invert: 1,
                ..FrameLayout::default()
            },
            "2dfdd2fa2dfd",
        ),
        (
            11,
            3,
            1,
            1,
            0,
            2,
            FrameLayout {
                frame_scan: 10,
                plane_invert: 2,
                ..FrameLayout::default()
            },
            "d2fa2dfdd2fa",
        ),
        (
            9,
            5,
            1,
            0,
            1,
            2,
            FrameLayout {
                frame_scan: 4,
                plane_invert: 1,
                row_order: 1,
                ..FrameLayout::default()
            },
            "a5ffa5ff5a7f5a7fa5ff",
        ),
        (
            9,
            5,
            1,
            1,
            0,
            2,
            FrameLayout {
                frame_scan: 4,
                plane_invert: 2,
                row_order: 1,
                ..FrameLayout::default()
            },
            "5a7f5a7fa5ffa5ff5a7f",
        ),
        (
            7,
            3,
            4,
            0,
            15,
            1,
            FrameLayout {
                frame_scan: 10,
                row_order: 1,
                ..FrameLayout::default()
            },
            "c5f7180a2b5d7e0016284b0d",
        ),
    ];
    for (width, height, bits, plane, white, planes, layout, expected_hex) in cases {
        let codes: Vec<u8> = (0..width * height)
            .map(|i| {
                let x = i % width;
                let y = i / width;
                (((x * 7 + y * 13 + plane * 5) ^ (x >> 2)) & ((1 << bits) - 1)) as u8
            })
            .collect();
        let mut actual = vec![0; expected_hex.len() / 2];
        pack_plane(
            &codes,
            width,
            height,
            PlanePackOptions {
                bits: bits as u8,
                layout,
                white_code: white,
                plane: plane as u8,
                plane_count: planes as u8,
            },
            &mut actual,
        )
        .unwrap();
        let expected = decode_hex(expected_hex);
        assert_eq!(actual, expected);
    }
}
