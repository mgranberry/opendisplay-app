//! D1 source handoff tests for OD-117: bounded partial-update scopes,
//! patched scanline sources with numeric model revisions, stripe partition /
//! retry equivalence against a framebuffer oracle, missing-prior rejection,
//! and bounded canonical pixel diffs.

use od_imaging::{
    diff_scanline_sources, ColorScheme, DisplayRect, FrameLayout, Framebuffer, PatchOriginSource,
    PatchedScanlineSource, RegionScope, ReplayDrawTargetSource, ScanlinePacker, ScanlinePlan,
    ScanlineRequest, ScanlineShape, ScanlineSource, SceneBaseline, UpdatePlanError,
    UpdateSourceError,
};

const W: u16 = 24;
const H: u16 = 6;

const LABEL_A_RECT: DisplayRect = DisplayRect {
    x: 0,
    y: 1,
    w: 8,
    h: 4,
};
const MIDDLE_VALUE_RECT: DisplayRect = DisplayRect {
    x: 8,
    y: 1,
    w: 8,
    h: 4,
};
const LABEL_B_RECT: DisplayRect = DisplayRect {
    x: 16,
    y: 1,
    w: 8,
    h: 4,
};

/// Minimal immutable numeric scene rendered directly on demand (no framebuffer).
#[derive(Clone, Copy)]
struct NumericModel {
    label_a: u8,
    middle_value: u8,
    label_b: u8,
    fail_once_at_call: Option<usize>,
    calls: usize,
}

impl NumericModel {
    fn new(label_a: u8, middle_value: u8, label_b: u8) -> Self {
        Self {
            label_a,
            middle_value,
            label_b,
            fail_once_at_call: None,
            calls: 0,
        }
    }

    fn pixel(&self, x: u16, y: u16) -> u8 {
        if LABEL_A_RECT.contains(x, y) {
            let bit = ((x - LABEL_A_RECT.x) + (y - LABEL_A_RECT.y) * 3) % 8;
            u8::from((self.label_a >> bit) & 1 != 0)
        } else if MIDDLE_VALUE_RECT.contains(x, y) {
            let bit = ((x - MIDDLE_VALUE_RECT.x) + (y - MIDDLE_VALUE_RECT.y) * 3) % 8;
            u8::from((self.middle_value >> bit) & 1 != 0)
        } else if LABEL_B_RECT.contains(x, y) {
            let bit = ((x - LABEL_B_RECT.x) + (y - LABEL_B_RECT.y) * 3) % 8;
            u8::from((self.label_b >> bit) & 1 != 0)
        } else {
            0
        }
    }
}

impl ScanlineSource for NumericModel {
    type Error = &'static str;

    fn render_block(
        &mut self,
        plan: &ScanlinePlan,
        request: ScanlineRequest,
        pixels: &mut [u8],
    ) -> Result<(), Self::Error> {
        self.calls += 1;
        if self.fail_once_at_call == Some(self.calls) {
            self.fail_once_at_call = None;
            return Err("transient render failure");
        }
        for (offset, dst) in pixels[..request.pixel_count()].iter_mut().enumerate() {
            if let Some((x, y)) = request.source_pixel(plan, offset) {
                *dst = self.pixel(x as u16, y as u16);
            }
        }
        Ok(())
    }
}

fn render_oracle(prior: &NumericModel, next: &NumericModel, scope: RegionScope<'_>) -> Vec<u8> {
    let mut bytes = vec![0u8; usize::from(W / 8) * usize::from(H)];
    let mut fb = Framebuffer::new(&mut bytes, W, H, ColorScheme::Mono1Bpp).unwrap();
    for y in 0..H {
        for x in 0..W {
            let v = if scope.contains(x, y) {
                next.pixel(x, y)
            } else {
                prior.pixel(x, y)
            };
            fb.set_pixel(x, y, v).unwrap();
        }
    }
    bytes
}

