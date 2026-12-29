//! Host-only photo dithering adapter over `epaper-dithering-core` (`OD-122`).
//!
//! This crate isolates `epaper-dithering-core`, `rayon`, floating-point color
//! math, and optional image decoding (`image`) from the `no_std` embedded
//! crates (`od-proto`, `od-imaging`). All public types belong to `od-photo` and
//! `od-imaging`; third-party types are never exposed in the public API.

pub mod crop;
pub mod preview;
pub mod tone;

pub use crop::{
    analyze_saliency_ratio_rgb, analyze_saliency_rgb, apply_exif_orientation_rgb,
    center_crop_or_pad_rgb, cover_crop_fraction, prepare_oriented_rgb, smart_crop_and_dither_rgb,
    smart_crop_rgb, AspectPreset, CropRect, SaliencyFocus, SmartCropTransform,
};
#[cfg(feature = "decode")]
pub use crop::{
    decode_and_center_crop_bytes, decode_and_smart_crop_bytes, dither_smart_crop_bytes,
};
pub use preview::{
    render_physical_preview_rgb, render_physical_preview_rgba, PhysicalPreviewOptions,
    PreviewIlluminant, PreviewViewMode,
};
pub use tone::{all_tone_presets, StudioTonePreset, ToneParams, TonePresetInfo};

use std::fmt;
#[cfg(feature = "decode")]
use std::path::Path;
use std::str::FromStr;

use epaper_dithering_core::dbs::DbsParams;
use epaper_dithering_core::enums::DitherMode;
use epaper_dithering_core::lab::{relative_to_d65, Lab, WhitePoint};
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
const SPECTRA6_V2_JSON: &str = include_str!("../palettes/spectra_7_3_6color_v2.json");
const SPECTRA6_CR30_JSON: &str = include_str!("../palettes/spectra_7_3_6color_cr30.json");
const CARTA_4GRAY_JSON: &str = include_str!("../palettes/carta_4gray.json");
const EP397YR_BWRY_JSON: &str = include_str!("../palettes/ep397yr_bwry.json");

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

/// Clockwise 90-degree source rotation applied before aspect-ratio fitting.
///
/// Separate from panel wire-layout transforms (`od_imaging::FrameLayout`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum Rotation {
    #[default]
    Deg0,
    Deg90,
    Deg180,
    Deg270,
}

impl Rotation {
    pub const fn degrees(self) -> u16 {
        match self {
            Self::Deg0 => 0,
            Self::Deg90 => 90,
            Self::Deg180 => 180,
            Self::Deg270 => 270,
        }
    }

    /// Compose two clockwise rotations modulo 360 degrees (e.g. device + user rotation).
    pub const fn combine(self, other: Self) -> Self {
        let total = (self.degrees() + other.degrees()) % 360;
        match total {
            0 => Self::Deg0,
            90 => Self::Deg90,
            180 => Self::Deg180,
            _ => Self::Deg270,
        }
    }
}

impl fmt::Display for Rotation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.degrees())
    }
}

impl FromStr for Rotation {
    type Err = PhotoError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "0" => Ok(Self::Deg0),
            "90" => Ok(Self::Deg90),
            "180" => Ok(Self::Deg180),
            "270" => Ok(Self::Deg270),
            other => Err(PhotoError::UnknownRotation(other.to_owned())),
        }
    }
}

/// Source-image normalization and framing transform applied before dithering.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct SourceTransform {
    pub device_rotation: Rotation,
    pub user_rotation: Rotation,
    pub fit: FitMode,
    /// Opaque RGB background color used when compositing source alpha and letterbox margins.
    pub background_rgb: [u8; 3],
}

impl Default for SourceTransform {
    fn default() -> Self {
        Self {
            device_rotation: Rotation::Deg0,
            user_rotation: Rotation::Deg0,
            fit: FitMode::Cover,
            background_rgb: [255, 255, 255],
        }
    }
}

/// Explicit decoder bounds protecting host/mobile callers against decompression bombs.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct DecodeLimits {
    pub max_width: u32,
    pub max_height: u32,
    pub max_alloc_bytes: u64,
}

impl Default for DecodeLimits {
    fn default() -> Self {
        Self {
            max_width: 16_384,
            max_height: 16_384,
            max_alloc_bytes: 128 * 1024 * 1024,
        }
    }
}

