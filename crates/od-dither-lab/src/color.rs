//! Color-space conversions (sRGB, OKLab, linear YyCxCz), palette modeling, and
//! `RenderResult` assembly for `od-dither-lab`.

use std::sync::OnceLock;

use od_imaging::ColorScheme;
use od_photo::{DisplayPalette, RenderResult};
use sha2::{Digest, Sha256};

use crate::{LabError, LabMethod, LabTuneParams};

/// Precomputed 256-entry sRGB u8 -> linear `[0.0, 1.0]` lookup table.
pub(crate) fn srgb_u8_to_linear_lut() -> &'static [f32; 256] {
    static LUT: OnceLock<[f32; 256]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut lut = [0.0f32; 256];
        for (i, slot) in lut.iter_mut().enumerate() {
            let c = i as f32 / 255.0;
            *slot = if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            };
        }
        lut
    })
}

#[inline]
pub(crate) fn linear_to_srgb_u8(v: f32) -> u8 {
    let c = v.clamp(0.0, 1.0);
    let srgb = if c <= 0.003_130_8 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (srgb * 255.0 + 0.5).clamp(0.0, 255.0) as u8
}

#[inline]
pub(crate) fn linear_rgb_to_oklab(r: f32, g: f32, b: f32) -> [f32; 3] {
    let l = 0.412_221_46 * r + 0.536_332_55 * g + 0.051_445_995 * b;
    let m = 0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_96 * b;
    let s = 0.088_302_46 * r + 0.281_718_84 * g + 0.629_978_7 * b;
    let l_ = l.cbrt();
    let m_ = m.cbrt();
    let s_ = s.cbrt();
    let l_ok = 0.210_454_26 * l_ + 0.793_617_8 * m_ - 0.004_072_047 * s_;
    let a = 1.977_998_5 * l_ - 2.428_592_2 * m_ + 0.450_593_7 * s_;
    let b_ok = 0.025_904_037 * l_ + 0.782_771_77 * m_ - 0.808_675_77 * s_;
    [l_ok, a, b_ok]
}

#[inline]
pub(crate) fn oklab_to_linear_rgb(l_ok: f32, a: f32, b: f32) -> [f32; 3] {
    let l_ = l_ok + 0.396_337_78 * a + 0.215_803_76 * b;
    let m_ = l_ok - 0.105_561_35 * a - 0.063_854_17 * b;
    let s_ = l_ok - 0.089_484_18 * a - 1.291_485_5 * b;
    let l = l_ * l_ * l_;
    let m = m_ * m_ * m_;
    let s = s_ * s_ * s_;
    let r = 4.076_741_7 * l - 3.307_711_6 * m + 0.230_969_93 * s;
    let g = -1.268_438 * l + 2.609_757_4 * m - 0.341_319_4 * s;
    let b_lin = -0.004_196_086_4 * l - 0.703_418_6 * m + 1.707_614_7 * s;
    [r, g, b_lin]
}

#[inline]
fn in_unit_rgb(rgb: [f32; 3]) -> bool {
    (0.0..=1.0).contains(&rgb[0]) && (0.0..=1.0).contains(&rgb[1]) && (0.0..=1.0).contains(&rgb[2])
}

