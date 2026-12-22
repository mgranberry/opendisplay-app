//! Allocation-free DNS-SD / Thread 1.3 SRP / Wi-Fi mDNS TXT record SSOT (`OD-137`).
//!
//! Produces the canonical SECTION 9 `_opendisplay._tcp.local.` / `_opendisplay._udp.local.`
//! TXT entries (`mac`, `tls`, `fw`, `pv`, `cm`, `msd`, `id`, `w`, `h`, `cs`, `pipe`, `batt`)
//! both as structured `(&str, &[u8])` pairs (for `openthread::SrpService`) and as RFC 1035
//! length-prefixed character-string wire bytes (for mDNS responders).

use od_device::control::FW_VERSION_STR;
use od_device::DisplayConfiguration;
use od_proto::generated::wire_constants as wire;

/// Standard OpenDisplay-over-IP TCP & UDP port (`_opendisplay._tcp` / `_opendisplay._udp`).
pub const OPENDISPLAY_TCP_PORT: u16 = 2446;

/// Periodic SRP / mDNS TXT refresh cadence (4 min) so Home Assistant's 10-minute
/// `MDNS_FRESHNESS_WINDOW` stays fresh and receives updated `msd=` telemetry.
pub const DISCOVERY_REFRESH_SECS: u64 = 240;

/// Minimum interval between event-driven SRP / mDNS `msd=` republishes (2 s).
pub const DISCOVERY_MIN_REPUBLISH_MS: u64 = 2_000;

/// Optional DNS-SD / Thread SRP TXT `net=` link-class hint (`OD-183`).
///
/// Per RFC 6763 Section 6.4/6.5, upstream OpenDisplay / Home Assistant clients
/// ignore unknown TXT keys, while OpenDisplay Studio uses `net=wifi` vs
/// `net=thread` to rank reachable routes (`Wi-Fi LAN > strong BLE > Thread LAN > weak BLE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetLinkKind {
    Wifi,
    Thread,
}

impl NetLinkKind {
    pub const fn as_txt_value(self) -> &'static [u8] {
        match self {
            Self::Wifi => b"wifi",
            Self::Thread => b"thread",
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Wifi => "wifi",
            Self::Thread => "thread",
        }
    }
}

/// Maximum number of canonical TXT key/value pairs emitted by [`FormattedTxt::entries`].
pub const MAX_TXT_ENTRIES: usize = 12;

/// Pre-formatted canonical network discovery identity derived from the device's
/// 6-byte advertised BLE MAC (`aa:bb:cc:dd:ee:ff` → host `od-ddeeff`, instance `OD-DDEEFF`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetDeviceIdentity {
    mac: [u8; 17],
    host: [u8; 9],
    instance: [u8; 9],
}

impl NetDeviceIdentity {
    /// Builds canonical MAC, hostname, and DNS-SD instance strings from the
    /// 6-byte advertised MAC in network (big-endian display) order.
    pub const fn from_mac(mac_be: [u8; 6]) -> Self {
        const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";
        const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

        let mac = [
            HEX_LOWER[(mac_be[0] >> 4) as usize],
            HEX_LOWER[(mac_be[0] & 0x0f) as usize],
            b':',
            HEX_LOWER[(mac_be[1] >> 4) as usize],
            HEX_LOWER[(mac_be[1] & 0x0f) as usize],
            b':',
            HEX_LOWER[(mac_be[2] >> 4) as usize],
            HEX_LOWER[(mac_be[2] & 0x0f) as usize],
            b':',
            HEX_LOWER[(mac_be[3] >> 4) as usize],
            HEX_LOWER[(mac_be[3] & 0x0f) as usize],
            b':',
            HEX_LOWER[(mac_be[4] >> 4) as usize],
            HEX_LOWER[(mac_be[4] & 0x0f) as usize],
            b':',
            HEX_LOWER[(mac_be[5] >> 4) as usize],
            HEX_LOWER[(mac_be[5] & 0x0f) as usize],
        ];
        let host = [
            b'o',
            b'd',
            b'-',
            HEX_LOWER[(mac_be[3] >> 4) as usize],
            HEX_LOWER[(mac_be[3] & 0x0f) as usize],
            HEX_LOWER[(mac_be[4] >> 4) as usize],
            HEX_LOWER[(mac_be[4] & 0x0f) as usize],
            HEX_LOWER[(mac_be[5] >> 4) as usize],
            HEX_LOWER[(mac_be[5] & 0x0f) as usize],
        ];
        let instance = [
            b'O',
            b'D',
            b'-',
            HEX_UPPER[(mac_be[3] >> 4) as usize],
            HEX_UPPER[(mac_be[3] & 0x0f) as usize],
            HEX_UPPER[(mac_be[4] >> 4) as usize],
            HEX_UPPER[(mac_be[4] & 0x0f) as usize],
            HEX_UPPER[(mac_be[5] >> 4) as usize],
            HEX_UPPER[(mac_be[5] & 0x0f) as usize],
        ];
        Self {
            mac,
            host,
            instance,
        }
    }

