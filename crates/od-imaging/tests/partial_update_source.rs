//! D1 source handoff tests for OD-117: bounded partial-update scopes,
//! patched scanline sources with numeric model revisions, stripe partition /
//! retry equivalence against a framebuffer oracle, missing-prior rejection,
//! and bounded canonical pixel diffs.

use od_imaging::{
    diff_scanline_sources, ColorScheme, DisplayRect, FrameLayout, Framebuffer,
    PatchedScanlineSource, RegionScope, ScanlinePacker, ScanlinePlan, ScanlineRequest,
    ScanlineShape, ScanlineSource, UpdatePlanError, UpdateSourceError,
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
