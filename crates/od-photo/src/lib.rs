//! Host-only photo dithering adapter over `epaper-dithering-core` (`OD-122`).
//!
//! This crate isolates `epaper-dithering-core`, `rayon`, floating-point color
//! math, and optional image decoding (`image`) from the `no_std` embedded
//! crates (`od-proto`, `od-imaging`). All public types belong to `od-photo` and
//! `od-imaging`; third-party types are never exposed in the public API.

use std::fmt;
#[cfg(feature = "decode")]
use std::path::Path;
use std::str::FromStr;

use epaper_dithering_core::enums::DitherMode;
use epaper_dithering_core::palette::Palette;
use epaper_dithering_core::types::ImageBuffer;
use epaper_dithering_core::{dither, DitherOptions};
use od_imaging::{ColorScheme, FrameLayout, FrameLayoutError, Framebuffer, FramebufferError};
use sha2::{Digest, Sha256};

const IDEAL_MONO_JSON: &str = include_str!("../palettes/ideal_mono.json");
const IDEAL_BWR_JSON: &str = include_str!("../palettes/ideal_bwr.json");
const IDEAL_BWY_JSON: &str = include_str!("../palettes/ideal_bwy.json");
const IDEAL_BWRY_JSON: &str = include_str!("../palettes/ideal_bwry.json");
const IDEAL_BWGBRY_JSON: &str = include_str!("../palettes/ideal_bwgbry.json");
const IDEAL_GRAY4_JSON: &str = include_str!("../palettes/ideal_grayscale4.json");
const IDEAL_GRAY16_JSON: &str = include_str!("../palettes/ideal_grayscale16.json");
const IDEAL_SEVEN_COLOR_JSON: &str = include_str!("../palettes/ideal_seven_color.json");
const SPECTRA6_MEASURED_JSON: &str = include_str!("../palettes/spectra_7_3_6color.json");

/// Supported dithering algorithms mapped onto `epaper-dithering-core`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum DitherAlgorithm {
    None,
    #[default]
    Burkes,
    Ordered,
    FloydSteinberg,
    Atkinson,
    Stucki,
    Sierra,
    SierraLite,
    JarvisJudiceNinke,
    Dizzy,
}

impl DitherAlgorithm {
    /// Canonical `snake_case` name used by CLI and UI controls.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Burkes => "burkes",
            Self::Ordered => "ordered",
            Self::FloydSteinberg => "floyd_steinberg",
            Self::Atkinson => "atkinson",
            Self::Stucki => "stucki",
            Self::Sierra => "sierra",
            Self::SierraLite => "sierra_lite",
            Self::JarvisJudiceNinke => "jarvis_judice_ninke",
            Self::Dizzy => "dizzy",
        }
    }

    const fn as_wire_id(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Burkes => 1,
            Self::Ordered => 2,
            Self::FloydSteinberg => 3,
            Self::Atkinson => 4,
            Self::Stucki => 5,
            Self::Sierra => 6,
            Self::SierraLite => 7,
            Self::JarvisJudiceNinke => 8,
            Self::Dizzy => 9,
        }
    }

    const fn to_core(self) -> DitherMode {
        match self {
            Self::None => DitherMode::None,
            Self::Burkes => DitherMode::Burkes,
            Self::Ordered => DitherMode::Ordered,
            Self::FloydSteinberg => DitherMode::FloydSteinberg,
            Self::Atkinson => DitherMode::Atkinson,
            Self::Stucki => DitherMode::Stucki,
            Self::Sierra => DitherMode::Sierra,
            Self::SierraLite => DitherMode::SierraLite,
            Self::JarvisJudiceNinke => DitherMode::JarvisJudiceNinke,
            Self::Dizzy => DitherMode::Dizzy,
        }
    }
}

impl fmt::Display for DitherAlgorithm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DitherAlgorithm {
    type Err = PhotoError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "none" => Ok(Self::None),
            "burkes" => Ok(Self::Burkes),
            "ordered" => Ok(Self::Ordered),
            "floyd_steinberg" => Ok(Self::FloydSteinberg),
            "atkinson" => Ok(Self::Atkinson),
            "stucki" => Ok(Self::Stucki),
            "sierra" => Ok(Self::Sierra),
            "sierra_lite" => Ok(Self::SierraLite),
            "jarvis_judice_ninke" => Ok(Self::JarvisJudiceNinke),
            "dizzy" => Ok(Self::Dizzy),
            other => Err(PhotoError::UnknownAlgorithm(other.to_owned())),
        }
    }
}

/// Aspect-ratio framing policy when resizing decoded images to panel dimensions.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum FitMode {
    /// Scale preserving aspect ratio to fill the panel and center-crop overflow.
    #[default]
    Cover,
    /// Scale preserving aspect ratio to fit inside the panel on a white canvas.
    Contain,
    /// Stretch directly to the target panel width and height.
    Stretch,
}

