//! Smart saliency framing, arbitrary radial rotation, flip H/V, and exact-size
//! panel cropping (`OD-56`).
//!
//! All geometry transforms run on RGB24 pixels before canonical palette
//! conversion (`dither_rgb`) so the exact same cropped pixels feed both the
//! live Studio preview and the wire-packed e-paper upload.

use sha2::{Digest, Sha256};

use crate::{
    dither_rgb, DisplayPalette, FitMode, NormalizedImage, PhotoError, RenderResult, RenderSettings,
    Rotation,
};

/// Maximum dimension of the downsampled analysis grid used for saliency scoring.
const SALIENCY_GRID_MAX: u32 = 64;

/// Normalized crop rectangle in `[0.0, 1.0]` source coordinates after rotation
/// and flips have been applied.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CropRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl CropRect {
    /// Full-frame normalized rectangle `(0, 0, 1, 1)`.
    pub const FULL: Self = Self {
        x: 0.0,
        y: 0.0,
        width: 1.0,
        height: 1.0,
    };

    /// Validate that all fields are finite and represent a non-empty sub-rect
    /// within `[0.0, 1.0]`.
    pub fn validate(&self) -> Result<(), PhotoError> {
        if !self.x.is_finite()
            || !self.y.is_finite()
            || !self.width.is_finite()
            || !self.height.is_finite()
        {
            return Err(PhotoError::InvalidSetting {
                name: "crop_rect",
                reason: "crop coordinates must be finite",
            });
        }
        if self.width <= 0.0 || self.height <= 0.0 {
            return Err(PhotoError::InvalidSetting {
                name: "crop_rect",
                reason: "crop width and height must be positive",
            });
        }
        if self.x < 0.0
            || self.y < 0.0
            || self.x + self.width > 1.000_001
            || self.y + self.height > 1.000_001
        {
            return Err(PhotoError::InvalidSetting {
                name: "crop_rect",
                reason: "crop rectangle must lie within [0.0, 1.0]",
            });
        }
        Ok(())
    }

    /// Clamp an arbitrary finite crop rectangle into `[0.0, 1.0]` with a
    /// minimum normalized extent of `min_extent`.
    pub fn clamped(self, min_extent: f64) -> Self {
        let min_e = min_extent.clamp(1e-4, 1.0);
        let w = if self.width.is_finite() {
            self.width.clamp(min_e, 1.0)
        } else {
            1.0
        };
        let h = if self.height.is_finite() {
            self.height.clamp(min_e, 1.0)
        } else {
            1.0
        };
        let x = if self.x.is_finite() {
            self.x.clamp(0.0, (1.0 - w).max(0.0))
        } else {
            0.0
        };
        let y = if self.y.is_finite() {
            self.y.clamp(0.0, (1.0 - h).max(0.0))
        } else {
            0.0
        };
        Self {
            x,
            y,
            width: w,
            height: h,
        }
    }

    /// Convert this normalized rectangle into exact non-empty pixel bounds
    /// `(x, y, w, h)` inside a `src_w × src_h` image.
    pub fn to_pixel_bounds(self, src_w: u32, src_h: u32) -> (u32, u32, u32, u32) {
        let clamped = self.clamped(1.0 / (src_w.max(src_h).max(1) as f64));
        let x = ((clamped.x * src_w as f64).floor() as u32).min(src_w.saturating_sub(1));
        let y = ((clamped.y * src_h as f64).floor() as u32).min(src_h.saturating_sub(1));
        let w = ((clamped.width * src_w as f64).round() as u32)
            .clamp(1, src_w.saturating_sub(x).max(1));
        let h = ((clamped.height * src_h as f64).round() as u32)
            .clamp(1, src_h.saturating_sub(y).max(1));
        (x, y, w, h)
    }
}

/// Aspect-ratio preset for the Studio crop bar (`Panel`, `4:3`, `16:9`, `1:1`, `Free`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum AspectPreset {
    /// Lock to the active panel's exact pixel aspect ratio (`target_width / target_height`).
    #[default]
    Panel,
    Ratio4x3,
    Ratio16x9,
    Ratio1x1,
    Free,
}

impl AspectPreset {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Panel => "panel",
            Self::Ratio4x3 => "4:3",
            Self::Ratio16x9 => "16:9",
            Self::Ratio1x1 => "1:1",
            Self::Free => "free",
        }
    }

    /// Resolve the effective aspect ratio `(width / height)` for a target panel,
    /// or `None` when unlocked (`Free`).
    pub fn target_ratio(self, target_width: u16, target_height: u16) -> Option<f64> {
        match self {
            Self::Panel => {
                if target_width == 0 || target_height == 0 {
                    None
                } else {
                    Some(f64::from(target_width) / f64::from(target_height))
                }
            }
            Self::Ratio4x3 => Some(4.0 / 3.0),
            Self::Ratio16x9 => Some(16.0 / 9.0),
            Self::Ratio1x1 => Some(1.0),
            Self::Free => None,
        }
    }
}

/// Saliency analysis result identifying the focal subject center and suggested
/// aspect-matched crop rectangle in normalized `[0.0, 1.0]` coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SaliencyFocus {
    pub center_x: f64,
    pub center_y: f64,
    pub suggested_crop: CropRect,
    pub score: f64,
}

/// Full smart-crop and framing transform applied before canonical palette
/// conversion (`OD-56`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SmartCropTransform {
    /// Fixed 90-degree panel mounting rotation.
    pub device_rotation: Rotation,
    /// Arbitrary user radial rotation in degrees (`-180.0..=180.0`, clockwise).
    pub user_rotation_deg: f64,
    /// Horizontal mirror applied before radial rotation.
    pub flip_horizontal: bool,
    /// Vertical mirror applied before radial rotation.
    pub flip_vertical: bool,
    /// Cover, Contain, or Stretch fit policy.
    pub fit: FitMode,
    /// Aspect preset used when computing automatic crop bounds.
    pub aspect: AspectPreset,
    /// Optional user-adjusted normalized crop rectangle. When `None` and
    /// `saliency_framing` is `true` in `Cover` mode, saliency framing computes
    /// the optimal subject-centered crop automatically.
    pub manual_crop: Option<CropRect>,
    /// Enable automatic visual saliency framing when `manual_crop` is `None`.
    pub saliency_framing: bool,
    /// Background color used for alpha compositing, rotation corners, and letterbox margins.
    pub background_rgb: [u8; 3],
}

