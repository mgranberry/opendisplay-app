//! `od config read|set|write`: inspect and change a device's persisted Flex config.
//!
//! Reads and writes go through the coordinator (`JobSpec::ReadConfig` / `JobSpec::WriteConfig`).
//! `set` patches named fields in place using the generated `CONFIG_FIELDS` table, recomputes the
//! outer CRC, and always saves the previous config before writing.

use std::fmt::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

use od_host::auth::{VaultAuthTransport, VaultAuthenticator};
use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::MemoryStorage;
use od_host::coordinator::types::{
    CallerId, CallerPermissions, CoordinatorConfig, CoordinatorEffect, DeviceId, JobResult,
    JobSpec, ResultLookup, RouteCapabilities, RouteKind, RouteSelection, StepResult,
    TerminalOutcome,
};
use od_host::coordinator::{Coordinator, CoordinatorEvent, WakePlan};
use od_host::lan::{LanTargetResolveError, SystemAsyncClock, TcpTransport, LAN_MAX_PAYLOAD};
use od_host::report::TransportBackend;
use od_host::sec2_client::parse_encryption_key_hex;
use od_host::update::{AsyncClock, AsyncTransport};
use od_proto::config::{config_crc, ConfigWriter, FlexEnvelope, PacketReader};
use od_proto::generated::tlv_schema::{ConfigField, CONFIG_FIELDS};

#[path = "config_json.rs"]
mod config_json;

use super::{
    block_on_single, interrupt, lan_target, parse_cli_transport, resolve_encryption_key, select2,
    CliTransportChoice, Select2, EXIT_CANCELLED, EXIT_OK, EXIT_RUNTIME, EXIT_USAGE,
};

const DEFAULT_CONFIG_TIMEOUT_MS: u64 = 60_000;
#[cfg(feature = "ble-btleplug")]
const DEFAULT_BLE_MAX_PAYLOAD: usize = 244;
const CONFIG_CRC_LEN: usize = 2;
const MAX_NUMERIC_FIELD_WIDTH: usize = 4;

pub(super) fn usage() -> &'static str {
    "  od config read  --device <ID> [--json] [--out <FILE>]\n  \
     od config set   --device <ID> [--yes] [--backup <FILE>] <packet[N].field=value>...\n  \
     od config write --device <ID> [--yes] [--backup <FILE>] <FILE.bin|FILE.json>\n  \
     (config options: [--transport ble|tcp|auto] [--timeout-ms <N>] [--adapter <ID>] [--mtu <N>] [--encryption-key <HEX32>])"
}

struct ConfigArgs {
    device: String,
    transport: CliTransportChoice,
    timeout_ms: u64,
    adapter: Option<String>,
    mtu: Option<usize>,
    encryption_key: Option<[u8; 16]>,
    out: Option<String>,
    backup: Option<String>,
    yes: bool,
    json: bool,
    positional: Vec<String>,
}

fn parse_args(args: &[String]) -> Result<ConfigArgs, String> {
    let mut parsed = ConfigArgs {
        device: String::new(),
        transport: CliTransportChoice::Explicit(TransportBackend::Ble),
        timeout_ms: DEFAULT_CONFIG_TIMEOUT_MS,
        adapter: None,
        mtu: None,
        encryption_key: None,
        out: None,
        backup: None,
        yes: false,
        json: false,
        positional: Vec::new(),
    };
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let mut value = || -> Result<String, String> {
            i += 1;
            args.get(i)
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value"))
        };
        match flag {
            "--device" => parsed.device = value()?,
            "--transport" => parsed.transport = parse_cli_transport(&value()?)?,
            "--timeout-ms" => {
                let v = value()?;
                parsed.timeout_ms = v
                    .parse::<u64>()
                    .ok()
                    .filter(|ms| *ms > 0)
                    .ok_or_else(|| format!("invalid --timeout-ms '{v}'"))?;
            }
            "--adapter" => parsed.adapter = Some(value()?),
            "--mtu" => {
                let v = value()?;
                parsed.mtu = Some(
                    v.parse::<usize>()
                        .ok()
                        .filter(|m| *m >= 20)
                        .ok_or_else(|| format!("invalid --mtu '{v}'"))?,
                );
            }
            "--encryption-key" => {
                parsed.encryption_key = Some(parse_encryption_key_hex(&value()?)?)
            }
            "--out" => parsed.out = Some(value()?),
            "--backup" => parsed.backup = Some(value()?),
            "--yes" => parsed.yes = true,
            "--json" => parsed.json = true,
            other if other.starts_with("--") => return Err(format!("unknown option '{other}'")),
            other => parsed.positional.push(other.to_string()),
        }
        i += 1;
    }
    if parsed.device.is_empty() {
        return Err("--device <ID> is required".into());
    }
    if parsed.encryption_key.is_none() {
        parsed.encryption_key = resolve_encryption_key(None)?;
    }
    Ok(parsed)
}

