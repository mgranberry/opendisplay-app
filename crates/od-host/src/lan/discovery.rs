//! DNS-SD / mDNS (`_opendisplay._tcp.local.`) record parsing, query codec, and LAN target resolution.

use core::fmt::Write as _;
use core::net::{Ipv4Addr, Ipv6Addr};

#[cfg(not(target_arch = "wasm32"))]
use od_proto::generated::wire_constants::OD_LAN_MDNS_SERVICE;
use od_proto::generated::wire_constants::OD_LAN_TCP_PORT;
use od_proto::identity::{IdentityError, ManufacturerData};

use crate::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use crate::coordinator::types::{RouteCapabilities, RouteKind};

use super::framing::LAN_MAX_PAYLOAD;

pub const MDNS_SERVICE_FQDN: &str = "_opendisplay._tcp.local.";
/// Environment override (`<ip>:<port>`) allowing hermetic CLI subprocess tests
/// to point DNS-SD UDP queries at an isolated loopback responder without touching
/// multicast `224.0.0.251:5353`.
pub const MDNS_OVERRIDE_ADDR_ENV: &str = "OD_MDNS_ADDR";

/// Post-match quiet settle window (ms) during targeted mDNS resolution so a second
/// colliding responder advertising the same instance/MAC is observed without forcing
/// every happy-path lookup to wait out the full multi-second scan timeout.
#[cfg(not(target_arch = "wasm32"))]
const TARGETED_MDNS_SETTLE_MS: u64 = 60;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LanDiscoveryError {
    MissingMac,
    InvalidMac,
    InvalidPort,
    InvalidTlsFlag,
    TlsPskUnsupported,
    InvalidMsdHex(IdentityError),
    AmbiguousIdentity(String),
}

impl core::fmt::Display for LanDiscoveryError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for LanDiscoveryError {}

/// Physical IP link class advertised by optional DNS-SD / SRP TXT `net=` (`OD-183`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanLinkClass {
    Wifi,
    Thread,
}

impl LanLinkClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Wifi => "wifi",
            Self::Thread => "thread",
        }
    }

    /// Parses an optional `net=` TXT value, ignoring unknown values per RFC 6763.
    pub fn parse(value: &str) -> Option<Self> {
        if value.eq_ignore_ascii_case("wifi") {
            Some(Self::Wifi)
        } else if value.eq_ignore_ascii_case("thread") {
            Some(Self::Thread)
        } else {
            None
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LanServiceRecord {
    pub instance_name: String,
    pub host: String,
    pub port: u16,
    pub mac: [u8; 6],
    pub tls: bool,
    pub msd_hex: Option<String>,
    pub msd: Option<ManufacturerData>,
    pub link_class: Option<LanLinkClass>,
}

impl LanServiceRecord {
    /// Converts this validated LAN record into a coordinator [`DiscoveryObservation`].
    pub fn to_discovery_observation(&self) -> DiscoveryObservation<'_> {
        let payload = match self.msd_hex.as_deref() {
            Some(hex) => DiscoveryPayload::LanHexMsd {
                hex: hex.as_bytes(),
            },
            None => DiscoveryPayload::None,
        };
        DiscoveryObservation {
            route_kind: RouteKind::Lan {
                host: self.host.clone(),
                port: self.port,
            },
            route_caps: RouteCapabilities {
                max_payload: LAN_MAX_PAYLOAD,
                supports_encryption: self.tls,
                ..RouteCapabilities::default()
            },
            display_name: Some(self.instance_name.clone()),
            hardware_key: Some(HardwareKey::MacAddress(self.mac)),
            target_hint: None,
            panel_hint: None,
            payload,
        }
    }

    /// Formats `self.host` (bracketing bare IPv6 addresses) and `self.port` as a TCP socket endpoint.
    pub fn socket_endpoint(&self) -> String {
        let host = if !self.host.starts_with('[') && self.host.parse::<Ipv6Addr>().is_ok() {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        format!("{host}:{}", self.port)
    }
}

/// Formats a 6-byte MAC address as lowercase colon-separated hex (`aa:bb:cc:dd:ee:ff`).
pub fn format_mac_lower(mac: [u8; 6]) -> String {
    let mut out = String::with_capacity(17);
    for (idx, b) in mac.into_iter().enumerate() {
        if idx > 0 {
            out.push(':');
        }
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Selector for an mDNS / DNS-SD `_opendisplay._tcp.local.` lookup (`OD-32`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MdnsSelector {
    Mac([u8; 6]),
    ServiceOrInstance(String),
}

/// Classification of a user-supplied `--device <query>` for LAN / TCP transport (`OD-32`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LanTargetQuery {
    /// Literal IPv4/IPv6/`localhost` or explicit `host:port` endpoint.
    ExplicitEndpoint { host: String, port: u16 },
    /// MAC address, mDNS instance name, or `_opendisplay._tcp` service identifier.
    Mdns(MdnsSelector),
}

/// Resolved LAN TCP target carrying separate discovery, service port, timing, and identity metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedLanTarget {
    Explicit {
        host: String,
        port: u16,
    },
    Discovered {
        record: LanServiceRecord,
        discovery_us: u64,
    },
}

impl ResolvedLanTarget {
    pub fn host(&self) -> String {
        match self {
            Self::Explicit { host, .. } => host.clone(),
            Self::Discovered { record, .. } => {
                if !record.host.starts_with('[') && record.host.parse::<Ipv6Addr>().is_ok() {
                    format!("[{}]", record.host)
                } else {
                    record.host.clone()
                }
            }
        }
    }

    /// Raw unbracketed host string suitable for `(host, port).to_socket_addrs()`.
    pub fn unbracketed_host(&self) -> &str {
        match self {
            Self::Explicit { host, .. } => host
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(host.as_str()),
            Self::Discovered { record, .. } => record
                .host
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(record.host.as_str()),
        }
    }

    pub const fn port(&self) -> u16 {
        match self {
            Self::Explicit { port, .. } => *port,
            Self::Discovered { record, .. } => record.port,
        }
    }

    pub fn endpoint(&self) -> String {
        match self {
            Self::Explicit { host, port } => format!("{host}:{port}"),
            Self::Discovered { record, .. } => record.socket_endpoint(),
        }
    }

    pub const fn discovery_us(&self) -> u64 {
        match self {
            Self::Explicit { .. } => 0,
            Self::Discovered { discovery_us, .. } => *discovery_us,
        }
    }

    pub fn record(&self) -> Option<&LanServiceRecord> {
        match self {
            Self::Explicit { .. } => None,
            Self::Discovered { record, .. } => Some(record),
        }
    }
}

/// Typed failure modes when resolving a LAN / mDNS `--device` target (`OD-32`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LanTargetResolveError {
    InvalidQuery(String),
    Ambiguous(String),
    NotFound(String),
    UnsupportedTransport(String),
    DiscoveryFailed(String),
}

impl core::fmt::Display for LanTargetResolveError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidQuery(msg)
            | Self::Ambiguous(msg)
            | Self::NotFound(msg)
            | Self::UnsupportedTransport(msg)
            | Self::DiscoveryFailed(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for LanTargetResolveError {}

/// Rejected mDNS advertisement captured during a scan so targeted queries report
/// actionable errors (such as `TlsPskUnsupported` on `tls=1` or colliding SRV/TXT/MAC
/// ambiguity) instead of silently disappearing or clobbering another peer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RejectedLanServiceRecord {
    pub instance_name: String,
    pub mac_hint: Option<[u8; 6]>,
    pub error: LanDiscoveryError,
}

/// Classifies a `--device <spec>` into either an explicit `host[:port]` endpoint or an
/// mDNS selector (MAC address, instance name, or `_opendisplay._tcp` service identifier).
pub fn classify_lan_target(spec: &str) -> Result<LanTargetQuery, LanTargetResolveError> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(LanTargetResolveError::InvalidQuery(
            "empty device target".into(),
        ));
    }
    let default_port = u16::try_from(OD_LAN_TCP_PORT).unwrap_or(2446);

    // 1. Bracketed IPv6: `[addr]` or `[addr]:port`.
    if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((addr, tail)) = rest.split_once(']') else {
            return Err(LanTargetResolveError::InvalidQuery(format!(
                "unclosed IPv6 bracket in '{trimmed}'"
            )));
        };
        if addr.is_empty() || addr.parse::<Ipv6Addr>().is_err() {
            return Err(LanTargetResolveError::InvalidQuery(format!(
                "invalid IPv6 address in '{trimmed}'"
            )));
        }
        let host = format!("[{addr}]");
        if tail.is_empty() {
            return Ok(LanTargetQuery::ExplicitEndpoint {
                host,
                port: default_port,
            });
        }
        let Some(port_str) = tail.strip_prefix(':') else {
            return Err(LanTargetResolveError::InvalidQuery(format!(
                "invalid endpoint '{trimmed}'"
            )));
        };
        let port = parse_nonzero_port(port_str, trimmed)?;
        return Ok(LanTargetQuery::ExplicitEndpoint { host, port });
    }

    // 2. MAC address (`aa:bb:cc:dd:ee:ff`, `aa-bb-cc-dd-ee-ff`, or 12 hex digits)
    //    MUST be checked before bare IPv6/colon splitting because colon-separated MACs
    //    contain 5 colons.
    if is_explicit_mac_query(trimmed) {
        if let Ok(mac) = parse_mac(trimmed) {
            return Ok(LanTargetQuery::Mdns(MdnsSelector::Mac(mac)));
        }
    }

    // 3. Explicit DNS-SD `_opendisplay._tcp` service identifier.
    if trimmed.to_ascii_lowercase().contains("_opendisplay._tcp") {
        return Ok(LanTargetQuery::Mdns(MdnsSelector::ServiceOrInstance(
            trimmed.to_string(),
        )));
    }

    // 4. Bare IPv4 or bare IPv6 address without port.
    if trimmed.parse::<Ipv4Addr>().is_ok() {
        return Ok(LanTargetQuery::ExplicitEndpoint {
            host: trimmed.to_string(),
            port: default_port,
        });
    }
    if trimmed.parse::<Ipv6Addr>().is_ok() {
        return Ok(LanTargetQuery::ExplicitEndpoint {
            host: format!("[{trimmed}]"),
            port: default_port,
        });
    }

    // 5. Explicit `host:port` (any remaining colon-containing string).
    if trimmed.contains(':') {
        let Some((host, port_str)) = trimmed.rsplit_once(':') else {
            return Err(LanTargetResolveError::InvalidQuery(format!(
                "invalid endpoint '{trimmed}'"
            )));
        };
        if host.is_empty() || host.contains(':') {
            return Err(LanTargetResolveError::InvalidQuery(format!(
                "invalid endpoint '{trimmed}'"
            )));
        }
        let port = parse_nonzero_port(port_str, trimmed)?;
        return Ok(LanTargetQuery::ExplicitEndpoint {
            host: host.to_string(),
            port,
        });
    }

    // 6. Bare `localhost`.
    if trimmed.eq_ignore_ascii_case("localhost") {
        return Ok(LanTargetQuery::ExplicitEndpoint {
            host: "localhost".into(),
            port: default_port,
        });
    }

    // 7. Instance name / short service identifier -> resolve via mDNS.
    Ok(LanTargetQuery::Mdns(MdnsSelector::ServiceOrInstance(
        trimmed.to_string(),
    )))
}