impl Default for SmartCropTransform {
    fn default() -> Self {
        Self {
            device_rotation: Rotation::Deg0,
            user_rotation_deg: 0.0,
            flip_horizontal: false,
            flip_vertical: false,
            fit: FitMode::Cover,
            aspect: AspectPreset::Panel,
            manual_crop: None,
            saliency_framing: true,
            background_rgb: [255, 255, 255],
        }
    }
}

impl SmartCropTransform {
    /// Validate finite rotation bounds and optional manual crop rectangle.
    pub fn validate(&self) -> Result<(), PhotoError> {
        if !self.user_rotation_deg.is_finite()
            || !(-180.0..=180.0).contains(&self.user_rotation_deg)
        {
            return Err(PhotoError::InvalidSetting {
                name: "user_rotation_deg",
                reason: "must be finite and within -180.0..=180.0 degrees",
            });
        }
        if let Some(rect) = self.manual_crop {
            rect.validate()?;
        }
        Ok(())
    }
}

/// Analyze an RGB24 image for visual saliency (edge gradient energy + local
/// contrast + gentle center bias) and return the highest-saliency crop window
/// matching `target_width / target_height`.
pub fn analyze_saliency_rgb(
    src_width: u32,
    src_height: u32,
    rgb: &[u8],
    target_width: u16,
    target_height: u16,
) -> Result<SaliencyFocus, PhotoError> {
    if target_width == 0 || target_height == 0 {
        return Err(PhotoError::ZeroDimension);
    }
    let target_ratio = f64::from(target_width) / f64::from(target_height);
    analyze_saliency_ratio_rgb(src_width, src_height, rgb, target_ratio)
}

/// Analyze an RGB24 image for visual saliency and return the highest-saliency
/// crop window matching an arbitrary positive finite `target_ratio` (`width / height`).
pub fn analyze_saliency_ratio_rgb(
    src_width: u32,
    src_height: u32,
    rgb: &[u8],
    target_ratio: f64,
) -> Result<SaliencyFocus, PhotoError> {
    if src_width == 0 || src_height == 0 {
        return Err(PhotoError::ZeroDimension);
    }
    if !target_ratio.is_finite() || target_ratio <= 0.0 {
        return Err(PhotoError::InvalidSetting {
            name: "target_ratio",
            reason: "must be finite and positive",
        });
    }
    let expected = (src_width as usize)
        .checked_mul(src_height as usize)
        .and_then(|n| n.checked_mul(3))
        .ok_or(PhotoError::DimensionOverflow)?;
    if rgb.len() != expected {
        return Err(PhotoError::InvalidRgbLength {
            expected,
            actual: rgb.len(),
        });
    }

    let (norm_crop_w, norm_crop_h) = cover_crop_fraction(src_width, src_height, target_ratio);

    // Downsample to a compact analysis grid (<= 64x64) for fast O(1) memory and
    // sub-millisecond scoring even on 12MP+ photos.
    let scale = (SALIENCY_GRID_MAX as f64 / src_width.max(src_height) as f64).min(1.0);
    let gw = ((src_width as f64 * scale).round() as u32).clamp(1, SALIENCY_GRID_MAX) as usize;
    let gh = ((src_height as f64 * scale).round() as u32).clamp(1, SALIENCY_GRID_MAX) as usize;

    let mut luma = vec![0.0_f64; gw * gh];
    let mut chroma = vec![0.0_f64; gw * gh];
    let mut mean_luma = 0.0_f64;

    for gy in 0..gh {
        let sy = ((gy as f64 + 0.5) * src_height as f64 / gh as f64)
            .floor()
            .clamp(0.0, (src_height - 1) as f64) as usize;
        for gx in 0..gw {
            let sx = ((gx as f64 + 0.5) * src_width as f64 / gw as f64)
                .floor()
                .clamp(0.0, (src_width - 1) as f64) as usize;
            let idx = (sy * src_width as usize + sx) * 3;
            let r = f64::from(rgb[idx]) / 255.0;
            let g = f64::from(rgb[idx + 1]) / 255.0;
            let b = f64::from(rgb[idx + 2]) / 255.0;
            let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            let max_c = r.max(g).max(b);
            let min_c = r.min(g).min(b);
            let sat = max_c - min_c;
            luma[gy * gw + gx] = y;
            chroma[gy * gw + gx] = sat;
            mean_luma += y;
        }
    }
    mean_luma /= (gw * gh) as f64;

    // Combine Sobel edge magnitude, luminance contrast from scene mean, chroma
    // vividness, and a subtle center prior so flat images stay centered.
    let mut energy = vec![0.0_f64; gw * gh];
    let sample_luma = |x: isize, y: isize| -> f64 {
        let cx = x.clamp(0, gw as isize - 1) as usize;
        let cy = y.clamp(0, gh as isize - 1) as usize;
        luma[cy * gw + cx]
    };

    let mut total_energy = 0.0_f64;
    let mut weighted_x = 0.0_f64;
    let mut weighted_y = 0.0_f64;

    for gy in 0..gh {
        for gx in 0..gw {
            let ix = gx as isize;
            let iy = gy as isize;
            let gx_val = -sample_luma(ix - 1, iy - 1) + sample_luma(ix + 1, iy - 1)
                - 2.0 * sample_luma(ix - 1, iy)
                + 2.0 * sample_luma(ix + 1, iy)
                - sample_luma(ix - 1, iy + 1)
                + sample_luma(ix + 1, iy + 1);
            let gy_val = -sample_luma(ix - 1, iy - 1)
                - 2.0 * sample_luma(ix, iy - 1)
                - sample_luma(ix + 1, iy - 1)
                + sample_luma(ix - 1, iy + 1)
                + 2.0 * sample_luma(ix, iy + 1)
                + sample_luma(ix + 1, iy + 1);
            let grad = (gx_val * gx_val + gy_val * gy_val).sqrt();
            let contrast = (luma[gy * gw + gx] - mean_luma).abs();
            let sat = chroma[gy * gw + gx];

            let nx = (gx as f64 + 0.5) / gw as f64;
            let ny = (gy as f64 + 0.5) / gh as f64;
            let dx = nx - 0.5;
            let dy = ny - 0.5;
            let center_prior = 0.05 * (1.0 - (dx * dx + dy * dy).sqrt().min(1.0));

            let e = 0.55 * grad + 0.30 * contrast + 0.15 * sat + center_prior;
            energy[gy * gw + gx] = e;
            total_energy += e;
            weighted_x += nx * e;
            weighted_y += ny * e;
        }
    }

    // Build summed-area table (integral image) over the saliency grid to find
    // the exact globally optimal window of size (win_w, win_h).
    let win_w = ((norm_crop_w * gw as f64).round() as usize).clamp(1, gw);
    let win_h = ((norm_crop_h * gh as f64).round() as usize).clamp(1, gh);
    let stride = gw + 1;
    let mut sat_tbl = vec![0.0_f64; (gh + 1) * stride];
    for y in 0..gh {
        let mut row_sum = 0.0;
        for x in 0..gw {
            row_sum += energy[y * gw + x];
            sat_tbl[(y + 1) * stride + (x + 1)] = sat_tbl[y * stride + (x + 1)] + row_sum;
        }
    }

    let mut best_x = (gw - win_w) / 2;
    let mut best_y = (gh - win_h) / 2;
    let mut best_score = -1.0_f64;

    for y0 in 0..=(gh - win_h) {
        let y1 = y0 + win_h;
        for x0 in 0..=(gw - win_w) {
            let x1 = x0 + win_w;
            let sum =
                sat_tbl[y1 * stride + x1] - sat_tbl[y0 * stride + x1] - sat_tbl[y1 * stride + x0]
                    + sat_tbl[y0 * stride + x0];
            if sum > best_score + 1e-12 {
                best_score = sum;
                best_x = x0;
                best_y = y0;
            }
        }
    }

    let crop_x = if gw == win_w {
        0.0
    } else {
        (best_x as f64 / (gw - win_w) as f64) * (1.0 - norm_crop_w)
    };
    let crop_y = if gh == win_h {
        0.0
    } else {
        (best_y as f64 / (gh - win_h) as f64) * (1.0 - norm_crop_h)
    };

    let suggested_crop = CropRect {
        x: crop_x.clamp(0.0, (1.0 - norm_crop_w).max(0.0)),
        y: crop_y.clamp(0.0, (1.0 - norm_crop_h).max(0.0)),
        width: norm_crop_w,
        height: norm_crop_h,
    };

    let (center_x, center_y) = if total_energy > 1e-12 {
        (
            (weighted_x / total_energy).clamp(0.0, 1.0),
            (weighted_y / total_energy).clamp(0.0, 1.0),
        )
    } else {
        (0.5, 0.5)
    };

    Ok(SaliencyFocus {
        center_x,
        center_y,
        suggested_crop,
        score: best_score.max(0.0),
    })
}

