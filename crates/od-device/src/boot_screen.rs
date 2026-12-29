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
use od_imaging::ColorScheme;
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
    const fn from_scheme(scheme: ColorScheme) -> Self {
        match scheme {
            ColorScheme::BwrDualPlane => Self::Bwr,
            ColorScheme::BwyDualPlane => Self::Bwy,
            ColorScheme::Bwry2Bpp => Self::Bwry,
            ColorScheme::Spectra6Nibble | ColorScheme::SevenColor => Self::Spectra6,
            ColorScheme::Mono1Bpp | ColorScheme::Gray4Bpp2 | ColorScheme::Gray16Bpp4 => Self::Mono,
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
        let dx = -cx;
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

#[allow(clippy::too_many_arguments)]
fn render_top_banner_row(
    row: &mut [Color],
    y: u16,
    w: u16,
    banner_core: u16,
    title_scale: u16,
    sub_scale: u16,
    lines: &FormattedLines,
    phase: u8,
    tier: PaletteTier,
) {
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
}

#[allow(clippy::too_many_arguments)]
fn render_bottom_ticker_row(
    row: &mut [Color],
    y: u16,
    w: u16,
    ticker_top: u16,
    trim_h: u16,
    ticker_core: u16,
    sub_scale: u16,
    phase: u8,
    tier: PaletteTier,
) {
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
}

#[allow(clippy::too_many_arguments)]
fn render_opart_canvas_row(
    row: &mut [Color],
    y: u16,
    w: u16,
    mid_top: u16,
    mid_h: u16,
    wide: bool,
    split_x: u16,
    phase: u8,
    show_card: bool,
    bayer_row: [u8; 4],
    tier: PaletteTier,
) {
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
}

#[allow(clippy::too_many_arguments)]
fn render_card_qr_row(
    row: &mut [Color],
    y: u16,
    card_x0: u16,
    card_y0: u16,
    card_x1: u16,
    card_y1: u16,
    cx1: usize,
    qr: Option<&BootQrMatrix>,
) -> u16 {
    let default_left = card_x1.saturating_sub(8);
    let Some(qr) = qr else {
        return default_left;
    };
    let card_w = card_x1.saturating_sub(card_x0);
    let card_h = card_y1.saturating_sub(card_y0);
    let qsize = u16::from(qr.size);
    let quiet: u16 = 2; // 2-module quiet zone on each side (plus card white padding)
    let total_mods = qsize + quiet * 2;
    // Pick largest integer module scale (2..=4 px) that fits inside the card cleanly.
    let max_qr_px = (card_h.saturating_sub(28)).min(card_w / 3);
    let scale = (max_qr_px / total_mods).clamp(2, 4);
    let qr_box = total_mods * scale;
    if card_w < qr_box + 140 || card_h < qr_box + 24 {
        return default_left;
    }

    let qx0 = card_x1.saturating_sub(qr_box + 14);
    let qy0 = card_y0 + (card_h.saturating_sub(qr_box)) / 2;
    let qx1 = qx0 + qr_box;
    let qy1 = qy0 + qr_box;
    let qr_left_x = qx0.saturating_sub(8);
    if y < qy0 || y >= qy1 {
        return qr_left_x;
    }

    let mod_y = (y - qy0) / scale;
    let qx0_u = usize::from(qx0);
    let qx1_u = usize::from(qx1).min(cx1);
    row[qx0_u..qx1_u].fill(Color::White);
    if mod_y < quiet || mod_y >= quiet + qsize {
        return qr_left_x;
    }
    let my = (mod_y - quiet) as u8;
    for mx in 0..qr.size {
        if !qr.is_dark(mx, my) {
            continue;
        }
        let px0 = usize::from(qx0 + (quiet + u16::from(mx)) * scale);
        let px1 = (px0 + usize::from(scale)).min(qx1_u);
        if px0 < px1 {
            row[px0..px1].fill(Color::Black);
        }
    }
    qr_left_x
}

#[allow(clippy::too_many_arguments)]
fn render_floating_card_row(
    row: &mut [Color],
    y: u16,
    w: u16,
    mid_top: u16,
    ticker_top: u16,
    wide: bool,
    split_x: u16,
    lines: &FormattedLines,
    bayer_row: [u8; 4],
    tier: PaletteTier,
) {
    let w_usize = row.len();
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

    let qr_left_x = render_card_qr_row(
        row,
        y,
        card_x0,
        card_y0,
        card_x1,
        card_y1,
        cx1,
        lines.qr.as_ref(),
    );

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

    if y < banner_h {
        render_top_banner_row(
            row,
            y,
            w,
            banner_core,
            title_scale,
            sub_scale,
            lines,
            phase,
            tier,
        );
        return;
    }
    if y >= ticker_top {
        render_bottom_ticker_row(
            row,
            y,
            w,
            ticker_top,
            trim_h,
            ticker_core,
            sub_scale,
            phase,
            tier,
        );
        return;
    }

    let mid_top = banner_h;
    let mid_h = ticker_top.saturating_sub(mid_top);
    let wide = w >= 560;
    let split_x = if wide { (w * 42) / 100 } else { 0 };
    render_opart_canvas_row(
        row, y, w, mid_top, mid_h, wide, split_x, phase, show_card, bayer_row, tier,
    );
    if show_card {
        render_floating_card_row(
            row, y, w, mid_top, ticker_top, wide, split_x, lines, bayer_row, tier,
        );
    }
}

/// Canonical white palette index used to pad trailing sub-byte slots in `od_imaging`.
#[inline(always)]
const fn white_pad_index(scheme: ColorScheme) -> u8 {
    match scheme {
        ColorScheme::Gray4Bpp2 => 0,
        ColorScheme::Gray16Bpp4 => 15,
        _ => 1,
    }
}

/// Map a semantic boot-screen [`Color`] at `(x, y)` to its canonical `od-imaging` palette index.
#[inline(always)]
const fn semantic_palette_index(scheme: ColorScheme, color: Color, x: usize, y: u16) -> u8 {
    let dither_white = ((x ^ (y as usize)) & 1) != 0;
    match scheme {
        ColorScheme::Mono1Bpp => match color {
            Color::White => 1,
            Color::Gray => dither_white as u8,
            _ => 0,
        },
        ColorScheme::BwrDualPlane => match color {
            Color::Black => 0,
            Color::Red => 2,
            Color::Gray => dither_white as u8,
            _ => 1,
        },
        ColorScheme::BwyDualPlane => match color {
            Color::White => 1,
            Color::Yellow => 2,
            Color::Gray => dither_white as u8,
            _ => 0,
        },
        ColorScheme::Bwry2Bpp => match color {
            Color::Black => 0,
            Color::White => 1,
            Color::Yellow => 2,
            Color::Red => 3,
            Color::Gray => dither_white as u8,
            _ => 0,
        },
        ColorScheme::Spectra6Nibble => match color {
            Color::Black => 0,
            Color::White => 1,
            Color::Yellow => 2,
            Color::Red => 3,
            Color::Blue => 4,
            Color::Green => 5,
            Color::Gray => dither_white as u8,
        },
        ColorScheme::SevenColor => match color {
            Color::Black => 0,
            Color::White => 1,
            Color::Green => 2,
            Color::Blue => 3,
            Color::Red => 4,
            Color::Yellow => 5,
            Color::Gray => dither_white as u8,
        },
        ColorScheme::Gray4Bpp2 => match color {
            Color::White => 0,
            Color::Gray => 1,
            Color::Black => 3,
            _ => 2,
        },
        ColorScheme::Gray16Bpp4 => match color {
            Color::Black => 0,
            Color::Gray => 8,
            Color::White => 15,
            _ => 4,
        },
    }
}

/// Pack a semantic `Color` scanline into wire bytes for `scheme` / `plane` via `od-imaging`.
fn pack_semantic_row(
    scheme: ColorScheme,
    plane: usize,
    y: u16,
    pixels: &[Color],
    out: &mut [u8],
) -> usize {
    scheme.pack_row_plane_by(plane, pixels.len(), white_pad_index(scheme), out, |x| {
        semantic_palette_index(scheme, pixels[x], x, y)
    })
}

/// Renders and packs a single row using a fixed stack buffer sized to `CAP` (`<= MAX_WIDTH`).
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn render_packed_row_cap<const CAP: usize>(
    out: &mut [u8],
    y: u16,
    w: u16,
    h: u16,
    lines: &FormattedLines,
    phase: u8,
    show_card: bool,
    scheme: ColorScheme,
    plane: usize,
) -> usize {
    let mut px = [Color::White; CAP];
    let w_usize = usize::from(w).min(CAP);
    let tier = PaletteTier::from_scheme(scheme);
    render_semantic_row(&mut px[..w_usize], y, w, h, lines, phase, show_card, tier);
    pack_semantic_row(scheme, plane, y, &px[..w_usize], out)
}

/// Synchronous leaf helper so the temporary `Color` scanline buffer never lives across `.await`.
/// Dispatches to the smallest stack tier (`256`, `512`, or `MAX_WIDTH`) covering `w`.
#[allow(clippy::too_many_arguments)]
fn render_packed_row(
    out: &mut [u8],
    y: u16,
    w: u16,
    h: u16,
    lines: &FormattedLines,
    phase: u8,
    show_card: bool,
    scheme: ColorScheme,
    plane: usize,
) -> usize {
    if usize::from(w) <= 256 {
        render_packed_row_cap::<256>(out, y, w, h, lines, phase, show_card, scheme, plane)
    } else if usize::from(w) <= 512 {
        render_packed_row_cap::<512>(out, y, w, h, lines, phase, show_card, scheme, plane)
    } else {
        render_packed_row_cap::<MAX_WIDTH>(out, y, w, h, lines, phase, show_card, scheme, plane)
    }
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
        ColorScheme::Mono1Bpp,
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
    scheme: ColorScheme,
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
    scheme: ColorScheme,
    plane: usize,
    base_offset: usize,
) -> Result<(), S::Error> {
    let row_bytes = scheme
        .row_bytes(usize::from(w))
        .unwrap_or(0)
        .min(MAX_ROW_BYTES);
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
    scheme: ColorScheme,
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
    scheme: ColorScheme,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScratchStrategy {
    /// Two full planes (`scratch.len() >= 2 * plane_len`) for ping-pong overlap.
    PingPong,
    /// One full plane (`scratch.len() >= plane_len`) for next-frame overlap.
    SinglePlane,
    /// Zero or more complete rows (`strip_rows = (scratch.len() / row_bytes).min(h)`).
    Strip { strip_rows: u16 },
}

/// Unified frame-0 + optional animated partial-refresh driver over all three scratch strategies.
///
/// Guarantees:
/// - `sink.abort().await` is called if `begin_frame` succeeded and any `write_chunk` or `refresh` fails.
/// - `sink.set_keep_awake(false)` is restored on every exit path.
#[allow(clippy::too_many_arguments)]
async fn render_boot_screen_frames<S: DisplaySink>(
    sink: &mut S,
    display: DisplayConfiguration,
    row_bytes: usize,
    plane_len: usize,
    lines: &FormattedLines,
    animate_partial: bool,
    animate_frames: u8,
    scheme: ColorScheme,
    scratch: &mut [u8],
    strategy: ScratchStrategy,
) -> Result<(), S::Error> {
    let w = display.width;
    let h = display.height;
    let f0_show_card = !animate_partial;

    // Frame 0: overlap CPU math with begin_frame() when any scratch is available.
    sink.set_keep_awake(animate_partial);
    sink.select_drive_mode(None);
    let f0_start_y = match strategy {
        ScratchStrategy::PingPong | ScratchStrategy::SinglePlane => {
            let (bf_res, ()) = join2(
                sink.begin_frame(display, None),
                render_plane_into_async(
                    &mut scratch[..plane_len],
                    row_bytes,
                    w,
                    h,
                    lines,
                    0,
                    false,
                    scheme,
                    0,
                ),
            )
            .await;
            if let Err(err) = bf_res {
                sink.set_keep_awake(false);
                return Err(err);
            }
            if let Err(err) = sink.write_chunk(0, &scratch[..plane_len]).await {
                sink.abort().await;
                sink.set_keep_awake(false);
                return Err(err);
            }
            h
        }
        ScratchStrategy::Strip { strip_rows } if strip_rows > 0 => {
            let strip_bytes = usize::from(strip_rows) * row_bytes;
            let (bf_res, ()) = join2(
                sink.begin_frame(display, None),
                render_rows_into_async(
                    &mut scratch[..strip_bytes],
                    row_bytes,
                    w,
                    h,
                    strip_rows,
                    lines,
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
            if let Err(err) = sink.write_chunk(0, &scratch[..strip_bytes]).await {
                sink.abort().await;
                sink.set_keep_awake(false);
                return Err(err);
            }
            strip_rows
        }
        ScratchStrategy::Strip { .. } => {
            if let Err(err) = sink.begin_frame(display, None).await {
                sink.set_keep_awake(false);
                return Err(err);
            }
            0
        }
    };

    if matches!(strategy, ScratchStrategy::Strip { .. }) {
        for plane in 0..scheme.planes() {
            let start_y = if plane == 0 { f0_start_y } else { 0 };
            if let Err(err) = stream_plane_from_row(
                sink,
                w,
                h,
                start_y,
                row_bytes,
                lines,
                0,
                f0_show_card,
                scheme,
                plane,
                plane * plane_len,
            )
            .await
            {
                sink.abort().await;
                sink.set_keep_awake(false);
                return Err(err);
            }
        }
    }

    // Frame 0 refresh: overlap Frame 1 CPU math on PingPong / SinglePlane strategies.
    let f0_refresh_res = match strategy {
        ScratchStrategy::PingPong if animate_partial => {
            let (_, rest) = scratch.split_at_mut(plane_len);
            let (rf_res, ()) = join2(
                sink.refresh(RefreshMode::Full),
                render_plane_into_async(
                    &mut rest[..plane_len],
                    row_bytes,
                    w,
                    h,
                    lines,
                    1,
                    animate_frames == 1,
                    scheme,
                    0,
                ),
            )
            .await;
            rf_res
        }
        ScratchStrategy::SinglePlane if animate_partial => {
            let (rf_res, ()) = join2(
                sink.refresh(RefreshMode::Full),
                render_plane_into_async(
                    &mut scratch[..plane_len],
                    row_bytes,
                    w,
                    h,
                    lines,
                    1,
                    animate_frames == 1,
                    scheme,
                    0,
                ),
            )
            .await;
            rf_res
        }
        _ => sink.refresh(RefreshMode::Full).await,
    };
    if let Err(err) = f0_refresh_res {
        sink.abort().await;
        sink.set_keep_awake(false);
        return Err(err);
    }

    if !animate_partial {
        sink.set_keep_awake(false);
        return Ok(());
    }

    // Frames 1..=animate_frames: non-blinking 2-plane differential partial animation.
    let full_rect = PartialRect { x: 0, y: 0, w, h };
    let mut a_is_old = true;
    for frame in 1..=animate_frames {
        let is_last = frame == animate_frames;
        sink.set_keep_awake(!is_last);
        sink.select_drive_mode(None);

        let write_ok = match strategy {
            ScratchStrategy::PingPong => {
                if sink.begin_frame(display, Some(full_rect)).await.is_err() {
                    sink.abort().await;
                    break;
                }
                let (buf_a, rest) = scratch.split_at_mut(plane_len);
                let (old_buf, new_buf): (&[u8], &[u8]) = if a_is_old {
                    (buf_a, &rest[..plane_len])
                } else {
                    (&rest[..plane_len], buf_a)
                };
                sink.write_chunk(0, old_buf).await.is_ok()
                    && sink.write_chunk(plane_len, new_buf).await.is_ok()
            }
            ScratchStrategy::SinglePlane => {
                if sink.begin_frame(display, Some(full_rect)).await.is_err() {
                    sink.abort().await;
                    break;
                }
                stream_plane(sink, w, h, lines, frame - 1, false, scheme, 0, 0)
                    .await
                    .is_ok()
                    && sink
                        .write_chunk(plane_len, &scratch[..plane_len])
                        .await
                        .is_ok()
            }
            ScratchStrategy::Strip { strip_rows } => {
                let old_start_y = if strip_rows > 0 {
                    let strip_bytes = usize::from(strip_rows) * row_bytes;
                    let (bf_res, ()) = join2(
                        sink.begin_frame(display, Some(full_rect)),
                        render_rows_into_async(
                            &mut scratch[..strip_bytes],
                            row_bytes,
                            w,
                            h,
                            strip_rows,
                            lines,
                            frame - 1,
                            false,
                            scheme,
                            0,
                        ),
                    )
                    .await;
                    if bf_res.is_err()
                        || sink.write_chunk(0, &scratch[..strip_bytes]).await.is_err()
                    {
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
                stream_plane_from_row(
                    sink,
                    w,
                    h,
                    old_start_y,
                    row_bytes,
                    lines,
                    frame - 1,
                    false,
                    scheme,
                    0,
                    0,
                )
                .await
                .is_ok()
                    && stream_plane_from_row(
                        sink, w, h, 0, row_bytes, lines, frame, is_last, scheme, 0, plane_len,
                    )
                    .await
                    .is_ok()
            }
        };
        if !write_ok {
            sink.abort().await;
            break;
        }

        let rf_ok = if is_last {
            sink.refresh(RefreshMode::Partial).await.is_ok()
        } else {
            let next_phase = frame + 1;
            let next_show_card = next_phase == animate_frames;
            match strategy {
                ScratchStrategy::PingPong => {
                    let (buf_a, rest) = scratch.split_at_mut(plane_len);
                    let next_dst = if a_is_old {
                        buf_a
                    } else {
                        &mut rest[..plane_len]
                    };
                    let (rf_res, ()) = join2(
                        sink.refresh(RefreshMode::Partial),
                        render_plane_into_async(
                            next_dst,
                            row_bytes,
                            w,
                            h,
                            lines,
                            next_phase,
                            next_show_card,
                            scheme,
                            0,
                        ),
                    )
                    .await;
                    rf_res.is_ok()
                }
                ScratchStrategy::SinglePlane => {
                    let (rf_res, ()) = join2(
                        sink.refresh(RefreshMode::Partial),
                        render_plane_into_async(
                            &mut scratch[..plane_len],
                            row_bytes,
                            w,
                            h,
                            lines,
                            next_phase,
                            next_show_card,
                            scheme,
                            0,
                        ),
                    )
                    .await;
                    rf_res.is_ok()
                }
                ScratchStrategy::Strip { .. } => sink.refresh(RefreshMode::Partial).await.is_ok(),
            }
        };
        if !rf_ok {
            sink.abort().await;
            break;
        }
        if matches!(strategy, ScratchStrategy::PingPong) {
            a_is_old = !a_is_old;
        }
    }

    sink.set_keep_awake(false);
    Ok(())
}

/// Render the shared op-art demoscene OpenDisplay boot screen using an optional caller-owned
/// `scratch` buffer to hide CPU scanline math inside panel `begin_frame()` and `refresh()` waits.
///
/// - When `animate_partial == true` and `scratch.len() >= 2 * plane_len`, uses ping-pong double-buffering.
/// - When `animate_partial == true` and `scratch.len() >= plane_len`, uses single-plane overlap.
/// - Otherwise falls back cleanly to strip/scanline streaming.
pub async fn render_boot_screen_with_scratch<S: DisplaySink>(
    sink: &mut S,
    display: DisplayConfiguration,
    info: &BootScreenInfo<'_>,
    scratch: &mut [u8],
) -> Result<(), S::Error> {
    let w = display.width;
    let h = display.height;
    let scheme =
        ColorScheme::from_display_config(display.color_scheme).unwrap_or(ColorScheme::Mono1Bpp);
    let Some(row_bytes) = scheme.row_bytes(usize::from(w)) else {
        return Ok(());
    };
    if w == 0 || h == 0 || usize::from(w) > MAX_WIDTH || row_bytes > MAX_ROW_BYTES {
        return Ok(());
    }

    let lines = FormattedLines::from_info(info, w, h);
    let plane_len = row_bytes * usize::from(h);
    let animate_partial =
        display.supports_partial && scheme == ColorScheme::Mono1Bpp && info.animate_frames > 0;
    let strategy = if animate_partial && scratch.len() >= plane_len * 2 {
        ScratchStrategy::PingPong
    } else if animate_partial && scratch.len() >= plane_len {
        ScratchStrategy::SinglePlane
    } else {
        ScratchStrategy::Strip {
            strip_rows: (scratch.len() / row_bytes).min(usize::from(h)) as u16,
        }
    };
    render_boot_screen_frames(
        sink,
        display,
        row_bytes,
        plane_len,
        &lines,
        animate_partial,
        info.animate_frames,
        scheme,
        scratch,
        strategy,
    )
    .await
}

/// Microsecond timing breakdown collected while rendering a boot screen (`OD-181`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BootScreenTimings {
    pub init_us: u64,
    pub spi_us: u64,
    pub refresh_us: u64,
}

/// Summary returned by [`render_timed_boot_screen`] for board diagnostic logging.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BootScreenReport {
    pub ok: bool,
    pub total_us: u64,
    pub cpu_us: u64,
    pub timings: BootScreenTimings,
}

impl core::fmt::Display for BootScreenReport {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "boot_screen ok={} total={}ms (cpu={}ms spi={}ms init={}ms refresh={}ms)",
            self.ok,
            self.total_us / 1000,
            self.cpu_us / 1000,
            self.timings.spi_us / 1000,
            self.timings.init_us / 1000,
            self.timings.refresh_us / 1000,
        )
    }
}

/// [`DisplaySink`] wrapper that injects ambient temperature on `begin_frame` and
/// records `init`/`spi`/`refresh` durations using a caller-supplied microsecond
/// clock (`OD-181`).
pub struct TimedBootSink<'a, S> {
    inner: &'a mut S,
    temperature_c: i8,
    now_us: fn() -> u64,
    timings: BootScreenTimings,
}

impl<'a, S> TimedBootSink<'a, S> {
    pub fn new(inner: &'a mut S, temperature_c: i8, now_us: fn() -> u64) -> Self {
        Self {
            inner,
            temperature_c,
            now_us,
            timings: BootScreenTimings::default(),
        }
    }

    pub const fn timings(&self) -> BootScreenTimings {
        self.timings
    }
}

impl<S: DisplaySink> DisplaySink for TimedBootSink<'_, S> {
    type Error = S::Error;

    fn select_drive_mode(&mut self, mode: Option<u8>) {
        self.inner.select_drive_mode(mode);
    }

    fn set_keep_awake(&mut self, keep_awake: bool) {
        self.inner.set_keep_awake(keep_awake);
    }

    async fn begin_frame(
        &mut self,
        display: DisplayConfiguration,
        partial_rect: Option<PartialRect>,
    ) -> Result<(), Self::Error> {
        let t0 = (self.now_us)();
        self.inner.set_temperature_c(self.temperature_c);
        let res = self.inner.begin_frame(display, partial_rect).await;
        self.timings.init_us = self
            .timings
            .init_us
            .saturating_add((self.now_us)().saturating_sub(t0));
        res
    }

    async fn write_chunk(&mut self, offset: usize, packed: &[u8]) -> Result<(), Self::Error> {
        let t0 = (self.now_us)();
        let res = self.inner.write_chunk(offset, packed).await;
        self.timings.spi_us = self
            .timings
            .spi_us
            .saturating_add((self.now_us)().saturating_sub(t0));
        res
    }

    async fn refresh(&mut self, mode: RefreshMode) -> Result<(), Self::Error> {
        let t0 = (self.now_us)();
        let res = self.inner.refresh(mode).await;
        self.timings.refresh_us = self
            .timings
            .refresh_us
            .saturating_add((self.now_us)().saturating_sub(t0));
        res
    }

    async fn abort(&mut self) {
        self.inner.abort().await;
    }
}

/// Renders the boot screen through [`TimedBootSink`] and returns a formatted
/// [`BootScreenReport`] with init/SPI/refresh/CPU timings.
pub async fn render_timed_boot_screen<S: DisplaySink>(
    sink: &mut S,
    display: DisplayConfiguration,
    info: &BootScreenInfo<'_>,
    temperature_c: i8,
    now_us: fn() -> u64,
) -> BootScreenReport {
    let t0 = now_us();
    let mut timed = TimedBootSink::new(sink, temperature_c, now_us);
    let ok = render_boot_screen(&mut timed, display, info).await.is_ok();
    let total_us = now_us().saturating_sub(t0);
    let timings = timed.timings();
    let cpu_us = total_us.saturating_sub(
        timings
            .init_us
            .saturating_add(timings.spi_us)
            .saturating_add(timings.refresh_us),
    );
    BootScreenReport {
        ok,
        total_us,
        cpu_us,
        timings,
    }
}

/// Outcome of [`run_guarded_timed_boot_screen`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootScreenOutcome {
    /// Skipped because [`crate::power::BoardTelemetry::is_safe_for_write`] returned `false`
    /// (battery below safe EPD-write threshold while off USB).
    SkippedLowBattery { battery_mv: u16, usb_powered: bool },
    /// Rendered through [`TimedBootSink`] while holding `epd_refresh_active = true`.
    Rendered(BootScreenReport),
}

