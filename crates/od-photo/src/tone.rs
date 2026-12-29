//! Perceptual OKLab tone adjustments, sharpening, gallery matte framing, and
//! named Studio tone presets (`od-photo` SSOT shared with `od-bridge`).

use std::fmt;
use std::str::FromStr;

use od_imaging::ColorScheme;

use crate::{PhotoError, RenderSettings};

/// Named Studio tone presets (single source of truth across Rust & Flutter).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum StudioTonePreset {
    #[default]
    Auto,
    Balanced,
    Vivid,
    Portrait,
    CrispBw,
}

impl StudioTonePreset {
    /// Stable `snake_case` identifier for wire/FFI/prefs serialization.
    pub const fn id(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Balanced => "balanced",
            Self::Vivid => "vivid",
            Self::Portrait => "portrait",
            Self::CrispBw => "crisp_bw",
        }
    }

    /// Return the static [`TonePresetInfo`] descriptor for this preset.
    pub const fn info(self) -> &'static TonePresetInfo {
        match self {
            Self::Auto => &TONE_PRESETS[0],
            Self::Balanced => &TONE_PRESETS[1],
            Self::Vivid => &TONE_PRESETS[2],
            Self::Portrait => &TONE_PRESETS[3],
            Self::CrispBw => &TONE_PRESETS[4],
        }
    }

    /// Apply this preset's tone controls onto `settings` without altering
    /// algorithm, DBS, or gamut fields.
    pub fn apply_to(self, settings: &mut RenderSettings) {
        let info = self.info();
        settings.exposure = info.exposure;
        settings.contrast = info.contrast;
        settings.auto_contrast = info.auto_contrast;
        settings.saturation = info.saturation;
        settings.gamma = info.gamma;
        settings.shadow_boost = info.shadow_boost;
        settings.highlight_compress = info.highlight_compress;
        settings.vibrance = info.vibrance;
        settings.sharpen = info.sharpen;
        settings.matte_px = info.matte_px;
    }

    /// Recommend the best default preset for a target display [`ColorScheme`].
    pub const fn recommended_for_scheme(scheme: ColorScheme) -> Self {
        match scheme {
            ColorScheme::Mono1Bpp | ColorScheme::Gray4Bpp2 | ColorScheme::Gray16Bpp4 => {
                Self::CrispBw
            }
            ColorScheme::BwrDualPlane
            | ColorScheme::BwyDualPlane
            | ColorScheme::Bwry2Bpp
            | ColorScheme::Spectra6Nibble
            | ColorScheme::SevenColor => Self::Auto,
        }
    }

    /// Returns `true` when this preset is tuned specifically for monochrome/grayscale panels.
    pub const fn is_monochrome_preset(self) -> bool {
        matches!(self, Self::CrispBw)
    }
}

impl fmt::Display for StudioTonePreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

impl FromStr for StudioTonePreset {
    type Err = PhotoError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "auto" => Ok(Self::Auto),
            "balanced" | "natural" => Ok(Self::Balanced),
            "vivid" => Ok(Self::Vivid),
            "portrait" => Ok(Self::Portrait),
            "crisp_bw" | "crisp" | "crisp_mono" => Ok(Self::CrispBw),
            other => Err(PhotoError::UnknownTonePreset(other.to_owned())),
        }
    }
}

/// Static descriptor for one [`StudioTonePreset`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TonePresetInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub summary: &'static str,
    pub exposure: f64,
    pub contrast: f64,
    pub auto_contrast: bool,
    pub saturation: f64,
    pub gamma: f64,
    pub shadow_boost: f64,
    pub highlight_compress: f64,
    pub vibrance: f64,
    pub sharpen: f64,
    pub matte_px: u16,
}