#[test]
fn separated_labels_preserve_untouched_middle_gap_across_stripe_shapes_and_retry() {
    let prior = NumericModel::new(0x12, 0x55, 0x34);
    let mut next = NumericModel::new(0xA7, 0xFF, 0xC9); // middle_value ALSO changed
    next.fail_once_at_call = Some(2);

    let mut scope_buf = [DisplayRect {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    }; 4];
    let scope =
        RegionScope::normalize(&[LABEL_A_RECT, LABEL_B_RECT], W, H, &mut scope_buf).unwrap();
    assert_eq!(scope.rects().len(), 2);
    assert_eq!(
        scope.bounds(),
        Some(DisplayRect {
            x: 0,
            y: 1,
            w: 24,
            h: 4
        })
    );

    let oracle = render_oracle(&prior, &next, scope);

    // Pull through multiple stripe shapes, including 1-byte pulls and a retry.
    for shape in [
        ScanlineShape {
            byte_columns: 1,
            rows: 1,
        },
        ScanlineShape {
            byte_columns: 2,
            rows: 1,
        },
        ScanlineShape {
            byte_columns: 3,
            rows: 2,
        },
        ScanlineShape {
            byte_columns: 3,
            rows: 6,
        },
    ] {
        let mut packer =
            ScanlinePacker::new(W, H, ColorScheme::Mono1Bpp, FrameLayout::default()).unwrap();
        let mut pixels = [0u8; 24 * 6];
        let mut patch_scratch = [0u8; 24 * 6];
        let mut source = PatchedScanlineSource::new(scope, next, Some(prior), &mut patch_scratch);
        let mut out = vec![0u8; oracle.len()];
        let mut cursor = 0usize;

        while cursor < out.len() {
            match packer.write_next(&mut source, shape, &mut pixels, &mut out[cursor..]) {
                Ok(n) => {
                    assert!(n > 0);
                    cursor += n;
                }
                Err(err) => {
                    assert!(matches!(
                        err.error,
                        od_imaging::ScanlineError::Source(UpdateSourceError::New(
                            "transient render failure"
                        ))
                    ));
                    cursor += err.written;
                    // Retry cleanly from the failed byte.
                }
            }
        }

        assert_eq!(out, oracle, "mismatch for stripe shape {shape:?}");
        // Only the first shape runs with fail_once_at_call set.
        next.fail_once_at_call = None;
    }
}

#[test]
fn missing_prior_pixels_fails_closed_never_painting_from_new() {
    let next = NumericModel::new(0xA7, 0xFF, 0xC9);
    let mut scope_buf = [DisplayRect {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    }; 2];
    let scope = RegionScope::normalize(&[LABEL_A_RECT], W, H, &mut scope_buf).unwrap();
    let mut packer =
        ScanlinePacker::new(W, H, ColorScheme::Mono1Bpp, FrameLayout::default()).unwrap();
    let mut pixels = [0u8; 64];
    let mut patch_scratch = [0u8; 64];
    let mut source =
        PatchedScanlineSource::<_, NumericModel>::new(scope, next, None, &mut patch_scratch);
    let mut out = [0u8; 18];

    let err = packer
        .write_next(
            &mut source,
            ScanlineShape {
                byte_columns: 1,
                rows: 1,
            },
            &mut pixels,
            &mut out,
        )
        .unwrap_err();
    assert_eq!(
        err.error,
        od_imaging::ScanlineError::Source(UpdateSourceError::MissingPriorPixels { x: 0, y: 0 })
    );
    assert_eq!(err.written, 0);
}

#[test]
fn region_scope_validation_overlap_merge_empty_and_scratch_full() {
    let mut buf = [DisplayRect {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    }; 2];

    // Empty input is valid and produces an empty scope.
    let empty = RegionScope::normalize(&[], W, H, &mut buf).unwrap();
    assert!(empty.is_empty());
    assert_eq!(empty.bounds(), None);

    // Out-of-bounds and zero-sized rectangles are rejected.
    assert_eq!(
        RegionScope::normalize(
            &[DisplayRect {
                x: 20,
                y: 0,
                w: 8,
                h: 2
            }],
            W,
            H,
            &mut buf
        ),
        Err(UpdatePlanError::OutOfBounds)
    );
    assert_eq!(
        RegionScope::normalize(
            &[DisplayRect {
                x: 0,
                y: 0,
                w: 0,
                h: 2
            }],
            W,
            H,
            &mut buf
        ),
        Err(UpdatePlanError::EmptyRect)
    );

    // Overlapping rectangles sharing row span merge into one exact span.
    let merged = RegionScope::normalize(
        &[
            DisplayRect {
                x: 0,
                y: 1,
                w: 6,
                h: 2,
            },
            DisplayRect {
                x: 4,
                y: 1,
                w: 6,
                h: 2,
            },
        ],
        W,
        H,
        &mut buf,
    )
    .unwrap();
    assert_eq!(
        merged.rects(),
        &[DisplayRect {
            x: 0,
            y: 1,
            w: 10,
            h: 2
        }]
    );

    // Disjoint third rectangle does not silently widen into a bounding box.
    assert_eq!(
        RegionScope::normalize(
            &[
                DisplayRect {
                    x: 0,
                    y: 0,
                    w: 2,
                    h: 1
                },
                DisplayRect {
                    x: 8,
                    y: 0,
                    w: 2,
                    h: 1
                },
                DisplayRect {
                    x: 16,
                    y: 0,
                    w: 2,
                    h: 1
                },
            ],
            W,
            H,
            &mut buf
        ),
        Err(UpdatePlanError::ScratchFull)
    );
}

