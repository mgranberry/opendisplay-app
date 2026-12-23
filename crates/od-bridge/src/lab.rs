//! Isolated `od-dither-lab` FRB facade for live Studio A/B halftoning experiments.
//!
//! Shares the existing bounded `PreviewSourceCache` in [`crate::api`] for
//! zero-copy slider ticks and feeds optional lab overrides into
//! [`crate::prepare::dither_upload_source`] so real BLE and LAN uploads reuse
//! the exact existing transport pipeline without duplication.

use od_dither_lab::{all_methods, run_experiment, LabMethod, LabTuneParams};
use od_imaging::ColorScheme;
use od_photo::{
    decode_and_fit_bytes, DecodeLimits, DisplayPalette, FitMode, Rotation, SourceTransform,
};

use crate::api::{hex_encode, insert_preview_source, lookup_preview_source, rgb_to_rgba};

/// Static descriptor for one experimental halftoning method (from `od-dither-lab` SSOT).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DitherLabMethodInfo {
    pub id: String,
    pub name: String,
    pub summary: String,
}

/// Tuning parameters for experimental halftoning previews and uploads.
#[derive(Clone, Debug, PartialEq)]
pub struct DitherLabParams {
    pub gamma: f32,
    pub vibrance: f32,
    pub sharpen: f32,
    pub contrast: f32,
    pub auto_contrast: bool,
    pub edge_weight: f32,
    pub dbs_passes: u8,
    pub matte_px: u16,
}

impl Default for DitherLabParams {
    fn default() -> Self {
        let d = LabTuneParams::default();
        Self {
            gamma: d.gamma,
            vibrance: d.vibrance,
            sharpen: d.sharpen,
            contrast: d.contrast,
            auto_contrast: d.auto_contrast,
            edge_weight: d.edge_weight,
            dbs_passes: d.dbs_passes,
            matte_px: d.matte_px,
        }
    }
}

impl DitherLabParams {
    pub(crate) fn to_lab_params(&self) -> LabTuneParams {
        LabTuneParams {
            gamma: self.gamma,
            vibrance: self.vibrance,
            sharpen: self.sharpen,
            contrast: self.contrast,
            auto_contrast: self.auto_contrast,
            edge_weight: self.edge_weight,
            dbs_passes: self.dbs_passes,
            matte_px: self.matte_px,
        }
    }

    /// Deterministic non-cryptographic FNV-1a fingerprint for `CompatibilityKey`.
    pub(crate) fn fnv1a_hash(&self, method_id: &str) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut mix = |bytes: &[u8]| {
            for &b in bytes {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
        };
        mix(b"lab-v1");
        mix(method_id.as_bytes());
        for v in [
            self.gamma,
            self.vibrance,
            self.sharpen,
            self.contrast,
            self.edge_weight,
        ] {
            let bits = if v == 0.0 {
                0.0f32.to_bits()
            } else {
                v.to_bits()
            };
            mix(&bits.to_le_bytes());
        }
        mix(&[u8::from(self.auto_contrast), self.dbs_passes]);
        mix(&self.matte_px.to_le_bytes());
        h.max(1)
    }
}

/// Request to render a live Dither Lab preview from a cached `source_handle`,
/// encoded image bytes (`PNG`/`JPEG`/`WebP`/`BMP`), or raw `RGBA8888`.
#[derive(Clone, Debug)]
pub struct DitherLabRenderRequest {
    pub generation: u64,
    pub width: u16,
    pub height: u16,
    pub color_scheme_wire: u8,
    pub palette_name: Option<String>,
    pub method_id: String,
    pub params: DitherLabParams,
    pub rotation_deg: u16,
    pub fit_mode: String,
    pub source_handle: Option<u64>,
    pub encoded_bytes: Vec<u8>,
    pub rgba: Vec<u8>,
}

/// Preview and timing metadata returned by [`dither_lab_render`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DitherLabRenderResponse {
    pub generation: u64,
    pub width: u16,
    pub height: u16,
    pub color_scheme_wire: u8,
    pub method_id: String,
    pub palette_id: String,
    pub palette_measured: bool,
    pub preview_rgba: Vec<u8>,
    pub source_rgba: Option<Vec<u8>>,
    pub source_handle: Option<u64>,
    pub elapsed_ms: u32,
    pub notes: String,
    pub fingerprint_hex: String,
}