impl FitMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cover => "cover",
            Self::Contain => "contain",
            Self::Stretch => "stretch",
        }
    }
}

impl fmt::Display for FitMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for FitMode {
    type Err = PhotoError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "cover" => Ok(Self::Cover),
            "contain" => Ok(Self::Contain),
            "stretch" => Ok(Self::Stretch),
            other => Err(PhotoError::UnknownFitMode(other.to_owned())),
        }
    }
}

/// Stable host rendering settings exposed to CLI and Flutter callers.
#[derive(Clone, Debug, PartialEq)]
pub struct RenderSettings {
    pub algorithm: DitherAlgorithm,
    pub serpentine: bool,
    pub exposure: f64,
    pub saturation: f64,
    pub shadows: f64,
    pub highlights: f64,
    pub tone: f64,
    pub gamut: f64,
    pub anchor: bool,
    pub snap: bool,
}

impl Default for RenderSettings {
    fn default() -> Self {
        let core = DitherOptions::default();
        Self {
            algorithm: DitherAlgorithm::Burkes,
            serpentine: core.serpentine,
            exposure: core.exposure,
            saturation: core.saturation,
            shadows: core.shadows,
            highlights: core.highlights,
            tone: core.tone,
            gamut: core.gamut,
            anchor: core.anchor,
            snap: core.snap,
        }
    }
}

impl RenderSettings {
    /// Validate that floating-point parameters are finite and non-negative.
    pub fn validate(&self) -> Result<(), PhotoError> {
        let checks = [
            ("exposure", self.exposure),
            ("saturation", self.saturation),
            ("shadows", self.shadows),
            ("highlights", self.highlights),
            ("tone", self.tone),
            ("gamut", self.gamut),
        ];
        for (name, val) in checks {
            if !val.is_finite() || val < 0.0 {
                return Err(PhotoError::InvalidSetting {
                    name,
                    reason: "must be finite and non-negative",
                });
            }
        }
        Ok(())
    }

    fn to_core(&self) -> DitherOptions {
        DitherOptions {
            mode: self.algorithm.to_core(),
            serpentine: self.serpentine,
            exposure: self.exposure,
            saturation: self.saturation,
            shadows: self.shadows,
            highlights: self.highlights,
            tone: self.tone,
            gamut: self.gamut,
            dbs: None,
            anchor: self.anchor,
            snap: self.snap,
        }
    }
}

/// Provenance metadata recorded for a loaded [`DisplayPalette`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PaletteProvenance {
    pub id: String,
    pub scheme: ColorScheme,
    pub measured: bool,
    pub source: Option<String>,
    pub sha256: [u8; 32],
}

/// Validated e-paper palette mapped to OpenDisplay's canonical logical color indices.
#[derive(Clone, Debug)]
pub struct DisplayPalette {
    provenance: PaletteProvenance,
    inner: Palette,
    entry_to_canonical: Vec<u8>,
    canonical_preview_srgb: Vec<[u8; 3]>,
}

impl DisplayPalette {
    /// Parse an `epaper-palette` JSON document and map every ink to `scheme`'s
    /// canonical logical indices regardless of entry order in the JSON.
    pub fn from_json(
        id: impl Into<String>,
        scheme: ColorScheme,
        json: &str,
    ) -> Result<Self, PhotoError> {
        let inner =
            Palette::from_json(json).map_err(|e| PhotoError::InvalidPalette(e.to_string()))?;
        let expected_len = usize::from(expected_palette_inks(scheme));
        if inner.len() != expected_len {
            return Err(PhotoError::IncompatiblePalette {
                scheme,
                reason: format!(
                    "expected {} entries for {scheme:?}, got {}",
                    expected_len,
                    inner.len()
                ),
            });
        }

        let mut entry_to_canonical = Vec::with_capacity(inner.len());
        let mut seen = vec![false; expected_len];
        let mut canonical_preview_srgb = vec![[0u8; 3]; usize::from(scheme.palette_len())];
        let preview_entries = inner.preview_srgb();

        for (entry_idx, entry) in inner.entries().iter().enumerate() {
            let Some(ink) = &entry.ink else {
                return Err(PhotoError::IncompatiblePalette {
                    scheme,
                    reason: format!("palette entry {entry_idx} is missing an ink name"),
                });
            };
            let canonical = canonical_index_for_ink(scheme, &ink.name).ok_or_else(|| {
                PhotoError::IncompatiblePalette {
                    scheme,
                    reason: format!("unknown ink {:?} for {scheme:?}", ink.name),
                }
            })?;
            let canonical_usize = usize::from(canonical);
            if seen[canonical_usize] {
                return Err(PhotoError::IncompatiblePalette {
                    scheme,
                    reason: format!("duplicate ink mapping for {:?} ({canonical})", ink.name),
                });
            }
            seen[canonical_usize] = true;
            entry_to_canonical.push(canonical);
            canonical_preview_srgb[canonical_usize] = preview_entries[entry_idx];
        }

        if let Some((missing_idx, _)) = seen.iter().enumerate().find(|(_, present)| !**present) {
            return Err(PhotoError::IncompatiblePalette {
                scheme,
                reason: format!("missing canonical ink index {missing_idx} for {scheme:?}"),
            });
        }

        let sha256: [u8; 32] = Sha256::digest(json.as_bytes()).into();
        let provenance = PaletteProvenance {
            id: id.into(),
            scheme,
            measured: inner.measured(),
            source: inner.source().map(str::to_owned),
            sha256,
        };
        Ok(Self {
            provenance,
            inner,
            entry_to_canonical,
            canonical_preview_srgb,
        })
    }

