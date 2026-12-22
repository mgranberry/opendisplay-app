//! Allocation-free RFC 6762 / DNS-SD mDNS responder packet encoder for Wi-Fi
//! (`_opendisplay._tcp.local.` / `_opendisplay._udp.local.`), reusing
//! [`crate::discovery::encode_dns_sd_txt`] as the single source of truth for
//! SECTION 9 TXT records (`OD-158`).

use crate::discovery::{encode_dns_sd_txt, SrpTxtMetadata, TxtEncodeError};

/// Standard mDNS IPv4 multicast group (`224.0.0.251`) and UDP port (`5353`).
pub const MDNS_MULTICAST_V4: [u8; 4] = [224, 0, 0, 251];
pub const MDNS_PORT: u16 = 5353;

const DNS_TYPE_A: u16 = 1;
const DNS_TYPE_PTR: u16 = 12;
const DNS_TYPE_TXT: u16 = 16;
const DNS_TYPE_SRV: u16 = 33;
const DNS_CLASS_IN: u16 = 1;
const DNS_CLASS_IN_CACHE_FLUSH: u16 = 0x8001;
const DNS_FLAGS_RESPONSE_AA: u16 = 0x8400;

fn push_bytes(out: &mut [u8], pos: &mut usize, bytes: &[u8]) -> Result<(), TxtEncodeError> {
    let end = pos
        .checked_add(bytes.len())
        .ok_or(TxtEncodeError::BufferTooSmall)?;
    if end > out.len() {
        return Err(TxtEncodeError::BufferTooSmall);
    }
    out[*pos..end].copy_from_slice(bytes);
    *pos = end;
    Ok(())
}

fn push_u16_be(out: &mut [u8], pos: &mut usize, v: u16) -> Result<(), TxtEncodeError> {
    push_bytes(out, pos, &v.to_be_bytes())
}

fn push_u32_be(out: &mut [u8], pos: &mut usize, v: u32) -> Result<(), TxtEncodeError> {
    push_bytes(out, pos, &v.to_be_bytes())
}

fn push_label(out: &mut [u8], pos: &mut usize, label: &[u8]) -> Result<(), TxtEncodeError> {
    if label.is_empty() || label.len() > 63 {
        return Err(TxtEncodeError::EntryTooLong);
    }
    push_bytes(out, pos, &[label.len() as u8])?;
    push_bytes(out, pos, label)
}

fn push_name(out: &mut [u8], pos: &mut usize, labels: &[&[u8]]) -> Result<(), TxtEncodeError> {
    for label in labels {
        push_label(out, pos, label)?;
    }
    push_bytes(out, pos, &[0])
}

/// Encode one unsolicited/response mDNS DNS-SD packet announcing
/// `<instance>._opendisplay._tcp.local.` (PTR, SRV, TXT, A) with TTL `ttl_secs`.
///
/// Uses [`encode_dns_sd_txt`] directly so Wi-Fi mDNS TXT records are byte-for-byte
/// identical to Thread SRP TXT records.
#[allow(clippy::too_many_arguments)]
pub fn encode_mdns_service_announcement(
    host_label: &str,
    instance_label: &str,
    service_proto: &str,
    ipv4: [u8; 4],
    port: u16,
    ttl_secs: u32,
    meta: &SrpTxtMetadata<'_>,
    out: &mut [u8],
) -> Result<usize, TxtEncodeError> {
    let mut txt_buf = [0u8; 256];
    let txt_len = encode_dns_sd_txt(meta, &mut txt_buf)?;

    let mut pos = 0usize;
    // 12-byte DNS header: ID=0, QR=1 AA=1, QDCOUNT=0, ANCOUNT=4, NSCOUNT=0, ARCOUNT=0
    push_u16_be(out, &mut pos, 0)?;
    push_u16_be(out, &mut pos, DNS_FLAGS_RESPONSE_AA)?;
    push_u16_be(out, &mut pos, 0)?;
    push_u16_be(out, &mut pos, 4)?;
    push_u16_be(out, &mut pos, 0)?;
    push_u16_be(out, &mut pos, 0)?;

    let svc = [
        b"_opendisplay".as_slice(),
        service_proto.as_bytes(),
        b"local",
    ];
    let inst = [
        instance_label.as_bytes(),
        b"_opendisplay",
        service_proto.as_bytes(),
        b"local",
    ];
    let host = [host_label.as_bytes(), b"local"];

    // 1. PTR: _opendisplay._tcp.local -> <instance>._opendisplay._tcp.local
    push_name(out, &mut pos, &svc)?;
    push_u16_be(out, &mut pos, DNS_TYPE_PTR)?;
    push_u16_be(out, &mut pos, DNS_CLASS_IN)?;
    push_u32_be(out, &mut pos, ttl_secs)?;
    let rdl_pos = pos;
    push_u16_be(out, &mut pos, 0)?;
    let rdata_start = pos;
    push_name(out, &mut pos, &inst)?;
    let rdata_len = (pos - rdata_start) as u16;
    out[rdl_pos..rdl_pos + 2].copy_from_slice(&rdata_len.to_be_bytes());

    // 2. SRV: <instance>._opendisplay._tcp.local -> priority=0 weight=0 port host.local
    push_name(out, &mut pos, &inst)?;
    push_u16_be(out, &mut pos, DNS_TYPE_SRV)?;
    push_u16_be(out, &mut pos, DNS_CLASS_IN_CACHE_FLUSH)?;
    push_u32_be(out, &mut pos, ttl_secs)?;
    let rdl_pos = pos;
    push_u16_be(out, &mut pos, 0)?;
    let rdata_start = pos;
    push_u16_be(out, &mut pos, 0)?; // priority
    push_u16_be(out, &mut pos, 0)?; // weight
    push_u16_be(out, &mut pos, port)?;
    push_name(out, &mut pos, &host)?;
    let rdata_len = (pos - rdata_start) as u16;
    out[rdl_pos..rdl_pos + 2].copy_from_slice(&rdata_len.to_be_bytes());

    // 3. TXT: <instance>._opendisplay._tcp.local -> RFC 1035 TXT bytes
    push_name(out, &mut pos, &inst)?;
    push_u16_be(out, &mut pos, DNS_TYPE_TXT)?;
    push_u16_be(out, &mut pos, DNS_CLASS_IN_CACHE_FLUSH)?;
    push_u32_be(out, &mut pos, ttl_secs)?;
    push_u16_be(out, &mut pos, txt_len as u16)?;
    push_bytes(out, &mut pos, &txt_buf[..txt_len])?;

    // 4. A: <host>.local -> IPv4
    push_name(out, &mut pos, &host)?;
    push_u16_be(out, &mut pos, DNS_TYPE_A)?;
    push_u16_be(out, &mut pos, DNS_CLASS_IN_CACHE_FLUSH)?;
    push_u32_be(out, &mut pos, ttl_secs)?;
    push_u16_be(out, &mut pos, 4)?;
    push_bytes(out, &mut pos, &ipv4)?;

    Ok(pos)
}

