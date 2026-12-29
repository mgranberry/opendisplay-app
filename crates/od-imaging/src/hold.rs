//! Allocation-free sparse hold-code raster encoding for proven single-pass hold modes (`OD-118`).
//!
//! Hold codes are emitted *only* into the transient wire raster; callers must keep real
//! composite pixels in their `SceneBaseline` / prior buffers and never persist hold-coded
//! rasters as image content.

use od_proto::drive_modes::{HoldCodeSpec, PanelCode};

use crate::layout::FrameLayout;
use crate::scanline::{ScanlinePacker, ScanlineRequest, ScanlineSource};
use crate::scheme::ColorScheme;
use crate::update::DisplayRect;

/// Canonical black palette index in OpenDisplay color schemes.
pub const BLACK_PIXEL_CODE: u8 = 0;

/// Errors returned by [`pack_hold_code_rect`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldCodeError<PriorErr, CurrentErr = PriorErr> {
    /// Scheme is not a supported single-plane multi-bit hold-code scheme.
    UnsupportedScheme,
    /// Rectangle is empty, out of panel bounds, or not byte-aligned for the scheme.
    InvalidRect,
    /// `spec.hold_code` or `spec.held_k_code` exceeds the scheme's bit-width.
    OutOfRangeHoldCode,
    /// Caller-supplied row scratch or output slice is too small.
    BufferTooSmall,
    /// A changed pixel palette index is out of range for `scheme`.
    InvalidPaletteIndex { x: u16, y: u16, index: u8 },
    /// Prior `ScanlineSource` returned an error.
    Prior(PriorErr),
    /// Current `ScanlineSource` returned an error.
    Current(CurrentErr),
}

/// Substitutes a single **panel/frame code** ([`PanelCode`]) for a proven single-pass
/// hold-code drive mode.
///
/// Both `prior_code` and `current_code` are already-mapped hardware panel codes (never raw
/// [`crate::PaletteIndex`] values).
/// - When `prior_code == current_code` (unchanged): emits `spec.held_k_code` if
///   `current_code == PanelCode::BLACK` and `held_k_code` is configured, otherwise `spec.hold_code`.
/// - When `prior_code != current_code` (changed): returns `current_code` unchanged.
///
/// Passing a logical [`crate::PaletteIndex`] where a [`PanelCode`] is required fails to compile:
/// ```compile_fail
/// use od_imaging::{substitute_hold_pixel, ColorScheme};
/// use od_proto::drive_modes::{HoldCodeSpec, PanelCode};
///
/// let spec = HoldCodeSpec { hold_code: PanelCode::from_raw(4), held_k_code: None };
/// let blue = ColorScheme::Spectra6Nibble.validate_palette_index(4).unwrap();
/// let _ = substitute_hold_pixel(spec, blue, blue);
/// ```
///
/// Compiling twin: map logical [`crate::PaletteIndex`] values through
/// [`ColorScheme::single_plane_panel_code`] first:
/// ```
/// use od_imaging::{substitute_hold_pixel, ColorScheme};
/// use od_proto::drive_modes::{HoldCodeSpec, PanelCode};
///
/// let spec = HoldCodeSpec { hold_code: PanelCode::from_raw(4), held_k_code: None };
/// let prior = ColorScheme::Spectra6Nibble
///     .validate_palette_index(1)
///     .and_then(|i| ColorScheme::Spectra6Nibble.single_plane_panel_code(i))
///     .unwrap();
/// let blue = ColorScheme::Spectra6Nibble
///     .validate_palette_index(4)
///     .and_then(|i| ColorScheme::Spectra6Nibble.single_plane_panel_code(i))
///     .unwrap();
/// assert_eq!(substitute_hold_pixel(spec, prior, blue), PanelCode::from_raw(5));
/// assert_eq!(substitute_hold_pixel(spec, blue, blue), PanelCode::from_raw(4));
/// ```
#[inline]
pub const fn substitute_hold_pixel(
    spec: HoldCodeSpec,
    prior_code: PanelCode,
    current_code: PanelCode,
) -> PanelCode {
    if prior_code.raw() == current_code.raw() {
        if current_code.raw() == PanelCode::BLACK.raw() {
            if let Some(held_k) = spec.held_k_code {
                return held_k;
            }
        }
        spec.hold_code
    } else {
        current_code
    }
}

/// Returns `(bits_per_pixel, pixels_per_byte, max_panel_code)` for single-plane multi-bit
/// schemes supported by single-pass hold-code raster encoding.
const fn hold_scheme_packing(scheme: ColorScheme) -> Option<(u8, u16, u8)> {
    match scheme {
        ColorScheme::Bwry2Bpp => Some((2, 4, 3)),
        ColorScheme::Gray16Bpp4 | ColorScheme::Spectra6Nibble | ColorScheme::SevenColor => {
            Some((4, 2, 15))
        }
        ColorScheme::Mono1Bpp
        | ColorScheme::BwrDualPlane
        | ColorScheme::BwyDualPlane
        | ColorScheme::Gray4Bpp2 => None,
    }
}