pub(super) fn run(args: &[String]) -> u8 {
    let Some(sub) = args.first().map(String::as_str) else {
        eprintln!("usage:\n{}", usage());
        return EXIT_USAGE;
    };
    let parsed = match parse_args(&args[1..]) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return EXIT_USAGE;
        }
    };
    let result = match sub {
        "read" => run_read(&parsed),
        "set" => run_set(&parsed),
        "write" => run_write(&parsed),
        other => Err((EXIT_USAGE, format!("unknown config subcommand '{other}'"))),
    };
    match result {
        Ok(()) => EXIT_OK,
        Err((code, msg)) => {
            eprintln!("error: {msg}");
            code
        }
    }
}

type CmdResult = Result<(), (u8, String)>;

fn runtime(msg: impl Into<String>) -> (u8, String) {
    (EXIT_RUNTIME, msg.into())
}

fn usage_err(msg: impl Into<String>) -> (u8, String) {
    (EXIT_USAGE, msg.into())
}

fn run_read(args: &ConfigArgs) -> CmdResult {
    let raw = read_raw_config(args)?;
    let (text, bytes);
    let (shown, out): (String, Option<&[u8]>) = if args.json {
        text = config_json::export_json(&raw).map_err(runtime)?;
        (format!("{text}\n"), Some(text.as_bytes()))
    } else {
        bytes = raw.as_slice();
        (describe_config(&raw).map_err(runtime)?, Some(bytes))
    };
    if let (Some(path), Some(contents)) = (&args.out, out) {
        std::fs::write(path, contents).map_err(|e| runtime(format!("write {path}: {e}")))?;
        eprintln!("wrote {} bytes to {path}", contents.len());
    }
    print!("{shown}");
    Ok(())
}

/// Load a config to write: web-toolbox JSON when `path` ends in `.json`, else a raw blob.
fn load_config_file(path: &str) -> Result<Vec<u8>, (u8, String)> {
    if path.ends_with(".json") {
        let text =
            std::fs::read_to_string(path).map_err(|e| runtime(format!("read {path}: {e}")))?;
        return config_json::import_json(&text).map_err(|e| usage_err(format!("{path}: {e}")));
    }
    let raw = std::fs::read(path).map_err(|e| runtime(format!("read {path}: {e}")))?;
    FlexEnvelope::parse(&raw).map_err(|e| usage_err(format!("{path}: invalid config: {e:?}")))?;
    Ok(raw)
}

fn run_set(args: &ConfigArgs) -> CmdResult {
    if args.positional.is_empty() {
        return Err(usage_err("set needs at least one packet[N].field=value"));
    }
    let edits = args
        .positional
        .iter()
        .map(|spec| parse_edit(spec))
        .collect::<Result<Vec<_>, _>>()
        .map_err(usage_err)?;
    let current = read_raw_config(args)?;
    let mut updated = current.clone();
    for edit in &edits {
        apply_edit(&mut updated, edit).map_err(usage_err)?;
    }
    refresh_crc(&mut updated).map_err(runtime)?;
    print_diff(&current, &updated).map_err(runtime)?;
    commit_write(args, &current, updated)
}

fn run_write(args: &ConfigArgs) -> CmdResult {
    let [path] = args.positional.as_slice() else {
        return Err(usage_err("write needs exactly one config FILE"));
    };
    let new = load_config_file(path)?;
    let current = read_raw_config(args)?;
    print_diff(&current, &new).map_err(runtime)?;
    commit_write(args, &current, new)
}

