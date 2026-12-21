//! Allocation-free, zero-float op-art demoscene boot screen renderer for any [`DisplaySink`].
//!
//! Streams scanline-by-scanline into a tiny stack row buffer (zero heap, zero per-pixel
//! divisions) and combines four classic optical illusions tuned for e-paper — looking sharp
//! both during full-refresh flashes (including Spectra 6 color sweeps) and at rest:
//! - **Exact-Euclidean Moiré interference super-waves** across the full canvas (incremental
//!   integer `RingStepper` with zero per-pixel square roots or divisions)
//! - **Vasarely 3D bulging checkerboard sphere** that pops concave↔convex during full-refresh
//!   flashes and rolls smoothly across non-blinking partial frames
//! - **Café Wall tilted-mortar trim** along the top `OPENDISPLAY` banner and bottom wave ticker
//! - **Ouchi static floating-disk medallion** tucked inside the floating drop-shadow pairing
//!   card so the display still subtly shimmers after the MCU goes to sleep
//!
//! Supports native color packing for `Mono`, `Bwr`, `Bwy`, `Bwry`, `Bwgbry` (Spectra 6),
//! `SevenColor`, `Gray4`, and `Gray16`. On 1bpp displays with `supports_partial == true` and
//! `animate_frames > 0`, Frame 0 flashes the full-bleed op-art canvas + giant centered 3D
//! sphere, then non-blinking 2-plane partial frames roll the sphere aside, sweep the Moiré
//! waves, and materialize the floating drop-shadow OpenDisplay pairing card.

use core::fmt::Write as _;
use core::future::{poll_fn, Future};
use core::pin::pin;
use core::task::Poll;
use od_proto::generated::wire_constants as wire;
use qrcodegen_no_heap::{QrCode, QrCodeEcc, Version};

use crate::{DisplayConfiguration, DisplaySink, PartialRect, RefreshMode};

/// Maximum QR version supported on the boot screen (Version 6 = 41×41 modules,
/// holds up to 106 bytes at ECC M — covers both 58-byte `/l/` and 83-byte `f=1` URLs).
const MAX_QR_VERSION: Version = Version::new(6);
const QR_BUF_LEN: usize = MAX_QR_VERSION.buffer_len();
const QR_MAX_SIZE: usize = 41;
const QR_PACKED_BYTES: usize = (QR_MAX_SIZE * QR_MAX_SIZE).div_ceil(8);

/// Base64url alphabet (RFC 4648 §5, no padding) for `/l/` boot QR payloads.
const B64URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Encodes the 23-byte normal boot QR payload into `https://opendisplay.org/l/?<31-char-b64url>`
/// (`SECURITY_V2.md` §7.8.1: `tag_type(2 BE) || device_id24(3) || key(16) || manufacturer_id(2 BE)`).
pub fn format_boot_qr_url(
    mac: [u8; 6],
    tag_type: u16,
    manufacturer_id: u16,
    boot_key: Option<[u8; 16]>,
    out: &mut [u8; 96],
) -> &str {
    let mut raw = [0u8; 23];
    raw[0..2].copy_from_slice(&tag_type.to_be_bytes());
    raw[2..5].copy_from_slice(&mac[3..6]);
    if let Some(key) = boot_key {
        raw[5..21].copy_from_slice(&key);
    }
    raw[21..23].copy_from_slice(&manufacturer_id.to_be_bytes());

    let prefix = b"https://opendisplay.org/l/?";
    let mut pos = prefix.len();
    out[..pos].copy_from_slice(prefix);

    let mut i = 0usize;
    while i < raw.len() {
        let b0 = raw[i];
        let b1 = if i + 1 < raw.len() { raw[i + 1] } else { 0 };
        let b2 = if i + 2 < raw.len() { raw[i + 2] } else { 0 };
        out[pos] = B64URL[usize::from(b0 >> 2)];
        out[pos + 1] = B64URL[usize::from(((b0 & 0x03) << 4) | (b1 >> 4))];
        pos += 2;
        if i + 1 < raw.len() {
            out[pos] = B64URL[usize::from(((b1 & 0x0F) << 2) | (b2 >> 6))];
            pos += 1;
        }
        if i + 2 < raw.len() {
            out[pos] = B64URL[usize::from(b2 & 0x3F)];
            pos += 1;
        }
        i += 3;
    }
    core::str::from_utf8(&out[..pos]).unwrap_or("")
}

/// Formats the normative `SECURITY_V2.md` §7.8.1 format-1 setup/reset URL:
/// `https://opendisplay.org/l/?f=1&k=<1|2>&i=<6HEX>&t=<target>&v=<fw>[&b=...][&d=...][&p=...]`.
#[allow(clippy::too_many_arguments)]
pub fn format_setup_qr_url<'a>(
    kind: u8,
    mac: [u8; 6],
    fw_target: u8,
    fw_version: &str,
    board_idx: u16,
    display_idx: u16,
    power_idx: u16,
    out: &'a mut [u8; 96],
) -> &'a str {
    let mut lb = LineBuf::<96>::new();
    let _ = write!(
        lb,
        "https://opendisplay.org/l/?f=1&k={}&i={:02X}{:02X}{:02X}",
        kind, mac[3], mac[4], mac[5]
    );
    if (1..=99).contains(&fw_target) {
        let _ = write!(lb, "&t={fw_target}");
    }
    let _ = write!(lb, "&v={fw_version}");
    if (1..=9999).contains(&board_idx) {
        let _ = write!(lb, "&b={board_idx}");
    }
    if (1..=9999).contains(&display_idx) {
        let _ = write!(lb, "&d={display_idx}");
    }
    if (1..=9999).contains(&power_idx) {
        let _ = write!(lb, "&p={power_idx}");
    }
    let len = lb.len;
    out[..len].copy_from_slice(&lb.buf[..len]);
    core::str::from_utf8(&out[..len]).unwrap_or("")
}

/// Formats the canonical stock OpenDisplay BLE advertised name `OD<6HEX>` from the last
/// 3 bytes of `mac` (e.g. `"ODF68FA5"`), matching `opendisplay.org/l/` Web Bluetooth
/// `namePrefix` filters.
pub fn format_default_ble_name(mac: [u8; 6], out: &mut [u8; 8]) -> &str {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    out[0] = b'O';
    out[1] = b'D';
    for (i, &b) in mac[3..6].iter().enumerate() {
        out[2 + i * 2] = HEX[usize::from(b >> 4)];
        out[3 + i * 2] = HEX[usize::from(b & 0x0F)];
    }
    core::str::from_utf8(out).unwrap_or("OD000000")
}

/// Formats a 16-byte device key as 32 uppercase hex characters for serial logging.
pub fn format_boot_key_hex<'a>(key: &[u8; 16], out: &'a mut [u8; 32]) -> &'a str {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for (i, &b) in key.iter().enumerate() {
        out[i * 2] = HEX[usize::from(b >> 4)];
        out[i * 2 + 1] = HEX[usize::from(b & 0x0F)];
    }
    core::str::from_utf8(out).unwrap_or("")
}

/// Compact packed bit-matrix for a generated QR code (up to Version 6, 41×41 modules).
struct BootQrMatrix {
    size: u8,
    bits: [u8; QR_PACKED_BYTES],
}

impl BootQrMatrix {
    fn encode(url: &str) -> Option<Self> {
        let mut temp = [0u8; QR_BUF_LEN];
        let mut out = [0u8; QR_BUF_LEN];
        let qr = QrCode::encode_text(
            url,
            &mut temp,
            &mut out,
            QrCodeEcc::Medium,
            Version::MIN,
            MAX_QR_VERSION,
            None,
            true,
        )
        .ok()?;
        let sz = qr.size();
        if sz <= 0 || (sz as usize) > QR_MAX_SIZE {
            return None;
        }
        let mut bits = [0u8; QR_PACKED_BYTES];
        for y in 0..sz {
            for x in 0..sz {
                if qr.get_module(x, y) {
                    let idx = (y as usize) * (sz as usize) + (x as usize);
                    bits[idx >> 3] |= 1u8 << (idx & 7);
                }
            }
        }
        Some(Self {
            size: sz as u8,
            bits,
        })
    }

    #[inline]
    fn is_dark(&self, x: u8, y: u8) -> bool {
        let idx = usize::from(y) * usize::from(self.size) + usize::from(x);
        (self.bits[idx >> 3] & (1u8 << (idx & 7))) != 0
    }
}

/// Maximum supported panel width in pixels for the scanline renderer.
const MAX_WIDTH: usize = 1024;
/// Maximum supported packed row buffer in bytes (up to 1024 px at 4bpp or 4096 px at 1bpp).
const MAX_ROW_BYTES: usize = 512;

/// Device identity and telemetry rendered on the boot screen.
#[derive(Clone, Copy, Debug)]
pub struct BootScreenInfo<'a> {
    pub name: &'a str,
    /// 6-byte BLE MAC address in display order (`mac[0]:mac[1]:...:mac[5]`).
    pub mac: [u8; 6],
    pub board: &'a str,
    pub target: &'a str,
    pub fw_version: &'a str,
    pub battery_mv: u16,
    pub temperature_half_c: i16,
    pub usb_powered: bool,
    pub charging: bool,
    /// Number of non-blinking partial animation frames after the initial full frame.
    /// Ignored on panels without `supports_partial` or non-mono color schemes.
    pub animate_frames: u8,
    /// Optional 16-byte device key to expose on the boot screen and inside the `/l/` QR code
    /// (populated when `SecurityConfig` `0x27` has `encryption_enabled` and `SHOW_KEY_ON_SCREEN`).
    pub boot_key: Option<[u8; 16]>,
    /// Legacy tag type encoded into the 23-byte `/l/` QR payload (0 if unset).
    pub tag_type: u16,
    /// Manufacturer ID encoded into the 23-byte `/l/` QR payload (0 if unset).
    pub manufacturer_id: u16,
}

/// Semantic pixel color emitted by the scanline renderer before scheme-specific packing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Color {
    White = 0,
    Black = 1,
    Red = 2,
    Yellow = 3,
    Blue = 4,
    Green = 5,
    Gray = 6,
}

/// Color capability tier used to pick the most vivid op-art palette for the panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PaletteTier {
    Mono,
    Bwr,
    Bwy,
    Bwry,
    Spectra6,
}

impl PaletteTier {
    const fn from_scheme(scheme: Option<wire::ColorScheme>) -> Self {
        match scheme {
            Some(wire::ColorScheme::Bwr) => Self::Bwr,
            Some(wire::ColorScheme::Bwy) => Self::Bwy,
            Some(wire::ColorScheme::Bwry) => Self::Bwry,
            Some(wire::ColorScheme::Bwgbry | wire::ColorScheme::SevenColor) => Self::Spectra6,
            _ => Self::Mono,
        }
    }
}

/// Fixed-capacity stack string buffer (`no_std`, zero heap).
struct LineBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> LineBuf<N> {
    const fn new() -> Self {
        Self {
            buf: [0u8; N],
            len: 0,
        }
    }

    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

impl<const N: usize> core::fmt::Write for LineBuf<N> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let bytes = s.as_bytes();
        let take = bytes.len().min(N.saturating_sub(self.len));
        self.buf[self.len..self.len + take].copy_from_slice(&bytes[..take]);
        self.len += take;
        Ok(())
    }
}

/// 64-entry full integer sine table (`sin(i * 2π / 64) * 64`, range `-64..=64`).
const SIN64: [i8; 64] = [
    0, 6, 12, 19, 24, 30, 36, 41, 45, 49, 53, 56, 59, 61, 63, 64, 64, 64, 63, 61, 59, 56, 53, 49,
    45, 41, 36, 30, 24, 19, 12, 6, 0, -6, -12, -19, -24, -30, -36, -41, -45, -49, -53, -56, -59,
    -61, -63, -64, -64, -64, -63, -61, -59, -56, -53, -49, -45, -41, -36, -30, -24, -19, -12, -6,
];

/// 64-entry Vasarely 3D globe radial warp LUT (Q8 fixed-point, `t = idx / 63`).
///
/// Maps normalized sphere radius `0..=1` to a radial coordinate multiplier (`192..=448`):
/// `< 256` magnifies center checkerboard tiles so they bulge toward the viewer, while
/// `> 256` compresses limb tiles smoothly around the spherical curvature.
const SPHERE_WARP: [u16; 64] = [
    192, 192, 192, 192, 192, 192, 193, 193, 193, 194, 194, 194, 195, 195, 196, 196, 197, 198, 198,
    199, 200, 201, 202, 203, 204, 205, 206, 207, 208, 210, 211, 212, 214, 216, 217, 219, 221, 223,
    225, 227, 229, 232, 234, 237, 240, 243, 246, 250, 253, 257, 262, 266, 271, 276, 282, 289, 296,
    304, 313, 324, 337, 354, 378, 448,
];