/// Normalized, rotated, and fitted RGB24 source frame ready for dithering.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NormalizedImage {
    pub width: u16,
    pub height: u16,
    pub rgb: Vec<u8>,
    pub sha256: [u8; 32],
}

/// One measured CIE L*a*b* entry from a device `DisplayCalibration` (`0xB0`) packet.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CalibrationEntry {
    pub code: u16,
    pub l_x100: i16,
    pub a_x100: i16,
    pub b_x100: i16,
}

/// Stable host rendering settings exposed to CLI and Flutter callers.
#[derive(Clone, Debug, PartialEq)]
pub struct RenderSettings {
    pub algorithm: DitherAlgorithm,
    pub serpentine: bool,
    pub exposure: f64,
    pub contrast: f64,
    pub auto_contrast: bool,
    pub saturation: f64,
    pub shadows: f64,
    pub highlights: f64,
    pub tone: f64,
    pub gamut: f64,
    /// OKLab midtone lift `L^(1/gamma)` pinning `0.0` and `1.0` (default `1.0`).
    pub gamma: f64,
    /// Smooth monotonic OKLab shadow S-curve in `-1.0..=1.0` (default `0.0`).
    pub shadow_boost: f64,
    /// Smooth monotonic OKLab highlight compression in `0.0..=1.0` (default `0.0`).
    pub highlight_compress: f64,
    /// Skin-tone-safe OKLab chroma boost (default `1.0`).
    pub vibrance: f64,
    /// Pre-dither separable 5-tap unsharp mask on OKLab `L` in `0.0..=2.0` (default `0.0`).
    pub sharpen: f64,
    /// Optional pure paper-white gallery matte border in pixels (default `0`).
    pub matte_px: u16,
    pub anchor: bool,
    pub snap: bool,
    pub refine_dithering: bool,
    /// Optional upper bound on DBS refinement passes (`DbsParams::max_passes`).
    /// When `None`, uses `DbsParams::default().max_passes` (`10`).
    pub dbs_max_passes: Option<u32>,
}

impl Default for RenderSettings {
    fn default() -> Self {
        let core = DitherOptions::default();
        Self {
            algorithm: DitherAlgorithm::Burkes,
            serpentine: core.serpentine,
            exposure: core.exposure,
            contrast: 1.0,
            auto_contrast: false,
            saturation: core.saturation,
            shadows: core.shadows,
            highlights: core.highlights,
            tone: core.tone,
            gamut: core.gamut,
            gamma: 1.0,
            shadow_boost: 0.0,
            highlight_compress: 0.0,
            vibrance: 1.0,
            sharpen: 0.0,
            matte_px: 0,
            anchor: core.anchor,
            snap: core.snap,
            refine_dithering: false,
            dbs_max_passes: None,
        }
    }
}

