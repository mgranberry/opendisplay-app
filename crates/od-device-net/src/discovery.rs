//! Allocation-free DNS-SD / Thread 1.3 SRP / Wi-Fi mDNS TXT record SSOT (`OD-137`).
//!
//! Produces the canonical SECTION 9 `_opendisplay._tcp.local.` / `_opendisplay._udp.local.`
//! TXT entries (`mac`, `tls`, `fw`, `pv`, `cm`, `msd`, `id`, `w`, `h`, `cs`, `pipe`, `batt`)
//! both as structured `(&str, &[u8])` pairs (for `openthread::SrpService`) and as RFC 1035
//! length-prefixed character-string wire bytes (for mDNS responders).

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
        }
    }

    /// Populate `out` with the canonical `(&str, &[u8])` TXT pairs and return the used count.
    pub fn entries<'b>(&'b self, out: &mut [(&'static str, &'b [u8]); 11]) -> usize {
        let mut n = 0usize;
        let mut push = |k: &'static str, v: &'b [u8]| {
            out[n] = (k, v);
            n += 1;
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
        n
    }
}

/// Encodes `meta` into `out` as RFC 1035 DNS-SD TXT strings (`<len>k=v...`).
pub fn encode_dns_sd_txt(
    meta: &SrpTxtMetadata<'_>,
    out: &mut [u8],
) -> Result<usize, TxtEncodeError> {
    let formatted = FormattedTxt::from_metadata(meta);
    let mut pairs = [("", &[][..]); 11];
    let count = formatted.entries(&mut pairs);
    let mut pos = 0usize;
    for &(k, v) in &pairs[..count] {
        push_txt_kv(out, &mut pos, k.as_bytes(), v)?;
    }
    Ok(pos)
}
