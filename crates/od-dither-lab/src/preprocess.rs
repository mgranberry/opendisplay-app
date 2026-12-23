//! Reusable perceptual OKLab pre-processing shared by all `od-dither-lab` methods:
//! - Optional 2%–98% OKLab `L` auto-contrast stretch + contrast scaling
//! - OKLab midtone gamma (`L^(1/gamma)`) pinning `0.0` and `1.0`
//! - Skin-safe vibrance (chroma- and hue-aware OKLab saturation boost)
//! - Pre-dither separable 5-tap Gaussian unsharp mask on OKLab `L`
//! - Optional pure paper-white gallery matte border (`matte_px`)

use crate::color::{
    linear_rgb_to_oklab, linear_to_srgb_u8, oklab_to_gamut_linear_rgb, srgb_u8_to_linear_lut,
};
use crate::LabTuneParams;

/// Apply perceptual OKLab tone, gamma, skin-safe vibrance, unsharp mask, and
/// optional gallery matte border to an RGBA8888 image.
pub fn preprocess_rgba(width: u16, height: u16, rgba: &[u8], params: &LabTuneParams) -> Vec<u8> {
    let w = usize::from(width);
    let h = usize::from(height);
    let matte = usize::from(params.matte_px);

    let (work_w, work_h, work_rgba) = if matte > 0 && w > 2 && h > 2 {
        let max_matte_x = (w - 1) / 2;
        let max_matte_y = (h - 1) / 2;
        let m = matte.min(max_matte_x).min(max_matte_y);
        let iw = w - 2 * m;
        let ih = h - 2 * m;
        (iw, ih, resize_bilinear_rgba(rgba, w, h, iw, ih))
    } else {
        (w, h, Vec::new())
    };

    let src = if work_rgba.is_empty() {
        rgba
    } else {
        work_rgba.as_slice()
    };

    let mut oklab = rgba_to_oklab_white_bg(src);
    apply_contrast_and_auto(&mut oklab, params.auto_contrast, params.contrast);
    apply_midtone_gamma(&mut oklab, params.gamma);
    apply_skin_safe_vibrance(&mut oklab, params.vibrance);
    if params.sharpen > 1e-5 && work_w >= 3 && work_h >= 3 {
        apply_unsharp_mask_l(&mut oklab, work_w, work_h, params.sharpen);
    }

    let inner_rgba = oklab_to_rgba(&oklab);
    if work_w == w && work_h == h {
        return inner_rgba;
    }

    // Composite into a pure paper-white gallery matte border.
    let mut out = vec![255u8; w * h * 4];
    let ox = (w - work_w) / 2;
    let oy = (h - work_h) / 2;
    for y in 0..work_h {
        let src_row = y * work_w * 4;
        let dst_row = ((oy + y) * w + ox) * 4;
        out[dst_row..dst_row + work_w * 4]
            .copy_from_slice(&inner_rgba[src_row..src_row + work_w * 4]);
    }
    out
}

fn rgba_to_oklab_white_bg(rgba: &[u8]) -> Vec<[f32; 3]> {
    let lut = srgb_u8_to_linear_lut();
    let mut out = Vec::with_capacity(rgba.len() / 4);
    for px in rgba.as_chunks::<4>().0 {
        let alpha = f32::from(px[3]) / 255.0;
        let inv = 1.0 - alpha;
        let r = lut[usize::from(px[0])] * alpha + inv;
        let g = lut[usize::from(px[1])] * alpha + inv;
        let b = lut[usize::from(px[2])] * alpha + inv;
        out.push(linear_rgb_to_oklab(r, g, b));
    }
    out
}