const TONE_PRESETS: &[TonePresetInfo] = &[
    TonePresetInfo {
        id: "auto",
        name: "Auto",
        summary: "Perceptual auto-contrast with gentle shadow lift and highlight protection.",
        exposure: 1.0,
        contrast: 1.04,
        auto_contrast: true,
        saturation: 1.0,
        gamma: 1.05,
        shadow_boost: 0.15,
        highlight_compress: 0.15,
        vibrance: 1.15,
        sharpen: 0.25,
        matte_px: 0,
    },
    TonePresetInfo {
        id: "balanced",
        name: "Balanced",
        summary: "Neutral Baseline + DBS fidelity with zero extra tone curves.",
        exposure: 1.0,
        contrast: 1.0,
        auto_contrast: false,
        saturation: 1.0,
        gamma: 1.0,
        shadow_boost: 0.0,
        highlight_compress: 0.0,
        vibrance: 1.0,
        sharpen: 0.0,
        matte_px: 0,
    },
    TonePresetInfo {
        id: "vivid",
        name: "Vivid",
        summary: "Punchy contrast, skin-safe vibrance boost, and crisp pre-dither detail.",
        exposure: 1.0,
        contrast: 1.12,
        auto_contrast: true,
        saturation: 1.0,
        gamma: 1.08,
        shadow_boost: 0.12,
        highlight_compress: 0.20,
        vibrance: 1.40,
        sharpen: 0.45,
        matte_px: 0,
    },
    TonePresetInfo {
        id: "portrait",
        name: "Portrait",
        summary: "Soft midtone lift and highlight rolloff protecting warm skin tones.",
        exposure: 1.0,
        contrast: 1.02,
        auto_contrast: false,
        saturation: 1.0,
        gamma: 1.10,
        shadow_boost: 0.22,
        highlight_compress: 0.25,
        vibrance: 1.10,
        sharpen: 0.20,
        matte_px: 0,
    },
    TonePresetInfo {
        id: "crisp_bw",
        name: "Crisp B&W",
        summary: "Strong shadow separation, highlight protection, and micro-contrast for monochrome panels.",
        exposure: 1.0,
        contrast: 1.15,
        auto_contrast: true,
        saturation: 1.0,
        gamma: 1.18,
        shadow_boost: 0.35,
        highlight_compress: 0.20,
        vibrance: 1.0,
        sharpen: 0.60,
        matte_px: 0,
    },
];

/// Single source of truth for all named Studio tone presets.
pub fn all_tone_presets() -> &'static [TonePresetInfo] {
    TONE_PRESETS
}

/// Self-contained OKLab pre-processing parameters owned by `od-photo`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ToneParams {
    pub contrast: f64,
    pub auto_contrast: bool,
    pub gamma: f64,
    pub shadow_boost: f64,
    pub highlight_compress: f64,
    pub vibrance: f64,
    pub sharpen: f64,
    pub matte_px: u16,
}

impl Default for ToneParams {
    fn default() -> Self {
        Self {
            contrast: 1.0,
            auto_contrast: false,
            gamma: 1.0,
            shadow_boost: 0.0,
            highlight_compress: 0.0,
            vibrance: 1.0,
            sharpen: 0.0,
            matte_px: 0,
        }
    }
}

impl ToneParams {
    /// Extract OKLab pre-processing parameters from [`RenderSettings`].
    pub fn from_render_settings(s: &RenderSettings) -> Self {
        Self {
            contrast: s.contrast,
            auto_contrast: s.auto_contrast,
            gamma: s.gamma,
            shadow_boost: s.shadow_boost,
            highlight_compress: s.highlight_compress,
            vibrance: s.vibrance,
            sharpen: s.sharpen,
            matte_px: s.matte_px,
        }
    }

    /// Returns `true` when every OKLab pre-processing control is at its neutral identity.
    pub fn is_identity(&self) -> bool {
        !self.auto_contrast
            && (self.contrast - 1.0).abs() <= f64::EPSILON
            && (self.gamma - 1.0).abs() <= f64::EPSILON
            && self.shadow_boost.abs() <= f64::EPSILON
            && self.highlight_compress.abs() <= f64::EPSILON
            && (self.vibrance - 1.0).abs() <= f64::EPSILON
            && self.sharpen.abs() <= f64::EPSILON
            && self.matte_px == 0
    }
}

/// Build a 256-entry sRGB `u8` -> linear `[0.0, 1.0]` lookup table.
pub fn srgb_u8_to_linear_lut() -> [f64; 256] {
    let mut lut = [0.0f64; 256];
    for (i, slot) in lut.iter_mut().enumerate() {
        let c = i as f64 / 255.0;
        *slot = if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        };
    }
    lut
}

/// Convert linear `[0.0, 1.0]` channel to sRGB `u8`.
pub fn linear_to_srgb_u8(v: f64) -> u8 {
    let c = v.clamp(0.0, 1.0);
    let srgb = if c <= 0.003_130_8 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (srgb * 255.0 + 0.5).clamp(0.0, 255.0) as u8
}

/// Convert linear sRGB to perceptual OKLab `(L, a, b)`.
pub fn linear_srgb_to_oklab(r: f64, g: f64, b: f64) -> (f64, f64, f64) {
    let l = 0.412_221_470_8 * r + 0.536_332_536_3 * g + 0.051_445_992_9 * b;
    let m = 0.211_903_498_2 * r + 0.680_699_545_1 * g + 0.107_396_956_6 * b;
    let s = 0.088_302_461_9 * r + 0.281_718_837_6 * g + 0.629_978_700_5 * b;
    let l_ = l.cbrt();
    let m_ = m.cbrt();
    let s_ = s.cbrt();
    let l_ok = 0.210_454_255_3 * l_ + 0.793_617_785_0 * m_ - 0.004_072_046_8 * s_;
    let a = 1.977_998_495_1 * l_ - 2.428_592_205_0 * m_ + 0.450_593_709_9 * s_;
    let b_ok = 0.025_904_037_1 * l_ + 0.782_771_766_2 * m_ - 0.808_675_766_0 * s_;
    (l_ok, a, b_ok)
}