#[test]
fn diff_detects_unchanged_opposite_edges_and_preserves_bounds_on_hint_overflow() {
    let packer = ScanlinePacker::new(W, H, ColorScheme::Mono1Bpp, FrameLayout::default()).unwrap();
    let plan = packer.plan();
    let shape = ScanlineShape {
        byte_columns: 1,
        rows: 1,
    };
    let mut bp = [0u8; 16];
    let mut ap = [0u8; 16];
    let mut hints = [DisplayRect {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    }; 1];

    // Identical scenes report unchanged.
    let mut a = NumericModel::new(0x12, 0x34, 0x56);
    let mut b = NumericModel::new(0x12, 0x34, 0x56);
    let same =
        diff_scanline_sources(&plan, shape, &mut a, &mut b, &mut bp, &mut ap, &mut hints).unwrap();
    assert!(same.is_unchanged());
    assert_eq!(same.detail_len, 0);
    assert!(!same.overflowed);

    // Changes at opposite labels with only 1 hint slot preserve exact bounds.
    let mut before = NumericModel::new(0x00, 0x55, 0x00);
    let mut after = NumericModel::new(0x01, 0x55, 0x80);
    let diff = diff_scanline_sources(
        &plan,
        shape,
        &mut before,
        &mut after,
        &mut bp,
        &mut ap,
        &mut hints,
    )
    .unwrap();
    assert!(!diff.is_unchanged());
    assert!(diff.overflowed);
    let bounds = diff.bounds.unwrap();
    assert!(bounds.x == 0);
    assert!(bounds.x_end() > 16);
}

#[test]
fn replay_draw_target_matches_framebuffer_oracle_on_odd_width_and_rotated_layout() {
    use embedded_graphics_core::{
        geometry::{Point, Size},
        pixelcolor::BinaryColor,
        prelude::DrawTarget,
        primitives::Rectangle,
        Pixel,
    };

    const ODD_W: u16 = 13;
    const ODD_H: u16 = 5;
    let layout = FrameLayout {
        frame_scan: 0b0110, // mirror X + mirror Y
        ..FrameLayout::default()
    };
    let map_color = |c: BinaryColor| -> Result<u8, ()> {
        Ok(match c {
            BinaryColor::Off => 0,
            BinaryColor::On => 1,
        })
    };

    // Deterministic draw sequence exercising clear, out-of-bounds clipping,
    // fill_contiguous across stripe boundaries, and draw order overwrite.
    fn draw_scene<T: DrawTarget<Color = BinaryColor, Error = ()>>(
        target: &mut T,
    ) -> Result<(), ()> {
        target.clear(BinaryColor::Off)?;
        let area = Rectangle::new(Point::new(2, 1), Size::new(9, 3));
        let pattern = (0..27u32).map(|i| {
            if i % 2 == 0 {
                BinaryColor::On
            } else {
                BinaryColor::Off
            }
        });
        target.fill_contiguous(&area, pattern)?;
        // Out-of-bounds pixel must clip cleanly without error.
        target.draw_iter([
            Pixel(Point::new(-1, 2), BinaryColor::On),
            Pixel(Point::new(ODD_W as i32, 0), BinaryColor::On),
            // Overwrite one pixel drawn by fill_contiguous (draw order check).
            Pixel(Point::new(2, 1), BinaryColor::Off),
        ])?;
        Ok(())
    }

    // Framebuffer oracle packed with the same layout.
    let fb_row_bytes = usize::from(ODD_W).div_ceil(8);
    let mut fb_bytes = vec![0u8; fb_row_bytes * usize::from(ODD_H)];
    let mut oracle = vec![0u8; fb_bytes.len()];
    {
        let mut fb = Framebuffer::new(&mut fb_bytes, ODD_W, ODD_H, ColorScheme::Mono1Bpp).unwrap();
        let mut target = fb.draw_target_with(|c: BinaryColor| match c {
            BinaryColor::Off => 0,
            BinaryColor::On => 1,
        });
        let mut adapter = ErrorMapTarget(&mut target);
        draw_scene(&mut adapter).unwrap();
        let written = fb.pack_layout(layout, &mut oracle).unwrap();
        assert_eq!(written, oracle.len());
    }

    struct ErrorMapTarget<'a, T>(&'a mut T);
    impl<
            T: DrawTarget<Color = BinaryColor> + embedded_graphics_core::geometry::OriginDimensions,
        > embedded_graphics_core::geometry::OriginDimensions for ErrorMapTarget<'_, T>
    {
        fn size(&self) -> Size {
            self.0.size()
        }
    }
    impl<
            T: DrawTarget<Color = BinaryColor> + embedded_graphics_core::geometry::OriginDimensions,
        > DrawTarget for ErrorMapTarget<'_, T>
    {
        type Color = BinaryColor;
        type Error = ();
        fn draw_iter<I>(&mut self, pixels: I) -> Result<(), ()>
        where
            I: IntoIterator<Item = Pixel<BinaryColor>>,
        {
            self.0.draw_iter(pixels).map_err(|_| ())
        }
    }

    for shape in [
        ScanlineShape {
            byte_columns: 1,
            rows: 1,
        },
        ScanlineShape {
            byte_columns: 2,
            rows: 1,
        },
        ScanlineShape {
            byte_columns: 2,
            rows: 5,
        },
    ] {
        let mut packer = ScanlinePacker::new(ODD_W, ODD_H, ColorScheme::Mono1Bpp, layout).unwrap();
        let mut source = ReplayDrawTargetSource::new(0, map_color, |target| draw_scene(target));
        let mut pixels = [0u8; 16 * 5];
        let mut out = vec![0u8; oracle.len()];
        let mut cursor = 0usize;
        while cursor < out.len() {
            let n = packer
                .write_next(&mut source, shape, &mut pixels, &mut out[cursor..])
                .unwrap();
            assert!(n > 0);
            cursor += n;
        }
        assert_eq!(out, oracle, "replay mismatch for shape {shape:?}");
        assert!(source.replay_count() > 0);
    }
}