/// Apply device rotation, flip H/V, arbitrary radial rotation (`-180..+180`),
/// saliency or manual crop, and exact-size panel resampling to RGB24 pixels.
///
/// The returned [`NormalizedImage`] is guaranteed to have exact dimensions
/// `target_width × target_height` (`rgb.len() == target_width * target_height * 3`).
pub fn smart_crop_rgb(
    src_width: u32,
    src_height: u32,
    rgb: &[u8],
    target_width: u16,
    target_height: u16,
    transform: &SmartCropTransform,
) -> Result<NormalizedImage, PhotoError> {
    if src_width == 0 || src_height == 0 || target_width == 0 || target_height == 0 {
        return Err(PhotoError::ZeroDimension);
    }
    transform.validate()?;
    let expected = (src_width as usize)
        .checked_mul(src_height as usize)
        .and_then(|n| n.checked_mul(3))
        .ok_or(PhotoError::DimensionOverflow)?;
    if rgb.len() != expected {
        return Err(PhotoError::InvalidRgbLength {
            expected,
            actual: rgb.len(),
        });
    }

    // 1. Device 90-degree rotation.
    let (mut cur_w, mut cur_h, mut buf) =
        rotate_90_steps(src_width, src_height, rgb, transform.device_rotation);

    // 2. Flip horizontal / vertical.
    if transform.flip_horizontal || transform.flip_vertical {
        buf = flip_rgb(
            cur_w,
            cur_h,
            &buf,
            transform.flip_horizontal,
            transform.flip_vertical,
        );
    }

    // 3. Arbitrary radial user rotation (-180..+180 deg clockwise).
    if transform.user_rotation_deg.abs() > 1e-6 {
        let (rw, rh, rbuf) = rotate_arbitrary_rgb(
            cur_w,
            cur_h,
            &buf,
            transform.user_rotation_deg,
            transform.background_rgb,
        );
        cur_w = rw;
        cur_h = rh;
        buf = rbuf;
    }

    // 4. Determine crop window and fit to exact panel dimensions.
    let dst_w = u32::from(target_width);
    let dst_h = u32::from(target_height);

    let fitted = if let Some(manual) = transform.manual_crop {
        let (cx, cy, cw, ch) = manual.to_pixel_bounds(cur_w, cur_h);
        let cropped = extract_subrect_rgb(cur_w, &buf, cx, cy, cw, ch);
        fit_rgb_to_exact_panel(
            cw,
            ch,
            &cropped,
            dst_w,
            dst_h,
            match transform.fit {
                FitMode::Contain => FitMode::Contain,
                FitMode::Cover | FitMode::Stretch => FitMode::Stretch,
            },
            transform.background_rgb,
        )
    } else {
        match transform.fit {
            FitMode::Cover => {
                let target_ratio = transform
                    .aspect
                    .target_ratio(target_width, target_height)
                    .unwrap_or_else(|| f64::from(target_width) / f64::from(target_height));
                let crop_rect = if transform.saliency_framing {
                    // Use saliency analysis with effective aspect ratio.
                    let (eff_w, eff_h) =
                        ratio_to_u16_pair(target_ratio, target_width, target_height);
                    analyze_saliency_rgb(cur_w, cur_h, &buf, eff_w, eff_h)?.suggested_crop
                } else {
                    let (fw, fh) = cover_crop_fraction(cur_w, cur_h, target_ratio);
                    CropRect {
                        x: (1.0 - fw) * 0.5,
                        y: (1.0 - fh) * 0.5,
                        width: fw,
                        height: fh,
                    }
                };
                let (cx, cy, cw, ch) = crop_rect.to_pixel_bounds(cur_w, cur_h);
                let cropped = extract_subrect_rgb(cur_w, &buf, cx, cy, cw, ch);
                resize_rgb_bilinear(cw, ch, &cropped, dst_w, dst_h)
            }
            FitMode::Contain => fit_rgb_to_exact_panel(
                cur_w,
                cur_h,
                &buf,
                dst_w,
                dst_h,
                FitMode::Contain,
                transform.background_rgb,
            ),
            FitMode::Stretch => resize_rgb_bilinear(cur_w, cur_h, &buf, dst_w, dst_h),
        }
    };

    let sha256 = Sha256::digest(&fitted).into();
    Ok(NormalizedImage {
        width: target_width,
        height: target_height,
        rgb: fitted,
        sha256,
    })
}