/// Convert perceptual OKLab `(L, a, b)` to linear sRGB (may be out of gamut).
pub fn oklab_to_linear_srgb(l_ok: f64, a: f64, b: f64) -> (f64, f64, f64) {
    let l_ = l_ok + 0.396_337_777_4 * a + 0.215_803_757_3 * b;
    let m_ = l_ok - 0.105_561_345_8 * a - 0.063_854_172_8 * b;
    let s_ = l_ok - 0.089_484_177_5 * a - 1.291_485_548_0 * b;
    let l = l_ * l_ * l_;
    let m = m_ * m_ * m_;
    let s = s_ * s_ * s_;
    let r = 4.076_741_662_1 * l - 3.307_711_591_3 * m + 0.230_969_929_2 * s;
    let g = -1.268_438_004_6 * l + 2.609_757_401_1 * m - 0.341_319_396_5 * s;
    let b_lin = -0.004_196_086_3 * l - 0.703_418_614_7 * m + 1.707_614_701_0 * s;
    (r, g, b_lin)
}

#[inline]
fn in_unit_rgb(r: f64, g: f64, b: f64) -> bool {
    (0.0..=1.0).contains(&r) && (0.0..=1.0).contains(&g) && (0.0..=1.0).contains(&b)
}

/// Convert OKLab `(L, a, b)` to in-gamut linear sRGB while preserving lightness and hue.
pub fn oklab_to_gamut_linear_srgb(l_ok: f64, a: f64, b: f64) -> (f64, f64, f64) {
    if l_ok <= 0.0 {
        return (0.0, 0.0, 0.0);
    }
    if l_ok >= 1.0 {
        return (1.0, 1.0, 1.0);
    }
    let (r, g, b_lin) = oklab_to_linear_srgb(l_ok, a, b);
    if in_unit_rgb(r, g, b_lin) {
        return (r, g, b_lin);
    }
    let mut lo_s = 0.0f64;
    let mut hi_s = 1.0f64;
    for _ in 0..12 {
        let mid = 0.5 * (lo_s + hi_s);
        let (mr, mg, mb) = oklab_to_linear_srgb(l_ok, a * mid, b * mid);
        if in_unit_rgb(mr, mg, mb) {
            lo_s = mid;
        } else {
            hi_s = mid;
        }
    }
    oklab_to_linear_srgb(l_ok, a * lo_s, b * lo_s)
}

/// Smooth, strictly monotonic OKLab shadow curve pinning `0.0 -> 0.0` and `1.0 -> 1.0`.
///
/// `shadow_boost` in `-1.0..=1.0`:
/// - `> 0.0`: lifts dark shadows smoothly (`L + 1.8 * s * L * (1 - L)^2`, `f'(L) >= 0.4 > 0`)
/// - `< 0.0`: deepens dark shadows smoothly (`L + 0.85 * s * L * (1 - L)^2`, `f'(L) >= 0.15 > 0`)
#[inline]
pub fn shadow_boost_curve(l: f64, shadow_boost: f64) -> f64 {
    let lc = l.clamp(0.0, 1.0);
    let s = shadow_boost.clamp(-1.0, 1.0);
    if s.abs() <= 1e-9 {
        return lc;
    }
    let k = if s >= 0.0 { 1.8 * s } else { 0.85 * s };
    let inv = 1.0 - lc;
    (lc + k * lc * inv * inv).clamp(0.0, 1.0)
}

/// Smooth, strictly monotonic OKLab highlight compression curve pinning `0.0 -> 0.0`
/// and `1.0 -> 1.0` (`L - 0.9 * c * L^2 * (1 - L)`, `f'(L) >= 0.7 > 0`).
#[inline]
pub fn highlight_compress_curve(l: f64, highlight_compress: f64) -> f64 {
    let lc = l.clamp(0.0, 1.0);
    let c = highlight_compress.clamp(0.0, 1.0);
    if c <= 1e-9 {
        return lc;
    }
    (lc - 0.9 * c * lc * lc * (1.0 - lc)).clamp(0.0, 1.0)
}

/// OKLab midtone gamma (`L^(1/gamma)`), pinning `0.0 -> 0.0` and `1.0 -> 1.0`.
#[inline]
pub fn midtone_gamma_curve(l: f64, gamma: f64) -> f64 {
    let lc = l.clamp(0.0, 1.0);
    if (gamma - 1.0).abs() <= 1e-9 || gamma <= 0.0 {
        return lc;
    }
    lc.powf(1.0 / gamma)
}

