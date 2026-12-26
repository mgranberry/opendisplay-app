//! Hardware-free `--render-only` and `--preview-out <PATH>` support for `od upload` (`OD-119`).

use od_host::png_preview::{encode_rgb24_png, indexed_frame_preview_rgb};
use od_host::report::{
    hex_encode, sha256_hex, ClockKind, RenderOnlyReport, UploadAttemptReport, REPORT_SCHEMA_VERSION,
};
use od_host::scripted::find_scripted_device;
use od_host::update::{IndexedFrame, PartialRect, UpdateKind};
use od_imaging::ColorScheme;
use sha2::{Digest, Sha256};

use super::{
    emit_report, is_pattern_spec, synthesize_pattern, UploadArgs, EXIT_OK, EXIT_RUNTIME,
    EXIT_UNSUPPORTED, EXIT_USAGE,
};

pub(crate) struct PreparedPhotoRender {
    pub frame: IndexedFrame,
    pub palette_id: String,
    pub palette_sha256: Option<String>,
    pub preview_rgb: Option<Vec<u8>>,
    pub fingerprint_hex: Option<String>,
}

pub(crate) fn parse_panel_dimensions(spec: &str) -> Result<(u16, u16), String> {
    let Some((w_str, h_str)) = spec.split_once(['x', 'X']) else {
        return Err(format!(
            "invalid --panel '{spec}' (expected <WIDTH>x<HEIGHT>, e.g. 800x480)"
        ));
    };
    let w = w_str
        .parse::<u16>()
        .map_err(|e| format!("invalid panel width in '{spec}': {e}"))?;
    let h = h_str
        .parse::<u16>()
        .map_err(|e| format!("invalid panel height in '{spec}': {e}"))?;
    if w == 0 || h == 0 {
        return Err(format!("--panel '{spec}' dimensions must be > 0"));
    }
    Ok((w, h))
}

pub(crate) fn parse_color_scheme_arg(spec: &str) -> Result<ColorScheme, String> {
    match spec.to_ascii_lowercase().as_str() {
        "mono" | "mono_1bpp" | "1bpp" => Ok(ColorScheme::Mono1Bpp),
        "bwr" | "bwr_dual_plane" => Ok(ColorScheme::BwrDualPlane),
        "bwy" | "bwy_dual_plane" => Ok(ColorScheme::BwyDualPlane),
        "bwry" | "bwry_2bpp" => Ok(ColorScheme::Bwry2Bpp),
        "spectra6" | "spectra6_nibble" | "bwgbry" => Ok(ColorScheme::Spectra6Nibble),
        "gray4" | "gray4_bpp2" | "4gray" => Ok(ColorScheme::Gray4Bpp2),
        "gray16" | "gray16_bpp4" | "16gray" => Ok(ColorScheme::Gray16Bpp4),
        "7color" | "seven_color" => Ok(ColorScheme::SevenColor),
        other => Err(format!(
            "unknown --scheme '{other}' (expected mono, bwr, bwy, bwry, spectra6, gray4, gray16, or 7color)"
        )),
    }
}

pub(crate) const fn color_scheme_label(scheme: ColorScheme) -> &'static str {
    match scheme {
        ColorScheme::Mono1Bpp => "mono_1bpp",
        ColorScheme::BwrDualPlane => "bwr_dual_plane",
        ColorScheme::BwyDualPlane => "bwy_dual_plane",
        ColorScheme::Bwry2Bpp => "bwry_2bpp",
        ColorScheme::Spectra6Nibble => "spectra6_nibble",
        ColorScheme::Gray4Bpp2 => "gray4_bpp2",
        ColorScheme::Gray16Bpp4 => "gray16_bpp4",
        ColorScheme::SevenColor => "seven_color",
    }
}