/// Apply [`smart_crop_rgb`] and immediately dither the exact cropped pixels
/// through [`dither_rgb`], ensuring preview and wire upload derive from the
/// identical cropped RGB24 frame.
#[allow(clippy::too_many_arguments)]
pub fn smart_crop_and_dither_rgb(
    src_width: u32,
    src_height: u32,
    rgb: &[u8],
    target_width: u16,
    target_height: u16,
    transform: &SmartCropTransform,
    palette: &DisplayPalette,
    settings: &RenderSettings,
) -> Result<(NormalizedImage, RenderResult), PhotoError> {
    let norm = smart_crop_rgb(
        src_width,
        src_height,
        rgb,
        target_width,
        target_height,
        transform,
    )?;
    let rendered = dither_rgb(target_width, target_height, &norm.rgb, palette, settings)?;
    Ok((norm, rendered))
}

/// Decode encoded image bytes (`PNG`, `JPEG`, `BMP`, `WebP`) under bounded
/// limits, apply EXIF orientation metadata and alpha compositing, then run
/// [`smart_crop_rgb`] to exact panel pixel dimensions.
#[cfg(feature = "decode")]
pub fn decode_and_smart_crop_bytes(
    bytes: &[u8],
    target_width: u16,
    target_height: u16,
    transform: &SmartCropTransform,
    limits: crate::DecodeLimits,
) -> Result<NormalizedImage, PhotoError> {
    transform.validate()?;
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| PhotoError::ImageDecode {
            path: "<memory>".to_owned(),
            reason: e.to_string(),
        })?;
    reader.limits(crate::build_image_limits(limits));
    let dyn_img = crate::decode_oriented_image(reader, "<memory>")?;
    let rgba = dyn_img.to_rgba8();
    let rgb_img = crate::composite_rgba_over_background(&rgba, transform.background_rgb);
    let (w, h) = rgb_img.dimensions();
    smart_crop_rgb(
        w,
        h,
        rgb_img.as_raw(),
        target_width,
        target_height,
        transform,
    )
}

/// Decode encoded image bytes with EXIF orientation, apply [`SmartCropTransform`]
/// (saliency/manual crop, flip H/V, radial rotation, exact panel resize), and
/// dither into canonical palette pixels.
#[cfg(feature = "decode")]
pub fn dither_smart_crop_bytes(
    bytes: &[u8],
    target_width: u16,
    target_height: u16,
    transform: &SmartCropTransform,
    limits: crate::DecodeLimits,
    palette: &DisplayPalette,
    settings: &RenderSettings,
) -> Result<(NormalizedImage, RenderResult), PhotoError> {
    let norm = decode_and_smart_crop_bytes(bytes, target_width, target_height, transform, limits)?;
    let rendered = dither_rgb(target_width, target_height, &norm.rgb, palette, settings)?;
    Ok((norm, rendered))
}

/// Apply clockwise `rotation` and unscaled 1:1 center-crop (or centered `background_rgb`
/// padding when the source dimension is smaller than target), matching `py-opendisplay`
/// `FitMode.CROP`.
pub fn center_crop_or_pad_rgb(
    src_width: u32,
    src_height: u32,
    rgb: &[u8],
    target_width: u16,
    target_height: u16,
    rotation: Rotation,
    background_rgb: [u8; 3],
) -> Result<NormalizedImage, PhotoError> {
    if src_width == 0 || src_height == 0 || target_width == 0 || target_height == 0 {
        return Err(PhotoError::ZeroDimension);
    }
    let expected = (src_width as usize)
        .checked_mul(src_height as usize)
        .and_then(|px| px.checked_mul(3))
        .ok_or(PhotoError::DimensionOverflow)?;
    if rgb.len() != expected {
        return Err(PhotoError::InvalidRgbLength {
            expected,
            actual: rgb.len(),
        });
    }
    let (sw, sh, rotated) = rotate_90_steps(src_width, src_height, rgb, rotation);
    let tw = u32::from(target_width);
    let th = u32::from(target_height);
    let crop_w = sw.min(tw);
    let crop_h = sh.min(th);
    let left = (sw - crop_w) / 2;
    let top = (sh - crop_h) / 2;
    let cropped = extract_subrect_rgb(sw, &rotated, left, top, crop_w, crop_h);

    let out = if crop_w == tw && crop_h == th {
        cropped
    } else {
        let mut canvas = Vec::with_capacity((tw as usize) * (th as usize) * 3);
        for _ in 0..((tw as usize) * (th as usize)) {
            canvas.extend_from_slice(&background_rgb);
        }
        let paste_x = (tw - crop_w) / 2;
        let paste_y = (th - crop_h) / 2;
        let row_bytes = (crop_w as usize) * 3;
        for y in 0..crop_h {
            let src_start = (y as usize) * row_bytes;
            let dst_start = (((paste_y + y) * tw + paste_x) * 3) as usize;
            canvas[dst_start..dst_start + row_bytes]
                .copy_from_slice(&cropped[src_start..src_start + row_bytes]);
        }
        canvas
    };
    let sha256 = Sha256::digest(&out).into();
    Ok(NormalizedImage {
        width: target_width,
        height: target_height,
        rgb: out,
        sha256,
    })
}