/// Apply all OKLab tone adjustments, sharpening, and optional pure paper-white
/// gallery matte border to an RGB24 buffer.
pub fn apply_studio_tone_rgb(width: u16, height: u16, rgb: &[u8], params: &ToneParams) -> Vec<u8> {
    if params.is_identity() {
        return rgb.to_vec();
    }
    let w = usize::from(width);
    let h = usize::from(height);
    let (work_w, work_h, resized) =
        maybe_shrink_for_matte(rgb, w, h, 3, usize::from(params.matte_px));
    let src = if resized.is_empty() { rgb } else { &resized };

    let lut = srgb_u8_to_linear_lut();
    let mut oklab = Vec::with_capacity(src.len() / 3);
    for px in src.as_chunks::<3>().0 {
        oklab.push(linear_srgb_to_oklab(
            lut[usize::from(px[0])],
            lut[usize::from(px[1])],
            lut[usize::from(px[2])],
        ));
    }

    apply_oklab_pipeline(&mut oklab, work_w, work_h, params);

    let mut inner = Vec::with_capacity(oklab.len() * 3);
    for (l, a, b) in oklab {
        let (r, g, b_lin) = oklab_to_gamut_linear_srgb(l, a, b);
        inner.push(linear_to_srgb_u8(r));
        inner.push(linear_to_srgb_u8(g));
        inner.push(linear_to_srgb_u8(b_lin));
    }
    composite_matte(&inner, work_w, work_h, w, h, 3)
}

/// Apply all OKLab tone adjustments, sharpening, and optional pure paper-white
/// gallery matte border to an RGBA8888 buffer (compositing alpha over white).
pub fn apply_studio_tone_rgba(
    width: u16,
    height: u16,
    rgba: &[u8],
    params: &ToneParams,
) -> Vec<u8> {
    let w = usize::from(width);
    let h = usize::from(height);
    let (work_w, work_h, resized) =
        maybe_shrink_for_matte(rgba, w, h, 4, usize::from(params.matte_px));
    let src = if resized.is_empty() { rgba } else { &resized };

    let lut = srgb_u8_to_linear_lut();
    let mut oklab = Vec::with_capacity(src.len() / 4);
    for px in src.as_chunks::<4>().0 {
        let alpha = f64::from(px[3]) / 255.0;
        let inv = 1.0 - alpha;
        let r = lut[usize::from(px[0])] * alpha + inv;
        let g = lut[usize::from(px[1])] * alpha + inv;
        let b = lut[usize::from(px[2])] * alpha + inv;
        oklab.push(linear_srgb_to_oklab(r, g, b));
    }

    apply_oklab_pipeline(&mut oklab, work_w, work_h, params);

    let mut inner = Vec::with_capacity(oklab.len() * 4);
    for (l, a, b) in oklab {
        let (r, g, b_lin) = oklab_to_gamut_linear_srgb(l, a, b);
        inner.push(linear_to_srgb_u8(r));
        inner.push(linear_to_srgb_u8(g));
        inner.push(linear_to_srgb_u8(b_lin));
        inner.push(255);
    }
    composite_matte(&inner, work_w, work_h, w, h, 4)
}

fn apply_oklab_pipeline(oklab: &mut [(f64, f64, f64)], w: usize, h: usize, params: &ToneParams) {
    apply_auto_contrast_and_contrast(oklab, params.auto_contrast, params.contrast);
    apply_tone_curves(
        oklab,
        params.gamma,
        params.shadow_boost,
        params.highlight_compress,
    );
    apply_skin_safe_vibrance(oklab, params.vibrance);
    if params.sharpen > 1e-6 && w >= 3 && h >= 3 {
        apply_unsharp_mask_l(oklab, w, h, params.sharpen);
    }
}