    /// Load the default pinned palette for `scheme`.
    pub fn builtin(scheme: ColorScheme) -> Result<Self, PhotoError> {
        let (id, json) = match scheme {
            ColorScheme::Mono1Bpp => ("ideal_mono", IDEAL_MONO_JSON),
            ColorScheme::BwrDualPlane => ("ideal_bwr", IDEAL_BWR_JSON),
            ColorScheme::BwyDualPlane => ("ideal_bwy", IDEAL_BWY_JSON),
            ColorScheme::Bwry2Bpp => ("ideal_bwry", IDEAL_BWRY_JSON),
            ColorScheme::Spectra6Nibble => ("spectra_7_3_6color", SPECTRA6_MEASURED_JSON),
            ColorScheme::Gray4Bpp2 => ("ideal_grayscale4", IDEAL_GRAY4_JSON),
            ColorScheme::Gray16Bpp4 => ("ideal_grayscale16", IDEAL_GRAY16_JSON),
            ColorScheme::SevenColor => ("ideal_seven_color", IDEAL_SEVEN_COLOR_JSON),
        };
        Self::from_json(id, scheme, json)
    }

    /// Load a pinned built-in palette by name (e.g. `"spectra_7_3_6color"`, `"ideal_bwr"`).
    pub fn builtin_by_name(name: &str) -> Result<Self, PhotoError> {
        let (scheme, json) = match name {
            "ideal_mono" => (ColorScheme::Mono1Bpp, IDEAL_MONO_JSON),
            "ideal_bwr" => (ColorScheme::BwrDualPlane, IDEAL_BWR_JSON),
            "ideal_bwy" => (ColorScheme::BwyDualPlane, IDEAL_BWY_JSON),
            "ideal_bwry" => (ColorScheme::Bwry2Bpp, IDEAL_BWRY_JSON),
            "ideal_bwgbry" => (ColorScheme::Spectra6Nibble, IDEAL_BWGBRY_JSON),
            "ideal_grayscale4" => (ColorScheme::Gray4Bpp2, IDEAL_GRAY4_JSON),
            "ideal_grayscale16" => (ColorScheme::Gray16Bpp4, IDEAL_GRAY16_JSON),
            "ideal_seven_color" => (ColorScheme::SevenColor, IDEAL_SEVEN_COLOR_JSON),
            "spectra_7_3_6color" => (ColorScheme::Spectra6Nibble, SPECTRA6_MEASURED_JSON),
            other => return Err(PhotoError::UnknownBuiltinPalette(other.to_owned())),
        };
        Self::from_json(name, scheme, json)
    }

    /// Palette provenance metadata (ID, scheme, measured flag, source, SHA-256).
    pub fn provenance(&self) -> &PaletteProvenance {
        &self.provenance
    }

    /// Preview sRGB colors ordered by canonical logical index (`0..scheme.palette_len()`).
    pub fn canonical_preview_srgb(&self) -> &[[u8; 3]] {
        &self.canonical_preview_srgb
    }
}

/// Number of distinct logical inks expected in a palette for `scheme`.
const fn expected_palette_inks(scheme: ColorScheme) -> u8 {
    match scheme {
        ColorScheme::BwrDualPlane | ColorScheme::BwyDualPlane => 3,
        _ => scheme.palette_len(),
    }
}