/// Decode encoded image bytes (`PNG`, `JPEG`, `BMP`, `WebP`) under explicit bounds,
/// composite alpha over `background_rgb`, rotate by `device_rotation + user_rotation`,
/// and apply unscaled 1:1 center-crop / background padding (`py-opendisplay` `FitMode.CROP`).
#[cfg(feature = "decode")]
pub fn decode_and_center_crop_bytes(
    bytes: &[u8],
    target_width: u16,
    target_height: u16,
    device_rotation: Rotation,
    user_rotation: Rotation,
    background_rgb: [u8; 3],
    limits: crate::DecodeLimits,
) -> Result<NormalizedImage, PhotoError> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| PhotoError::ImageDecode {
            path: "<memory>".to_owned(),
            reason: e.to_string(),
        })?;
    reader.limits(crate::build_image_limits(limits));
    let dyn_img = crate::decode_oriented_image(reader, "<memory>")?;
    let rgba = dyn_img.to_rgba8();
    let rgb_img = crate::composite_rgba_over_background(&rgba, background_rgb);
    let (w, h) = rgb_img.dimensions();
    center_crop_or_pad_rgb(
        w,
        h,
        rgb_img.as_raw(),
        target_width,
        target_height,
        device_rotation.combine(user_rotation),
        background_rgb,
    )
}

/// Apply EXIF orientation (`1..=8`) to RGB24 pixels.
pub fn apply_exif_orientation_rgb(
    src_width: u32,
    src_height: u32,
    rgb: &[u8],
    exif_orientation: u8,
) -> Result<(u32, u32, Vec<u8>), PhotoError> {
    if src_width == 0 || src_height == 0 {
        return Err(PhotoError::ZeroDimension);
    }
    let expected = (src_width as usize)
        .checked_mul(src_height as usize)
        .and_then(|n| n.checked_mul(3))
        .ok_or(PhotoError::DimensionOverflow)?;
    if rgb.len() != expected {
        return Err(PhotoError::InvalidRgbLength {
            expected,
            actual: rgb.len(),
        });
    }
    Ok(match exif_orientation {
        2 => (
            src_width,
            src_height,
            flip_rgb(src_width, src_height, rgb, true, false),
        ),
        3 => rotate_90_steps(src_width, src_height, rgb, Rotation::Deg180),
        4 => (
            src_width,
            src_height,
            flip_rgb(src_width, src_height, rgb, false, true),
        ),
        5 => {
            let (rw, rh, rbuf) = rotate_90_steps(src_width, src_height, rgb, Rotation::Deg90);
            (rw, rh, flip_rgb(rw, rh, &rbuf, true, false))
        }
        6 => rotate_90_steps(src_width, src_height, rgb, Rotation::Deg90),
        7 => {
            let (rw, rh, rbuf) = rotate_90_steps(src_width, src_height, rgb, Rotation::Deg270);
            (rw, rh, flip_rgb(rw, rh, &rbuf, true, false))
        }
        8 => rotate_90_steps(src_width, src_height, rgb, Rotation::Deg270),
        _ => (src_width, src_height, rgb.to_vec()),
    })
}

/// Apply EXIF orientation (`1..=8`), device 90-degree rotation, flip H/V, and
/// arbitrary radial user rotation (`-180.0..=180.0` deg CW) to RGB24 pixels,
/// producing the oriented source canvas on which normalized [`CropRect`] values
/// operate (`OD-56`).
#[allow(clippy::too_many_arguments)]
pub fn prepare_oriented_rgb(
    src_width: u32,
    src_height: u32,
    rgb: &[u8],
    exif_orientation: u8,
    device_rotation: Rotation,
    flip_horizontal: bool,
    flip_vertical: bool,
    user_rotation_deg: f64,
    background_rgb: [u8; 3],
) -> Result<(u32, u32, Vec<u8>), PhotoError> {
    if !user_rotation_deg.is_finite() || !(-180.0..=180.0).contains(&user_rotation_deg) {
        return Err(PhotoError::InvalidSetting {
            name: "user_rotation_deg",
            reason: "must be finite and within -180.0..=180.0 degrees",
        });
    }
    let (mut cur_w, mut cur_h, mut buf) =
        apply_exif_orientation_rgb(src_width, src_height, rgb, exif_orientation)?;

    if device_rotation != Rotation::Deg0 {
        let (rw, rh, rbuf) = rotate_90_steps(cur_w, cur_h, &buf, device_rotation);
        cur_w = rw;
        cur_h = rh;
        buf = rbuf;
    }

    if flip_horizontal || flip_vertical {
        buf = flip_rgb(cur_w, cur_h, &buf, flip_horizontal, flip_vertical);
    }

    if user_rotation_deg.abs() > 1e-6 {
        let (rw, rh, rbuf) =
            rotate_arbitrary_rgb(cur_w, cur_h, &buf, user_rotation_deg, background_rgb);
        cur_w = rw;
        cur_h = rh;
        buf = rbuf;
    }

    Ok((cur_w, cur_h, buf))
}

/// Compute the Cover-mode normalized crop width/height fraction `(w, h)` in
/// `(0.0, 1.0]` for a `src_w × src_h` source targeting `target_ratio` (`w / h`).
pub fn cover_crop_fraction(src_w: u32, src_h: u32, target_ratio: f64) -> (f64, f64) {
    if src_w == 0 || src_h == 0 || !target_ratio.is_finite() || target_ratio <= 0.0 {
        return (1.0, 1.0);
    }
    let src_ratio = src_w as f64 / src_h as f64;
    if src_ratio > target_ratio {
        ((target_ratio / src_ratio).clamp(1e-4, 1.0), 1.0)
    } else {
        (1.0, (src_ratio / target_ratio).clamp(1e-4, 1.0))
    }
}

fn ratio_to_u16_pair(ratio: f64, fallback_w: u16, fallback_h: u16) -> (u16, u16) {
    if !ratio.is_finite() || ratio <= 0.0 {
        return (fallback_w.max(1), fallback_h.max(1));
    }
    if ratio >= 1.0 {
        let w = (ratio * 1000.0).round().clamp(1.0, f64::from(u16::MAX)) as u16;
        (w, 1000)
    } else {
        let h = (1000.0 / ratio).round().clamp(1.0, f64::from(u16::MAX)) as u16;
        (1000, h)
    }
}

