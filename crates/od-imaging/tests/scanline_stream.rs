use od_imaging::{
    ColorScheme, FrameLayout, Framebuffer, ScanlineError, ScanlinePacker, ScanlineRequest,
    ScanlineShape, ScanlineSource,
};

struct RasterSource {
    width: usize,
    pixels: Vec<u8>,
    requests: Vec<ScanlineRequest>,
}

impl RasterSource {
    fn new(width: usize, height: usize, scheme: ColorScheme) -> Self {
        let palette_size = match scheme {
            ColorScheme::Mono1Bpp => 2,
            ColorScheme::BwrDualPlane
            | ColorScheme::BwyDualPlane
            | ColorScheme::Bwry2Bpp
            | ColorScheme::Gray4Bpp2 => 4,
            ColorScheme::Spectra6Nibble => 6,
            ColorScheme::Gray16Bpp4 => 16,
            ColorScheme::SevenColor => 7,
        };
        let pixels = (0..width * height)
            .map(|i| ((i * 7 + i / width * 13) % palette_size) as u8)
            .collect();
        Self {
            width,
            pixels,
            requests: Vec::new(),
        }
    }
}

impl ScanlineSource for RasterSource {
    type Error = ();

    fn render_block(
        &mut self,
        plan: &od_imaging::ScanlinePlan,
        request: ScanlineRequest,
        pixels: &mut [u8],
    ) -> Result<(), Self::Error> {
        assert_eq!(pixels.len(), request.pixel_count());
        self.requests.push(request);
        for (offset, output) in pixels.iter_mut().enumerate() {
            *output = match request.source_pixel(plan, offset) {
                Some((x, y)) => self.pixels[y * self.width + x],
                None => 0,
            };
        }
        Ok(())
    }
}

fn framebuffer_bytes(
    width: usize,
    height: usize,
    scheme: ColorScheme,
    layout: FrameLayout,
    pixels: &[u8],
) -> Vec<u8> {
    let required = scheme.required_len(width as u16, height as u16).unwrap();
    let mut storage = vec![0; required];
    let mut framebuffer =
        Framebuffer::new(&mut storage, width as u16, height as u16, scheme).unwrap();
    for y in 0..height {
        for x in 0..width {
            framebuffer
                .set_pixel(x as u16, y as u16, pixels[y * width + x])
                .unwrap();
        }
    }
    let mut output = vec![0; required * 2];
    let written = framebuffer.pack_layout(layout, &mut output).unwrap();
    output.truncate(written);
    output
}

fn scanline_bytes(
    width: usize,
    height: usize,
    scheme: ColorScheme,
    layout: FrameLayout,
    shape: ScanlineShape,
    output_chunk_len: usize,
) -> (Vec<u8>, Vec<ScanlineRequest>) {
    let mut source = RasterSource::new(width, height, scheme);
    let pixels = source.pixels.clone();
    let expected = framebuffer_bytes(width, height, scheme, layout, &pixels);
    let mut packer = ScanlinePacker::new(width as u16, height as u16, scheme, layout).unwrap();
    let cells_per_byte = 8 / packer.plan().geometry().cell_bits;
    let mut scratch = vec![0; shape.byte_columns * shape.rows * cells_per_byte];
    let mut output_chunk = vec![0; output_chunk_len];
    let mut output = Vec::with_capacity(packer.total_bytes());
    while !packer.is_complete() {
        let written = packer
            .write_next(&mut source, shape, &mut scratch, &mut output_chunk)
            .unwrap();
        assert!(written > 0);
        output.extend_from_slice(&output_chunk[..written]);
    }
    assert_eq!(
        output, expected,
        "scheme={scheme:?} layout={layout:?} shape={shape:?}"
    );
    (output, source.requests)
}

#[test]
fn transformed_blocks_match_framebuffer_for_schemes_and_layouts() {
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
    for scheme in schemes {
        let mut layouts = vec![FrameLayout::default()];
        layouts.push(FrameLayout {
            frame_scan: 2 | 4 | 8,
            plane_invert: if matches!(
                scheme,
                ColorScheme::BwrDualPlane | ColorScheme::BwyDualPlane | ColorScheme::Gray4Bpp2
            ) {
                3
            } else {
                1
            },
            ..FrameLayout::default()
        });
        layouts.push(FrameLayout {
            row_order: 1,
            ..FrameLayout::default()
        });
        layouts.push(FrameLayout {
            frame_scan: 1,
            ..FrameLayout::default()
        });
        if !matches!(
            scheme,
            ColorScheme::BwrDualPlane | ColorScheme::BwyDualPlane | ColorScheme::Gray4Bpp2
        ) {
            layouts.push(FrameLayout {
                frame_split: 1,
                part_width: 8,
                part_stride: 8,
                ..FrameLayout::default()
            });
        }
        if scheme == ColorScheme::Bwry2Bpp {
            layouts.push(FrameLayout {
                pixel_pack: 1,
                ..FrameLayout::default()
            });
            layouts.push(FrameLayout {
                row_order: 2,
                ..FrameLayout::default()
            });
        }

        for layout in layouts {
            let height = if layout.row_order == 2 { 4 } else { 5 };
            let plan = ScanlinePacker::new(16, height, scheme, layout)
                .unwrap()
                .plan();
            let full_row = plan.geometry().row_bytes;
            let full_height = plan.geometry().stream_rows;
            let shapes = if layout.frame_scan & 1 != 0 {
                [
                    ScanlineShape {
                        byte_columns: 1,
                        rows: 1,
                    },
                    ScanlineShape {
                        byte_columns: 1,
                        rows: full_height,
                    },
                    ScanlineShape {
                        byte_columns: full_row,
                        rows: full_height,
                    },
                ]
            } else {
                [
                    ScanlineShape {
                        byte_columns: 1,
                        rows: 1,
                    },
                    ScanlineShape {
                        byte_columns: full_row,
                        rows: 1,
                    },
                    ScanlineShape {
                        byte_columns: full_row,
                        rows: full_height,
                    },
                ]
            };
            for shape in shapes {
                scanline_bytes(16, usize::from(height), scheme, layout, shape, 17);
            }
        }
    }
}

