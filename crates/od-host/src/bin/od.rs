//! OpenDisplay upload CLI (`od`) modeled on `py-opendisplay` `scan`, `info`, and `upload`.
//!
//! Starts with deterministic scripted targets and indexed fixtures (`mono_odd`,
//! `aligned_24x8_*`) while keeping the shared Rust timing/JSONL report contract.

#[path = "od/config.rs"]
mod config;
#[path = "od/interrupt.rs"]
mod interrupt;
#[path = "od/lan_target.rs"]
mod lan_target;
#[path = "od/ota.rs"]
mod ota;
#[path = "od/render_only.rs"]
mod render_only;

use std::env;
use std::future::Future;
use std::pin::pin;
use std::process::ExitCode;
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::Duration;

use od_host::auth::{VaultAuthTransport, VaultAuthenticator};
#[cfg(feature = "ble-btleplug")]
use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::MemoryStorage;
use od_host::coordinator::types::{
    CallerId, CallerPermissions, ConnectionStateSnapshot, CoordinatorConfig, CoordinatorEffect,
    DeviceId, DeviceSnapshot, FailureReason, JobSpec, ResultLookup, RouteSelection,
    TerminalOutcome, TimeoutPhase,
};
#[cfg(feature = "ble-btleplug")]
use od_host::coordinator::types::{RouteCapabilities, RouteKind};
use od_host::coordinator::{Coordinator, CoordinatorEvent, WakePlan};
use od_host::lan::{
    discover_mdns_once, format_mac_lower, LanTargetResolveError, SystemAsyncClock, TcpTransport,
    LAN_MAX_PAYLOAD,
};
use od_host::report::{
    hex_encode, json_escape, ClockKind, DiscoveryReportInfo, ReportOutcome, TransportBackend,
    TransportMetrics, UploadAttemptReport, REPORT_SCHEMA_VERSION,
};
use od_host::scripted::{
    build_scripted_display, drive_with_clock, find_scripted_device, load_named_fixture,
    scripted_devices, ScriptedDeviceProfile,
};
use od_host::sec2_client::parse_encryption_key_hex;
use od_host::update::{
    AsyncClock, AsyncTransport, CompressionPolicy, Diff, Display, IndexedFrame, PartialRect,
    Region, Regions, UpdateError, UpdateKind, UpdateOptions, UpdateOutcome,
};
use od_host::vault::{AuthProtocol, KeyMaterial, SharedDeviceVault};
use od_imaging::{ColorScheme, FrameLayout};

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

fn main() -> ExitCode {
    interrupt::install_signal_handlers();
    let args: Vec<String> = env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("scan") => run_scan(&args[1..]),
        Some("info") => run_info(&args[1..]),
        Some("upload") => run_upload(&args[1..]),
        Some("config") => config::run(&args[1..]),
        Some("ota") => ota::run(&args[1..]),
        Some("--help") | Some("-h") | None => {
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
            EXIT_USAGE
        }
        Some(other) => {
            eprintln!("error: unknown subcommand '{other}'");
            EXIT_USAGE
        }
    };
    ExitCode::from(code)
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

fn parse_transport(val: &str) -> Result<TransportBackend, String> {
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

fn parse_refresh_mode(val: &str) -> Result<UpdateKind, String> {
    match val {
        "full" => Ok(UpdateKind::Full),
        "fast" => Ok(UpdateKind::Fast),
        "partial" => Ok(UpdateKind::Partial),
        other => Err(format!(
            "unknown refresh mode '{other}' (expected full, fast, or partial)"
        )),
    }
}

fn parse_compression(val: &str) -> Result<CompressionPolicy, String> {
    match val {
        "auto" => Ok(CompressionPolicy::Auto),
        "prefer" => Ok(CompressionPolicy::PreferCompressed),
        "none" => Ok(CompressionPolicy::ForceUncompressed),
        other => Err(format!(
            "unknown compression policy '{other}' (expected auto, prefer, or none)"
        )),
    }
}

fn parse_region(spec: &str) -> Result<PartialRect, String> {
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

fn emit_cli_json_error(code: &str, message: &str) {
    println!(
        "{{\"schema_version\":{},\"error_code\":{},\"error_message\":{}}}",
        REPORT_SCHEMA_VERSION,
        json_escape(code),
        json_escape(message)
    );
}

fn run_scan(args: &[String]) -> u8 {
    let mut transport = TransportBackend::Scripted;
    let mut timeout_ms: Option<u64> = None;
    let mut adapter: Option<String> = None;
    let mut jsonl = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--transport" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --transport requires a value");
                    return EXIT_USAGE;
                };
                match parse_transport(val) {
                    Ok(t) => transport = t,
                    Err(e) => {
                        eprintln!("error: {e}");
                        return EXIT_USAGE;
                    }
                }
                i += 2;
            }
            "--timeout-ms" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --timeout-ms requires a value");
                    return EXIT_USAGE;
                };
                match val.parse::<u64>() {
                    Ok(v) if v > 0 => timeout_ms = Some(v),
                    Ok(_) => {
                        eprintln!("error: --timeout-ms must be > 0");
                        return EXIT_USAGE;
                    }
                    Err(e) => {
                        eprintln!("error: invalid --timeout-ms '{val}': {e}");
                        return EXIT_USAGE;
                    }
                }
                i += 2;
            }
            "--adapter" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --adapter requires a value");
                    return EXIT_USAGE;
                };
                adapter = Some(val.clone());
                i += 2;
            }
            "--jsonl" => {
                jsonl = true;
                i += 1;
            }
            other => {
                eprintln!("error: unexpected argument '{other}' for scan");
                return EXIT_USAGE;
            }
        }
    }

    match transport {
        TransportBackend::Scripted => {
            for dev in scripted_devices() {
                if jsonl {
                    println!("{}", format_device_json(dev));
                } else {
                    println!(
                        "{}\t{}x{}\tpipe={}\tpartial={}\tfast={}\tdrop_refresh={}\t{}",
                        dev.id,
                        dev.width,
                        dev.height,
                        dev.caps.supports_pipe,
                        dev.caps.supports_partial,
                        dev.supports_fast_refresh,
                        dev.drop_refresh,
                        dev.display_name
                    );
                }
            }
            EXIT_OK
        }
        TransportBackend::Tcp => {
            let started = std::time::Instant::now();
            match discover_mdns_once(timeout_ms.unwrap_or(2_000)) {
                Ok(records) => {
                    let discovery_us =
                        u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
                    for rec in records {
                        let mac_str = format_mac_lower(rec.mac);
                        let net_json = rec
                            .link_class
                            .map_or_else(|| "null".into(), |c| json_escape(c.as_str()));
                        let msd_json = rec
                            .msd_hex
                            .as_deref()
                            .map_or_else(|| "null".into(), json_escape);
                        if jsonl {
                            println!(
                                "{{\"schema_version\":{},\"transport\":{},\"device_id\":{},\"instance_name\":{},\"host\":{},\"port\":{},\"service_port\":{},\"mac\":{},\"tls\":{},\"net\":{},\"msd_hex\":{},\"discovery_us\":{}}}",
                                REPORT_SCHEMA_VERSION,
                                json_escape(transport.as_str()),
                                json_escape(&rec.socket_endpoint()),
                                json_escape(&rec.instance_name),
                                json_escape(&rec.host),
                                rec.port,
                                rec.port,
                                json_escape(&mac_str),
                                rec.tls,
                                net_json,
                                msd_json,
                                discovery_us
                            );
                        } else {
                            println!(
                                "{}\t{}\tmac={}\ttls={}\tdiscovery_us={}",
                                rec.socket_endpoint(),
                                rec.instance_name,
                                mac_str,
                                rec.tls,
                                discovery_us
                            );
                        }
                    }
                    EXIT_OK
                }
                Err(e) => {
                    eprintln!("error: mdns scan failed: {e}");
                    if jsonl {
                        emit_cli_json_error("mdns_scan_failed", &e);
                    }
                    EXIT_RUNTIME
                }
            }
        }
        TransportBackend::Ble => {
            run_scan_ble(timeout_ms.unwrap_or(10_000), adapter.as_deref(), jsonl)
        }
    }
}

