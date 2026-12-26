//! CLI argument parsing, exit codes, and report formatting shared across `od` subcommands.

use std::env;

use od_host::report::{json_escape, TransportBackend, UploadAttemptReport, REPORT_SCHEMA_VERSION};
use od_host::scripted::ScriptedDeviceProfile;
use od_host::sec2_client::parse_encryption_key_hex;
use od_host::update::{CompressionPolicy, PartialRect, UpdateError, UpdateKind};
use od_imaging::ColorScheme;

use super::{config, ota, render_only};

pub(crate) const EXIT_OK: u8 = 0;
pub(crate) const EXIT_RUNTIME: u8 = 1;
pub(crate) const EXIT_USAGE: u8 = 2;
pub(crate) const EXIT_UNSUPPORTED: u8 = 3;
pub(crate) const EXIT_BASELINE: u8 = 4;
pub(crate) const EXIT_TIMEOUT: u8 = 5;
pub(crate) const EXIT_CANCELLED: u8 = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CliTransportChoice {
    Auto,
    Explicit(TransportBackend),
}

pub(crate) struct UploadArgs {
    pub transport: TransportBackend,
    pub transport_auto: bool,
    pub device: Option<String>,
    pub fixture: Option<String>,
    pub adapter: Option<String>,
    pub mtu: Option<usize>,
    pub encryption_key: Option<[u8; 16]>,
    pub refresh_mode: UpdateKind,
    pub before: Option<String>,
    pub regions: Vec<PartialRect>,
    pub seed: Option<String>,
    pub establish_baseline: bool,
    pub compression: CompressionPolicy,
    pub dither: String,
    pub palette: Option<String>,
    pub fit: String,
    pub rotate: String,
    pub contrast: Option<f64>,
    pub exposure: Option<f64>,
    pub saturation: Option<f64>,
    pub tone: Option<f64>,
    pub auto_contrast: bool,
    pub refine: bool,
    pub drive_mode: Option<String>,
    pub pipe_ack_every: Option<u8>,
    pub timeout_ms: Option<u64>,
    pub render_only: bool,
    pub preview_out: Option<String>,
    pub panel: Option<(u16, u16)>,
    pub scheme: Option<ColorScheme>,
    pub jsonl: bool,
}

pub(crate) fn print_usage() {
    eprintln!(
        "usage:\n  \
         od scan [--transport scripted|ble|tcp] [--timeout-ms <N>] [--adapter <ID>] [--jsonl]\n  \
         od info --device <ID> [--transport scripted|ble|tcp|auto] [--timeout-ms <N>] [--adapter <ID>] [--mtu <N>] [--encryption-key <HEX32>] [--jsonl]\n  \
         od upload [--device <ID>] <FIXTURE|IMAGE_PATH|pattern:checker|pattern:stripes|pattern:bars|pattern:solid|pattern:orientation> \
          [--transport scripted|ble|tcp|auto] [--adapter <ID>] [--mtu <N>] [--encryption-key <HEX32>] \
          [--refresh-mode full|fast|partial] [--before <FIXTURE>] [--region x,y,w,h]... \
          [--seed <FIXTURE>] [--establish-baseline] [--compression auto|prefer|none] \
          [--dither <MODE>] [--palette <PATH|NAME>] [--fit cover|contain|stretch] [--rotate 0|90|180|270] [--refine] \
          [--render-only] [--preview-out <PATH>] [--panel <WxH>] [--scheme <SCHEME>] \
          [--pipe-ack-every <N>] [--timeout-ms <N>] [--jsonl]"
    );
    eprintln!("{}", config::usage());
    eprintln!("{}", ota::usage());
}

pub(crate) fn resolve_encryption_key(cli_hex: Option<&str>) -> Result<Option<[u8; 16]>, String> {
    if let Some(hex) = cli_hex {
        return parse_encryption_key_hex(hex).map(Some);
    }
    match env::var("OD_ENCRYPTION_KEY") {
        Ok(val) if !val.trim().is_empty() => parse_encryption_key_hex(&val).map(Some),
        _ => Ok(None),
    }
}

pub(crate) fn parse_transport(val: &str) -> Result<TransportBackend, String> {
    match val {
        "scripted" => Ok(TransportBackend::Scripted),
        "ble" => Ok(TransportBackend::Ble),
        "tcp" => Ok(TransportBackend::Tcp),
        other => Err(format!(
            "unknown transport '{other}' (expected scripted, ble, or tcp)"
        )),
    }
}