/// Convert OKLab back to linear sRGB, preserving lightness and hue by scaling
/// chroma inward to the sRGB gamut boundary when out of gamut.
#[inline]
pub(crate) fn oklab_to_gamut_linear_rgb(l_ok: f32, a: f32, b: f32) -> [f32; 3] {
    if l_ok <= 0.0 {
        return [0.0, 0.0, 0.0];
    }
    if l_ok >= 1.0 {
        return [1.0, 1.0, 1.0];
    }
    let rgb = oklab_to_linear_rgb(l_ok, a, b);
    if in_unit_rgb(rgb) {
        return rgb;
    }
    let mut lo = 0.0f32;
    let mut hi = 1.0f32;
    for _ in 0..10 {
        let mid = 0.5 * (lo + hi);
        if in_unit_rgb(oklab_to_linear_rgb(l_ok, a * mid, b * mid)) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    oklab_to_linear_rgb(l_ok, a * lo, b * lo)
}

/// Linear opponent color space `(Yy, Cx, Cz)` derived from D65 CIE XYZ.
///
/// Additive in linear light so convex combinations of ink coordinates match
/// physical halftone averages.
#[inline]
pub(crate) fn linear_rgb_to_ycc(r: f32, g: f32, b: f32) -> [f32; 3] {
    let x = 0.412_456_4 * r + 0.357_576_1 * g + 0.180_437_5 * b;
    let y = 0.212_672_9 * r + 0.715_152_2 * g + 0.072_205_0 * b;
    let z = 0.019_333_9 * r + 0.119_192 * g + 0.950_304_1 * b;
    [y, 1.35 * (x - y), 0.55 * (z - y)]
}

#[inline]
pub(crate) fn ycc_dist_sq(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dy = a[0] - b[0];
    let dx = a[1] - b[1];
    let dz = a[2] - b[2];
    dy * dy + dx * dx + dz * dz
}

/// Convert an opaque/alpha RGBA8888 buffer into linear YyCxCz pixels.
pub(crate) fn rgba_to_ycc(rgba: &[u8]) -> Vec<[f32; 3]> {
    let lut = srgb_u8_to_linear_lut();
    let mut out = Vec::with_capacity(rgba.len() / 4);
    for px in rgba.as_chunks::<4>().0 {
        let r = lut[usize::from(px[0])];
        let g = lut[usize::from(px[1])];
        let b = lut[usize::from(px[2])];
        out.push(linear_rgb_to_ycc(r, g, b));
    }
    out
}

/// Active canonical ink count for `scheme` (3 for dual-plane BWR/BWY, else `palette_len`).
pub(crate) const fn active_ink_count(scheme: ColorScheme) -> usize {
    match scheme {
        ColorScheme::BwrDualPlane | ColorScheme::BwyDualPlane => 3,
        _ => scheme.palette_len() as usize,
    }
}

/// Active-ink color model extracted from a [`DisplayPalette`].
#[derive(Clone, Debug)]
pub(crate) struct PaletteModel {
    pub(crate) canonical: Vec<u8>,
    pub(crate) ycc: Vec<[f32; 3]>,
    pub(crate) luma_order: Vec<usize>,
    pub(crate) is_grayscale: bool,
}

impl PaletteModel {
    pub(crate) fn from_palette(palette: &DisplayPalette) -> Self {
        let lut = srgb_u8_to_linear_lut();
        let scheme = palette.provenance().scheme;
        let preview = palette.canonical_preview_srgb();
        let count = active_ink_count(scheme).min(preview.len());

        let mut canonical = Vec::with_capacity(count);
        let mut ycc = Vec::with_capacity(count);
        let mut max_chroma_sq = 0.0f32;

        for (idx, &[r8, g8, b8]) in preview.iter().take(count).enumerate() {
            let r = lut[usize::from(r8)];
            let g = lut[usize::from(g8)];
            let b = lut[usize::from(b8)];
            let c = linear_rgb_to_ycc(r, g, b);
            max_chroma_sq = max_chroma_sq.max(c[1] * c[1] + c[2] * c[2]);
            canonical.push(idx as u8);
            ycc.push(c);
        }

        let mut luma_order: Vec<usize> = (0..count).collect();
        luma_order.sort_by(|&a, &b| ycc[a][0].total_cmp(&ycc[b][0]));

        Self {
            canonical,
            ycc,
            luma_order,
            is_grayscale: max_chroma_sq < 1e-4,
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.canonical.len()
    }

    /// Index into `self.canonical` / `self.ycc` of the nearest ink in YyCxCz.
    #[inline]
    pub(crate) fn nearest_ink(&self, target: [f32; 3]) -> usize {
        let mut best_i = 0usize;
        let mut best_d = f32::INFINITY;
        for (i, &c) in self.ycc.iter().enumerate() {
            let d = ycc_dist_sq(target, c);
            if d < best_d {
                best_d = d;
                best_i = i;
            }
        }
        best_i
    }
}

/// Assemble a validated [`RenderResult`] with preview RGB derived from
/// `canonical_pixels` and a deterministic SHA-256 fingerprint.
pub(crate) fn build_render_result(
    width: u16,
    height: u16,
    palette: &DisplayPalette,
    method: LabMethod,
    params: &LabTuneParams,
    canonical_pixels: Vec<u8>,
) -> Result<RenderResult, LabError> {
    let expected = usize::from(width) * usize::from(height);
    if canonical_pixels.len() != expected {
        return Err(LabError::Internal(format!(
            "method {:?} returned {} pixels, expected {expected}",
            method,
            canonical_pixels.len()
        )));
    }
    let prov = palette.provenance();
    let max_canonical = active_ink_count(prov.scheme) as u8;
    let preview_table = palette.canonical_preview_srgb();
    let mut preview_rgb = Vec::with_capacity(expected * 3);
    for &idx in &canonical_pixels {
        if idx >= max_canonical {
            return Err(LabError::Internal(format!(
                "canonical index {idx} out of bounds for {:?} (max {max_canonical})",
                prov.scheme
            )));
        }
        let rgb = preview_table[usize::from(idx)];
        preview_rgb.extend_from_slice(&rgb);
    }

    let fingerprint = compute_lab_fingerprint(
        width,
        height,
        prov.scheme,
        &prov.sha256,
        method,
        params,
        &canonical_pixels,
    );

    Ok(RenderResult {
        width,
        height,
        scheme: prov.scheme,
        palette_id: prov.id.clone(),
        palette_sha256: prov.sha256,
        canonical_pixels,
        preview_rgb,
        fingerprint,
    })
}

fn canonical_f32_bits(v: f32) -> u32 {
    if v == 0.0 {
        0.0f32.to_bits()
    } else {
        v.to_bits()
    }
}

fn compute_lab_fingerprint(
    width: u16,
    height: u16,
    scheme: ColorScheme,
    palette_sha256: &[u8; 32],
    method: LabMethod,
    params: &LabTuneParams,
    canonical_pixels: &[u8],
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"od-dither-lab-v1");
    hasher.update(width.to_le_bytes());
    hasher.update(height.to_le_bytes());
    hasher.update([scheme as u8]);
    hasher.update(palette_sha256);
    hasher.update(method.id().as_bytes());
    for v in [
        params.gamma,
        params.vibrance,
        params.sharpen,
        params.contrast,
        params.edge_weight,
    ] {
        hasher.update(canonical_f32_bits(v).to_le_bytes());
    }
    hasher.update([u8::from(params.auto_contrast), params.dbs_passes]);
    hasher.update(params.matte_px.to_le_bytes());
    hasher.update(canonical_pixels);
    hasher.finalize().into()
}
