//! Isolated experimental halftoning algorithms for OpenDisplay Studio A/B testing.
//!
//! All methods share [`preprocess::preprocess_rgba`] so tone, gamma, skin-safe
//! vibrance, unsharp mask, and gallery matte framing are apples-to-apples across
//! algorithms, and all return a validated [`od_photo::RenderResult`].

mod blue_noise;
mod color;
mod edge_diffusion;
mod fast_dbs;
mod fisher_rao;
pub mod preprocess;
mod simplex;
mod superdither;

#[cfg(test)]
mod tests;

use std::fmt;
use std::str::FromStr;

use od_photo::{dither_rgba, DisplayPalette, DitherAlgorithm, RenderResult, RenderSettings};
use serde::{Deserialize, Serialize};

use crate::color::{build_render_result, rgba_to_ycc, PaletteModel};

/// Experimental halftoning algorithm selector (stable string IDs).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LabMethod {
    /// Stock `od-photo` Atkinson + DBS (`dbs_passes`) with shared OKLab preprocess.
    BaselineAtkinsonDbs,
    /// Minimum-brightness-variance gamut simplex projection + 64×64 blue-noise rank matrix.
    #[default]
    SimplexBlueNoise,
    /// Structure-tensor edge-aligned error diffusion constrained to local gamut simplex.
    EdgeAlignedDiffusion,
    /// Smooth Fisher-Rao natural gradient / entropic mirror-descent on $\Delta^K$ + blue-noise rounding.
    FisherRaoManifold,
    /// Fast `f32` separable `c_pe` correlation + active-set dirty tracking + edge-preserving DBS.
    FastEdgeDbs,
    /// Superdither v1: Sobolev + Weber-Fechner + Yule-Nielsen 5-site DBS with metameric tunneling.
    SuperditherV1,
    /// Complete Superdither (A1–A6): CAM16-UCS 3×3 tensor + screened-Poisson + full Sobolev DBS.
    SuperditherFinal,
}

impl LabMethod {
    /// Stable `snake_case` identifier used across FFI, CLI, and Studio UI.
    pub const fn id(self) -> &'static str {
        match self {
            Self::BaselineAtkinsonDbs => "baseline_atkinson_dbs",
            Self::SimplexBlueNoise => "simplex_blue_noise",
            Self::EdgeAlignedDiffusion => "edge_aligned_diffusion",
            Self::FisherRaoManifold => "fisher_rao_manifold",
            Self::FastEdgeDbs => "fast_edge_dbs",
            Self::SuperditherV1 => "superdither_v1",
            Self::SuperditherFinal => "superdither_final",
        }
    }

    /// Parse a stable string identifier into a [`LabMethod`].
    pub fn from_id(id: &str) -> Result<Self, LabError> {
        match id {
            "baseline_atkinson_dbs" => Ok(Self::BaselineAtkinsonDbs),
            "simplex_blue_noise" => Ok(Self::SimplexBlueNoise),
            "edge_aligned_diffusion" => Ok(Self::EdgeAlignedDiffusion),
            "fisher_rao_manifold" => Ok(Self::FisherRaoManifold),
            "fast_edge_dbs" => Ok(Self::FastEdgeDbs),
            "superdither_v1" => Ok(Self::SuperditherV1),
            "superdither_final" => Ok(Self::SuperditherFinal),
            other => Err(LabError::UnknownMethod(other.to_owned())),
        }
    }
}

impl fmt::Display for LabMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

impl FromStr for LabMethod {
    type Err = LabError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_id(s)
    }
}

/// Static descriptor for one experimental halftoning method (Rust SSOT for UI selectors).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LabMethodInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub summary: &'static str,
}