#[test]
fn odd_width_partial_cells_and_split_padding_match() {
    let layouts = [
        FrameLayout::default(),
        FrameLayout {
            frame_scan: 2 | 4 | 8,
            plane_invert: 1,
            ..FrameLayout::default()
        },
        FrameLayout {
            frame_split: 1,
            part_width: 16,
            part_stride: 8,
            ..FrameLayout::default()
        },
    ];
    for layout in layouts {
        for scheme in [
            ColorScheme::Mono1Bpp,
            ColorScheme::BwrDualPlane,
            ColorScheme::BwyDualPlane,
            ColorScheme::Bwry2Bpp,
            ColorScheme::Spectra6Nibble,
            ColorScheme::Gray4Bpp2,
            ColorScheme::Gray16Bpp4,
        ] {
            if layout.frame_split != 0
                && matches!(
                    scheme,
                    ColorScheme::BwrDualPlane | ColorScheme::BwyDualPlane | ColorScheme::Gray4Bpp2
                )
            {
                continue;
            }
            let plan = ScanlinePacker::new(17, 5, scheme, layout).unwrap().plan();
            let shape = if layout.frame_scan & 1 != 0 {
                ScanlineShape {
                    byte_columns: 1,
                    rows: plan.geometry().stream_rows,
                }
            } else {
                ScanlineShape {
                    byte_columns: plan.geometry().row_bytes,
                    rows: 1,
                }
            };
            scanline_bytes(17, 5, scheme, layout, shape, 5);
        }
    }
}

#[test]
fn dual_plane_blocks_finish_plane_zero_before_plane_one() {
    let layout = FrameLayout::default();
    let (_, requests) = scanline_bytes(
        8,
        3,
        ColorScheme::BwrDualPlane,
        layout,
        ScanlineShape {
            byte_columns: 1,
            rows: 3,
        },
        24,
    );
    assert_eq!(
        requests
            .iter()
            .map(|request| request.plane)
            .collect::<Vec<_>>(),
        [0, 1]
    );
}

#[test]
fn client_shape_controls_block_count_on_a_wide_row() {
    let layout = FrameLayout::default();
    let whole_row = scanline_bytes(
        800,
        1,
        ColorScheme::Mono1Bpp,
        layout,
        ScanlineShape {
            byte_columns: 100,
            rows: 1,
        },
        100,
    );
    assert_eq!(whole_row.1.len(), 1);

    let one_byte_stripes = scanline_bytes(
        800,
        1,
        ColorScheme::Mono1Bpp,
        layout,
        ScanlineShape {
            byte_columns: 1,
            rows: 1,
        },
        100,
    );
    assert_eq!(one_byte_stripes.1.len(), 100);
    assert_eq!(whole_row.0, one_byte_stripes.0);
}

#[test]
fn gray4_single_pixel_white_keeps_unused_slots_at_zero_code() {
    struct WhitePixel;
    impl ScanlineSource for WhitePixel {
        type Error = ();
        fn render_block(
            &mut self,
            plan: &od_imaging::ScanlinePlan,
            request: ScanlineRequest,
            pixels: &mut [u8],
        ) -> Result<(), Self::Error> {
            for (offset, pixel) in pixels.iter_mut().enumerate() {
                *pixel = if request.source_pixel(plan, offset).is_some() {
                    1
                } else {
                    0
                };
            }
            Ok(())
        }
    }

    let scheme = ColorScheme::Gray4Bpp2;
    let layout = FrameLayout::default();
    let mut storage = [0; 2];
    let mut framebuffer = Framebuffer::new(&mut storage, 1, 1, scheme).unwrap();
    framebuffer.set_pixel(0, 0, 1).unwrap();
    let mut expected = [0; 2];
    framebuffer.pack_layout(layout, &mut expected).unwrap();

    let mut packer = ScanlinePacker::new(1, 1, scheme, layout).unwrap();
    let mut output = [0; 2];
    assert_eq!(
        packer
            .write_next(
                &mut WhitePixel,
                ScanlineShape {
                    byte_columns: 1,
                    rows: 1,
                },
                &mut [0; 8],
                &mut output,
            )
            .unwrap(),
        2
    );
    assert_eq!(expected, [0x80, 0x00]);
    assert_eq!(output, expected);
}