fn run_info(args: &[String]) -> u8 {
    let mut transport_choice = CliTransportChoice::Explicit(TransportBackend::Scripted);
    let mut device: Option<String> = None;
    let mut timeout_ms: Option<u64> = None;
    let mut adapter: Option<String> = None;
    let mut mtu: Option<usize> = None;
    let mut encryption_key_arg: Option<String> = None;
    let mut jsonl = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--transport" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --transport requires a value");
                    return EXIT_USAGE;
                };
                match parse_cli_transport(val) {
                    Ok(t) => transport_choice = t,
                    Err(e) => {
                        eprintln!("error: {e}");
                        return EXIT_USAGE;
                    }
                }
                i += 2;
            }
            "--device" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --device requires a value");
                    return EXIT_USAGE;
                };
                device = Some(val.clone());
                i += 2;
            }
            "--timeout-ms" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --timeout-ms requires a value");
                    return EXIT_USAGE;
                };
                match val.parse::<u64>() {
                    Ok(v) if v > 0 => timeout_ms = Some(v),
                    Ok(_) => {
                        eprintln!("error: --timeout-ms must be > 0");
                        return EXIT_USAGE;
                    }
                    Err(e) => {
                        eprintln!("error: invalid --timeout-ms '{val}': {e}");
                        return EXIT_USAGE;
                    }
                }
                i += 2;
            }
            "--adapter" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --adapter requires a value");
                    return EXIT_USAGE;
                };
                adapter = Some(val.clone());
                i += 2;
            }
            "--mtu" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --mtu requires a value");
                    return EXIT_USAGE;
                };
                match val.parse::<usize>() {
                    Ok(v) if v >= 20 => mtu = Some(v),
                    Ok(_) => {
                        eprintln!("error: --mtu must be >= 20");
                        return EXIT_USAGE;
                    }
                    Err(e) => {
                        eprintln!("error: invalid --mtu '{val}': {e}");
                        return EXIT_USAGE;
                    }
                }
                i += 2;
            }
            "--encryption-key" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --encryption-key requires a 32-hex-char value");
                    return EXIT_USAGE;
                };
                encryption_key_arg = Some(val.clone());
                i += 2;
            }
            "--jsonl" => {
                jsonl = true;
                i += 1;
            }
            other => {
                eprintln!("error: unexpected argument '{other}' for info");
                return EXIT_USAGE;
            }
        }
    }

    let Some(device_id) = device else {
        let msg = "--device <ID> is required";
        eprintln!("error: {msg}");
        if jsonl {
            emit_cli_json_error("invalid_device", msg);
        }
        return EXIT_USAGE;
    };
    let encryption_key = match resolve_encryption_key(encryption_key_arg.as_deref()) {
        Ok(k) => k,
        Err(msg) => {
            eprintln!("error: {msg}");
            if jsonl {
                emit_cli_json_error("invalid_encryption_key", &msg);
            }
            return EXIT_USAGE;
        }
    };

    let (transport, pre_resolved_lan) = match transport_choice {
        CliTransportChoice::Explicit(t) => (t, None),
        CliTransportChoice::Auto => {
            if find_scripted_device(&device_id).is_some() {
                (TransportBackend::Scripted, None)
            } else {
                match lan_target::resolve_cli_lan_target(&device_id, timeout_ms) {
                    Ok(lan) => (TransportBackend::Tcp, Some(lan)),
                    Err(err)
                        if matches!(
                            err.kind,
                            LanTargetResolveError::Ambiguous(_)
                                | LanTargetResolveError::UnsupportedTransport(_)
                                | LanTargetResolveError::InvalidQuery(_)
                        ) =>
                    {
                        eprintln!("error: {}", err.message);
                        if jsonl {
                            emit_cli_json_error(err.error_code, &err.message);
                        }
                        return err.exit_code;
                    }
                    Err(err) => {
                        if cfg!(feature = "ble-btleplug") {
                            (TransportBackend::Ble, None)
                        } else {
                            eprintln!("error: {}", err.message);
                            if jsonl {
                                emit_cli_json_error(err.error_code, &err.message);
                            }
                            return err.exit_code;
                        }
                    }
                }
            }
        }
    };

    match transport {
        TransportBackend::Scripted => {
            let Some(dev) = find_scripted_device(&device_id) else {
                let msg = format!("unknown scripted device '{device_id}'");
                eprintln!("error: {msg}");
                if jsonl {
                    emit_cli_json_error("unknown_device", &msg);
                }
                return EXIT_USAGE;
            };

            if jsonl {
                println!("{}", format_device_json(&dev));
            } else {
                println!(
                    "device={} name={} panel={}x{} 1bpp={} pipe={} partial={} fast={} compression={} max_payload={}",
                    dev.id,
                    dev.display_name,
                    dev.width,
                    dev.height,
                    dev.caps.is_1bpp,
                    dev.caps.supports_pipe,
                    dev.caps.supports_partial,
                    dev.supports_fast_refresh,
                    dev.caps.supports_compression,
                    dev.max_payload
                );
            }
            EXIT_OK
        }
        TransportBackend::Tcp => {
            let lan = match pre_resolved_lan {
                Some(l) => l,
                None => match lan_target::resolve_cli_lan_target(&device_id, timeout_ms) {
                    Ok(l) => l,
                    Err(err) => {
                        eprintln!("error: {}", err.message);
                        if jsonl {
                            emit_cli_json_error(err.error_code, &err.message);
                        }
                        return err.exit_code;
                    }
                },
            };
            let lookup_keys = lan.vault_lookup_keys(&device_id);
            let max_payload = mtu.unwrap_or(LAN_MAX_PAYLOAD).min(LAN_MAX_PAYLOAD);
            let configured_overhead =
                configured_cli_protection_overhead_for_keys(&lookup_keys, encryption_key.as_ref());
            let effective_payload = match effective_cli_payload(max_payload, configured_overhead) {
                Ok(p) => p,
                Err(msg) => {
                    eprintln!("error: {msg}");
                    return EXIT_USAGE;
                }
            };
            let probe_ms = timeout_ms.unwrap_or(5_000);
            let cfg = CoordinatorConfig {
                connect_timeout_ms: probe_ms,
                write_timeout_ms: probe_ms,
                ..CoordinatorConfig::default()
            };
            let mut coord = Coordinator::new(cfg, MemoryStorage::default());
            let dev = coord
                .ingest_discovery_at(0, lan.to_discovery_observation(effective_payload, None))
                .expect("lan discovery");
            let mut clock = SystemAsyncClock::new();
            let mut auth = build_cli_authenticator_for_keys(dev, &lookup_keys, encryption_key);
            let raw_transport = TcpTransport::new(lan.endpoint.clone(), clock.clone())
                .with_connect_timeout(std::time::Duration::from_millis(probe_ms));
            let mut sec_transport =
                VaultAuthTransport::new(raw_transport, auth.auth_handle(), max_payload);
            let probe_res = block_on_single(probe_device(
                &mut coord,
                dev,
                &mut sec_transport,
                &mut clock,
                &mut auth,
                true,
            ));
            match probe_res {
                Ok(snap) => {
                    let reported_payload = effective_cli_payload(
                        max_payload,
                        sec_transport.negotiated_protection_overhead(),
                    )
                    .unwrap_or(effective_payload);
                    emit_snapshot_info(
                        transport.as_str(),
                        &device_id,
                        reported_payload,
                        &snap,
                        Some(&lan.report_info),
                        jsonl,
                    );
                    EXIT_OK
                }
                Err(ProbeError::Cancelled) => {
                    eprintln!("error: device probe cancelled by SIGINT");
                    if jsonl {
                        emit_cli_json_error("cancelled", "device probe cancelled by SIGINT");
                    }
                    EXIT_CANCELLED
                }
                Err(ProbeError::Failed(msg)) => {
                    eprintln!("error: {msg}");
                    if jsonl {
                        emit_cli_json_error("probe_failed", &msg);
                    }
                    EXIT_RUNTIME
                }
            }
        }
        TransportBackend::Ble => run_info_ble(
            &device_id,
            timeout_ms.unwrap_or(15_000),
            adapter.as_deref(),
            mtu.unwrap_or(244),
            encryption_key,
            jsonl,
        ),
    }
}

fn format_device_json(dev: &ScriptedDeviceProfile) -> String {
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

fn parse_upload_args(args: &[String]) -> Result<UploadArgs, (u8, String)> {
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
        match args[i].as_str() {
            "--transport" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| (EXIT_USAGE, "--transport requires a value".into()))?;
                match parse_cli_transport(val).map_err(|e| (EXIT_USAGE, e))? {
                    CliTransportChoice::Auto => {
                        parsed.transport_auto = true;
                    }
                    CliTransportChoice::Explicit(t) => {
                        parsed.transport = t;
                        parsed.transport_auto = false;
                    }
                }
                i += 2;
            }
            "--device" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| (EXIT_USAGE, "--device requires a value".into()))?;
                parsed.device = Some(val.clone());
                i += 2;
            }
            "--adapter" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| (EXIT_USAGE, "--adapter requires a value".into()))?;
                parsed.adapter = Some(val.clone());
                i += 2;
            }
            "--mtu" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| (EXIT_USAGE, "--mtu requires a value".into()))?;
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
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| (EXIT_USAGE, "--encryption-key requires a value".into()))?;
                let key = parse_encryption_key_hex(val).map_err(|e| (EXIT_USAGE, e))?;
                parsed.encryption_key = Some(key);
                i += 2;
            }
            "--refresh-mode" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| (EXIT_USAGE, "--refresh-mode requires a value".into()))?;
                parsed.refresh_mode = parse_refresh_mode(val).map_err(|e| (EXIT_USAGE, e))?;
                i += 2;
            }
            "--before" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| (EXIT_USAGE, "--before requires a value".into()))?;
                parsed.before = Some(val.clone());
                i += 2;
            }
            "--region" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| (EXIT_USAGE, "--region requires x,y,w,h".into()))?;
                let rect = parse_region(val).map_err(|e| (EXIT_USAGE, e))?;
                parsed.regions.push(rect);
                i += 2;
            }
            "--seed" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| (EXIT_USAGE, "--seed requires a fixture name".into()))?;
                parsed.seed = Some(val.clone());
                i += 2;
            }
            "--establish-baseline" => {
                parsed.establish_baseline = true;
                i += 1;
            }
            "--compression" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| (EXIT_USAGE, "--compression requires a value".into()))?;
                parsed.compression = parse_compression(val).map_err(|e| (EXIT_USAGE, e))?;
                i += 2;
            }
            "--dither" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| (EXIT_USAGE, "--dither requires a value".into()))?;
                validate_dither_arg(val).map_err(|e| (EXIT_USAGE, e))?;
                parsed.dither = val.clone();
                i += 2;
            }
            "--palette" => {
                let val = args.get(i + 1).ok_or_else(|| {
                    (
                        EXIT_USAGE,
                        "--palette requires a path or builtin name".into(),
                    )
                })?;
                parsed.palette = Some(val.clone());
                i += 2;
            }
            "--fit" => {
                let val = args.get(i + 1).ok_or_else(|| {
                    (
                        EXIT_USAGE,
                        "--fit requires a value (cover, contain, stretch)".into(),
                    )
                })?;
                validate_fit_arg(val).map_err(|e| (EXIT_USAGE, e))?;
                parsed.fit = val.clone();
                i += 2;
            }
            "--rotate" => {
                let val = args.get(i + 1).ok_or_else(|| {
                    (
                        EXIT_USAGE,
                        "--rotate requires a value (0, 90, 180, 270)".into(),
                    )
                })?;
                validate_rotate_arg(val).map_err(|e| (EXIT_USAGE, e))?;
                parsed.rotate = val.clone();
                i += 2;
            }
            "--contrast" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| (EXIT_USAGE, "--contrast requires a number".into()))?;
                let n = parse_non_negative_f64("--contrast", val)?;
                parsed.contrast = Some(n);
                i += 2;
            }
            "--exposure" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| (EXIT_USAGE, "--exposure requires a number".into()))?;
                let n = parse_non_negative_f64("--exposure", val)?;
                parsed.exposure = Some(n);
                i += 2;
            }
            "--saturation" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| (EXIT_USAGE, "--saturation requires a number".into()))?;
                let n = parse_non_negative_f64("--saturation", val)?;
                parsed.saturation = Some(n);
                i += 2;
            }
            "--tone" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| (EXIT_USAGE, "--tone requires a number".into()))?;
                let n = parse_non_negative_f64("--tone", val)?;
                parsed.tone = Some(n);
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
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| (EXIT_USAGE, "--drive-mode requires a name or index".into()))?;
                parsed.drive_mode = Some(val.clone());
                i += 2;
            }
            "--pipe-ack-every" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| (EXIT_USAGE, "--pipe-ack-every requires a number".into()))?;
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
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| (EXIT_USAGE, "--timeout-ms requires a number".into()))?;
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
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| (EXIT_USAGE, "--preview-out requires a file path".into()))?;
                parsed.preview_out = Some(val.clone());
                i += 2;
            }
            "--panel" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| (EXIT_USAGE, "--panel requires <WIDTH>x<HEIGHT>".into()))?;
                parsed.panel =
                    Some(render_only::parse_panel_dimensions(val).map_err(|e| (EXIT_USAGE, e))?);
                i += 2;
            }
            "--scheme" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| (EXIT_USAGE, "--scheme requires a scheme name".into()))?;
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

pub(crate) fn emit_report(report: &UploadAttemptReport, jsonl: bool) {
    if jsonl {
        println!("{}", report.to_json_line());
    } else {
        println!("{}", report.format_human_summary());
    }
}

fn exit_code_for_error(err: &UpdateError) -> u8 {
    match err {
        UpdateError::InvalidSource(_) | UpdateError::InvalidRect(_) => EXIT_USAGE,
        UpdateError::Unsupported(_) => EXIT_UNSUPPORTED,
        UpdateError::MissingBaseline | UpdateError::StaleBaseline => EXIT_BASELINE,
        UpdateError::Timeout | UpdateError::UncertainOutcome(_) => EXIT_TIMEOUT,
        UpdateError::Cancelled => EXIT_CANCELLED,
        UpdateError::AuthRequired(_) | UpdateError::Transport(_) => EXIT_RUNTIME,
    }
}