#[test]
fn diff_on_odd_width_rotated_layout_excludes_padding() {
    const ODD_W: u16 = 13;
    const ODD_H: u16 = 5;
    let layout = FrameLayout {
        frame_scan: 0b0110, // mirror X + mirror Y
        ..FrameLayout::default()
    };
    let packer = ScanlinePacker::new(ODD_W, ODD_H, ColorScheme::Mono1Bpp, layout).unwrap();
    let plan = packer.plan();

    struct SingleDot {
        dot: Option<(u16, u16)>,
    }
    impl ScanlineSource for SingleDot {
        type Error = ();
        fn render_block(
            &mut self,
            plan: &ScanlinePlan,
            request: ScanlineRequest,
            pixels: &mut [u8],
        ) -> Result<(), ()> {
            for (offset, dst) in pixels[..request.pixel_count()].iter_mut().enumerate() {
                if let Some((x, y)) = request.source_pixel(plan, offset) {
                    *dst = u8::from(self.dot == Some((x as u16, y as u16)));
                } else {
                    // Deliberately poison padding slots differently across sources.
                    *dst = if self.dot.is_some() { 1 } else { 0 };
                }
            }
            Ok(())
        }
    }

    let mut before = SingleDot { dot: None };
    let mut after = SingleDot { dot: None };
    let mut bp = [0u8; 16];
    let mut ap = [0u8; 16];
    let mut hints = [DisplayRect {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    }; 4];
    let shape = ScanlineShape {
        byte_columns: 1,
        rows: 1,
    };

    // Padding poison alone must report Unchanged.
    let same = diff_scanline_sources(
        &plan,
        shape,
        &mut before,
        &mut after,
        &mut bp,
        &mut ap,
        &mut hints,
    )
    .unwrap();
    assert!(same.is_unchanged());

    // Single changed pixel at (12, 4) reports exact 1x1 bounds.
    after.dot = Some((12, 4));
    let diff = diff_scanline_sources(
        &plan,
        shape,
        &mut before,
        &mut after,
        &mut bp,
        &mut ap,
        &mut hints,
    )
    .unwrap();
    assert_eq!(
        diff.bounds,
        Some(DisplayRect {
            x: 12,
            y: 4,
            w: 1,
            h: 1
        })
    );
    assert_eq!(diff.detail_len, 1);
    assert!(!diff.overflowed);
}