/// 4×4 Bayer ordered dithering threshold matrix (`0..16`).
const BAYER4: [[u8; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];

/// Compact 5×7 ASCII bitmap font (`0x20..=0x7E`, column-major, bit 0 = top row).
#[rustfmt::skip]
const FONT5X7: [[u8; 5]; 95] = [
    [0x00, 0x00, 0x00, 0x00, 0x00], // ' '
    [0x00, 0x00, 0x5F, 0x00, 0x00], // '!'
    [0x00, 0x07, 0x00, 0x07, 0x00], // '"'
    [0x14, 0x7F, 0x14, 0x7F, 0x14], // '#'
    [0x24, 0x2A, 0x7F, 0x2A, 0x12], // '$'
    [0x23, 0x13, 0x08, 0x64, 0x62], // '%'
    [0x36, 0x49, 0x55, 0x22, 0x50], // '&'
    [0x00, 0x05, 0x03, 0x00, 0x00], // '''
    [0x00, 0x1C, 0x22, 0x41, 0x00], // '('
    [0x00, 0x41, 0x22, 0x1C, 0x00], // ')'
    [0x14, 0x08, 0x3E, 0x08, 0x14], // '*'
    [0x08, 0x08, 0x3E, 0x08, 0x08], // '+'
    [0x00, 0x50, 0x30, 0x00, 0x00], // ','
    [0x08, 0x08, 0x08, 0x08, 0x08], // '-'
    [0x00, 0x60, 0x60, 0x00, 0x00], // '.'
    [0x20, 0x10, 0x08, 0x04, 0x02], // '/'
    [0x3E, 0x51, 0x49, 0x45, 0x3E], // '0'
    [0x00, 0x42, 0x7F, 0x40, 0x00], // '1'
    [0x42, 0x61, 0x51, 0x49, 0x46], // '2'
    [0x21, 0x41, 0x45, 0x4B, 0x31], // '3'
    [0x18, 0x14, 0x12, 0x7F, 0x10], // '4'
    [0x27, 0x45, 0x45, 0x45, 0x39], // '5'
    [0x3C, 0x4A, 0x49, 0x49, 0x30], // '6'
    [0x01, 0x71, 0x09, 0x05, 0x03], // '7'
    [0x36, 0x49, 0x49, 0x49, 0x36], // '8'
    [0x06, 0x49, 0x49, 0x29, 0x1E], // '9'
    [0x00, 0x36, 0x36, 0x00, 0x00], // ':'
    [0x00, 0x56, 0x36, 0x00, 0x00], // ';'
    [0x08, 0x14, 0x22, 0x41, 0x00], // '<'
    [0x14, 0x14, 0x14, 0x14, 0x14], // '='
    [0x00, 0x41, 0x22, 0x14, 0x08], // '>'
    [0x02, 0x01, 0x51, 0x09, 0x06], // '?'
    [0x32, 0x49, 0x79, 0x41, 0x3E], // '@'
    [0x7E, 0x11, 0x11, 0x11, 0x7E], // 'A'
    [0x7F, 0x49, 0x49, 0x49, 0x36], // 'B'
    [0x3E, 0x41, 0x41, 0x41, 0x22], // 'C'
    [0x7F, 0x41, 0x41, 0x22, 0x1C], // 'D'
    [0x7F, 0x49, 0x49, 0x49, 0x41], // 'E'
    [0x7F, 0x09, 0x09, 0x09, 0x01], // 'F'
    [0x3E, 0x41, 0x49, 0x49, 0x7A], // 'G'
    [0x7F, 0x08, 0x08, 0x08, 0x7F], // 'H'
    [0x00, 0x41, 0x7F, 0x41, 0x00], // 'I'
    [0x20, 0x40, 0x41, 0x3F, 0x01], // 'J'
    [0x7F, 0x08, 0x14, 0x22, 0x41], // 'K'
    [0x7F, 0x40, 0x40, 0x40, 0x40], // 'L'
    [0x7F, 0x02, 0x0C, 0x02, 0x7F], // 'M'
    [0x7F, 0x04, 0x08, 0x10, 0x7F], // 'N'
    [0x3E, 0x41, 0x41, 0x41, 0x3E], // 'O'
    [0x7F, 0x09, 0x09, 0x09, 0x06], // 'P'
    [0x3E, 0x41, 0x51, 0x21, 0x5E], // 'Q'
    [0x7F, 0x09, 0x19, 0x29, 0x46], // 'R'
    [0x46, 0x49, 0x49, 0x49, 0x31], // 'S'
    [0x01, 0x01, 0x7F, 0x01, 0x01], // 'T'
    [0x3F, 0x40, 0x40, 0x40, 0x3F], // 'U'
    [0x1F, 0x20, 0x40, 0x20, 0x1F], // 'V'
    [0x3F, 0x40, 0x38, 0x40, 0x3F], // 'W'
    [0x63, 0x14, 0x08, 0x14, 0x63], // 'X'
    [0x07, 0x08, 0x70, 0x08, 0x07], // 'Y'
    [0x61, 0x51, 0x49, 0x45, 0x43], // 'Z'
    [0x00, 0x7F, 0x41, 0x41, 0x00], // '['
    [0x02, 0x04, 0x08, 0x10, 0x20], // '\'
    [0x00, 0x41, 0x41, 0x7F, 0x00], // ']'
    [0x04, 0x02, 0x01, 0x02, 0x04], // '^'
    [0x40, 0x40, 0x40, 0x40, 0x40], // '_'
    [0x00, 0x01, 0x02, 0x04, 0x00], // '`'
    [0x20, 0x54, 0x54, 0x54, 0x78], // 'a'
    [0x7F, 0x48, 0x44, 0x44, 0x38], // 'b'
    [0x38, 0x44, 0x44, 0x44, 0x20], // 'c'
    [0x38, 0x44, 0x44, 0x48, 0x7F], // 'd'
    [0x38, 0x54, 0x54, 0x54, 0x18], // 'e'
    [0x08, 0x7E, 0x09, 0x01, 0x02], // 'f'
    [0x0C, 0x52, 0x52, 0x52, 0x3E], // 'g'
    [0x7F, 0x08, 0x04, 0x04, 0x78], // 'h'
    [0x00, 0x44, 0x7D, 0x40, 0x00], // 'i'
    [0x20, 0x40, 0x44, 0x3D, 0x00], // 'j'
    [0x7F, 0x10, 0x28, 0x44, 0x00], // 'k'
    [0x00, 0x41, 0x7F, 0x40, 0x00], // 'l'
    [0x7C, 0x04, 0x18, 0x04, 0x78], // 'm'
    [0x7C, 0x08, 0x04, 0x04, 0x78], // 'n'
    [0x38, 0x44, 0x44, 0x44, 0x38], // 'o'
    [0x7C, 0x14, 0x14, 0x14, 0x08], // 'p'
    [0x08, 0x14, 0x14, 0x18, 0x7C], // 'q'
    [0x7C, 0x08, 0x04, 0x04, 0x08], // 'r'
    [0x48, 0x54, 0x54, 0x54, 0x20], // 's'
    [0x04, 0x3F, 0x44, 0x40, 0x20], // 't'
    [0x3C, 0x40, 0x40, 0x20, 0x7C], // 'u'
    [0x1C, 0x20, 0x40, 0x20, 0x1C], // 'v'
    [0x3C, 0x40, 0x30, 0x40, 0x3C], // 'w'
    [0x44, 0x28, 0x10, 0x28, 0x44], // 'x'
    [0x0C, 0x50, 0x50, 0x50, 0x3C], // 'y'
    [0x44, 0x64, 0x54, 0x4C, 0x44], // 'z'
    [0x00, 0x08, 0x36, 0x41, 0x00], // '{'
    [0x00, 0x00, 0x7F, 0x00, 0x00], // '|'
    [0x00, 0x41, 0x36, 0x08, 0x00], // '}'
    [0x10, 0x08, 0x08, 0x10, 0x08], // '~'
];

fn text_width(text: &str, scale: u16) -> u16 {
    let chars = text.len() as u16;
    if chars == 0 {
        0
    } else {
        (chars * 6 - 1) * scale
    }
}

/// Pre-formatted lines and QR matrix for the boot screen so formatting happens once per render.
struct FormattedLines {
    header_sub: LineBuf<48>,
    name_line: LineBuf<40>,
    mac_line: LineBuf<32>,
    board_line: LineBuf<48>,
    power_line: LineBuf<48>,
    pair_line: LineBuf<48>,
    key_line1: Option<LineBuf<32>>,
    key_line2: Option<LineBuf<32>>,
    qr: Option<BootQrMatrix>,
}

impl FormattedLines {
    fn from_info(info: &BootScreenInfo<'_>, w: u16, h: u16) -> Self {
        let mut header_sub = LineBuf::new();
        let _ = write!(header_sub, "FW v{} // {}", info.fw_version, info.target);

        let mut name_line = LineBuf::new();
        let _ = write!(name_line, "BLE: {}", info.name);

        let mut mac_line = LineBuf::new();
        let _ = write!(
            mac_line,
            "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            info.mac[0], info.mac[1], info.mac[2], info.mac[3], info.mac[4], info.mac[5]
        );

        let mut board_line = LineBuf::new();
        let _ = write!(board_line, "BOARD: {} ({}x{})", info.board, w, h);

        let mut power_line = LineBuf::new();
        let v_whole = info.battery_mv / 1000;
        let v_hundredths = (info.battery_mv % 1000) / 10;
        let temp_neg = info.temperature_half_c < 0;
        let temp_abs = info.temperature_half_c.unsigned_abs();
        let t_whole = temp_abs / 2;
        let t_frac = (temp_abs % 2) * 5;
        let src = if info.charging {
            "USB+CHG"
        } else if info.usb_powered {
            "USB"
        } else {
            "BATT"
        };
        let _ = write!(
            power_line,
            "PWR: {}.{:02}V {} // {}{}.{}C",
            v_whole,
            v_hundredths,
            src,
            if temp_neg { "-" } else { "" },
            t_whole,
            t_frac,
        );

        let mut pair_line = LineBuf::new();
        let _ = write!(pair_line, "UUID 0x2446 // READY");

        let (key_line1, key_line2) = if let Some(k) = info.boot_key {
            let mut k1 = LineBuf::new();
            let _ = write!(
                k1,
                "KEY: {:02X}{:02X} {:02X}{:02X} {:02X}{:02X} {:02X}{:02X}",
                k[0], k[1], k[2], k[3], k[4], k[5], k[6], k[7]
            );
            let mut k2 = LineBuf::new();
            let _ = write!(
                k2,
                "     {:02X}{:02X} {:02X}{:02X} {:02X}{:02X} {:02X}{:02X}",
                k[8], k[9], k[10], k[11], k[12], k[13], k[14], k[15]
            );
            (Some(k1), Some(k2))
        } else {
            (None, None)
        };

        let mut url_buf = [0u8; 96];
        let url = format_boot_qr_url(
            info.mac,
            info.tag_type,
            info.manufacturer_id,
            info.boot_key,
            &mut url_buf,
        );
        let qr = BootQrMatrix::encode(url);

        Self {
            header_sub,
            name_line,
            mac_line,
            board_line,
            power_line,
            pair_line,
            key_line1,
            key_line2,
            qr,
        }
    }

    /// Computes `(mac_scale, body_scale, key_scale)` so no card text is clipped by `avail_w`.
    fn card_scales(&self, avail_w: u16) -> (u16, u16, u16) {
        let has_key = self.key_line1.is_some();
        let max_mac = if has_key { 2 } else { 3 };
        let mac_scale = if max_mac >= 3 && text_width(self.mac_line.as_str(), 3) <= avail_w {
            3
        } else if text_width(self.mac_line.as_str(), 2) <= avail_w {
            2
        } else {
            1
        };
        let body_fits_2 = text_width(self.name_line.as_str(), 2) <= avail_w
            && text_width(self.board_line.as_str(), 2) <= avail_w
            && text_width(self.power_line.as_str(), 2) <= avail_w
            && text_width(self.pair_line.as_str(), 2) <= avail_w;
        let body_scale = if body_fits_2 { 2 } else { 1 };
        let key_scale = match (self.key_line1.as_ref(), self.key_line2.as_ref()) {
            (Some(k1), Some(k2))
                if text_width(k1.as_str(), 2) <= avail_w
                    && text_width(k2.as_str(), 2) <= avail_w =>
            {
                2
            }
            _ => 1,
        };
        (mac_scale, body_scale, key_scale)
    }
}

/// Integer square root (`floor(sqrt(n))`), zero float.
const fn isqrt_u32(n: u32) -> u32 {
    if n < 2 {
        return n;
    }
    let mut x = n;
    let mut y = x.div_ceil(2);
    while y < x {
        x = y;
        y = (x + n / x) / 2;
    }
    x
}

/// Exact incremental Euclidean distance stepper along a horizontal scanline.
///
/// Computes `floor(sqrt((x - cx)^2 + dy^2))` for consecutive `x = 0, 1, 2, ...` with
/// zero per-pixel square roots or divisions (since `r` changes by at most ±1 per pixel).
struct RingStepper {
    dx: i32,
    d2: u32,
    r: u32,
    r2: u32,
    r_next2: u32,
}

impl RingStepper {
    fn new(cx: i32, dy: i32) -> Self {
        Self::new_at(0, cx, dy)
    }

    fn new_at(start_x: i32, cx: i32, dy: i32) -> Self {
        let dx = start_x - cx;
        let d2 = (dx * dx + dy * dy) as u32;
        let r = isqrt_u32(d2);
        let r2 = r * r;
        let r_next2 = (r + 1) * (r + 1);
        Self {
            dx,
            d2,
            r,
            r2,
            r_next2,
        }
    }

    #[inline(always)]
    fn step(&mut self) -> (i32, u32) {
        let cur_dx = self.dx;
        let cur_r = self.r;
        let delta = 2 * self.dx + 1;
        self.dx += 1;
        self.d2 = self.d2.wrapping_add(delta as u32);
        if self.d2 < self.r2 {
            self.r -= 1;
            self.r_next2 = self.r2;
            self.r2 = self.r * self.r;
        } else if self.d2 >= self.r_next2 {
            self.r += 1;
            self.r2 = self.r_next2;
            self.r_next2 = (self.r + 1) * (self.r + 1);
        }
        (cur_dx, cur_r)
    }
}

/// Stamp a single text string onto `px` for scanline `y` (character-oriented, zero per-pixel division).
#[allow(clippy::too_many_arguments)]
fn draw_text_row(
    px: &mut [Color],
    text: &str,
    y: u16,
    origin_x: u16,
    origin_y: u16,
    scale: u16,
    ink: Color,
) {
    if scale == 0 || y < origin_y {
        return;
    }
    let dy = (y - origin_y) / scale;
    if dy >= 7 {
        return;
    }
    let limit = px.len();
    let mut cx = usize::from(origin_x);
    let advance = usize::from(6 * scale);
    let s_usize = usize::from(scale);
    for &ch in text.as_bytes() {
        if cx >= limit {
            break;
        }
        let idx = if (0x20..=0x7E).contains(&ch) {
            usize::from(ch - 0x20)
        } else {
            usize::from(b'?' - 0x20)
        };
        let glyph = FONT5X7[idx];
        for (col, &bits) in glyph.iter().enumerate() {
            if ((bits >> dy) & 1) != 0 {
                let x0 = cx + col * s_usize;
                let x1 = (x0 + s_usize).min(limit);
                if x0 < x1 {
                    px[x0..x1].fill(ink);
                }
            }
        }
        cx = cx.saturating_add(advance);
    }
}

/// Stamp a sine-wave demoscene ticker onto `px` for scanline `y`.
#[allow(clippy::too_many_arguments)]
fn draw_wave_text_row(
    px: &mut [Color],
    text: &str,
    y: u16,
    origin_x: u16,
    base_y: u16,
    scale: u16,
    amp: i16,
    phase: u8,
    tier: PaletteTier,
) {
    if scale == 0 {
        return;
    }
    let limit = px.len();
    let mut cx = usize::from(origin_x);
    let advance = usize::from(6 * scale);
    let s_usize = usize::from(scale);
    for (char_idx, &ch) in text.as_bytes().iter().enumerate() {
        if cx >= limit {
            break;
        }
        let angle = (char_idx * 4 + usize::from(phase) * 11) & 63;
        let offset = (i16::from(SIN64[angle]) * amp) / 64;
        let rel_y = i32::from(y) - (i32::from(base_y) + i32::from(offset));
        if rel_y >= 0 {
            let dy = (rel_y as u16) / scale;
            if dy < 7 {
                let idx = if (0x20..=0x7E).contains(&ch) {
                    usize::from(ch - 0x20)
                } else {
                    usize::from(b'?' - 0x20)
                };
                let ink = match tier {
                    PaletteTier::Spectra6 => match (char_idx + usize::from(phase)) % 4 {
                        0 => Color::Black,
                        1 => Color::Blue,
                        2 => Color::Red,
                        _ => Color::Green,
                    },
                    PaletteTier::Bwr => {
                        if (char_idx & 3) == 0 {
                            Color::Red
                        } else {
                            Color::Black
                        }
                    }
                    _ => Color::Black,
                };
                let glyph = FONT5X7[idx];
                for (col, &bits) in glyph.iter().enumerate() {
                    if ((bits >> dy) & 1) != 0 {
                        let x0 = cx + col * s_usize;
                        let x1 = (x0 + s_usize).min(limit);
                        if x0 < x1 {
                            px[x0..x1].fill(ink);
                        }
                    }
                }
            }
        }
        cx = cx.saturating_add(advance);
    }
}

/// Render a Café Wall optical-illusion horizontal trim row (`local_y in 0..trim_h`).
///
/// Alternating offset dark/light bricks separated by a 1 px gray mortar line create a
/// strong static illusion that perfectly parallel horizontal lines slope sharply.
fn draw_cafe_wall_row(px: &mut [Color], local_y: u16, phase: u8, tier: PaletteTier) {
    // Two 6 px brick courses with a 1 px mortar line at local_y == 0, 6, 12.
    if local_y == 0 || local_y == 6 || local_y == 12 {
        px.fill(Color::Gray);
        return;
    }
    let course = if local_y < 6 { 0usize } else { 1usize };
    let shift = course * 9 + usize::from(phase) * 5;
    let brick_w = 24usize;
    for (x, slot) in px.iter_mut().enumerate() {
        let cell = (x + shift) / brick_w;
        *slot = if (cell & 1) == 0 {
            match tier {
                PaletteTier::Spectra6 => {
                    if course == 0 {
                        Color::Blue
                    } else {
                        Color::Red
                    }
                }
                PaletteTier::Bwr => {
                    if course == 0 {
                        Color::Black
                    } else {
                        Color::Red
                    }
                }
                PaletteTier::Bwy => {
                    if course == 0 {
                        Color::Black
                    } else {
                        Color::Yellow
                    }
                }
                PaletteTier::Bwry => {
                    if course == 0 {
                        Color::Red
                    } else {
                        Color::Black
                    }
                }
                PaletteTier::Mono => Color::Black,
            }
        } else {
            match tier {
                PaletteTier::Spectra6 if course == 1 && (cell & 2) == 0 => Color::Yellow,
                _ => Color::White,
            }
        };
    }
}

/// Choose semantic color for a Moiré interference background pixel.
#[inline(always)]
fn moire_color(r_a: u32, r_b: u32, tier: PaletteTier) -> Color {
    let parity = ((r_a >> 3) ^ (r_b >> 3)) & 1;
    if parity == 0 {
        return Color::White;
    }
    match tier {
        PaletteTier::Mono => Color::Black,
        PaletteTier::Bwr => {
            if (((r_a + r_b) >> 5) & 1) == 0 {
                Color::Black
            } else {
                Color::Red
            }
        }
        PaletteTier::Bwy => {
            if (((r_a + r_b) >> 5) & 1) == 0 {
                Color::Black
            } else {
                Color::Yellow
            }
        }
        PaletteTier::Bwry => match ((r_a + r_b) >> 5) % 3 {
            0 => Color::Black,
            1 => Color::Red,
            _ => Color::Yellow,
        },
        PaletteTier::Spectra6 => match ((r_a + r_b) >> 5) % 5 {
            0 => Color::Blue,
            1 => Color::Red,
            2 => Color::Green,
            3 => Color::Yellow,
            _ => Color::Black,
        },
    }
}

/// Choose semantic color for a Vasarely 3D bulging checkerboard sphere pixel.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn sphere_color(
    u: i32,
    v: i32,
    dx: i32,
    dy: i32,
    r: u32,
    radius: u32,
    bayer: u8,
    tier: PaletteTier,
) -> Color {
    if r + 3 >= radius {
        return Color::Black;
    }
    let tu = u >> 4;
    let tv = v >> 4;
    let checker = ((tu ^ tv) & 1) != 0;
    // Lower-right limb shadow gives unmistakable 3D volume even in 1bpp.
    let shadow_dot = dx + dy;
    let rim_shadow = r * 4 > radius * 3 && shadow_dot > (radius as i32 / 3);
    if rim_shadow && bayer < 6 {
        return Color::Black;
    }
    if !checker {
        return Color::White;
    }
    match tier {
        PaletteTier::Mono => Color::Black,
        PaletteTier::Bwr => {
            if ((tu + tv) & 2) == 0 {
                Color::Black
            } else {
                Color::Red
            }
        }
        PaletteTier::Bwy => {
            if ((tu + tv) & 2) == 0 {
                Color::Black
            } else {
                Color::Yellow
            }
        }
        PaletteTier::Bwry => match (tu.wrapping_add(tv) & 3) as u8 {
            0 => Color::Black,
            1 => Color::Red,
            2 => Color::Yellow,
            _ => Color::Black,
        },
        PaletteTier::Spectra6 => match (tu.wrapping_mul(3).wrapping_add(tv).rem_euclid(5)) as u8 {
            0 => Color::Red,
            1 => Color::Blue,
            2 => Color::Yellow,
            3 => Color::Green,
            _ => Color::Black,
        },
    }
}

