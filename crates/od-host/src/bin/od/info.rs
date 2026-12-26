//! `od info`: probe scripted, LAN TCP, or BLE targets and print capabilities.

use od_host::auth::VaultAuthTransport;
#[cfg(feature = "ble-btleplug")]
use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::MemoryStorage;
use od_host::coordinator::types::{CoordinatorConfig, DeviceSnapshot};
#[cfg(feature = "ble-btleplug")]
use od_host::coordinator::types::{RouteCapabilities, RouteKind};
use od_host::coordinator::Coordinator;
use od_host::lan::{SystemAsyncClock, TcpTransport, LAN_MAX_PAYLOAD};
use od_host::report::{json_escape, DiscoveryReportInfo, TransportBackend, REPORT_SCHEMA_VERSION};
use od_host::scripted::find_scripted_device;

#[cfg(not(feature = "ble-btleplug"))]
use super::cli::EXIT_UNSUPPORTED;
use super::cli::{
    emit_cli_json_error, format_device_json, parse_cli_transport, resolve_encryption_key,
    CliTransportChoice, EXIT_CANCELLED, EXIT_OK, EXIT_RUNTIME, EXIT_USAGE,
};
use super::lan_target::{self, CliResolvedLanTarget};
use super::transport::{
    block_on_single, build_cli_authenticator_for_keys, configured_cli_protection_overhead_for_keys,
    effective_cli_payload, probe_device, resolve_transport_choice, ProbeError,
};
#[cfg(feature = "ble-btleplug")]
use super::transport::{
    build_cli_authenticator, configured_cli_protection_overhead, BleDisconnectGuard,
};

struct InfoArgs {
    transport_choice: CliTransportChoice,
    device_id: String,
    timeout_ms: Option<u64>,
    adapter: Option<String>,
    mtu: Option<usize>,
    encryption_key: Option<[u8; 16]>,
    jsonl: bool,
}

fn parse_info_args(args: &[String]) -> Result<InfoArgs, u8> {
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
                    return Err(EXIT_USAGE);
                };
                transport_choice = parse_cli_transport(val).map_err(|e| {
                    eprintln!("error: {e}");
                    EXIT_USAGE
                })?;
                i += 2;
            }
            "--device" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --device requires a value");
                    return Err(EXIT_USAGE);
                };
                device = Some(val.clone());
                i += 2;
            }
            "--timeout-ms" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --timeout-ms requires a value");
                    return Err(EXIT_USAGE);
                };
                match val.parse::<u64>() {
                    Ok(v) if v > 0 => timeout_ms = Some(v),
                    Ok(_) => {
                        eprintln!("error: --timeout-ms must be > 0");
                        return Err(EXIT_USAGE);
                    }
                    Err(e) => {
                        eprintln!("error: invalid --timeout-ms '{val}': {e}");
                        return Err(EXIT_USAGE);
                    }
                }
                i += 2;
            }
            "--adapter" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --adapter requires a value");
                    return Err(EXIT_USAGE);
                };
                adapter = Some(val.clone());
                i += 2;
            }
            "--mtu" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --mtu requires a value");
                    return Err(EXIT_USAGE);
                };
                match val.parse::<usize>() {
                    Ok(v) if v >= 20 => mtu = Some(v),
                    Ok(_) => {
                        eprintln!("error: --mtu must be >= 20");
                        return Err(EXIT_USAGE);
                    }
                    Err(e) => {
                        eprintln!("error: invalid --mtu '{val}': {e}");
                        return Err(EXIT_USAGE);
                    }
                }
                i += 2;
            }
            "--encryption-key" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --encryption-key requires a 32-hex-char value");
                    return Err(EXIT_USAGE);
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
                return Err(EXIT_USAGE);
            }
        }
    }

    let Some(device_id) = device else {
        let msg = "--device <ID> is required";
        eprintln!("error: {msg}");
        if jsonl {
            emit_cli_json_error("invalid_device", msg);
        }
        return Err(EXIT_USAGE);
    };
    let encryption_key = match resolve_encryption_key(encryption_key_arg.as_deref()) {
        Ok(k) => k,
        Err(msg) => {
            eprintln!("error: {msg}");
            if jsonl {
                emit_cli_json_error("invalid_encryption_key", &msg);
            }
            return Err(EXIT_USAGE);
        }
    };
    Ok(InfoArgs {
        transport_choice,
        device_id,
        timeout_ms,
        adapter,
        mtu,
        encryption_key,
        jsonl,
    })
}