#[test]
fn patch_origin_source_and_align_horizontal_preserve_edge_pixels() {
    // Unaligned inner edit (x=3..6) expands to aligned x=0..8; pixels 0..3 and 6..8
    // must come from prior while patch-local sampling is restricted to 0..3 x 0..2.
    let edit = DisplayRect {
        x: 3,
        y: 1,
        w: 3,
        h: 2,
    };
    let aligned = edit.align_horizontal(8, W).unwrap();
    assert_eq!(
        aligned,
        DisplayRect {
            x: 0,
            y: 1,
            w: 8,
            h: 2
        }
    );

    let prior = NumericModel::new(0x55, 0x33, 0x0F);
    let patch_pixels: [[u8; 3]; 2] = [[1, 0, 1], [0, 1, 0]];
    let mut patch_source = PatchOriginSource::new(edit, |lx, ly| -> Result<u8, ()> {
        Ok(patch_pixels[usize::from(ly)][usize::from(lx)])
    });

    // Direct out-of-patch read fails closed with OutOfPatch.
    let packer = ScanlinePacker::new(W, H, ColorScheme::Mono1Bpp, FrameLayout::default()).unwrap();
    let plan = packer.plan();
    let mut scratch = [0u8; 8];
    let err = patch_source
        .render_block(
            &plan,
            ScanlineRequest {
                plane: 0,
                part: 0,
                first_stream_row: 0,
                first_packed_column: 0,
                rows: 1,
                byte_columns: 1,
                cells_per_byte: 8,
                column_major: false,
            },
            &mut scratch,
        )
        .unwrap_err();
    assert_eq!(err, UpdateSourceError::OutOfPatch { x: 0, y: 0 });

    // Composed with `with_prior`, unaligned edges come strictly from prior and
    // `sample_local` is never called outside `edit`.
    let mut patched = patch_source.with_prior(Some(prior));
    let mut out = [0u8; 18];
    let mut p = ScanlinePacker::new(W, H, ColorScheme::Mono1Bpp, FrameLayout::default()).unwrap();
    let mut pixels = [0u8; 24];
    let mut cursor = 0usize;
    while cursor < out.len() {
        cursor += p
            .write_next(
                &mut patched,
                ScanlineShape {
                    byte_columns: 1,
                    rows: 1,
                },
                &mut pixels,
                &mut out[cursor..],
            )
            .unwrap();
    }

    // Verify against independent framebuffer oracle.
    let mut oracle_bytes = [0u8; 18];
    let mut fb = Framebuffer::new(&mut oracle_bytes, W, H, ColorScheme::Mono1Bpp).unwrap();
    for y in 0..H {
        for x in 0..W {
            let v = if edit.contains(x, y) {
                patch_pixels[usize::from(y - edit.y)][usize::from(x - edit.x)]
            } else {
                prior.pixel(x, y)
            };
            fb.set_pixel(x, y, v).unwrap();
        }
    }
    assert_eq!(out, oracle_bytes);
}

#[test]
fn dual_plane_bwr_diff_and_packer_preserve_plane_order() {
    const DW: u16 = 8;
    const DH: u16 = 2;

    struct DualScene {
        red_at: Option<(u16, u16)>,
    }
    impl ScanlineSource for DualScene {
        type Error = ();
        fn render_block(
            &mut self,
            plan: &ScanlinePlan,
            request: ScanlineRequest,
            pixels: &mut [u8],
        ) -> Result<(), ()> {
            for (offset, dst) in pixels[..request.pixel_count()].iter_mut().enumerate() {
                if let Some((x, y)) = request.source_pixel(plan, offset) {
                    *dst = if self.red_at == Some((x as u16, y as u16)) {
                        2 // red in BwrDualPlane (plane 0 = 1, plane 1 = 1)
                    } else {
                        0
                    };
                }
            }
            Ok(())
        }
    }

    let mut packer =
        ScanlinePacker::new(DW, DH, ColorScheme::BwrDualPlane, FrameLayout::default()).unwrap();
    let plan = packer.plan();
    let mut before = DualScene { red_at: None };
    let mut after = DualScene {
        red_at: Some((5, 1)),
    };
    let mut bp = [0u8; 8];
    let mut ap = [0u8; 8];
    let mut hints = [DisplayRect {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    }; 2];

    let diff = diff_scanline_sources(
        &plan,
        ScanlineShape {
            byte_columns: 1,
            rows: 1,
        },
        &mut before,
        &mut after,
        &mut bp,
        &mut ap,
        &mut hints,
    )
    .unwrap();
    assert_eq!(
        diff.bounds,
        Some(DisplayRect {
            x: 5,
            y: 1,
            w: 1,
            h: 1
        })
    );

    let mut out = [0u8; 4]; // 2 bytes plane 0 + 2 bytes plane 1
    let mut pixels = [0u8; 8];
    let mut cursor = 0usize;
    while cursor < out.len() {
        cursor += packer
            .write_next(
                &mut after,
                ScanlineShape {
                    byte_columns: 1,
                    rows: 1,
                },
                &mut pixels,
                &mut out[cursor..],
            )
            .unwrap();
    }
    let mut oracle = [0u8; 4];
    let mut fb = Framebuffer::new(&mut oracle, DW, DH, ColorScheme::BwrDualPlane).unwrap();
    fb.set_pixel(5, 1, 2).unwrap();
    assert_eq!(out, oracle);
}

