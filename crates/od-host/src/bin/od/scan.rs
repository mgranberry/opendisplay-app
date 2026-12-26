//! `od scan`: discover scripted, LAN mDNS, or BLE OpenDisplay targets.

use od_host::lan::{discover_mdns_once, format_mac_lower};
use od_host::report::{json_escape, TransportBackend, REPORT_SCHEMA_VERSION};
use od_host::scripted::scripted_devices;

#[cfg(not(feature = "ble-btleplug"))]
use super::cli::EXIT_UNSUPPORTED;
use super::cli::{
    emit_cli_json_error, format_device_json, parse_transport, EXIT_OK, EXIT_RUNTIME, EXIT_USAGE,
};

struct ScanArgs {
    transport: TransportBackend,
    timeout_ms: Option<u64>,
    adapter: Option<String>,
    jsonl: bool,
}

fn parse_scan_args(args: &[String]) -> Result<ScanArgs, u8> {
    let mut parsed = ScanArgs {
        transport: TransportBackend::Scripted,
        timeout_ms: None,
        adapter: None,
        jsonl: false,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--transport" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --transport requires a value");
                    return Err(EXIT_USAGE);
                };
                match parse_transport(val) {
                    Ok(t) => parsed.transport = t,
                    Err(e) => {
                        eprintln!("error: {e}");
                        return Err(EXIT_USAGE);
                    }
                }
                i += 2;
            }
            "--timeout-ms" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --timeout-ms requires a value");
                    return Err(EXIT_USAGE);
                };
                match val.parse::<u64>() {
                    Ok(v) if v > 0 => parsed.timeout_ms = Some(v),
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
                parsed.adapter = Some(val.clone());
                i += 2;
            }
            "--jsonl" => {
                parsed.jsonl = true;
                i += 1;
            }
            other => {
                eprintln!("error: unexpected argument '{other}' for scan");
                return Err(EXIT_USAGE);
            }
        }
    }
    Ok(parsed)
}

pub(crate) fn run(args: &[String]) -> u8 {
    let opts = match parse_scan_args(args) {
        Ok(o) => o,
        Err(code) => return code,
    };
    match opts.transport {
        TransportBackend::Scripted => run_scan_scripted(opts.jsonl),
        TransportBackend::Tcp => run_scan_tcp(opts.timeout_ms.unwrap_or(2_000), opts.jsonl),
        TransportBackend::Ble => run_scan_ble(
            opts.timeout_ms.unwrap_or(10_000),
            opts.adapter.as_deref(),
            opts.jsonl,
        ),
    }
}

fn run_scan_scripted(jsonl: bool) -> u8 {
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

fn run_scan_tcp(timeout_ms: u64, jsonl: bool) -> u8 {
    let started = std::time::Instant::now();
    let records = match discover_mdns_once(timeout_ms) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: mdns scan failed: {e}");
            if jsonl {
                emit_cli_json_error("mdns_scan_failed", &e);
            }
            return EXIT_RUNTIME;
        }
    };
    let discovery_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    for rec in records {
        let mac_str = format_mac_lower(rec.mac);
        if jsonl {
            let net_json = rec
                .link_class
                .map_or_else(|| "null".into(), |c| json_escape(c.as_str()));
            let msd_json = rec
                .msd_hex
                .as_deref()
                .map_or_else(|| "null".into(), json_escape);
            println!(
                "{{\"schema_version\":{},\"transport\":{},\"device_id\":{},\"instance_name\":{},\"host\":{},\"port\":{},\"service_port\":{},\"mac\":{},\"tls\":{},\"net\":{},\"msd_hex\":{},\"discovery_us\":{}}}",
                REPORT_SCHEMA_VERSION,
                json_escape(TransportBackend::Tcp.as_str()),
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

#[cfg(feature = "ble-btleplug")]
fn run_scan_ble(timeout_ms: u64, adapter: Option<&str>, jsonl: bool) -> u8 {
    let devs = match od_host::ble::btleplug_backend::scan_btleplug(timeout_ms, adapter) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error: ble scan failed: {e}");
            if jsonl {
                emit_cli_json_error("ble_scan_failed", &e);
            }
            return EXIT_RUNTIME;
        }
    };
    for dev in devs {
        let mac_str = dev.mac_hint.map(super::transport::format_mac);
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

#[cfg(not(feature = "ble-btleplug"))]
fn run_scan_ble(_timeout_ms: u64, _adapter: Option<&str>, jsonl: bool) -> u8 {
    let msg = "BLE transport requires building od with --features ble-btleplug";
    eprintln!("error: {msg}");
    if jsonl {
        emit_cli_json_error("unsupported_transport", msg);
    }
    EXIT_UNSUPPORTED
}