fn apply_auto_contrast_and_contrast(
    oklab: &mut [(f64, f64, f64)],
    auto_contrast: bool,
    contrast: f64,
) {
    const HIST_BINS: usize = 1024;
    let mut lo = 0.0f64;
    let mut hi = 1.0f64;
    if auto_contrast && !oklab.is_empty() {
        let mut hist = [0u64; HIST_BINS];
        let total = oklab.len() as u64;
        for &(l_ok, _, _) in oklab.iter() {
            let bin = ((l_ok.clamp(0.0, 1.0) * (HIST_BINS - 1) as f64) + 0.5) as usize;
            hist[bin.min(HIST_BINS - 1)] += 1;
        }
        let cut = total / 50; // 2% tail clip on each end
        let mut acc = 0u64;
        let mut low_bin = 0usize;
        for (i, &c) in hist.iter().enumerate() {
            acc += c;
            if acc > cut {
                low_bin = i;
                break;
            }
        }
        acc = 0;
        let mut high_bin = HIST_BINS - 1;
        for (i, &c) in hist.iter().enumerate().rev() {
            acc += c;
            if acc > cut {
                high_bin = i;
                break;
            }
        }
        if high_bin > low_bin {
            lo = low_bin as f64 / (HIST_BINS - 1) as f64;
            hi = high_bin as f64 / (HIST_BINS - 1) as f64;
        }
    }

    let do_stretch = auto_contrast && (hi - lo) > 1e-6 && (lo > 1e-6 || hi < 1.0 - 1e-6);
    let do_contrast = (contrast - 1.0).abs() > f64::EPSILON;
    if !do_stretch && !do_contrast {
        return;
    }

    let span = hi - lo;
    for px in oklab.iter_mut() {
        let mut l = px.0;
        if do_stretch {
            l = ((l - lo) / span).clamp(0.0, 1.0);
        }
        if do_contrast {
            l = ((l - 0.5) * contrast + 0.5).clamp(0.0, 1.0);
        }
        px.0 = l;
    }
}

fn apply_tone_curves(
    oklab: &mut [(f64, f64, f64)],
    gamma: f64,
    shadow_boost: f64,
    highlight_compress: f64,
) {
    let do_gamma = (gamma - 1.0).abs() > 1e-9 && gamma > 0.0;
    let do_shadow = shadow_boost.abs() > 1e-9;
    let do_hi = highlight_compress > 1e-9;
    if !do_gamma && !do_shadow && !do_hi {
        return;
    }
    for px in oklab.iter_mut() {
        let mut l = px.0.clamp(0.0, 1.0);
        if do_gamma {
            l = midtone_gamma_curve(l, gamma);
        }
        if do_shadow {
            l = shadow_boost_curve(l, shadow_boost);
        }
        if do_hi {
            l = highlight_compress_curve(l, highlight_compress);
        }
        px.0 = l;
    }
}

/// Chroma- and hue-aware OKLab vibrance: boosts muted hues while protecting
/// skin tones and already-saturated reds/oranges on Spectra 6 panels.
fn apply_skin_safe_vibrance(oklab: &mut [(f64, f64, f64)], vibrance: f64) {
    if (vibrance - 1.0).abs() <= 1e-6 {
        return;
    }
    if vibrance < 1.0 {
        for px in oklab.iter_mut() {
            px.1 *= vibrance;
            px.2 *= vibrance;
        }
        return;
    }
    let delta = vibrance - 1.0;
    for px in oklab.iter_mut() {
        let a = px.1;
        let b = px.2;
        let chroma = (a * a + b * b).sqrt();
        if chroma < 1e-6 {
            continue;
        }
        let muted = (1.0 - (chroma / 0.28).min(1.0)).powf(0.85);
        // OKLab skin / red-orange hues cluster around atan2(b, a) ≈ 0.65 rad (37°).
        let hue = b.atan2(a);
        let hue_diff = wrap_angle(hue - 0.65);
        let skin_proximity = (-((hue_diff / 0.60).powi(2))).exp();
        let red_chroma_guard = (chroma / 0.18).min(1.0);
        let skin_atten = 1.0 - skin_proximity * (0.45 + 0.45 * red_chroma_guard);

        let scale = 1.0 + delta * (0.20 + 0.80 * muted) * skin_atten.clamp(0.10, 1.0);
        px.1 = a * scale;
        px.2 = b * scale;
    }
}

#[inline]
fn wrap_angle(mut d: f64) -> f64 {
    const PI: f64 = std::f64::consts::PI;
    const TWO_PI: f64 = 2.0 * PI;
    while d > PI {
        d -= TWO_PI;
    }
    while d < -PI {
        d += TWO_PI;
    }
    d
}

/// Separable 5-tap Gaussian unsharp mask `[1, 4, 6, 4, 1] / 16` on OKLab `L`.
fn apply_unsharp_mask_l(oklab: &mut [(f64, f64, f64)], w: usize, h: usize, sharpen: f64) {
    let n = w * h;
    let mut tmp = vec![0.0f64; n];
    let mut blurred = vec![0.0f64; n];

    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let x0 = x.saturating_sub(2);
            let x1 = x.saturating_sub(1);
            let x3 = (x + 1).min(w - 1);
            let x4 = (x + 2).min(w - 1);
            tmp[row + x] = (oklab[row + x0].0
                + 4.0 * oklab[row + x1].0
                + 6.0 * oklab[row + x].0
                + 4.0 * oklab[row + x3].0
                + oklab[row + x4].0)
                * (1.0 / 16.0);
        }
    }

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
        let l = oklab[i].0;
        oklab[i].0 = (l + sharpen * (l - blurred[i])).clamp(0.0, 1.0);
    }
}