    /// Builds canonical MAC, hostname, and DNS-SD instance strings from a
    /// 6-byte little-endian BLE static-random address (`[a0..a5]` -> `a5:a4:a3:a2:a1:a0`).
    pub const fn from_ble_random_address_le(addr_le: [u8; 6]) -> Self {
        Self::from_mac([
            addr_le[5], addr_le[4], addr_le[3], addr_le[2], addr_le[1], addr_le[0],
        ])
    }

    pub fn mac(&self) -> &str {
        core::str::from_utf8(&self.mac).unwrap_or("")
    }

    pub fn host(&self) -> &str {
        core::str::from_utf8(&self.host).unwrap_or("")
    }

    pub fn instance(&self) -> &str {
        core::str::from_utf8(&self.instance).unwrap_or("")
    }

    /// Constructs the canonical SECTION 9 [`SrpTxtMetadata`] shared by Thread SRP
    /// and Wi-Fi mDNS announcements.
    pub fn txt_metadata<'a>(
        &'a self,
        display: DisplayConfiguration,
        fw: &'a str,
        msd: Option<[u8; 14]>,
        battery_mv: Option<u16>,
    ) -> SrpTxtMetadata<'a> {
        SrpTxtMetadata {
            mac: self.mac(),
            tls: false,
            fw,
            id: self.instance(),
            width: display.width,
            height: display.height,
            color_scheme: display.color_scheme,
            proto_version: wire::OD_PROTOCOL_VERSION_MINOR as u8,
            supports_pipe: true,
            msd,
            battery_mv,
            net: None,
        }
    }

    /// Constructs [`SrpTxtMetadata`] using [`FW_VERSION_STR`] (`"3.0"`), matching
    /// `CMD_FIRMWARE_VERSION` and boot-screen metadata across all boards.
    pub fn canonical_txt_metadata(
        &self,
        display: DisplayConfiguration,
        msd: Option<[u8; 14]>,
    ) -> SrpTxtMetadata<'_> {
        self.txt_metadata(display, FW_VERSION_STR, msd, None)
    }

    /// Constructs canonical [`SrpTxtMetadata`] with an explicit `net=` link-class
    /// TXT hint (`net=wifi` or `net=thread`, `OD-183`).
    pub fn canonical_txt_metadata_for_net(
        &self,
        display: DisplayConfiguration,
        msd: Option<[u8; 14]>,
        net: NetLinkKind,
    ) -> SrpTxtMetadata<'_> {
        self.canonical_txt_metadata(display, msd).with_net(net)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SrpTxtMetadata<'a> {
    /// Advertised BLE MAC in lowercase colon-separated form (`aa:bb:cc:dd:ee:ff`),
    /// required by SECTION 9 (`ha-opendisplay` cross-transport identity anchor).
    pub mac: &'a str,
    pub tls: bool,
    pub fw: &'a str,
    pub id: &'a str,
    pub width: u16,
    pub height: u16,
    pub color_scheme: u8,
    pub proto_version: u8,
    pub supports_pipe: bool,
    /// Optional 14-byte BLE Manufacturer Specific Data telemetry (`msd=<28 hex>`).
    pub msd: Option<[u8; 14]>,
    pub battery_mv: Option<u16>,
    /// Optional `net=wifi` / `net=thread` DNS-SD/SRP TXT link-class hint (`OD-183`).
    pub net: Option<NetLinkKind>,
}