impl RenderSettings {
    /// Validate that floating-point parameters are finite and within range.
    pub fn validate(&self) -> Result<(), PhotoError> {
        let checks = [
            ("exposure", self.exposure),
            ("contrast", self.contrast),
            ("saturation", self.saturation),
            ("shadows", self.shadows),
            ("highlights", self.highlights),
            ("tone", self.tone),
            ("gamut", self.gamut),
            ("vibrance", self.vibrance),
        ];
        for (name, val) in checks {
            if !val.is_finite() || val < 0.0 {
                return Err(PhotoError::InvalidSetting {
                    name,
                    reason: "must be finite and non-negative",
                });
            }
        }
        if !self.gamma.is_finite() || self.gamma <= 0.0 {
            return Err(PhotoError::InvalidSetting {
                name: "gamma",
                reason: "must be finite and > 0.0",
            });
        }
        if !self.shadow_boost.is_finite() || !(-1.0..=1.0).contains(&self.shadow_boost) {
            return Err(PhotoError::InvalidSetting {
                name: "shadow_boost",
                reason: "must be finite and within -1.0..=1.0",
            });
        }
        if !self.highlight_compress.is_finite() || !(0.0..=1.0).contains(&self.highlight_compress) {
            return Err(PhotoError::InvalidSetting {
                name: "highlight_compress",
                reason: "must be finite and within 0.0..=1.0",
            });
        }
        if !self.sharpen.is_finite() || !(0.0..=2.0).contains(&self.sharpen) {
            return Err(PhotoError::InvalidSetting {
                name: "sharpen",
                reason: "must be finite and within 0.0..=2.0",
            });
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
            dbs: self.refine_dithering.then(|| {
                let mut params = DbsParams::default();
                if let Some(max_passes) = self.dbs_max_passes {
                    params.max_passes = max_passes;
                }
                params
            }),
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

fn d50_entry_to_d65(entry: &CalibrationEntry) -> Lab {
    let d50 = Lab {
        l: f64::from(entry.l_x100) / 100.0,
        a: f64::from(entry.a_x100) / 100.0,
        b: f64::from(entry.b_x100) / 100.0,
    };
    relative_to_d65(d50, WhitePoint::D50)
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
            ColorScheme::Spectra6Nibble => ("spectra_7_3_6color_v2", SPECTRA6_V2_JSON),
            ColorScheme::Gray4Bpp2 => ("carta_4gray", CARTA_4GRAY_JSON),
            ColorScheme::Gray16Bpp4 => ("ideal_grayscale16", IDEAL_GRAY16_JSON),
            ColorScheme::SevenColor => ("ideal_seven_color", IDEAL_SEVEN_COLOR_JSON),
        };
        Self::from_json(id, scheme, json)
    }

    /// Load a pinned built-in palette by name (e.g. `"spectra_7_3_6color"`, `"carta_4gray"`).
    pub fn builtin_by_name(name: &str) -> Result<Self, PhotoError> {
        let (scheme, json) = match name {
            "ideal_mono" => (ColorScheme::Mono1Bpp, IDEAL_MONO_JSON),
            "ideal_bwr" => (ColorScheme::BwrDualPlane, IDEAL_BWR_JSON),
            "ideal_bwy" => (ColorScheme::BwyDualPlane, IDEAL_BWY_JSON),
            "ideal_bwry" => (ColorScheme::Bwry2Bpp, IDEAL_BWRY_JSON),
            "ideal_bwgbry" => (ColorScheme::Spectra6Nibble, IDEAL_BWGBRY_JSON),
            "ideal_grayscale4" => (ColorScheme::Gray4Bpp2, IDEAL_GRAY4_JSON),
            "carta_4gray" => (ColorScheme::Gray4Bpp2, CARTA_4GRAY_JSON),
            "ideal_grayscale16" => (ColorScheme::Gray16Bpp4, IDEAL_GRAY16_JSON),
            "ideal_seven_color" => (ColorScheme::SevenColor, IDEAL_SEVEN_COLOR_JSON),
            "spectra_7_3_6color" => (ColorScheme::Spectra6Nibble, SPECTRA6_MEASURED_JSON),
            "spectra_7_3_6color_v2" => (ColorScheme::Spectra6Nibble, SPECTRA6_V2_JSON),
            "spectra_7_3_6color_cr30" => (ColorScheme::Spectra6Nibble, SPECTRA6_CR30_JSON),
            "ep397yr_bwry" => (ColorScheme::Bwry2Bpp, EP397YR_BWRY_JSON),
            other => return Err(PhotoError::UnknownBuiltinPalette(other.to_owned())),
        };
        Self::from_json(name, scheme, json)
    }

    /// Resolve the upstream-aligned palette for `(panel_ic_type, scheme, use_measured)`,
    /// matching `py-opendisplay`'s `get_palette_for_display`.
    pub fn builtin_for_panel(
        panel_ic_type: Option<u16>,
        scheme: ColorScheme,
        use_measured: bool,
    ) -> Result<Self, PhotoError> {
        if use_measured {
            match (panel_ic_type, scheme) {
                (Some(35 | 66), ColorScheme::Spectra6Nibble) => {
                    return Self::builtin_by_name("spectra_7_3_6color_v2");
                }
                (Some(55), ColorScheme::Bwry2Bpp) => {
                    return Self::builtin_by_name("ep397yr_bwry");
                }
                _ => {}
            }
        }
        let ideal_name = match scheme {
            ColorScheme::Mono1Bpp => "ideal_mono",
            ColorScheme::BwrDualPlane => "ideal_bwr",
            ColorScheme::BwyDualPlane => "ideal_bwy",
            ColorScheme::Bwry2Bpp => "ideal_bwry",
            ColorScheme::Spectra6Nibble => "ideal_bwgbry",
            ColorScheme::Gray4Bpp2 => "ideal_grayscale4",
            ColorScheme::Gray16Bpp4 => "ideal_grayscale16",
            ColorScheme::SevenColor => "ideal_seven_color",
        };
        Self::builtin_by_name(ideal_name)
    }

    /// Build a measured [`DisplayPalette`] from device `DisplayCalibration` (`0xB0`)
    /// D50 media-relative CIE `L*, a*, b*` entries, mapping panel codes to canonical
    /// logical indices and Bradford-adapting D50 to D65.
    pub fn from_calibration(
        id: impl Into<String>,
        scheme: ColorScheme,
        measured: bool,
        entries: &[CalibrationEntry],
    ) -> Result<Self, PhotoError> {
        let expected = usize::from(expected_palette_inks(scheme));
        if entries.len() != expected {
            return Err(PhotoError::IncompatiblePalette {
                scheme,
                reason: format!(
                    "calibration has {} entries, expected {expected}",
                    entries.len()
                ),
            });
        }
        let mut seen = vec![false; expected];
        let mut json = format!(
            "{{\"format\":\"epaper-palette\",\"version\":1,\"measured\":{measured},\"source\":\"device-calibration-0xb0\",\"entries\":["
        );
        for (idx, entry) in entries.iter().enumerate() {
            let canonical =
                canonical_index_for_panel_code(scheme, entry.code).ok_or_else(|| {
                    PhotoError::IncompatiblePalette {
                        scheme,
                        reason: format!(
                            "unknown calibration panel code {} for {scheme:?}",
                            entry.code
                        ),
                    }
                })?;
            let canonical_usize = usize::from(canonical);
            if seen[canonical_usize] {
                return Err(PhotoError::IncompatiblePalette {
                    scheme,
                    reason: format!(
                        "duplicate calibration panel code {} ({canonical})",
                        entry.code
                    ),
                });
            }
            seen[canonical_usize] = true;
            let (name, nominal) =
                canonical_name_and_nominal(scheme, canonical).ok_or_else(|| {
                    PhotoError::IncompatiblePalette {
                        scheme,
                        reason: format!("no canonical ink name for index {canonical}"),
                    }
                })?;
            if idx > 0 {
                json.push(',');
            }
            let d65 = d50_entry_to_d65(entry);
            json.push_str(&format!(
                "{{\"appearance\":[{},{},{}],\"name\":\"{name}\",\"nominal\":\"{nominal}\"}}",
                d65.l, d65.a, d65.b
            ));
        }
        json.push_str("]}");
        Self::from_json(id, scheme, &json)
    }

    /// Build a measured multi-pass [`DisplayPalette`] from device
    /// `DisplayCalibration` (`0xB0`) D50 media-relative CIE `L*, a*, b*` entries.
    ///
    /// Unlike [`Self::from_calibration`], multi-pass modes (such as 24-color
    /// 3-pass Spectra 6 `colour24` or 16-color `BWRY16`) expose an arbitrary
    /// `2..=256` virtual palette whose indices (`0..entries.len()`) are later
    /// unpacked into per-pass panel codes by `od-imaging`.
    pub fn from_multipass_calibration(
        id: impl Into<String>,
        frame_scheme: ColorScheme,
        measured: bool,
        entries: &[CalibrationEntry],
    ) -> Result<Self, PhotoError> {
        if entries.len() < 2 || entries.len() > 256 {
            return Err(PhotoError::IncompatiblePalette {
                scheme: frame_scheme,
                reason: format!(
                    "multi-pass calibration must have 2..=256 entries, got {}",
                    entries.len()
                ),
            });
        }
        let mut json = format!(
            "{{\"format\":\"epaper-palette\",\"version\":1,\"measured\":{measured},\"source\":\"device-calibration-0xb0-multipass\",\"entries\":["
        );
        for (idx, entry) in entries.iter().enumerate() {
            if idx > 0 {
                json.push(',');
            }
            let d65 = d50_entry_to_d65(entry);
            json.push_str(&format!(
                "{{\"appearance\":[{},{},{}],\"name\":\"c{idx}\",\"nominal\":\"#{:02x}{:02x}{:02x}\"}}",
                d65.l,
                d65.a,
                d65.b,
                idx & 0xff,
                (idx.wrapping_mul(37)) & 0xff,
                (idx.wrapping_mul(91)) & 0xff
            ));
        }
        json.push_str("]}");
        let inner =
            Palette::from_json(&json).map_err(|e| PhotoError::InvalidPalette(e.to_string()))?;
        if inner.len() != entries.len() {
            return Err(PhotoError::IncompatiblePalette {
                scheme: frame_scheme,
                reason: format!(
                    "multi-pass palette parsed {} entries, expected {}",
                    inner.len(),
                    entries.len()
                ),
            });
        }
        let entry_to_canonical: Vec<u8> = (0..entries.len()).map(|i| i as u8).collect();
        let canonical_preview_srgb = inner.preview_srgb().to_vec();
        let sha256: [u8; 32] = Sha256::digest(json.as_bytes()).into();
        let provenance = PaletteProvenance {
            id: id.into(),
            scheme: frame_scheme,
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

/// Map a `DisplayCalibration` (`0xB0`) panel code back to OpenDisplay's canonical logical index.
fn canonical_index_for_panel_code(scheme: ColorScheme, code: u16) -> Option<u8> {
    match scheme {
        ColorScheme::Spectra6Nibble => match code {
            0 => Some(0),
            1 => Some(1),
            2 => Some(2),
            3 => Some(3),
            5 => Some(4), // blue
            6 => Some(5), // green
            _ => None,
        },
        ColorScheme::Gray4Bpp2 => match code {
            3 => Some(0), // black
            1 => Some(1), // gray1
            2 => Some(2), // gray2
            0 => Some(3), // white
            _ => None,
        },
        ColorScheme::BwrDualPlane | ColorScheme::BwyDualPlane => {
            u8::try_from(code).ok().filter(|&c| c < 3)
        }
        ColorScheme::Mono1Bpp
        | ColorScheme::Bwry2Bpp
        | ColorScheme::Gray16Bpp4
        | ColorScheme::SevenColor => u8::try_from(code)
            .ok()
            .filter(|&c| c < scheme.palette_len()),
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

fn canonical_name_and_nominal(
    scheme: ColorScheme,
    index: u8,
) -> Option<(&'static str, &'static str)> {
    match scheme {
        ColorScheme::Mono1Bpp => match index {
            0 => Some(("black", "#000000")),
            1 => Some(("white", "#ffffff")),
            _ => None,
        },
        ColorScheme::BwrDualPlane => match index {
            0 => Some(("black", "#000000")),
            1 => Some(("white", "#ffffff")),
            2 => Some(("red", "#ff0000")),
            3 => Some(("yellow", "#ffff00")),
            _ => None,
        },
        ColorScheme::BwyDualPlane => match index {
            0 => Some(("black", "#000000")),
            1 => Some(("white", "#ffffff")),
            2 => Some(("yellow", "#ffff00")),
            3 => Some(("red", "#ff0000")),
            _ => None,
        },
        ColorScheme::Bwry2Bpp => match index {
            0 => Some(("black", "#000000")),
            1 => Some(("white", "#ffffff")),
            2 => Some(("yellow", "#ffff00")),
            3 => Some(("red", "#ff0000")),
            _ => None,
        },
        ColorScheme::Spectra6Nibble => match index {
            0 => Some(("black", "#000000")),
            1 => Some(("white", "#ffffff")),
            2 => Some(("yellow", "#ffff00")),
            3 => Some(("red", "#ff0000")),
            4 => Some(("blue", "#0000ff")),
            5 => Some(("green", "#00ff00")),
            _ => None,
        },
        ColorScheme::SevenColor => match index {
            0 => Some(("black", "#000000")),
            1 => Some(("white", "#ffffff")),
            2 => Some(("yellow", "#ffff00")),
            3 => Some(("red", "#ff0000")),
            4 => Some(("blue", "#0000ff")),
            5 => Some(("green", "#00ff00")),
            6 => Some(("orange", "#ff8000")),
            _ => None,
        },
        ColorScheme::Gray4Bpp2 => match index {
            0 => Some(("black", "#000000")),
            1 => Some(("gray1", "#555555")),
            2 => Some(("gray2", "#aaaaaa")),
            3 => Some(("white", "#ffffff")),
            _ => None,
        },
        ColorScheme::Gray16Bpp4 => match index {
            0 => Some(("black", "#000000")),
            1 => Some(("gray1", "#111111")),
            2 => Some(("gray2", "#222222")),
            3 => Some(("gray3", "#333333")),
            4 => Some(("gray4", "#444444")),
            5 => Some(("gray5", "#555555")),
            6 => Some(("gray6", "#666666")),
            7 => Some(("gray7", "#777777")),
            8 => Some(("gray8", "#888888")),
            9 => Some(("gray9", "#999999")),
            10 => Some(("gray10", "#aaaaaa")),
            11 => Some(("gray11", "#bbbbbb")),
            12 => Some(("gray12", "#cccccc")),
            13 => Some(("gray13", "#dddddd")),
            14 => Some(("gray14", "#eeeeee")),
            15 => Some(("white", "#ffffff")),
            _ => None,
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

    /// Render a physical e-paper RGB24 preview with unnormalized reflectance,
    /// ambient illuminant, and optional viewing-distance optical PSF (`OD-190`).
    pub fn render_physical_preview_rgb(
        &self,
        options: &PhysicalPreviewOptions,
    ) -> Result<Vec<u8>, PhotoError> {
        preview::render_physical_preview_rgb(self.width, self.height, &self.preview_rgb, options)
    }

    /// Render a physical e-paper opaque `RGBA8888` preview (`OD-190`).
    pub fn render_physical_preview_rgba(
        &self,
        options: &PhysicalPreviewOptions,
    ) -> Result<Vec<u8>, PhotoError> {
        preview::render_physical_preview_rgba(self.width, self.height, &self.preview_rgb, options)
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

    let tone_params = ToneParams::from_render_settings(settings);
    let adjusted_buf;
    let dither_input = if !tone_params.is_identity() {
        adjusted_buf = tone::apply_studio_tone_rgb(width, height, rgb, &tone_params);
        adjusted_buf.as_slice()
    } else {
        rgb
    };
    let img = ImageBuffer::new(dither_input, usize::from(width))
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
    let palette_len = palette.canonical_preview_srgb.len();
    let mut canonical_pixels = Vec::with_capacity(expected_pixels);
    let mut preview_rgb = Vec::with_capacity(expected_len);

    for raw_idx in raw_indices {
        let canonical = *palette
            .entry_to_canonical
            .get(usize::from(raw_idx))
            .ok_or_else(|| {
                PhotoError::DitherFailed(format!("palette index {raw_idx} out of bounds"))
            })?;
        if usize::from(canonical) >= palette_len {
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
        settings.contrast,
        settings.saturation,
        settings.shadows,
        settings.highlights,
        settings.tone,
        settings.gamut,
        settings.gamma,
        settings.shadow_boost,
        settings.highlight_compress,
        settings.vibrance,
        settings.sharpen,
    ] {
        hasher.update(canonical_f64_bits(val).to_le_bytes());
    }
    hasher.update(settings.matte_px.to_le_bytes());
    hasher.update([
        u8::from(settings.auto_contrast),
        u8::from(settings.anchor),
        u8::from(settings.snap),
        u8::from(settings.refine_dithering),
    ]);
    match settings.dbs_max_passes {
        Some(passes) => {
            hasher.update([1u8]);
            hasher.update(passes.to_le_bytes());
        }
        None => hasher.update([0u8]),
    }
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

#[cfg(feature = "decode")]
fn composite_rgba_over_background(rgba: &image::RgbaImage, bg: [u8; 3]) -> image::RgbImage {
    let (w, h) = rgba.dimensions();
    let mut out = Vec::with_capacity((w as usize) * (h as usize) * 3);
    for px in rgba.as_raw().as_chunks::<4>().0 {
        let [r, g, b, a] = [px[0], px[1], px[2], px[3]];
        if a == 255 {
            out.extend_from_slice(&[r, g, b]);
        } else if a == 0 {
            out.extend_from_slice(&bg);
        } else {
            let alpha = u16::from(a);
            let inv = 255 - alpha;
            let blend = |c: u8, bg_c: u8| -> u8 {
                ((u16::from(c) * alpha + u16::from(bg_c) * inv + 127) / 255) as u8
            };
            out.extend_from_slice(&[blend(r, bg[0]), blend(g, bg[1]), blend(b, bg[2])]);
        }
    }
    image::RgbImage::from_raw(w, h, out).unwrap_or_else(|| image::RgbImage::new(w, h))
}

#[cfg(feature = "decode")]
fn normalize_and_fit_dynamic(
    dyn_img: image::DynamicImage,
    width: u16,
    height: u16,
    transform: SourceTransform,
) -> Result<NormalizedImage, PhotoError> {
    use image::imageops::{rotate180, rotate270, rotate90};

    if width == 0 || height == 0 {
        return Err(PhotoError::ZeroDimension);
    }
    let rgba = dyn_img.to_rgba8();
    let rgb = composite_rgba_over_background(&rgba, transform.background_rgb);
    let rgb = match transform.device_rotation.combine(transform.user_rotation) {
        Rotation::Deg0 => rgb,
        Rotation::Deg90 => rotate90(&rgb),
        Rotation::Deg180 => rotate180(&rgb),
        Rotation::Deg270 => rotate270(&rgb),
    };
    let (src_w, src_h) = rgb.dimensions();
    if src_w == 0 || src_h == 0 {
        return Err(PhotoError::ZeroDimension);
    }

    let fitted = fit_dynamic_rgb(
        rgb,
        u32::from(width),
        u32::from(height),
        transform.fit,
        transform.background_rgb,
    );
    let sha256 = Sha256::digest(&fitted).into();
    Ok(NormalizedImage {
        width,
        height,
        rgb: fitted,
        sha256,
    })
}

#[cfg(feature = "decode")]
fn fit_dynamic_rgb(
    rgb: image::RgbImage,
    dst_w: u32,
    dst_h: u32,
    fit: FitMode,
    background_rgb: [u8; 3],
) -> Vec<u8> {
    let (src_w, src_h) = rgb.dimensions();
    if src_w == dst_w && src_h == dst_h {
        return rgb.into_raw();
    }
    match fit {
        FitMode::Stretch => {
            image::imageops::resize(&rgb, dst_w, dst_h, image::imageops::FilterType::Lanczos3)
                .into_raw()
        }
        FitMode::Cover => fit_dynamic_cover(&rgb, dst_w, dst_h).into_raw(),
        FitMode::Contain => fit_dynamic_contain(&rgb, dst_w, dst_h, background_rgb).into_raw(),
    }
}

#[cfg(feature = "decode")]
fn fit_dynamic_cover(rgb: &image::RgbImage, dst_w: u32, dst_h: u32) -> image::RgbImage {
    let (src_w, src_h) = rgb.dimensions();
    // Crop the source to the target aspect ratio before resizing so extreme aspect
    // ratios (e.g. 1x16384) never trigger an unbounded intermediate allocation.
    let (crop_w, crop_h) = if src_w as u64 * dst_h as u64 > dst_w as u64 * src_h as u64 {
        let cw = ((src_h as f64 * dst_w as f64 / dst_h as f64).round() as u32).clamp(1, src_w);
        (cw, src_h)
    } else {
        let ch = ((src_w as f64 * dst_h as f64 / dst_w as f64).round() as u32).clamp(1, src_h);
        (src_w, ch)
    };
    let crop_x = (src_w - crop_w) / 2;
    let crop_y = (src_h - crop_h) / 2;
    let cropped = image::imageops::crop_imm(rgb, crop_x, crop_y, crop_w, crop_h);
    image::imageops::resize(
        &cropped.to_image(),
        dst_w,
        dst_h,
        image::imageops::FilterType::Lanczos3,
    )
}

#[cfg(feature = "decode")]
fn fit_dynamic_contain(
    rgb: &image::RgbImage,
    dst_w: u32,
    dst_h: u32,
    background_rgb: [u8; 3],
) -> image::RgbImage {
    let (src_w, src_h) = rgb.dimensions();
    let scale = (dst_w as f64 / src_w as f64).min(dst_h as f64 / src_h as f64);
    let scaled_w = ((src_w as f64 * scale).round() as u32).clamp(1, dst_w);
    let scaled_h = ((src_h as f64 * scale).round() as u32).clamp(1, dst_h);
    let resized = image::imageops::resize(
        rgb,
        scaled_w,
        scaled_h,
        image::imageops::FilterType::Lanczos3,
    );
    let mut canvas = image::RgbImage::from_pixel(dst_w, dst_h, image::Rgb(background_rgb));
    let offset_x = i64::from((dst_w - scaled_w) / 2);
    let offset_y = i64::from((dst_h - scaled_h) / 2);
    image::imageops::overlay(&mut canvas, &resized, offset_x, offset_y);
    canvas
}

#[cfg(feature = "decode")]
fn build_image_limits(limits: DecodeLimits) -> image::Limits {
    let mut lim = image::Limits::default();
    lim.max_image_width = Some(limits.max_width);
    lim.max_image_height = Some(limits.max_height);
    lim.max_alloc = Some(limits.max_alloc_bytes);
    lim
}

#[cfg(feature = "decode")]
fn decode_oriented_image<R: std::io::BufRead + std::io::Seek>(
    reader: image::ImageReader<R>,
    path_label: &str,
) -> Result<image::DynamicImage, PhotoError> {
    use image::ImageDecoder as _;

    let mut decoder = reader.into_decoder().map_err(|e| PhotoError::ImageDecode {
        path: path_label.to_owned(),
        reason: e.to_string(),
    })?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut dyn_img =
        image::DynamicImage::from_decoder(decoder).map_err(|e| PhotoError::ImageDecode {
            path: path_label.to_owned(),
            reason: e.to_string(),
        })?;
    dyn_img.apply_orientation(orientation);
    Ok(dyn_img)
}

/// Decode encoded image bytes (`PNG`, `JPEG`, `BMP`, `WebP`) under explicit dimension
/// and allocation bounds, composite alpha over `transform.background_rgb`, rotate, and fit.
#[cfg(feature = "decode")]
pub fn decode_and_fit_bytes(
    bytes: &[u8],
    width: u16,
    height: u16,
    transform: SourceTransform,
    limits: DecodeLimits,
) -> Result<NormalizedImage, PhotoError> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| PhotoError::ImageDecode {
            path: "<memory>".to_owned(),
            reason: e.to_string(),
        })?;
    reader.limits(build_image_limits(limits));
    let dyn_img = decode_oriented_image(reader, "<memory>")?;
    normalize_and_fit_dynamic(dyn_img, width, height, transform)
}

/// Decode an image file under explicit dimension/allocation bounds, composite alpha,
/// apply device + user rotation, and fit to `width × height` RGB24.
#[cfg(feature = "decode")]
pub fn decode_and_fit_image_with(
    path: &Path,
    width: u16,
    height: u16,
    transform: SourceTransform,
    limits: DecodeLimits,
) -> Result<NormalizedImage, PhotoError> {
    let path_str = path.display().to_string();
    let mut reader = image::ImageReader::open(path)
        .map_err(|e| PhotoError::ImageDecode {
            path: path_str.clone(),
            reason: e.to_string(),
        })?
        .with_guessed_format()
        .map_err(|e| PhotoError::ImageDecode {
            path: path_str.clone(),
            reason: e.to_string(),
        })?;
    reader.limits(build_image_limits(limits));
    let dyn_img = decode_oriented_image(reader, &path_str)?;
    normalize_and_fit_dynamic(dyn_img, width, height, transform)
}

/// Decode an image file (`PNG`, `JPEG`, `BMP`, `WebP`) and fit it to `width × height` RGB24.
#[cfg(feature = "decode")]
pub fn decode_and_fit_image(
    path: &Path,
    width: u16,
    height: u16,
    fit: FitMode,
) -> Result<Vec<u8>, PhotoError> {
    let transform = SourceTransform {
        fit,
        ..SourceTransform::default()
    };
    decode_and_fit_image_with(path, width, height, transform, DecodeLimits::default())
        .map(|img| img.rgb)
}

/// Decode encoded image bytes under bounded limits, normalize/rotate/fit, and dither.
#[cfg(feature = "decode")]
pub fn dither_image_bytes(
    bytes: &[u8],
    width: u16,
    height: u16,
    transform: SourceTransform,
    limits: DecodeLimits,
    palette: &DisplayPalette,
    settings: &RenderSettings,
) -> Result<(NormalizedImage, RenderResult), PhotoError> {
    let norm = decode_and_fit_bytes(bytes, width, height, transform, limits)?;
    let rendered = dither_rgb(width, height, &norm.rgb, palette, settings)?;
    Ok((norm, rendered))
}

/// Decode an image file with full transform/limits, returning both the normalized source
/// (including its SHA-256) and the dithered result.
#[cfg(feature = "decode")]
pub fn dither_image_file_with(
    path: &Path,
    width: u16,
    height: u16,
    transform: SourceTransform,
    limits: DecodeLimits,
    palette: &DisplayPalette,
    settings: &RenderSettings,
) -> Result<(NormalizedImage, RenderResult), PhotoError> {
    let norm = decode_and_fit_image_with(path, width, height, transform, limits)?;
    let rendered = dither_rgb(width, height, &norm.rgb, palette, settings)?;
    Ok((norm, rendered))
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
    UnknownTonePreset(String),
    UnknownFitMode(String),
    UnknownRotation(String),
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
            Self::UnknownTonePreset(name) => write!(f, "unknown tone preset '{name}'"),
            Self::UnknownFitMode(name) => write!(f, "unknown fit mode '{name}'"),
            Self::UnknownRotation(name) => {
                write!(f, "unknown rotation '{name}' (expected 0, 90, 180, or 270)")
            }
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
#[path = "tests.rs"]
mod tests;
