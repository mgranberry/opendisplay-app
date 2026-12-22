//! DNS-SD / mDNS (`_opendisplay._tcp.local.`) record parsing and UDP discovery.

#[cfg(not(target_arch = "wasm32"))]
use od_proto::generated::wire_constants::OD_LAN_MDNS_SERVICE;
use od_proto::generated::wire_constants::OD_LAN_TCP_PORT;
use od_proto::identity::{IdentityError, ManufacturerData};

use crate::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use crate::coordinator::types::{RouteCapabilities, RouteKind};

use super::framing::LAN_MAX_PAYLOAD;

pub const MDNS_SERVICE_FQDN: &str = "_opendisplay._tcp.local.";
pub const OD_LAN_UDP_SERVICE: &str = "_opendisplay._udp";
pub const MDNS_UDP_SERVICE_FQDN: &str = "_opendisplay._udp.local.";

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
    pub supports_udp: bool,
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
}

/// Parses SRV + TXT metadata for one `_opendisplay._tcp.local.` service instance.
///
/// Rejects `tls=1` / `tls=true` as [`LanDiscoveryError::TlsPskUnsupported`] rather than
/// downgrading to plaintext.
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
        match k {
            "mac" => {
                let parsed = parse_mac(v)?;
                if let Some(prev) = mac {
                    if prev != parsed {
                        return Err(LanDiscoveryError::AmbiguousIdentity(format!(
                            "conflicting mac TXT records for {instance_name}"
                        )));
                    }
                }
                mac = Some(parsed);
            }
            "tls" => match v {
                "0" | "false" => tls = false,
                "1" | "true" => return Err(LanDiscoveryError::TlsPskUnsupported),
                _ => return Err(LanDiscoveryError::InvalidTlsFlag),
            },
            "msd" => {
                if !v.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                    return Err(LanDiscoveryError::InvalidMsdHex(
                        IdentityError::InvalidMsdHex,
                    ));
                }
                let decoded = ManufacturerData::decode_lan_hex(v.as_bytes())
                    .map_err(LanDiscoveryError::InvalidMsdHex)?;
                msd_hex = Some(v.to_string());
                msd = Some(decoded);
            }
            "net" => {
                link_class = LanLinkClass::parse(v);
            }
            _ => {}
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
        supports_udp: false,
        link_class,
    })
}

/// Validates a set of discovered LAN records, allowing multiple addresses for the same MAC
/// while rejecting conflicting MACs claiming the same instance endpoint.
pub fn validate_lan_records(records: &[LanServiceRecord]) -> Result<(), LanDiscoveryError> {
    for (i, a) in records.iter().enumerate() {
        for b in &records[i + 1..] {
            if a.host == b.host && a.port == b.port && a.mac != b.mac {
                return Err(LanDiscoveryError::AmbiguousIdentity(format!(
                    "endpoint {}:{} advertised with two distinct MACs",
                    a.host, a.port
                )));
            }
        }
    }
    Ok(())
}

fn parse_mac(s: &str) -> Result<[u8; 6], LanDiscoveryError> {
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
pub fn discover_mdns_once(timeout_ms: u64) -> Result<Vec<LanServiceRecord>, String> {
    discover_mdns_service_once(MDNS_SERVICE_FQDN, OD_LAN_MDNS_SERVICE, timeout_ms, false)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn discover_mdns_udp_once(timeout_ms: u64) -> Result<Vec<LanServiceRecord>, String> {
    discover_mdns_service_once(MDNS_UDP_SERVICE_FQDN, OD_LAN_UDP_SERVICE, timeout_ms, true)
}

#[cfg(not(target_arch = "wasm32"))]
fn discover_mdns_service_once(
    service_fqdn: &str,
    service_label: &str,
    timeout_ms: u64,
    supports_udp: bool,
) -> Result<Vec<LanServiceRecord>, String> {
    use std::collections::HashMap;
    use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
    use std::time::{Duration, Instant};

    let mdns_addr = SocketAddrV4::new(Ipv4Addr::new(224, 0, 0, 251), 5353);
    let sock = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))
        .map_err(|e| format!("bind udp socket: {e}"))?;
    sock.set_read_timeout(Some(Duration::from_millis(timeout_ms.clamp(25, 250))))
        .map_err(|e| format!("set read timeout: {e}"))?;

    let query = build_mdns_ptr_query(service_fqdn);
    let _ = sock.send_to(&query, mdns_addr);

    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(50));
    let mut buf = [0u8; 4096];
    let mut srv_map: HashMap<String, (String, u16)> = HashMap::new();
    let mut txt_map: HashMap<String, Vec<(String, String)>> = HashMap::new();
    let mut a_map: HashMap<String, Ipv4Addr> = HashMap::new();

    while Instant::now() < deadline {
        match sock.recv_from(&mut buf) {
            Ok((n, _)) => {
                parse_dns_response(
                    &buf[..n],
                    service_label,
                    &mut srv_map,
                    &mut txt_map,
                    &mut a_map,
                );
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                break;
            }
            Err(e) => return Err(format!("mdns recv: {e}")),
        }
    }

    let mut out = Vec::new();
    for (instance, (target_host, port)) in srv_map {
        let host_ip = a_map
            .get(&target_host)
            .map(ToString::to_string)
            .unwrap_or(target_host);
        let txts = txt_map.get(&instance).cloned().unwrap_or_default();
        let pairs: Vec<(&str, &str)> = txts.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        if let Ok(mut rec) = parse_lan_service_record(instance, host_ip, Some(port), &pairs) {
            rec.supports_udp = supports_udp;
            out.push(rec);
        }
    }
    validate_lan_records(&out).map_err(|e| e.to_string())?;
    Ok(out)
}

#[cfg(not(target_arch = "wasm32"))]
fn build_mdns_ptr_query(name: &str) -> Vec<u8> {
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
    service_label: &str,
    srv_map: &mut std::collections::HashMap<String, (String, u16)>,
    txt_map: &mut std::collections::HashMap<String, Vec<(String, String)>>,
    a_map: &mut std::collections::HashMap<String, std::net::Ipv4Addr>,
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
            33 if rdlen >= 6 && name.contains(service_label) => {
                // SRV
                let port = u16::from_be_bytes([rdata[4], rdata[5]]);
                if let Some((target, _)) = read_dns_name(pkt, rdata_start + 6) {
                    srv_map.insert(name, (target, port));
                }
            }
            16 if name.contains(service_label) => {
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
                            entries.push((k.to_string(), v.to_string()));
                        }
                    }
                    pos += len;
                }
                txt_map.insert(name, entries);
            }
            1 if rdlen == 4 => {
                // A
                a_map.insert(
                    name,
                    std::net::Ipv4Addr::new(rdata[0], rdata[1], rdata[2], rdata[3]),
                );
            }
            _ => {}
        }
        off = rdata_end;
    }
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
            &[("mac", "aa:bb:cc:01:02:03"), ("net", "wifi")],
        )
        .expect("wifi record");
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
}