const ALL_METHODS: &[LabMethodInfo] = &[
    LabMethodInfo {
        id: LabMethod::BaselineAtkinsonDbs.id(),
        name: "Baseline Atkinson + DBS",
        summary: "Stock od-photo Atkinson diffusion + DBS refinement over shared OKLab preprocessing.",
    },
    LabMethodInfo {
        id: LabMethod::SimplexBlueNoise.id(),
        name: "Simplex Blue Noise",
        summary: "Minimum-brightness-variance gamut simplex projection with O(1) 64x64 blue-noise thresholding.",
    },
    LabMethodInfo {
        id: LabMethod::EdgeAlignedDiffusion.id(),
        name: "Edge-Aligned Diffusion",
        summary: "Structure-tensor edge-steered error diffusion constrained to the local gamut simplex.",
    },
    LabMethodInfo {
        id: LabMethod::FisherRaoManifold.id(),
        name: "Fisher-Rao Manifold",
        summary: "Entropic mirror-descent on the ink simplex with separable HVS eye-model blur and blue-noise rounding.",
    },
    LabMethodInfo {
        id: LabMethod::FastEdgeDbs.id(),
        name: "Fast Edge DBS",
        summary: "Separable f32 correlation DBS with active-set dirty tracking and edge-preserving luminance weight.",
    },
    LabMethodInfo {
        id: LabMethod::SuperditherV1.id(),
        name: "Superdither v1",
        summary: "Sobolev + Weber-Fechner + Yule-Nielsen DBS",
    },
    LabMethodInfo {
        id: LabMethod::SuperditherFinal.id(),
        name: "Superdither Final (A1–A6)",
        summary: "CAM16-UCS 3x3 + Screened-Poisson + Sobolev DBS",
    },
];

/// Single source of truth for all experimental halftoning methods.
pub fn all_methods() -> &'static [LabMethodInfo] {
    ALL_METHODS
}

/// Shared perceptual pre-processing and halftoning tuning parameters.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LabTuneParams {
    pub gamma: f32,
    pub vibrance: f32,
    pub sharpen: f32,
    pub contrast: f32,
    pub auto_contrast: bool,
    pub edge_weight: f32,
    pub dbs_passes: u8,
    pub matte_px: u16,
}

impl Default for LabTuneParams {
    fn default() -> Self {
        Self {
            gamma: 1.0,
            vibrance: 1.0,
            sharpen: 0.0,
            contrast: 1.0,
            auto_contrast: false,
            edge_weight: 0.5,
            dbs_passes: 2,
            matte_px: 0,
        }
    }
}

impl LabTuneParams {
    /// Validate that all floating-point tuning parameters are finite and in range.
    pub fn validate(&self) -> Result<(), LabError> {
        if !self.gamma.is_finite() || self.gamma <= 0.0 {
            return Err(LabError::InvalidParam {
                name: "gamma",
                reason: "must be finite and > 0.0",
            });
        }
        let non_neg = [
            ("vibrance", self.vibrance),
            ("sharpen", self.sharpen),
            ("contrast", self.contrast),
            ("edge_weight", self.edge_weight),
        ];
        for (name, val) in non_neg {
            if !val.is_finite() || val < 0.0 {
                return Err(LabError::InvalidParam {
                    name,
                    reason: "must be finite and >= 0.0",
                });
            }
        }
        Ok(())
    }
}

/// Result of running one halftoning experiment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LabRenderOutput {
    pub result: RenderResult,
    pub elapsed_ms: u32,
    pub method: LabMethod,
    pub notes: String,
}

/// Errors returned by [`run_experiment`] or [`LabMethod::from_id`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LabError {
    ZeroDimension,
    DimensionOverflow,
    InvalidRgbaLength {
        expected: usize,
        actual: usize,
    },
    UnknownMethod(String),
    InvalidParam {
        name: &'static str,
        reason: &'static str,
    },
    Photo(String),
    Internal(String),
}

impl fmt::Display for LabError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroDimension => f.write_str("image width and height must be non-zero"),
            Self::DimensionOverflow => f.write_str("image dimensions overflow buffer size"),
            Self::InvalidRgbaLength { expected, actual } => {
                write!(
                    f,
                    "invalid RGBA length: expected {expected} bytes, got {actual}"
                )
            }
            Self::UnknownMethod(id) => write!(f, "unknown dither lab method '{id}'"),
            Self::InvalidParam { name, reason } => {
                write!(f, "invalid parameter '{name}': {reason}")
            }
            Self::Photo(msg) => write!(f, "od-photo error: {msg}"),
            Self::Internal(msg) => write!(f, "dither lab internal error: {msg}"),
        }
    }
}

impl std::error::Error for LabError {}