pub(crate) fn parse_cli_transport(val: &str) -> Result<CliTransportChoice, String> {
    match val {
        "auto" => Ok(CliTransportChoice::Auto),
        "scripted" => Ok(CliTransportChoice::Explicit(TransportBackend::Scripted)),
        "ble" => Ok(CliTransportChoice::Explicit(TransportBackend::Ble)),
        "tcp" => Ok(CliTransportChoice::Explicit(TransportBackend::Tcp)),
        other => Err(format!(
            "unknown transport '{other}' (expected scripted, ble, tcp, or auto)"
        )),
    }
}

pub(crate) fn parse_refresh_mode(val: &str) -> Result<UpdateKind, String> {
    match val {
        "full" => Ok(UpdateKind::Full),
        "fast" => Ok(UpdateKind::Fast),
        "partial" => Ok(UpdateKind::Partial),
        other => Err(format!(
            "unknown refresh mode '{other}' (expected full, fast, or partial)"
        )),
    }
}

pub(crate) fn parse_compression(val: &str) -> Result<CompressionPolicy, String> {
    match val {
        "auto" => Ok(CompressionPolicy::Auto),
        "prefer" => Ok(CompressionPolicy::PreferCompressed),
        "none" => Ok(CompressionPolicy::ForceUncompressed),
        other => Err(format!(
            "unknown compression policy '{other}' (expected auto, prefer, or none)"
        )),
    }
}

pub(crate) fn parse_region(spec: &str) -> Result<PartialRect, String> {
    let parts: Vec<&str> = spec.split(',').collect();
    if parts.len() != 4 {
        return Err(format!("invalid region '{spec}' (expected x,y,w,h)"));
    }
    let x = parts[0]
        .parse::<u16>()
        .map_err(|e| format!("invalid region x in '{spec}': {e}"))?;
    let y = parts[1]
        .parse::<u16>()
        .map_err(|e| format!("invalid region y in '{spec}': {e}"))?;
    let w = parts[2]
        .parse::<u16>()
        .map_err(|e| format!("invalid region w in '{spec}': {e}"))?;
    let h = parts[3]
        .parse::<u16>()
        .map_err(|e| format!("invalid region h in '{spec}': {e}"))?;
    Ok(PartialRect { x, y, w, h })
}

pub(crate) fn emit_cli_json_error(code: &str, message: &str) {
    println!(
        "{{\"schema_version\":{},\"error_code\":{},\"error_message\":{}}}",
        REPORT_SCHEMA_VERSION,
        json_escape(code),
        json_escape(message)
    );
}

pub(crate) fn emit_report(report: &UploadAttemptReport, jsonl: bool) {
    if jsonl {
        println!("{}", report.to_json_line());
    } else {
        println!("{}", report.format_human_summary());
    }
}

pub(crate) fn exit_code_for_error(err: &UpdateError) -> u8 {
    match err {
        UpdateError::InvalidSource(_) | UpdateError::InvalidRect(_) => EXIT_USAGE,
        UpdateError::Unsupported(_) => EXIT_UNSUPPORTED,
        UpdateError::MissingBaseline | UpdateError::StaleBaseline => EXIT_BASELINE,
        UpdateError::Timeout | UpdateError::UncertainOutcome(_) => EXIT_TIMEOUT,
        UpdateError::Cancelled => EXIT_CANCELLED,
        UpdateError::AuthRequired(_) | UpdateError::Transport(_) => EXIT_RUNTIME,
    }
}

pub(crate) fn format_device_json(dev: &ScriptedDeviceProfile) -> String {
    format!(
        "{{\"schema_version\":{},\"transport\":\"scripted\",\"device_id\":{},\"display_name\":{},\"width\":{},\"height\":{},\"is_1bpp\":{},\"supports_pipe\":{},\"supports_partial\":{},\"supports_fast_refresh\":{},\"supports_compression\":{},\"max_payload\":{},\"drop_refresh\":{}}}",
        REPORT_SCHEMA_VERSION,
        json_escape(dev.id),
        json_escape(dev.display_name),
        dev.width,
        dev.height,
        dev.caps.is_1bpp,
        dev.caps.supports_pipe,
        dev.caps.supports_partial,
        dev.supports_fast_refresh,
        dev.caps.supports_compression,
        dev.max_payload,
        dev.drop_refresh
    )
}

#[cfg(feature = "photo-decode")]
fn validate_dither_arg(val: &str) -> Result<(), String> {
    val.parse::<od_photo::DitherAlgorithm>()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "photo-decode"))]