/// Render a single semantic scanline (`px[..w]`) of the op-art demoscene boot screen.
#[allow(clippy::too_many_arguments)]
fn render_semantic_row(
    px: &mut [Color],
    y: u16,
    w: u16,
    h: u16,
    lines: &FormattedLines,
    phase: u8,
    show_card: bool,
    tier: PaletteTier,
) {
    let w_usize = usize::from(w).min(px.len());
    let row = &mut px[..w_usize];
    let bayer_row = BAYER4[usize::from(y & 3)];

    let title_scale: u16 = if w >= 600 {
        4
    } else if w >= 360 {
        2
    } else {
        1
    };
    let sub_scale: u16 = if w >= 600 { 2 } else { 1 };
    let trim_h: u16 = 13;
    let banner_core = (title_scale * 7 + 16).min(h / 5).max(20);
    let banner_h = banner_core + trim_h;
    let ticker_core = (sub_scale * 7 + 18).min(h / 6).max(20);
    let ticker_h = ticker_core + trim_h;
    let ticker_top = h.saturating_sub(ticker_h);

    // 1. Top banner + Café Wall optical-illusion trim.
    if y < banner_h {
        if y >= banner_core {
            draw_cafe_wall_row(row, y - banner_core, phase, tier);
            return;
        }
        row.fill(Color::Black);
        let title = "OPENDISPLAY";
        let tw = text_width(title, title_scale);
        let tx = 20u16.min(w.saturating_sub(tw) / 2);
        let ty = banner_core.saturating_sub(title_scale * 7) / 2;
        draw_text_row(row, title, y, tx, ty, title_scale, Color::White);

        let sub = lines.header_sub.as_str();
        let sw = text_width(sub, sub_scale);
        if w > tx + tw + sw + 32 {
            let sx = w - sw - 20;
            let sy = banner_core.saturating_sub(sub_scale * 7) / 2;
            let sub_ink = match tier {
                PaletteTier::Spectra6 | PaletteTier::Bwy | PaletteTier::Bwry => Color::Yellow,
                PaletteTier::Bwr => Color::Red,
                PaletteTier::Mono => Color::White,
            };
            draw_text_row(row, sub, y, sx, sy, sub_scale, sub_ink);
        }
        return;
    }

    // 2. Bottom Café Wall trim + animated sine-wave demoscene ticker.
    if y >= ticker_top {
        let local_y = y - ticker_top;
        if local_y < trim_h {
            draw_cafe_wall_row(row, local_y, phase.wrapping_add(1), tier);
            return;
        }
        row.fill(Color::White);
        let ticker = "*** RODIE PURE RUST // OP-ART DEMOSCENE ***";
        let tw = text_width(ticker, sub_scale);
        let tx = w.saturating_sub(tw) / 2;
        let base_y = ticker_top + trim_h + ticker_core.saturating_sub(sub_scale * 7) / 2;
        let amp: i16 = if ticker_core >= 30 { 6 } else { 3 };
        draw_wave_text_row(row, ticker, y, tx, base_y, sub_scale, amp, phase, tier);
        return;
    }

    // 3. Full-bleed op-art canvas: Moiré interference super-waves + Vasarely 3D bulging sphere.
    let mid_top = banner_h;
    let mid_h = ticker_top.saturating_sub(mid_top);
    let wide = w >= 560;
    let split_x = if wide { (w * 42) / 100 } else { 0 };

    // Sphere glides from dead-center (Frame 0 flash hero) into the left art zone as the card arrives.
    let (sphere_cx, sphere_cy, sphere_r): (i32, i32, u32) = if !show_card {
        let cx = if phase == 0 {
            i32::from(w / 2)
        } else {
            i32::from((w * 34) / 100)
        };
        let cy = i32::from(mid_top + mid_h / 2);
        let r = u32::from((w.min(mid_h) * 44) / 100).max(24);
        (cx, cy, r)
    } else if wide {
        let cx = i32::from(split_x / 2);
        let cy = i32::from(mid_top + mid_h / 2);
        let r = u32::from((split_x.min(mid_h) * 42) / 100).max(24);
        (cx, cy, r)
    } else {
        let cx = i32::from(w / 2);
        let cy = i32::from(mid_top + mid_h / 3);
        let r = u32::from((w.min(mid_h) * 30) / 100).max(20);
        (cx, cy, r)
    };

    // Second Moiré ring center orbits around the sphere center across phases for sweeping super-waves.
    let (off_bx, off_by): (i32, i32) = match phase % 3 {
        0 => (46, -28),
        1 => (22, 38),
        _ => (-38, 24),
    };
    let moire_bx = sphere_cx + off_bx;
    let moire_by = sphere_cy + off_by;

    let dy_a = i32::from(y) - sphere_cy;
    let dy_b = i32::from(y) - moire_by;
    let mut step_a = RingStepper::new(sphere_cx, dy_a);
    let mut step_b = RingStepper::new(moire_bx, dy_b);

    // Precompute fixed-point inverse radius once per scanline (zero division in pixel loop!).
    let inv_r_q16 = (63u32 << 16) / sphere_r.max(1);
    let roll_x = i32::from(phase) * 9;
    let roll_y = i32::from(phase) * 5;

    for (x, slot) in row.iter_mut().enumerate() {
        let (dx_a, r_a) = step_a.step();
        let (_, r_b) = step_b.step();
        if r_a < sphere_r {
            let idx = (((r_a * inv_r_q16) >> 16) as usize).min(63);
            let warp = i32::from(SPHERE_WARP[idx]);
            let u = ((dx_a * warp) >> 8) + roll_x;
            let v = ((dy_a * warp) >> 8) + roll_y;
            *slot = sphere_color(u, v, dx_a, dy_a, r_a, sphere_r, bayer_row[x & 3], tier);
        } else {
            *slot = moire_color(r_a, r_b, tier);
        }
    }

    if !show_card {
        return;
    }

    // 4. Floating drop-shadow OpenDisplay pairing & telemetry card.
    let pad: u16 = if wide { 18 } else { 10 };
    let card_x0 = if wide { split_x + pad / 2 } else { pad };
    let card_y0 = mid_top + pad;
    let card_x1 = w.saturating_sub(pad + 6);
    let card_y1 = ticker_top.saturating_sub(pad + 6);
    if card_x0 >= card_x1 || card_y0 >= card_y1 {
        return;
    }

    // Soft 8 px Bayer-dithered drop shadow beneath/right of the floating card.
    let shadow_off: u16 = 8;
    let sh_x0 = card_x0 + shadow_off;
    let sh_y0 = card_y0 + shadow_off;
    let sh_x1 = (card_x1 + shadow_off).min(w.saturating_sub(1));
    let sh_y1 = (card_y1 + shadow_off).min(ticker_top.saturating_sub(1));
    if y >= sh_y0 && y <= sh_y1 {
        let x_start = if y > card_y1 {
            usize::from(sh_x0)
        } else {
            usize::from(card_x1 + 1)
        };
        let x_end = usize::from(sh_x1).min(w_usize.saturating_sub(1));
        for x in x_start..=x_end {
            if bayer_row[x & 3] < 10 {
                row[x] = Color::Black;
            }
        }
    }

    if y < card_y0 || y > card_y1 {
        return;
    }

    let cx0 = usize::from(card_x0);
    let cx1 = usize::from(card_x1).min(w_usize.saturating_sub(1));
    if cx0 >= cx1 {
        return;
    }

    // Card exterior: crisp white surface with 3 px black outer border + accented inner frame.
    row[cx0..=cx1].fill(Color::White);
    let accent = match tier {
        PaletteTier::Spectra6 | PaletteTier::Bwr | PaletteTier::Bwry => Color::Red,
        PaletteTier::Bwy => Color::Yellow,
        PaletteTier::Mono => Color::Black,
    };

    if y < card_y0 + 3 || y + 3 > card_y1 {
        row[cx0..=cx1].fill(Color::Black);
        return;
    }
    row[cx0..=(cx0 + 2).min(cx1)].fill(Color::Black);
    row[cx1.saturating_sub(2)..=cx1].fill(Color::Black);

    if y == card_y0 + 5 || y == card_y1.saturating_sub(5) {
        let ix0 = (cx0 + 5).min(cx1);
        let ix1 = cx1.saturating_sub(5);
        if ix0 <= ix1 {
            row[ix0..=ix1].fill(accent);
        }
        return;
    }
    if y > card_y0 + 5 && y < card_y1.saturating_sub(5) {
        if cx0 + 5 <= cx1 {
            row[cx0 + 5] = accent;
        }
        if cx1 >= 5 {
            row[cx1 - 5] = accent;
        }
    }

    // Scannable OpenDisplay `/l/` QR code in the card's bottom-right / right side
    // (with crisp white quiet zone) when the card has room.
    let card_w = card_x1.saturating_sub(card_x0);
    let card_h = card_y1.saturating_sub(card_y0);
    let mut qr_left_x = card_x1.saturating_sub(8);
    if let Some(qr) = lines.qr.as_ref() {
        let qsize = u16::from(qr.size);
        let quiet: u16 = 2; // 2-module quiet zone on each side (plus card white padding)
        let total_mods = qsize + quiet * 2;
        // Pick largest integer module scale (2..=4 px) that fits inside the card cleanly.
        let max_qr_px = (card_h.saturating_sub(28)).min(card_w / 3);
        let scale = (max_qr_px / total_mods).clamp(2, 4);
        let qr_box = total_mods * scale;
        if card_w >= qr_box + 140 && card_h >= qr_box + 24 {
            let qx0 = card_x1.saturating_sub(qr_box + 14);
            let qy0 = card_y0 + (card_h.saturating_sub(qr_box)) / 2;
            let qx1 = qx0 + qr_box;
            let qy1 = qy0 + qr_box;
            qr_left_x = qx0.saturating_sub(8);
            if y >= qy0 && y < qy1 {
                let rel_y = y - qy0;
                let mod_y = rel_y / scale;
                let qx0_u = usize::from(qx0);
                let qx1_u = usize::from(qx1).min(cx1);
                row[qx0_u..qx1_u].fill(Color::White);
                if mod_y >= quiet && mod_y < quiet + qsize {
                    let my = (mod_y - quiet) as u8;
                    for mx in 0..qr.size {
                        if qr.is_dark(mx, my) {
                            let px0 = usize::from(qx0 + (quiet + u16::from(mx)) * scale);
                            let px1 = (px0 + usize::from(scale)).min(qx1_u);
                            if px0 < px1 {
                                row[px0..px1].fill(Color::Black);
                            }
                        }
                    }
                }
            }
        }
    }

    // Pairing & telemetry text inside the floating card.
    let inner_x = card_x0 + 18;
    let inner_y = card_y0 + 18;
    let has_key = lines.key_line1.is_some();
    let avail_w = qr_left_x.saturating_sub(inner_x);
    let (mac_scale, body_scale, key_scale) = lines.card_scales(avail_w);
    let step = body_scale * 7 + if has_key { 10 } else { 14 };
    let text_limit = usize::from(qr_left_x).min(w_usize);

    draw_text_row(
        &mut row[..text_limit],
        lines.name_line.as_str(),
        y,
        inner_x,
        inner_y,
        body_scale,
        Color::Black,
    );
    let div_y = inner_y + body_scale * 7 + 10;
    if y == div_y {
        let dx0 = usize::from(inner_x);
        let dx1 = text_limit.saturating_sub(8).max(dx0).min(cx1);
        row[dx0..=dx1].fill(accent);
    }
    let mac_y = div_y + 12;
    draw_text_row(
        &mut row[..text_limit],
        lines.mac_line.as_str(),
        y,
        inner_x,
        mac_y,
        mac_scale,
        match tier {
            PaletteTier::Spectra6 => Color::Blue,
            PaletteTier::Bwr => Color::Red,
            _ => Color::Black,
        },
    );
    let info_y0 = mac_y + mac_scale * 7 + 14;
    draw_text_row(
        &mut row[..text_limit],
        lines.board_line.as_str(),
        y,
        inner_x,
        info_y0,
        body_scale,
        Color::Black,
    );
    draw_text_row(
        &mut row[..text_limit],
        lines.power_line.as_str(),
        y,
        inner_x,
        info_y0 + step,
        body_scale,
        Color::Black,
    );
    draw_text_row(
        &mut row[..text_limit],
        lines.pair_line.as_str(),
        y,
        inner_x,
        info_y0 + step * 2,
        body_scale,
        accent,
    );
    if let (Some(k1), Some(k2)) = (lines.key_line1.as_ref(), lines.key_line2.as_ref()) {
        let key_step = key_scale * 7 + 6;
        let key_y0 = info_y0 + step * 3;
        draw_text_row(
            &mut row[..text_limit],
            k1.as_str(),
            y,
            inner_x,
            key_y0,
            key_scale,
            Color::Black,
        );
        draw_text_row(
            &mut row[..text_limit],
            k2.as_str(),
            y,
            inner_x,
            key_y0 + key_step,
            key_scale,
            Color::Black,
        );
    }
}