fn oklab_to_rgba(oklab: &[[f32; 3]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(oklab.len() * 4);
    for &[l, a, b] in oklab {
        let [r, g, b_lin] = oklab_to_gamut_linear_rgb(l, a, b);
        out.push(linear_to_srgb_u8(r));
        out.push(linear_to_srgb_u8(g));
        out.push(linear_to_srgb_u8(b_lin));
        out.push(255);
    }
    out
}

fn apply_contrast_and_auto(oklab: &mut [[f32; 3]], auto_contrast: bool, contrast: f32) {
    let mut lo = 0.0f32;
    let mut hi = 1.0f32;
    if auto_contrast && !oklab.is_empty() {
        const BINS: usize = 1024;
        let mut hist = [0u64; BINS];
        for px in oklab.iter() {
            let bin = ((px[0].clamp(0.0, 1.0) * (BINS - 1) as f32) + 0.5) as usize;
            hist[bin.min(BINS - 1)] += 1;
        }
        let total = oklab.len() as u64;
        let low_target = (total * 2) / 100;
        let high_target = (total * 98) / 100;
        let mut acc = 0u64;
        let mut lo_bin = 0usize;
        let mut hi_bin = BINS - 1;
        let mut found_lo = false;
        for (i, &cnt) in hist.iter().enumerate() {
            acc += cnt;
            if !found_lo && acc > low_target {
                lo_bin = i;
                found_lo = true;
            }
            if acc >= high_target {
                hi_bin = i;
                break;
            }
        }
        if hi_bin > lo_bin + 4 {
            lo = lo_bin as f32 / (BINS - 1) as f32;
            hi = hi_bin as f32 / (BINS - 1) as f32;
        }
    }

    let do_stretch = auto_contrast && (hi - lo) > 1e-4 && (lo > 1e-4 || hi < 1.0 - 1e-4);
    let do_contrast = (contrast - 1.0).abs() > 1e-5;
    if !do_stretch && !do_contrast {
        return;
    }

    let inv_span = if do_stretch { 1.0 / (hi - lo) } else { 1.0 };
    for px in oklab.iter_mut() {
        let mut l = px[0];
        if do_stretch {
            l = ((l - lo) * inv_span).clamp(0.0, 1.0);
        }
        if do_contrast {
            l = ((l - 0.5) * contrast + 0.5).clamp(0.0, 1.0);
        }
        px[0] = l;
    }
}

/// OKLab midtone gamma (`L^(1/gamma)`): pins 0.0 and 1.0 and lifts midtones
/// monotonically for `gamma > 1.0` without clipping highlights.
fn apply_midtone_gamma(oklab: &mut [[f32; 3]], gamma: f32) {
    if (gamma - 1.0).abs() <= 1e-5 || gamma <= 0.0 {
        return;
    }
    let exp = 1.0 / gamma;
    for px in oklab.iter_mut() {
        px[0] = px[0].clamp(0.0, 1.0).powf(exp);
    }
}

/// Chroma- and hue-aware OKLab vibrance: boosts muted hues strongly while
/// attenuating boost on already-saturated reds/oranges/skin tones.
fn apply_skin_safe_vibrance(oklab: &mut [[f32; 3]], vibrance: f32) {
    if (vibrance - 1.0).abs() <= 1e-5 {
        return;
    }
    if vibrance < 1.0 {
        for px in oklab.iter_mut() {
            px[1] *= vibrance;
            px[2] *= vibrance;
        }
        return;
    }
    let delta = vibrance - 1.0;
    for px in oklab.iter_mut() {
        let a = px[1];
        let b = px[2];
        let chroma = (a * a + b * b).sqrt();
        if chroma < 1e-5 {
            continue;
        }
        // Muted colors (low chroma) receive full vibrance; high chroma tapers off.
        let muted = (1.0 - (chroma / 0.28).min(1.0)).powf(0.85);
        // OKLab skin / red-orange hues cluster around atan2(b, a) ≈ 0.65 rad (37°).
        let hue = b.atan2(a);
        let hue_diff = wrap_angle(hue - 0.65);
        let skin_proximity = (-((hue_diff / 0.60).powi(2))).exp();
        let red_chroma_guard = (chroma / 0.18).min(1.0);
        let skin_atten = 1.0 - skin_proximity * (0.45 + 0.45 * red_chroma_guard);

        let scale = 1.0 + delta * (0.20 + 0.80 * muted) * skin_atten.clamp(0.10, 1.0);
        px[1] = a * scale;
        px[2] = b * scale;
    }
}

#[inline]
fn wrap_angle(mut d: f32) -> f32 {
    const PI: f32 = std::f32::consts::PI;
    const TWO_PI: f32 = 2.0 * PI;
    while d > PI {
        d -= TWO_PI;
    }
    while d < -PI {
        d += TWO_PI;
    }
    d
}

/// Pre-dither separable 5-tap Gaussian unsharp mask `[1, 4, 6, 4, 1] / 16` on OKLab `L`.
fn apply_unsharp_mask_l(oklab: &mut [[f32; 3]], w: usize, h: usize, sharpen: f32) {
    let n = w * h;
    let mut tmp = vec![0.0f32; n];
    let mut blurred = vec![0.0f32; n];

    // Horizontal pass
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let x0 = x.saturating_sub(2);
            let x1 = x.saturating_sub(1);
            let x3 = (x + 1).min(w - 1);
            let x4 = (x + 2).min(w - 1);
            tmp[row + x] = (oklab[row + x0][0]
                + 4.0 * oklab[row + x1][0]
                + 6.0 * oklab[row + x][0]
                + 4.0 * oklab[row + x3][0]
                + oklab[row + x4][0])
                * (1.0 / 16.0);
        }
    }

    // Vertical pass
    for y in 0..h {
        let y0 = y.saturating_sub(2) * w;
        let y1 = y.saturating_sub(1) * w;
        let y2 = y * w;
        let y3 = (y + 1).min(h - 1) * w;
        let y4 = (y + 2).min(h - 1) * w;
        for x in 0..w {
            blurred[y2 + x] = (tmp[y0 + x]
                + 4.0 * tmp[y1 + x]
                + 6.0 * tmp[y2 + x]
                + 4.0 * tmp[y3 + x]
                + tmp[y4 + x])
                * (1.0 / 16.0);
        }
    }

    for i in 0..n {
        let l = oklab[i][0];
        oklab[i][0] = (l + sharpen * (l - blurred[i])).clamp(0.0, 1.0);
    }
}

fn resize_bilinear_rgba(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    let mut dst = vec![255u8; dw * dh * 4];
    let scale_x = sw as f32 / dw as f32;
    let scale_y = sh as f32 / dh as f32;
    for y in 0..dh {
        let fy = ((y as f32 + 0.5) * scale_y - 0.5).clamp(0.0, (sh - 1) as f32);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let ty = fy - y0 as f32;
        for x in 0..dw {
            let fx = ((x as f32 + 0.5) * scale_x - 0.5).clamp(0.0, (sw - 1) as f32);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let tx = fx - x0 as f32;

            let i00 = (y0 * sw + x0) * 4;
            let i10 = (y0 * sw + x1) * 4;
            let i01 = (y1 * sw + x0) * 4;
            let i11 = (y1 * sw + x1) * 4;
            let di = (y * dw + x) * 4;
            for c in 0..4 {
                let top = f32::from(src[i00 + c]) * (1.0 - tx) + f32::from(src[i10 + c]) * tx;
                let bot = f32::from(src[i01 + c]) * (1.0 - tx) + f32::from(src[i11 + c]) * tx;
                let v = top * (1.0 - ty) + bot * ty;
                dst[di + c] = (v + 0.5).clamp(0.0, 255.0) as u8;
            }
        }
    }
    dst
}