/// Back up `current`, then write `new` unless this is a dry run (`--yes` absent).
fn commit_write(args: &ConfigArgs, current: &[u8], new: Vec<u8>) -> CmdResult {
    if current == new.as_slice() {
        eprintln!("config unchanged; nothing to write");
        return Ok(());
    }
    ConfigWriter::new(&new).map_err(|e| usage_err(format!("new config is invalid: {e:?}")))?;
    if !args.yes {
        eprintln!("dry run: pass --yes to write ({} bytes)", new.len());
        return Ok(());
    }
    let backup = args
        .backup
        .clone()
        .unwrap_or_else(|| default_backup_path(&args.device));
    std::fs::write(&backup, current).map_err(|e| runtime(format!("write {backup}: {e}")))?;
    eprintln!("saved previous config to {backup}");
    let len = new.len();
    let result = run_job(args, JobSpec::WriteConfig(new))?;
    let written = result
        .steps
        .iter()
        .any(|s| matches!(s, StepResult::ConfigWritten { .. }));
    if !written {
        return Err(runtime("device did not acknowledge the config write"));
    }
    if let Some(vault) = super::open_cli_vault() {
        let _ = vault.with_vault(|v| v.mark_config_write_requires_reboot(&args.device));
    }
    eprintln!("wrote {len} bytes; the device resets to apply the new config");
    Ok(())
}

fn default_backup_path(device: &str) -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let safe: String = device
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!("od-config-{safe}-{secs}.bin")
}

fn read_raw_config(args: &ConfigArgs) -> Result<Vec<u8>, (u8, String)> {
    let result = run_job(args, JobSpec::ReadConfig)?;
    result
        .steps
        .into_iter()
        .find_map(|s| match s {
            StepResult::ConfigRead { raw_config, .. } => Some(raw_config),
            _ => None,
        })
        .filter(|raw| !raw.is_empty())
        .ok_or_else(|| runtime("device reported no config"))
        .and_then(|raw| {
            FlexEnvelope::parse(&raw)
                .map_err(|e| runtime(format!("invalid device config: {e:?}")))?;
            Ok(raw)
        })
}

// ---- config model -------------------------------------------------------------------------

#[derive(Debug)]
struct Edit {
    packet: String,
    instance: usize,
    field: String,
    value: u32,
}

/// Parse `packet.field=value` or `packet[N].field=value` (value decimal or `0x` hex).
fn parse_edit(spec: &str) -> Result<Edit, String> {
    let (path, value) = spec
        .split_once('=')
        .ok_or_else(|| format!("'{spec}': expected packet.field=value"))?;
    let (packet_part, field) = path
        .split_once('.')
        .ok_or_else(|| format!("'{spec}': expected packet.field=value"))?;
    let (packet, instance) = match packet_part.split_once('[') {
        Some((name, rest)) => {
            let n = rest
                .strip_suffix(']')
                .and_then(|n| n.parse::<usize>().ok())
                .ok_or_else(|| format!("'{spec}': bad instance index"))?;
            (name, n)
        }
        None => (packet_part, 0),
    };
    let value = match value.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16),
        None => value.parse::<u32>(),
    }
    .map_err(|e| format!("'{spec}': bad value: {e}"))?;
    Ok(Edit {
        packet: packet.to_string(),
        instance,
        field: field.to_string(),
        value,
    })
}

fn find_field(packet: &str, field: &str) -> Option<&'static ConfigField> {
    CONFIG_FIELDS
        .iter()
        .find(|f| f.packet == packet && f.field == field)
}

fn fields_of(packet_id: u8) -> impl Iterator<Item = &'static ConfigField> {
    CONFIG_FIELDS
        .iter()
        .filter(move |f| f.packet_id == packet_id)
}

/// Offset of each packet body inside the raw config, with its packet id, in wire order.
fn packet_bodies(raw: &[u8]) -> Result<Vec<(u8, usize, usize)>, String> {
    // The outer CRC is checked when a config is read or loaded; patched buffers have a stale CRC
    // until `refresh_crc`, so only the framing is needed here.
    if raw.len() < od_proto::config::CONFIG_HEADER_LEN + CONFIG_CRC_LEN {
        return Err("config too short".into());
    }
    let packets_start = od_proto::config::CONFIG_HEADER_LEN;
    let packets_end = raw.len() - CONFIG_CRC_LEN;
    let mut reader = PacketReader::new(&raw[packets_start..packets_end]);
    let base = raw.as_ptr() as usize;
    let mut out = Vec::new();
    while let Some(packet) = reader
        .next_packet()
        .map_err(|e| format!("invalid packet: {e:?}"))?
    {
        let start = packet.body.as_ptr() as usize - base;
        out.push((packet.id, start, packet.body.len()));
    }
    Ok(out)
}