/// Pack a semantic `Color` scanline into wire bytes for `scheme` / `plane`.
fn pack_row(
    scheme: Option<wire::ColorScheme>,
    plane: usize,
    y: u16,
    pixels: &[Color],
    out: &mut [u8],
) -> usize {
    let w = pixels.len();
    match scheme {
        Some(wire::ColorScheme::Bwgbry) => {
            // Spectra 6: 4bpp, 2 px/byte MSB-first: 0=Black, 1=White, 2=Yellow, 3=Red, 5=Blue, 6=Green.
            let bytes = w.div_ceil(2).min(out.len());
            out[..bytes].fill(0x11);
            for (x, &c) in pixels.iter().enumerate() {
                let nibble = match c {
                    Color::Black => 0u8,
                    Color::White => 1u8,
                    Color::Yellow => 2u8,
                    Color::Red => 3u8,
                    Color::Blue => 5u8,
                    Color::Green => 6u8,
                    Color::Gray => u8::from(((x ^ usize::from(y)) & 1) != 0),
                };
                let idx = x >> 1;
                if idx < bytes {
                    if (x & 1) == 0 {
                        out[idx] = (out[idx] & 0x0F) | (nibble << 4);
                    } else {
                        out[idx] = (out[idx] & 0xF0) | nibble;
                    }
                }
            }
            bytes
        }
        Some(wire::ColorScheme::SevenColor) => {
            // 7-color ACeP: 4bpp, 2 px/byte MSB-first: 0=Black, 1=White, 2=Green, 3=Blue, 4=Red, 5=Yellow.
            let bytes = w.div_ceil(2).min(out.len());
            out[..bytes].fill(0x11);
            for (x, &c) in pixels.iter().enumerate() {
                let nibble = match c {
                    Color::Black => 0u8,
                    Color::White => 1u8,
                    Color::Green => 2u8,
                    Color::Blue => 3u8,
                    Color::Red => 4u8,
                    Color::Yellow => 5u8,
                    Color::Gray => u8::from(((x ^ usize::from(y)) & 1) != 0),
                };
                let idx = x >> 1;
                if idx < bytes {
                    if (x & 1) == 0 {
                        out[idx] = (out[idx] & 0x0F) | (nibble << 4);
                    } else {
                        out[idx] = (out[idx] & 0xF0) | nibble;
                    }
                }
            }
            bytes
        }
        Some(wire::ColorScheme::Gray16) => {
            let bytes = w.div_ceil(2).min(out.len());
            out[..bytes].fill(0xFF);
            for (x, &c) in pixels.iter().enumerate() {
                let nibble = match c {
                    Color::Black => 0u8,
                    Color::Gray => 8u8,
                    Color::White => 15u8,
                    _ => 4u8,
                };
                let idx = x >> 1;
                if idx < bytes {
                    if (x & 1) == 0 {
                        out[idx] = (out[idx] & 0x0F) | (nibble << 4);
                    } else {
                        out[idx] = (out[idx] & 0xF0) | nibble;
                    }
                }
            }
            bytes
        }
        Some(wire::ColorScheme::Bwry) => {
            // 2bpp, 4 px/byte MSB-first: 0=Black, 1=White, 2=Yellow, 3=Red.
            let bytes = w.div_ceil(4).min(out.len());
            out[..bytes].fill(0x55);
            for (x, &c) in pixels.iter().enumerate() {
                let code = match c {
                    Color::Black => 0u8,
                    Color::White => 1u8,
                    Color::Yellow => 2u8,
                    Color::Red => 3u8,
                    Color::Gray => u8::from(((x ^ usize::from(y)) & 1) != 0),
                    _ => 0u8,
                };
                let idx = x >> 2;
                let shift = 6 - ((x & 3) * 2);
                if idx < bytes {
                    out[idx] = (out[idx] & !(0x03 << shift)) | (code << shift);
                }
            }
            bytes
        }
        Some(wire::ColorScheme::Bwr) => {
            // 2-plane 1bpp: plane 0 (0=Black, 1=White/Red), plane 1 (1=Red, 0=Other).
            let bytes = w.div_ceil(8).min(out.len());
            out[..bytes].fill(if plane == 0 { 0xFF } else { 0x00 });
            for (x, &c) in pixels.iter().enumerate() {
                let bit = match (plane, c) {
                    (0, Color::Black) => false,
                    (0, Color::Gray) => ((x ^ usize::from(y)) & 1) != 0,
                    (0, _) => true,
                    (_, Color::Red) => true,
                    _ => false,
                };
                let idx = x >> 3;
                let mask = 0x80u8 >> (x & 7);
                if idx < bytes {
                    if bit {
                        out[idx] |= mask;
                    } else {
                        out[idx] &= !mask;
                    }
                }
            }
            bytes
        }
        Some(wire::ColorScheme::Bwy) => {
            // 2-plane 1bpp: plane 0 (1=White, 0=Black/Yellow), plane 1 (1=Yellow, 0=Other).
            let bytes = w.div_ceil(8).min(out.len());
            out[..bytes].fill(if plane == 0 { 0xFF } else { 0x00 });
            for (x, &c) in pixels.iter().enumerate() {
                let bit = match (plane, c) {
                    (0, Color::White) => true,
                    (0, Color::Gray) => ((x ^ usize::from(y)) & 1) != 0,
                    (0, _) => false,
                    (_, Color::Yellow) => true,
                    _ => false,
                };
                let idx = x >> 3;
                let mask = 0x80u8 >> (x & 7);
                if idx < bytes {
                    if bit {
                        out[idx] |= mask;
                    } else {
                        out[idx] &= !mask;
                    }
                }
            }
            bytes
        }
        Some(wire::ColorScheme::Gray4) => {
            // 2-plane 1bpp Gray4 (default code map [3, 1, 2, 0]:
            // 0b11 = White, 0b01 = Light Gray, 0b10 = Dark Gray, 0b00 = Black).
            let bytes = w.div_ceil(8).min(out.len());
            out[..bytes].fill(0xFF);
            for (x, &c) in pixels.iter().enumerate() {
                let code: u8 = match c {
                    Color::White => 0b11,
                    Color::Gray => 0b01,
                    Color::Black => 0b00,
                    _ => 0b10,
                };
                let bit = ((code >> plane) & 1) != 0;
                if !bit {
                    let idx = x >> 3;
                    if idx < bytes {
                        out[idx] &= !(0x80u8 >> (x & 7));
                    }
                }
            }
            bytes
        }
        _ => {
            // Mono / fallback: 1bpp (0=Black, 1=White).
            let bytes = w.div_ceil(8).min(out.len());
            out[..bytes].fill(0xFF);
            for (x, &c) in pixels.iter().enumerate() {
                let white = match c {
                    Color::White => true,
                    Color::Gray => ((x ^ usize::from(y)) & 1) != 0,
                    _ => false,
                };
                if !white {
                    let idx = x >> 3;
                    if idx < bytes {
                        out[idx] &= !(0x80u8 >> (x & 7));
                    }
                }
            }
            bytes
        }
    }
}

#[inline(always)]
fn set_black_mono(row: &mut [u8], x: u16) {
    let idx = usize::from(x >> 3);
    if idx < row.len() {
        row[idx] &= !(0x80u8 >> (x & 7));
    }
}

