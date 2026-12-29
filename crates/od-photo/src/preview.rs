//! Physical e-paper preview simulation (`OD-190`):
//! - Unnormalized paper reflectance & charcoal black floor
//! - Ambient illuminant presets (`Daylight D65`, `Warm Indoor 2700K`, `Bright Room`)
//! - Viewing-distance optical PSF ("1:1 Pixels" vs. "Wall View @ 50cm") in linear light

use std::fmt;
use std::str::FromStr;

use crate::tone::{linear_to_srgb_u8, srgb_u8_to_linear_lut};
use crate::PhotoError;

/// Ambient viewing illuminant preset for physical e-paper preview rendering.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum PreviewIlluminant {
    /// Reference CIE D65 daylight (~42% diffuse paper reflectance).
    #[default]
    DaylightD65,
    /// Warm 2700K indoor incandescent / warm-LED ambient light.
    WarmIndoor2700K,
    /// Bright gallery / sunlit room lighting (elevated diffuse paper reflectance).
    BrightRoom,
}

impl PreviewIlluminant {
    /// Stable `snake_case` identifier for CLI/FFI/prefs serialization.
    pub const fn id(self) -> &'static str {
        match self {
            Self::DaylightD65 => "daylight_d65",
            Self::WarmIndoor2700K => "warm_indoor_2700k",
            Self::BrightRoom => "bright_room",
        }
    }

    /// Linear-light `(black_floor, white_ceil, rgb_gain)` reflectance parameters.
    const fn reflectance_params(self) -> (f64, f64, [f64; 3]) {
        match self {
            // Typical electrophoretic display: ~1.8% charcoal black floor, ~72% sRGB-linear
            // diffuse paper ceiling under D65 (perceived L* ≈ 88 vs glowing OLED L* = 100).
            Self::DaylightD65 => (0.018, 0.72, [1.0, 0.995, 0.98]),
            // 2700K warm indoor ambient shifts paper cast warm (R > G > B).
            Self::WarmIndoor2700K => (0.018, 0.70, [1.0, 0.87, 0.68]),
            // Bright gallery lighting lifts diffuse paper ceiling while keeping charcoal black.
            Self::BrightRoom => (0.020, 0.84, [1.0, 0.995, 0.985]),
        }
    }
}

impl fmt::Display for PreviewIlluminant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

impl FromStr for PreviewIlluminant {
    type Err = PhotoError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "daylight_d65" | "d65" | "daylight" => Ok(Self::DaylightD65),
            "warm_indoor_2700k" | "warm_indoor" | "2700k" => Ok(Self::WarmIndoor2700K),
            "bright_room" | "bright" => Ok(Self::BrightRoom),
            other => Err(PhotoError::InvalidSetting {
                name: "illuminant",
                reason: match other {
                    "" => "must not be empty",
                    _ => "unknown preview illuminant preset",
                },
            }),
        }
    }
}

/// Optical viewing mode for e-paper preview inspection (`OD-190`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum PreviewViewMode {
    /// Raw 1:1 dither dots with zero optical blur.
    #[default]
    Pixels1To1,
    /// Subtle viewing-distance optical PSF (microcapsule + human-eye CSF blur)
    /// matched to panel pixel density (`ppi`) and viewing distance (`distance_cm`).
    WallView { ppi: f32, distance_cm: f32 },
}

impl PreviewViewMode {
    /// Standard wall-mounted viewing mode at 50 cm for a given panel PPI.
    pub const fn wall_view_50cm(ppi: f32) -> Self {
        Self::WallView {
            ppi,
            distance_cm: 50.0,
        }
    }
}

/// Configuration for physical e-paper preview simulation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PhysicalPreviewOptions {
    pub illuminant: PreviewIlluminant,
    pub view_mode: PreviewViewMode,
    /// When `true`, compresses glowing OLED `[0..255]` endpoints into realistic
    /// diffuse paper reflectance and charcoal black floor.
    pub unnormalized_reflectance: bool,
}

impl Default for PhysicalPreviewOptions {
    fn default() -> Self {
        Self {
            illuminant: PreviewIlluminant::DaylightD65,
            view_mode: PreviewViewMode::Pixels1To1,
            unnormalized_reflectance: true,
        }
    }
}

impl PhysicalPreviewOptions {
    /// Validate preview parameters, failing closed on non-finite or non-positive values.
    pub fn validate(&self) -> Result<(), PhotoError> {
        if let PreviewViewMode::WallView { ppi, distance_cm } = self.view_mode {
            if !ppi.is_finite() || ppi <= 0.0 {
                return Err(PhotoError::InvalidSetting {
                    name: "ppi",
                    reason: "must be finite and > 0.0",
                });
            }
            if !distance_cm.is_finite() || distance_cm <= 0.0 {
                return Err(PhotoError::InvalidSetting {
                    name: "distance_cm",
                    reason: "must be finite and > 0.0",
                });
            }
        }
        Ok(())
    }
}