/// Execute one experimental halftoning method over an RGBA8888 image and
/// validated [`DisplayPalette`].
pub fn run_experiment(
    width: u16,
    height: u16,
    rgba: &[u8],
    palette: &DisplayPalette,
    method: LabMethod,
    params: &LabTuneParams,
) -> Result<LabRenderOutput, LabError> {
    if width == 0 || height == 0 {
        return Err(LabError::ZeroDimension);
    }
    params.validate()?;
    let expected_rgba = usize::from(width)
        .checked_mul(usize::from(height))
        .and_then(|px| px.checked_mul(4))
        .ok_or(LabError::DimensionOverflow)?;
    if rgba.len() != expected_rgba {
        return Err(LabError::InvalidRgbaLength {
            expected: expected_rgba,
            actual: rgba.len(),
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    let start = std::time::Instant::now();

    let pre = preprocess::preprocess_rgba(width, height, rgba, params);
    let w = usize::from(width);
    let h = usize::from(height);

    let (result, notes) = match method {
        LabMethod::BaselineAtkinsonDbs => {
            let settings = RenderSettings {
                algorithm: DitherAlgorithm::Atkinson,
                contrast: 1.0,
                auto_contrast: false,
                tone: 0.0,
                gamut: 0.0,
                refine_dithering: params.dbs_passes > 0,
                dbs_max_passes: Some(u32::from(params.dbs_passes)),
                ..RenderSettings::default()
            };
            let res = dither_rgba(width, height, &pre, palette, &settings)
                .map_err(|e| LabError::Photo(e.to_string()))?;
            let notes = format!("od-photo Atkinson + DBS (passes={})", params.dbs_passes);
            (res, notes)
        }
        LabMethod::SimplexBlueNoise => {
            let model = PaletteModel::from_palette(palette);
            let ycc = rgba_to_ycc(&pre);
            let canonical = simplex::dither_simplex_blue_noise(w, h, &ycc, &model);
            let res = build_render_result(width, height, palette, method, params, canonical)?;
            (
                res,
                "MBVQ simplex + 64x64 void-and-cluster blue noise".to_owned(),
            )
        }
        LabMethod::EdgeAlignedDiffusion => {
            let model = PaletteModel::from_palette(palette);
            let ycc = rgba_to_ycc(&pre);
            let canonical =
                edge_diffusion::dither_edge_aligned(w, h, &ycc, &model, params.edge_weight);
            let res = build_render_result(width, height, palette, method, params, canonical)?;
            let notes = format!(
                "structure-tensor edge diffusion (w={:.2})",
                params.edge_weight
            );
            (res, notes)
        }
        LabMethod::FisherRaoManifold => {
            let model = PaletteModel::from_palette(palette);
            let ycc = rgba_to_ycc(&pre);
            let canonical = fisher_rao::dither_fisher_rao(w, h, &ycc, &model, params.edge_weight);
            let res = build_render_result(width, height, palette, method, params, canonical)?;
            let notes = format!("Fisher-Rao mirror-descent (w={:.2})", params.edge_weight);
            (res, notes)
        }
        LabMethod::FastEdgeDbs => {
            let model = PaletteModel::from_palette(palette);
            let ycc = rgba_to_ycc(&pre);
            let canonical = fast_dbs::dither_fast_edge_dbs(
                w,
                h,
                &ycc,
                &model,
                params.edge_weight,
                params.dbs_passes,
            );
            let res = build_render_result(width, height, palette, method, params, canonical)?;
            let notes = format!(
                "fast active-set edge DBS (passes={}, w={:.2})",
                params.dbs_passes, params.edge_weight
            );
            (res, notes)
        }
        LabMethod::SuperditherV1 => {
            let canonical = superdither::dither_superdither_v1(
                w,
                h,
                &pre,
                palette,
                params.edge_weight,
                params.dbs_passes,
            );
            let res = build_render_result(width, height, palette, method, params, canonical)?;
            let notes = format!(
                "Superdither v1 Sobolev+WF+YN DBS (passes={}, w={:.2})",
                params.dbs_passes, params.edge_weight
            );
            (res, notes)
        }
        LabMethod::SuperditherFinal => {
            let canonical = superdither::dither_superdither_final(
                w,
                h,
                &pre,
                palette,
                params.edge_weight,
                params.dbs_passes,
            );
            let res = build_render_result(width, height, palette, method, params, canonical)?;
            let notes = format!(
                "Superdither Final A1-A6 CAM16-UCS+Poisson+Sobolev DBS (passes={}, w={:.2})",
                params.dbs_passes.max(6),
                params.edge_weight
            );
            (res, notes)
        }
    };

    #[cfg(not(target_arch = "wasm32"))]
    let elapsed_ms = u32::try_from(start.elapsed().as_millis()).unwrap_or(u32::MAX);
    #[cfg(target_arch = "wasm32")]
    let elapsed_ms = 0u32;

    Ok(LabRenderOutput {
        result,
        elapsed_ms,
        method,
        notes,
    })
}