impl<'a> SrpTxtMetadata<'a> {
    /// Attaches an explicit `net=` link-class hint (`net=wifi` or `net=thread`).
    #[must_use]
    pub const fn with_net(mut self, net: NetLinkKind) -> Self {
        self.net = Some(net);
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxtEncodeError {
    EntryTooLong,
    BufferTooSmall,
}

fn push_txt_kv(
    out: &mut [u8],
    pos: &mut usize,
    key: &[u8],
    val: &[u8],
) -> Result<(), TxtEncodeError> {
    let entry_len = key
        .len()
        .checked_add(1)
        .and_then(|n| n.checked_add(val.len()))
        .ok_or(TxtEncodeError::EntryTooLong)?;
    if entry_len > 255 {
        return Err(TxtEncodeError::EntryTooLong);
    }
    let end = pos
        .checked_add(1)
        .and_then(|n| n.checked_add(entry_len))
        .ok_or(TxtEncodeError::BufferTooSmall)?;
    if end > out.len() {
        return Err(TxtEncodeError::BufferTooSmall);
    }
    out[*pos] = entry_len as u8;
    let mut cur = *pos + 1;
    out[cur..cur + key.len()].copy_from_slice(key);
    cur += key.len();
    out[cur] = b'=';
    cur += 1;
    out[cur..cur + val.len()].copy_from_slice(val);
    *pos = end;
    Ok(())
}

fn format_u16(mut n: u16, buf: &mut [u8; 5]) -> usize {
    if n == 0 {
        buf[4] = b'0';
        return 4;
    }
    let mut i = 5usize;
    while n > 0 {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    i
}

fn encode_hex_lower(src: &[u8; 14], out: &mut [u8; 28]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for (i, &b) in src.iter().enumerate() {
        out[i * 2] = HEX[usize::from(b >> 4)];
        out[i * 2 + 1] = HEX[usize::from(b & 0x0f)];
    }
}

/// Pre-formatted stack storage for iterating canonical DNS-SD/SRP TXT `(&str, &[u8])` pairs
/// without heap allocation.
pub struct FormattedTxt<'a> {
    mac: &'a str,
    tls: bool,
    fw: &'a str,
    id: &'a str,
    w_buf: [u8; 5],
    w_start: usize,
    h_buf: [u8; 5],
    h_start: usize,
    cs_buf: [u8; 5],
    cs_start: usize,
    pv_buf: [u8; 5],
    pv_start: usize,
    supports_pipe: bool,
    msd_buf: [u8; 28],
    has_msd: bool,
    batt_buf: [u8; 5],
    batt_start: Option<usize>,
    net: Option<NetLinkKind>,
}

impl<'a> FormattedTxt<'a> {
    pub fn from_metadata(meta: &SrpTxtMetadata<'a>) -> Self {
        let mut w_buf = [0u8; 5];
        let w_start = format_u16(meta.width, &mut w_buf);
        let mut h_buf = [0u8; 5];
        let h_start = format_u16(meta.height, &mut h_buf);
        let mut cs_buf = [0u8; 5];
        let cs_start = format_u16(u16::from(meta.color_scheme), &mut cs_buf);
        let mut pv_buf = [0u8; 5];
        let pv_start = format_u16(u16::from(meta.proto_version), &mut pv_buf);
        let mut msd_buf = [0u8; 28];
        let has_msd = if let Some(msd) = meta.msd {
            encode_hex_lower(&msd, &mut msd_buf);
            true
        } else {
            false
        };
        let mut batt_buf = [0u8; 5];
        let batt_start = meta.battery_mv.map(|mv| format_u16(mv, &mut batt_buf));
        Self {
            mac: meta.mac,
            tls: meta.tls,
            fw: meta.fw,
            id: meta.id,
            w_buf,
            w_start,
            h_buf,
            h_start,
            cs_buf,
            cs_start,
            pv_buf,
            pv_start,
            supports_pipe: meta.supports_pipe,
            msd_buf,
            has_msd,
            batt_buf,
            batt_start,
            net: meta.net,
        }
    }

    /// Populate `out` with the canonical `(&str, &[u8])` TXT pairs and return the used count.
    ///
    /// Pass a slice of length [`MAX_TXT_ENTRIES`] (12) to guarantee room for all
    /// optional fields (`msd`, `batt`, and `net`). Shorter slices (e.g., 11 when
    /// `batt` is omitted) are also accepted without panicking.
    pub fn entries<'b>(&'b self, out: &mut [(&'static str, &'b [u8])]) -> usize {
        let mut n = 0usize;
        let mut push = |k: &'static str, v: &'b [u8]| {
            if n < out.len() {
                out[n] = (k, v);
                n += 1;
            }
        };
        if !self.mac.is_empty() {
            push("mac", self.mac.as_bytes());
        }
        push("tls", if self.tls { b"1" } else { b"0" });
        if !self.fw.is_empty() {
            push("fw", self.fw.as_bytes());
        }
        push("pv", &self.pv_buf[self.pv_start..]);
        if self.has_msd {
            push("msd", &self.msd_buf);
        }
        if !self.id.is_empty() {
            push("id", self.id.as_bytes());
        }
        push("w", &self.w_buf[self.w_start..]);
        push("h", &self.h_buf[self.h_start..]);
        push("cs", &self.cs_buf[self.cs_start..]);
        push("pipe", if self.supports_pipe { b"1" } else { b"0" });
        if let Some(start) = self.batt_start {
            push("batt", &self.batt_buf[start..]);
        }
        if let Some(net) = self.net {
            push("net", net.as_txt_value());
        }
        n
    }
}

/// Encodes `meta` into `out` as RFC 1035 DNS-SD TXT strings (`<len>k=v...`).
pub fn encode_dns_sd_txt(
    meta: &SrpTxtMetadata<'_>,
    out: &mut [u8],
) -> Result<usize, TxtEncodeError> {
    let formatted = FormattedTxt::from_metadata(meta);
    let mut pairs = [("", &[][..]); MAX_TXT_ENTRIES];
    let count = formatted.entries(&mut pairs);
    let mut pos = 0usize;
    for &(k, v) in &pairs[..count] {
        push_txt_kv(out, &mut pos, k.as_bytes(), v)?;
    }
    Ok(pos)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn net_device_identity_formats_mac_host_instance_and_txt() {
        let id = NetDeviceIdentity::from_mac([0x16, 0x63, 0x93, 0xf6, 0x8f, 0xa5]);
        assert_eq!(id.mac(), "16:63:93:f6:8f:a5");
        assert_eq!(id.host(), "od-f68fa5");
        assert_eq!(id.instance(), "OD-F68FA5");

        let disp = DisplayConfiguration {
            width: 800,
            height: 480,
            color_scheme: 0,
            supports_partial: true,
        };
        let meta = id.txt_metadata(disp, "3.0", None, Some(3950));
        assert_eq!(meta.mac, "16:63:93:f6:8f:a5");
        assert_eq!(meta.id, "OD-F68FA5");
        assert_eq!(meta.width, 800);
        assert_eq!(meta.height, 480);
        assert_eq!(meta.battery_mv, Some(3950));
        assert_eq!(meta.net, None);
    }

    #[test]
    fn txt_metadata_encodes_optional_net_link_kind() {
        let id = NetDeviceIdentity::from_mac([0x16, 0x63, 0x93, 0xf6, 0x8f, 0xa5]);
        let disp = DisplayConfiguration {
            width: 800,
            height: 480,
            color_scheme: 0,
            supports_partial: true,
        };
        let thread_meta =
            id.canonical_txt_metadata_for_net(disp, Some([0xAB; 14]), NetLinkKind::Thread);
        let mut out = [0u8; 256];
        let n = encode_dns_sd_txt(&thread_meta, &mut out).expect("encode thread txt");
        assert!(out[..n].windows(10).any(|w| w == b"net=thread"));

        let wifi_meta = id
            .txt_metadata(disp, "3.0", Some([0xCD; 14]), Some(4010))
            .with_net(NetLinkKind::Wifi);
        let formatted = FormattedTxt::from_metadata(&wifi_meta);
        let mut pairs = [("", &[][..]); MAX_TXT_ENTRIES];
        let count = formatted.entries(&mut pairs);
        assert_eq!(count, MAX_TXT_ENTRIES);
        assert_eq!(pairs[count - 1], ("net", &b"wifi"[..]));
    }
}
