//! Host-only photo dithering adapter over `epaper-dithering-core` (`OD-122`).
//!
//! This crate isolates `epaper-dithering-core`, `rayon`, floating-point color
//! math, and optional image decoding (`image`) from the `no_std` embedded
//! crates (`od-proto`, `od-imaging`). All public types belong to `od-photo` and
//! `od-imaging`; third-party types are never exposed in the public API.

pub mod crop;

pub use crop::{
    analyze_saliency_ratio_rgb, analyze_saliency_rgb, apply_exif_orientation_rgb,
    cover_crop_fraction, prepare_oriented_rgb, smart_crop_and_dither_rgb, smart_crop_rgb,
    AspectPreset, CropRect, SaliencyFocus, SmartCropTransform,
};
#[cfg(feature = "decode")]
pub use crop::{decode_and_smart_crop_bytes, dither_smart_crop_bytes};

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
            anchor: core.anchor,
            snap: core.snap,
            refine_dithering: false,
            dbs_max_passes: None,
        }
    }
}

impl RenderSettings {
    /// Validate that floating-point parameters are finite and non-negative.
    pub fn validate(&self) -> Result<(), PhotoError> {
        let checks = [
            ("exposure", self.exposure),
            ("contrast", self.contrast),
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
            other => return Err(PhotoError::UnknownBuiltinPalette(other.to_owned())),
        };
        Self::from_json(name, scheme, json)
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
            let d50 = Lab {
                l: f64::from(entry.l_x100) / 100.0,
                a: f64::from(entry.a_x100) / 100.0,
                b: f64::from(entry.b_x100) / 100.0,
            };
            let d65 = relative_to_d65(d50, WhitePoint::D50);
            json.push_str(&format!(
                "{{\"appearance\":[{},{},{}],\"name\":\"{name}\",\"nominal\":\"{nominal}\"}}",
                d65.l, d65.a, d65.b
            ));
        }
        json.push_str("]}");
        Self::from_json(id, scheme, &json)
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