#[test]
fn scene_baseline_lifecycle_guards_abort_disjoint_and_external_change() {
    let mut base = SceneBaseline::confirmed(0x1111, 1, true);
    assert_eq!(base.etag(), Some(0x1111));
    assert_eq!(base.revision(), Some(1));
    assert!(base.has_prior_pixels());

    // Timeout/abort keeps the confirmed revision and ETag stable.
    let attempt_a = base.begin_update();
    assert!(base.is_in_flight());
    assert!(base.abort_refresh(attempt_a));
    assert!(!base.is_in_flight());
    assert_eq!(base.etag(), Some(0x1111));
    assert_eq!(base.revision(), Some(1));
    assert!(base.has_prior_pixels());

    // Stale completion from aborted attempt A cannot consume newer attempt B.
    let attempt_b = base.begin_update();
    assert!(!base.commit_refresh(attempt_a, Some(0x9999), 99, true, true));
    assert!(base.is_in_flight());
    assert_eq!(base.etag(), Some(0x1111));
    assert_eq!(base.revision(), Some(1));

    // Refresh where outside pixels match AND prior pixels are available advances both.
    assert!(base.commit_refresh(attempt_b, Some(0x2222), 2, true, true));
    assert_eq!(base.etag(), Some(0x2222));
    assert_eq!(base.revision(), Some(2));
    assert!(base.has_prior_pixels());

    // Refresh where outside matches but prior pixels are NOT retained advances revision only.
    let attempt_c = base.begin_update();
    assert!(base.commit_refresh(attempt_c, Some(0x2223), 3, true, false));
    assert_eq!(base.etag(), Some(0x2223));
    assert_eq!(base.revision(), Some(3));
    assert!(!base.has_prior_pixels());

    // Stale completion when idle is ignored.
    assert!(!base.commit_refresh(attempt_c, Some(0x9999), 99, true, true));
    assert_eq!(base.etag(), Some(0x2223));
    assert_eq!(base.revision(), Some(3));

    // Partial refresh where outside pixels may differ keeps new ETag only and
    // clears stale whole-scene pixel knowledge.
    let attempt_d = base.begin_update();
    assert!(base.commit_refresh(attempt_d, Some(0x3333), 4, false, true));
    assert_eq!(base.etag(), Some(0x3333));
    assert_eq!(base.revision(), None);
    assert!(!base.has_prior_pixels());

    // External modification/reconnect clears everything while preserving monotonic attempt IDs.
    let attempt_e = base.begin_update();
    base.invalidate();
    assert_eq!(base.etag(), None);
    assert_eq!(base.revision(), None);
    assert!(!base.has_prior_pixels());
    assert!(!base.is_in_flight());
    assert!(!base.commit_refresh(attempt_e, Some(0x4444), 5, true, true));
}

#[test]
fn diff_rejects_invalid_shape_sub_byte_scratch_and_fits_rows_without_skipping() {
    let packer = ScanlinePacker::new(8, 3, ColorScheme::Mono1Bpp, FrameLayout::default()).unwrap();
    let plan = packer.plan();
    let mut hints = [DisplayRect {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    }; 2];

    let full_origin = DisplayRect {
        x: 0,
        y: 0,
        w: 8,
        h: 3,
    };
    let mut before = PatchOriginSource::new(full_origin, |_, _| Ok::<u8, ()>(0));
    let mut after = PatchOriginSource::new(full_origin, |x, y| {
        Ok::<u8, ()>(u8::from(x == 0 && (y == 0 || y == 2)))
    });

    // Zero shape dimension is rejected instead of returning Unchanged.
    let mut bp = [0u8; 16];
    let mut ap = [0u8; 16];
    assert_eq!(
        diff_scanline_sources(
            &plan,
            ScanlineShape {
                byte_columns: 1,
                rows: 0
            },
            &mut before,
            &mut after,
            &mut bp,
            &mut ap,
            &mut hints
        ),
        Err(UpdateSourceError::InvalidShape)
    );

    // Sub-byte scratch (< 8 slots for Mono1Bpp) is rejected.
    assert_eq!(
        diff_scanline_sources(
            &plan,
            ScanlineShape {
                byte_columns: 1,
                rows: 1
            },
            &mut before,
            &mut after,
            &mut bp[..7],
            &mut ap,
            &mut hints
        ),
        Err(UpdateSourceError::ScratchTooSmall {
            required: 8,
            available: 7
        })
    );

    // Requested rows=2 with only 8 slots fits rows_this=1 cleanly and visits
    // BOTH row 0 and row 2 (zero hints still preserves exact bounds!).
    let res = diff_scanline_sources(
        &plan,
        ScanlineShape {
            byte_columns: 1,
            rows: 2,
        },
        &mut before,
        &mut after,
        &mut bp[..8],
        &mut ap[..16],
        &mut [],
    )
    .unwrap();
    assert_eq!(
        res.bounds,
        Some(DisplayRect {
            x: 0,
            y: 0,
            w: 1,
            h: 3
        })
    );
    assert!(res.overflowed);
    assert_eq!(res.detail_len, 0);

    // Same when `after` is the smaller buffer.
    let res_after_small = diff_scanline_sources(
        &plan,
        ScanlineShape {
            byte_columns: 1,
            rows: 2,
        },
        &mut before,
        &mut after,
        &mut bp[..16],
        &mut ap[..8],
        &mut hints,
    )
    .unwrap();
    assert_eq!(res_after_small.bounds, res.bounds);
    assert!(!res_after_small.overflowed);
}

