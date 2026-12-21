//! Allocation-free DNS-SD / Thread 1.3 SRP TXT record encoder (`OD-137`).
//!
//! Encodes compact `_opendisplay._tcp.local.` / `_opendisplay._udp.local.`
//! TXT entries (`mac`, `tls`, `fw`, `id`, `w`, `h`, `cs`, `proto`, `pipe`, `batt`)
//! in standard RFC 1035 length-prefixed character-string format (Protocol SECTION 9).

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

fn format_u16(mut n: u16, buf: &mut [u8; 5]) -> &[u8] {
    if n == 0 {
        buf[4] = b'0';
        return &buf[4..5];
    }
    let mut i = 5usize;
    while n > 0 {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    &buf[i..5]
}

/// Encodes `meta` into `out` as RFC 1035 DNS-SD TXT strings (`<len>k=v...`).
pub fn encode_dns_sd_txt(
    meta: &SrpTxtMetadata<'_>,
    out: &mut [u8],
) -> Result<usize, TxtEncodeError> {
    let mut pos = 0usize;
    let mut num = [0u8; 5];

    if !meta.mac.is_empty() {
        push_txt_kv(out, &mut pos, b"mac", meta.mac.as_bytes())?;
    }
    push_txt_kv(out, &mut pos, b"tls", if meta.tls { b"1" } else { b"0" })?;
    if !meta.fw.is_empty() {
        push_txt_kv(out, &mut pos, b"fw", meta.fw.as_bytes())?;
    }
    if !meta.id.is_empty() {
        push_txt_kv(out, &mut pos, b"id", meta.id.as_bytes())?;
    }
    push_txt_kv(out, &mut pos, b"w", format_u16(meta.width, &mut num))?;
    push_txt_kv(out, &mut pos, b"h", format_u16(meta.height, &mut num))?;
    push_txt_kv(
        out,
        &mut pos,
        b"cs",
        format_u16(u16::from(meta.color_scheme), &mut num),
    )?;
    push_txt_kv(
        out,
        &mut pos,
        b"proto",
        format_u16(u16::from(meta.proto_version), &mut num),
    )?;
    push_txt_kv(
        out,
        &mut pos,
        b"pipe",
        if meta.supports_pipe { b"1" } else { b"0" },
    )?;
    if let Some(mv) = meta.battery_mv {
        push_txt_kv(out, &mut pos, b"batt", format_u16(mv, &mut num))?;
    }
    Ok(pos)
}