/// Canonical logical color index for a named ink within `scheme`.
fn canonical_index_for_ink(scheme: ColorScheme, name: &str) -> Option<u8> {
    match scheme {
        ColorScheme::Mono1Bpp => match name {
            "black" => Some(0),
            "white" => Some(1),
            _ => None,
        },
        ColorScheme::BwrDualPlane => match name {
            "black" => Some(0),
            "white" => Some(1),
            "red" => Some(2),
            _ => None,
        },
        ColorScheme::BwyDualPlane => match name {
            "black" => Some(0),
            "white" => Some(1),
            "yellow" => Some(2),
            _ => None,
        },
        ColorScheme::Bwry2Bpp => match name {
            "black" => Some(0),
            "white" => Some(1),
            "yellow" => Some(2),
            "red" => Some(3),
            _ => None,
        },
        ColorScheme::Spectra6Nibble => match name {
            "black" => Some(0),
            "white" => Some(1),
            "yellow" => Some(2),
            "red" => Some(3),
            "blue" => Some(4),
            "green" => Some(5),
            _ => None,
        },
        ColorScheme::SevenColor => match name {
            "black" => Some(0),
            "white" => Some(1),
            "yellow" => Some(2),
            "red" => Some(3),
            "blue" => Some(4),
            "green" => Some(5),
            "orange" => Some(6),
            _ => None,
        },
        ColorScheme::Gray4Bpp2 => match name {
            "black" => Some(0),
            "gray1" => Some(1),
            "gray2" => Some(2),
            "white" => Some(3),
            _ => None,
        },
        ColorScheme::Gray16Bpp4 => match name {
            "black" => Some(0),
            "white" => Some(15),
            other => other
                .strip_prefix("gray")
                .and_then(|n| n.parse::<u8>().ok())
                .filter(|&n| (1..=14).contains(&n)),
        },
    }
}

/// Output of dithering one image against a [`DisplayPalette`].
///
/// Preview RGB and wire packing are both derived from [`Self::canonical_pixels`]
/// so the displayed preview and uploaded frame always match bit-for-bit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RenderResult {
    pub width: u16,
    pub height: u16,
    pub scheme: ColorScheme,
    pub palette_id: String,
    pub palette_sha256: [u8; 32],
    pub canonical_pixels: Vec<u8>,
    pub preview_rgb: Vec<u8>,
    pub fingerprint: [u8; 32],
}

impl RenderResult {
    /// Expand [`Self::preview_rgb`] into opaque `RGBA8888` bytes for Flutter `decodeImageFromPixels`.
    pub fn preview_rgba(&self) -> Vec<u8> {
        let mut rgba = Vec::with_capacity(self.canonical_pixels.len() * 4);
        for rgb in self.preview_rgb.as_chunks::<3>().0 {
            rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
        }
        rgba
    }

    /// Pack [`Self::canonical_pixels`] into wire framebuffer bytes using `od-imaging`.
    pub fn pack_with_layout(&self, layout: FrameLayout) -> Result<Vec<u8>, PhotoError> {
        let len = self.scheme.required_len(self.width, self.height)?;
        let mut raw = vec![0u8; len];
        let mut fb = Framebuffer::new(&mut raw, self.width, self.height, self.scheme)?;
        let w = usize::from(self.width);
        for y in 0..usize::from(self.height) {
            for x in 0..w {
                fb.set_pixel(x as u16, y as u16, self.canonical_pixels[y * w + x])?;
            }
        }
        let mut out = vec![0u8; len];
        let written = fb.pack_layout(layout, &mut out)?;
        out.truncate(written);
        Ok(out)
    }
}

/// Dither a flat row-major RGB24 buffer into canonical logical indices and a
/// matching sRGB preview buffer.
pub fn dither_rgb(
    width: u16,
    height: u16,
    rgb: &[u8],
    palette: &DisplayPalette,
    settings: &RenderSettings,
) -> Result<RenderResult, PhotoError> {
    if width == 0 || height == 0 {
        return Err(PhotoError::ZeroDimension);
    }
    settings.validate()?;
    let expected_len = usize::from(width)
        .checked_mul(usize::from(height))
        .and_then(|px| px.checked_mul(3))
        .ok_or(PhotoError::DimensionOverflow)?;
    if rgb.len() != expected_len {
        return Err(PhotoError::InvalidRgbLength {
            expected: expected_len,
            actual: rgb.len(),
        });
    }

    let img = ImageBuffer::new(rgb, usize::from(width))
        .map_err(|e| PhotoError::DitherFailed(e.to_string()))?;
    let raw_indices = dither(&img, &palette.inner, &settings.to_core());
    let expected_pixels = usize::from(width) * usize::from(height);
    if raw_indices.len() != expected_pixels {
        return Err(PhotoError::DitherFailed(format!(
            "dither returned {} indices, expected {expected_pixels}",
            raw_indices.len()
        )));
    }

    let scheme = palette.provenance.scheme;
    let palette_len = scheme.palette_len();
    let mut canonical_pixels = Vec::with_capacity(expected_pixels);
    let mut preview_rgb = Vec::with_capacity(expected_len);

    for raw_idx in raw_indices {
        let canonical = *palette
            .entry_to_canonical
            .get(usize::from(raw_idx))
            .ok_or_else(|| {
                PhotoError::DitherFailed(format!("palette index {raw_idx} out of bounds"))
            })?;
        if canonical >= palette_len {
            return Err(PhotoError::DitherFailed(format!(
                "canonical index {canonical} >= palette_len {palette_len}"
            )));
        }
        canonical_pixels.push(canonical);
        let [r, g, b] = palette.canonical_preview_srgb[usize::from(canonical)];
        preview_rgb.extend_from_slice(&[r, g, b]);
    }

    let fingerprint = compute_fingerprint(
        width,
        height,
        scheme,
        &palette.provenance.sha256,
        settings,
        &canonical_pixels,
    );

    Ok(RenderResult {
        width,
        height,
        scheme,
        palette_id: palette.provenance.id.clone(),
        palette_sha256: palette.provenance.sha256,
        canonical_pixels,
        preview_rgb,
        fingerprint,
    })
}