/// Returns `true` if `packet` is a DNS query (`QR == 0`, `QDCOUNT > 0`) that
/// mentions `_opendisplay` or `host_label` (case-insensitive ASCII).
pub fn is_relevant_mdns_query(packet: &[u8], host_label: &str) -> bool {
    if packet.len() < 12 {
        return false;
    }
    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    let qdcount = u16::from_be_bytes([packet[4], packet[5]]);
    if (flags & 0x8000) != 0 || qdcount == 0 {
        return false;
    }
    contains_ascii_ci(&packet[12..], b"_opendisplay")
        || contains_ascii_ci(&packet[12..], host_label.as_bytes())
}

fn contains_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_valid_mdns_announcement_with_msd_txt() {
        let meta = SrpTxtMetadata {
            mac: "16:63:93:f6:8f:a5",
            tls: false,
            fw: "3.0",
            id: "OD-F68FA5",
            width: 800,
            height: 480,
            color_scheme: 0,
            proto_version: 3,
            supports_pipe: true,
            msd: Some([0x11; 14]),
            battery_mv: None,
            net: None,
        };
        let mut out = [0u8; 512];
        let n = encode_mdns_service_announcement(
            "od-f68fa5",
            "OD-F68FA5",
            "_tcp",
            [192, 168, 88, 99],
            2446,
            120,
            &meta,
            &mut out,
        )
        .expect("encode mdns");
        assert!(n > 100 && n < out.len());
        // QR=1, AA=1, ANCOUNT=4
        assert_eq!(&out[2..4], &DNS_FLAGS_RESPONSE_AA.to_be_bytes());
        assert_eq!(&out[6..8], &4u16.to_be_bytes());
        // Ends with the 4-byte IPv4 A record.
        assert_eq!(&out[n - 4..n], &[192, 168, 88, 99]);
        // Contains msd= and mac= from encode_dns_sd_txt.
        assert!(contains_ascii_ci(&out[..n], b"mac=16:63:93:f6:8f:a5"));
        assert!(contains_ascii_ci(
            &out[..n],
            b"msd=1111111111111111111111111111"
        ));
    }

    #[test]
    fn detects_relevant_mdns_queries_and_ignores_responses() {
        let mut pkt = [0u8; 40];
        pkt[5] = 1; // QDCOUNT = 1, QR = 0
        pkt[12] = 12;
        pkt[13..25].copy_from_slice(b"_OpenDisplay");
        assert!(is_relevant_mdns_query(&pkt, "od-f68fa5"));
        // Response (QR = 1) must be ignored.
        pkt[2] = 0x84;
        assert!(!is_relevant_mdns_query(&pkt, "od-f68fa5"));
    }
}