fn apply_edit(raw: &mut [u8], edit: &Edit) -> Result<(), String> {
    let field = find_field(&edit.packet, &edit.field)
        .ok_or_else(|| format!("unknown field {}.{}", edit.packet, edit.field))?;
    if field.width > MAX_NUMERIC_FIELD_WIDTH {
        return Err(format!(
            "{}.{} is {} bytes wide; only numeric fields up to {MAX_NUMERIC_FIELD_WIDTH} bytes can be set",
            edit.packet, edit.field, field.width
        ));
    }
    if field.width < MAX_NUMERIC_FIELD_WIDTH && u64::from(edit.value) >> (8 * field.width) != 0 {
        return Err(format!(
            "{}.{}: value {} does not fit in {} byte(s)",
            edit.packet, edit.field, edit.value, field.width
        ));
    }
    let bodies = packet_bodies(raw)?;
    let &(_, body_start, body_len) = bodies
        .iter()
        .filter(|(id, _, _)| *id == field.packet_id)
        .nth(edit.instance)
        .ok_or_else(|| {
            format!(
                "device config has no {}[{}] packet",
                edit.packet, edit.instance
            )
        })?;
    if field.offset + field.width > body_len {
        return Err(format!(
            "{}.{} lies outside the packet",
            edit.packet, edit.field
        ));
    }
    let at = body_start + field.offset;
    raw[at..at + field.width].copy_from_slice(&edit.value.to_le_bytes()[..field.width]);
    Ok(())
}

/// Recompute the outer CRC after patching packet bytes.
fn refresh_crc(raw: &mut [u8]) -> Result<(), String> {
    let crc_at = raw
        .len()
        .checked_sub(CONFIG_CRC_LEN)
        .ok_or("config too short")?;
    let crc = config_crc(&raw[..crc_at]).map_err(|e| format!("crc: {e:?}"))?;
    raw[crc_at..].copy_from_slice(&crc.to_le_bytes());
    Ok(())
}

fn field_value(body: &[u8], field: &ConfigField) -> Option<String> {
    let bytes = body.get(field.offset..field.offset + field.width)?;
    if field.width <= MAX_NUMERIC_FIELD_WIDTH {
        let mut le = [0u8; 4];
        le[..field.width].copy_from_slice(bytes);
        let v = u32::from_le_bytes(le);
        // Bits outside the schema's defined mask are reserved; they are allowed, but called out.
        let reserved = (field.width == 1 && field.mask != 0xff)
            .then_some(v as u8 & !field.mask)
            .filter(|bits| *bits != 0);
        Some(match reserved {
            Some(bits) => format!("{v} ({v:#x}, reserved bits {bits:#04x} set)"),
            None => format!("{v} ({v:#x})"),
        })
    } else {
        Some(bytes.iter().fold(String::new(), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        }))
    }
}

fn describe_config(raw: &[u8]) -> Result<String, String> {
    let mut out = String::new();
    let mut seen = std::collections::HashMap::<u8, usize>::new();
    for (id, start, len) in packet_bodies(raw)? {
        let instance = seen.entry(id).or_insert(0);
        let body = &raw[start..start + len];
        let mut fields = fields_of(id).peekable();
        match fields.peek() {
            Some(first) => {
                let _ = writeln!(
                    out,
                    "{}[{}] (id {:#04x}, {} bytes)",
                    first.packet, instance, id, len
                );
                for f in fields.filter(|f| !f.field.starts_with("reserved")) {
                    if let Some(v) = field_value(body, f) {
                        let _ = writeln!(out, "  {} = {}", f.field, v);
                    }
                }
            }
            None => {
                let _ = writeln!(out, "packet id {id:#04x}, {len} bytes (not field-decoded)");
            }
        }
        *instance += 1;
    }
    Ok(out)
}