fn canonical_f64_bits(v: f64) -> u64 {
    if v == 0.0 {
        0.0f64.to_bits()
    } else {
        v.to_bits()
    }
}

fn compute_fingerprint(
    width: u16,
    height: u16,
    scheme: ColorScheme,
    palette_sha256: &[u8; 32],
    settings: &RenderSettings,
    canonical_pixels: &[u8],
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(width.to_le_bytes());
    hasher.update(height.to_le_bytes());
    hasher.update([scheme as u8]);
    hasher.update(palette_sha256);
    hasher.update([
        settings.algorithm.as_wire_id(),
        u8::from(settings.serpentine),
    ]);
    for val in [
        settings.exposure,
        settings.saturation,
        settings.shadows,
        settings.highlights,
        settings.tone,
        settings.gamut,
    ] {
        hasher.update(canonical_f64_bits(val).to_le_bytes());
    }
    hasher.update([u8::from(settings.anchor), u8::from(settings.snap)]);
    hasher.update(canonical_pixels);
    hasher.finalize().into()
}

/// Dither a flat row-major RGBA8888 buffer (compositing alpha over white)
/// into canonical logical indices and a matching sRGB preview buffer.
pub fn dither_rgba(
    width: u16,
    height: u16,
    rgba: &[u8],
    palette: &DisplayPalette,
    settings: &RenderSettings,
) -> Result<RenderResult, PhotoError> {
    if width == 0 || height == 0 {
        return Err(PhotoError::ZeroDimension);
    }
    let expected_len = usize::from(width)
        .checked_mul(usize::from(height))
        .and_then(|px| px.checked_mul(4))
        .ok_or(PhotoError::DimensionOverflow)?;
    if rgba.len() != expected_len {
        return Err(PhotoError::InvalidRgbLength {
            expected: expected_len,
            actual: rgba.len(),
        });
    }

    let mut rgb = Vec::with_capacity(usize::from(width) * usize::from(height) * 3);
    for px in rgba.as_chunks::<4>().0 {
        let [r, g, b, a] = [px[0], px[1], px[2], px[3]];
        if a == 255 {
            rgb.extend_from_slice(&[r, g, b]);
        } else if a == 0 {
            rgb.extend_from_slice(&[255, 255, 255]);
        } else {
            let alpha = u16::from(a);
            let inv = 255 - alpha;
            let blend = |c: u8| -> u8 { ((u16::from(c) * alpha + 255 * inv + 127) / 255) as u8 };
            rgb.extend_from_slice(&[blend(r), blend(g), blend(b)]);
        }
    }

    dither_rgb(width, height, &rgb, palette, settings)
}