pub(crate) fn run(args: &[String]) -> u8 {
    let opts = match parse_info_args(args) {
        Ok(o) => o,
        Err(code) => return code,
    };
    let (transport, pre_resolved_lan) =
        match resolve_transport_choice(opts.transport_choice, &opts.device_id, opts.timeout_ms) {
            Ok(resolved) => resolved,
            Err(err) => {
                eprintln!("error: {}", err.message);
                if opts.jsonl {
                    emit_cli_json_error(err.error_code, &err.message);
                }
                return err.exit_code;
            }
        };

    match transport {
        TransportBackend::Scripted => run_info_scripted(&opts.device_id, opts.jsonl),
        TransportBackend::Tcp => run_info_tcp(&opts, pre_resolved_lan),
        TransportBackend::Ble => run_info_ble(
            &opts.device_id,
            opts.timeout_ms.unwrap_or(15_000),
            opts.adapter.as_deref(),
            opts.mtu.unwrap_or(244),
            opts.encryption_key,
            opts.jsonl,
        ),
    }
}

fn run_info_scripted(device_id: &str, jsonl: bool) -> u8 {
    let Some(dev) = find_scripted_device(device_id) else {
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

fn run_info_tcp(opts: &InfoArgs, pre_resolved_lan: Option<CliResolvedLanTarget>) -> u8 {
    let lan = match pre_resolved_lan {
        Some(l) => l,
        None => match lan_target::resolve_cli_lan_target(&opts.device_id, opts.timeout_ms) {
            Ok(l) => l,
            Err(err) => {
                eprintln!("error: {}", err.message);
                if opts.jsonl {
                    emit_cli_json_error(err.error_code, &err.message);
                }
                return err.exit_code;
            }
        },
    };
    let lookup_keys = lan.vault_lookup_keys(&opts.device_id);
    let max_payload = opts.mtu.unwrap_or(LAN_MAX_PAYLOAD).min(LAN_MAX_PAYLOAD);
    let configured_overhead =
        configured_cli_protection_overhead_for_keys(&lookup_keys, opts.encryption_key.as_ref());
    let effective_payload = match effective_cli_payload(max_payload, configured_overhead) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("error: {msg}");
            return EXIT_USAGE;
        }
    };
    let probe_ms = opts.timeout_ms.unwrap_or(5_000);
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
    let mut auth = build_cli_authenticator_for_keys(dev, &lookup_keys, opts.encryption_key);
    let raw_transport = TcpTransport::new(lan.endpoint.clone(), clock.clone())
        .with_connect_timeout(std::time::Duration::from_millis(probe_ms));
    let mut sec_transport = VaultAuthTransport::new(raw_transport, auth.auth_handle(), max_payload);
    match block_on_single(probe_device(
        &mut coord,
        dev,
        &mut sec_transport,
        &mut clock,
        &mut auth,
        true,
    )) {
        Ok(snap) => {
            let reported_payload =
                effective_cli_payload(max_payload, sec_transport.negotiated_protection_overhead())
                    .unwrap_or(effective_payload);
            emit_snapshot_info(
                TransportBackend::Tcp.as_str(),
                &opts.device_id,
                reported_payload,
                &snap,
                Some(&lan.report_info),
                opts.jsonl,
            );
            EXIT_OK
        }
        Err(ProbeError::Cancelled) => {
            eprintln!("error: device probe cancelled by SIGINT");
            if opts.jsonl {
                emit_cli_json_error("cancelled", "device probe cancelled by SIGINT");
            }
            EXIT_CANCELLED
        }
        Err(ProbeError::Failed(msg)) => {
            eprintln!("error: {msg}");
            if opts.jsonl {
                emit_cli_json_error("probe_failed", &msg);
            }
            EXIT_RUNTIME
        }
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