#[test]
fn short_destination_buffers_are_rejected_across_patch_adapters() {
    let packer = ScanlinePacker::new(8, 3, ColorScheme::Mono1Bpp, FrameLayout::default()).unwrap();
    let plan = packer.plan();
    let req = ScanlineRequest {
        plane: 0,
        part: 0,
        first_stream_row: 0,
        first_packed_column: 0,
        rows: 1,
        byte_columns: 1,
        cells_per_byte: 8,
        column_major: false,
    };
    let origin = DisplayRect {
        x: 0,
        y: 0,
        w: 1,
        h: 1,
    };
    let mut one_slot = [9u8; 1];
    let mut seven_slots = [9u8; 7];

    // PatchOriginSource rejects empty and short buffers before sampling.
    let mut called = false;
    let mut src = PatchOriginSource::new(origin, |_, _| -> Result<u8, ()> {
        called = true;
        Ok(1)
    });
    assert_eq!(
        src.render_block(&plan, req, &mut []),
        Err(UpdateSourceError::ScratchTooSmall {
            required: 8,
            available: 0
        })
    );
    assert_eq!(
        src.render_block(&plan, req, &mut one_slot),
        Err(UpdateSourceError::ScratchTooSmall {
            required: 8,
            available: 1
        })
    );
    assert_eq!(
        src.render_block(&plan, req, &mut seven_slots),
        Err(UpdateSourceError::ScratchTooSmall {
            required: 8,
            available: 7
        })
    );

    // ComposedPatchSource rejects short buffers before touching prior or local.
    let mut composed = src.with_prior(Some(NumericModel::new(0, 0, 0)));
    assert_eq!(
        composed.render_block(&plan, req, &mut one_slot),
        Err(UpdateSourceError::ScratchTooSmall {
            required: 8,
            available: 1
        })
    );
    let _ = composed;
    assert!(!called);

    // PatchedScanlineSource rejects short buffers too.
    let mut scope_buf = [DisplayRect {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    }; 1];
    let scope = RegionScope::normalize(&[origin], 8, 3, &mut scope_buf).unwrap();
    let mut scratch = [0u8; 8];
    let mut patched = PatchedScanlineSource::new(
        scope,
        NumericModel::new(1, 0, 0),
        Some(NumericModel::new(0, 0, 0)),
        &mut scratch,
    );
    assert_eq!(
        patched.render_block(&plan, req, &mut seven_slots),
        Err(UpdateSourceError::ScratchTooSmall {
            required: 8,
            available: 7
        })
    );

    // ReplayDrawTargetSource also rejects short buffers in both debug and release
    // before invoking the draw closure or mutating destination bytes.
    use embedded_graphics_core::{pixelcolor::BinaryColor, prelude::DrawTarget};
    let mut replay_called = false;
    let map_color = |c: BinaryColor| -> Result<u8, ()> { Ok(u8::from(c == BinaryColor::On)) };
    let mut replay = ReplayDrawTargetSource::new(0, map_color, |target| {
        replay_called = true;
        target.clear(BinaryColor::On)
    });
    let mut short_replay = [9u8; 7];
    assert_eq!(
        replay.render_block(&plan, req, &mut short_replay),
        Err(UpdateSourceError::ScratchTooSmall {
            required: 8,
            available: 7
        })
    );
    assert_eq!(short_replay, [9u8; 7]);
    let _ = replay;
    assert!(!replay_called);
}

