//! Shared CLI LAN / mDNS target resolution for `od info`, `upload`, `config`, and `ota` (`OD-32`).

use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::types::{RouteCapabilities, RouteKind};
use od_host::lan::{
    format_mac_lower, resolve_lan_target, LanTargetResolveError, ResolvedLanTarget,
};
use od_host::report::{ClockKind, DiscoveryMethod, DiscoveryReportInfo};

use super::{EXIT_RUNTIME, EXIT_UNSUPPORTED, EXIT_USAGE};

pub(crate) const DEFAULT_CLI_MDNS_TIMEOUT_MS: u64 = 2_000;

/// Structured CLI error returned when resolving a LAN / mDNS `--device` target fails.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CliLanResolveError {
    pub exit_code: u8,
    pub error_code: &'static str,
    pub message: String,
    pub kind: LanTargetResolveError,
}

/// Validated LAN TCP endpoint resolved either from an explicit `host[:port]` literal
/// or via `_opendisplay._tcp.local.` mDNS discovery (`discover_mdns_once`).
#[derive(Clone, Debug)]
pub(crate) struct CliResolvedLanTarget {
    pub resolved: ResolvedLanTarget,
    pub endpoint: String,
    pub report_info: DiscoveryReportInfo,
    pub clock_kind: ClockKind,
}

impl CliResolvedLanTarget {
    /// Builds a [`DiscoveryObservation`] preserving advertised mDNS BLE MAC identity
    /// (`HardwareKey::MacAddress`) and optional `msd` telemetry separately from IP/port (`OD-32`).
    pub fn to_discovery_observation(
        &self,
        effective_payload: usize,
        panel_hint: Option<(u16, u16)>,
    ) -> DiscoveryObservation<'_> {
        match &self.resolved {
            ResolvedLanTarget::Explicit { host, port } => DiscoveryObservation {
                route_kind: RouteKind::Lan {
                    host: host.clone(),
                    port: *port,
                },
                route_caps: RouteCapabilities {
                    max_payload: effective_payload,
                    supports_encryption: true,
                    ..RouteCapabilities::default()
                },
                display_name: Some(self.endpoint.clone()),
                hardware_key: Some(HardwareKey::Serial(self.endpoint.clone())),
                target_hint: None,
                panel_hint,
                payload: DiscoveryPayload::None,
            },
            ResolvedLanTarget::Discovered { record, .. } => {
                let mut obs = record.to_discovery_observation();
                obs.route_kind = RouteKind::Lan {
                    host: self.resolved.host(),
                    port: record.port,
                };
                obs.route_caps.max_payload = effective_payload;
                obs.route_caps.supports_encryption = true;
                obs.panel_hint = panel_hint;
                obs
            }
        }
    }

    /// Candidate vault lookup keys (requested query, resolved `host:port`, advertised MAC,
    /// and mDNS instance name) so a device claimed over BLE or LAN matches consistently.
    pub fn vault_lookup_keys(&self, raw_query: &str) -> Vec<String> {
        let mut keys = Vec::with_capacity(4);
        let mut push_unique = |val: &str| {
            let trimmed = val.trim();
            if !trimmed.is_empty()
                && !keys
                    .iter()
                    .any(|k: &String| k.eq_ignore_ascii_case(trimmed))
            {
                keys.push(trimmed.to_string());
            }
        };
        push_unique(raw_query);
        push_unique(&self.endpoint);
        if let Some(mac) = &self.report_info.advertised_mac {
            push_unique(mac);
        }
        if let Some(inst) = &self.report_info.instance_name {
            push_unique(inst);
        }
        keys
    }
}

pub(crate) fn resolve_cli_lan_target(
    raw_query: &str,
    timeout_hint_ms: Option<u64>,
) -> Result<CliResolvedLanTarget, CliLanResolveError> {
    let mdns_timeout_ms = timeout_hint_ms
        .map(|ms| ms.clamp(100, 5_000))
        .unwrap_or(DEFAULT_CLI_MDNS_TIMEOUT_MS);

    let resolved = resolve_lan_target(raw_query, mdns_timeout_ms).map_err(|kind| {
        let (exit_code, error_code) = match &kind {
            LanTargetResolveError::InvalidQuery(_) => (EXIT_USAGE, "invalid_device"),
            LanTargetResolveError::Ambiguous(_) => (EXIT_USAGE, "ambiguous_device"),
            LanTargetResolveError::UnsupportedTransport(_) => {
                (EXIT_UNSUPPORTED, "unsupported_transport")
            }
            LanTargetResolveError::NotFound(_) => (EXIT_RUNTIME, "device_not_found"),
            LanTargetResolveError::DiscoveryFailed(_) => (EXIT_RUNTIME, "mdns_discovery_failed"),
        };
        CliLanResolveError {
            exit_code,
            error_code,
            message: kind.to_string(),
            kind,
        }
    })?;

    let host = resolved.host();
    let port = resolved.port();
    let endpoint = resolved.endpoint();
    let clock_kind = if is_loopback_host(&host) {
        ClockKind::Loopback
    } else {
        ClockKind::Hardware
    };

    let report_info = match &resolved {
        ResolvedLanTarget::Explicit { .. } => DiscoveryReportInfo {
            method: DiscoveryMethod::Explicit,
            resolved_host: host,
            service_port: port,
            discovery_us: 0,
            advertised_mac: None,
            instance_name: None,
        },
        ResolvedLanTarget::Discovered {
            record,
            discovery_us,
        } => DiscoveryReportInfo {
            method: DiscoveryMethod::Mdns,
            resolved_host: record.host.clone(),
            service_port: record.port,
            discovery_us: *discovery_us,
            advertised_mac: Some(format_mac_lower(record.mac)),
            instance_name: Some(record.instance_name.clone()),
        },
    };

    Ok(CliResolvedLanTarget {
        resolved,
        endpoint,
        report_info,
        clock_kind,
    })
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}