fn rotate_90_steps(w: u32, h: u32, rgb: &[u8], rot: Rotation) -> (u32, u32, Vec<u8>) {
    match rot {
        Rotation::Deg0 => (w, h, rgb.to_vec()),
        Rotation::Deg90 => {
            let (nw, nh) = (h, w);
            let mut out = vec![0u8; rgb.len()];
            for y in 0..h {
                for x in 0..w {
                    let src = ((y * w + x) * 3) as usize;
                    let nx = h - 1 - y;
                    let ny = x;
                    let dst = ((ny * nw + nx) * 3) as usize;
                    out[dst..dst + 3].copy_from_slice(&rgb[src..src + 3]);
                }
            }
            (nw, nh, out)
        }
        Rotation::Deg180 => {
            let mut out = vec![0u8; rgb.len()];
            for y in 0..h {
                for x in 0..w {
                    let src = ((y * w + x) * 3) as usize;
                    let nx = w - 1 - x;
                    let ny = h - 1 - y;
                    let dst = ((ny * w + nx) * 3) as usize;
                    out[dst..dst + 3].copy_from_slice(&rgb[src..src + 3]);
                }
            }
            (w, h, out)
        }
        Rotation::Deg270 => {
            let (nw, nh) = (h, w);
            let mut out = vec![0u8; rgb.len()];
            for y in 0..h {
                for x in 0..w {
                    let src = ((y * w + x) * 3) as usize;
                    let nx = y;
                    let ny = w - 1 - x;
                    let dst = ((ny * nw + nx) * 3) as usize;
                    out[dst..dst + 3].copy_from_slice(&rgb[src..src + 3]);
                }
            }
            (nw, nh, out)
        }
    }
}

fn flip_rgb(w: u32, h: u32, rgb: &[u8], flip_h: bool, flip_v: bool) -> Vec<u8> {
    let mut out = vec![0u8; rgb.len()];
    for y in 0..h {
        let dy = if flip_v { h - 1 - y } else { y };
        for x in 0..w {
            let dx = if flip_h { w - 1 - x } else { x };
            let src = ((y * w + x) * 3) as usize;
            let dst = ((dy * w + dx) * 3) as usize;
            out[dst..dst + 3].copy_from_slice(&rgb[src..src + 3]);
        }
    }
    out
}

fn rotate_arbitrary_rgb(
    w: u32,
    h: u32,
    rgb: &[u8],
    deg_cw: f64,
    bg: [u8; 3],
) -> (u32, u32, Vec<u8>) {
    // Exact fast paths for cardinal angles so pixel coordinates stay lossless.
    let norm = ((deg_cw % 360.0) + 360.0) % 360.0;
    if (norm - 0.0).abs() < 1e-6 || (norm - 360.0).abs() < 1e-6 {
        return (w, h, rgb.to_vec());
    }
    if (norm - 90.0).abs() < 1e-6 {
        return rotate_90_steps(w, h, rgb, Rotation::Deg90);
    }
    if (norm - 180.0).abs() < 1e-6 {
        return rotate_90_steps(w, h, rgb, Rotation::Deg180);
    }
    if (norm - 270.0).abs() < 1e-6 {
        return rotate_90_steps(w, h, rgb, Rotation::Deg270);
    }

    let rad = deg_cw.to_radians();
    let cos_a = rad.cos();
    let sin_a = rad.sin();
    let abs_cos = cos_a.abs();
    let abs_sin = sin_a.abs();

    let out_w = ((w as f64 * abs_cos + h as f64 * abs_sin).ceil() as u32).max(1);
    let out_h = ((w as f64 * abs_sin + h as f64 * abs_cos).ceil() as u32).max(1);

    let cx_in = (w as f64 - 1.0) * 0.5;
    let cy_in = (h as f64 - 1.0) * 0.5;
    let cx_out = (out_w as f64 - 1.0) * 0.5;
    let cy_out = (out_h as f64 - 1.0) * 0.5;

    let mut out = vec![0u8; (out_w as usize) * (out_h as usize) * 3];
    for oy in 0..out_h {
        let dy = oy as f64 - cy_out;
        for ox in 0..out_w {
            let dx = ox as f64 - cx_out;
            // Inverse clockwise rotation maps output pixel back to source coords.
            let sx = dx * cos_a + dy * sin_a + cx_in;
            let sy = -dx * sin_a + dy * cos_a + cy_in;
            let dst = ((oy * out_w + ox) * 3) as usize;
            if sx < 0.0 || sy < 0.0 || sx > (w as f64 - 1.0) || sy > (h as f64 - 1.0) {
                out[dst..dst + 3].copy_from_slice(&bg);
            } else {
                let px = sample_bilinear(w, h, rgb, sx, sy);
                out[dst..dst + 3].copy_from_slice(&px);
            }
        }
    }
    (out_w, out_h, out)
}

fn extract_subrect_rgb(src_w: u32, rgb: &[u8], cx: u32, cy: u32, cw: u32, ch: u32) -> Vec<u8> {
    let mut out = vec![0u8; (cw as usize) * (ch as usize) * 3];
    let row_bytes = (cw as usize) * 3;
    for y in 0..ch {
        let src_start = (((cy + y) * src_w + cx) * 3) as usize;
        let dst_start = (y as usize) * row_bytes;
        out[dst_start..dst_start + row_bytes]
            .copy_from_slice(&rgb[src_start..src_start + row_bytes]);
    }
    out
}

fn fit_rgb_to_exact_panel(
    src_w: u32,
    src_h: u32,
    rgb: &[u8],
    dst_w: u32,
    dst_h: u32,
    fit: FitMode,
    bg: [u8; 3],
) -> Vec<u8> {
    match fit {
        FitMode::Stretch | FitMode::Cover => resize_rgb_bilinear(src_w, src_h, rgb, dst_w, dst_h),
        FitMode::Contain => {
            let scale = (dst_w as f64 / src_w as f64).min(dst_h as f64 / src_h as f64);
            let scaled_w = ((src_w as f64 * scale).round() as u32).clamp(1, dst_w);
            let scaled_h = ((src_h as f64 * scale).round() as u32).clamp(1, dst_h);
            let resized = resize_rgb_bilinear(src_w, src_h, rgb, scaled_w, scaled_h);
            let mut canvas = Vec::with_capacity((dst_w as usize) * (dst_h as usize) * 3);
            for _ in 0..(dst_w as usize * dst_h as usize) {
                canvas.extend_from_slice(&bg);
            }
            let ox = (dst_w - scaled_w) / 2;
            let oy = (dst_h - scaled_h) / 2;
            let row_bytes = (scaled_w as usize) * 3;
            for y in 0..scaled_h {
                let src_start = (y as usize) * row_bytes;
                let dst_start = (((oy + y) * dst_w + ox) * 3) as usize;
                canvas[dst_start..dst_start + row_bytes]
                    .copy_from_slice(&resized[src_start..src_start + row_bytes]);
            }
            canvas
        }
    }
}