fn is_explicit_mac_query(s: &str) -> bool {
    let bytes = s.as_bytes();
    match bytes.len() {
        12 => bytes.iter().all(u8::is_ascii_hexdigit),
        17 => {
            let sep = bytes[2];
            (sep == b':' || sep == b'-')
                && bytes.iter().enumerate().all(|(idx, &b)| {
                    if idx % 3 == 2 {
                        b == sep
                    } else {
                        b.is_ascii_hexdigit()
                    }
                })
        }
        _ => false,
    }
}

fn parse_nonzero_port(port_str: &str, spec: &str) -> Result<u16, LanTargetResolveError> {
    let port = port_str.parse::<u16>().map_err(|e| {
        LanTargetResolveError::InvalidQuery(format!("invalid port in '{spec}': {e}"))
    })?;
    if port == 0 {
        return Err(LanTargetResolveError::InvalidQuery(
            "port must be nonzero".into(),
        ));
    }
    Ok(port)
}

fn normalize_dns_key(name: &str) -> String {
    name.trim().trim_end_matches('.').to_ascii_lowercase()
}

fn normalize_instance_short(name: &str) -> &str {
    let s = name.trim().trim_end_matches('.');
    let lower = s.to_ascii_lowercase();
    if let Some(idx) = lower.find("._opendisplay._tcp") {
        &s[..idx]
    } else {
        s
    }
}

fn instance_matches_query(instance_name: &str, query: &str) -> bool {
    let inst_trimmed = instance_name.trim().trim_end_matches('.');
    let q_trimmed = query.trim().trim_end_matches('.');
    inst_trimmed.eq_ignore_ascii_case(q_trimmed)
        || normalize_instance_short(inst_trimmed)
            .eq_ignore_ascii_case(normalize_instance_short(q_trimmed))
}

fn is_bare_ipv6_link_local(host: &str) -> bool {
    let unbracketed = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    unbracketed
        .parse::<Ipv6Addr>()
        .is_ok_and(|ip| ip.is_unicast_link_local())
}