/// Decode an image file (`PNG`, `JPEG`, `BMP`, `WebP`) and fit it to `width × height` RGB24.
#[cfg(feature = "decode")]
pub fn decode_and_fit_image(
    path: &Path,
    width: u16,
    height: u16,
    fit: FitMode,
) -> Result<Vec<u8>, PhotoError> {
    use image::imageops::{resize, FilterType};
    use image::{Rgb, RgbImage};

    if width == 0 || height == 0 {
        return Err(PhotoError::ZeroDimension);
    }

    let dyn_img = image::open(path).map_err(|e| PhotoError::ImageDecode {
        path: path.display().to_string(),
        reason: e.to_string(),
    })?;
    let rgb = dyn_img.to_rgb8();
    let (src_w, src_h) = rgb.dimensions();
    if src_w == 0 || src_h == 0 {
        return Err(PhotoError::ZeroDimension);
    }

    let dst_w = u32::from(width);
    let dst_h = u32::from(height);
    if src_w == dst_w && src_h == dst_h {
        return Ok(rgb.into_raw());
    }

    let out = match fit {
        FitMode::Stretch => resize(&rgb, dst_w, dst_h, FilterType::Lanczos3),
        FitMode::Cover => {
            let scale = (dst_w as f64 / src_w as f64).max(dst_h as f64 / src_h as f64);
            let scaled_w = ((src_w as f64 * scale).round() as u32).max(dst_w);
            let scaled_h = ((src_h as f64 * scale).round() as u32).max(dst_h);
            let resized = resize(&rgb, scaled_w, scaled_h, FilterType::Lanczos3);
            let crop_x = (scaled_w - dst_w) / 2;
            let crop_y = (scaled_h - dst_h) / 2;
            image::imageops::crop_imm(&resized, crop_x, crop_y, dst_w, dst_h).to_image()
        }
        FitMode::Contain => {
            let scale = (dst_w as f64 / src_w as f64).min(dst_h as f64 / src_h as f64);
            let scaled_w = ((src_w as f64 * scale).round() as u32).clamp(1, dst_w);
            let scaled_h = ((src_h as f64 * scale).round() as u32).clamp(1, dst_h);
            let resized = resize(&rgb, scaled_w, scaled_h, FilterType::Lanczos3);
            let mut canvas = RgbImage::from_pixel(dst_w, dst_h, Rgb([255, 255, 255]));
            let offset_x = i64::from((dst_w - scaled_w) / 2);
            let offset_y = i64::from((dst_h - scaled_h) / 2);
            image::imageops::overlay(&mut canvas, &resized, offset_x, offset_y);
            canvas
        }
    };

    Ok(out.into_raw())
}

/// Decode an image file, fit it to `width × height`, and dither it against `palette`.
#[cfg(feature = "decode")]
pub fn dither_image_file(
    path: &Path,
    width: u16,
    height: u16,
    fit: FitMode,
    palette: &DisplayPalette,
    settings: &RenderSettings,
) -> Result<RenderResult, PhotoError> {
    let rgb = decode_and_fit_image(path, width, height, fit)?;
    dither_rgb(width, height, &rgb, palette, settings)
}

/// Errors produced by [`DisplayPalette`], [`dither_rgb`], and image decoding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PhotoError {
    ZeroDimension,
    DimensionOverflow,
    InvalidRgbLength {
        expected: usize,
        actual: usize,
    },
    InvalidSetting {
        name: &'static str,
        reason: &'static str,
    },
    InvalidPalette(String),
    IncompatiblePalette {
        scheme: ColorScheme,
        reason: String,
    },
    UnknownBuiltinPalette(String),
    UnknownAlgorithm(String),
    UnknownFitMode(String),
    DitherFailed(String),
    Framebuffer(FramebufferError),
    FrameLayout(FrameLayoutError),
    ImageDecode {
        path: String,
        reason: String,
    },
}

impl From<FramebufferError> for PhotoError {
    fn from(value: FramebufferError) -> Self {
        Self::Framebuffer(value)
    }
}

impl From<FrameLayoutError> for PhotoError {
    fn from(value: FrameLayoutError) -> Self {
        Self::FrameLayout(value)
    }
}

impl fmt::Display for PhotoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroDimension => write!(f, "image dimensions must be non-zero"),
            Self::DimensionOverflow => write!(f, "image dimensions overflow byte count"),
            Self::InvalidRgbLength { expected, actual } => {
                write!(
                    f,
                    "invalid RGB buffer length: expected {expected} bytes, got {actual}"
                )
            }
            Self::InvalidSetting { name, reason } => {
                write!(f, "invalid render setting '{name}': {reason}")
            }
            Self::InvalidPalette(msg) => write!(f, "invalid palette: {msg}"),
            Self::IncompatiblePalette { scheme, reason } => {
                write!(f, "incompatible palette for {scheme:?}: {reason}")
            }
            Self::UnknownBuiltinPalette(name) => write!(f, "unknown built-in palette '{name}'"),
            Self::UnknownAlgorithm(name) => write!(f, "unknown dither algorithm '{name}'"),
            Self::UnknownFitMode(name) => write!(f, "unknown fit mode '{name}'"),
            Self::DitherFailed(msg) => write!(f, "dithering failed: {msg}"),
            Self::Framebuffer(err) => write!(f, "framebuffer packing failed: {err:?}"),
            Self::FrameLayout(err) => write!(f, "frame layout packing failed: {err:?}"),
            Self::ImageDecode { path, reason } => {
                write!(f, "failed to decode image '{path}': {reason}")
            }
        }
    }
}

impl std::error::Error for PhotoError {}

#[cfg(test)]
mod tests {
    use super::*;

