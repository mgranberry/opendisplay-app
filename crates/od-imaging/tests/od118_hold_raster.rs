//! OD-118 tests: sparse hold-code raster encoding for disjoint widgets and sparse diagonals.

use od_imaging::{
    pack_hold_code_rect, ColorScheme, DisplayRect, HoldCodeError, ScanlinePlan, ScanlineRequest,
    ScanlineSource,
};
use od_proto::drive_modes::{HoldCodeSpec, PanelCode};

struct SliceSource<'a> {
    full_width: usize,
    x0: usize,
    y0: usize,
    pixels: &'a [u8],
}

impl ScanlineSource for SliceSource<'_> {
    type Error = ();

    fn render_block(
        &mut self,
        plan: &ScanlinePlan,
        request: ScanlineRequest,
        pixels: &mut [u8],
    ) -> Result<(), Self::Error> {
        for (i, slot) in pixels.iter_mut().enumerate() {
            if let Some((x, y)) = request.source_pixel(plan, i) {
                *slot = self.pixels[(self.y0 + y) * self.full_width + (self.x0 + x)];
            }
        }
        Ok(())
    }
}

fn decode_2bpp_msb(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() * 4);
    for &b in bytes {
        out.push((b >> 6) & 0x03);
        out.push((b >> 4) & 0x03);
        out.push((b >> 2) & 0x03);
        out.push(b & 0x03);
    }
    out
}

fn decode_4bpp_msb(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push((b >> 4) & 0x0F);
        out.push(b & 0x0F);
    }
    out
}

#[test]
fn sparse_diagonal_and_disjoint_widgets_2bpp_with_held_k() {
    let (w, h) = (16u16, 8u16);
    // Prior: top half black (0), bottom half white (1)
    let mut prior = vec![1u8; usize::from(w) * usize::from(h)];
    for y in 0..4usize {
        for x in 0..usize::from(w) {
            prior[y * usize::from(w) + x] = 0;
        }
    }
    // Current: sparse diagonal (x == y -> red 2) + disjoint widget at (12..14, 5..7 -> yellow 3)
    let mut current = prior.clone();
    for d in 0..8usize {
        current[d * usize::from(w) + d] = 2;
    }
    for y in 5..7usize {
        for x in 12..14usize {
            current[y * usize::from(w) + x] = 3;
        }
    }
    let prior_snapshot = prior.clone();
    let current_snapshot = current.clone();

    let spec = HoldCodeSpec {
        hold_code: PanelCode::from_raw(3),
        held_k_code: Some(PanelCode::from_raw(2)),
    };
    let rect = DisplayRect::checked_new(0, 0, w, h, w, h).unwrap();
    let mut prior_src = SliceSource {
        full_width: usize::from(w),
        x0: 0,
        y0: 0,
        pixels: &prior,
    };
    let mut current_src = SliceSource {
        full_width: usize::from(w),
        x0: 0,
        y0: 0,
        pixels: &current,
    };
    let mut prior_row = [0u8; 16];
    let mut current_row = [0u8; 16];
    let mut out = vec![0u8; 32]; // 16*8 / 4 = 32 bytes

    let written = pack_hold_code_rect(
        &mut prior_src,
        &mut current_src,
        w,
        h,
        rect,
        8,
        ColorScheme::Bwry2Bpp,
        spec,
        &mut prior_row,
        &mut current_row,
        &mut out,
    )
    .expect("pack hold raster");
    assert_eq!(written, 32);

    // Independently decode every pixel and verify exact hold/held_k/changed coverage
    let decoded = decode_2bpp_msb(&out);
    assert_eq!(decoded.len(), usize::from(w) * usize::from(h));
    for y in 0..usize::from(h) {
        for x in 0..usize::from(w) {
            let idx = y * usize::from(w) + x;
            let expected = if prior[idx] != current[idx] {
                current[idx]
            } else if prior[idx] == 0 {
                2 // held_k_code
            } else {
                3 // hold_code
            };
            assert_eq!(decoded[idx], expected, "mismatch at ({x}, {y})");
        }
    }

    // Prior & current composite buffers were NEVER mutated with hold codes
    assert_eq!(prior, prior_snapshot);
    assert_eq!(current, current_snapshot);
}