    let adjusted_buf;
    let dither_input = if settings.auto_contrast || (settings.contrast - 1.0).abs() > f64::EPSILON {
        adjusted_buf = apply_tone_adjustments(rgb, settings);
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
        settings.contrast,
        settings.saturation,
        settings.shadows,
        settings.highlights,
        settings.tone,
        settings.gamut,
    ] {
        hasher.update(canonical_f64_bits(val).to_le_bytes());
    }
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

fn srgb_u8_to_linear_lut() -> [f64; 256] {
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

fn linear_to_srgb_u8(v: f64) -> u8 {
    let c = v.clamp(0.0, 1.0);
    let srgb = if c <= 0.003_130_8 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (srgb * 255.0 + 0.5).clamp(0.0, 255.0) as u8
}

fn linear_srgb_to_oklab(r: f64, g: f64, b: f64) -> (f64, f64, f64) {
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

fn oklab_to_linear_srgb(l_ok: f64, a: f64, b: f64) -> (f64, f64, f64) {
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

fn in_unit_rgb(r: f64, g: f64, b: f64) -> bool {
    (0.0..=1.0).contains(&r) && (0.0..=1.0).contains(&g) && (0.0..=1.0).contains(&b)
}

fn oklab_to_gamut_linear_srgb(l_ok: f64, a: f64, b: f64) -> (f64, f64, f64) {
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
    // Preserve OKLab lightness and hue by scaling chroma inward to the sRGB gamut boundary.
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

/// Apply optional percentile black/white-point stretch (`auto_contrast`, 2%–98%)
/// and midtone `contrast` scaling in perceptual OKLab lightness (`L`) while
/// preserving hue and chroma.
fn apply_tone_adjustments(rgb: &[u8], settings: &RenderSettings) -> Vec<u8> {
    const HIST_BINS: usize = 1024;
    let srgb_lut = srgb_u8_to_linear_lut();
    let mut oklab_pixels = Vec::with_capacity(rgb.len() / 3);
    for px in rgb.as_chunks::<3>().0 {
        let r = srgb_lut[usize::from(px[0])];
        let g = srgb_lut[usize::from(px[1])];
        let b = srgb_lut[usize::from(px[2])];
        oklab_pixels.push(linear_srgb_to_oklab(r, g, b));
    }

    let mut lo = 0.0f64;
    let mut hi = 1.0f64;
    if settings.auto_contrast && !oklab_pixels.is_empty() {
        let mut hist = [0u64; HIST_BINS];
        let total = oklab_pixels.len() as u64;
        for &(l_ok, _, _) in &oklab_pixels {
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

    let span = hi - lo;
    let contrast = settings.contrast;
    let mut out = Vec::with_capacity(rgb.len());
    for (l_ok, a, b) in oklab_pixels {
        let stretched = ((l_ok - lo) / span).clamp(0.0, 1.0);
        let l_out = ((stretched - 0.5) * contrast + 0.5).clamp(0.0, 1.0);
        let (r, g, b_lin) = oklab_to_gamut_linear_srgb(l_out, a, b);
        out.push(linear_to_srgb_u8(r));
        out.push(linear_to_srgb_u8(g));
        out.push(linear_to_srgb_u8(b_lin));
    }
    out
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
    use image::imageops::{resize, rotate180, rotate270, rotate90, FilterType};
    use image::{Rgb, RgbImage};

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

    let dst_w = u32::from(width);
    let dst_h = u32::from(height);
    let fitted = if src_w == dst_w && src_h == dst_h {
        rgb.into_raw()
    } else {
        let out = match transform.fit {
            FitMode::Stretch => resize(&rgb, dst_w, dst_h, FilterType::Lanczos3),
            FitMode::Cover => {
                // Crop the source to the target aspect ratio before resizing so extreme aspect
                // ratios (e.g. 1x16384) never trigger an unbounded intermediate allocation.
                let (crop_w, crop_h) = if src_w as u64 * dst_h as u64 > dst_w as u64 * src_h as u64
                {
                    let cw = ((src_h as f64 * dst_w as f64 / dst_h as f64).round() as u32)
                        .clamp(1, src_w);
                    (cw, src_h)
                } else {
                    let ch = ((src_w as f64 * dst_h as f64 / dst_w as f64).round() as u32)
                        .clamp(1, src_h);
                    (src_w, ch)
                };
                let crop_x = (src_w - crop_w) / 2;
                let crop_y = (src_h - crop_h) / 2;
                let cropped = image::imageops::crop_imm(&rgb, crop_x, crop_y, crop_w, crop_h);
                resize(&cropped.to_image(), dst_w, dst_h, FilterType::Lanczos3)
            }
            FitMode::Contain => {
                let scale = (dst_w as f64 / src_w as f64).min(dst_h as f64 / src_h as f64);
                let scaled_w = ((src_w as f64 * scale).round() as u32).clamp(1, dst_w);
                let scaled_h = ((src_h as f64 * scale).round() as u32).clamp(1, dst_h);
                let resized = resize(&rgb, scaled_w, scaled_h, FilterType::Lanczos3);
                let mut canvas = RgbImage::from_pixel(dst_w, dst_h, Rgb(transform.background_rgb));
                let offset_x = i64::from((dst_w - scaled_w) / 2);
                let offset_y = i64::from((dst_h - scaled_h) / 2);
                image::imageops::overlay(&mut canvas, &resized, offset_x, offset_y);
                canvas
            }
        };
        out.into_raw()
    };

    let sha256 = Sha256::digest(&fitted).into();
    Ok(NormalizedImage {
        width,
        height,
        rgb: fitted,
        sha256,
    })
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

    #[test]
    fn golden_matrix_covers_every_palette_and_every_algorithm() {
        let rgb = sample_asymmetric_5x3_rgb();
        let palettes = [
            DisplayPalette::builtin(ColorScheme::Mono1Bpp).unwrap(),
            DisplayPalette::builtin(ColorScheme::BwrDualPlane).unwrap(),
            DisplayPalette::builtin(ColorScheme::BwyDualPlane).unwrap(),
            DisplayPalette::builtin(ColorScheme::Bwry2Bpp).unwrap(),
            DisplayPalette::builtin(ColorScheme::Spectra6Nibble).unwrap(),
            DisplayPalette::builtin(ColorScheme::Gray4Bpp2).unwrap(),
            DisplayPalette::builtin_by_name("ideal_grayscale4").unwrap(),
            DisplayPalette::builtin(ColorScheme::Gray16Bpp4).unwrap(),
            DisplayPalette::builtin(ColorScheme::SevenColor).unwrap(),
        ];
        let algorithms = [
            DitherAlgorithm::None,
            DitherAlgorithm::Burkes,
            DitherAlgorithm::Ordered,
            DitherAlgorithm::FloydSteinberg,
            DitherAlgorithm::Atkinson,
            DitherAlgorithm::Stucki,
            DitherAlgorithm::Sierra,
            DitherAlgorithm::SierraLite,
            DitherAlgorithm::JarvisJudiceNinke,
            DitherAlgorithm::Dizzy,
        ];
        for pal in &palettes {
            let max_idx = pal.provenance().scheme.palette_len();
            for &algo in &algorithms {
                let settings = RenderSettings {
                    algorithm: algo,
                    ..Default::default()
                };
                let res = dither_rgb(5, 3, &rgb, pal, &settings).unwrap();
                assert_eq!(res.canonical_pixels.len(), 15);
                assert_eq!(res.preview_rgb.len(), 45);
                assert!(
                    res.canonical_pixels.iter().all(|&px| px < max_idx),
                    "out-of-range canonical index for {} / {algo}",
                    pal.provenance().id
                );
                let packed = res.pack_with_layout(FrameLayout::default()).unwrap();
                assert_eq!(
                    packed.len(),
                    pal.provenance().scheme.required_len(5, 3).unwrap()
                );
            }
        }
    }

    #[test]
    fn calibration_palette_and_auto_contrast_stretch_midtones() {
        let entries = [
            CalibrationEntry {
                code: 3,
                l_x100: 1800,
                a_x100: 0,
                b_x100: 0,
            },
            CalibrationEntry {
                code: 1,
                l_x100: 5200,
                a_x100: 0,
                b_x100: 0,
            },
            CalibrationEntry {
                code: 2,
                l_x100: 7600,
                a_x100: 0,
                b_x100: 0,
            },
            CalibrationEntry {
                code: 0,
                l_x100: 10000,
                a_x100: 0,
                b_x100: 0,
            },
        ];
        let cal = DisplayPalette::from_calibration(
            "x4_cal_gray4",
            ColorScheme::Gray4Bpp2,
            true,
            &entries,
        )
        .unwrap();
        assert!(cal.provenance().measured);

        // Low-contrast 8x2 gradient spanning only [80..=170].
        let mut rgb = Vec::with_capacity(16 * 3);
        for i in 0..16u8 {
            let v = 80 + i * 6;
            rgb.extend_from_slice(&[v, v, v]);
        }
        let plain = dither_rgb(
            8,
            2,
            &rgb,
            &cal,
            &RenderSettings {
                algorithm: DitherAlgorithm::None,
                ..Default::default()
            },
        )
        .unwrap();
        let stretched = dither_rgb(
            8,
            2,
            &rgb,
            &cal,
            &RenderSettings {
                algorithm: DitherAlgorithm::None,
                auto_contrast: true,
                contrast: 1.2,
                ..Default::default()
            },
        )
        .unwrap();
        assert_ne!(plain.fingerprint, stretched.fingerprint);
        // Auto-contrast pulls dark end (80) down to canonical black (0) and bright end (170) to white (3).
        assert_eq!(stretched.canonical_pixels[0], 0);
        assert_eq!(*stretched.canonical_pixels.last().unwrap(), 3);
    }

    #[test]
    fn oklab_tone_adjustments_preserve_hue_and_neutral_gray() {
        let srgb_lut = srgb_u8_to_linear_lut();
        let settings = RenderSettings {
            contrast: 1.4,
            auto_contrast: false,
            ..Default::default()
        };

        // Neutral gray must remain neutral (R == G == B), with darks (< L=0.5) darkened and lights (> L=0.5) lightened.
        let gray_out = apply_tone_adjustments(&[70, 70, 70, 180, 180, 180], &settings);
        assert_eq!(gray_out[0], gray_out[1]);
        assert_eq!(gray_out[1], gray_out[2]);
        assert_eq!(gray_out[3], gray_out[4]);
        assert_eq!(gray_out[4], gray_out[5]);
        assert!(gray_out[0] < 70);
        assert!(gray_out[3] > 180);

        // Chromatic colors (terracotta and blue) must preserve OKLab hue atan2(b, a).
        for src in [[168u8, 108, 76], [80u8, 110, 180]] {
            let out = apply_tone_adjustments(&src, &settings);
            let (l_in, a_in, b_in) = linear_srgb_to_oklab(
                srgb_lut[usize::from(src[0])],
                srgb_lut[usize::from(src[1])],
                srgb_lut[usize::from(src[2])],
            );
            let (l_out, a_out, b_out) = linear_srgb_to_oklab(
                srgb_lut[usize::from(out[0])],
                srgb_lut[usize::from(out[1])],
                srgb_lut[usize::from(out[2])],
            );
            let hue_diff = (b_in.atan2(a_in) - b_out.atan2(a_out)).abs();
            assert!(
                hue_diff < 0.03,
                "OKLab hue drifted by {hue_diff} rad for {src:?} -> {out:?}"
            );
            // Lightness moved away from 0.5 when contrast = 1.4.
            assert!((l_out - 0.5).abs() >= (l_in - 0.5).abs() - 0.01);
        }
    }

    #[cfg(feature = "decode")]
    #[test]
    fn bounded_decode_normalizes_alpha_rotates_and_enforces_limits() {
        // 4x2 RGBA PNG: top-left opaque red, top-right transparent (must composite over bg).
        let mut rgba = image::RgbaImage::new(4, 2);
        for (x, y, px) in rgba.enumerate_pixels_mut() {
            *px = if x == 0 && y == 0 {
                image::Rgba([0, 0, 0, 255])
            } else {
                image::Rgba([0, 0, 0, 0])
            };
        }
        let mut png_bytes = Vec::new();
        image::DynamicImage::ImageRgba8(rgba)
            .write_to(
                &mut std::io::Cursor::new(&mut png_bytes),
                image::ImageFormat::Png,
            )
            .expect("encode png");

        // Enforce max_width = 2 rejects 4x2 PNG cleanly.
        let tight = DecodeLimits {
            max_width: 2,
            max_height: 2,
            max_alloc_bytes: 1024 * 1024,
        };
        assert!(matches!(
            decode_and_fit_bytes(&png_bytes, 2, 4, SourceTransform::default(), tight),
            Err(PhotoError::ImageDecode { .. })
        ));

        // Rotate 90 deg CW: 4x2 becomes 2x4; (0,0) black moves to top-right (1,0), transparent -> white.
        let transform = SourceTransform {
            device_rotation: Rotation::Deg0,
            user_rotation: Rotation::Deg90,
            fit: FitMode::Stretch,
            background_rgb: [255, 255, 255],
        };
        let norm =
            decode_and_fit_bytes(&png_bytes, 2, 4, transform, DecodeLimits::default()).unwrap();
        assert_eq!(&norm.rgb[0..3], &[255, 255, 255]); // (0,0) white
        assert_eq!(&norm.rgb[3..6], &[0, 0, 0]); // (1,0) rotated black

        // Also verify real JPEG decode path.
        let mut jpg_bytes = Vec::new();
        let jpg_src = image::RgbImage::from_pixel(6, 4, image::Rgb([120, 120, 120]));
        image::DynamicImage::ImageRgb8(jpg_src)
            .write_to(
                &mut std::io::Cursor::new(&mut jpg_bytes),
                image::ImageFormat::Jpeg,
            )
            .expect("encode jpeg");
        let mono = DisplayPalette::builtin(ColorScheme::Mono1Bpp).unwrap();
        let (norm_jpg, res_jpg) = dither_image_bytes(
            &jpg_bytes,
            9,
            3,
            SourceTransform {
                fit: FitMode::Contain,
                ..SourceTransform::default()
            },
            DecodeLimits::default(),
            &mono,
            &RenderSettings {
                algorithm: DitherAlgorithm::Ordered,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(norm_jpg.rgb.len(), 9 * 3 * 3);
        assert_eq!(res_jpg.canonical_pixels.len(), 27);
    }

    #[test]
    fn calibration_spectra6_maps_panel_codes_and_adapts_d50_to_d65() {
        // Spectra 6 panel codes: 0=black, 1=white, 2=yellow, 3=red, 5=blue, 6=green.
        // Deliberately pass green (6) and blue (5) out of canonical order to verify code mapping.
        let entries = [
            CalibrationEntry {
                code: 0,
                l_x100: 2500,
                a_x100: 1500,
                b_x100: -1300,
            },
            CalibrationEntry {
                code: 1,
                l_x100: 10000,
                a_x100: 0,
                b_x100: 0,
            },
            CalibrationEntry {
                code: 2,
                l_x100: 9700,
                a_x100: -1200,
                b_x100: 9500,
            },
            CalibrationEntry {
                code: 3,
                l_x100: 4200,
                a_x100: 5300,
                b_x100: 3800,
            },
            CalibrationEntry {
                code: 6,
                l_x100: 5200,
                a_x100: -3100,
                b_x100: 900,
            },
            CalibrationEntry {
                code: 5,
                l_x100: 5100,
                a_x100: 600,
                b_x100: -5200,
            },
        ];
        let pal = DisplayPalette::from_calibration(
            "test-spectra6-0xb0",
            ColorScheme::Spectra6Nibble,
            true,
            &entries,
        )
        .unwrap();
        let preview = pal.canonical_preview_srgb();
        assert_eq!(preview.len(), 6);
        // Canonical index 1 (white) remains pure white after D50 -> D65 Bradford adaptation.
        assert_eq!(preview[1], [255, 255, 255]);
        // Canonical index 4 (panel code 5 = blue) has B > R and B > G.
        assert!(preview[4][2] > preview[4][0] && preview[4][2] > preview[4][1]);
        // Canonical index 5 (panel code 6 = green) has G > R and G > B.
        assert!(preview[5][1] > preview[5][0] && preview[5][1] > preview[5][2]);
    }

    #[cfg(feature = "decode")]
    #[test]
    fn decode_and_fit_bytes_applies_exif_orientation_rotate90() {
        // 4x2 image where top row is black and bottom row is white; with EXIF Orientation=6
        // (Rotate90 CW), it becomes 2x4 with the black column on the right (x=1) and white on left (x=0).
        let mut src = image::RgbImage::new(4, 2);
        for y in 0..2 {
            for x in 0..4 {
                let px = if y == 0 { [0, 0, 0] } else { [255, 255, 255] };
                src.put_pixel(x, y, image::Rgb(px));
            }
        }
        let mut raw_jpg = Vec::new();
        src.write_to(
            &mut std::io::Cursor::new(&mut raw_jpg),
            image::ImageFormat::Jpeg,
        )
        .expect("encode jpeg");
        // Insert a minimal JPEG APP1 Exif segment right after SOI (0xFF 0xD8) with Orientation = 6.
        let tiff_exif: [u8; 26] = [
            b'M', b'M', 0x00, 0x2A, 0x00, 0x00, 0x00, 0x08, // TIFF header, IFD0 at offset 8
            0x00, 0x01, // 1 IFD entry
            0x01, 0x12, 0x00, 0x03, 0x00, 0x00, 0x00, 0x01, 0x00, 0x06, 0x00,
            0x00, // Orientation=6
            0x00, 0x00, 0x00, 0x00, // next IFD = 0
        ];
        let seg_len = (2 + 6 + tiff_exif.len()) as u16;
        let mut exif_jpg = Vec::with_capacity(raw_jpg.len() + usize::from(seg_len) + 2);
        exif_jpg.extend_from_slice(&raw_jpg[..2]); // FF D8
        exif_jpg.extend_from_slice(&[0xFF, 0xE1]);
        exif_jpg.extend_from_slice(&seg_len.to_be_bytes());
        exif_jpg.extend_from_slice(b"Exif\0\0");
        exif_jpg.extend_from_slice(&tiff_exif);
        exif_jpg.extend_from_slice(&raw_jpg[2..]);

        let norm = decode_and_fit_bytes(
            &exif_jpg,
            2,
            4,
            SourceTransform {
                fit: FitMode::Stretch,
                ..SourceTransform::default()
            },
            DecodeLimits::default(),
        )
        .unwrap();
        // Left pixel (x=0, y=0) should be white (~255), right pixel (x=1, y=0) should be black (~0).
        assert!(
            norm.rgb[0] > 200,
            "expected left column white, got {}",
            norm.rgb[0]
        );
        assert!(
            norm.rgb[3] < 55,
            "expected right column black, got {}",
            norm.rgb[3]
        );
    }

    #[cfg(feature = "decode")]
    #[test]
    fn cover_extreme_aspect_ratio_does_not_oom() {
        let dyn_img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            1,
            16_384,
            image::Rgb([42, 84, 126]),
        ));
        let norm = normalize_and_fit_dynamic(
            dyn_img,
            100,
            100,
            SourceTransform {
                fit: FitMode::Cover,
                ..SourceTransform::default()
            },
        )
        .unwrap();
        assert_eq!(norm.width, 100);
        assert_eq!(norm.height, 100);
        assert_eq!(norm.rgb.len(), 100 * 100 * 3);
    }
}