pub(crate) const fn default_palette_label(scheme: ColorScheme) -> &'static str {
    match scheme {
        ColorScheme::Mono1Bpp => "ideal_mono",
        ColorScheme::BwrDualPlane => "ideal_bwr",
        ColorScheme::BwyDualPlane => "ideal_bwy",
        ColorScheme::Bwry2Bpp => "ideal_bwry",
        ColorScheme::Spectra6Nibble => "spectra_7_3_6color_v2",
        ColorScheme::Gray4Bpp2 => "carta_4gray",
        ColorScheme::Gray16Bpp4 => "ideal_grayscale16",
        ColorScheme::SevenColor => "ideal_seven_color",
    }
}

fn deterministic_frame_fingerprint(frame: &IndexedFrame) -> String {
    let mut hasher = Sha256::new();
    hasher.update(frame.width.to_le_bytes());
    hasher.update(frame.height.to_le_bytes());
    hasher.update([frame.scheme as u8]);
    hasher.update(&frame.pixels);
    hex_encode(&hasher.finalize())
}

/// Writes a lossless 24-bit RGB PNG preview of `frame` (using `od-photo`'s exact palette
/// sRGB preview when available, or canonical nominal sRGB otherwise) and returns its SHA-256 hex.
pub(crate) fn write_preview_png(
    path: &str,
    frame: &IndexedFrame,
    photo_preview_rgb: Option<&[u8]>,
) -> Result<String, String> {
    let owned_rgb;
    let rgb: &[u8] = match photo_preview_rgb {
        Some(buf) => buf,
        None => {
            owned_rgb = indexed_frame_preview_rgb(frame).map_err(|e| e.to_string())?;
            &owned_rgb
        }
    };
    let png_bytes = encode_rgb24_png(frame.width, frame.height, rgb).map_err(|e| e.to_string())?;
    if let Some(parent) = std::path::Path::new(path).parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create preview directory '{}': {e}", parent.display()))?;
        }
    }
    std::fs::write(path, &png_bytes).map_err(|e| format!("write preview PNG '{path}': {e}"))?;
    Ok(sha256_hex(&png_bytes))
}

#[cfg(feature = "photo-decode")]
fn infer_scheme_from_palette_spec(
    spec: &str,
) -> Result<Option<ColorScheme>, (u8, &'static str, String)> {
    if std::path::Path::new(spec).is_file() {
        return Ok(None);
    }
    od_photo::DisplayPalette::builtin_by_name(spec)
        .map(|p| Some(p.provenance().scheme))
        .map_err(|e| (EXIT_USAGE, "invalid_palette", e.to_string()))
}

#[cfg(not(feature = "photo-decode"))]
fn infer_scheme_from_palette_spec(
    _spec: &str,
) -> Result<Option<ColorScheme>, (u8, &'static str, String)> {
    Err((
        EXIT_UNSUPPORTED,
        "unsupported_feature",
        "custom --palette requires building od-host with 'photo-decode' feature".into(),
    ))
}