fn print_diff(old: &[u8], new: &[u8]) -> Result<(), String> {
    let old_bodies = packet_bodies(old)?;
    let new_bodies = packet_bodies(new)?;
    let mut changed = false;
    let mut seen = std::collections::HashMap::<u8, usize>::new();
    for (idx, (id, start, len)) in new_bodies.iter().enumerate() {
        let instance = *seen.entry(*id).and_modify(|n| *n += 1).or_insert(0);
        let new_body = &new[*start..start + len];
        let Some((old_id, old_start, old_len)) = old_bodies.get(idx) else {
            println!("+ packet id {id:#04x}[{instance}] added");
            changed = true;
            continue;
        };
        let old_body = &old[*old_start..old_start + old_len];
        if old_id != id || old_body == new_body {
            continue;
        }
        for f in fields_of(*id) {
            let (a, b) = (field_value(old_body, f), field_value(new_body, f));
            if a != b {
                println!(
                    "{}[{}].{}: {} -> {}",
                    f.packet,
                    instance,
                    f.field,
                    a.unwrap_or_default(),
                    b.unwrap_or_default()
                );
                changed = true;
            }
        }
    }
    if old_bodies.len() > new_bodies.len() {
        println!(
            "- {} packet(s) removed",
            old_bodies.len() - new_bodies.len()
        );
        changed = true;
    }
    if !changed {
        println!("(no field-level differences)");
    }
    Ok(())
}

// ---- job runner -----------------------------------------------------------------------------

fn run_job(args: &ConfigArgs, spec: JobSpec) -> Result<JobResult, (u8, String)> {
    match args.transport {
        CliTransportChoice::Explicit(TransportBackend::Ble) => run_job_ble(args, spec),
        CliTransportChoice::Explicit(TransportBackend::Tcp) => run_job_tcp(args, None, spec),
        CliTransportChoice::Explicit(TransportBackend::Scripted) => {
            Err(usage_err("config needs --transport ble, tcp, or auto"))
        }
        CliTransportChoice::Auto => {
            match lan_target::resolve_cli_lan_target(&args.device, Some(args.timeout_ms)) {
                Ok(lan) => run_job_tcp(args, Some(lan), spec),
                Err(err)
                    if matches!(
                        err.kind,
                        LanTargetResolveError::Ambiguous(_)
                            | LanTargetResolveError::UnsupportedTransport(_)
                            | LanTargetResolveError::InvalidQuery(_)
                    ) =>
                {
                    Err((err.exit_code, err.message))
                }
                Err(err) => {
                    if cfg!(feature = "ble-btleplug") {
                        run_job_ble(args, spec)
                    } else {
                        Err((err.exit_code, err.message))
                    }
                }
            }
        }
    }
}

fn run_job_tcp(
    args: &ConfigArgs,
    pre_resolved: Option<lan_target::CliResolvedLanTarget>,
    spec: JobSpec,
) -> Result<JobResult, (u8, String)> {
    let lan = match pre_resolved {
        Some(l) => l,
        None => lan_target::resolve_cli_lan_target(&args.device, Some(args.timeout_ms))
            .map_err(|e| (e.exit_code, e.message))?,
    };
    let lookup_keys = lan.vault_lookup_keys(&args.device);
    let max_payload = args.mtu.unwrap_or(LAN_MAX_PAYLOAD).min(LAN_MAX_PAYLOAD);
    let effective_payload = super::effective_cli_payload(
        max_payload,
        super::configured_cli_protection_overhead_for_keys(
            &lookup_keys,
            args.encryption_key.as_ref(),
        ),
    )
    .map_err(usage_err)?;
    let mut coord = new_coordinator(args.timeout_ms);
    let dev = coord
        .ingest_discovery_at(0, lan.to_discovery_observation(effective_payload, None))
        .map_err(|e| runtime(format!("discovery: {e:?}")))?;
    let mut clock = SystemAsyncClock::new();
    let mut auth = super::build_cli_authenticator_for_keys(dev, &lookup_keys, args.encryption_key);
    let raw_transport = TcpTransport::new(lan.endpoint, clock.clone())
        .with_connect_timeout(std::time::Duration::from_millis(args.timeout_ms));
    let mut transport = VaultAuthTransport::new(raw_transport, auth.auth_handle(), max_payload);
    block_on_single(drive_job(
        &mut coord,
        dev,
        &mut transport,
        &mut clock,
        &mut auth,
        max_payload,
        spec,
    ))
}