fn run_upload(args: &[String]) -> u8 {
    let jsonl_hint = args.iter().any(|a| a == "--jsonl");
    let mut opts = match parse_upload_args(args) {
        Ok(o) => o,
        Err((code, msg)) => {
            eprintln!("error: {msg}");
            if jsonl_hint {
                let r = UploadAttemptReport::from_pre_error(
                    "od-cli",
                    TransportBackend::Scripted,
                    ClockKind::Simulated,
                    "",
                    None,
                    UpdateKind::Full,
                    "invalid_argument",
                    msg,
                );
                emit_report(&r, true);
            }
            return code;
        }
    };

    let device_hint = opts.device.clone().unwrap_or_default();
    let Some(fixture_owned) = opts.fixture.clone() else {
        let msg = "<FIXTURE> argument is required";
        eprintln!("error: {msg}");
        if opts.jsonl {
            let r = UploadAttemptReport::from_pre_error(
                "od-cli",
                opts.transport,
                ClockKind::Simulated,
                &device_hint,
                None,
                opts.refresh_mode,
                "missing_fixture",
                msg,
            );
            emit_report(&r, true);
        }
        return EXIT_USAGE;
    };
    let fixture_name = fixture_owned.as_str();

    if !opts.render_only && opts.device.is_none() {
        let msg = "--device <ID> is required";
        eprintln!("error: {msg}");
        if opts.jsonl {
            let r = UploadAttemptReport::from_pre_error(
                "od-cli",
                opts.transport,
                ClockKind::Simulated,
                "",
                Some(fixture_owned),
                opts.refresh_mode,
                "invalid_device",
                msg,
            );
            emit_report(&r, true);
        }
        return EXIT_USAGE;
    }

    let is_pattern = is_pattern_spec(fixture_name);
    let is_image_file = !is_pattern && std::path::Path::new(fixture_name).is_file();
    let named_frame: Option<IndexedFrame> = if is_pattern {
        if let Err(msg) = validate_pattern_spec(fixture_name) {
            eprintln!("error: {msg}");
            if opts.jsonl {
                let r = UploadAttemptReport::from_pre_error(
                    "od-cli",
                    opts.transport,
                    ClockKind::Simulated,
                    &device_hint,
                    Some(fixture_name.to_string()),
                    opts.refresh_mode,
                    "unknown_fixture",
                    msg,
                );
                emit_report(&r, true);
            }
            return EXIT_USAGE;
        }
        None
    } else if is_image_file {
        None
    } else {
        match load_named_fixture(fixture_name) {
            Ok(f) => Some(f),
            Err(msg) => {
                eprintln!("error: {msg}");
                if opts.jsonl {
                    let r = UploadAttemptReport::from_pre_error(
                        "od-cli",
                        opts.transport,
                        ClockKind::Simulated,
                        &device_hint,
                        Some(fixture_name.to_string()),
                        opts.refresh_mode,
                        "unknown_fixture",
                        msg,
                    );
                    emit_report(&r, true);
                }
                return EXIT_USAGE;
            }
        }
    };

    let before_frame: Option<IndexedFrame> = match opts.before.as_deref() {
        Some(name) => match load_named_fixture(name) {
            Ok(f) => Some(f),
            Err(msg) => {
                eprintln!("error: {msg}");
                if opts.jsonl {
                    let r = UploadAttemptReport::from_pre_error(
                        "od-cli",
                        opts.transport,
                        ClockKind::Simulated,
                        &device_hint,
                        Some(fixture_name.to_string()),
                        opts.refresh_mode,
                        "unknown_before_fixture",
                        msg,
                    );
                    emit_report(&r, true);
                }
                return EXIT_USAGE;
            }
        },
        None => None,
    };

    let seed_frame: Option<IndexedFrame> = match opts.seed.as_deref() {
        Some(name) => match load_named_fixture(name) {
            Ok(f) => Some(f),
            Err(msg) => {
                eprintln!("error: {msg}");
                if opts.jsonl {
                    let r = UploadAttemptReport::from_pre_error(
                        "od-cli",
                        opts.transport,
                        ClockKind::Simulated,
                        &device_hint,
                        Some(fixture_name.to_string()),
                        opts.refresh_mode,
                        "unknown_seed_fixture",
                        msg,
                    );
                    emit_report(&r, true);
                }
                return EXIT_USAGE;
            }
        },
        None => None,
    };

    if opts.render_only {
        return render_only::run_render_only(
            &opts,
            fixture_name,
            named_frame,
            is_image_file,
            before_frame.as_ref(),
        );
    }

    let device_id = device_hint;
    let mut pre_resolved_lan = None;
    if opts.transport_auto {
        if find_scripted_device(&device_id).is_some() {
            opts.transport = TransportBackend::Scripted;
        } else {
            match lan_target::resolve_cli_lan_target(&device_id, opts.timeout_ms) {
                Ok(lan) => {
                    opts.transport = TransportBackend::Tcp;
                    pre_resolved_lan = Some(lan);
                }
                Err(err)
                    if matches!(
                        err.kind,
                        LanTargetResolveError::Ambiguous(_)
                            | LanTargetResolveError::UnsupportedTransport(_)
                            | LanTargetResolveError::InvalidQuery(_)
                    ) =>
                {
                    eprintln!("error: {}", err.message);
                    if opts.jsonl {
                        let r = UploadAttemptReport::from_pre_error(
                            "od-cli",
                            TransportBackend::Tcp,
                            ClockKind::Hardware,
                            &device_id,
                            Some(fixture_name.to_string()),
                            opts.refresh_mode,
                            err.error_code,
                            err.message,
                        );
                        emit_report(&r, true);
                    }
                    return err.exit_code;
                }
                Err(err) => {
                    if cfg!(feature = "ble-btleplug") {
                        opts.transport = TransportBackend::Ble;
                    } else {
                        eprintln!("error: {}", err.message);
                        if opts.jsonl {
                            let r = UploadAttemptReport::from_pre_error(
                                "od-cli",
                                TransportBackend::Tcp,
                                ClockKind::Hardware,
                                &device_id,
                                Some(fixture_name.to_string()),
                                opts.refresh_mode,
                                err.error_code,
                                err.message,
                            );
                            emit_report(&r, true);
                        }
                        return err.exit_code;
                    }
                }
            }
        }
    }

    match opts.transport {
        TransportBackend::Scripted => {
            let Some(profile) = find_scripted_device(&device_id) else {
                let msg = format!("unknown scripted device '{device_id}'");
                eprintln!("error: {msg}");
                if opts.jsonl {
                    let r = UploadAttemptReport::from_pre_error(
                        "od-cli",
                        opts.transport,
                        ClockKind::Simulated,
                        device_id,
                        Some(fixture_name.to_string()),
                        opts.refresh_mode,
                        "unknown_device",
                        msg,
                    );
                    emit_report(&r, true);
                }
                return EXIT_USAGE;
            };
            let (frame, photo_preview) = match named_frame {
                Some(f) => (f, None),
                None if is_image_file => {
                    let scheme = if profile.caps.is_1bpp {
                        ColorScheme::Mono1Bpp
                    } else {
                        ColorScheme::BwrDualPlane
                    };
                    match render_image_file(
                        fixture_name,
                        profile.width,
                        profile.height,
                        scheme,
                        &opts,
                    ) {
                        Ok(r) => (r.frame, r.preview_rgb),
                        Err((code, err_code, msg)) => {
                            eprintln!("error: {msg}");
                            if opts.jsonl {
                                let r = UploadAttemptReport::from_pre_error(
                                    "od-cli",
                                    opts.transport,
                                    ClockKind::Simulated,
                                    device_id,
                                    Some(fixture_name.to_string()),
                                    opts.refresh_mode,
                                    err_code,
                                    msg,
                                );
                                emit_report(&r, true);
                            }
                            return code;
                        }
                    }
                }
                None => (
                    synthesize_pattern(
                        fixture_name,
                        profile.width,
                        profile.height,
                        if profile.caps.is_1bpp {
                            ColorScheme::Mono1Bpp
                        } else {
                            ColorScheme::BwrDualPlane
                        },
                    )
                    .expect("validated pattern"),
                    None,
                ),
            };
            if let Some(preview_path) = opts.preview_out.as_deref() {
                if let Err(msg) =
                    render_only::write_preview_png(preview_path, &frame, photo_preview.as_deref())
                {
                    eprintln!("error: {msg}");
                    if opts.jsonl {
                        let r = UploadAttemptReport::from_pre_error(
                            "od-cli",
                            opts.transport,
                            ClockKind::Simulated,
                            device_id,
                            Some(fixture_name.to_string()),
                            opts.refresh_mode,
                            "preview_write_failed",
                            msg,
                        );
                        emit_report(&r, true);
                    }
                    return EXIT_RUNTIME;
                }
            }
            let (display, driver, transport, clock) =
                build_scripted_display(profile, opts.timeout_ms);
            drive_with_clock(driver, &clock, async {
                run_upload_session(
                    &display,
                    || transport.metrics_snapshot(),
                    || transport.reset_attempt_metrics(),
                    ClockKind::Simulated,
                    &opts,
                    &device_id,
                    None,
                    fixture_name,
                    &frame,
                    before_frame.as_ref(),
                    seed_frame.as_ref(),
                    None,
                    None,
                )
                .await
            })
        }
        TransportBackend::Tcp => {
            let lan = match pre_resolved_lan {
                Some(l) => l,
                None => match lan_target::resolve_cli_lan_target(&device_id, opts.timeout_ms) {
                    Ok(l) => l,
                    Err(err) => {
                        eprintln!("error: {}", err.message);
                        if opts.jsonl {
                            let r = UploadAttemptReport::from_pre_error(
                                "od-cli",
                                opts.transport,
                                ClockKind::Hardware,
                                device_id,
                                Some(fixture_name.to_string()),
                                opts.refresh_mode,
                                err.error_code,
                                err.message,
                            );
                            emit_report(&r, true);
                        }
                        return err.exit_code;
                    }
                },
            };
            let clock_kind = lan.clock_kind;
            let lookup_keys = lan.vault_lookup_keys(&device_id);
            let max_payload = opts.mtu.unwrap_or(LAN_MAX_PAYLOAD).min(LAN_MAX_PAYLOAD);
            let configured_overhead = configured_cli_protection_overhead_for_keys(
                &lookup_keys,
                opts.encryption_key.as_ref(),
            );
            let effective_payload = match effective_cli_payload(max_payload, configured_overhead) {
                Ok(p) => p,
                Err(msg) => {
                    eprintln!("error: {msg}");
                    return EXIT_USAGE;
                }
            };
            let upload_timeout_ms = opts.timeout_ms.unwrap_or(10_000);
            let cfg = CoordinatorConfig {
                connect_timeout_ms: upload_timeout_ms,
                refresh_timeout_ms: upload_timeout_ms,
                upload_inactivity_timeout_ms: upload_timeout_ms,
                pipe_req_ack_every: opts
                    .pipe_ack_every
                    .unwrap_or(CoordinatorConfig::default().pipe_req_ack_every),
                ..CoordinatorConfig::default()
            };
            let mut coord = Coordinator::new(cfg, MemoryStorage::default());
            let dev = coord
                .ingest_discovery_at(
                    0,
                    lan.to_discovery_observation(
                        effective_payload,
                        named_frame.as_ref().map(|f| (f.width, f.height)),
                    ),
                )
                .expect("lan discovery");
            let mut clock = SystemAsyncClock::new();
            let mut auth = build_cli_authenticator_for_keys(dev, &lookup_keys, opts.encryption_key);
            let raw_transport = TcpTransport::new(lan.endpoint.clone(), clock.clone())
                .with_connect_timeout(std::time::Duration::from_millis(upload_timeout_ms));
            let mut transport =
                VaultAuthTransport::new(raw_transport.clone(), auth.auth_handle(), max_payload);
            let snap = match block_on_single(probe_device(
                &mut coord,
                dev,
                &mut transport,
                &mut clock,
                &mut auth,
                false,
            )) {
                Ok(s) => s,
                Err(ProbeError::Cancelled) => {
                    let msg = "upload cancelled during device probe";
                    eprintln!("error: {msg}");
                    if opts.jsonl {
                        let mut r = UploadAttemptReport::from_pre_error(
                            "od-cli",
                            TransportBackend::Tcp,
                            clock_kind,
                            device_id,
                            Some(fixture_name.to_string()),
                            opts.refresh_mode,
                            "cancelled",
                            msg,
                        )
                        .with_discovery(lan.report_info);
                        r.outcome = ReportOutcome::Cancelled;
                        emit_report(&r, true);
                    }
                    return EXIT_CANCELLED;
                }
                Err(ProbeError::Failed(msg)) => {
                    eprintln!("error: {msg}");
                    if opts.jsonl {
                        let r = UploadAttemptReport::from_pre_error(
                            "od-cli",
                            TransportBackend::Tcp,
                            clock_kind,
                            device_id,
                            Some(fixture_name.to_string()),
                            opts.refresh_mode,
                            "probe_failed",
                            msg,
                        )
                        .with_discovery(lan.report_info);
                        emit_report(&r, true);
                    }
                    return EXIT_RUNTIME;
                }
            };
            if let Ok(negotiated_payload) =
                effective_cli_payload(max_payload, transport.negotiated_protection_overhead())
            {
                let _ = coord.update_device_max_payload(dev, negotiated_payload);
            }
            let ResolvedUploadFrame {
                frame,
                drive_mode: resolved_drive_mode,
                multipass,
                preview_rgb: photo_preview,
            } = match resolve_upload_frame(fixture_name, named_frame, &snap, &opts) {
                Ok(f) => f,
                Err((code, err_code, msg)) => {
                    eprintln!("error: {msg}");
                    if opts.jsonl {
                        let r = UploadAttemptReport::from_pre_error(
                            "od-cli",
                            TransportBackend::Tcp,
                            clock_kind,
                            device_id,
                            Some(fixture_name.to_string()),
                            opts.refresh_mode,
                            err_code,
                            msg,
                        )
                        .with_discovery(lan.report_info);
                        emit_report(&r, true);
                    }
                    return code;
                }
            };
            if let Some(preview_path) = opts.preview_out.as_deref() {
                if let Err(msg) =
                    render_only::write_preview_png(preview_path, &frame, photo_preview.as_deref())
                {
                    eprintln!("error: {msg}");
                    if opts.jsonl {
                        let r = UploadAttemptReport::from_pre_error(
                            "od-cli",
                            TransportBackend::Tcp,
                            clock_kind,
                            device_id,
                            Some(fixture_name.to_string()),
                            opts.refresh_mode,
                            "preview_write_failed",
                            msg,
                        )
                        .with_discovery(lan.report_info);
                        emit_report(&r, true);
                    }
                    return EXIT_RUNTIME;
                }
            }
            let require_auth = auth.device_requires_auth(dev);
            let (display, mut driver) =
                Display::new(dev, CallerId::new("od-cli"), coord, auth, transport, clock);
            driver.set_require_auth(require_auth);
            block_on_pair(driver.run(), async {
                run_upload_session(
                    &display,
                    || raw_transport.metrics_snapshot(),
                    || raw_transport.reset_attempt_metrics(),
                    clock_kind,
                    &opts,
                    &device_id,
                    Some(&lan.report_info),
                    fixture_name,
                    &frame,
                    before_frame.as_ref(),
                    seed_frame.as_ref(),
                    resolved_drive_mode,
                    multipass.as_ref(),
                )
                .await
            })
        }
        TransportBackend::Ble => run_upload_ble(
            &opts,
            &device_id,
            fixture_name,
            named_frame,
            before_frame.as_ref(),
            seed_frame.as_ref(),
        ),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_upload_session(
    display: &Display,
    get_metrics: impl Fn() -> TransportMetrics,
    reset_metrics: impl Fn(),
    clock_kind: ClockKind,
    opts: &UploadArgs,
    device_id: &str,
    discovery_info: Option<&DiscoveryReportInfo>,
    fixture_name: &str,
    frame: &IndexedFrame,
    before_frame: Option<&IndexedFrame>,
    seed_frame: Option<&IndexedFrame>,
    drive_mode: Option<u8>,
    multipass: Option<&od_host::update::MultipassEncoding>,
) -> u8 {
    let mut seed_run_id = None;
    if let (Some(seed_name), Some(sf)) = (opts.seed.as_deref(), seed_frame) {
        let raw_bytes = sf.pack_full().unwrap_or_default().len();
        let seed_res = execute_interruptible_update(
            display,
            UpdateKind::Full,
            sf,
            UpdateOptions {
                fixture_id: Some(seed_name.to_string()),
                compression: opts.compression,
                establish_baseline: true,
                ..UpdateOptions::default()
            },
        )
        .await;
        let metrics = get_metrics();
        let events = display.events();
        let mut report = UploadAttemptReport::from_update_result(
            "od-cli",
            opts.transport,
            clock_kind,
            device_id,
            Some(seed_name.to_string()),
            None,
            UpdateKind::Full,
            raw_bytes,
            &seed_res,
            &events,
            &metrics,
        );
        if let Some(disc) = discovery_info {
            report = report.with_discovery(disc.clone());
        }
        emit_report(&report, opts.jsonl);
        match seed_res {
            Ok(out) => {
                seed_run_id = Some(out.run_id.0);
                reset_metrics();
            }
            Err(err) => {
                eprintln!("error: seed upload failed: {err}");
                return exit_code_for_error(&err);
            }
        }
    }

    let update_opts = UpdateOptions {
        fixture_id: Some(fixture_name.to_string()),
        compression: opts.compression,
        establish_baseline: opts.establish_baseline,
        drive_mode,
        ..UpdateOptions::default()
    };

    let (raw_bytes, res) = execute_single_update(
        display,
        opts.refresh_mode,
        frame,
        before_frame,
        &opts.regions,
        update_opts,
        multipass,
    )
    .await;

    let metrics = get_metrics();
    let events = display.events();
    let mut report = UploadAttemptReport::from_update_result(
        "od-cli",
        opts.transport,
        clock_kind,
        device_id,
        Some(fixture_name.to_string()),
        seed_run_id,
        opts.refresh_mode,
        raw_bytes,
        &res,
        &events,
        &metrics,
    );
    if let Some(disc) = discovery_info {
        report = report.with_discovery(disc.clone());
    }
    emit_report(&report, opts.jsonl);

    match res {
        Ok(_) => EXIT_OK,
        Err(err) => {
            eprintln!("error: {err}");
            exit_code_for_error(&err)
        }
    }
}

async fn execute_interruptible_update<Src: od_host::update::UpdateSource>(
    display: &Display,
    kind: UpdateKind,
    source: Src,
    update_opts: UpdateOptions,
) -> Result<UpdateOutcome, UpdateError> {
    if interrupt::is_interrupted() {
        return Err(UpdateError::Cancelled);
    }
    let job = display.submit(kind, source, update_opts).await?;
    let mut wait_fut = pin!(display.wait_outcome(job));
    match select2(wait_fut.as_mut(), Some(interrupt::wait_for_interrupt())).await {
        Select2::First(res) => res,
        Select2::Second(()) => {
            let _ = display.cancel(job).await;
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let timeout_fut = std::future::poll_fn(|_cx| {
                if std::time::Instant::now() >= deadline {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            });
            match select2(wait_fut.as_mut(), Some(timeout_fut)).await {
                Select2::First(res) => res,
                Select2::Second(()) => Err(UpdateError::Cancelled),
            }
        }
    }
}

async fn execute_single_update(
    display: &Display,
    kind: UpdateKind,
    frame: &IndexedFrame,
    before_frame: Option<&IndexedFrame>,
    regions: &[PartialRect],
    update_opts: UpdateOptions,
    multipass: Option<&od_host::update::MultipassEncoding>,
) -> (usize, Result<UpdateOutcome, UpdateError>) {
    if let Some(before) = before_frame {
        match Diff::between(before, frame) {
            Ok(diff) => {
                let raw = frame.pack_full().unwrap_or_default().len();
                (
                    raw,
                    execute_interruptible_update(display, kind, diff, update_opts).await,
                )
            }
            Err(err) => (0, Err(err)),
        }
    } else if regions.len() == 1 {
        match Region::new(regions[0], frame) {
            Ok(reg) => {
                let raw = frame
                    .pack_partial_1bpp(regions[0])
                    .unwrap_or_default()
                    .len();
                (
                    raw,
                    execute_interruptible_update(display, kind, reg, update_opts).await,
                )
            }
            Err(err) => (0, Err(err)),
        }
    } else if regions.len() > 1 {
        match Regions::new(regions, frame) {
            Ok(regs) => {
                let raw = frame.pack_full().unwrap_or_default().len();
                (
                    raw,
                    execute_interruptible_update(display, kind, regs, update_opts).await,
                )
            }
            Err(err) => (0, Err(err)),
        }
    } else if let Some(encoding) = multipass {
        let mp = od_host::update::MultipassFrame {
            frame: frame.clone(),
            encoding: encoding.clone(),
        };
        let raw = mp.pack_full().unwrap_or_default().len();
        (
            raw,
            execute_interruptible_update(display, kind, mp, update_opts).await,
        )
    } else {
        let raw = frame.pack_full().unwrap_or_default().len();
        (
            raw,
            execute_interruptible_update(display, kind, frame, update_opts).await,
        )
    }
}

/// Selects the initial [`od_proto::budget::ProtectionOverhead`] for a CLI
/// transport session from an explicit `--encryption-key` / `OD_ENCRYPTION_KEY`
/// or a claimed SEC2 record in [`open_cli_vault`] (`OD-165` / `OD-33`).
#[cfg_attr(not(feature = "ble-btleplug"), allow(dead_code))]
pub(crate) fn configured_cli_protection_overhead(
    device_key: &str,
    encryption_key: Option<&[u8; 16]>,
) -> od_proto::budget::ProtectionOverhead {
    configured_cli_protection_overhead_for_keys(&[device_key.to_string()], encryption_key)
}

pub(crate) fn configured_cli_protection_overhead_for_keys(
    device_keys: &[String],
    encryption_key: Option<&[u8; 16]>,
) -> od_proto::budget::ProtectionOverhead {
    if encryption_key.is_some() {
        return od_proto::budget::ProtectionOverhead::Sec2H2d;
    }
    let probe_id = DeviceId(1);
    let auth = build_cli_authenticator_for_keys(probe_id, device_keys, None);
    auth.configured_protection_overhead(probe_id)
}

/// Record-sealing byte expansion added on top of an unsealed `[cmd_hi, cmd_lo, ...]`
/// command frame (`OD_SEC2_SEALED_OVERHEAD_H2D = 18` includes the 2-byte command
/// opcode already counted in `Coordinator`'s frame budget, so sealing adds `4 B ctr + 12 B tag = 16 B`).
const fn record_expansion_bytes(overhead: od_proto::budget::ProtectionOverhead) -> usize {
    match overhead {
        od_proto::budget::ProtectionOverhead::Plain => 0,
        od_proto::budget::ProtectionOverhead::Sec2H2d => {
            (od_proto::generated::wire_constants::OD_SEC2_SEALED_OVERHEAD_H2D as usize)
                .saturating_sub(2)
        }
        other => other.bytes(),
    }
}

/// Checked CLI plaintext command-frame budget after accounting for session
/// [`od_proto::budget::ProtectionOverhead`] (`OD-165` / `OD-172`). Rejects routes
/// too small to carry even a 2-byte command header instead of clamping upward to 20 bytes.
pub(crate) fn effective_cli_payload(
    raw_payload: usize,
    overhead: od_proto::budget::ProtectionOverhead,
) -> Result<usize, String> {
    let overhead_bytes = record_expansion_bytes(overhead);
    od_proto::budget::effective_plaintext_budget(
        raw_payload,
        overhead_bytes,
        od_host::coordinator::types::MIN_VIABLE_ROUTE_PAYLOAD,
    )
    .map(|cap| cap.0)
    .map_err(|err| {
        format!(
            "route payload budget too small (raw={raw_payload} B, overhead={overhead_bytes} B): {err:?}"
        )
    })
}

#[allow(dead_code)]
fn parse_tcp_endpoint(spec: &str) -> Result<(String, u16), String> {
    if spec.is_empty() {
        return Err("empty endpoint".into());
    }
    if let Some(rest) = spec.strip_prefix('[') {
        let Some((addr, tail)) = rest.split_once(']') else {
            return Err(format!("unclosed IPv6 bracket in '{spec}'"));
        };
        if addr.is_empty() {
            return Err(format!("empty IPv6 address in '{spec}'"));
        }
        let host = format!("[{addr}]");
        if tail.is_empty() {
            return Ok((host, 2446));
        }
        let Some(port_str) = tail.strip_prefix(':') else {
            return Err(format!("invalid endpoint '{spec}'"));
        };
        let port = port_str
            .parse::<u16>()
            .map_err(|e| format!("invalid port in '{spec}': {e}"))?;
        if port == 0 {
            return Err("port must be nonzero".into());
        }
        return Ok((host, port));
    }
    if spec.bytes().filter(|&b| b == b':').count() > 1 {
        // Bare IPv6 address without brackets (e.g. `fd00::1`): bracket it with default port.
        return Ok((format!("[{spec}]"), 2446));
    }
    if let Some((host, port_str)) = spec.rsplit_once(':') {
        if host.is_empty() {
            return Err(format!("invalid endpoint '{spec}'"));
        }
        let port = port_str
            .parse::<u16>()
            .map_err(|e| format!("invalid port in '{spec}': {e}"))?;
        if port == 0 {
            return Err("port must be nonzero".into());
        }
        Ok((host.to_string(), port))
    } else {
        Ok((spec.to_string(), 2446))
    }
}

fn block_on_pair<F: Future, D: Future>(driver_fut: D, client_fut: F) -> F::Output {
    let mut drv = pin!(driver_fut);
    let mut cli = pin!(client_fut);
    let mut cx = Context::from_waker(Waker::noop());
    let mut drv_done = false;
    loop {
        if let Poll::Ready(out) = cli.as_mut().poll(&mut cx) {
            return out;
        }
        if !drv_done && drv.as_mut().poll(&mut cx).is_ready() {
            drv_done = true;
        }
        if let Poll::Ready(out) = cli.as_mut().poll(&mut cx) {
            return out;
        }
        if drv_done {
            panic!("display driver exited before client future resolved");
        }
        thread::sleep(Duration::from_millis(1));
    }
}

fn block_on_single<F: Future>(fut: F) -> F::Output {
    let mut pinned = pin!(fut);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(out) = pinned.as_mut().poll(&mut cx) {
            return out;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

enum Select2<A, B> {
    First(A),
    Second(B),
}

async fn select2<A, B, FA: Future<Output = A>, FB: Future<Output = B>>(
    fa: FA,
    fb: Option<FB>,
) -> Select2<A, B> {
    let mut fa = pin!(fa);
    let mut fb = pin!(fb);
    std::future::poll_fn(|cx| {
        if let Poll::Ready(a) = fa.as_mut().poll(cx) {
            return Poll::Ready(Select2::First(a));
        }
        if let Some(b_fut) = fb.as_mut().as_pin_mut() {
            if let Poll::Ready(b) = b_fut.poll(cx) {
                return Poll::Ready(Select2::Second(b));
            }
        }
        Poll::Pending
    })
    .await
}

pub(crate) fn open_cli_vault() -> Option<SharedDeviceVault> {
    if let Ok(path) = env::var("OD_VAULT_PATH") {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            return SharedDeviceVault::open_protected(trimmed).ok();
        }
    }
    let home = env::var_os("HOME")?;
    let path = std::path::PathBuf::from(home)
        .join(".config")
        .join("opendisplay")
        .join("device_vault.sqlite3");
    SharedDeviceVault::open_protected(path).ok()
}

#[cfg_attr(not(feature = "ble-btleplug"), allow(dead_code))]
pub(crate) fn build_cli_authenticator(
    dev: DeviceId,
    device_key: &str,
    encryption_key: Option<[u8; 16]>,
) -> VaultAuthenticator {
    build_cli_authenticator_for_keys(dev, &[device_key.to_string()], encryption_key)
}

pub(crate) fn build_cli_authenticator_for_keys(
    dev: DeviceId,
    device_keys: &[String],
    encryption_key: Option<[u8; 16]>,
) -> VaultAuthenticator {
    let vault = open_cli_vault();
    let mut auth = match vault.clone() {
        Some(v) => VaultAuthenticator::with_vault(v),
        None => VaultAuthenticator::unclaimed_only(),
    };
    let selected_key = device_keys
        .iter()
        .find(|candidate| {
            let Some(v) = vault.as_ref() else {
                return false;
            };
            let mut probe = VaultAuthenticator::with_vault(v.clone());
            probe.bind_device(dev, candidate.as_str());
            probe.device_requires_auth(dev)
                || probe.configured_protection_overhead(dev)
                    != od_proto::budget::ProtectionOverhead::Plain
        })
        .or_else(|| device_keys.first());
    if let Some(k) = selected_key {
        auth.bind_device(dev, k.as_str());
    }
    if let Some(key) = encryption_key {
        auth = auth.with_override_key(AuthProtocol::Sec2Ecdh, KeyMaterial::from_bytes(key), None);
    }
    auth
}

#[derive(Debug)]
enum ProbeError {
    Cancelled,
    Failed(String),
}

async fn probe_device<T: AsyncTransport, C: AsyncClock>(
    coord: &mut Coordinator<MemoryStorage>,
    dev: DeviceId,
    transport: &mut T,
    clock: &mut C,
    auth: &mut VaultAuthenticator,
    disconnect_after: bool,
) -> Result<DeviceSnapshot, ProbeError> {
    if interrupt::is_interrupted() {
        return Err(ProbeError::Cancelled);
    }
    let caller = CallerId::new("od-cli-probe");
    let now = clock.now_ms();
    let permissions = CallerPermissions {
        require_auth: auth.device_requires_auth(dev),
        ..CallerPermissions::default()
    };
    let ident_job = coord
        .submit_job(
            now,
            caller.clone(),
            permissions,
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadIdent,
        )
        .map_err(|e| ProbeError::Failed(format!("submit ReadIdent failed: {e:?}")))?;
    let cfg_job = coord
        .submit_job(
            now,
            caller.clone(),
            permissions,
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .map_err(|e| ProbeError::Failed(format!("submit ReadConfig failed: {e:?}")))?;

    let mut ident_done: Option<TerminalOutcome> = None;
    let mut cfg_done: Option<TerminalOutcome> = None;
    let mut cancelling = false;
    let mut cancel_deadline: Option<std::time::Instant> = None;

    let mut pending_event: Option<CoordinatorEvent> = None;
    loop {
        let now_ms = clock.now_ms();
        if interrupt::is_interrupted() && !cancelling {
            cancelling = true;
            cancel_deadline = Some(std::time::Instant::now() + Duration::from_secs(3));
            if ident_done.is_none() {
                if let Ok(eff) = coord.cancel_job(now_ms, &caller, ident_job) {
                    if !eff.is_empty() {
                        transport.dispatch(eff, now_ms).await;
                    }
                }
            }
            if cfg_done.is_none() {
                if let Ok(eff) = coord.cancel_job(now_ms, &caller, cfg_job) {
                    if !eff.is_empty() {
                        transport.dispatch(eff, now_ms).await;
                    }
                }
            }
        }
        let turn = coord.step_turn(now_ms, pending_event.take(), auth);
        let eff = turn.effects.into_vec();
        if !eff.is_empty() {
            transport.dispatch(eff, now_ms).await;
        }
        if ident_done.is_none() {
            if let ResultLookup::Completed(out) = coord.lookup_result(now_ms, &caller, ident_job) {
                let connect_failed = !cancelling
                    && matches!(
                        out,
                        TerminalOutcome::TimedOut {
                            phase: TimeoutPhase::Connect,
                            ..
                        } | TerminalOutcome::Failed {
                            reason: FailureReason::Transport(_),
                            ..
                        }
                    );
                if connect_failed {
                    let _ = coord.cancel_job(now_ms, &caller, cfg_job);
                    return Err(ProbeError::Failed(format!(
                        "device probe failed: ident={out:?}"
                    )));
                }
                ident_done = Some(out);
            }
        }
        if cfg_done.is_none() {
            if let ResultLookup::Completed(out) = coord.lookup_result(now_ms, &caller, cfg_job) {
                cfg_done = Some(out);
            }
        }
        if cancelling {
            if ident_done.is_some() && cfg_done.is_some() {
                return Err(ProbeError::Cancelled);
            }
            if cancel_deadline.is_some_and(|dl| std::time::Instant::now() >= dl) {
                return Err(ProbeError::Cancelled);
            }
        } else if let (Some(id_out), Some(cfg_out)) = (&ident_done, &cfg_done) {
            let snap = coord
                .snapshot()
                .devices
                .into_iter()
                .find(|d| d.device_id == dev)
                .ok_or_else(|| {
                    ProbeError::Failed("probed device missing from snapshot".to_string())
                })?;
            if disconnect_after {
                if let ConnectionStateSnapshot::Connected {
                    handle, generation, ..
                } = snap.connection
                {
                    transport
                        .dispatch(
                            vec![CoordinatorEffect::Disconnect {
                                device_id: dev,
                                handle,
                                generation,
                            }],
                            clock.now_ms(),
                        )
                        .await;
                }
            }
            let cfg_ok = matches!(cfg_out, TerminalOutcome::Completed(_));
            let id_ok = matches!(id_out, TerminalOutcome::Completed(_));
            if !cfg_ok && !id_ok {
                return Err(ProbeError::Failed(format!(
                    "device probe failed: ident={id_out:?}, config={cfg_out:?}"
                )));
            }
            return Ok(snap);
        }

        let sleep_fut = match turn.next_wake {
            WakePlan::Ready => continue,
            WakePlan::WaitUntil(d) => Some(clock.sleep_until(d)),
            WakePlan::Parked => None,
        };
        let wait_fut = async {
            match select2(transport.next_event(), sleep_fut).await {
                Select2::First(ev) => Some(ev),
                Select2::Second(()) => None,
            }
        };
        let intr_fut = (!cancelling).then(interrupt::wait_for_interrupt);
        match select2(wait_fut, intr_fut).await {
            Select2::First(Some(Some(ev))) => {
                pending_event = Some(ev);
            }
            Select2::First(Some(None)) => {
                if cancelling {
                    return Err(ProbeError::Cancelled);
                }
                return Err(ProbeError::Failed(
                    "transport closed before probe completed".into(),
                ));
            }
            Select2::First(None) | Select2::Second(()) => {}
        }
    }
}

fn emit_snapshot_info(
    transport_name: &str,
    device_id: &str,
    max_payload: usize,
    snap: &DeviceSnapshot,
    discovery: Option<&DiscoveryReportInfo>,
    jsonl: bool,
) {
    let (w, h) = snap.panel.unwrap_or((0, 0));
    let target = snap
        .target
        .map(|t| format!("{t:?}"))
        .unwrap_or_else(|| "unknown".into());
    let supports_fast = snap
        .drive_capabilities
        .is_some_and(|d| d.supports_fast_mono());
    let color_scheme = snap.drive_capabilities.map(|d| d.color_scheme());
    let tc = snap.transfer_capabilities;
    if jsonl {
        let cs_json = color_scheme.map_or_else(|| "null".into(), |c| c.to_string());
        let disc_suffix = match discovery {
            Some(d) => format!(
                ",\"discovery\":{},\"resolved_host\":{},\"service_port\":{},\"discovery_us\":{},\"advertised_mac\":{},\"instance_name\":{}",
                json_escape(d.method.as_str()),
                json_escape(&d.resolved_host),
                d.service_port,
                d.discovery_us,
                d.advertised_mac.as_deref().map_or_else(|| "null".into(), json_escape),
                d.instance_name.as_deref().map_or_else(|| "null".into(), json_escape),
            ),
            None => String::new(),
        };
        println!(
            "{{\"schema_version\":{},\"transport\":{},\"device_id\":{},\"target\":{},\"width\":{},\"height\":{},\"is_1bpp\":{},\"color_scheme\":{},\"supports_pipe\":{},\"supports_partial\":{},\"supports_fast_refresh\":{},\"supports_compression\":{},\"max_payload\":{}{}}}",
            REPORT_SCHEMA_VERSION,
            json_escape(transport_name),
            json_escape(device_id),
            json_escape(&target),
            w,
            h,
            tc.is_1bpp,
            cs_json,
            tc.supports_pipe,
            tc.supports_partial,
            supports_fast,
            tc.supports_compression,
            max_payload,
            disc_suffix
        );
    } else {
        let disc_txt = match discovery {
            Some(d) => {
                let mac_part = d
                    .advertised_mac
                    .as_deref()
                    .map(|m| format!(" mac={m}"))
                    .unwrap_or_default();
                format!(
                    " discovery={} endpoint={}:{} discovery_us={}{}",
                    d.method.as_str(),
                    d.resolved_host,
                    d.service_port,
                    d.discovery_us,
                    mac_part
                )
            }
            None => String::new(),
        };
        let modes_suffix = if snap.drive_modes.is_empty() {
            String::new()
        } else {
            let list = snap
                .drive_modes
                .iter()
                .map(|m| format!("{}:{}({})", m.mode_index, m.name, m.color_scheme))
                .collect::<Vec<_>>()
                .join(",");
            format!(" modes=[{list}]")
        };
        println!(
            "device={} transport={} target={} panel={}x{} 1bpp={} color_scheme={:?} pipe={} partial={} fast={} compression={} max_payload={}{}{}",
            device_id,
            transport_name,
            target,
            w,
            h,
            tc.is_1bpp,
            color_scheme,
            tc.supports_pipe,
            tc.supports_partial,
            supports_fast,
            tc.supports_compression,
            max_payload,
            disc_txt,
            modes_suffix
        );
    }
}

pub(crate) fn is_pattern_spec(spec: &str) -> bool {
    spec.starts_with("pattern:")
}

fn validate_pattern_spec(spec: &str) -> Result<(), String> {
    match spec {
        "pattern:checker"
        | "pattern:stripes"
        | "pattern:bars"
        | "pattern:solid"
        | "pattern:orientation" => Ok(()),
        other => Err(format!(
            "unknown pattern '{other}' (expected pattern:checker, pattern:stripes, pattern:bars, pattern:solid, or pattern:orientation)"
        )),
    }
}

fn draw_rect(pixels: &mut [u8], dims: (usize, usize), rect: [usize; 4], val: u8) {
    let (w, h) = dims;
    let [x0, y0, x1, y1] = rect;
    for y in y0..y1.min(h) {
        let row = y * w;
        for x in x0..x1.min(w) {
            pixels[row + x] = val;
        }
    }
}

fn draw_orientation_pattern(pixels: &mut [u8], w: usize, h: usize, fg: u8, bg: u8) {
    pixels.fill(bg);
    let border = (w.min(h) / 100).max(2);
    draw_rect(pixels, (w, h), [0, 0, w, border], fg);
    draw_rect(pixels, (w, h), [0, h.saturating_sub(border), w, h], fg);
    draw_rect(pixels, (w, h), [0, 0, border, h], fg);
    draw_rect(pixels, (w, h), [w.saturating_sub(border), 0, w, h], fg);

    let scale = (w.min(h) / 60).max(1);
    let glyph = |ch: char| -> [u8; 7] {
        match ch {
            'T' => [
                0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
            ],
            'L' => [
                0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111,
            ],
            'R' => [
                0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
            ],
            'B' => [
                0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110,
            ],
            'O' => [
                0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
            ],
            'D' => [
                0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110,
            ],
            _ => [0; 7],
        }
    };
    let mut draw_text = |x: usize, y: usize, text: &str| {
        for (ci, ch) in text.chars().enumerate() {
            let gx = x + ci * 6 * scale;
            for (ry, row_bits) in glyph(ch).into_iter().enumerate() {
                for rx in 0..5 {
                    if (row_bits >> (4 - rx)) & 1 != 0 {
                        draw_rect(
                            pixels,
                            (w, h),
                            [
                                gx + rx * scale,
                                y + ry * scale,
                                gx + (rx + 1) * scale,
                                y + (ry + 1) * scale,
                            ],
                            fg,
                        );
                    }
                }
            }
        }
    };

    let pad = border * 3;
    let label_w = 11 * scale;
    let label_h = 7 * scale;
    draw_text(pad, pad, "TL");
    draw_text(w.saturating_sub(pad + label_w), pad, "TR");
    draw_text(pad, h.saturating_sub(pad + label_h), "BL");
    draw_text(
        w.saturating_sub(pad + label_w),
        h.saturating_sub(pad + label_h),
        "BR",
    );
    draw_text(
        w.saturating_sub(label_w) / 2,
        h.saturating_sub(label_h) / 2,
        "OD",
    );
    // Asymmetric solid black square near TL so orientation/mirroring is unmistakable.
    let sq = 6 * scale;
    draw_rect(
        pixels,
        (w, h),
        [pad + label_w + pad, pad, pad + label_w + pad + sq, pad + sq],
        fg,
    );
}

pub(crate) fn synthesize_pattern(
    spec: &str,
    width: u16,
    height: u16,
    scheme: ColorScheme,
) -> Result<IndexedFrame, String> {
    validate_pattern_spec(spec)?;
    if width == 0 || height == 0 {
        return Err("cannot synthesize pattern for 0x0 panel".into());
    }
    let palette: &[u8] = match scheme {
        ColorScheme::Mono1Bpp => &[0, 1],
        ColorScheme::BwrDualPlane | ColorScheme::BwyDualPlane => &[0, 1, 2],
        ColorScheme::Bwry2Bpp => &[0, 1, 2, 3],
        ColorScheme::Spectra6Nibble => &[0, 1, 2, 3, 4, 5],
        ColorScheme::Gray4Bpp2 => &[0, 1, 2, 3],
        ColorScheme::Gray16Bpp4 => &[0, 4, 8, 12, 15],
        ColorScheme::SevenColor => &[0, 1, 2, 3, 4, 5, 6],
    };
    let w = width as usize;
    let h = height as usize;
    let mut pixels = vec![0u8; w * h];
    if spec == "pattern:orientation" {
        draw_orientation_pattern(&mut pixels, w, h, palette[0], palette[1]);
    } else {
        for y in 0..h {
            for x in 0..w {
                let val = match spec {
                    "pattern:checker" => palette[((x / 8) + (y / 8)) % 2],
                    "pattern:stripes" => palette[(y / 8) % 2],
                    "pattern:bars" => palette[(x * palette.len() / w) % palette.len()],
                    "pattern:solid" => palette[1],
                    _ => palette[0],
                };
                pixels[y * w + x] = val;
            }
        }
    }
    Ok(IndexedFrame {
        width,
        height,
        scheme,
        layout: FrameLayout::default(),
        pixels,
    })
}

fn resolve_drive_mode(
    spec: &str,
    modes: &[od_host::coordinator::types::DriveModeSummary],
) -> Result<(u8, u8), String> {
    if modes.is_empty() {
        return Err(format!(
            "device did not advertise any Flex DisplayMode entries for --drive-mode '{spec}'"
        ));
    }
    if let Ok(idx) = spec.parse::<u8>() {
        if let Some(m) = modes.iter().find(|m| m.mode_index == idx) {
            return Ok((m.mode_index, m.color_scheme));
        }
    }
    if let Some(m) = modes.iter().find(|m| m.name.eq_ignore_ascii_case(spec)) {
        return Ok((m.mode_index, m.color_scheme));
    }
    let avail = modes
        .iter()
        .map(|m| format!("{}:{}", m.mode_index, m.name))
        .collect::<Vec<_>>()
        .join(", ");
    Err(format!(
        "unknown drive mode '{spec}'; available modes: [{avail}]"
    ))
}

struct ResolvedUploadFrame {
    frame: IndexedFrame,
    drive_mode: Option<u8>,
    multipass: Option<od_host::update::MultipassEncoding>,
    preview_rgb: Option<Vec<u8>>,
}

fn resolve_upload_frame(
    fixture_name: &str,
    named_frame: Option<IndexedFrame>,
    snap: &DeviceSnapshot,
    opts: &UploadArgs,
) -> Result<ResolvedUploadFrame, (u8, &'static str, String)> {
    let resolved_drive = match opts.drive_mode.as_deref() {
        Some(spec) => Some(
            resolve_drive_mode(spec, &snap.drive_modes)
                .map_err(|e| (EXIT_USAGE, "invalid_drive_mode", e))?,
        ),
        None => None,
    };
    let multipass = resolved_drive
        .and_then(|(idx, _)| od_host::update::MultipassEncoding::from_snapshot(snap, idx))
        .map(|(_, enc)| enc);
    if let Some(f) = named_frame {
        return Ok(ResolvedUploadFrame {
            frame: f,
            drive_mode: resolved_drive.map(|(idx, _)| idx),
            multipass,
            preview_rgb: None,
        });
    }
    let (w, h) = snap.panel.ok_or_else(|| {
        (
            EXIT_RUNTIME,
            "panel_unknown",
            "device did not report panel dimensions in ReadIdent/ReadConfig".to_string(),
        )
    })?;
    let scheme = resolved_drive
        .and_then(|(idx, _)| {
            od_host::update::MultipassEncoding::from_snapshot(snap, idx).map(|(s, _)| s)
        })
        .or_else(|| resolved_drive.and_then(|(_, cs)| ColorScheme::from_display_config(cs)))
        .or_else(|| {
            snap.drive_capabilities
                .and_then(|d| ColorScheme::from_display_config(d.color_scheme()))
        })
        .unwrap_or(if snap.transfer_capabilities.is_1bpp {
            ColorScheme::Mono1Bpp
        } else {
            ColorScheme::BwrDualPlane
        });
    if is_pattern_spec(fixture_name) {
        let frame = synthesize_pattern(fixture_name, w, h, scheme)
            .map_err(|e| (EXIT_USAGE, "invalid_pattern", e))?;
        Ok(ResolvedUploadFrame {
            frame,
            drive_mode: resolved_drive.map(|(idx, _)| idx),
            multipass,
            preview_rgb: None,
        })
    } else {
        let rendered = render_image_file(fixture_name, w, h, scheme, opts)?;
        Ok(ResolvedUploadFrame {
            frame: rendered.frame,
            drive_mode: resolved_drive.map(|(idx, _)| idx),
            multipass,
            preview_rgb: rendered.preview_rgb,
        })
    }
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

#[cfg(feature = "photo-decode")]
pub(crate) fn render_image_file(
    path_str: &str,
    width: u16,
    height: u16,
    scheme: ColorScheme,
    opts: &UploadArgs,
) -> Result<render_only::PreparedPhotoRender, (u8, &'static str, String)> {
    use od_photo::{
        dither_image_file_with, DecodeLimits, DisplayPalette, DitherAlgorithm, FitMode,
        RenderSettings, Rotation, SourceTransform,
    };

    let algorithm = opts
        .dither
        .parse::<DitherAlgorithm>()
        .map_err(|e| (EXIT_USAGE, "invalid_dither", e.to_string()))?;
    let fit = opts
        .fit
        .parse::<FitMode>()
        .map_err(|e| (EXIT_USAGE, "invalid_fit", e.to_string()))?;
    let user_rotation = opts
        .rotate
        .parse::<Rotation>()
        .map_err(|e| (EXIT_USAGE, "invalid_rotate", e.to_string()))?;
    let palette = match opts.palette.as_deref() {
        Some(spec) if std::path::Path::new(spec).is_file() => {
            let json = std::fs::read_to_string(spec).map_err(|e| {
                (
                    EXIT_USAGE,
                    "invalid_palette",
                    format!("failed to read palette '{spec}': {e}"),
                )
            })?;
            DisplayPalette::from_json(spec, scheme, &json).map_err(|e| match e {
                od_photo::PhotoError::IncompatiblePalette { .. } => {
                    (EXIT_UNSUPPORTED, "incompatible_palette", e.to_string())
                }
                other => (EXIT_USAGE, "invalid_palette", other.to_string()),
            })?
        }
        Some(name) => {
            let pal = DisplayPalette::builtin_by_name(name)
                .map_err(|e| (EXIT_USAGE, "invalid_palette", e.to_string()))?;
            if pal.provenance().scheme != scheme {
                return Err((
                    EXIT_UNSUPPORTED,
                    "incompatible_palette",
                    format!(
                        "builtin palette '{name}' targets {:?}, which is incompatible with target panel scheme {scheme:?}",
                        pal.provenance().scheme
                    ),
                ));
            }
            pal
        }
        None => DisplayPalette::builtin(scheme)
            .map_err(|e| (EXIT_USAGE, "invalid_palette", e.to_string()))?,
    };
    let mut settings = RenderSettings {
        algorithm,
        auto_contrast: opts.auto_contrast,
        refine_dithering: opts.refine,
        ..Default::default()
    };
    if let Some(c) = opts.contrast {
        settings.contrast = c;
    }
    if let Some(e) = opts.exposure {
        settings.exposure = e;
    }
    if let Some(s) = opts.saturation {
        settings.saturation = s;
    }
    if let Some(t) = opts.tone {
        settings.tone = t;
    }
    let transform = SourceTransform {
        user_rotation,
        fit,
        ..SourceTransform::default()
    };
    let (_norm, result) = dither_image_file_with(
        std::path::Path::new(path_str),
        width,
        height,
        transform,
        DecodeLimits::default(),
        &palette,
        &settings,
    )
    .map_err(|e| (EXIT_USAGE, "image_decode_failed", e.to_string()))?;
    let _ = hex_encode;
    Ok(render_only::PreparedPhotoRender {
        frame: IndexedFrame {
            width,
            height,
            scheme,
            layout: FrameLayout::default(),
            pixels: result.canonical_pixels,
        },
        palette_id: result.palette_id,
        palette_sha256: Some(hex_encode(&result.palette_sha256)),
        preview_rgb: Some(result.preview_rgb),
        fingerprint_hex: Some(hex_encode(&result.fingerprint)),
    })
}

#[cfg(not(feature = "photo-decode"))]
pub(crate) fn render_image_file(
    path_str: &str,
    _width: u16,
    _height: u16,
    _scheme: ColorScheme,
    _opts: &UploadArgs,
) -> Result<render_only::PreparedPhotoRender, (u8, &'static str, String)> {
    let _ = hex_encode;
    Err((
        EXIT_UNSUPPORTED,
        "unsupported_feature",
        format!(
            "cannot decode image file '{path_str}': od-host built without 'photo-decode' feature"
        ),
    ))
}

#[cfg(feature = "ble-btleplug")]
fn format_mac(mac: [u8; 6]) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

#[cfg(feature = "ble-btleplug")]
fn run_scan_ble(timeout_ms: u64, adapter: Option<&str>, jsonl: bool) -> u8 {
    match od_host::ble::btleplug_backend::scan_btleplug(timeout_ms, adapter) {
        Ok(devs) => {
            for dev in devs {
                let mac_str = dev.mac_hint.map(format_mac);
                if jsonl {
                    let msd_json = dev.msd.map_or_else(
                        || "null".into(),
                        |m| {
                            format!(
                                "{{\"battery_mv\":{},\"temperature_half_c\":{},\"loop_counter\":{}}}",
                                m.battery_mv, m.temperature_half_c, m.loop_counter
                            )
                        },
                    );
                    println!(
                        "{{\"schema_version\":{},\"transport\":\"ble\",\"device_id\":{},\"mac\":{},\"display_name\":{},\"rssi\":{},\"msd\":{}}}",
                        REPORT_SCHEMA_VERSION,
                        json_escape(&dev.device_key.0),
                        mac_str.as_deref().map_or_else(|| "null".into(), json_escape),
                        dev.local_name.as_deref().map_or_else(|| "null".into(), json_escape),
                        dev.rssi.map_or_else(|| "null".into(), |r| r.to_string()),
                        msd_json
                    );
                } else {
                    let msd_txt = dev.msd.map_or_else(
                        || "-".into(),
                        |m| {
                            format!(
                                "{}mV/{:.1}C/cnt={}",
                                m.battery_mv,
                                f32::from(m.temperature_half_c) * 0.5,
                                m.loop_counter
                            )
                        },
                    );
                    println!(
                        "{}\tmac={}\tname={}\trssi={:?}\tmsd={}",
                        dev.device_key.0,
                        mac_str.as_deref().unwrap_or("-"),
                        dev.local_name.as_deref().unwrap_or("-"),
                        dev.rssi,
                        msd_txt
                    );
                }
            }
            EXIT_OK
        }
        Err(e) => {
            eprintln!("error: ble scan failed: {e}");
            if jsonl {
                emit_cli_json_error("ble_scan_failed", &e);
            }
            EXIT_RUNTIME
        }
    }
}

#[cfg(not(feature = "ble-btleplug"))]
fn run_scan_ble(_timeout_ms: u64, _adapter: Option<&str>, jsonl: bool) -> u8 {
    let msg = "BLE transport requires building od with --features ble-btleplug";
    eprintln!("error: {msg}");
    if jsonl {
        emit_cli_json_error("unsupported_transport", msg);
    }
    EXIT_UNSUPPORTED
}

#[cfg(feature = "ble-btleplug")]
struct BleDisconnectGuard(od_host::ble::btleplug_backend::BtleplugTransport);

#[cfg(feature = "ble-btleplug")]
impl Drop for BleDisconnectGuard {
    fn drop(&mut self) {
        self.0.disconnect_blocking();
    }
}

#[cfg(feature = "ble-btleplug")]
fn run_info_ble(
    device_id: &str,
    timeout_ms: u64,
    adapter: Option<&str>,
    max_payload: usize,
    encryption_key: Option<[u8; 16]>,
    jsonl: bool,
) -> u8 {
    let mut clock = SystemAsyncClock::new();
    let raw_transport = match od_host::ble::btleplug_backend::BtleplugTransport::new(
        device_id,
        adapter.map(str::to_string),
        timeout_ms,
        max_payload,
        clock.clone(),
    ) {
        Ok(t) => t,
        Err(msg) => {
            eprintln!("error: {msg}");
            if jsonl {
                emit_cli_json_error("ble_init_failed", &msg);
            }
            return EXIT_RUNTIME;
        }
    };
    let _ble_guard = BleDisconnectGuard(raw_transport.clone());
    let raw_payload = raw_transport.max_payload();
    let effective_payload = match effective_cli_payload(
        raw_payload,
        configured_cli_protection_overhead(device_id, encryption_key.as_ref()),
    ) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("error: {msg}");
            return EXIT_USAGE;
        }
    };
    let cfg = CoordinatorConfig {
        connect_timeout_ms: timeout_ms,
        write_timeout_ms: timeout_ms.min(10_000),
        ..CoordinatorConfig::default()
    };
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: RouteKind::Ble {
                    peripheral_id: device_id.to_string(),
                    address: None,
                },
                route_caps: RouteCapabilities {
                    max_payload: effective_payload,
                    supports_encryption: true,
                    ..RouteCapabilities::default()
                },
                display_name: Some(device_id.to_string()),
                hardware_key: Some(HardwareKey::Serial(device_id.to_string())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        )
        .expect("ble discovery");
    let mut auth = build_cli_authenticator(dev, device_id, encryption_key);
    let mut transport =
        VaultAuthTransport::new(raw_transport.clone(), auth.auth_handle(), raw_payload);
    match block_on_single(probe_device(
        &mut coord,
        dev,
        &mut transport,
        &mut clock,
        &mut auth,
        true,
    )) {
        Ok(snap) => {
            raw_transport.disconnect_blocking();
            let reported_payload =
                effective_cli_payload(raw_payload, transport.negotiated_protection_overhead())
                    .unwrap_or(effective_payload);
            emit_snapshot_info("ble", device_id, reported_payload, &snap, None, jsonl);
            EXIT_OK
        }
        Err(ProbeError::Cancelled) => {
            raw_transport.disconnect_blocking();
            eprintln!("error: device probe cancelled by SIGINT");
            if jsonl {
                emit_cli_json_error("cancelled", "device probe cancelled by SIGINT");
            }
            EXIT_CANCELLED
        }
        Err(ProbeError::Failed(msg)) => {
            raw_transport.disconnect_blocking();
            eprintln!("error: {msg}");
            if jsonl {
                emit_cli_json_error("probe_failed", &msg);
            }
            EXIT_RUNTIME
        }
    }
}

#[cfg(not(feature = "ble-btleplug"))]
fn run_info_ble(
    _device_id: &str,
    _timeout_ms: u64,
    _adapter: Option<&str>,
    _max_payload: usize,
    _encryption_key: Option<[u8; 16]>,
    jsonl: bool,
) -> u8 {
    let msg = "BLE transport requires building od with --features ble-btleplug";
    eprintln!("error: {msg}");
    if jsonl {
        emit_cli_json_error("unsupported_transport", msg);
    }
    EXIT_UNSUPPORTED
}

#[cfg(feature = "ble-btleplug")]
fn run_upload_ble(
    opts: &UploadArgs,
    device_id: &str,
    fixture_name: &str,
    named_frame: Option<IndexedFrame>,
    before_frame: Option<&IndexedFrame>,
    seed_frame: Option<&IndexedFrame>,
) -> u8 {
    let mut clock = SystemAsyncClock::new();
    let timeout_ms = opts.timeout_ms.unwrap_or(30_000);
    let max_payload = opts.mtu.unwrap_or(244);
    let raw_transport = match od_host::ble::btleplug_backend::BtleplugTransport::new(
        device_id,
        opts.adapter.clone(),
        timeout_ms,
        max_payload,
        clock.clone(),
    ) {
        Ok(t) => t,
        Err(msg) => {
            eprintln!("error: {msg}");
            if opts.jsonl {
                let r = UploadAttemptReport::from_pre_error(
                    "od-cli",
                    TransportBackend::Ble,
                    ClockKind::Hardware,
                    device_id,
                    Some(fixture_name.to_string()),
                    opts.refresh_mode,
                    "ble_init_failed",
                    msg,
                );
                emit_report(&r, true);
            }
            return EXIT_RUNTIME;
        }
    };
    let _ble_guard = BleDisconnectGuard(raw_transport.clone());
    let raw_payload = raw_transport.max_payload();
    let effective_payload = match effective_cli_payload(
        raw_payload,
        configured_cli_protection_overhead(device_id, opts.encryption_key.as_ref()),
    ) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("error: {msg}");
            return EXIT_USAGE;
        }
    };
    let cfg = CoordinatorConfig {
        connect_timeout_ms: timeout_ms,
        refresh_timeout_ms: timeout_ms,
        upload_inactivity_timeout_ms: timeout_ms,
        pipe_req_ack_every: opts
            .pipe_ack_every
            .unwrap_or(CoordinatorConfig::default().pipe_req_ack_every),
        ..CoordinatorConfig::default()
    };
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: RouteKind::Ble {
                    peripheral_id: device_id.to_string(),
                    address: None,
                },
                route_caps: RouteCapabilities {
                    max_payload: effective_payload,
                    supports_encryption: true,
                    ..RouteCapabilities::default()
                },
                display_name: Some(device_id.to_string()),
                hardware_key: Some(HardwareKey::Serial(device_id.to_string())),
                target_hint: None,
                panel_hint: named_frame.as_ref().map(|f| (f.width, f.height)),
                payload: DiscoveryPayload::None,
            },
        )
        .expect("ble discovery");

    let mut auth = build_cli_authenticator(dev, device_id, opts.encryption_key);
    let mut transport =
        VaultAuthTransport::new(raw_transport.clone(), auth.auth_handle(), raw_payload);
    let snap = match block_on_single(probe_device(
        &mut coord,
        dev,
        &mut transport,
        &mut clock,
        &mut auth,
        false,
    )) {
        Ok(s) => s,
        Err(ProbeError::Cancelled) => {
            raw_transport.disconnect_blocking();
            let msg = "upload cancelled during device probe";
            eprintln!("error: {msg}");
            if opts.jsonl {
                let mut r = UploadAttemptReport::from_pre_error(
                    "od-cli",
                    TransportBackend::Ble,
                    ClockKind::Hardware,
                    device_id,
                    Some(fixture_name.to_string()),
                    opts.refresh_mode,
                    "cancelled",
                    msg,
                );
                r.outcome = ReportOutcome::Cancelled;
                emit_report(&r, true);
            }
            return EXIT_CANCELLED;
        }
        Err(ProbeError::Failed(msg)) => {
            raw_transport.disconnect_blocking();
            eprintln!("error: {msg}");
            if opts.jsonl {
                let r = UploadAttemptReport::from_pre_error(
                    "od-cli",
                    TransportBackend::Ble,
                    ClockKind::Hardware,
                    device_id,
                    Some(fixture_name.to_string()),
                    opts.refresh_mode,
                    "probe_failed",
                    msg,
                );
                emit_report(&r, true);
            }
            return EXIT_RUNTIME;
        }
    };
    if let Ok(negotiated_payload) =
        effective_cli_payload(raw_payload, transport.negotiated_protection_overhead())
    {
        let _ = coord.update_device_max_payload(dev, negotiated_payload);
    }
    let ResolvedUploadFrame {
        frame,
        drive_mode: resolved_drive_mode,
        multipass,
        preview_rgb: photo_preview,
    } = match resolve_upload_frame(fixture_name, named_frame, &snap, opts) {
        Ok(f) => f,
        Err((code, err_code, msg)) => {
            raw_transport.disconnect_blocking();
            eprintln!("error: {msg}");
            if opts.jsonl {
                let r = UploadAttemptReport::from_pre_error(
                    "od-cli",
                    TransportBackend::Ble,
                    ClockKind::Hardware,
                    device_id,
                    Some(fixture_name.to_string()),
                    opts.refresh_mode,
                    err_code,
                    msg,
                );
                emit_report(&r, true);
            }
            return code;
        }
    };
    if let Some(preview_path) = opts.preview_out.as_deref() {
        if let Err(msg) =
            render_only::write_preview_png(preview_path, &frame, photo_preview.as_deref())
        {
            raw_transport.disconnect_blocking();
            eprintln!("error: {msg}");
            if opts.jsonl {
                let r = UploadAttemptReport::from_pre_error(
                    "od-cli",
                    TransportBackend::Ble,
                    ClockKind::Hardware,
                    device_id,
                    Some(fixture_name.to_string()),
                    opts.refresh_mode,
                    "preview_write_failed",
                    msg,
                );
                emit_report(&r, true);
            }
            return EXIT_RUNTIME;
        }
    }

    raw_transport.reset_attempt_metrics();
    let require_auth = auth.device_requires_auth(dev);
    let (display, mut driver) =
        Display::new(dev, CallerId::new("od-cli"), coord, auth, transport, clock);
    driver.set_require_auth(require_auth);
    let code = block_on_pair(driver.run(), async {
        run_upload_session(
            &display,
            || raw_transport.metrics_snapshot(),
            || raw_transport.reset_attempt_metrics(),
            ClockKind::Hardware,
            opts,
            device_id,
            None,
            fixture_name,
            &frame,
            before_frame,
            seed_frame,
            resolved_drive_mode,
            multipass.as_ref(),
        )
        .await
    });
    raw_transport.disconnect_blocking();
    code
}