#[test]
fn public_request_coordinate_mapping_handles_overflowing_fields() {
    let plan = ScanlinePacker::new(8, 1, ColorScheme::Mono1Bpp, FrameLayout::default())
        .unwrap()
        .plan();
    let request = ScanlineRequest {
        plane: 0,
        part: 0,
        first_stream_row: 0,
        first_packed_column: usize::MAX,
        rows: 1,
        byte_columns: 1,
        cells_per_byte: 8,
        column_major: false,
    };
    assert_eq!(request.source_cell(&plan, 0), None);
}

#[test]
fn empty_scratch_and_shape_are_rejected_but_eof_needs_neither() {
    let mut packer =
        ScanlinePacker::new(8, 1, ColorScheme::Mono1Bpp, FrameLayout::default()).unwrap();
    let mut source = RasterSource::new(8, 1, ColorScheme::Mono1Bpp);
    let mut output = [0; 1];
    let shape = ScanlineShape {
        byte_columns: 1,
        rows: 1,
    };
    assert_eq!(
        packer
            .write_next(&mut source, shape, &mut [], &mut output)
            .unwrap_err()
            .error,
        ScanlineError::EmptyPixelScratch
    );
    assert_eq!(
        packer
            .write_next(
                &mut source,
                ScanlineShape {
                    byte_columns: 0,
                    rows: 1
                },
                &mut [0; 8],
                &mut output
            )
            .unwrap_err()
            .error,
        ScanlineError::EmptyShape
    );
    packer
        .write_next(&mut source, shape, &mut [0; 8], &mut output)
        .unwrap();
    assert_eq!(
        packer.write_next(
            &mut source,
            ScanlineShape {
                byte_columns: 0,
                rows: 0
            },
            &mut [],
            &mut output
        ),
        Ok(0)
    );
}

#[test]
fn source_error_preserves_the_valid_output_prefix() {
    struct FailingSource {
        calls: usize,
    }
    impl ScanlineSource for FailingSource {
        type Error = ();
        fn render_block(
            &mut self,
            plan: &od_imaging::ScanlinePlan,
            request: ScanlineRequest,
            pixels: &mut [u8],
        ) -> Result<(), Self::Error> {
            self.calls += 1;
            if self.calls == 2 {
                return Err(());
            }
            pixels.fill(1);
            for (i, pixel) in pixels.iter_mut().enumerate() {
                if request.source_pixel(plan, i).is_none() {
                    *pixel = 1;
                }
            }
            Ok(())
        }
    }
    let mut packer =
        ScanlinePacker::new(16, 1, ColorScheme::Mono1Bpp, FrameLayout::default()).unwrap();
    let mut source = FailingSource { calls: 0 };
    let mut scratch = [0; 8];
    let mut output = [0xa5; 2];
    let error = packer
        .write_next(
            &mut source,
            ScanlineShape {
                byte_columns: 1,
                rows: 1,
            },
            &mut scratch,
            &mut output,
        )
        .unwrap_err();
    assert_eq!(error.written, 1);
    assert_eq!(error.error, ScanlineError::Source(()));
    assert_eq!(output, [0xff, 0xa5]);
    assert!(!packer.is_complete());

    assert_eq!(
        packer
            .write_next(
                &mut source,
                ScanlineShape {
                    byte_columns: 1,
                    rows: 1,
                },
                &mut scratch,
                &mut output[1..],
            )
            .unwrap(),
        1
    );
    assert_eq!(output, [0xff, 0xff]);
    assert!(packer.is_complete());
}

#[test]
fn invalid_palette_index_leaves_the_current_byte_pending() {
    struct InvalidSource;
    impl ScanlineSource for InvalidSource {
        type Error = ();
        fn render_block(
            &mut self,
            _plan: &od_imaging::ScanlinePlan,
            _request: ScanlineRequest,
            pixels: &mut [u8],
        ) -> Result<(), Self::Error> {
            pixels.fill(u8::MAX);
            Ok(())
        }
    }

    let mut packer =
        ScanlinePacker::new(8, 1, ColorScheme::Mono1Bpp, FrameLayout::default()).unwrap();
    let mut output = [0xa5];
    let error = packer
        .write_next(
            &mut InvalidSource,
            ScanlineShape {
                byte_columns: 1,
                rows: 1,
            },
            &mut [0; 8],
            &mut output,
        )
        .unwrap_err();
    assert_eq!(error.written, 0);
    assert_eq!(
        error.error,
        ScanlineError::InvalidPaletteIndex {
            index: u8::MAX,
            scheme: ColorScheme::Mono1Bpp,
        }
    );
    assert_eq!(output, [0xa5]);
    assert!(!packer.is_complete());
}