/// Pure selector resolving an [`MdnsSelector`] against discovered [`LanServiceRecord`]s
/// and any rejected records captured during the scan.
///
/// Unrelated colliding endpoints/instances elsewhere on the LAN do NOT block selecting
/// an unambiguous target; conversely, any collision (valid or rejected) matching the
/// requested `selector` fails closed as [`LanTargetResolveError::Ambiguous`].
pub fn resolve_mdns_selector(
    raw_query: &str,
    selector: &MdnsSelector,
    records: &[LanServiceRecord],
    rejected: &[RejectedLanServiceRecord],
    discovery_us: u64,
) -> Result<ResolvedLanTarget, LanTargetResolveError> {
    let matches: Vec<&LanServiceRecord> = records
        .iter()
        .filter(|rec| match selector {
            MdnsSelector::Mac(mac) => &rec.mac == mac,
            MdnsSelector::ServiceOrInstance(q) => instance_matches_query(&rec.instance_name, q),
        })
        .collect();

    let matching_rejected: Vec<&RejectedLanServiceRecord> = rejected
        .iter()
        .filter(|rej| match selector {
            MdnsSelector::Mac(mac) => rej.mac_hint.as_ref() == Some(mac),
            MdnsSelector::ServiceOrInstance(q) => instance_matches_query(&rej.instance_name, q),
        })
        .collect();

    if matches.is_empty() {
        if let Some(amb) = matching_rejected.iter().find_map(|rej| match &rej.error {
            LanDiscoveryError::AmbiguousIdentity(msg) => Some(msg.clone()),
            _ => None,
        }) {
            return Err(LanTargetResolveError::Ambiguous(amb));
        }
        if matching_rejected.len() > 1 {
            let mut distinct_rej_macs: Vec<Option<[u8; 6]>> = Vec::new();
            for rej in &matching_rejected {
                if !distinct_rej_macs.contains(&rej.mac_hint) {
                    distinct_rej_macs.push(rej.mac_hint);
                }
            }
            if distinct_rej_macs.len() > 1 {
                return Err(LanTargetResolveError::Ambiguous(format!(
                    "ambiguous mDNS target '{raw_query}' matched multiple colliding advertisements"
                )));
            }
        }
        if let Some(rej) = matching_rejected.first() {
            return match &rej.error {
                LanDiscoveryError::TlsPskUnsupported => {
                    Err(LanTargetResolveError::UnsupportedTransport(format!(
                        "mDNS target '{raw_query}' requires TLS-PSK (tls=1), which is unsupported; refusing plaintext downgrade"
                    )))
                }
                LanDiscoveryError::AmbiguousIdentity(msg) => {
                    Err(LanTargetResolveError::Ambiguous(msg.clone()))
                }
                other => Err(LanTargetResolveError::DiscoveryFailed(format!(
                    "mDNS target '{raw_query}' advertised malformed record: {other:?}"
                ))),
            };
        }
        return Err(LanTargetResolveError::NotFound(format!(
            "mDNS target '{raw_query}' not found under {MDNS_SERVICE_FQDN}"
        )));
    }

    // Multiple addresses for the SAME MAC are valid (e.g. dual-stack or multi-homed);
    // distinct MACs matching the same query are ambiguous and must fail closed.
    let first_mac = matches[0].mac;
    let mut distinct_macs = vec![first_mac];
    for rec in &matches[1..] {
        if !distinct_macs.contains(&rec.mac) {
            distinct_macs.push(rec.mac);
        }
    }
    if distinct_macs.len() > 1 {
        let summary = matches
            .iter()
            .map(|r| {
                format!(
                    "{} ({} @ {}:{})",
                    r.instance_name,
                    format_mac_lower(r.mac),
                    r.host,
                    r.port
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        return Err(LanTargetResolveError::Ambiguous(format!(
            "ambiguous mDNS target '{raw_query}' matched {} distinct devices: {summary}",
            distinct_macs.len()
        )));
    }

    // Also fail closed if any rejected/colliding record also matched this selector
    // with an ambiguous identity or a distinct/unknown MAC!
    for rej in &matching_rejected {
        if let LanDiscoveryError::AmbiguousIdentity(msg) = &rej.error {
            return Err(LanTargetResolveError::Ambiguous(msg.clone()));
        }
        if rej.mac_hint != Some(first_mac) {
            return Err(LanTargetResolveError::Ambiguous(format!(
                "ambiguous mDNS target '{raw_query}' matched valid device {} and colliding advertisement ({:?})",
                format_mac_lower(first_mac),
                rej.error
            )));
        }
    }

    // Check that none of the matched records share an identical `host:port` with a
    // distinct-MAC record elsewhere in `records`.
    for m in &matches {
        for other in records {
            if other.mac != first_mac
                && other.port == m.port
                && normalize_dns_key(&other.host) == normalize_dns_key(&m.host)
            {
                return Err(LanTargetResolveError::Ambiguous(format!(
                    "endpoint {}:{} advertised with two distinct MACs",
                    m.host, m.port
                )));
            }
        }
    }

    // Deterministic address preference for a multi-address single device:
    // 1. Non-Thread IPv4
    // 2. Non-Thread routable IPv6 (ULA/global) or hostname
    // 3. Thread IPv4
    // 4. Thread routable IPv6 (ULA/global) or hostname
    // 5. Non-Thread bare link-local IPv6 (`fe80::/10` without zone scope)
    // 6. Thread bare link-local IPv6 (`fe80::/10` without zone scope)
    let mut candidates: Vec<&LanServiceRecord> = matches;
    candidates.sort_by(|a, b| {
        let rank = |r: &LanServiceRecord| -> u8 {
            let is_thread = r.link_class == Some(LanLinkClass::Thread);
            let is_v4 = r.host.parse::<Ipv4Addr>().is_ok();
            let is_ll_v6 = is_bare_ipv6_link_local(&r.host);
            match (is_ll_v6, is_thread, is_v4) {
                (false, false, true) => 0,
                (false, false, false) => 1,
                (false, true, true) => 2,
                (false, true, false) => 3,
                (true, false, _) => 4,
                (true, true, _) => 5,
            }
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a.host.cmp(&b.host))
            .then_with(|| a.port.cmp(&b.port))
    });

    Ok(ResolvedLanTarget::Discovered {
        record: candidates[0].clone(),
        discovery_us,
    })
}

/// Parses SRV + TXT metadata for one `_opendisplay._tcp.local.` service instance.
///
/// TXT keys are matched case-insensitively per RFC 6763 §6.4. Rejects `tls=1` / `tls=true`
/// as [`LanDiscoveryError::TlsPskUnsupported`] rather than downgrading to plaintext.
pub fn parse_lan_service_record(
    instance_name: impl Into<String>,
    host: impl Into<String>,
    srv_port: Option<u16>,
    txt_entries: &[(&str, &str)],
) -> Result<LanServiceRecord, LanDiscoveryError> {
    let instance_name = instance_name.into();
    let host = host.into();
    if host.is_empty() {
        return Err(LanDiscoveryError::InvalidPort);
    }
    let port = match srv_port {
        Some(0) => return Err(LanDiscoveryError::InvalidPort),
        Some(p) => p,
        None => u16::try_from(OD_LAN_TCP_PORT).map_err(|_| LanDiscoveryError::InvalidPort)?,
    };

    let mut mac: Option<[u8; 6]> = None;
    let mut tls = false;
    let mut msd_hex: Option<String> = None;
    let mut msd: Option<ManufacturerData> = None;
    let mut link_class: Option<LanLinkClass> = None;

    for &(k, v) in txt_entries {
        if k.eq_ignore_ascii_case("mac") {
            let parsed = parse_mac(v)?;
            if let Some(prev) = mac {
                if prev != parsed {
                    return Err(LanDiscoveryError::AmbiguousIdentity(format!(
                        "conflicting mac TXT records for {instance_name}"
                    )));
                }
            }
            mac = Some(parsed);
        } else if k.eq_ignore_ascii_case("tls") {
            if v == "0" || v.eq_ignore_ascii_case("false") {
                tls = false;
            } else if v == "1" || v.eq_ignore_ascii_case("true") {
                return Err(LanDiscoveryError::TlsPskUnsupported);
            } else {
                return Err(LanDiscoveryError::InvalidTlsFlag);
            }
        } else if k.eq_ignore_ascii_case("msd") {
            if !v.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                return Err(LanDiscoveryError::InvalidMsdHex(
                    IdentityError::InvalidMsdHex,
                ));
            }
            let decoded = ManufacturerData::decode_lan_hex(v.as_bytes())
                .map_err(LanDiscoveryError::InvalidMsdHex)?;
            msd_hex = Some(v.to_string());
            msd = Some(decoded);
        } else if k.eq_ignore_ascii_case("net") {
            link_class = LanLinkClass::parse(v);
        }
    }

    let mac = mac.ok_or(LanDiscoveryError::MissingMac)?;
    Ok(LanServiceRecord {
        instance_name,
        host,
        port,
        mac,
        tls,
        msd_hex,
        msd,
        link_class,
    })
}

/// Validates a set of discovered LAN records, allowing multiple addresses for the same MAC
/// while rejecting conflicting MACs claiming the same endpoint or the same DNS-SD instance name.
pub fn validate_lan_records(records: &[LanServiceRecord]) -> Result<(), LanDiscoveryError> {
    for (i, a) in records.iter().enumerate() {
        for b in &records[i + 1..] {
            if a.mac != b.mac {
                if normalize_dns_key(&a.host) == normalize_dns_key(&b.host) && a.port == b.port {
                    return Err(LanDiscoveryError::AmbiguousIdentity(format!(
                        "endpoint {}:{} advertised with two distinct MACs",
                        a.host, a.port
                    )));
                }
                if normalize_dns_key(&a.instance_name) == normalize_dns_key(&b.instance_name) {
                    return Err(LanDiscoveryError::AmbiguousIdentity(format!(
                        "instance '{}' advertised with two distinct MACs ({}, {})",
                        a.instance_name,
                        format_mac_lower(a.mac),
                        format_mac_lower(b.mac)
                    )));
                }
            }
        }
    }
    Ok(())
}

pub fn parse_mac(s: &str) -> Result<[u8; 6], LanDiscoveryError> {
    let clean: Vec<u8> = s.bytes().filter(|&b| b != b':' && b != b'-').collect();
    if clean.len() != 12 {
        return Err(LanDiscoveryError::InvalidMac);
    }
    let mut mac = [0u8; 6];
    let (pairs, _) = clean.as_chunks::<2>();
    for (dst, pair) in mac.iter_mut().zip(pairs) {
        let hex_str = core::str::from_utf8(pair).map_err(|_| LanDiscoveryError::InvalidMac)?;
        *dst = u8::from_str_radix(hex_str, 16).map_err(|_| LanDiscoveryError::InvalidMac)?;
    }
    Ok(mac)
}

#[cfg(not(target_arch = "wasm32"))]
fn configured_mdns_socket_addr() -> Result<std::net::SocketAddr, String> {
    use std::net::{SocketAddr, SocketAddrV4};

    if let Ok(raw) = std::env::var(MDNS_OVERRIDE_ADDR_ENV) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed
                .parse::<SocketAddr>()
                .map_err(|e| format!("invalid {MDNS_OVERRIDE_ADDR_ENV} '{trimmed}': {e}"));
        }
    }
    Ok(SocketAddr::V4(SocketAddrV4::new(
        Ipv4Addr::new(224, 0, 0, 251),
        5353,
    )))
}