fn maybe_shrink_for_matte(
    src: &[u8],
    w: usize,
    h: usize,
    channels: usize,
    matte: usize,
) -> (usize, usize, Vec<u8>) {
    if matte == 0 || w <= 2 || h <= 2 {
        return (w, h, Vec::new());
    }
    let m = matte.min((w - 1) / 2).min((h - 1) / 2);
    let iw = w - 2 * m;
    let ih = h - 2 * m;
    (iw, ih, resize_bilinear(src, w, h, iw, ih, channels))
}

fn composite_matte(
    inner: &[u8],
    work_w: usize,
    work_h: usize,
    w: usize,
    h: usize,
    channels: usize,
) -> Vec<u8> {
    if work_w == w && work_h == h {
        return inner.to_vec();
    }
    let mut out = vec![255u8; w * h * channels];
    let ox = (w - work_w) / 2;
    let oy = (h - work_h) / 2;
    for y in 0..work_h {
        let src_row = y * work_w * channels;
        let dst_row = ((oy + y) * w + ox) * channels;
        out[dst_row..dst_row + work_w * channels]
            .copy_from_slice(&inner[src_row..src_row + work_w * channels]);
    }
    out
}

fn resize_bilinear(
    src: &[u8],
    sw: usize,
    sh: usize,
    dw: usize,
    dh: usize,
    channels: usize,
) -> Vec<u8> {
    let mut dst = vec![255u8; dw * dh * channels];
    let scale_x = sw as f64 / dw as f64;
    let scale_y = sh as f64 / dh as f64;
    for y in 0..dh {
        let fy = ((y as f64 + 0.5) * scale_y - 0.5).clamp(0.0, (sh - 1) as f64);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let ty = fy - y0 as f64;
        for x in 0..dw {
            let fx = ((x as f64 + 0.5) * scale_x - 0.5).clamp(0.0, (sw - 1) as f64);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let tx = fx - x0 as f64;

            let i00 = (y0 * sw + x0) * channels;
            let i10 = (y0 * sw + x1) * channels;
            let i01 = (y1 * sw + x0) * channels;
            let i11 = (y1 * sw + x1) * channels;
            let di = (y * dw + x) * channels;
            for c in 0..channels {
                let top = f64::from(src[i00 + c]) * (1.0 - tx) + f64::from(src[i10 + c]) * tx;
                let bot = f64::from(src[i01 + c]) * (1.0 - tx) + f64::from(src[i11 + c]) * tx;
                let v = top * (1.0 - ty) + bot * ty;
                dst[di + c] = (v + 0.5).clamp(0.0, 255.0) as u8;
            }
        }
    }
    dst
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{dither_rgb, DisplayPalette};
    use od_imaging::ColorScheme;

    #[test]
    fn shadow_boost_and_gamma_pin_endpoints_and_lift_monotonically() {
        for s in [-1.0, -0.5, 0.0, 0.35, 1.0] {
            assert_eq!(shadow_boost_curve(0.0, s), 0.0);
            assert_eq!(shadow_boost_curve(1.0, s), 1.0);
            let mut prev = -1.0;
            for i in 0..=100 {
                let l = i as f64 / 100.0;
                let out = shadow_boost_curve(l, s);
                assert!(out >= prev, "non-monotonic at s={s}, l={l}: {out} < {prev}");
                prev = out;
            }
        }
        // Positive shadow_boost lifts dark shadows; negative deepens them.
        assert!(shadow_boost_curve(0.25, 0.5) > 0.25);
        assert!(shadow_boost_curve(0.25, -0.5) < 0.25);
        // Gamma pins 0 and 1 and lifts midtones monotonically for gamma > 1.
        assert_eq!(midtone_gamma_curve(0.0, 1.4), 0.0);
        assert_eq!(midtone_gamma_curve(1.0, 1.4), 1.0);
        assert!(midtone_gamma_curve(0.35, 1.4) > 0.35);

        // B&W panel dithering with shadow_boost + gamma yields brighter shadow reproduction.
        let dark_rgb = vec![48u8; 16 * 16 * 3];
        let pal = DisplayPalette::builtin(ColorScheme::Mono1Bpp).unwrap();
        let base = dither_rgb(16, 16, &dark_rgb, &pal, &RenderSettings::default()).unwrap();
        let lifted_settings = RenderSettings {
            gamma: 1.35,
            shadow_boost: 0.6,
            ..RenderSettings::default()
        };
        let lifted = dither_rgb(16, 16, &dark_rgb, &pal, &lifted_settings).unwrap();
        let base_white = base.canonical_pixels.iter().filter(|&&p| p == 1).count();
        let lifted_white = lifted.canonical_pixels.iter().filter(|&&p| p == 1).count();
        assert!(
            lifted_white > base_white,
            "B&W shadow lift should increase white dot density ({lifted_white} vs {base_white})"
        );
        assert_ne!(base.fingerprint, lifted.fingerprint);
    }

    #[test]
    fn highlight_compress_pins_endpoints_and_protects_bright_detail() {
        for c in [0.0, 0.25, 0.6, 1.0] {
            assert_eq!(highlight_compress_curve(0.0, c), 0.0);
            assert_eq!(highlight_compress_curve(1.0, c), 1.0);
            let mut prev = -1.0;
            for i in 0..=100 {
                let l = i as f64 / 100.0;
                let out = highlight_compress_curve(l, c);
                assert!(out >= prev, "non-monotonic at c={c}, l={l}");
                prev = out;
            }
        }
        // Compresses bright highlights significantly more than dark shadows.
        let hi_drop = 0.85 - highlight_compress_curve(0.85, 0.8);
        let lo_drop = 0.20 - highlight_compress_curve(0.20, 0.8);
        assert!(hi_drop > lo_drop * 3.0);
    }

    #[test]
    fn vibrance_protects_skin_tones_relative_to_muted_cool_hues() {
        let mut skin = [linear_srgb_to_oklab(0.68, 0.36, 0.22)];
        let mut muted_blue = [linear_srgb_to_oklab(0.22, 0.32, 0.45)];
        let skin_c0 = (skin[0].1.hypot(skin[0].2)).max(1e-9);
        let blue_c0 = (muted_blue[0].1.hypot(muted_blue[0].2)).max(1e-9);

        apply_skin_safe_vibrance(&mut skin, 1.6);
        apply_skin_safe_vibrance(&mut muted_blue, 1.6);

        let skin_gain = skin[0].1.hypot(skin[0].2) / skin_c0;
        let blue_gain = muted_blue[0].1.hypot(muted_blue[0].2) / blue_c0;
        assert!(
            blue_gain > skin_gain,
            "muted cool hue gain ({blue_gain:.3}) should exceed skin-tone gain ({skin_gain:.3})"
        );
    }

    #[test]
    fn sharpen_enhances_step_edge_contrast() {
        let w = 12usize;
        let h = 12usize;
        let mut rgb = Vec::with_capacity(w * h * 3);
        for _y in 0..h {
            for x in 0..w {
                let v = if x < w / 2 { 80 } else { 180 };
                rgb.extend_from_slice(&[v, v, v]);
            }
        }
        let params = ToneParams {
            sharpen: 1.2,
            ..ToneParams::default()
        };
        let out = apply_studio_tone_rgb(w as u16, h as u16, &rgb, &params);
        let left_edge = out[(6 * w + 5) * 3];
        let right_edge = out[(6 * w + 6) * 3];
        assert!(
            left_edge < 80,
            "dark side of edge should darken ({left_edge})"
        );
        assert!(
            right_edge > 180,
            "bright side of edge should brighten ({right_edge})"
        );
    }

    #[test]
    fn matte_px_adds_pure_paper_white_gallery_border() {
        let rgb = vec![30u8; 20 * 20 * 3];
        let params = ToneParams {
            matte_px: 3,
            ..ToneParams::default()
        };
        let out = apply_studio_tone_rgb(20, 20, &rgb, &params);
        assert_eq!(out.len(), rgb.len());
        // Corner and border pixels are pure white [255, 255, 255].
        assert_eq!(&out[0..3], &[255, 255, 255]);
        assert_eq!(
            &out[(19 * 20 + 19) * 3..(19 * 20 + 19) * 3 + 3],
            &[255, 255, 255]
        );
        // Center pixel stays dark.
        let center = &out[(10 * 20 + 10) * 3..(10 * 20 + 10) * 3 + 3];
        assert!(center[0] < 60);
    }

    #[test]
    fn tone_presets_are_deterministic_and_validate_cleanly() {
        let presets = all_tone_presets();
        assert_eq!(presets.len(), 5);
        for preset in [
            StudioTonePreset::Auto,
            StudioTonePreset::Balanced,
            StudioTonePreset::Vivid,
            StudioTonePreset::Portrait,
            StudioTonePreset::CrispBw,
        ] {
            let parsed: StudioTonePreset = preset.id().parse().unwrap();
            assert_eq!(parsed, preset);
            let mut s = RenderSettings::default();
            preset.apply_to(&mut s);
            s.validate()
                .expect("preset must satisfy RenderSettings::validate");
        }
        // Invalid ranges fail closed.
        assert!(RenderSettings {
            gamma: 0.0,
            ..RenderSettings::default()
        }
        .validate()
        .is_err());
        assert!(RenderSettings {
            shadow_boost: 1.5,
            ..RenderSettings::default()
        }
        .validate()
        .is_err());
        assert!(RenderSettings {
            highlight_compress: -0.1,
            ..RenderSettings::default()
        }
        .validate()
        .is_err());
        assert!(RenderSettings {
            sharpen: 2.5,
            ..RenderSettings::default()
        }
        .validate()
        .is_err());

        // Mortal-friendly aliases & scheme recommendations.
        assert_eq!(
            "natural".parse::<StudioTonePreset>().unwrap(),
            StudioTonePreset::Balanced
        );
        assert_eq!(
            "crisp".parse::<StudioTonePreset>().unwrap(),
            StudioTonePreset::CrispBw
        );
        assert_eq!(
            "crisp_mono".parse::<StudioTonePreset>().unwrap(),
            StudioTonePreset::CrispBw
        );
        assert_eq!(
            StudioTonePreset::recommended_for_scheme(ColorScheme::Mono1Bpp),
            StudioTonePreset::CrispBw
        );
        assert_eq!(
            StudioTonePreset::recommended_for_scheme(ColorScheme::Spectra6Nibble),
            StudioTonePreset::Auto
        );
        assert!(StudioTonePreset::CrispBw.is_monochrome_preset());
        assert!(!StudioTonePreset::Vivid.is_monochrome_preset());
    }

    #[test]
    fn presets_improve_spectra6_bwry_and_mono_deterministically_with_preview_parity() {
        use od_imaging::FrameLayout;

        let w = 24u16;
        let h = 24u16;
        // Full-range muted colorful scene: black/white anchor rows + muted chromatic midtones.
        let mut muted_rgb = Vec::with_capacity(usize::from(w) * usize::from(h) * 3);
        for y in 0..h {
            for x in 0..w {
                let px = if y == 0 {
                    [10, 10, 10]
                } else if y == h - 1 {
                    [248, 248, 248]
                } else if x < w / 2 {
                    [85, 115, 145]
                } else {
                    [110, 140, 105]
                };
                muted_rgb.extend_from_slice(&px);
            }
        }

        let palettes = [
            DisplayPalette::builtin_by_name("spectra_7_3_6color_v2").unwrap(),
            DisplayPalette::builtin_by_name("ep397yr_bwry").unwrap(),
            DisplayPalette::builtin_by_name("ideal_mono").unwrap(),
        ];

        for pal in &palettes {
            for preset in [
                StudioTonePreset::Auto,
                StudioTonePreset::Balanced,
                StudioTonePreset::Vivid,
                StudioTonePreset::Portrait,
                StudioTonePreset::CrispBw,
            ] {
                let mut settings = RenderSettings::default();
                preset.apply_to(&mut settings);
                let run1 = dither_rgb(w, h, &muted_rgb, pal, &settings).unwrap();
                let run2 = dither_rgb(w, h, &muted_rgb, pal, &settings).unwrap();
                assert_eq!(
                    run1,
                    run2,
                    "preset {preset} on {} must be deterministic",
                    pal.provenance().id
                );

                // Preview RGB and packed wire bytes both derive from canonical_pixels.
                let lut = pal.canonical_preview_srgb();
                for (px_idx, &canonical) in run1.canonical_pixels.iter().enumerate() {
                    let expected_rgb = lut[usize::from(canonical)];
                    assert_eq!(&run1.preview_rgb[px_idx * 3..px_idx * 3 + 3], &expected_rgb);
                }
                let wire = run1.pack_with_layout(FrameLayout::default()).unwrap();
                assert_eq!(
                    wire.len(),
                    pal.provenance().scheme.required_len(w, h).unwrap()
                );
            }
        }

        // On measured Spectra 6, Vivid should use more chromatic ink (Y/R/B/G) than Balanced on muted scenes.
        let s6 = &palettes[0];
        let mut s_bal = RenderSettings::default();
        StudioTonePreset::Balanced.apply_to(&mut s_bal);
        let mut s_viv = RenderSettings::default();
        StudioTonePreset::Vivid.apply_to(&mut s_viv);
        let r_bal = dither_rgb(w, h, &muted_rgb, s6, &s_bal).unwrap();
        let r_viv = dither_rgb(w, h, &muted_rgb, s6, &s_viv).unwrap();
        let chroma_bal = r_bal.canonical_pixels.iter().filter(|&&p| p >= 2).count();
        let chroma_viv = r_viv.canonical_pixels.iter().filter(|&&p| p >= 2).count();
        assert!(
            chroma_viv >= chroma_bal,
            "Vivid should boost chromatic ink usage on Spectra 6 ({chroma_viv} vs {chroma_bal})"
        );
        assert_ne!(r_bal.fingerprint, r_viv.fingerprint);
    }
}