#[test]
fn region_scope_normalize_collapses_bridge_merge_chains() {
    let mut buf = [DisplayRect {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    }; 2];

    // Horizontal bridge order [0, 2, 1, 4] collapses into [0,3) and [4,5).
    let horiz = RegionScope::normalize(
        &[
            DisplayRect {
                x: 0,
                y: 0,
                w: 1,
                h: 1,
            },
            DisplayRect {
                x: 2,
                y: 0,
                w: 1,
                h: 1,
            },
            DisplayRect {
                x: 1,
                y: 0,
                w: 1,
                h: 1,
            },
            DisplayRect {
                x: 4,
                y: 0,
                w: 1,
                h: 1,
            },
        ],
        8,
        1,
        &mut buf,
    )
    .unwrap();
    assert_eq!(horiz.rects().len(), 2);
    assert!(horiz.contains(0, 0) && horiz.contains(1, 0) && horiz.contains(2, 0));
    assert!(!horiz.contains(3, 0) && horiz.contains(4, 0));

    // Vertical bridge order [0, 2, 1, 4] collapses into y=[0,3) and y=[4,5).
    let vert = RegionScope::normalize(
        &[
            DisplayRect {
                x: 0,
                y: 0,
                w: 1,
                h: 1,
            },
            DisplayRect {
                x: 0,
                y: 2,
                w: 1,
                h: 1,
            },
            DisplayRect {
                x: 0,
                y: 1,
                w: 1,
                h: 1,
            },
            DisplayRect {
                x: 0,
                y: 4,
                w: 1,
                h: 1,
            },
        ],
        1,
        8,
        &mut buf,
    )
    .unwrap();
    assert_eq!(vert.rects().len(), 2);
    assert!(vert.contains(0, 0) && vert.contains(0, 1) && vert.contains(0, 2));
    assert!(!vert.contains(0, 3) && vert.contains(0, 4));
}

#[test]
fn replay_column_major_mirror_xy_matches_oracle() {
    use embedded_graphics_core::{
        geometry::{Point, Size},
        pixelcolor::BinaryColor,
        prelude::DrawTarget,
        primitives::Rectangle,
    };

    let layout = FrameLayout {
        frame_scan: 0b0111, // column-major + mirror X + mirror Y
        ..FrameLayout::default()
    };
    let map_color = |c: BinaryColor| -> Result<u8, ()> { Ok(u8::from(c == BinaryColor::On)) };
    let area = Rectangle::new(Point::new(-2, -1), Size::new(19, 8));
    let mut packer = ScanlinePacker::new(16, 6, ColorScheme::Mono1Bpp, layout).unwrap();
    let mut replay = ReplayDrawTargetSource::new(0, map_color, |target| {
        let colors = (0..(19 * 8)).map(|i| {
            if i % 7 < 3 {
                BinaryColor::On
            } else {
                BinaryColor::Off
            }
        });
        target.fill_contiguous(&area, colors)
    });

    struct DirectCoord;
    impl ScanlineSource for DirectCoord {
        type Error = ();
        fn render_block(
            &mut self,
            plan: &ScanlinePlan,
            request: ScanlineRequest,
            pixels: &mut [u8],
        ) -> Result<(), ()> {
            for (offset, dst) in pixels[..request.pixel_count()].iter_mut().enumerate() {
                if let Some((x, y)) = request.source_pixel(plan, offset) {
                    let idx = (y + 1) * 19 + x + 2;
                    *dst = u8::from(idx % 7 < 3);
                }
            }
            Ok(())
        }
    }

    let mut out_replay = [0u8; 12];
    let mut out_direct = [0u8; 12];
    let mut pixels = [0u8; 64];
    let shape = ScanlineShape {
        byte_columns: 2,
        rows: 3,
    };
    let mut c = 0usize;
    while c < 12 {
        c += packer
            .write_next(&mut replay, shape, &mut pixels, &mut out_replay[c..])
            .unwrap();
    }
    let mut p2 = ScanlinePacker::new(16, 6, ColorScheme::Mono1Bpp, layout).unwrap();
    let mut c2 = 0usize;
    while c2 < 12 {
        c2 += p2
            .write_next(&mut DirectCoord, shape, &mut pixels, &mut out_direct[c2..])
            .unwrap();
    }
    assert_eq!(out_replay, out_direct);
}

#[test]
fn od117_type_sizes_stay_compact_and_allocation_free() {
    assert!(core::mem::size_of::<DisplayRect>() == 8);
    assert!(core::mem::size_of::<SceneBaseline>() <= 20);
}
