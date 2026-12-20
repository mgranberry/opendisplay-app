//! OD-117 photo error-diffusion seam, diff-spill, and stripe-pull equivalence tests.
//!
//! Confirms why automatic partial diffs over error-diffused photos must run
//! dithering across the full scene rather than restarting diffusion at stripe
//! boundaries, and verifies `od-imaging`'s `diff_scanline_sources` and
//! `ScanlinePacker` match `RenderResult::pack_with_layout` byte-for-byte.

use od_imaging::{
    diff_scanline_sources, ColorScheme, DisplayRect, FrameLayout, ScanlinePacker, ScanlinePlan,
    ScanlineRequest, ScanlineShape, ScanlineSource,
};
use od_photo::{dither_rgb, DisplayPalette, DitherAlgorithm, RenderResult, RenderSettings};

struct RenderResultSource<'a>(&'a RenderResult);

impl ScanlineSource for RenderResultSource<'_> {
    type Error = ();

    fn render_block(
        &mut self,
        plan: &ScanlinePlan,
        request: ScanlineRequest,
        pixels: &mut [u8],
    ) -> Result<(), Self::Error> {
        let w = usize::from(self.0.width);
        for (offset, dst) in pixels[..request.pixel_count()].iter_mut().enumerate() {
            if let Some((x, y)) = request.source_pixel(plan, offset) {
                *dst = self.0.canonical_pixels[y * w + x];
            }
        }
        Ok(())
    }
}

fn gradient_rgb(w: u16, h: u16) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(usize::from(w) * usize::from(h) * 3);
    for y in 0..usize::from(h) {
        for x in 0..usize::from(w) {
            let v = ((x * 211 + y * 53) % 256) as u8;
            let r = v;
            let g = ((x * 13 + y * 97) % 256) as u8;
            let b = 255u8.saturating_sub(v / 2);
            rgb.extend_from_slice(&[r, g, b]);
        }
    }
    rgb
}

#[test]
fn floyd_steinberg_diff_detects_spill_outside_edit_rect_and_matches_oracle_across_stripes() {
    const W: u16 = 16;
    const H: u16 = 12;

    let palette = DisplayPalette::builtin(ColorScheme::Mono1Bpp).unwrap();
    let settings = RenderSettings {
        algorithm: DitherAlgorithm::FloydSteinberg,
        ..Default::default()
    };

    let before_rgb = gradient_rgb(W, H);
    let mut after_rgb = before_rgb.clone();

    // Edit a small inner rectangle.
    let edit = DisplayRect {
        x: 4,
        y: 3,
        w: 4,
        h: 3,
    };
    for y in edit.y..(edit.y + edit.h) {
        for x in edit.x..(edit.x + edit.w) {
            let i = (usize::from(y) * usize::from(W) + usize::from(x)) * 3;
            after_rgb[i] = 255 - after_rgb[i];
            after_rgb[i + 1] = 255 - after_rgb[i + 1];
            after_rgb[i + 2] = 255 - after_rgb[i + 2];
        }
    }

    let before = dither_rgb(W, H, &before_rgb, &palette, &settings).unwrap();
    let after = dither_rgb(W, H, &after_rgb, &palette, &settings).unwrap();

    // Full-frame error diffusion spreads changes beyond `edit`.
    let packer = ScanlinePacker::new(W, H, ColorScheme::Mono1Bpp, FrameLayout::default()).unwrap();
    let plan = packer.plan();
    let mut bp = [0u8; 32];
    let mut ap = [0u8; 32];
    let mut hints = [DisplayRect {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    }; 32];
    let diff = diff_scanline_sources(
        &plan,
        ScanlineShape {
            byte_columns: 1,
            rows: 1,
        },
        &mut RenderResultSource(&before),
        &mut RenderResultSource(&after),
        &mut bp,
        &mut ap,
        &mut hints,
    )
    .unwrap();
    assert!(!diff.is_unchanged());
    let bounds = diff.bounds.unwrap();
    assert!(
        bounds.x_end() > edit.x_end() || bounds.y_end() > edit.y_end() || bounds.x < edit.x,
        "expected Floyd-Steinberg error diffusion to spill beyond {edit:?}, got {bounds:?}"
    );

    // Restarting diffusion independently on the top and bottom halves differs
    // from full-frame diffusion across the seam.
    let split_row = 6u16;
    let mid_idx = usize::from(split_row) * usize::from(W) * 3;
    let top_only = dither_rgb(W, split_row, &after_rgb[..mid_idx], &palette, &settings).unwrap();
    let bot_only =
        dither_rgb(W, H - split_row, &after_rgb[mid_idx..], &palette, &settings).unwrap();
    let mut stitched = top_only.canonical_pixels;
    stitched.extend_from_slice(&bot_only.canonical_pixels);
    assert_ne!(
        stitched, after.canonical_pixels,
        "restarting Floyd-Steinberg at a stripe boundary must not be assumed seam-identical"
    );

    // Pulling the full-frame canonical result through ScanlinePacker matches
    // pack_with_layout byte-for-byte for every stripe shape.
    let oracle = after.pack_with_layout(FrameLayout::default()).unwrap();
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
            rows: 3,
        },
        ScanlineShape {
            byte_columns: 2,
            rows: 12,
        },
    ] {
        let mut p =
            ScanlinePacker::new(W, H, ColorScheme::Mono1Bpp, FrameLayout::default()).unwrap();
        let mut pixels = [0u8; 16 * 12];
        let mut out = vec![0u8; oracle.len()];
        let mut cursor = 0usize;
        while cursor < out.len() {
            cursor += p
                .write_next(
                    &mut RenderResultSource(&after),
                    shape,
                    &mut pixels,
                    &mut out[cursor..],
                )
                .unwrap();
        }
        assert_eq!(out, oracle, "stripe shape mismatch: {shape:?}");
    }
}