/// Executes hardware-free `od upload --render-only` without opening any transport (`OD-119`).
pub(crate) fn run_render_only(
    opts: &UploadArgs,
    fixture_name: &str,
    named_frame: Option<IndexedFrame>,
    is_image_file: bool,
    before_frame: Option<&IndexedFrame>,
) -> u8 {
    let emit_err = |code: u8, err_code: &str, msg: String| -> u8 {
        eprintln!("error: {msg}");
        if opts.jsonl {
            let r = UploadAttemptReport::from_pre_error(
                "od-cli",
                opts.transport,
                ClockKind::Simulated,
                opts.device.as_deref().unwrap_or(""),
                Some(fixture_name.to_string()),
                opts.refresh_mode,
                err_code,
                msg,
            );
            emit_report(&r, true);
        }
        code
    };

    // Resolve target `(width, height, ColorScheme)` purely offline without opening a transport.
    let palette_scheme = match opts.palette.as_deref() {
        Some(spec) => match infer_scheme_from_palette_spec(spec) {
            Ok(s) => s,
            Err((code, err_code, msg)) => return emit_err(code, err_code, msg),
        },
        None => None,
    };

    let target_profile: Option<(u16, u16, ColorScheme, bool)> = if let Some((w, h)) = opts.panel {
        let explicit_scheme = opts.scheme;
        if let (Some(exp), Some(pal)) = (explicit_scheme, palette_scheme) {
            if exp != pal {
                return emit_err(
                    EXIT_UNSUPPORTED,
                    "incompatible_palette",
                    format!(
                        "--palette '{}' targets {:?}, which is incompatible with --scheme {:?}",
                        opts.palette.as_deref().unwrap_or(""),
                        pal,
                        exp
                    ),
                );
            }
        }
        let scheme = explicit_scheme
            .or(palette_scheme)
            .or_else(|| named_frame.as_ref().map(|f| f.scheme))
            .unwrap_or(ColorScheme::Mono1Bpp);
        Some((w, h, scheme, explicit_scheme.is_some()))
    } else if let Some(dev_id) = opts.device.as_deref() {
        if let Some(prof) = find_scripted_device(dev_id) {
            let prof_scheme = if prof.caps.is_1bpp {
                ColorScheme::Mono1Bpp
            } else {
                ColorScheme::BwrDualPlane
            };
            if let Some(exp) = opts.scheme {
                if exp != prof_scheme {
                    return emit_err(
                        EXIT_UNSUPPORTED,
                        "unsupported_scheme",
                        format!(
                            "scripted device '{dev_id}' uses {prof_scheme:?}, incompatible with --scheme {exp:?}"
                        ),
                    );
                }
            }
            Some((prof.width, prof.height, prof_scheme, true))
        } else if let Some(f) = named_frame.as_ref() {
            Some((f.width, f.height, f.scheme, true))
        } else {
            return emit_err(
                EXIT_USAGE,
                "missing_panel_dimensions",
                format!(
                    "--render-only does not connect to live target '{dev_id}'; pass --panel <WxH> (and optional --scheme/--palette) or use a scripted --device"
                ),
            );
        }
    } else {
        named_frame
            .as_ref()
            .map(|f| (f.width, f.height, f.scheme, true))
    };

    let Some((width, height, scheme, scheme_fixed)) = target_profile else {
        return emit_err(
            EXIT_USAGE,
            "missing_panel_dimensions",
            "--render-only with a photo or pattern requires --panel <WxH> or a scripted --device <ID>".into(),
        );
    };

    if scheme_fixed {
        if let Some(pal_scheme) = palette_scheme {
            if pal_scheme != scheme {
                return emit_err(
                    EXIT_UNSUPPORTED,
                    "incompatible_palette",
                    format!(
                        "--palette '{}' targets {:?}, which is incompatible with target panel scheme {:?}",
                        opts.palette.as_deref().unwrap_or(""),
                        pal_scheme,
                        scheme
                    ),
                );
            }
        }
    }

    let rendered: PreparedPhotoRender = if let Some(f) = named_frame {
        if f.width != width || f.height != height || f.scheme != scheme {
            return emit_err(
                EXIT_USAGE,
                "dimension_mismatch",
                format!(
                    "fixture '{fixture_name}' is {}x{} ({:?}), expected {width}x{height} ({scheme:?})",
                    f.width, f.height, f.scheme
                ),
            );
        }
        if opts.palette.is_some() {
            return emit_err(
                EXIT_UNSUPPORTED,
                "unsupported_option",
                "--palette applies only to RGB image inputs, not pre-indexed fixtures".into(),
            );
        }
        PreparedPhotoRender {
            palette_id: default_palette_label(f.scheme).to_string(),
            palette_sha256: None,
            preview_rgb: None,
            fingerprint_hex: Some(deterministic_frame_fingerprint(&f)),
            frame: f,
        }
    } else if is_image_file {
        match super::render_image_file(fixture_name, width, height, scheme, opts) {
            Ok(r) => r,
            Err((code, err_code, msg)) => return emit_err(code, err_code, msg),
        }
    } else if is_pattern_spec(fixture_name) {
        if opts.palette.is_some() {
            return emit_err(
                EXIT_UNSUPPORTED,
                "unsupported_option",
                "--palette applies only to RGB image inputs, not synthetic patterns".into(),
            );
        }
        match synthesize_pattern(fixture_name, width, height, scheme) {
            Ok(f) => PreparedPhotoRender {
                palette_id: default_palette_label(f.scheme).to_string(),
                palette_sha256: None,
                preview_rgb: None,
                fingerprint_hex: Some(deterministic_frame_fingerprint(&f)),
                frame: f,
            },
            Err(msg) => return emit_err(EXIT_USAGE, "invalid_pattern", msg),
        }
    } else {
        return emit_err(
            EXIT_USAGE,
            "unknown_fixture",
            format!("unknown fixture or missing image file '{fixture_name}'"),
        );
    };

    let packed = match pack_rendered_bytes(
        &rendered.frame,
        opts.refresh_mode,
        before_frame,
        &opts.regions,
    ) {
        Ok(b) => b,
        Err((code, err_code, msg)) => return emit_err(code, err_code, msg),
    };

    let preview_sha256 = match opts.preview_out.as_deref() {
        Some(path) => {
            match write_preview_png(path, &rendered.frame, rendered.preview_rgb.as_deref()) {
                Ok(sha) => Some(sha),
                Err(msg) => return emit_err(EXIT_RUNTIME, "preview_write_failed", msg),
            }
        }
        None => None,
    };

    let canonical_sha256 = sha256_hex(&rendered.frame.pixels);
    let output_sha256 = sha256_hex(&packed);
    let fingerprint = rendered
        .fingerprint_hex
        .unwrap_or_else(|| deterministic_frame_fingerprint(&rendered.frame));

    let report = RenderOnlyReport {
        schema_version: REPORT_SCHEMA_VERSION,
        device_id: opts.device.clone(),
        source: fixture_name.to_string(),
        width: rendered.frame.width,
        height: rendered.frame.height,
        color_scheme: color_scheme_label(rendered.frame.scheme).to_string(),
        palette_id: rendered.palette_id,
        palette_sha256: rendered.palette_sha256,
        canonical_pixels_len: rendered.frame.pixels.len(),
        canonical_sha256,
        packed_bytes: packed.len(),
        output_sha256,
        fingerprint,
        preview_path: opts.preview_out.clone(),
        preview_sha256,
    };

    if opts.jsonl {
        println!("{}", report.to_json_line());
    } else {
        println!("{}", report.format_human_summary());
    }
    EXIT_OK
}