fn resize_rgb_bilinear(src_w: u32, src_h: u32, rgb: &[u8], dst_w: u32, dst_h: u32) -> Vec<u8> {
    if src_w == dst_w && src_h == dst_h {
        return rgb.to_vec();
    }
    let mut out = vec![0u8; (dst_w as usize) * (dst_h as usize) * 3];
    for dy in 0..dst_h {
        let sy = if dst_h == 1 {
            (src_h as f64 - 1.0) * 0.5
        } else {
            ((dy as f64 + 0.5) * src_h as f64 / dst_h as f64 - 0.5).clamp(0.0, (src_h - 1) as f64)
        };
        for dx in 0..dst_w {
            let sx = if dst_w == 1 {
                (src_w as f64 - 1.0) * 0.5
            } else {
                ((dx as f64 + 0.5) * src_w as f64 / dst_w as f64 - 0.5)
                    .clamp(0.0, (src_w - 1) as f64)
            };
            let px = sample_bilinear(src_w, src_h, rgb, sx, sy);
            let dst = ((dy * dst_w + dx) * 3) as usize;
            out[dst..dst + 3].copy_from_slice(&px);
        }
    }
    out
}

fn sample_bilinear(w: u32, h: u32, rgb: &[u8], sx: f64, sy: f64) -> [u8; 3] {
    let x0 = sx.floor() as u32;
    let y0 = sy.floor() as u32;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let fx = sx - f64::from(x0);
    let fy = sy - f64::from(y0);

    let i00 = ((y0 * w + x0) * 3) as usize;
    let i10 = ((y0 * w + x1) * 3) as usize;
    let i01 = ((y1 * w + x0) * 3) as usize;
    let i11 = ((y1 * w + x1) * 3) as usize;

    let mut out = [0u8; 3];
    for c in 0..3 {
        let top = f64::from(rgb[i00 + c]) * (1.0 - fx) + f64::from(rgb[i10 + c]) * fx;
        let bot = f64::from(rgb[i01 + c]) * (1.0 - fx) + f64::from(rgb[i11 + c]) * fx;
        let val = top * (1.0 - fy) + bot * fy;
        out[c] = val.round().clamp(0.0, 255.0) as u8;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use od_imaging::{ColorScheme, FrameLayout};

    /// Build a synthetic RGB24 fixture with a flat neutral background and a
    /// high-contrast red/black checkerboard subject placed at `(bx, by, bw, bh)`.
    fn make_subject_fixture(w: u32, h: u32, bx: u32, by: u32, bw: u32, bh: u32) -> Vec<u8> {
        let mut rgb = vec![240u8; (w as usize) * (h as usize) * 3];
        for y in by..(by + bh).min(h) {
            for x in bx..(bx + bw).min(w) {
                let idx = ((y * w + x) * 3) as usize;
                let px = if ((x + y) & 1) == 0 {
                    [200, 20, 20]
                } else {
                    [10, 10, 10]
                };
                rgb[idx..idx + 3].copy_from_slice(&px);
            }
        }
        rgb
    }

    #[test]
    fn smart_crop_portrait_wide_rotated_and_low_res_return_exact_panel_dimensions() {
        let target_w: u16 = 400;
        let target_h: u16 = 300;
        let palette = DisplayPalette::builtin(ColorScheme::BwrDualPlane).unwrap();
        let settings = RenderSettings {
            algorithm: crate::DitherAlgorithm::FloydSteinberg,
            ..Default::default()
        };

        // 1. Portrait input (180x360) with subject near top -> exact 400x300
        let portrait = make_subject_fixture(180, 360, 20, 20, 140, 110);
        let (p_norm, p_dither) = smart_crop_and_dither_rgb(
            180,
            360,
            &portrait,
            target_w,
            target_h,
            &SmartCropTransform::default(),
            &palette,
            &settings,
        )
        .unwrap();
        assert_eq!((p_norm.width, p_norm.height), (target_w, target_h));
        assert_eq!(
            p_norm.rgb.len(),
            usize::from(target_w) * usize::from(target_h) * 3
        );
        assert_eq!(
            p_dither.canonical_pixels.len(),
            usize::from(target_w) * usize::from(target_h)
        );
        assert_eq!(
            p_dither.preview_rgb.len(),
            usize::from(target_w) * usize::from(target_h) * 3
        );
        // Saliency should select a top-biased crop window (y < 0.25) rather than center.
        let p_focus = analyze_saliency_rgb(180, 360, &portrait, target_w, target_h).unwrap();
        assert!(
            p_focus.suggested_crop.y < 0.20,
            "portrait saliency should frame top subject, got y={}",
            p_focus.suggested_crop.y
        );

        // 2. Wide panorama input (480x120) with subject on far right -> exact 400x300
        let wide = make_subject_fixture(480, 120, 340, 15, 110, 90);
        let w_focus = analyze_saliency_rgb(480, 120, &wide, target_w, target_h).unwrap();
        assert!(
            w_focus.suggested_crop.x > 0.50,
            "wide saliency should frame right subject, got x={}",
            w_focus.suggested_crop.x
        );
        let (w_norm, w_dither) = smart_crop_and_dither_rgb(
            480,
            120,
            &wide,
            target_w,
            target_h,
            &SmartCropTransform::default(),
            &palette,
            &settings,
        )
        .unwrap();
        assert_eq!((w_norm.width, w_norm.height), (target_w, target_h));
        assert_eq!(w_dither.canonical_pixels.len(), 400 * 300);

        // 3. Rotated input (radial -37.5 deg + device 90 deg + flip H) -> exact 400x300
        let rotated_transform = SmartCropTransform {
            device_rotation: Rotation::Deg90,
            user_rotation_deg: -37.5,
            flip_horizontal: true,
            flip_vertical: false,
            fit: FitMode::Cover,
            aspect: AspectPreset::Panel,
            manual_crop: None,
            saliency_framing: true,
            background_rgb: [255, 255, 255],
        };
        let (r_norm, r_dither) = smart_crop_and_dither_rgb(
            180,
            360,
            &portrait,
            target_w,
            target_h,
            &rotated_transform,
            &palette,
            &settings,
        )
        .unwrap();
        assert_eq!((r_norm.width, r_norm.height), (target_w, target_h));
        assert_eq!(r_norm.rgb.len(), 400 * 300 * 3);
        assert_eq!(r_dither.canonical_pixels.len(), 400 * 300);

        // 4. Low-resolution input (16x12) upscaled cleanly -> exact 400x300
        let low_res = make_subject_fixture(16, 12, 4, 3, 8, 6);
        let (l_norm, l_dither) = smart_crop_and_dither_rgb(
            16,
            12,
            &low_res,
            target_w,
            target_h,
            &SmartCropTransform::default(),
            &palette,
            &settings,
        )
        .unwrap();
        assert_eq!((l_norm.width, l_norm.height), (target_w, target_h));
        assert_eq!(l_norm.rgb.len(), 400 * 300 * 3);
        assert_eq!(l_dither.canonical_pixels.len(), 400 * 300);
        // Same cropped+dithered pixels pack cleanly into a valid wire framebuffer.
        let packed = l_dither.pack_with_layout(FrameLayout::default()).unwrap();
        assert_eq!(
            packed.len(),
            ColorScheme::BwrDualPlane
                .required_len(target_w, target_h)
                .unwrap()
        );
    }

    #[test]
    fn flip_and_manual_crop_produce_exact_expected_pixels() {
        // 4x2 image: left half black, right half white.
        let mut rgb = Vec::with_capacity(4 * 2 * 3);
        for _y in 0..2 {
            for x in 0..4 {
                rgb.extend_from_slice(if x < 2 { &[0, 0, 0] } else { &[255, 255, 255] });
            }
        }
        // Flip horizontal: left half becomes white, right half becomes black.
        let flipped = smart_crop_rgb(
            4,
            2,
            &rgb,
            4,
            2,
            &SmartCropTransform {
                flip_horizontal: true,
                fit: FitMode::Stretch,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(&flipped.rgb[0..3], &[255, 255, 255]);
        assert_eq!(&flipped.rgb[9..12], &[0, 0, 0]);

        // Manual crop right half of unflipped image -> solid white 6x4 panel.
        let cropped = smart_crop_rgb(
            4,
            2,
            &rgb,
            6,
            4,
            &SmartCropTransform {
                manual_crop: Some(CropRect {
                    x: 0.5,
                    y: 0.0,
                    width: 0.5,
                    height: 1.0,
                }),
                fit: FitMode::Cover,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!((cropped.width, cropped.height), (6, 4));
        assert!(cropped.rgb.iter().all(|&b| b == 255));
    }

    #[test]
    fn rejects_invalid_rotation_and_crop_bounds() {
        let rgb = vec![128u8; 4 * 4 * 3];
        assert!(matches!(
            smart_crop_rgb(
                4,
                4,
                &rgb,
                4,
                4,
                &SmartCropTransform {
                    user_rotation_deg: 181.0,
                    ..Default::default()
                }
            ),
            Err(PhotoError::InvalidSetting {
                name: "user_rotation_deg",
                ..
            })
        ));
        assert!(matches!(
            smart_crop_rgb(
                4,
                4,
                &rgb,
                4,
                4,
                &SmartCropTransform {
                    manual_crop: Some(CropRect {
                        x: 0.8,
                        y: 0.0,
                        width: 0.5,
                        height: 1.0,
                    }),
                    ..Default::default()
                }
            ),
            Err(PhotoError::InvalidSetting {
                name: "crop_rect",
                ..
            })
        ));
    }

    #[cfg(feature = "decode")]
    #[test]
    fn decode_and_smart_crop_bytes_applies_exif_and_radial_rotation_before_dither() {
        // 8x4 JPEG where top half is dark and bottom half is bright; EXIF Orientation=6
        // rotates 90 deg CW -> 4x8 with dark on right, bright on left.
        let mut src = image::RgbImage::new(8, 4);
        for y in 0..4 {
            for x in 0..8 {
                let px = if y < 2 { [10, 10, 10] } else { [245, 245, 245] };
                src.put_pixel(x, y, image::Rgb(px));
            }
        }
        let mut raw_jpg = Vec::new();
        src.write_to(
            &mut std::io::Cursor::new(&mut raw_jpg),
            image::ImageFormat::Jpeg,
        )
        .expect("encode jpeg");
        let tiff_exif: [u8; 26] = [
            b'M', b'M', 0x00, 0x2A, 0x00, 0x00, 0x00, 0x08, 0x00, 0x01, 0x01, 0x12, 0x00, 0x03,
            0x00, 0x00, 0x00, 0x01, 0x00, 0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        let seg_len = (2 + 6 + tiff_exif.len()) as u16;
        let mut exif_jpg = Vec::with_capacity(raw_jpg.len() + usize::from(seg_len) + 2);
        exif_jpg.extend_from_slice(&raw_jpg[..2]);
        exif_jpg.extend_from_slice(&[0xFF, 0xE1]);
        exif_jpg.extend_from_slice(&seg_len.to_be_bytes());
        exif_jpg.extend_from_slice(b"Exif\0\0");
        exif_jpg.extend_from_slice(&tiff_exif);
        exif_jpg.extend_from_slice(&raw_jpg[2..]);

        let palette = DisplayPalette::builtin(ColorScheme::Mono1Bpp).unwrap();
        let (norm, rendered) = dither_smart_crop_bytes(
            &exif_jpg,
            16,
            32,
            &SmartCropTransform {
                fit: FitMode::Stretch,
                ..Default::default()
            },
            crate::DecodeLimits::default(),
            &palette,
            &RenderSettings {
                algorithm: crate::DitherAlgorithm::None,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!((norm.width, norm.height), (16, 32));
        assert_eq!(rendered.canonical_pixels.len(), 16 * 32);
        // Left side (x=0, y=0) is bright (canonical white = 1), right side (x=15, y=0) is dark (black = 0).
        assert_eq!(rendered.canonical_pixels[0], 1);
        assert_eq!(rendered.canonical_pixels[15], 0);
    }
}