/// Render a physically modeled RGB24 preview from an existing sRGB `preview_rgb` buffer.
pub fn render_physical_preview_rgb(
    width: u16,
    height: u16,
    preview_rgb: &[u8],
    options: &PhysicalPreviewOptions,
) -> Result<Vec<u8>, PhotoError> {
    if width == 0 || height == 0 {
        return Err(PhotoError::ZeroDimension);
    }
    options.validate()?;
    let w = usize::from(width);
    let h = usize::from(height);
    let expected_len = w
        .checked_mul(h)
        .and_then(|n| n.checked_mul(3))
        .ok_or(PhotoError::DimensionOverflow)?;
    if preview_rgb.len() != expected_len {
        return Err(PhotoError::InvalidRgbLength {
            expected: expected_len,
            actual: preview_rgb.len(),
        });
    }

    let lut = srgb_u8_to_linear_lut();
    let (black_floor, white_ceil, gain) = options.illuminant.reflectance_params();
    let span = white_ceil - black_floor;

    let mut linear = Vec::with_capacity(w * h);
    for px in preview_rgb.as_chunks::<3>().0 {
        let mut r = lut[usize::from(px[0])];
        let mut g = lut[usize::from(px[1])];
        let mut b = lut[usize::from(px[2])];
        if options.unnormalized_reflectance {
            r = black_floor + r * span;
            g = black_floor + g * span;
            b = black_floor + b * span;
        }
        linear.push([
            (r * gain[0]).clamp(0.0, 1.0),
            (g * gain[1]).clamp(0.0, 1.0),
            (b * gain[2]).clamp(0.0, 1.0),
        ]);
    }

    if let PreviewViewMode::WallView { ppi, distance_cm } = options.view_mode {
        // Human eye ~1 arcmin (0.000290888 rad) + electrophoretic microcapsule PSF.
        let distance_in = f64::from(distance_cm) / 2.54;
        let sigma_px = (distance_in * f64::from(ppi) * 0.000_35).clamp(0.35, 3.0);
        apply_separable_gaussian_linear(&mut linear, w, h, sigma_px);
    }

    let mut out = Vec::with_capacity(expected_len);
    for [r, g, b] in linear {
        out.push(linear_to_srgb_u8(r));
        out.push(linear_to_srgb_u8(g));
        out.push(linear_to_srgb_u8(b));
    }
    Ok(out)
}

/// Render a physically modeled opaque `RGBA8888` preview from an existing sRGB `preview_rgb` buffer.
pub fn render_physical_preview_rgba(
    width: u16,
    height: u16,
    preview_rgb: &[u8],
    options: &PhysicalPreviewOptions,
) -> Result<Vec<u8>, PhotoError> {
    let rgb = render_physical_preview_rgb(width, height, preview_rgb, options)?;
    let mut rgba = Vec::with_capacity((rgb.len() / 3) * 4);
    for px in rgb.as_chunks::<3>().0 {
        rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
    }
    Ok(rgba)
}