#[test]
fn spectra6_subrect_hold_raster_maps_changed_panel_codes_and_rejects_invalid() {
    let (w, h) = (8u16, 4u16);
    let prior = vec![1u8; 32];
    let mut current = prior.clone();
    // Palette index 4 in Spectra6 maps to panel code 5
    current[8 + 2] = 4;
    // Palette index 5 in Spectra6 maps to panel code 6
    current[2 * 8 + 5] = 5;

    let spec = HoldCodeSpec {
        hold_code: PanelCode::from_raw(7),
        held_k_code: None,
    };
    let rect = DisplayRect::checked_new(2, 1, 4, 2, w, h).unwrap();
    let mut prior_src = SliceSource {
        full_width: 8,
        x0: 2,
        y0: 1,
        pixels: &prior,
    };
    let mut current_src = SliceSource {
        full_width: 8,
        x0: 2,
        y0: 1,
        pixels: &current,
    };
    let mut prior_row = [0u8; 4];
    let mut current_row = [0u8; 4];
    let mut out = [0u8; 4]; // 4*2 / 2 = 4 bytes

    let written = pack_hold_code_rect(
        &mut prior_src,
        &mut current_src,
        w,
        h,
        rect,
        2,
        ColorScheme::Spectra6Nibble,
        spec,
        &mut prior_row,
        &mut current_row,
        &mut out,
    )
    .expect("pack spectra6 subrect");
    assert_eq!(written, 4);

    let decoded = decode_4bpp_msb(&out);
    // Row 0 of rect (y=1, x=2..6): (2,1) changed to palette 4 -> panel code 5; rest hold 7
    // Row 1 of rect (y=2, x=2..6): (5,2) changed to palette 5 -> panel code 6; rest hold 7
    assert_eq!(decoded, vec![5, 7, 7, 7, 7, 7, 7, 6]);

    // Reject configured alignment mismatch (e.g. 4-px rect when mode requires 8-px alignment)
    assert_eq!(
        pack_hold_code_rect(
            &mut prior_src,
            &mut current_src,
            w,
            h,
            rect,
            8,
            ColorScheme::Spectra6Nibble,
            spec,
            &mut prior_row,
            &mut current_row,
            &mut out,
        ),
        Err(HoldCodeError::InvalidRect)
    );

    // Reject 1-bpp Mono
    assert_eq!(
        pack_hold_code_rect(
            &mut prior_src,
            &mut current_src,
            w,
            h,
            rect,
            2,
            ColorScheme::Mono1Bpp,
            HoldCodeSpec {
                hold_code: PanelCode::from_raw(1),
                held_k_code: None
            },
            &mut prior_row,
            &mut current_row,
            &mut out,
        ),
        Err(HoldCodeError::UnsupportedScheme)
    );

    // Reject out-of-range hold code for 2-bpp
    assert_eq!(
        pack_hold_code_rect(
            &mut prior_src,
            &mut current_src,
            w,
            h,
            DisplayRect::checked_new(0, 0, 4, 2, w, h).unwrap(),
            4,
            ColorScheme::Bwry2Bpp,
            HoldCodeSpec {
                hold_code: PanelCode::from_raw(4),
                held_k_code: None
            },
            &mut prior_row,
            &mut current_row,
            &mut out,
        ),
        Err(HoldCodeError::OutOfRangeHoldCode)
    );

    // Reject out-of-range unchanged palette index (e.g. 99 == 99 must NOT silently emit hold_code)
    let bad_pixels = vec![99u8; 32];
    let mut bad_prior = SliceSource {
        full_width: 8,
        x0: 2,
        y0: 1,
        pixels: &bad_pixels,
    };
    let mut bad_current = SliceSource {
        full_width: 8,
        x0: 2,
        y0: 1,
        pixels: &bad_pixels,
    };
    assert_eq!(
        pack_hold_code_rect(
            &mut bad_prior,
            &mut bad_current,
            w,
            h,
            rect,
            2,
            ColorScheme::Spectra6Nibble,
            spec,
            &mut prior_row,
            &mut current_row,
            &mut out,
        ),
        Err(HoldCodeError::InvalidPaletteIndex {
            x: 2,
            y: 1,
            index: 99,
        })
    );
}