#[inline(always)]
fn set_white_mono(row: &mut [u8], x: u16) {
    let idx = usize::from(x >> 3);
    if idx < row.len() {
        row[idx] |= 0x80u8 >> (x & 7);
    }
}

fn fill_mono_span(row: &mut [u8], x0: u16, x1: u16, black: bool) {
    if x0 > x1 {
        return;
    }
    let fill_byte = if black { 0x00u8 } else { 0xFFu8 };
    let mut x = x0;
    while x <= x1 && (x & 7) != 0 {
        if black {
            set_black_mono(row, x);
        } else {
            set_white_mono(row, x);
        }
        x += 1;
    }
    let b0 = usize::from(x >> 3);
    let b1 = usize::from((x1 + 1) >> 3).min(row.len());
    if b0 < b1 {
        row[b0..b1].fill(fill_byte);
        x = (b1 as u16) << 3;
    }
    while x <= x1 {
        if black {
            set_black_mono(row, x);
        } else {
            set_white_mono(row, x);
        }
        x += 1;
    }
}

/// Fast direct-1bpp Moiré interference span `[x0, x1]` (inclusive, zero sphere check, 8 px/byte).
#[allow(clippy::too_many_arguments)]
fn fill_moire_mono_span(
    row: &mut [u8],
    x0: u16,
    x1: u16,
    cx_a: i32,
    dy_a: i32,
    cx_b: i32,
    dy_b: i32,
) {
    if x0 > x1 {
        return;
    }
    let mut step_a = RingStepper::new_at(i32::from(x0), cx_a, dy_a);
    let mut step_b = RingStepper::new_at(i32::from(x0), cx_b, dy_b);
    let mut x = x0;
    while x <= x1 && (x & 7) != 0 {
        let (_, r_a) = step_a.step();
        let (_, r_b) = step_b.step();
        if (((r_a >> 3) ^ (r_b >> 3)) & 1) != 0 {
            set_black_mono(row, x);
        } else {
            set_white_mono(row, x);
        }
        x += 1;
    }
    let b0 = usize::from(x >> 3);
    let b1 = usize::from((x1 + 1) >> 3).min(row.len());
    for byte_slot in &mut row[b0..b1] {
        let mut byte = 0xFFu8;
        for bit in 0..8u8 {
            let (_, r_a) = step_a.step();
            let (_, r_b) = step_b.step();
            if (((r_a >> 3) ^ (r_b >> 3)) & 1) != 0 {
                byte &= !(0x80u8 >> bit);
            }
        }
        *byte_slot = byte;
    }
    x = (b1 as u16) << 3;
    while x <= x1 {
        let (_, r_a) = step_a.step();
        let (_, r_b) = step_b.step();
        if (((r_a >> 3) ^ (r_b >> 3)) & 1) != 0 {
            set_black_mono(row, x);
        } else {
            set_white_mono(row, x);
        }
        x += 1;
    }
}