#[cfg(feature = "ble-btleplug")]
fn run_job_ble(args: &ConfigArgs, spec: JobSpec) -> Result<JobResult, (u8, String)> {
    use od_host::ble::btleplug_backend::BtleplugTransport;
    let mut clock = SystemAsyncClock::new();
    let raw_transport = BtleplugTransport::new(
        &args.device,
        args.adapter.clone(),
        args.timeout_ms,
        args.mtu.unwrap_or(DEFAULT_BLE_MAX_PAYLOAD),
        clock.clone(),
    )
    .map_err(runtime)?;
    let _guard = super::BleDisconnectGuard(raw_transport.clone());
    let raw_payload = raw_transport.max_payload();
    let effective_payload = super::effective_cli_payload(
        raw_payload,
        super::configured_cli_protection_overhead(&args.device, args.encryption_key.as_ref()),
    )
    .map_err(usage_err)?;
    let mut coord = new_coordinator(args.timeout_ms);
    let dev = ingest(
        &mut coord,
        RouteKind::Ble {
            peripheral_id: args.device.clone(),
            address: None,
        },
        effective_payload,
        true,
        &args.device,
    )?;
    let mut auth = super::build_cli_authenticator(dev, &args.device, args.encryption_key);
    let mut transport =
        VaultAuthTransport::new(raw_transport.clone(), auth.auth_handle(), raw_payload);
    let out = block_on_single(drive_job(
        &mut coord,
        dev,
        &mut transport,
        &mut clock,
        &mut auth,
        raw_payload,
        spec,
    ));
    raw_transport.disconnect_blocking();
    out
}

#[cfg(not(feature = "ble-btleplug"))]
fn run_job_ble(_args: &ConfigArgs, _spec: JobSpec) -> Result<JobResult, (u8, String)> {
    Err((
        super::EXIT_UNSUPPORTED,
        "BLE transport requires building od with --features ble-btleplug".into(),
    ))
}

fn new_coordinator(timeout_ms: u64) -> Coordinator<MemoryStorage> {
    let cfg = CoordinatorConfig {
        connect_timeout_ms: timeout_ms,
        write_timeout_ms: timeout_ms.min(10_000),
        ..CoordinatorConfig::default()
    };
    Coordinator::new(cfg, MemoryStorage::default())
}

#[cfg_attr(not(feature = "ble-btleplug"), allow(dead_code))]
fn ingest(
    coord: &mut Coordinator<MemoryStorage>,
    route_kind: RouteKind,
    max_payload: usize,
    supports_encryption: bool,
    name: &str,
) -> Result<DeviceId, (u8, String)> {
    coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind,
                route_caps: RouteCapabilities {
                    max_payload,
                    supports_encryption,
                    ..RouteCapabilities::default()
                },
                display_name: Some(name.to_string()),
                hardware_key: Some(HardwareKey::Serial(name.to_string())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        )
        .map_err(|e| runtime(format!("discovery: {e:?}")))
}