#[cfg(not(feature = "ble-btleplug"))]
fn run_upload_ble(
    opts: &UploadArgs,
    device_id: &str,
    fixture_name: &str,
    _named_frame: Option<IndexedFrame>,
    _before_frame: Option<&IndexedFrame>,
    _seed_frame: Option<&IndexedFrame>,
) -> u8 {
    let msg = "BLE transport requires building od with --features ble-btleplug";
    eprintln!("error: {msg}");
    if opts.jsonl {
        let r = UploadAttemptReport::from_pre_error(
            "od-cli",
            TransportBackend::Ble,
            ClockKind::Hardware,
            device_id,
            Some(fixture_name.to_string()),
            opts.refresh_mode,
            "unsupported_transport",
            msg,
        );
        emit_report(&r, true);
    }
    EXIT_UNSUPPORTED
}

#[cfg(test)]
mod od165_budget_tests {
    use super::effective_cli_payload;
    use od_proto::budget::ProtectionOverhead;

    #[test]
    fn od165_cli_effective_payload_never_clamps_up_to_twenty() {
        // SEC2 H2D record sealing adds 4 B counter + 12 B tag = 16 B on top of `[cmd_hi, cmd_lo, ...]`.
        let h2d_expansion = 16usize;
        // 20 B wire - 16 B SEC2 expansion = 4 B (NOT 20 B).
        assert_eq!(
            effective_cli_payload(20, ProtectionOverhead::Sec2H2d),
            Ok(20 - h2d_expansion)
        );
        // 100 B wire - 16 B SEC2 expansion = 84 B exact unsealed command frame.
        assert_eq!(
            effective_cli_payload(100, ProtectionOverhead::Sec2H2d),
            Ok(84)
        );
        // Exact 4 B minimum viable route payload (`MIN_VIABLE_ROUTE_PAYLOAD`) passes; 1 B short (19 B) rejects.
        assert_eq!(
            effective_cli_payload(h2d_expansion + 4, ProtectionOverhead::Sec2H2d),
            Ok(4)
        );
        assert!(effective_cli_payload(h2d_expansion + 3, ProtectionOverhead::Sec2H2d).is_err());
        assert!(effective_cli_payload(h2d_expansion + 2, ProtectionOverhead::Sec2H2d).is_err());
        assert!(effective_cli_payload(h2d_expansion, ProtectionOverhead::Sec2H2d).is_err());
        // Standard BLE 244 B and larger LAN 1024 B frames across Plain, V1 (+31), and Sec2 (+16).
        assert_eq!(
            effective_cli_payload(244, ProtectionOverhead::Plain),
            Ok(244)
        );
        assert_eq!(
            effective_cli_payload(244, ProtectionOverhead::Sec2H2d),
            Ok(244 - h2d_expansion)
        );
        assert_eq!(
            effective_cli_payload(244, ProtectionOverhead::Custom(31)),
            Ok(244 - 31)
        );
        assert_eq!(
            effective_cli_payload(1024, ProtectionOverhead::Plain),
            Ok(1024)
        );
        assert_eq!(
            effective_cli_payload(1024, ProtectionOverhead::Sec2H2d),
            Ok(1024 - h2d_expansion)
        );
        // MTU reduction across attempts reflects the smaller route ceiling immediately.
        assert_eq!(
            effective_cli_payload(185 - 3, ProtectionOverhead::Sec2H2d),
            Ok(182 - h2d_expansion)
        );
    }
}