/// Streams a single-pass hold-code raster for `rect` from `prior` and `current` pull sources
/// (already cropped to `rect` origin `(0, 0)..(rect.w, rect.h)`) into `out` using
/// caller-owned bounded row scratch (`prior_row`, `current_row`).
///
/// Changed pixels are mapped through `scheme.plane_code(px, 0)`; unchanged pixels emit
/// `spec.held_k_code` (for unchanged black index `0`, when configured) or `spec.hold_code`
/// directly as raw panel codes.
#[allow(clippy::too_many_arguments)]
pub fn pack_hold_code_rect<P, C>(
    prior: &mut P,
    current: &mut C,
    panel_width: u16,
    panel_height: u16,
    rect: DisplayRect,
    alignment: u16,
    scheme: ColorScheme,
    spec: HoldCodeSpec,
    prior_row: &mut [u8],
    current_row: &mut [u8],
    out: &mut [u8],
) -> Result<usize, HoldCodeError<P::Error, C::Error>>
where
    P: ScanlineSource,
    C: ScanlineSource,
{
    let Some((bpp, ppb, max_code)) = hold_scheme_packing(scheme) else {
        return Err(HoldCodeError::UnsupportedScheme);
    };
    if spec.hold_code.raw() > max_code || spec.held_k_code.is_some_and(|k| k.raw() > max_code) {
        return Err(HoldCodeError::OutOfRangeHoldCode);
    }
    if rect.w == 0 || rect.h == 0 || alignment == 0 {
        return Err(HoldCodeError::InvalidRect);
    }
    let Some(right) = rect.x.checked_add(rect.w) else {
        return Err(HoldCodeError::InvalidRect);
    };
    let Some(bottom) = rect.y.checked_add(rect.h) else {
        return Err(HoldCodeError::InvalidRect);
    };
    if right > panel_width
        || bottom > panel_height
        || !rect.x.is_multiple_of(alignment)
        || !rect.w.is_multiple_of(alignment)
        || !rect.x.is_multiple_of(ppb)
        || !rect.w.is_multiple_of(ppb)
    {
        return Err(HoldCodeError::InvalidRect);
    }

    let Ok(packer) = ScanlinePacker::new(rect.w, rect.h, scheme, FrameLayout::default()) else {
        return Err(HoldCodeError::InvalidRect);
    };
    let plan = packer.plan();

    let row_pixels = usize::from(rect.w);
    let row_bytes = row_pixels / usize::from(ppb);
    let Some(total_bytes) = row_bytes.checked_mul(usize::from(rect.h)) else {
        return Err(HoldCodeError::BufferTooSmall);
    };
    if prior_row.len() < row_pixels || current_row.len() < row_pixels || out.len() < total_bytes {
        return Err(HoldCodeError::BufferTooSmall);
    }

    let ppb_usize = usize::from(ppb);
    let mut out_offset = 0usize;
    let mut dy = 0usize;
    while dy < usize::from(rect.h) {
        let req = ScanlineRequest {
            plane: 0,
            part: 0,
            first_stream_row: dy,
            first_packed_column: 0,
            rows: 1,
            byte_columns: row_bytes,
            cells_per_byte: ppb_usize,
            column_major: false,
        };
        prior
            .render_block(&plan, req, &mut prior_row[..row_pixels])
            .map_err(HoldCodeError::Prior)?;
        current
            .render_block(&plan, req, &mut current_row[..row_pixels])
            .map_err(HoldCodeError::Current)?;

        let mut col_byte = 0usize;
        while col_byte < row_bytes {
            let base_px = col_byte * ppb_usize;
            let mut packed = 0u8;
            let mut sub = 0usize;
            while sub < ppb_usize {
                let p_idx = prior_row[base_px + sub];
                let c_idx = current_row[base_px + sub];
                let Some(p_code) = scheme
                    .validate_palette_index(p_idx)
                    .and_then(|idx| scheme.single_plane_panel_code(idx))
                else {
                    return Err(HoldCodeError::InvalidPaletteIndex {
                        x: rect.x + (base_px + sub) as u16,
                        y: rect.y + dy as u16,
                        index: p_idx,
                    });
                };
                let Some(c_code) = scheme
                    .validate_palette_index(c_idx)
                    .and_then(|idx| scheme.single_plane_panel_code(idx))
                else {
                    return Err(HoldCodeError::InvalidPaletteIndex {
                        x: rect.x + (base_px + sub) as u16,
                        y: rect.y + dy as u16,
                        index: c_idx,
                    });
                };
                let code = substitute_hold_pixel(spec, p_code, c_code).raw();
                let shift = 8u8 - bpp * ((sub as u8) + 1);
                packed |= (code & max_code) << shift;
                sub += 1;
            }
            out[out_offset] = packed;
            out_offset += 1;
            col_byte += 1;
        }
        dy += 1;
    }
    Ok(total_bytes)
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Prove that `substitute_hold_pixel` emits `held_k_code` iff `prior == current == 0`
    /// and `held_k_code` is configured, `hold_code` iff `prior == current` otherwise, and
    /// `current` iff `prior != current`.
    #[kani::proof]
    fn proof_substitute_hold_pixel_exact_semantics() {
        let hold_code = PanelCode::from_raw(kani::any());
        let has_held_k: bool = kani::any();
        let held_k_val = PanelCode::from_raw(kani::any());
        let spec = HoldCodeSpec {
            hold_code,
            held_k_code: has_held_k.then_some(held_k_val),
        };
        let prior = PanelCode::from_raw(kani::any());
        let current = PanelCode::from_raw(kani::any());

        let out = substitute_hold_pixel(spec, prior, current);
        if prior != current {
            assert!(out == current);
        } else if current == PanelCode::BLACK && has_held_k {
            assert!(out == held_k_val);
        } else {
            assert!(out == hold_code);
        }

        kani::cover!(prior != current);
        kani::cover!(prior == current && current == PanelCode::BLACK && has_held_k);
        kani::cover!(prior == current && current == PanelCode::BLACK && !has_held_k);
        kani::cover!(prior == current && current != PanelCode::BLACK);
    }
}