fn pack_rendered_bytes(
    frame: &IndexedFrame,
    kind: UpdateKind,
    before_frame: Option<&IndexedFrame>,
    regions: &[PartialRect],
) -> Result<Vec<u8>, (u8, &'static str, String)> {
    if kind == UpdateKind::Partial {
        if let Some(before) = before_frame {
            let diff = od_host::update::Diff::between(before, frame)
                .map_err(|e| (EXIT_USAGE, "invalid_diff", e.to_string()))?;
            let Some(rect) = od_host::update::diff_aligned_rect(before, frame)
                .map_err(|e| (EXIT_USAGE, "invalid_diff", e.to_string()))?
            else {
                let _ = diff;
                return Ok(Vec::new());
            };
            return frame
                .pack_partial_1bpp(rect)
                .map_err(|e| (EXIT_UNSUPPORTED, "unsupported_partial", e.to_string()));
        }
        if regions.len() == 1 {
            return frame
                .pack_partial_1bpp(regions[0])
                .map_err(|e| (EXIT_USAGE, "invalid_rect", e.to_string()));
        }
        if regions.len() > 1 {
            let Some(rect) =
                od_host::update::enclosing_aligned_rect(frame.width, frame.height, regions)
                    .map_err(|e| (EXIT_USAGE, "invalid_rect", e.to_string()))?
            else {
                return Ok(Vec::new());
            };
            return frame
                .pack_partial_1bpp(rect)
                .map_err(|e| (EXIT_USAGE, "invalid_rect", e.to_string()));
        }
    } else if before_frame.is_some() || !regions.is_empty() {
        return Err((
            EXIT_UNSUPPORTED,
            "unsupported_combination",
            "--before and --region are only valid with --refresh-mode partial".into(),
        ));
    }
    frame
        .pack_full()
        .map_err(|e| (EXIT_USAGE, "pack_failed", e.to_string()))
}