/// List all experimental halftoning methods from the `od-dither-lab` SSOT.
pub fn dither_lab_list_methods() -> Vec<DitherLabMethodInfo> {
    all_methods()
        .iter()
        .map(|m| DitherLabMethodInfo {
            id: m.id.to_owned(),
            name: m.name.to_owned(),
            summary: m.summary.to_owned(),
        })
        .collect()
}

/// Render an experimental halftoning preview using `od-dither-lab`.
pub fn dither_lab_render(req: DitherLabRenderRequest) -> Result<DitherLabRenderResponse, String> {
    let scheme = ColorScheme::from_display_config(req.color_scheme_wire)
        .ok_or_else(|| format!("unsupported color_scheme_wire {}", req.color_scheme_wire))?;
    let method = LabMethod::from_id(&req.method_id).map_err(|e| e.to_string())?;
    let palette = match req.palette_name.as_deref() {
        Some(name) => DisplayPalette::builtin_by_name(name).map_err(|e| e.to_string())?,
        None => DisplayPalette::builtin(scheme).map_err(|e| e.to_string())?,
    };
    let lab_params = req.params.to_lab_params();

    let (source_buf, cached_arc, source_rgba, out_handle) = if !req.encoded_bytes.is_empty() {
        let user_rotation = match req.rotation_deg % 360 {
            0 => Rotation::Deg0,
            90 => Rotation::Deg90,
            180 => Rotation::Deg180,
            270 => Rotation::Deg270,
            other => return Err(format!("unsupported rotation_deg {other}")),
        };
        let fit = if req.fit_mode.is_empty() {
            FitMode::Cover
        } else {
            req.fit_mode
                .parse::<FitMode>()
                .map_err(|e| format!("{e:?}"))?
        };
        let transform = SourceTransform {
            device_rotation: Rotation::Deg0,
            user_rotation,
            fit,
            background_rgb: [255, 255, 255],
        };
        let norm = decode_and_fit_bytes(
            &req.encoded_bytes,
            req.width,
            req.height,
            transform,
            DecodeLimits::default(),
        )
        .map_err(|e| format!("{e:?}"))?;
        let decoded_rgba = rgb_to_rgba(&norm.rgb);
        let handle = insert_preview_source(norm.width, norm.height, decoded_rgba.clone());
        (
            Some(decoded_rgba.clone()),
            None,
            Some(decoded_rgba),
            Some(handle),
        )
    } else if !req.rgba.is_empty() {
        let expected = usize::from(req.width)
            .checked_mul(usize::from(req.height))
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| "dither lab dimensions overflow".to_owned())?;
        if req.width == 0 || req.height == 0 || req.rgba.len() != expected {
            return Err(format!(
                "invalid rgba length {}, expected {expected}",
                req.rgba.len()
            ));
        }
        let handle = match req.source_handle {
            Some(existing) => Some(existing),
            None => Some(insert_preview_source(
                req.width,
                req.height,
                req.rgba.clone(),
            )),
        };
        (None, None, None, handle)
    } else if let Some(handle) = req.source_handle {
        let (cw, ch, buf) = lookup_preview_source(handle)
            .ok_or_else(|| format!("preview source handle {handle} expired or not found"))?;
        if cw != req.width || ch != req.height {
            return Err(format!(
                "preview source handle {handle} dimensions {cw}x{ch} do not match requested {}x{}",
                req.width, req.height
            ));
        }
        (None, Some(buf), None, Some(handle))
    } else {
        return Err(
            "dither_lab_render requires encoded_bytes, rgba, or a valid source_handle".to_owned(),
        );
    };

    let rgba_slice: &[u8] = if let Some(ref buf) = source_buf {
        buf.as_slice()
    } else if let Some(ref buf) = cached_arc {
        buf.as_slice()
    } else {
        req.rgba.as_slice()
    };

    let output = run_experiment(
        req.width,
        req.height,
        rgba_slice,
        &palette,
        method,
        &lab_params,
    )
    .map_err(|e| e.to_string())?;
    let preview_rgba = output.result.preview_rgba();
    let fingerprint_hex = hex_encode(&output.result.fingerprint);

    Ok(DitherLabRenderResponse {
        generation: req.generation,
        width: output.result.width,
        height: output.result.height,
        color_scheme_wire: output.result.scheme as u8,
        method_id: output.method.id().to_owned(),
        palette_id: output.result.palette_id,
        palette_measured: palette.provenance().measured,
        preview_rgba,
        source_rgba,
        source_handle: out_handle,
        elapsed_ms: output.elapsed_ms,
        notes: output.notes,
        fingerprint_hex,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_methods_and_render_with_cached_source_handle() {
        let methods = dither_lab_list_methods();
        assert_eq!(methods.len(), 7);
        assert!(methods.iter().any(|m| m.id == "superdither_v1"));
        assert!(methods.iter().any(|m| m.id == "superdither_final"));

        let w = 24u16;
        let h = 16u16;
        let mut rgba = Vec::with_capacity(usize::from(w) * usize::from(h) * 4);
        for y in 0..h {
            for x in 0..w {
                rgba.extend_from_slice(&[(x * 10) as u8, (y * 15) as u8, 128, 255]);
            }
        }

        let first = dither_lab_render(DitherLabRenderRequest {
            generation: 1,
            width: w,
            height: h,
            color_scheme_wire: ColorScheme::Spectra6Nibble as u8,
            palette_name: Some("spectra_7_3_6color_v2".to_owned()),
            method_id: "simplex_blue_noise".to_owned(),
            params: DitherLabParams::default(),
            rotation_deg: 0,
            fit_mode: "cover".to_owned(),
            source_handle: None,
            encoded_bytes: Vec::new(),
            rgba,
        })
        .expect("initial lab render");

        assert!(first.palette_measured);
        assert_eq!(first.palette_id, "spectra_7_3_6color_v2");
        assert_eq!(
            first.preview_rgba.len(),
            usize::from(w) * usize::from(h) * 4
        );
        let handle = first.source_handle.expect("cached source handle");

        let second = dither_lab_render(DitherLabRenderRequest {
            generation: 2,
            width: w,
            height: h,
            color_scheme_wire: ColorScheme::Spectra6Nibble as u8,
            palette_name: Some("spectra_7_3_6color_v2".to_owned()),
            method_id: "fast_edge_dbs".to_owned(),
            params: DitherLabParams {
                gamma: 1.2,
                dbs_passes: 2,
                ..DitherLabParams::default()
            },
            rotation_deg: 0,
            fit_mode: "cover".to_owned(),
            source_handle: Some(handle),
            encoded_bytes: Vec::new(),
            rgba: Vec::new(),
        })
        .expect("cached-handle lab render");

        assert_eq!(second.generation, 2);
        assert_eq!(second.method_id, "fast_edge_dbs");
        assert_eq!(second.source_handle, Some(handle));
        assert_ne!(second.fingerprint_hex, first.fingerprint_hex);
    }

    #[test]
    fn upload_prepare_honors_lab_override_and_distinguishes_cache_key() {
        let w = 16u16;
        let h = 12u16;
        let mut rgba = Vec::with_capacity(usize::from(w) * usize::from(h) * 4);
        for y in 0..h {
            for x in 0..w {
                rgba.extend_from_slice(&[(x * 16) as u8, (y * 20) as u8, 90, 255]);
            }
        }
        let palette = DisplayPalette::builtin_by_name("spectra_7_3_6color_v2").unwrap();
        let source = crate::prepare::UploadImageSource::Rgba(rgba.clone());
        let lab_params = DitherLabParams {
            gamma: 1.15,
            edge_weight: 0.7,
            dbs_passes: 2,
            ..DitherLabParams::default()
        };
        let std_settings = crate::prepare::UploadImageSettings {
            rotation_deg: 0,
            fit_mode: "cover".to_owned(),
            contrast: 1.0,
            exposure: 1.0,
            saturation: 1.0,
            tone_map_knee: 0.0,
            auto_contrast: false,
            gamma: None,
            shadow_boost: None,
            highlight_compress: None,
            vibrance: None,
            sharpen: None,
            matte_px: None,
            algorithm: "atkinson".to_owned(),
            refresh_mode: "full".to_owned(),
            lab_method: None,
            lab_params: None,
        };
        let lab_settings = crate::prepare::UploadImageSettings {
            lab_method: Some("fast_edge_dbs".to_owned()),
            lab_params: Some(lab_params.clone()),
            ..std_settings.clone()
        };

        assert_eq!(std_settings.to_key(&source).lab_hash, 0);
        assert_ne!(lab_settings.to_key(&source).lab_hash, 0);

        let prepared = crate::prepare::dither_upload_source(
            w,
            h,
            ColorScheme::Spectra6Nibble,
            &palette,
            &source,
            &lab_settings,
        )
        .expect("lab upload prepare");
        let direct = run_experiment(
            w,
            h,
            &rgba,
            &palette,
            LabMethod::FastEdgeDbs,
            &lab_params.to_lab_params(),
        )
        .expect("direct lab run");

        assert_eq!(prepared.pixels, direct.result.canonical_pixels);
    }
}