impl core::fmt::Display for BootScreenOutcome {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match *self {
            Self::SkippedLowBattery {
                battery_mv,
                usb_powered,
            } => write!(
                f,
                "boot_screen skipped: low battery ({battery_mv}mV, usb={usb_powered})"
            ),
            Self::Rendered(report) => write!(f, "{report}"),
        }
    }
}

struct EpdRefreshActiveGuard<'a>(&'a crate::power::BoardTelemetry);

impl Drop for EpdRefreshActiveGuard<'_> {
    fn drop(&mut self) {
        self.0.set_epd_refresh_active(false);
    }
}

/// Shared board boot-screen orchestration (`OD-192`):
/// 1. Checks [`crate::power::BoardTelemetry::is_safe_for_write`]; skips cleanly on low battery off USB.
/// 2. Converts live `temperature_half_c` to `i8` °C via [`crate::temp_c_from_half_c`].
/// 3. Marks `epd_refresh_active = true` via an RAII drop guard (cleared even on cancellation).
/// 4. Renders through [`render_timed_boot_screen`] and returns [`BootScreenOutcome`].
pub async fn run_guarded_timed_boot_screen<S: DisplaySink>(
    sink: &mut S,
    telemetry: &crate::power::BoardTelemetry,
    display: DisplayConfiguration,
    info: &BootScreenInfo<'_>,
    now_us: fn() -> u64,
) -> BootScreenOutcome {
    if !telemetry.is_safe_for_write() {
        return BootScreenOutcome::SkippedLowBattery {
            battery_mv: info.battery_mv,
            usb_powered: info.usb_powered,
        };
    }
    let temp_c = crate::temp_c_from_half_c(telemetry.snapshot().temperature_half_c);
    telemetry.set_epd_refresh_active(true);
    let _guard = EpdRefreshActiveGuard(telemetry);
    let report = render_timed_boot_screen(sink, display, info, temp_c, now_us).await;
    BootScreenOutcome::Rendered(report)
}

#[cfg(test)]
mod tests;
