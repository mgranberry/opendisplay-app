//! Reusable perceptual OKLab pre-processing shared by all `od-dither-lab` methods.
//!
//! Delegates directly to [`od_photo::tone::apply_studio_tone_rgba`] (single
//! source of truth — zero duplicated OKLab/gamma/vibrance/unsharp/matte math).

use od_photo::tone::{apply_studio_tone_rgba, ToneParams};

use crate::LabTuneParams;

/// Apply perceptual OKLab tone, gamma, skin-safe vibrance, unsharp mask, and
/// optional gallery matte border to an RGBA8888 image via `od-photo` SSOT.
pub fn preprocess_rgba(width: u16, height: u16, rgba: &[u8], params: &LabTuneParams) -> Vec<u8> {
    let tone = ToneParams {
        contrast: f64::from(params.contrast),
        auto_contrast: params.auto_contrast,
        gamma: f64::from(params.gamma),
        shadow_boost: 0.0,
        highlight_compress: 0.0,
        vibrance: f64::from(params.vibrance),
        sharpen: f64::from(params.sharpen),
        matte_px: params.matte_px,
    };
    apply_studio_tone_rgba(width, height, rgba, &tone)
}