    const REORDERED_BWR_JSON: &str = r##"{
      "format": "epaper-palette",
      "version": 1,
      "measured": false,
      "source": "reordered-test-bwr",
      "entries": [
        { "appearance": [53.24079183328088, 80.09246954480042, 67.20319253649728], "name": "red", "nominal": "#ff0000" },
        { "appearance": [100.0, 0.0, 0.0], "name": "white", "nominal": "#ffffff" },
        { "appearance": [0.0, 0.0, 0.0], "name": "black", "nominal": "#000000" }
      ]
    }"##;

    fn sample_asymmetric_5x3_rgb() -> Vec<u8> {
        // 5x3 asymmetric RGB sample:
        // Row 0: black, white, red, black, white
        // Row 1: red, mid-gray (128,128,128), white, black, red
        // Row 2: white, black, red, mid-gray (128,128,128), black
        let pixels: [[u8; 3]; 15] = [
            [0, 0, 0],
            [255, 255, 255],
            [255, 0, 0],
            [0, 0, 0],
            [255, 255, 255],
            [255, 0, 0],
            [128, 128, 128],
            [255, 255, 255],
            [0, 0, 0],
            [255, 0, 0],
            [255, 255, 255],
            [0, 0, 0],
            [255, 0, 0],
            [128, 128, 128],
            [0, 0, 0],
        ];
        pixels.into_iter().flatten().collect()
    }

    #[test]
    fn all_builtin_palettes_load_and_map_cleanly() {
        for scheme in [
            ColorScheme::Mono1Bpp,
            ColorScheme::BwrDualPlane,
            ColorScheme::BwyDualPlane,
            ColorScheme::Bwry2Bpp,
            ColorScheme::Spectra6Nibble,
            ColorScheme::Gray4Bpp2,
            ColorScheme::Gray16Bpp4,
            ColorScheme::SevenColor,
        ] {
            let pal = DisplayPalette::builtin(scheme).expect("builtin palette");
            assert_eq!(pal.provenance().scheme, scheme);
            assert_eq!(
                pal.canonical_preview_srgb().len(),
                usize::from(scheme.palette_len())
            );
        }
        let bwgbry = DisplayPalette::builtin_by_name("ideal_bwgbry").expect("ideal_bwgbry");
        assert_eq!(bwgbry.provenance().scheme, ColorScheme::Spectra6Nibble);
    }

    #[test]
    fn reordered_palette_produces_identical_canonical_pixels_preview_and_packed_bytes() {
        let rgb = sample_asymmetric_5x3_rgb();
        let builtin = DisplayPalette::builtin(ColorScheme::BwrDualPlane).unwrap();
        let reordered = DisplayPalette::from_json(
            "reordered_bwr",
            ColorScheme::BwrDualPlane,
            REORDERED_BWR_JSON,
        )
        .unwrap();

        let settings = RenderSettings {
            algorithm: DitherAlgorithm::None,
            ..Default::default()
        };
        let r1 = dither_rgb(5, 3, &rgb, &builtin, &settings).unwrap();
        let r2 = dither_rgb(5, 3, &rgb, &reordered, &settings).unwrap();

        // Independent canonical expectations for black=0, white=1, red=2:
        // mid-gray (128,128,128) maps to white (1) or black (0) consistently.
        assert_eq!(r1.canonical_pixels[0..5], [0, 1, 2, 0, 1]);
        assert_eq!(r1.canonical_pixels[5], 2);
        assert_eq!(r1.canonical_pixels[7..10], [1, 0, 2]);
        assert_eq!(r1.canonical_pixels[10..13], [1, 0, 2]);
        assert_eq!(r1.canonical_pixels[14], 0);

        assert_eq!(r1.canonical_pixels, r2.canonical_pixels);
        assert_eq!(r1.preview_rgb, r2.preview_rgb);
        assert_eq!(
            r1.pack_with_layout(FrameLayout::default()).unwrap(),
            r2.pack_with_layout(FrameLayout::default()).unwrap()
        );
    }

    #[test]
    fn repeated_runs_are_deterministic_and_fingerprints_invalidate_on_changes() {
        let rgb = sample_asymmetric_5x3_rgb();
        let bwr = DisplayPalette::builtin(ColorScheme::BwrDualPlane).unwrap();
        let settings = RenderSettings::default();

        let a = dither_rgb(5, 3, &rgb, &bwr, &settings).unwrap();
        let b = dither_rgb(5, 3, &rgb, &bwr, &settings).unwrap();
        assert_eq!(a, b);

        let diff_algo = dither_rgb(
            5,
            3,
            &rgb,
            &bwr,
            &RenderSettings {
                algorithm: DitherAlgorithm::FloydSteinberg,
                ..Default::default()
            },
        )
        .unwrap();
        assert_ne!(a.fingerprint, diff_algo.fingerprint);

        let diff_exposure = dither_rgb(
            5,
            3,
            &rgb,
            &bwr,
            &RenderSettings {
                exposure: 1.5,
                ..Default::default()
            },
        )
        .unwrap();
        assert_ne!(a.fingerprint, diff_exposure.fingerprint);

        let reordered = DisplayPalette::from_json(
            "reordered_bwr",
            ColorScheme::BwrDualPlane,
            REORDERED_BWR_JSON,
        )
        .unwrap();
        let diff_palette = dither_rgb(5, 3, &rgb, &reordered, &settings).unwrap();
        assert_ne!(a.fingerprint, diff_palette.fingerprint);

        let rotated = dither_rgb(3, 5, &rgb, &bwr, &settings).unwrap();
        assert_ne!(a.fingerprint, rotated.fingerprint);
    }

    #[test]
    fn dither_rgba_composites_alpha_over_white_and_builds_preview_rgba() {
        let mono = DisplayPalette::builtin(ColorScheme::Mono1Bpp).unwrap();
        let settings = RenderSettings {
            algorithm: DitherAlgorithm::None,
            ..Default::default()
        };
        // 2x1: opaque black, fully transparent (must composite to white = 1)
        let rgba = [0, 0, 0, 255, 0, 0, 0, 0];
        let res = dither_rgba(2, 1, &rgba, &mono, &settings).unwrap();
        assert_eq!(res.canonical_pixels, vec![0, 1]);
        let preview = res.preview_rgba();
        assert_eq!(preview.len(), 8);
        assert_eq!(preview[3], 255);
        assert_eq!(preview[7], 255);
        assert!(matches!(
            dither_rgba(2, 1, &[0; 4], &mono, &settings),
            Err(PhotoError::InvalidRgbLength {
                expected: 8,
                actual: 4
            })
        ));
    }

    #[test]
    fn rejects_invalid_inputs_and_malformed_palettes() {
        let bwr = DisplayPalette::builtin(ColorScheme::BwrDualPlane).unwrap();
        let settings = RenderSettings::default();

        assert!(matches!(
            dither_rgb(0, 3, &[], &bwr, &settings),
            Err(PhotoError::ZeroDimension)
        ));
        assert!(matches!(
            dither_rgb(5, 3, &[0u8; 10], &bwr, &settings),
            Err(PhotoError::InvalidRgbLength {
                expected: 45,
                actual: 10
            })
        ));
        assert!(matches!(
            dither_rgb(
                5,
                3,
                &sample_asymmetric_5x3_rgb(),
                &bwr,
                &RenderSettings {
                    exposure: f64::NAN,
                    ..Default::default()
                }
            ),
            Err(PhotoError::InvalidSetting {
                name: "exposure",
                ..
            })
        ));
        assert!(matches!(
            DisplayPalette::from_json("bad", ColorScheme::BwrDualPlane, "{not json"),
            Err(PhotoError::InvalidPalette(_))
        ));
        // Wrong number of entries for BwrDualPlane (2 instead of 3).
        assert!(matches!(
            DisplayPalette::from_json("mono", ColorScheme::BwrDualPlane, IDEAL_MONO_JSON),
            Err(PhotoError::IncompatiblePalette { .. })
        ));
        // Wrong ink name for BwrDualPlane (yellow instead of red).
        assert!(matches!(
            DisplayPalette::from_json("bwy", ColorScheme::BwrDualPlane, IDEAL_BWY_JSON),
            Err(PhotoError::IncompatiblePalette { .. })
        ));
    }

    #[cfg(feature = "decode")]
    #[test]
    fn decodes_and_fits_png_with_cover_contain_and_stretch() {
        let mut img = image::RgbImage::new(8, 4);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = if (x + y) % 2 == 0 {
                image::Rgb([0, 0, 0])
            } else {
                image::Rgb([255, 255, 255])
            };
        }
        let tmp_path =
            std::env::temp_dir().join(format!("od_photo_test_{}_{}.png", std::process::id(), 0));
        img.save(&tmp_path).expect("save temp png");

        let mono = DisplayPalette::builtin(ColorScheme::Mono1Bpp).unwrap();
        let settings = RenderSettings::default();
        for fit in [FitMode::Cover, FitMode::Contain, FitMode::Stretch] {
            let res = dither_image_file(&tmp_path, 6, 6, fit, &mono, &settings).unwrap();
            assert_eq!(res.width, 6);
            assert_eq!(res.height, 6);
            assert_eq!(res.canonical_pixels.len(), 36);
            assert_eq!(res.preview_rgb.len(), 36 * 3);
        }

        let _ = std::fs::remove_file(&tmp_path);
    }
}