fn validate_dither_arg(_val: &str) -> Result<(), String> {
    Err("image dithering requires od-host 'photo-decode' feature".to_string())
}

#[cfg(feature = "photo-decode")]
fn validate_fit_arg(val: &str) -> Result<(), String> {
    val.parse::<od_photo::FitMode>()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "photo-decode"))]
fn validate_fit_arg(_val: &str) -> Result<(), String> {
    Err("image fitting requires od-host 'photo-decode' feature".to_string())
}

#[cfg(feature = "photo-decode")]
fn validate_rotate_arg(val: &str) -> Result<(), String> {
    val.parse::<od_photo::Rotation>()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "photo-decode"))]
fn validate_rotate_arg(_val: &str) -> Result<(), String> {
    Err("image rotation requires od-host 'photo-decode' feature".to_string())
}

fn parse_non_negative_f64(flag: &str, val: &str) -> Result<f64, (u8, String)> {
    let n = val
        .parse::<f64>()
        .map_err(|e| (EXIT_USAGE, format!("invalid {flag} '{val}': {e}")))?;
    if !n.is_finite() || n < 0.0 {
        return Err((EXIT_USAGE, format!("{flag} must be finite and >= 0")));
    }
    Ok(n)
}

pub(crate) fn parse_upload_args(args: &[String]) -> Result<UploadArgs, (u8, String)> {
    let mut parsed = UploadArgs {
        transport: TransportBackend::Scripted,
        transport_auto: false,
        device: None,
        fixture: None,
        adapter: None,
        mtu: None,
        encryption_key: None,
        refresh_mode: UpdateKind::Full,
        before: None,
        regions: Vec::new(),
        seed: None,
        establish_baseline: false,
        compression: CompressionPolicy::Auto,
        dither: "burkes".to_string(),
        palette: None,
        fit: "cover".to_string(),
        rotate: "0".to_string(),
        contrast: None,
        exposure: None,
        saturation: None,
        tone: None,
        auto_contrast: false,
        refine: false,
        drive_mode: None,
        pipe_ack_every: None,
        timeout_ms: None,
        render_only: false,
        preview_out: None,
        panel: None,
        scheme: None,
        jsonl: false,
    };

    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let next_val = |msg: &str| -> Result<&String, (u8, String)> {
            args.get(i + 1).ok_or_else(|| (EXIT_USAGE, msg.into()))
        };
        match flag {
            "--transport" => {
                let val = next_val("--transport requires a value")?;
                match parse_cli_transport(val).map_err(|e| (EXIT_USAGE, e))? {
                    CliTransportChoice::Auto => parsed.transport_auto = true,
                    CliTransportChoice::Explicit(t) => {
                        parsed.transport = t;
                        parsed.transport_auto = false;
                    }
                }
                i += 2;
            }
            "--device" => {
                parsed.device = Some(next_val("--device requires a value")?.clone());
                i += 2;
            }
            "--adapter" => {
                parsed.adapter = Some(next_val("--adapter requires a value")?.clone());
                i += 2;
            }
            "--mtu" => {
                let val = next_val("--mtu requires a value")?;
                let m = val
                    .parse::<usize>()
                    .map_err(|e| (EXIT_USAGE, format!("invalid --mtu '{val}': {e}")))?;
                if m < 20 {
                    return Err((EXIT_USAGE, "--mtu must be >= 20".into()));
                }
                parsed.mtu = Some(m);
                i += 2;
            }
            "--encryption-key" => {
                let val = next_val("--encryption-key requires a value")?;
                parsed.encryption_key =
                    Some(parse_encryption_key_hex(val).map_err(|e| (EXIT_USAGE, e))?);
                i += 2;
            }
            "--refresh-mode" => {
                let val = next_val("--refresh-mode requires a value")?;
                parsed.refresh_mode = parse_refresh_mode(val).map_err(|e| (EXIT_USAGE, e))?;
                i += 2;
            }
            "--before" => {
                parsed.before = Some(next_val("--before requires a value")?.clone());
                i += 2;
            }
            "--region" => {
                let val = next_val("--region requires x,y,w,h")?;
                parsed
                    .regions
                    .push(parse_region(val).map_err(|e| (EXIT_USAGE, e))?);
                i += 2;
            }
            "--seed" => {
                parsed.seed = Some(next_val("--seed requires a fixture name")?.clone());
                i += 2;
            }
            "--establish-baseline" => {
                parsed.establish_baseline = true;
                i += 1;
            }
            "--compression" => {
                let val = next_val("--compression requires a value")?;
                parsed.compression = parse_compression(val).map_err(|e| (EXIT_USAGE, e))?;
                i += 2;
            }
            "--dither" => {
                let val = next_val("--dither requires a value")?;
                validate_dither_arg(val).map_err(|e| (EXIT_USAGE, e))?;
                parsed.dither = val.clone();
                i += 2;
            }
            "--palette" => {
                parsed.palette =
                    Some(next_val("--palette requires a path or builtin name")?.clone());
                i += 2;
            }
            "--fit" => {
                let val = next_val("--fit requires a value (cover, contain, stretch)")?;
                validate_fit_arg(val).map_err(|e| (EXIT_USAGE, e))?;
                parsed.fit = val.clone();
                i += 2;
            }
            "--rotate" => {
                let val = next_val("--rotate requires a value (0, 90, 180, 270)")?;
                validate_rotate_arg(val).map_err(|e| (EXIT_USAGE, e))?;
                parsed.rotate = val.clone();
                i += 2;
            }
            "--contrast" => {
                let val = next_val("--contrast requires a number")?;
                parsed.contrast = Some(parse_non_negative_f64("--contrast", val)?);
                i += 2;
            }
            "--exposure" => {
                let val = next_val("--exposure requires a number")?;
                parsed.exposure = Some(parse_non_negative_f64("--exposure", val)?);
                i += 2;
            }
            "--saturation" => {
                let val = next_val("--saturation requires a number")?;
                parsed.saturation = Some(parse_non_negative_f64("--saturation", val)?);
                i += 2;
            }
            "--tone" => {
                let val = next_val("--tone requires a number")?;
                parsed.tone = Some(parse_non_negative_f64("--tone", val)?);
                i += 2;
            }
            "--auto-contrast" => {
                parsed.auto_contrast = true;
                i += 1;
            }
            "--refine" | "--dbs" => {
                parsed.refine = true;
                i += 1;
            }
            "--drive-mode" => {
                parsed.drive_mode =
                    Some(next_val("--drive-mode requires a name or index")?.clone());
                i += 2;
            }
            "--pipe-ack-every" => {
                let val = next_val("--pipe-ack-every requires a number")?;
                let n = val
                    .parse::<u8>()
                    .map_err(|e| (EXIT_USAGE, format!("invalid --pipe-ack-every '{val}': {e}")))?;
                if !(1..=32).contains(&n) {
                    return Err((EXIT_USAGE, "--pipe-ack-every must be in 1..=32".into()));
                }
                parsed.pipe_ack_every = Some(n);
                i += 2;
            }
            "--timeout-ms" => {
                let val = next_val("--timeout-ms requires a number")?;
                let ms = val
                    .parse::<u64>()
                    .map_err(|e| (EXIT_USAGE, format!("invalid --timeout-ms '{val}': {e}")))?;
                parsed.timeout_ms = Some(ms);
                i += 2;
            }
            "--render-only" => {
                parsed.render_only = true;
                i += 1;
            }
            "--preview-out" => {
                parsed.preview_out = Some(next_val("--preview-out requires a file path")?.clone());
                i += 2;
            }
            "--panel" => {
                let val = next_val("--panel requires <WIDTH>x<HEIGHT>")?;
                parsed.panel =
                    Some(render_only::parse_panel_dimensions(val).map_err(|e| (EXIT_USAGE, e))?);
                i += 2;
            }
            "--scheme" => {
                let val = next_val("--scheme requires a scheme name")?;
                parsed.scheme =
                    Some(render_only::parse_color_scheme_arg(val).map_err(|e| (EXIT_USAGE, e))?);
                i += 2;
            }
            "--jsonl" => {
                parsed.jsonl = true;
                i += 1;
            }
            other if other.starts_with('-') => {
                return Err((EXIT_USAGE, format!("unknown flag '{other}'")));
            }
            positional => {
                if parsed.fixture.is_some() {
                    return Err((
                        EXIT_USAGE,
                        format!("unexpected extra positional argument '{positional}'"),
                    ));
                }
                parsed.fixture = Some(positional.to_string());
                i += 1;
            }
        }
    }

    if parsed.before.is_some() && !parsed.regions.is_empty() {
        return Err((
            EXIT_USAGE,
            "--before and --region are mutually exclusive".into(),
        ));
    }
    if parsed.encryption_key.is_none() {
        parsed.encryption_key = resolve_encryption_key(None).map_err(|e| (EXIT_USAGE, e))?;
    }
    Ok(parsed)
}