#[cfg(not(target_arch = "wasm32"))]
pub fn discover_mdns_once(timeout_ms: u64) -> Result<Vec<LanServiceRecord>, String> {
    let addr = configured_mdns_socket_addr()?;
    discover_mdns_from_addr(addr, timeout_ms)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn discover_mdns_from_addr(
    mdns_addr: std::net::SocketAddr,
    timeout_ms: u64,
) -> Result<Vec<LanServiceRecord>, String> {
    let (records, _) = discover_mdns_service_once(
        MDNS_SERVICE_FQDN,
        OD_LAN_MDNS_SERVICE,
        mdns_addr,
        timeout_ms,
        None,
    )?;
    Ok(records)
}

/// Resolves a CLI/host `--device <spec>` into either an explicit `host[:port]` endpoint
/// or a discovered `_opendisplay._tcp.local.` service record via `discover_mdns_once` (`OD-32`).
#[cfg(not(target_arch = "wasm32"))]
pub fn resolve_lan_target(
    spec: &str,
    mdns_timeout_ms: u64,
) -> Result<ResolvedLanTarget, LanTargetResolveError> {
    let addr = configured_mdns_socket_addr().map_err(LanTargetResolveError::DiscoveryFailed)?;
    resolve_lan_target_with_addr(spec, mdns_timeout_ms, addr)
}

/// Variant of [`resolve_lan_target`] querying an explicit DNS-SD UDP responder address.
#[cfg(not(target_arch = "wasm32"))]
pub fn resolve_lan_target_with_addr(
    spec: &str,
    mdns_timeout_ms: u64,
    mdns_addr: std::net::SocketAddr,
) -> Result<ResolvedLanTarget, LanTargetResolveError> {
    match classify_lan_target(spec)? {
        LanTargetQuery::ExplicitEndpoint { host, port } => {
            Ok(ResolvedLanTarget::Explicit { host, port })
        }
        LanTargetQuery::Mdns(selector) => {
            let started = std::time::Instant::now();
            let (records, rejected) = discover_mdns_service_once(
                MDNS_SERVICE_FQDN,
                OD_LAN_MDNS_SERVICE,
                mdns_addr,
                mdns_timeout_ms,
                Some(&selector),
            )
            .map_err(LanTargetResolveError::DiscoveryFailed)?;
            let discovery_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
            resolve_mdns_selector(spec, &selector, &records, &rejected, discovery_us)
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Debug)]
struct RawMdnsObservation {
    peer: std::net::SocketAddr,
    instance_raw: String,
    instance_key: String,
    srv: Option<(String, u16)>,
    txt: Option<Vec<(String, String)>>,
    ambiguous_reason: Option<String>,
}

#[cfg(not(target_arch = "wasm32"))]
impl RawMdnsObservation {
    fn extract_mac_hint(&self) -> Option<[u8; 6]> {
        self.txt.as_ref().and_then(|entries| {
            entries
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("mac"))
                .and_then(|(_, v)| parse_mac(v).ok())
        })
    }

    fn matches_selector(&self, selector: &MdnsSelector) -> bool {
        let is_complete_or_ambiguous =
            self.ambiguous_reason.is_some() || (self.srv.is_some() && self.txt.is_some());
        if !is_complete_or_ambiguous {
            return false;
        }
        match selector {
            MdnsSelector::Mac(mac) => self.extract_mac_hint().as_ref() == Some(mac),
            MdnsSelector::ServiceOrInstance(q) => instance_matches_query(&self.instance_raw, q),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
struct MdnsAccumulator {
    observations: Vec<RawMdnsObservation>,
    a_map: std::collections::HashMap<String, Vec<Ipv4Addr>>,
    aaaa_map: std::collections::HashMap<String, Vec<Ipv6Addr>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl MdnsAccumulator {
    fn has_match(&self, selector: &MdnsSelector) -> bool {
        self.observations
            .iter()
            .any(|obs| obs.matches_selector(selector))
    }

    fn ingest_packet(&mut self, pkt: &[u8], peer: std::net::SocketAddr, service_label: &str) {
        parse_dns_response(
            pkt,
            peer,
            &service_label.to_ascii_lowercase(),
            &mut self.observations,
            &mut self.a_map,
            &mut self.aaaa_map,
        );
    }

    fn finalize(self) -> (Vec<LanServiceRecord>, Vec<RejectedLanServiceRecord>) {
        let mut raw_valid: Vec<LanServiceRecord> = Vec::new();
        let mut rejected: Vec<RejectedLanServiceRecord> = Vec::new();

        let push_rejected_unique =
            |rejected: &mut Vec<RejectedLanServiceRecord>, item: RejectedLanServiceRecord| {
                if !rejected.contains(&item) {
                    rejected.push(item);
                }
            };

        for obs in self.observations {
            let mac_hint = obs.extract_mac_hint();
            if let Some(reason) = obs.ambiguous_reason {
                push_rejected_unique(
                    &mut rejected,
                    RejectedLanServiceRecord {
                        instance_name: obs.instance_raw,
                        mac_hint,
                        error: LanDiscoveryError::AmbiguousIdentity(reason),
                    },
                );
                continue;
            }
            let Some((target_host, port)) = obs.srv else {
                continue;
            };
            let txts = obs.txt.unwrap_or_default();
            let pairs: Vec<(&str, &str)> =
                txts.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();

            let host_key = normalize_dns_key(&target_host);
            let mut candidate_hosts: Vec<String> = Vec::new();
            if let Some(v4s) = self.a_map.get(&host_key) {
                for ip in v4s {
                    let s = ip.to_string();
                    if !candidate_hosts.contains(&s) {
                        candidate_hosts.push(s);
                    }
                }
            }
            if let Some(v6s) = self.aaaa_map.get(&host_key) {
                for ip in v6s {
                    let s = ip.to_string();
                    if !candidate_hosts.contains(&s) {
                        candidate_hosts.push(s);
                    }
                }
            }
            if candidate_hosts.is_empty() {
                candidate_hosts.push(target_host);
            }

            for host_ip in candidate_hosts {
                match parse_lan_service_record(
                    obs.instance_raw.clone(),
                    host_ip,
                    Some(port),
                    &pairs,
                ) {
                    Ok(rec) => {
                        let already_present = raw_valid.iter().any(|existing| {
                            normalize_dns_key(&existing.instance_name)
                                == normalize_dns_key(&rec.instance_name)
                                && normalize_dns_key(&existing.host) == normalize_dns_key(&rec.host)
                                && existing.port == rec.port
                                && existing.mac == rec.mac
                                && existing.tls == rec.tls
                                && existing.msd_hex == rec.msd_hex
                                && existing.link_class == rec.link_class
                        });
                        if !already_present {
                            raw_valid.push(rec);
                        }
                    }
                    Err(error) => {
                        push_rejected_unique(
                            &mut rejected,
                            RejectedLanServiceRecord {
                                instance_name: obs.instance_raw.clone(),
                                mac_hint,
                                error,
                            },
                        );
                        break;
                    }
                }
            }
        }

        // Quarantine colliding records (distinct MACs sharing the exact same `host:port` OR
        // the exact same case-insensitive `instance_name`) into `rejected` with
        // `AmbiguousIdentity` so targeting any colliding device fails closed as `Ambiguous`
        // while unrelated healthy devices on the same LAN remain selectable!
        let mut colliding = vec![false; raw_valid.len()];
        for i in 0..raw_valid.len() {
            for j in (i + 1)..raw_valid.len() {
                let a = &raw_valid[i];
                let b = &raw_valid[j];
                if a.mac != b.mac {
                    let same_endpoint = normalize_dns_key(&a.host) == normalize_dns_key(&b.host)
                        && a.port == b.port;
                    let same_instance =
                        normalize_dns_key(&a.instance_name) == normalize_dns_key(&b.instance_name);
                    if same_endpoint || same_instance {
                        colliding[i] = true;
                        colliding[j] = true;
                        let reason = if same_endpoint {
                            format!(
                                "endpoint {}:{} advertised with two distinct MACs ({}, {})",
                                a.host,
                                a.port,
                                format_mac_lower(a.mac),
                                format_mac_lower(b.mac)
                            )
                        } else {
                            format!(
                                "mDNS instance '{}' advertised by two distinct MACs ({} @ {}:{}, {} @ {}:{})",
                                a.instance_name,
                                format_mac_lower(a.mac),
                                a.host,
                                a.port,
                                format_mac_lower(b.mac),
                                b.host,
                                b.port
                            )
                        };
                        push_rejected_unique(
                            &mut rejected,
                            RejectedLanServiceRecord {
                                instance_name: a.instance_name.clone(),
                                mac_hint: Some(a.mac),
                                error: LanDiscoveryError::AmbiguousIdentity(reason.clone()),
                            },
                        );
                        push_rejected_unique(
                            &mut rejected,
                            RejectedLanServiceRecord {
                                instance_name: b.instance_name.clone(),
                                mac_hint: Some(b.mac),
                                error: LanDiscoveryError::AmbiguousIdentity(reason),
                            },
                        );
                    }
                }
            }
        }

        let out = raw_valid
            .into_iter()
            .enumerate()
            .filter_map(|(idx, rec)| (!colliding[idx]).then_some(rec))
            .collect();

        (out, rejected)
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn discover_mdns_service_once(
    service_fqdn: &str,
    service_label: &str,
    mdns_addr: std::net::SocketAddr,
    timeout_ms: u64,
    early_selector: Option<&MdnsSelector>,
) -> Result<(Vec<LanServiceRecord>, Vec<RejectedLanServiceRecord>), String> {
    use std::net::{SocketAddr, SocketAddrV4, SocketAddrV6, UdpSocket};
    use std::time::{Duration, Instant};

    let bind_addr = match mdns_addr {
        SocketAddr::V4(_) => SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)),
        SocketAddr::V6(_) => SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0)),
    };
    let sock = UdpSocket::bind(bind_addr).map_err(|e| format!("bind udp socket: {e}"))?;

    let query = build_mdns_ptr_query(service_fqdn);
    let _ = sock.send_to(&query, mdns_addr);

    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(50));
    let mut settle_deadline: Option<Instant> = None;
    let mut buf = [0u8; 4096];
    let mut acc = MdnsAccumulator::default();

    loop {
        let effective_deadline = settle_deadline.map_or(deadline, |sd| sd.min(deadline));
        let now = Instant::now();
        if now >= effective_deadline {
            break;
        }
        let rem = effective_deadline.saturating_duration_since(now);
        let read_slice = rem
            .min(Duration::from_millis(250))
            .max(Duration::from_millis(1));
        sock.set_read_timeout(Some(read_slice))
            .map_err(|e| format!("set read timeout: {e}"))?;

        match sock.recv_from(&mut buf) {
            Ok((n, peer)) => {
                acc.ingest_packet(&buf[..n], peer, service_label);
                if settle_deadline.is_none() {
                    if let Some(sel) = early_selector {
                        if acc.has_match(sel) {
                            settle_deadline = Some(
                                (Instant::now() + Duration::from_millis(TARGETED_MDNS_SETTLE_MS))
                                    .min(deadline),
                            );
                        }
                    }
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                // Keep listening until `effective_deadline` expires rather than aborting
                // prematurely after the first 250 ms read slice.
                continue;
            }
            Err(e) => return Err(format!("mdns recv: {e}")),
        }
    }

    Ok(acc.finalize())
}

/// Builds a standard DNS-SD PTR query packet for `name` (e.g. `_opendisplay._tcp.local.`).
pub fn build_mdns_ptr_query(name: &str) -> Vec<u8> {
    let mut pkt = vec![
        0x00, 0x00, // ID = 0
        0x00, 0x00, // Flags = standard query
        0x00, 0x01, // QDCOUNT = 1
        0x00, 0x00, // ANCOUNT
        0x00, 0x00, // NSCOUNT
        0x00, 0x00, // ARCOUNT
    ];
    for label in name.trim_end_matches('.').split('.') {
        pkt.push(label.len() as u8);
        pkt.extend_from_slice(label.as_bytes());
    }
    pkt.push(0);
    pkt.extend_from_slice(&[0x00, 0x0c]); // QTYPE = PTR
    pkt.extend_from_slice(&[0x00, 0x01]); // QCLASS = IN
    pkt
}

#[cfg(not(target_arch = "wasm32"))]
fn parse_dns_response(
    pkt: &[u8],
    peer: std::net::SocketAddr,
    service_label_lower: &str,
    observations: &mut Vec<RawMdnsObservation>,
    a_map: &mut std::collections::HashMap<String, Vec<Ipv4Addr>>,
    aaaa_map: &mut std::collections::HashMap<String, Vec<Ipv6Addr>>,
) {
    if pkt.len() < 12 {
        return;
    }
    let qd = u16::from_be_bytes([pkt[4], pkt[5]]);
    let an = u16::from_be_bytes([pkt[6], pkt[7]]);
    let ns = u16::from_be_bytes([pkt[8], pkt[9]]);
    let ar = u16::from_be_bytes([pkt[10], pkt[11]]);
    let mut off = 12usize;
    for _ in 0..qd {
        let Some((_, next)) = read_dns_name(pkt, off) else {
            return;
        };
        off = next.saturating_add(4);
    }
    let total_rr = usize::from(an) + usize::from(ns) + usize::from(ar);

    let mut pkt_srvs: Vec<(String, String, u16)> = Vec::new();
    let mut pkt_txts: Vec<(String, Vec<(String, String)>)> = Vec::new();

    for _ in 0..total_rr {
        let Some((name, next)) = read_dns_name(pkt, off) else {
            return;
        };
        if next + 10 > pkt.len() {
            return;
        }
        let rtype = u16::from_be_bytes([pkt[next], pkt[next + 1]]);
        let rdlen = usize::from(u16::from_be_bytes([pkt[next + 8], pkt[next + 9]]));
        let rdata_start = next + 10;
        let rdata_end = rdata_start + rdlen;
        if rdata_end > pkt.len() {
            return;
        }
        let rdata = &pkt[rdata_start..rdata_end];
        match rtype {
            33 if rdlen >= 6 && name.to_ascii_lowercase().contains(service_label_lower) => {
                // SRV
                let port = u16::from_be_bytes([rdata[4], rdata[5]]);
                if let Some((target, _)) = read_dns_name(pkt, rdata_start + 6) {
                    pkt_srvs.push((name, target, port));
                }
            }
            16 if name.to_ascii_lowercase().contains(service_label_lower) => {
                // TXT
                let mut pos = 0usize;
                let mut entries = Vec::new();
                while pos < rdata.len() {
                    let len = usize::from(rdata[pos]);
                    pos += 1;
                    if pos + len > rdata.len() {
                        break;
                    }
                    if let Ok(s) = core::str::from_utf8(&rdata[pos..pos + len]) {
                        if let Some((k, v)) = s.split_once('=') {
                            entries.push((k.to_ascii_lowercase(), v.to_string()));
                        }
                    }
                    pos += len;
                }
                pkt_txts.push((name, entries));
            }
            1 if rdlen == 4 => {
                // A (preserve multi-record list in RR order, case-insensitively keyed)
                let key = normalize_dns_key(&name);
                let addr = Ipv4Addr::new(rdata[0], rdata[1], rdata[2], rdata[3]);
                let list = a_map.entry(key).or_default();
                if !list.contains(&addr) {
                    list.push(addr);
                }
            }
            28 if rdlen == 16 => {
                // AAAA (preserve multi-record list in RR order, case-insensitively keyed)
                let key = normalize_dns_key(&name);
                let mut octets = [0u8; 16];
                octets.copy_from_slice(rdata);
                let addr = Ipv6Addr::from(octets);
                let list = aaaa_map.entry(key).or_default();
                if !list.contains(&addr) {
                    list.push(addr);
                }
            }
            _ => {}
        }
        off = rdata_end;
    }

    // Group SRV and TXT records from this packet by case-folded instance FQDN without
    // ever splicing or clobbering observations across distinct peers or colliding RRs.
    let mut inst_keys: Vec<(String, String)> = Vec::new();
    for (raw, _, _) in &pkt_srvs {
        let k = normalize_dns_key(raw);
        if !inst_keys.iter().any(|(ek, _)| ek == &k) {
            inst_keys.push((k, raw.clone()));
        }
    }
    for (raw, _) in &pkt_txts {
        let k = normalize_dns_key(raw);
        if !inst_keys.iter().any(|(ek, _)| ek == &k) {
            inst_keys.push((k, raw.clone()));
        }
    }

    for (inst_key, first_raw_name) in inst_keys {
        let mut srvs: Vec<(String, String, u16)> = pkt_srvs
            .iter()
            .filter(|(n, _, _)| normalize_dns_key(n) == inst_key)
            .cloned()
            .collect();
        srvs.dedup_by(|a, b| normalize_dns_key(&a.1) == normalize_dns_key(&b.1) && a.2 == b.2);

        let mut txts: Vec<(String, Vec<(String, String)>)> = pkt_txts
            .iter()
            .filter(|(n, _)| normalize_dns_key(n) == inst_key)
            .cloned()
            .collect();
        txts.dedup_by(|a, b| a.1 == b.1);

        match (srvs.len(), txts.len()) {
            (1, 1) => {
                let (raw_name, target, port) = srvs.remove(0);
                let (_, entries) = txts.remove(0);
                merge_or_push_peer_observation(
                    observations,
                    peer,
                    raw_name,
                    inst_key,
                    Some((target, port)),
                    Some(entries),
                );
            }
            (1, 0) => {
                let (raw_name, target, port) = srvs.remove(0);
                merge_or_push_peer_observation(
                    observations,
                    peer,
                    raw_name,
                    inst_key,
                    Some((target, port)),
                    None,
                );
            }
            (0, 1) => {
                let (raw_name, entries) = txts.remove(0);
                merge_or_push_peer_observation(
                    observations,
                    peer,
                    raw_name,
                    inst_key,
                    None,
                    Some(entries),
                );
            }
            (s_len, t_len) if s_len == t_len && s_len > 1 => {
                // Multi-service packet (e.g. proxy or test responder) emitting paired SRV+TXT blocks
                // for colliding same-name instances: record every pair so collisions fail closed!
                for ((raw_name, target, port), (_, entries)) in srvs.into_iter().zip(txts) {
                    observations.push(RawMdnsObservation {
                        peer,
                        instance_raw: raw_name,
                        instance_key: inst_key.clone(),
                        srv: Some((target, port)),
                        txt: Some(entries),
                        ambiguous_reason: None,
                    });
                }
            }
            _ => {
                observations.push(RawMdnsObservation {
                    peer,
                    instance_raw: first_raw_name.clone(),
                    instance_key: inst_key,
                    srv: srvs.into_iter().next().map(|(_, t, p)| (t, p)),
                    txt: txts.into_iter().next().map(|(_, e)| e),
                    ambiguous_reason: Some(format!(
                        "conflicting SRV/TXT records advertised for '{first_raw_name}'"
                    )),
                });
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn merge_or_push_peer_observation(
    observations: &mut Vec<RawMdnsObservation>,
    peer: std::net::SocketAddr,
    raw_name: String,
    inst_key: String,
    srv: Option<(String, u16)>,
    txt: Option<Vec<(String, String)>>,
) {
    // Only merge split SRV / TXT datagrams arriving from the EXACT SAME UDP `peer`
    // when neither SRV nor TXT conflicts; announcements from a different UDP peer
    // ALWAYS stay separate so same-case instance collisions are never overwritten!
    for existing in observations.iter_mut() {
        if existing.peer != peer
            || existing.instance_key != inst_key
            || existing.ambiguous_reason.is_some()
        {
            continue;
        }
        let srv_compatible = match (&existing.srv, &srv) {
            (Some((et, ep)), Some((nt, np))) => {
                normalize_dns_key(et) == normalize_dns_key(nt) && ep == np
            }
            _ => true,
        };
        let txt_compatible = match (&existing.txt, &txt) {
            (Some(ee), Some(ne)) => ee == ne,
            _ => true,
        };
        if srv_compatible && txt_compatible {
            if existing.srv.is_none() {
                existing.srv = srv;
            }
            if existing.txt.is_none() {
                existing.txt = txt;
            }
            return;
        }
    }

    observations.push(RawMdnsObservation {
        peer,
        instance_raw: raw_name,
        instance_key: inst_key,
        srv,
        txt,
        ambiguous_reason: None,
    });
}

#[cfg(not(target_arch = "wasm32"))]
fn read_dns_name(pkt: &[u8], mut off: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut jumped = false;
    let mut end_off = off;
    let mut hops = 0usize;
    while off < pkt.len() && hops < 32 {
        hops += 1;
        let len = pkt[off];
        if len == 0 {
            if !jumped {
                end_off = off + 1;
            }
            return Some((labels.join("."), end_off));
        }
        if (len & 0xC0) == 0xC0 {
            if off + 1 >= pkt.len() {
                return None;
            }
            let ptr = usize::from(u16::from_be_bytes([len & 0x3F, pkt[off + 1]]));
            if !jumped {
                end_off = off + 2;
                jumped = true;
            }
            off = ptr;
            continue;
        }
        let l = usize::from(len);
        off += 1;
        if off + l > pkt.len() {
            return None;
        }
        labels.push(String::from_utf8_lossy(&pkt[off..off + l]).into_owned());
        off += l;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_lan_service_record_extracts_net_link_class_and_ignores_unknown_values() {
        let wifi = parse_lan_service_record(
            "OD-010203",
            "192.168.1.50",
            Some(2446),
            &[("MAC", "aa:bb:cc:01:02:03"), ("NET", "wifi")],
        )
        .expect("wifi record (case-insensitive TXT keys)");
        assert_eq!(wifi.link_class, Some(LanLinkClass::Wifi));

        let thread = parse_lan_service_record(
            "OD-010203",
            "fd12:3456::1",
            Some(2446),
            &[("mac", "aa:bb:cc:01:02:03"), ("net", "Thread")],
        )
        .expect("thread record");
        assert_eq!(thread.link_class, Some(LanLinkClass::Thread));

        let unknown = parse_lan_service_record(
            "OD-010203",
            "192.168.1.51",
            Some(2446),
            &[("mac", "aa:bb:cc:01:02:03"), ("net", "ethernet")],
        )
        .expect("unknown net value ignored per RFC 6763");
        assert_eq!(unknown.link_class, None);

        let absent = parse_lan_service_record(
            "OD-010203",
            "192.168.1.52",
            Some(2446),
            &[("mac", "aa:bb:cc:01:02:03")],
        )
        .expect("absent net key");
        assert_eq!(absent.link_class, None);
    }

    #[test]
    fn classify_lan_target_distinguishes_mac_mdns_ipv6_and_host_port() {
        assert_eq!(
            classify_lan_target("AA:BB:CC:01:02:03"),
            Ok(LanTargetQuery::Mdns(MdnsSelector::Mac([
                0xAA, 0xBB, 0xCC, 0x01, 0x02, 0x03
            ])))
        );
        assert_eq!(
            classify_lan_target("aa-bb-cc-01-02-03"),
            Ok(LanTargetQuery::Mdns(MdnsSelector::Mac([
                0xAA, 0xBB, 0xCC, 0x01, 0x02, 0x03
            ])))
        );
        assert_eq!(
            classify_lan_target("OD542381"),
            Ok(LanTargetQuery::Mdns(MdnsSelector::ServiceOrInstance(
                "OD542381".into()
            )))
        );
        assert_eq!(
            classify_lan_target("tag-a._opendisplay._tcp.local."),
            Ok(LanTargetQuery::Mdns(MdnsSelector::ServiceOrInstance(
                "tag-a._opendisplay._tcp.local.".into()
            )))
        );
        assert_eq!(
            classify_lan_target("127.0.0.1:3446"),
            Ok(LanTargetQuery::ExplicitEndpoint {
                host: "127.0.0.1".into(),
                port: 3446
            })
        );
        assert_eq!(
            classify_lan_target("192.168.1.42"),
            Ok(LanTargetQuery::ExplicitEndpoint {
                host: "192.168.1.42".into(),
                port: 2446
            })
        );
        assert_eq!(
            classify_lan_target("fd12:3456::1"),
            Ok(LanTargetQuery::ExplicitEndpoint {
                host: "[fd12:3456::1]".into(),
                port: 2446
            })
        );
        assert_eq!(
            classify_lan_target("[fd12:3456::1]:3446"),
            Ok(LanTargetQuery::ExplicitEndpoint {
                host: "[fd12:3456::1]".into(),
                port: 3446
            })
        );
        assert!(matches!(
            classify_lan_target("127.0.0.1:0"),
            Err(LanTargetResolveError::InvalidQuery(_))
        ));
        assert!(matches!(
            classify_lan_target("[fd12::1"),
            Err(LanTargetResolveError::InvalidQuery(_))
        ));
    }

    #[test]
    fn resolve_mdns_selector_handles_nondefault_port_link_local_ranking_ambiguity_and_tls() {
        let r_wifi = parse_lan_service_record(
            "OD542381._opendisplay._tcp.local.",
            "192.168.1.50",
            Some(3446),
            &[("mac", "df:b0:9c:df:9d:48"), ("net", "wifi")],
        )
        .unwrap();
        let r_thread = parse_lan_service_record(
            "OD542381._opendisplay._tcp.local.",
            "fd12:3456::8",
            Some(3446),
            &[("mac", "df:b0:9c:df:9d:48"), ("net", "thread")],
        )
        .unwrap();

        // Dual-address same MAC is ONE device and prefers Wi-Fi IPv4 with non-default SRV port 3446.
        let resolved = resolve_mdns_selector(
            "OD542381",
            &MdnsSelector::ServiceOrInstance("OD542381".into()),
            &[r_thread, r_wifi.clone()],
            &[],
            1250,
        )
        .unwrap();
        assert_eq!(resolved.port(), 3446);
        assert_eq!(resolved.endpoint(), "192.168.1.50:3446");
        assert_eq!(resolved.discovery_us(), 1250);

        // Routable IPv6 ULA (`fd05::...`) MUST rank strictly above bare IPv6 link-local (`fe80::...`)
        // regardless of record arrival order!
        let r_ll = parse_lan_service_record(
            "OD-THREAD._opendisplay._tcp.local.",
            "fe80::1234:5678",
            Some(2446),
            &[("mac", "ec:75:21:a0:6f:92"), ("net", "thread")],
        )
        .unwrap();
        let r_ula = parse_lan_service_record(
            "OD-THREAD._opendisplay._tcp.local.",
            "fd05:e38:f42b:1::42",
            Some(2446),
            &[("mac", "ec:75:21:a0:6f:92"), ("net", "thread")],
        )
        .unwrap();
        for pair in [[r_ll.clone(), r_ula.clone()], [r_ula, r_ll]] {
            let picked = resolve_mdns_selector(
                "OD-THREAD",
                &MdnsSelector::ServiceOrInstance("OD-THREAD".into()),
                &pair,
                &[],
                300,
            )
            .expect("resolve dual AAAA Thread node");
            assert_eq!(picked.endpoint(), "[fd05:e38:f42b:1::42]:2446");
        }

        // Two distinct MACs advertising the exact same-case instance name -> fail-closed Ambiguous.
        let r_other_mac = parse_lan_service_record(
            "OD542381._opendisplay._tcp.local.",
            "192.168.1.51",
            Some(2446),
            &[("mac", "df:b0:9c:df:9d:99")],
        )
        .unwrap();
        assert!(matches!(
            resolve_mdns_selector(
                "OD542381",
                &MdnsSelector::ServiceOrInstance("OD542381".into()),
                &[r_wifi.clone(), r_other_mac],
                &[],
                500,
            ),
            Err(LanTargetResolveError::Ambiguous(_))
        ));

        // Targeted tls=1 record surfaces UnsupportedTransport instead of silently disappearing as NotFound.
        let rejected = [RejectedLanServiceRecord {
            instance_name: "OD-TLS._opendisplay._tcp.local.".into(),
            mac_hint: Some([0xAA, 0xBB, 0xCC, 0x00, 0x00, 0x09]),
            error: LanDiscoveryError::TlsPskUnsupported,
        }];
        assert!(matches!(
            resolve_mdns_selector(
                "OD-TLS",
                &MdnsSelector::ServiceOrInstance("OD-TLS".into()),
                core::slice::from_ref(&r_wifi),
                &rejected,
                400,
            ),
            Err(LanTargetResolveError::UnsupportedTransport(_))
        ));

        // Missing target surfaces NotFound.
        assert!(matches!(
            resolve_mdns_selector(
                "OD-MISSING",
                &MdnsSelector::ServiceOrInstance("OD-MISSING".into()),
                core::slice::from_ref(&r_wifi),
                &rejected,
                400,
            ),
            Err(LanTargetResolveError::NotFound(_))
        ));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn mdns_accumulator_preserves_multi_aaaa_case_insensitivity_and_same_case_peer_collisions() {
        let push_name = |out: &mut Vec<u8>, fqdn: &str| {
            for label in fqdn.trim_end_matches('.').split('.') {
                out.push(label.len() as u8);
                out.extend_from_slice(label.as_bytes());
            }
            out.push(0);
        };
        let build_srv_txt_aaaa_pkt = |inst: &str,
                                      srv_target: &str,
                                      port: u16,
                                      mac: &str,
                                      aaaas: &[(&str, Ipv6Addr)]|
         -> Vec<u8> {
            let rr_count = u16::try_from(2 + aaaas.len()).unwrap();
            let mut pkt = Vec::new();
            pkt.extend_from_slice(&0u16.to_be_bytes());
            pkt.extend_from_slice(&0x8400u16.to_be_bytes());
            pkt.extend_from_slice(&0u16.to_be_bytes());
            pkt.extend_from_slice(&rr_count.to_be_bytes());
            pkt.extend_from_slice(&0u16.to_be_bytes());
            pkt.extend_from_slice(&0u16.to_be_bytes());

            // SRV
            push_name(&mut pkt, inst);
            pkt.extend_from_slice(&33u16.to_be_bytes());
            pkt.extend_from_slice(&1u16.to_be_bytes());
            pkt.extend_from_slice(&120u32.to_be_bytes());
            let mut srv = Vec::new();
            srv.extend_from_slice(&0u16.to_be_bytes());
            srv.extend_from_slice(&0u16.to_be_bytes());
            srv.extend_from_slice(&port.to_be_bytes());
            push_name(&mut srv, srv_target);
            pkt.extend_from_slice(&(srv.len() as u16).to_be_bytes());
            pkt.extend_from_slice(&srv);

            // TXT
            push_name(&mut pkt, inst);
            pkt.extend_from_slice(&16u16.to_be_bytes());
            pkt.extend_from_slice(&1u16.to_be_bytes());
            pkt.extend_from_slice(&120u32.to_be_bytes());
            let entry = format!("MAC={mac}");
            let mut txt = vec![entry.len() as u8];
            txt.extend_from_slice(entry.as_bytes());
            pkt.extend_from_slice(&(txt.len() as u16).to_be_bytes());
            pkt.extend_from_slice(&txt);

            // AAAA(s)
            for (host_name, ip) in aaaas {
                push_name(&mut pkt, host_name);
                pkt.extend_from_slice(&28u16.to_be_bytes());
                pkt.extend_from_slice(&1u16.to_be_bytes());
                pkt.extend_from_slice(&120u32.to_be_bytes());
                pkt.extend_from_slice(&16u16.to_be_bytes());
                pkt.extend_from_slice(&ip.octets());
            }
            pkt
        };

        let mut acc = MdnsAccumulator::default();
        let peer1: std::net::SocketAddr = "192.168.1.10:5353".parse().unwrap();
        let peer2: std::net::SocketAddr = "192.168.1.11:5353".parse().unwrap();
        let peer3: std::net::SocketAddr = "192.168.1.12:5353".parse().unwrap();

        // 1. Healthy mixed-case DNS service with ULA `fd05::1` followed by link-local `fe80::1`
        let ula: Ipv6Addr = "fd05:e38:f42b:1::99".parse().unwrap();
        let ll: Ipv6Addr = "fe80::99".parse().unwrap();
        let pkt_healthy = build_srv_txt_aaaa_pkt(
            "HealthyTag._OpenDisplay._TCP.Local.",
            "HealthyHost.LOCAL.",
            2446,
            "ec:75:21:a0:6f:92",
            &[("healthyhost.local.", ula), ("HEALTHYHOST.LOCAL.", ll)],
        );
        acc.ingest_packet(&pkt_healthy, peer1, "_opendisplay._tcp");

        // 2. Two distinct peers advertising the EXACT SAME-CASE `dup-panel._opendisplay._tcp.local.`!
        let pkt_dup_a = build_srv_txt_aaaa_pkt(
            "dup-panel._opendisplay._tcp.local.",
            "dup-a.local.",
            2446,
            "aa:bb:cc:00:00:01",
            &[("dup-a.local.", "fd05::a".parse().unwrap())],
        );
        let pkt_dup_b = build_srv_txt_aaaa_pkt(
            "dup-panel._opendisplay._tcp.local.",
            "dup-b.local.",
            2447,
            "aa:bb:cc:00:00:02",
            &[("dup-b.local.", "fd05::b".parse().unwrap())],
        );
        acc.ingest_packet(&pkt_dup_a, peer2, "_opendisplay._tcp");
        acc.ingest_packet(&pkt_dup_b, peer3, "_opendisplay._tcp");

        let (records, rejected) = acc.finalize();

        // Same-case `dup-panel` collision MUST fail closed as Ambiguous (by instance AND by MAC)!
        assert!(matches!(
            resolve_mdns_selector(
                "dup-panel",
                &MdnsSelector::ServiceOrInstance("dup-panel".into()),
                &records,
                &rejected,
                100,
            ),
            Err(LanTargetResolveError::Ambiguous(_))
        ));
        assert!(matches!(
            resolve_mdns_selector(
                "dup-panel._opendisplay._tcp.local.",
                &MdnsSelector::ServiceOrInstance("dup-panel._opendisplay._tcp.local.".into()),
                &records,
                &rejected,
                100,
            ),
            Err(LanTargetResolveError::Ambiguous(_))
        ));

        // Meanwhile, unrelated `HealthyTag` on the same LAN remains selectable AND picks
        // routable ULA `[fd05:e38:f42b:1::99]` over link-local `fe80::99` (neither clobbered)!
        let healthy_addrs: Vec<&str> = records
            .iter()
            .filter(|r| instance_matches_query(&r.instance_name, "HealthyTag"))
            .map(|r| r.host.as_str())
            .collect();
        assert_eq!(
            healthy_addrs.len(),
            2,
            "both fd05 ULA and fe80 link-local AAAA records must be preserved"
        );
        let chosen = resolve_mdns_selector(
            "HealthyTag",
            &MdnsSelector::ServiceOrInstance("HealthyTag".into()),
            &records,
            &rejected,
            100,
        )
        .expect("unrelated HealthyTag must remain selectable");
        assert_eq!(chosen.endpoint(), "[fd05:e38:f42b:1::99]:2446");
    }
}