async fn drive_job<T: AsyncTransport, C: AsyncClock>(
    coord: &mut Coordinator<MemoryStorage>,
    dev: DeviceId,
    transport: &mut VaultAuthTransport<T>,
    clock: &mut C,
    auth: &mut VaultAuthenticator,
    raw_max_payload: usize,
    spec: JobSpec,
) -> Result<JobResult, (u8, String)> {
    if interrupt::is_interrupted() {
        return Err((EXIT_CANCELLED, "config job cancelled by SIGINT".into()));
    }
    let caller = CallerId::new("od-cli-config");
    let permissions = CallerPermissions {
        require_auth: auth.device_requires_auth(dev),
        ..CallerPermissions::default()
    };
    let job = coord
        .submit_job(
            clock.now_ms(),
            caller.clone(),
            permissions,
            dev,
            RouteSelection::Automatic,
            spec,
        )
        .map_err(|e| runtime(format!("submit job failed: {e:?}")))?;
    let mut pending_event: Option<CoordinatorEvent> = None;
    let mut cancelling = false;
    let mut cancel_deadline: Option<std::time::Instant> = None;
    loop {
        let now_ms = clock.now_ms();
        if interrupt::is_interrupted() && !cancelling {
            cancelling = true;
            cancel_deadline = Some(std::time::Instant::now() + std::time::Duration::from_secs(3));
            if let Ok(eff) = coord.cancel_job(now_ms, &caller, job) {
                if !eff.is_empty() {
                    transport.dispatch(eff, now_ms).await;
                }
            }
        }
        if matches!(pending_event, Some(CoordinatorEvent::AuthCompleted { .. })) {
            if let Ok(negotiated_payload) = super::effective_cli_payload(
                raw_max_payload,
                transport.negotiated_protection_overhead(),
            ) {
                let _ = coord.update_device_max_payload(dev, negotiated_payload);
            }
        }
        let turn = coord.step_turn(now_ms, pending_event.take(), auth);
        let effects: Vec<CoordinatorEffect> = turn.effects.into_vec();
        if !effects.is_empty() {
            transport.dispatch(effects, now_ms).await;
        }
        if let ResultLookup::Completed(outcome) = coord.lookup_result(now_ms, &caller, job) {
            return match outcome {
                TerminalOutcome::Completed(result) => Ok(result),
                TerminalOutcome::Cancelled { .. } | TerminalOutcome::CancelledBeforeSubmission => {
                    Err((EXIT_CANCELLED, "config job cancelled by SIGINT".into()))
                }
                other => Err(runtime(format!("job did not complete: {other:?}"))),
            };
        }
        if cancelling && cancel_deadline.is_some_and(|dl| std::time::Instant::now() >= dl) {
            return Err((EXIT_CANCELLED, "config job cancelled by SIGINT".into()));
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
                    return Err((EXIT_CANCELLED, "config job cancelled by SIGINT".into()));
                }
                return Err(runtime("transport closed before job completed"));
            }
            Select2::First(None) | Select2::Second(()) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_edit_with_instance_and_hex() {
        let e = parse_edit("binary_inputs[1].pullups=0x07").unwrap();
        assert_eq!(
            (e.packet.as_str(), e.instance, e.field.as_str(), e.value),
            ("binary_inputs", 1, "pullups", 7)
        );
        assert!(parse_edit("power_option.tx_power").is_err());
        assert!(parse_edit("power_option=3").is_err());
    }

    /// Real EN04 7.5" config as read over BLE (`power_option`: tx_power 8, charge pins 13/17).
    const EN04_CONFIG: &[u8] = include_bytes!("testdata/en04_7in5_config.bin");

    #[test]
    fn describes_real_config_fields() {
        let text = describe_config(EN04_CONFIG).unwrap();
        assert!(text.contains("power_option[0]"), "{text}");
        assert!(text.contains("tx_power = 8 (0x8)"), "{text}");
        assert!(text.contains("charge_enable_pin = 13 (0xd)"), "{text}");
    }

    #[test]
    fn set_patches_field_and_keeps_config_valid() {
        let mut raw = EN04_CONFIG.to_vec();
        for spec in [
            "power_option.charge_enable_pin=255",
            "power_option.charge_state_pin=0xff",
        ] {
            apply_edit(&mut raw, &parse_edit(spec).unwrap()).unwrap();
        }
        refresh_crc(&mut raw).unwrap();
        FlexEnvelope::parse(&raw).unwrap();
        ConfigWriter::new(&raw).unwrap();
        let text = describe_config(&raw).unwrap();
        assert!(text.contains("charge_enable_pin = 255 (0xff)"), "{text}");
        assert!(text.contains("tx_power = 8 (0x8)"), "{text}");
        // Only the two pin bytes and the two CRC bytes change.
        let diff = raw.iter().zip(EN04_CONFIG).filter(|(a, b)| a != b).count();
        assert_eq!(diff, 4);
    }

    #[test]
    fn set_rejects_bad_values() {
        let mut raw = EN04_CONFIG.to_vec();
        let too_wide = parse_edit("power_option.tx_power=300").unwrap();
        assert!(apply_edit(&mut raw, &too_wide).is_err());
        let unknown = parse_edit("power_option.nope=1").unwrap();
        assert!(apply_edit(&mut raw, &unknown).is_err());
        let missing = parse_edit("power_option[3].tx_power=1").unwrap();
        assert!(apply_edit(&mut raw, &missing).is_err());
        assert_eq!(raw, EN04_CONFIG);
    }

    #[test]
    fn set_allows_reserved_bits_and_describe_names_them() {
        let mut raw = EN04_CONFIG.to_vec();
        apply_edit(
            &mut raw,
            &parse_edit("power_option.charger_flags=0x07").unwrap(),
        )
        .unwrap();
        refresh_crc(&mut raw).unwrap();
        let text = describe_config(&raw).unwrap();
        assert!(
            text.contains("charger_flags = 7 (0x7, reserved bits 0x04 set)"),
            "{text}"
        );
    }

    #[test]
    fn power_option_fields_come_from_schema() {
        let f = find_field("power_option", "charge_enable_pin").unwrap();
        assert_eq!((f.packet_id, f.offset, f.width), (0x04, 20, 1));
    }
}