/// Separable normalized Gaussian blur in linear RGB space (energy-preserving).
fn apply_separable_gaussian_linear(buf: &mut [[f64; 3]], w: usize, h: usize, sigma: f64) {
    if w < 2 && h < 2 {
        return;
    }
    let radius = ((sigma * 3.0).ceil() as usize).clamp(1, 9);
    let mut kernel = Vec::with_capacity(radius * 2 + 1);
    let inv_2s2 = 1.0 / (2.0 * sigma * sigma);
    let mut sum = 0.0f64;
    for d in -(radius as isize)..=(radius as isize) {
        let weight = (-((d * d) as f64) * inv_2s2).exp();
        kernel.push(weight);
        sum += weight;
    }
    for k in &mut kernel {
        *k /= sum;
    }

    let mut tmp = vec![[0.0f64; 3]; w * h];
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let mut acc = [0.0f64; 3];
            for (ki, &weight) in kernel.iter().enumerate() {
                let offset = ki as isize - radius as isize;
                let sx = (x as isize + offset).clamp(0, (w - 1) as isize) as usize;
                let px = buf[row + sx];
                acc[0] += px[0] * weight;
                acc[1] += px[1] * weight;
                acc[2] += px[2] * weight;
            }
            tmp[row + x] = acc;
        }
    }

    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let mut acc = [0.0f64; 3];
            for (ki, &weight) in kernel.iter().enumerate() {
                let offset = ki as isize - radius as isize;
                let sy = (y as isize + offset).clamp(0, (h - 1) as isize) as usize;
                let px = tmp[sy * w + x];
                acc[0] += px[0] * weight;
                acc[1] += px[1] * weight;
                acc[2] += px[2] * weight;
            }
            buf[row + x] = acc;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unnormalized_reflectance_and_illuminants_behave_physically() {
        let white_black = [255u8, 255, 255, 0, 0, 0];
        let d65 =
            render_physical_preview_rgb(2, 1, &white_black, &PhysicalPreviewOptions::default())
                .unwrap();
        // Paper white is noticeably below glowing OLED 255; charcoal black is above 0.
        assert!(d65[0] < 245 && d65[0] > 200, "paper white={:?}", &d65[0..3]);
        assert!(
            d65[3] > 20 && d65[3] < 60,
            "charcoal black={:?}",
            &d65[3..6]
        );

        let warm = render_physical_preview_rgb(
            2,
            1,
            &white_black,
            &PhysicalPreviewOptions {
                illuminant: PreviewIlluminant::WarmIndoor2700K,
                ..PhysicalPreviewOptions::default()
            },
        )
        .unwrap();
        assert!(
            warm[0] > warm[1] && warm[1] > warm[2],
            "2700K warm indoor should shift white warmer: {:?}",
            &warm[0..3]
        );

        let bright = render_physical_preview_rgb(
            2,
            1,
            &white_black,
            &PhysicalPreviewOptions {
                illuminant: PreviewIlluminant::BrightRoom,
                ..PhysicalPreviewOptions::default()
            },
        )
        .unwrap();
        assert!(
            bright[0] > d65[0],
            "bright room white ({}) should exceed D65 ({})",
            bright[0],
            d65[0]
        );
    }

    #[test]
    fn wall_view_psf_blends_checkerboard_dither_in_linear_light() {
        let w = 16usize;
        let h = 16usize;
        let mut checker = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                let v = if (x ^ y) & 1 == 0 { 0 } else { 255 };
                checker.extend_from_slice(&[v, v, v]);
            }
        }
        let raw = render_physical_preview_rgb(
            w as u16,
            h as u16,
            &checker,
            &PhysicalPreviewOptions {
                view_mode: PreviewViewMode::Pixels1To1,
                ..PhysicalPreviewOptions::default()
            },
        )
        .unwrap();
        let wall = render_physical_preview_rgb(
            w as u16,
            h as u16,
            &checker,
            &PhysicalPreviewOptions {
                view_mode: PreviewViewMode::wall_view_50cm(150.0),
                ..PhysicalPreviewOptions::default()
            },
        )
        .unwrap();

        let center_a = (8 * w + 8) * 3;
        let center_b = (8 * w + 9) * 3;
        let raw_diff = (i32::from(raw[center_a]) - i32::from(raw[center_b])).abs();
        let wall_diff = (i32::from(wall[center_a]) - i32::from(wall[center_b])).abs();
        assert!(
            wall_diff < raw_diff / 4,
            "wall view should optically blend adjacent dither dots ({wall_diff} vs {raw_diff})"
        );
    }

    #[test]
    fn illuminant_parsing_and_validation_fail_closed() {
        assert_eq!(
            "daylight_d65".parse::<PreviewIlluminant>().unwrap(),
            PreviewIlluminant::DaylightD65
        );
        assert_eq!(
            "warm_indoor_2700k".parse::<PreviewIlluminant>().unwrap(),
            PreviewIlluminant::WarmIndoor2700K
        );
        assert_eq!(
            "bright_room".parse::<PreviewIlluminant>().unwrap(),
            PreviewIlluminant::BrightRoom
        );
        assert!("unknown".parse::<PreviewIlluminant>().is_err());

        assert!(PhysicalPreviewOptions {
            view_mode: PreviewViewMode::WallView {
                ppi: 0.0,
                distance_cm: 50.0
            },
            ..PhysicalPreviewOptions::default()
        }
        .validate()
        .is_err());
        assert!(PhysicalPreviewOptions {
            view_mode: PreviewViewMode::WallView {
                ppi: 150.0,
                distance_cm: -10.0
            },
            ..PhysicalPreviewOptions::default()
        }
        .validate()
        .is_err());
        assert!(PhysicalPreviewOptions {
            view_mode: PreviewViewMode::WallView {
                ppi: f32::NAN,
                distance_cm: 50.0
            },
            ..PhysicalPreviewOptions::default()
        }
        .validate()
        .is_err());
    }
}