/// Fast direct-1bpp Vasarely 3D bulging sphere chord span `[x0, x1]` (inclusive, single `RingStepper`).
#[allow(clippy::too_many_arguments)]
fn fill_sphere_mono_span(
    row: &mut [u8],
    x0: u16,
    x1: u16,
    cx_a: i32,
    dy_a: i32,
    radius: u32,
    inv_r_q16: u32,
    roll_x: i32,
    roll_y: i32,
    bayer_row: [u8; 4],
) {
    if x0 > x1 {
        return;
    }
    let mut step_a = RingStepper::new_at(i32::from(x0), cx_a, dy_a);
    let shadow_r_thresh = radius * 3;
    let shadow_dot_thresh = (radius as i32) / 3;
    let eval = |dx: i32, r: u32, x_low: usize| -> bool {
        if r + 3 >= radius {
            return true;
        }
        let idx = (((r * inv_r_q16) >> 16) as usize).min(63);
        let warp = i32::from(SPHERE_WARP[idx]);
        let u = ((dx * warp) >> 8) + roll_x;
        let v = ((dy_a * warp) >> 8) + roll_y;
        if r * 4 > shadow_r_thresh && (dx + dy_a) > shadow_dot_thresh && bayer_row[x_low] < 6 {
            return true;
        }
        (((u >> 4) ^ (v >> 4)) & 1) != 0
    };

    let mut x = x0;
    while x <= x1 && (x & 7) != 0 {
        let (dx, r) = step_a.step();
        if eval(dx, r, usize::from(x & 3)) {
            set_black_mono(row, x);
        } else {
            set_white_mono(row, x);
        }
        x += 1;
    }
    let b0 = usize::from(x >> 3);
    let b1 = usize::from((x1 + 1) >> 3).min(row.len());
    for byte_slot in &mut row[b0..b1] {
        let mut byte = 0xFFu8;
        for bit in 0..8u8 {
            let (dx, r) = step_a.step();
            if eval(dx, r, usize::from(bit & 3)) {
                byte &= !(0x80u8 >> bit);
            }
        }
        *byte_slot = byte;
    }
    x = (b1 as u16) << 3;
    while x <= x1 {
        let (dx, r) = step_a.step();
        if eval(dx, r, usize::from(x & 3)) {
            set_black_mono(row, x);
        } else {
            set_white_mono(row, x);
        }
        x += 1;
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_text_row_mono(
    row: &mut [u8],
    limit_x: u16,
    text: &str,
    y: u16,
    origin_x: u16,
    origin_y: u16,
    scale: u16,
    black_ink: bool,
) {
    if scale == 0 || y < origin_y {
        return;
    }
    let dy = (y - origin_y) / scale;
    if dy >= 7 {
        return;
    }
    let mut cx = origin_x;
    let advance = 6 * scale;
    for &ch in text.as_bytes() {
        if cx >= limit_x {
            break;
        }
        let idx = if (0x20..=0x7E).contains(&ch) {
            usize::from(ch - 0x20)
        } else {
            usize::from(b'?' - 0x20)
        };
        let glyph = FONT5X7[idx];
        for (col, &bits) in glyph.iter().enumerate() {
            if ((bits >> dy) & 1) != 0 {
                let x0 = cx + (col as u16) * scale;
                let x1 = (x0 + scale).min(limit_x);
                for px in x0..x1 {
                    if black_ink {
                        set_black_mono(row, px);
                    } else {
                        set_white_mono(row, px);
                    }
                }
            }
        }
        cx = cx.saturating_add(advance);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_wave_text_row_mono(
    row: &mut [u8],
    w: u16,
    text: &str,
    y: u16,
    origin_x: u16,
    base_y: u16,
    scale: u16,
    amp: i16,
    phase: u8,
) {
    if scale == 0 {
        return;
    }
    let mut cx = origin_x;
    let advance = 6 * scale;
    for (char_idx, &ch) in text.as_bytes().iter().enumerate() {
        if cx >= w {
            break;
        }
        let angle = (char_idx * 4 + usize::from(phase) * 11) & 63;
        let offset = (i16::from(SIN64[angle]) * amp) / 64;
        let rel_y = i32::from(y) - (i32::from(base_y) + i32::from(offset));
        if rel_y >= 0 {
            let dy = (rel_y as u16) / scale;
            if dy < 7 {
                let idx = if (0x20..=0x7E).contains(&ch) {
                    usize::from(ch - 0x20)
                } else {
                    usize::from(b'?' - 0x20)
                };
                let glyph = FONT5X7[idx];
                for (col, &bits) in glyph.iter().enumerate() {
                    if ((bits >> dy) & 1) != 0 {
                        let x0 = cx + (col as u16) * scale;
                        let x1 = (x0 + scale).min(w);
                        for px in x0..x1 {
                            set_black_mono(row, px);
                        }
                    }
                }
            }
        }
        cx = cx.saturating_add(advance);
    }
}

fn draw_cafe_wall_row_mono(row: &mut [u8], y: u16, w: u16, local_y: u16, phase: u8) {
    let row_bytes = usize::from(w).div_ceil(8).min(row.len());
    if local_y == 0 || local_y == 6 || local_y == 12 {
        // 50% checkerboard mortar matching `Color::Gray` packing (`((x ^ y) & 1) != 0` = white).
        let pat = if (y & 1) == 0 { 0x55u8 } else { 0xAAu8 };
        row[..row_bytes].fill(pat);
        if (w & 7) != 0 && row_bytes > 0 {
            let tail_mask = 0xFFu8 >> (w & 7);
            row[row_bytes - 1] |= tail_mask;
        }
        return;
    }
    row[..row_bytes].fill(0xFF);
    let course = if local_y < 6 { 0u16 } else { 1u16 };
    let shift = course * 9 + u16::from(phase) * 5;
    let brick_w = 24u16;
    let mut x = 0u16;
    while x < w {
        let cell = (x + shift) / brick_w;
        let next_edge = ((cell + 1) * brick_w).saturating_sub(shift).min(w);
        if (cell & 1) == 0 && next_edge > x {
            fill_mono_span(row, x, next_edge - 1, true);
        }
        x = next_edge;
    }
}

/// Direct-1bpp fast Mono scanline renderer (zero `[Color; 1024]` buffer, chord-split spans).
///
/// Produces pixel-for-pixel identical output to `render_semantic_row` + `pack_row(Mono)`
/// while skipping Moiré/sphere math under the opaque pairing card and packing 8 px/byte.
#[allow(clippy::too_many_arguments)]
fn render_mono_row(
    out: &mut [u8],
    y: u16,
    w: u16,
    h: u16,
    lines: &FormattedLines,
    phase: u8,
    show_card: bool,
) -> usize {
    let row_bytes = usize::from(w).div_ceil(8).min(out.len());
    let row = &mut out[..row_bytes];
    let bayer_row = BAYER4[usize::from(y & 3)];

    let title_scale: u16 = if w >= 600 {
        4
    } else if w >= 360 {
        2
    } else {
        1
    };
    let sub_scale: u16 = if w >= 600 { 2 } else { 1 };
    let trim_h: u16 = 13;
    let banner_core = (title_scale * 7 + 16).min(h / 5).max(20);
    let banner_h = banner_core + trim_h;
    let ticker_core = (sub_scale * 7 + 18).min(h / 6).max(20);
    let ticker_h = ticker_core + trim_h;
    let ticker_top = h.saturating_sub(ticker_h);

    // 1. Top banner + Café Wall trim.
    if y < banner_h {
        if y >= banner_core {
            draw_cafe_wall_row_mono(row, y, w, y - banner_core, phase);
            return row_bytes;
        }
        row.fill(0x00);
        if (w & 7) != 0 && row_bytes > 0 {
            row[row_bytes - 1] |= 0xFFu8 >> (w & 7);
        }
        let title = "OPENDISPLAY";
        let tw = text_width(title, title_scale);
        let tx = 20u16.min(w.saturating_sub(tw) / 2);
        let ty = banner_core.saturating_sub(title_scale * 7) / 2;
        draw_text_row_mono(row, w, title, y, tx, ty, title_scale, false);

        let sub = lines.header_sub.as_str();
        let sw = text_width(sub, sub_scale);
        if w > tx + tw + sw + 32 {
            let sx = w - sw - 20;
            let sy = banner_core.saturating_sub(sub_scale * 7) / 2;
            draw_text_row_mono(row, w, sub, y, sx, sy, sub_scale, false);
        }
        return row_bytes;
    }

    // 2. Bottom Café Wall trim + animated sine-wave ticker.
    if y >= ticker_top {
        let local_y = y - ticker_top;
        if local_y < trim_h {
            draw_cafe_wall_row_mono(row, y, w, local_y, phase.wrapping_add(1));
            return row_bytes;
        }
        row.fill(0xFF);
        let ticker = "*** RODIE PURE RUST // OP-ART DEMOSCENE ***";
        let tw = text_width(ticker, sub_scale);
        let tx = w.saturating_sub(tw) / 2;
        let base_y = ticker_top + trim_h + ticker_core.saturating_sub(sub_scale * 7) / 2;
        let amp: i16 = if ticker_core >= 30 { 6 } else { 3 };
        draw_wave_text_row_mono(row, w, ticker, y, tx, base_y, sub_scale, amp, phase);
        return row_bytes;
    }

    row.fill(0xFF);

    // 3. Middle canvas geometry.
    let mid_top = banner_h;
    let mid_h = ticker_top.saturating_sub(mid_top);
    let wide = w >= 560;
    let split_x = if wide { (w * 42) / 100 } else { 0 };

    let pad: u16 = if wide { 18 } else { 10 };
    let card_x0 = if wide { split_x + pad / 2 } else { pad };
    let card_y0 = mid_top + pad;
    let card_x1 = w.saturating_sub(pad + 6);
    let card_y1 = ticker_top.saturating_sub(pad + 6);
    let has_card = show_card && card_x0 < card_x1 && card_y0 < card_y1;
    let in_card_y = has_card && y >= card_y0 && y <= card_y1;

    let (sphere_cx, sphere_cy, sphere_r): (i32, i32, u32) = if !show_card {
        let cx = if phase == 0 {
            i32::from(w / 2)
        } else {
            i32::from((w * 34) / 100)
        };
        let cy = i32::from(mid_top + mid_h / 2);
        let r = u32::from((w.min(mid_h) * 44) / 100).max(24);
        (cx, cy, r)
    } else if wide {
        let cx = i32::from(split_x / 2);
        let cy = i32::from(mid_top + mid_h / 2);
        let r = u32::from((split_x.min(mid_h) * 42) / 100).max(24);
        (cx, cy, r)
    } else {
        let cx = i32::from(w / 2);
        let cy = i32::from(mid_top + mid_h / 3);
        let r = u32::from((w.min(mid_h) * 30) / 100).max(20);
        (cx, cy, r)
    };

    let (off_bx, off_by): (i32, i32) = match phase % 3 {
        0 => (46, -28),
        1 => (22, 38),
        _ => (-38, 24),
    };
    let moire_bx = sphere_cx + off_bx;
    let moire_by = sphere_cy + off_by;
    let dy_a = i32::from(y) - sphere_cy;
    let dy_b = i32::from(y) - moire_by;

    // Exact sphere chord [sx0, sx1] for this scanline (`isqrt(dx^2 + dy^2) < sphere_r` <=> `dx^2 + dy^2 < sphere_r^2`).
    let dy_a_sq = (dy_a * dy_a) as u32;
    let r_sq = sphere_r * sphere_r;
    let sphere_span = if dy_a_sq < r_sq {
        // Max |dx| with dx^2 <= r_sq - 1 - dy_a_sq.
        let half_w = isqrt_u32(r_sq - 1 - dy_a_sq) as i32;
        let sx0 = (sphere_cx - half_w).max(0) as u16;
        let sx1 = (sphere_cx + half_w).min(i32::from(w) - 1) as u16;
        if sx0 <= sx1 {
            Some((sx0, sx1))
        } else {
            None
        }
    } else {
        None
    };

    // Helper to render Moiré + Sphere on any visible background interval [bx0, bx1].
    let inv_r_q16 = (63u32 << 16) / sphere_r.max(1);
    let roll_x = i32::from(phase) * 9;
    let roll_y = i32::from(phase) * 5;
    let mut render_bg_span = |bx0: u16, bx1: u16| {
        if bx0 > bx1 {
            return;
        }
        match sphere_span {
            Some((sx0, sx1)) if sx0 <= bx1 && sx1 >= bx0 => {
                let s0 = sx0.max(bx0);
                let s1 = sx1.min(bx1);
                if bx0 < s0 {
                    fill_moire_mono_span(row, bx0, s0 - 1, sphere_cx, dy_a, moire_bx, dy_b);
                }
                fill_sphere_mono_span(
                    row, s0, s1, sphere_cx, dy_a, sphere_r, inv_r_q16, roll_x, roll_y, bayer_row,
                );
                if s1 < bx1 {
                    fill_moire_mono_span(row, s1 + 1, bx1, sphere_cx, dy_a, moire_bx, dy_b);
                }
            }
            _ => {
                fill_moire_mono_span(row, bx0, bx1, sphere_cx, dy_a, moire_bx, dy_b);
            }
        }
    };

    if in_card_y {
        // Skip Moiré/sphere math completely behind the opaque floating card!
        if card_x0 > 0 {
            render_bg_span(0, card_x0 - 1);
        }
        if card_x1 + 1 < w {
            render_bg_span(card_x1 + 1, w - 1);
        }
    } else {
        render_bg_span(0, w - 1);
    }

    if !has_card {
        return row_bytes;
    }

    // 4. Floating drop shadow.
    let shadow_off: u16 = 8;
    let sh_x0 = card_x0 + shadow_off;
    let sh_y0 = card_y0 + shadow_off;
    let sh_x1 = (card_x1 + shadow_off).min(w.saturating_sub(1));
    let sh_y1 = (card_y1 + shadow_off).min(ticker_top.saturating_sub(1));
    if y >= sh_y0 && y <= sh_y1 {
        let x_start = if y > card_y1 { sh_x0 } else { card_x1 + 1 };
        for x in x_start..=sh_x1 {
            if bayer_row[usize::from(x & 3)] < 10 {
                set_black_mono(row, x);
            }
        }
    }

    if !in_card_y {
        return row_bytes;
    }

    // Card interior (already white from row.fill(0xFF)).
    if y < card_y0 + 3 || y + 3 > card_y1 {
        fill_mono_span(row, card_x0, card_x1, true);
        return row_bytes;
    }
    fill_mono_span(row, card_x0, (card_x0 + 2).min(card_x1), true);
    fill_mono_span(row, card_x1.saturating_sub(2), card_x1, true);

    if y == card_y0 + 5 || y == card_y1.saturating_sub(5) {
        let ix0 = (card_x0 + 5).min(card_x1);
        let ix1 = card_x1.saturating_sub(5);
        if ix0 <= ix1 {
            fill_mono_span(row, ix0, ix1, true);
        }
        return row_bytes;
    }
    if y > card_y0 + 5 && y < card_y1.saturating_sub(5) {
        if card_x0 + 5 <= card_x1 {
            set_black_mono(row, card_x0 + 5);
        }
        if card_x1 >= 5 {
            set_black_mono(row, card_x1 - 5);
        }
    }

    // Scannable OpenDisplay `/l/` QR code in the card's right side (matching semantic path).
    let card_w = card_x1.saturating_sub(card_x0);
    let card_h = card_y1.saturating_sub(card_y0);
    let mut qr_left_x = card_x1.saturating_sub(8);
    if let Some(qr) = lines.qr.as_ref() {
        let qsize = u16::from(qr.size);
        let quiet: u16 = 2;
        let total_mods = qsize + quiet * 2;
        let max_qr_px = (card_h.saturating_sub(28)).min(card_w / 3);
        let scale = (max_qr_px / total_mods).clamp(2, 4);
        let qr_box = total_mods * scale;
        if card_w >= qr_box + 140 && card_h >= qr_box + 24 {
            let qx0 = card_x1.saturating_sub(qr_box + 14);
            let qy0 = card_y0 + (card_h.saturating_sub(qr_box)) / 2;
            let qx1 = qx0 + qr_box;
            let qy1 = qy0 + qr_box;
            qr_left_x = qx0.saturating_sub(8);
            if y >= qy0 && y < qy1 {
                let rel_y = y - qy0;
                let mod_y = rel_y / scale;
                let qx1_clamped = qx1.min(card_x1);
                if qx0 < qx1_clamped {
                    fill_mono_span(row, qx0, qx1_clamped - 1, false);
                }
                if mod_y >= quiet && mod_y < quiet + qsize {
                    let my = (mod_y - quiet) as u8;
                    for mx in 0..qr.size {
                        if qr.is_dark(mx, my) {
                            let px0 = qx0 + (quiet + u16::from(mx)) * scale;
                            let px1 = (px0 + scale).min(qx1_clamped);
                            if px0 < px1 {
                                fill_mono_span(row, px0, px1 - 1, true);
                            }
                        }
                    }
                }
            }
        }
    }

    // Pairing & telemetry text inside the floating card.
    let inner_x = card_x0 + 18;
    let inner_y = card_y0 + 18;
    let has_key = lines.key_line1.is_some();
    let avail_w = qr_left_x.saturating_sub(inner_x);
    let (mac_scale, body_scale, key_scale) = lines.card_scales(avail_w);
    let step = body_scale * 7 + if has_key { 10 } else { 14 };
    let text_limit = qr_left_x.min(w);

    draw_text_row_mono(
        row,
        text_limit,
        lines.name_line.as_str(),
        y,
        inner_x,
        inner_y,
        body_scale,
        true,
    );
    let div_y = inner_y + body_scale * 7 + 10;
    if y == div_y {
        let dx1 = text_limit.saturating_sub(8).max(inner_x).min(card_x1);
        fill_mono_span(row, inner_x, dx1, true);
    }
    let mac_y = div_y + 12;
    draw_text_row_mono(
        row,
        text_limit,
        lines.mac_line.as_str(),
        y,
        inner_x,
        mac_y,
        mac_scale,
        true,
    );
    let info_y0 = mac_y + mac_scale * 7 + 14;
    draw_text_row_mono(
        row,
        text_limit,
        lines.board_line.as_str(),
        y,
        inner_x,
        info_y0,
        body_scale,
        true,
    );
    draw_text_row_mono(
        row,
        text_limit,
        lines.power_line.as_str(),
        y,
        inner_x,
        info_y0 + step,
        body_scale,
        true,
    );
    draw_text_row_mono(
        row,
        text_limit,
        lines.pair_line.as_str(),
        y,
        inner_x,
        info_y0 + step * 2,
        body_scale,
        true,
    );
    if let (Some(k1), Some(k2)) = (lines.key_line1.as_ref(), lines.key_line2.as_ref()) {
        let key_step = key_scale * 7 + 6;
        let key_y0 = info_y0 + step * 3;
        draw_text_row_mono(
            row,
            text_limit,
            k1.as_str(),
            y,
            inner_x,
            key_y0,
            key_scale,
            true,
        );
        draw_text_row_mono(
            row,
            text_limit,
            k2.as_str(),
            y,
            inner_x,
            key_y0 + key_step,
            key_scale,
            true,
        );
    }

    row_bytes
}

/// Synchronous leaf helper so the temporary `Color` scanline buffer never lives across `.await`.
#[allow(clippy::too_many_arguments)]
fn render_packed_row(
    out: &mut [u8],
    y: u16,
    w: u16,
    h: u16,
    lines: &FormattedLines,
    phase: u8,
    show_card: bool,
    scheme: Option<wire::ColorScheme>,
    plane: usize,
) -> usize {
    if scheme == Some(wire::ColorScheme::Mono) {
        return render_mono_row(out, y, w, h, lines, phase, show_card);
    }
    let mut px = [Color::White; MAX_WIDTH];
    let w_usize = usize::from(w).min(MAX_WIDTH);
    let tier = PaletteTier::from_scheme(scheme);
    render_semantic_row(&mut px[..w_usize], y, w, h, lines, phase, show_card, tier);
    pack_row(scheme, plane, y, &px[..w_usize], out)
}

/// Evaluate one pixel of the mono demoscene boot screen (`true` = black ink, `false` = white paper).
pub fn sample_pixel(x: u16, y: u16, w: u16, h: u16, info: &BootScreenInfo<'_>, phase: u8) -> bool {
    let lines = FormattedLines::from_info(info, w, h);
    let mut row = [0xFFu8; MAX_ROW_BYTES];
    let show_card = info.animate_frames == 0 || phase >= info.animate_frames;
    render_packed_row(
        &mut row,
        y,
        w,
        h,
        &lines,
        phase,
        show_card,
        Some(wire::ColorScheme::Mono),
        0,
    );
    let idx = usize::from(x >> 3);
    if idx >= row.len() {
        return false;
    }
    (row[idx] & (0x80u8 >> (x & 7))) == 0
}

/// Stream rows `start_y..h` of one plane into `sink` using a tiny stack buffer.
#[allow(clippy::too_many_arguments)]
async fn stream_plane_from_row<S: DisplaySink>(
    sink: &mut S,
    w: u16,
    h: u16,
    start_y: u16,
    row_bytes: usize,
    lines: &FormattedLines,
    phase: u8,
    show_card: bool,
    scheme: Option<wire::ColorScheme>,
    plane: usize,
    base_offset: usize,
) -> Result<(), S::Error> {
    let mut row_buf = [0xFFu8; MAX_ROW_BYTES];
    let mut offset = base_offset + usize::from(start_y) * row_bytes;

    for y in start_y..h {
        let len = render_packed_row(
            &mut row_buf,
            y,
            w,
            h,
            lines,
            phase,
            show_card,
            scheme,
            plane,
        );
        sink.write_chunk(offset, &row_buf[..len]).await?;
        offset += len;
    }
    Ok(())
}

/// Stream one full plane (`phase`, `plane`) row-by-row into `sink` using a tiny stack buffer.
#[allow(clippy::too_many_arguments)]
async fn stream_plane<S: DisplaySink>(
    sink: &mut S,
    w: u16,
    h: u16,
    lines: &FormattedLines,
    phase: u8,
    show_card: bool,
    scheme: Option<wire::ColorScheme>,
    plane: usize,
    base_offset: usize,
) -> Result<(), S::Error> {
    let row_bytes = usize::from(w).div_ceil(8).min(MAX_ROW_BYTES);
    stream_plane_from_row(
        sink,
        w,
        h,
        0,
        row_bytes,
        lines,
        phase,
        show_card,
        scheme,
        plane,
        base_offset,
    )
    .await
}

/// Yield once to let a sibling future inside [`join2`] advance (e.g., kick SPI/rail timers).
async fn yield_now() {
    let mut yielded = false;
    poll_fn(|cx| {
        if yielded {
            Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await;
}

/// Allocation-free 2-way concurrent join (`core::future` only, zero external dependencies).
async fn join2<A: Future, B: Future>(a: A, b: B) -> (A::Output, B::Output) {
    let mut a = pin!(a);
    let mut b = pin!(b);
    let mut out_a = None;
    let mut out_b = None;
    poll_fn(|cx| {
        if out_a.is_none() {
            if let Poll::Ready(v) = a.as_mut().poll(cx) {
                out_a = Some(v);
            }
        }
        if out_b.is_none() {
            if let Poll::Ready(v) = b.as_mut().poll(cx) {
                out_b = Some(v);
            }
        }
        if out_a.is_some() && out_b.is_some() {
            Poll::Ready((out_a.take().unwrap(), out_b.take().unwrap()))
        } else {
            Poll::Pending
        }
    })
    .await
}

/// Render rows `0..row_count` into `dst` while yielding every 16 rows so concurrent hardware
/// waits (`begin_frame` rail/reset/0x04 or `refresh` `BUSY`) overlap with CPU scanline math.
#[allow(clippy::too_many_arguments)]
async fn render_rows_into_async(
    dst: &mut [u8],
    row_bytes: usize,
    w: u16,
    h: u16,
    row_count: u16,
    lines: &FormattedLines,
    phase: u8,
    show_card: bool,
    scheme: Option<wire::ColorScheme>,
    plane: usize,
) {
    let limit = row_count.min(h);
    for y in 0..limit {
        if (y & 15) == 0 {
            yield_now().await;
        }
        let off = usize::from(y) * row_bytes;
        if let Some(row_dst) = dst.get_mut(off..off + row_bytes) {
            render_packed_row(row_dst, y, w, h, lines, phase, show_card, scheme, plane);
        }
    }
}

/// Render an entire plane into `dst` while yielding every 16 rows so concurrent hardware
/// waits (`begin_frame` rail/reset/0x04 or `refresh` `BUSY`) overlap with CPU scanline math.
#[allow(clippy::too_many_arguments)]
async fn render_plane_into_async(
    dst: &mut [u8],
    row_bytes: usize,
    w: u16,
    h: u16,
    lines: &FormattedLines,
    phase: u8,
    show_card: bool,
    scheme: Option<wire::ColorScheme>,
    plane: usize,
) {
    render_rows_into_async(
        dst, row_bytes, w, h, h, lines, phase, show_card, scheme, plane,
    )
    .await;
}

/// Render the shared op-art demoscene OpenDisplay boot screen into any [`DisplaySink`].
///
/// Streams row-by-row with zero heap and a tiny 512 B stack row buffer. To overlap CPU
/// rendering with `begin_frame()` / `refresh()` `BUSY` waits and eliminate re-rendering
/// `OLD` planes on animated Mono panels, call [`render_boot_screen_with_scratch`] with a
/// caller-owned `2 * plane_len` scratch buffer.
pub async fn render_boot_screen<S: DisplaySink>(
    sink: &mut S,
    display: DisplayConfiguration,
    info: &BootScreenInfo<'_>,
) -> Result<(), S::Error> {
    render_boot_screen_with_scratch(sink, display, info, &mut []).await
}

/// Render the shared op-art demoscene OpenDisplay boot screen using an optional caller-owned
/// `scratch` buffer to hide CPU scanline math inside panel `begin_frame()` and `refresh()` waits.
///
/// - When `animate_partial == true` and `scratch.len() >= 2 * plane_len`, uses a ping-pong
///   double-buffer pipeline:
///   - Frame 0 math overlaps with `begin_frame()` (`power_on` + reset + `0x04` `BUSY`).
///   - Frame `k` math overlaps with Frame `k - 1`'s `refresh()` `BUSY` wait, and `OLD` planes
///     are reused directly from the opposite ping-pong buffer (zero re-rendering!).
/// - Otherwise falls back cleanly to the zero-RAM 512 B scanline streaming path.
pub async fn render_boot_screen_with_scratch<S: DisplaySink>(
    sink: &mut S,
    display: DisplayConfiguration,
    info: &BootScreenInfo<'_>,
    scratch: &mut [u8],
) -> Result<(), S::Error> {
    let w = display.width;
    let h = display.height;
    let scheme = wire::ColorScheme::from_wire(u32::from(display.color_scheme));
    let bits_per_pixel: usize = match scheme {
        Some(wire::ColorScheme::Bwry) => 2,
        Some(
            wire::ColorScheme::Bwgbry | wire::ColorScheme::Gray16 | wire::ColorScheme::SevenColor,
        ) => 4,
        _ => 1,
    };
    let row_bytes = (usize::from(w) * bits_per_pixel).div_ceil(8);
    if w == 0 || h == 0 || usize::from(w) > MAX_WIDTH || row_bytes > MAX_ROW_BYTES {
        return Ok(());
    }

    let lines = FormattedLines::from_info(info, w, h);
    let plane_len = row_bytes * usize::from(h);
    let animate_partial = display.supports_partial
        && scheme == Some(wire::ColorScheme::Mono)
        && info.animate_frames > 0;

    // Fast ping-pong overlapped path when caller supplies 2 full planes of scratch RAM.
    if animate_partial && scratch.len() >= plane_len * 2 {
        let (buf_a, rest) = scratch.split_at_mut(plane_len);
        let buf_b = &mut rest[..plane_len];

        // Frame 0: overlap Frame 0 CPU math with begin_frame() (rail settle + reset + 0x04 BUSY).
        sink.set_keep_awake(true);
        sink.select_drive_mode(None);
        let (bf_res, ()) = join2(
            sink.begin_frame(display, None),
            render_plane_into_async(buf_a, row_bytes, w, h, &lines, 0, false, scheme, 0),
        )
        .await;
        if let Err(err) = bf_res {
            sink.set_keep_awake(false);
            return Err(err);
        }
        if let Err(err) = sink.write_chunk(0, buf_a).await {
            sink.set_keep_awake(false);
            return Err(err);
        }

        // Overlap Frame 1 CPU math inside Frame 0's ~3.9 s Full refresh BUSY wait!
        let f1_show_card = info.animate_frames == 1;
        let (rf_res, ()) = join2(
            sink.refresh(RefreshMode::Full),
            render_plane_into_async(buf_b, row_bytes, w, h, &lines, 1, f1_show_card, scheme, 0),
        )
        .await;
        if let Err(err) = rf_res {
            sink.set_keep_awake(false);
            return Err(err);
        }

        let full_rect = PartialRect { x: 0, y: 0, w, h };
        // Ping-pong: `a_is_old == true` means `buf_a` holds OLD (frame - 1) and `buf_b` holds NEW (frame).
        let mut a_is_old = true;
        for frame in 1..=info.animate_frames {
            let is_last = frame == info.animate_frames;
            sink.set_keep_awake(!is_last);
            sink.select_drive_mode(None);
            if sink.begin_frame(display, Some(full_rect)).await.is_err() {
                sink.abort().await;
                break;
            }
            let (old_buf, new_buf): (&[u8], &[u8]) = if a_is_old {
                (buf_a, buf_b)
            } else {
                (buf_b, buf_a)
            };
            if sink.write_chunk(0, old_buf).await.is_err()
                || sink.write_chunk(plane_len, new_buf).await.is_err()
            {
                sink.abort().await;
                break;
            }
            if is_last {
                if sink.refresh(RefreshMode::Partial).await.is_err() {
                    sink.abort().await;
                    break;
                }
            } else {
                // Overlap next frame's CPU math inside this frame's ~1.0 s Partial refresh BUSY wait!
                let next_phase = frame + 1;
                let next_show_card = next_phase == info.animate_frames;
                let next_dst = if a_is_old { &mut *buf_a } else { &mut *buf_b };
                let (rf_res, ()) = join2(
                    sink.refresh(RefreshMode::Partial),
                    render_plane_into_async(
                        next_dst,
                        row_bytes,
                        w,
                        h,
                        &lines,
                        next_phase,
                        next_show_card,
                        scheme,
                        0,
                    ),
                )
                .await;
                if rf_res.is_err() {
                    sink.abort().await;
                    break;
                }
                a_is_old = !a_is_old;
            }
        }
        sink.set_keep_awake(false);
        return Ok(());
    }

    // Single-plane overlapped path when caller supplies 1 full plane of scratch RAM (48 KiB on 800x480):
    // hides Frame 0 math inside `begin_frame()` and every subsequent `NEW` plane inside the previous
    // frame's `refresh()` BUSY wait while keeping ~87 KiB of stack headroom on nRF52840.
    if animate_partial && scratch.len() >= plane_len {
        let buf = &mut scratch[..plane_len];

        sink.set_keep_awake(true);
        sink.select_drive_mode(None);
        let (bf_res, ()) = join2(
            sink.begin_frame(display, None),
            render_plane_into_async(buf, row_bytes, w, h, &lines, 0, false, scheme, 0),
        )
        .await;
        if let Err(err) = bf_res {
            sink.set_keep_awake(false);
            return Err(err);
        }
        if let Err(err) = sink.write_chunk(0, buf).await {
            sink.set_keep_awake(false);
            return Err(err);
        }

        let f1_show_card = info.animate_frames == 1;
        let (rf_res, ()) = join2(
            sink.refresh(RefreshMode::Full),
            render_plane_into_async(buf, row_bytes, w, h, &lines, 1, f1_show_card, scheme, 0),
        )
        .await;
        if let Err(err) = rf_res {
            sink.set_keep_awake(false);
            return Err(err);
        }

        let full_rect = PartialRect { x: 0, y: 0, w, h };
        for frame in 1..=info.animate_frames {
            let is_last = frame == info.animate_frames;
            sink.set_keep_awake(!is_last);
            sink.select_drive_mode(None);
            if sink.begin_frame(display, Some(full_rect)).await.is_err() {
                sink.abort().await;
                break;
            }
            if stream_plane(sink, w, h, &lines, frame - 1, false, scheme, 0, 0)
                .await
                .is_err()
                || sink.write_chunk(plane_len, buf).await.is_err()
            {
                sink.abort().await;
                break;
            }
            if is_last {
                if sink.refresh(RefreshMode::Partial).await.is_err() {
                    sink.abort().await;
                    break;
                }
            } else {
                let next_phase = frame + 1;
                let next_show_card = next_phase == info.animate_frames;
                let (rf_res, ()) = join2(
                    sink.refresh(RefreshMode::Partial),
                    render_plane_into_async(
                        buf,
                        row_bytes,
                        w,
                        h,
                        &lines,
                        next_phase,
                        next_show_card,
                        scheme,
                        0,
                    ),
                )
                .await;
                if rf_res.is_err() {
                    sink.abort().await;
                    break;
                }
            }
        }
        sink.set_keep_awake(false);
        return Ok(());
    }

    // Strip-overlapped streaming path (works with any scratch >= 1 row, e.g. 16 KiB = 160 rows):
    // kicks off `begin_frame()` hardware init BEFORE calculations and pre-renders the leading
    // strip concurrently with panel rail/reset/0x04 init on every frame.
    let strip_rows = (scratch.len() / row_bytes).min(usize::from(h)) as u16;
    let strip_bytes = usize::from(strip_rows) * row_bytes;

    // Frame 0: full crisp baseline (hide card only when partial frames will reveal it!).
    // Keep the panel rail awake across consecutive boot frames to avoid redundant rail/sleep cycles.
    let f0_show_card = !animate_partial;
    sink.set_keep_awake(animate_partial);
    sink.select_drive_mode(None);
    if strip_rows > 0 {
        let strip = &mut scratch[..strip_bytes];
        let (bf_res, ()) = join2(
            sink.begin_frame(display, None),
            render_rows_into_async(
                strip,
                row_bytes,
                w,
                h,
                strip_rows,
                &lines,
                0,
                f0_show_card,
                scheme,
                0,
            ),
        )
        .await;
        if let Err(err) = bf_res {
            sink.set_keep_awake(false);
            return Err(err);
        }
        if let Err(err) = sink.write_chunk(0, strip).await {
            sink.set_keep_awake(false);
            return Err(err);
        }
    } else if let Err(err) = sink.begin_frame(display, None).await {
        sink.set_keep_awake(false);
        return Err(err);
    }
    let f0_stream = match scheme {
        Some(wire::ColorScheme::Bwr | wire::ColorScheme::Bwy | wire::ColorScheme::Gray4) => {
            match stream_plane_from_row(
                sink,
                w,
                h,
                strip_rows,
                row_bytes,
                &lines,
                0,
                f0_show_card,
                scheme,
                0,
                0,
            )
            .await
            {
                Ok(()) => {
                    stream_plane_from_row(
                        sink,
                        w,
                        h,
                        0,
                        row_bytes,
                        &lines,
                        0,
                        f0_show_card,
                        scheme,
                        1,
                        plane_len,
                    )
                    .await
                }
                Err(err) => Err(err),
            }
        }
        _ => {
            stream_plane_from_row(
                sink,
                w,
                h,
                strip_rows,
                row_bytes,
                &lines,
                0,
                f0_show_card,
                scheme,
                0,
                0,
            )
            .await
        }
    };
    if let Err(err) = f0_stream {
        sink.set_keep_awake(false);
        return Err(err);
    }
    if let Err(err) = sink.refresh(RefreshMode::Full).await {
        sink.set_keep_awake(false);
        return Err(err);
    }

    // Frames 1..=animate_frames: non-blinking 2-plane differential partial animation!
    if animate_partial {
        let full_rect = PartialRect { x: 0, y: 0, w, h };
        for frame in 1..=info.animate_frames {
            let prev_show_card = false;
            let cur_show_card = frame == info.animate_frames;
            // Allow the final frame's refresh() to run sleep + rail power-off cleanly.
            sink.set_keep_awake(!cur_show_card);
            sink.select_drive_mode(None);
            let old_start_y = if strip_rows > 0 {
                let strip = &mut scratch[..strip_bytes];
                let (bf_res, ()) = join2(
                    sink.begin_frame(display, Some(full_rect)),
                    render_rows_into_async(
                        strip,
                        row_bytes,
                        w,
                        h,
                        strip_rows,
                        &lines,
                        frame - 1,
                        prev_show_card,
                        scheme,
                        0,
                    ),
                )
                .await;
                if bf_res.is_err() || sink.write_chunk(0, strip).await.is_err() {
                    sink.abort().await;
                    break;
                }
                strip_rows
            } else {
                if sink.begin_frame(display, Some(full_rect)).await.is_err() {
                    sink.abort().await;
                    break;
                }
                0
            };
            if stream_plane_from_row(
                sink,
                w,
                h,
                old_start_y,
                row_bytes,
                &lines,
                frame - 1,
                prev_show_card,
                scheme,
                0,
                0,
            )
            .await
            .is_err()
                || stream_plane_from_row(
                    sink,
                    w,
                    h,
                    0,
                    row_bytes,
                    &lines,
                    frame,
                    cur_show_card,
                    scheme,
                    0,
                    plane_len,
                )
                .await
                .is_err()
            {
                sink.abort().await;
                break;
            }
            if sink.refresh(RefreshMode::Partial).await.is_err() {
                sink.abort().await;
                break;
            }
        }
        sink.set_keep_awake(false);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct CountingSink {
        begins: usize,
        refreshes: usize,
        bytes_written: usize,
        modes: [Option<RefreshMode>; 8],
    }

    impl CountingSink {
        const fn new() -> Self {
            Self {
                begins: 0,
                refreshes: 0,
                bytes_written: 0,
                modes: [None; 8],
            }
        }
    }

    impl DisplaySink for CountingSink {
        type Error = ();

        async fn begin_frame(
            &mut self,
            _display: DisplayConfiguration,
            _partial_rect: Option<PartialRect>,
        ) -> Result<(), Self::Error> {
            self.begins += 1;
            Ok(())
        }

        async fn write_chunk(&mut self, _offset: usize, packed: &[u8]) -> Result<(), Self::Error> {
            self.bytes_written += packed.len();
            Ok(())
        }

        async fn refresh(&mut self, mode: RefreshMode) -> Result<(), Self::Error> {
            if self.refreshes < self.modes.len() {
                self.modes[self.refreshes] = Some(mode);
            }
            self.refreshes += 1;
            Ok(())
        }

        async fn abort(&mut self) {}
    }

    #[test]
    fn ring_stepper_matches_exact_isqrt_across_scanline() {
        for &cy in &[0i32, 17, 137, 240] {
            let mut stepper = RingStepper::new(313, cy);
            for x in 0..800i32 {
                let (dx, r) = stepper.step();
                assert_eq!(dx, x - 313);
                let expected = isqrt_u32(((x - 313) * (x - 313) + cy * cy) as u32);
                assert_eq!(r, expected, "mismatch at x={x}, dy={cy}");
            }
        }
    }

    #[test]
    fn demoscene_pixels_render_and_animate_between_phases() {
        let info = BootScreenInfo {
            name: "OD-nRF52",
            mac: [0xDF, 0xB0, 0x9C, 0xDF, 0x9D, 0x48],
            board: "en04",
            target: "nRF52840",
            fw_version: "3.0",
            battery_mv: 4100,
            temperature_half_c: 53,
            usb_powered: true,
            charging: false,
            animate_frames: 2,
            boot_key: Some([
                0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD,
                0xEE, 0xFF,
            ]),
            tag_type: 0,
            manufacturer_id: 0,
        };
        let lines = FormattedLines::from_info(&info, 800, 480);
        let mut r0 = [Color::White; 800];
        let mut r1 = [Color::White; 800];
        let mut r2 = [Color::White; 800];
        let mut black_p0 = 0usize;
        let mut diff_p0_p1 = 0usize;
        let mut diff_p1_p2 = 0usize;
        for y in (0..480u16).step_by(4) {
            render_semantic_row(&mut r0, y, 800, 480, &lines, 0, false, PaletteTier::Mono);
            render_semantic_row(&mut r1, y, 800, 480, &lines, 1, false, PaletteTier::Mono);
            render_semantic_row(&mut r2, y, 800, 480, &lines, 2, true, PaletteTier::Mono);
            for x in (0..800usize).step_by(4) {
                let p0 = r0[x] != Color::White;
                let p1 = r1[x] != Color::White;
                let p2 = r2[x] != Color::White;
                if p0 {
                    black_p0 += 1;
                }
                if p0 != p1 {
                    diff_p0_p1 += 1;
                }
                if p1 != p2 {
                    diff_p1_p2 += 1;
                }
            }
        }
        assert!(black_p0 > 1000, "boot screen should draw substantial ink");
        assert!(
            diff_p0_p1 > 200,
            "moiré and rolling sphere should animate between frame 0 and 1"
        );
        assert!(
            diff_p1_p2 > 200,
            "card reveal and phase 2 should differ cleanly from phase 1"
        );
    }

    fn block_on_ready<F: core::future::Future>(fut: F) -> F::Output {
        use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
        const VTABLE: RawWakerVTable =
            RawWakerVTable::new(|p| RawWaker::new(p, &VTABLE), |_| {}, |_| {}, |_| {});
        let waker = unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) };
        let mut cx = Context::from_waker(&waker);
        let mut fut = core::pin::pin!(fut);
        for _ in 0..10_000 {
            if let Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
                return out;
            }
        }
        panic!("CountingSink future did not complete within 10,000 polls");
    }

    #[test]
    fn render_boot_screen_with_scratch_matches_streaming_bytes_and_modes() {
        let info = BootScreenInfo {
            name: "OD-nRF52",
            mac: [0xDF, 0xB0, 0x9C, 0xDF, 0x9D, 0x48],
            board: "en04",
            target: "nRF52840",
            fw_version: "3.0",
            battery_mv: 4100,
            temperature_half_c: 53,
            usb_powered: true,
            charging: false,
            animate_frames: 2,
            boot_key: Some([
                0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD,
                0xEE, 0xFF,
            ]),
            tag_type: 0,
            manufacturer_id: 0,
        };
        let display = DisplayConfiguration {
            width: 800,
            height: 480,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: true,
        };
        let mut scratch = [0u8; 96_000];
        let mut sink = CountingSink::new();
        block_on_ready(render_boot_screen_with_scratch(
            &mut sink,
            display,
            &info,
            &mut scratch,
        ))
        .unwrap();
        assert_eq!(sink.begins, 3);
        assert_eq!(sink.refreshes, 3);
        assert_eq!(sink.modes[0], Some(RefreshMode::Full));
        assert_eq!(sink.modes[1], Some(RefreshMode::Partial));
        assert_eq!(sink.modes[2], Some(RefreshMode::Partial));
        assert_eq!(sink.bytes_written, 48_000 + 2 * 96_000);
    }

    #[test]
    fn render_boot_screen_emits_full_then_two_partial_planes() {
        let info = BootScreenInfo {
            name: "OD-nRF52",
            mac: [0xDF, 0xB0, 0x9C, 0xDF, 0x9D, 0x48],
            board: "en04",
            target: "nRF52840",
            fw_version: "3.0",
            battery_mv: 4100,
            temperature_half_c: 53,
            usb_powered: true,
            charging: false,
            animate_frames: 2,
            boot_key: Some([
                0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD,
                0xEE, 0xFF,
            ]),
            tag_type: 0,
            manufacturer_id: 0,
        };
        let display = DisplayConfiguration {
            width: 800,
            height: 480,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: true,
        };
        let mut sink = CountingSink::new();
        block_on_ready(render_boot_screen(&mut sink, display, &info)).unwrap();
        // 1 full (48,000 B) + 2 partial x 2 planes (2 * 96,000 B) = 240,000 B
        assert_eq!(sink.begins, 3);
        assert_eq!(sink.refreshes, 3);
        assert_eq!(sink.modes[0], Some(RefreshMode::Full));
        assert_eq!(sink.modes[1], Some(RefreshMode::Partial));
        assert_eq!(sink.modes[2], Some(RefreshMode::Partial));
        assert_eq!(sink.bytes_written, 48_000 + 2 * 96_000);
    }

    #[test]
    fn mono_fast_path_matches_semantic_renderer_pixel_for_pixel() {
        let info = BootScreenInfo {
            name: "OD-nRF52",
            mac: [0xDF, 0xB0, 0x9C, 0xDF, 0x9D, 0x48],
            board: "en04",
            target: "nRF52840",
            fw_version: "3.0",
            battery_mv: 4100,
            temperature_half_c: 53,
            usb_powered: true,
            charging: false,
            animate_frames: 2,
            boot_key: Some([
                0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD,
                0xEE, 0xFF,
            ]),
            tag_type: 0,
            manufacturer_id: 0,
        };
        let lines = FormattedLines::from_info(&info, 800, 480);
        let mut fast = [0xFFu8; MAX_ROW_BYTES];
        let mut ref_px = [Color::White; MAX_WIDTH];
        let mut ref_packed = [0xFFu8; MAX_ROW_BYTES];
        for (phase, show_card) in [(0u8, false), (1u8, false), (2u8, true)] {
            for y in 0..480u16 {
                let n_fast = render_mono_row(&mut fast, y, 800, 480, &lines, phase, show_card);
                render_semantic_row(
                    &mut ref_px[..800],
                    y,
                    800,
                    480,
                    &lines,
                    phase,
                    show_card,
                    PaletteTier::Mono,
                );
                let n_ref = pack_row(
                    Some(wire::ColorScheme::Mono),
                    0,
                    y,
                    &ref_px[..800],
                    &mut ref_packed,
                );
                assert_eq!(n_fast, n_ref);
                assert_eq!(
                    &fast[..n_fast],
                    &ref_packed[..n_ref],
                    "pixel mismatch at phase={phase} show_card={show_card} y={y}"
                );
            }
        }
    }

    #[test]
    fn render_boot_screen_emits_two_distinct_gray4_planes() {
        let pixels = [Color::White, Color::Gray, Color::Red, Color::Black];
        let mut p0 = [0u8; 1];
        let mut p1 = [0u8; 1];
        pack_row(Some(wire::ColorScheme::Gray4), 0, 0, &pixels, &mut p0);
        pack_row(Some(wire::ColorScheme::Gray4), 1, 0, &pixels, &mut p1);
        // White=0b11, Gray=0b01, Accent=0b10, Black=0b00 (trailing bits remain 1).
        assert_eq!(p0[0] & 0xF0, 0b1100_0000);
        assert_eq!(p1[0] & 0xF0, 0b1010_0000);

        let info = BootScreenInfo {
            name: "OD-G4",
            mac: [0x11, 0x22, 0x33, 0x44, 0x55, 0x66],
            board: "en04",
            target: "nRF52840",
            fw_version: "3.0",
            battery_mv: 4150,
            temperature_half_c: 48,
            usb_powered: false,
            charging: false,
            animate_frames: 2,
            boot_key: None,
            tag_type: 0,
            manufacturer_id: 0,
        };
        let display = DisplayConfiguration {
            width: 128,
            height: 64,
            color_scheme: wire::ColorScheme::Gray4 as u8,
            supports_partial: true,
        };
        let mut sink = CountingSink::new();
        block_on_ready(render_boot_screen(&mut sink, display, &info)).unwrap();
        let plane_len = (128 / 8) * 64;
        assert_eq!(sink.begins, 1);
        assert_eq!(sink.refreshes, 1);
        assert_eq!(sink.modes[0], Some(RefreshMode::Full));
        assert_eq!(sink.bytes_written, plane_len * 2);
    }

    #[test]
    fn render_boot_screen_emits_full_4bpp_spectra6_frame() {
        let info = BootScreenInfo {
            name: "OD-S6",
            mac: [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF],
            board: "spectra6",
            target: "nRF52840",
            fw_version: "3.0",
            battery_mv: 4150,
            temperature_half_c: 48,
            usb_powered: false,
            charging: false,
            animate_frames: 2,
            boot_key: None,
            tag_type: 0,
            manufacturer_id: 0,
        };
        let display = DisplayConfiguration {
            width: 800,
            height: 480,
            color_scheme: wire::ColorScheme::Bwgbry as u8,
            supports_partial: false,
        };
        let mut sink = CountingSink::new();
        block_on_ready(render_boot_screen(&mut sink, display, &info)).unwrap();
        // 800x480 @ 4bpp = 192,000 B in a single Full refresh.
        assert_eq!(sink.begins, 1);
        assert_eq!(sink.refreshes, 1);
        assert_eq!(sink.modes[0], Some(RefreshMode::Full));
        assert_eq!(sink.bytes_written, 192_000);
    }

    #[test]
    fn boot_qr_url_and_setup_url_match_security_v2_vectors() {
        let mut buf = [0u8; 96];
        // SECURITY_V2.md §7.8.1 normative vectors U1–U4.
        assert_eq!(
            format_setup_qr_url(
                1,
                [0, 0, 0, 0x1A, 0x2B, 0x3C],
                3,
                "3.0.0",
                16,
                10,
                2,
                &mut buf
            ),
            "https://opendisplay.org/l/?f=1&k=1&i=1A2B3C&t=3&v=3.0.0&b=16&d=10&p=2"
        );
        assert_eq!(
            format_setup_qr_url(
                2,
                [0, 0, 0, 0x00, 0xAB, 0xCD],
                1,
                "3.0.0",
                0,
                0,
                0,
                &mut buf
            ),
            "https://opendisplay.org/l/?f=1&k=2&i=00ABCD&t=1&v=3.0.0"
        );
        assert_eq!(
            format_setup_qr_url(
                2,
                [0, 0, 0, 0xFF, 0xFF, 0xFF],
                99,
                "255.255.255",
                9999,
                9999,
                9999,
                &mut buf
            ),
            "https://opendisplay.org/l/?f=1&k=2&i=FFFFFF&t=99&v=255.255.255&b=9999&d=9999&p=9999"
        );
        assert_eq!(
            format_setup_qr_url(
                1,
                [0, 0, 0, 0x00, 0x00, 0x01],
                5,
                "3.1.12",
                10000,
                0,
                7,
                &mut buf
            ),
            "https://opendisplay.org/l/?f=1&k=1&i=000001&t=5&v=3.1.12&p=7"
        );

        // Normal 23-byte `/l/` base64url payload is always 27 + 31 = 58 bytes and encodes into a QR matrix.
        let key = [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF, 0x10, 0x32, 0x54, 0x76, 0x98, 0xBA,
            0xDC, 0xFE,
        ];
        let url = format_boot_qr_url(
            [0x16, 0x63, 0x93, 0xF6, 0x8F, 0xA5],
            0,
            0,
            Some(key),
            &mut buf,
        );
        assert_eq!(url.len(), 27 + 31);
        assert!(url.starts_with("https://opendisplay.org/l/?"));
        assert!(!url.contains('='));
        let qr = BootQrMatrix::encode(url).expect("QR v1..v6 must encode 58-byte /l/ URL");
        assert!(qr.size >= 29 && qr.size <= 41);

        let mut hex = [0u8; 32];
        assert_eq!(
            format_boot_key_hex(&key, &mut hex),
            "0123456789ABCDEF1032547698BADCFE"
        );
    }
}
