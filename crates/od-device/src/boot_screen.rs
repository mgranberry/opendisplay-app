//! Allocation-free, zero-float demoscene boot screen renderer for any [`DisplaySink`].
//!
//! Streams scanline-by-scanline into a tiny stack row buffer (no framebuffer in RAM)
//! and renders:
//! - A retro demoscene top banner with Bayer-dithered raster bars and `OPENDISPLAY` title
//! - A synthwave perspective horizon grid + dithered sun + animated sine-wave ticker
//! - A crisp high-contrast pairing & telemetry card (BLE name, MAC address, service UUID
//!   `0x2446`, board/target/firmware, battery voltage, temperature, USB/charging state)
//!
//! On 1bpp displays with `supports_partial == true`, renders a crisp `RefreshMode::Full`
//! baseline followed by `animate_frames` non-blinking 2-plane differential partial frames
//! where the perspective grid, sun scanlines, and sine-wave ticker animate smoothly.

use core::fmt::Write as _;
use od_proto::generated::wire_constants as wire;

use crate::{DisplayConfiguration, DisplaySink, PartialRect, RefreshMode};

/// Maximum supported row buffer in bytes (covers up to 2048 px at 1bpp or 512 px at 4bpp).
const MAX_ROW_BYTES: usize = 256;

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

/// 64-entry quarter/full integer sine table (`sin(i * 2π / 64) * 64`, range `-64..=64`).
const SIN64: [i8; 64] = [
    0, 6, 12, 19, 24, 30, 36, 41, 45, 49, 53, 56, 59, 61, 63, 64, 64, 64, 63, 61, 59, 56, 53, 49,
    45, 41, 36, 30, 24, 19, 12, 6, 0, -6, -12, -19, -24, -30, -36, -41, -45, -49, -53, -56, -59,
    -61, -63, -64, -64, -64, -63, -61, -59, -56, -53, -49, -45, -41, -36, -30, -24, -19, -12, -6,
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

/// Pre-formatted lines for the boot screen so formatting happens once per render.
struct FormattedLines {
    header_sub: LineBuf<48>,
    name_line: LineBuf<40>,
    mac_line: LineBuf<32>,
    board_line: LineBuf<48>,
    power_line: LineBuf<48>,
    pair_line: LineBuf<48>,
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
        let _ = write!(pair_line, "UUID 0x2446 // READY TO PAIR");

        Self {
            header_sub,
            name_line,
            mac_line,
            board_line,
            power_line,
            pair_line,
        }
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

#[inline]
fn set_black(row: &mut [u8], x: u16) {
    let idx = usize::from(x >> 3);
    if idx < row.len() {
        row[idx] &= !(0x80u8 >> (x & 7));
    }
}

#[inline]
fn set_white(row: &mut [u8], x: u16) {
    let idx = usize::from(x >> 3);
    if idx < row.len() {
        row[idx] |= 0x80u8 >> (x & 7);
    }
}

/// Stamp a single text string onto `row` for scanline `y` (character-oriented, zero division per pixel).
#[allow(clippy::too_many_arguments)]
fn draw_text_row(
    row: &mut [u8],
    w: u16,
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
        if cx >= w {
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
                let px0 = cx + (col as u16) * scale;
                for s in 0..scale {
                    let px = px0 + s;
                    if px < w {
                        if black_ink {
                            set_black(row, px);
                        } else {
                            set_white(row, px);
                        }
                    }
                }
            }
        }
        cx = cx.saturating_add(advance);
    }
}

/// Stamp a sine-wave demoscene ticker onto `row` for scanline `y` (character-oriented).
#[allow(clippy::too_many_arguments)]
fn draw_wave_text_row(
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
        let angle = (char_idx * 4 + usize::from(phase) * 10) & 63;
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
                        let px0 = cx + (col as u16) * scale;
                        for s in 0..scale {
                            let px = px0 + s;
                            if px < w {
                                set_black(row, px);
                            }
                        }
                    }
                }
            }
        }
        cx = cx.saturating_add(advance);
    }
}

/// Fill horizontal pixel span `[x0, x1]` (inclusive) with black ink.
fn fill_black_span(row: &mut [u8], x0: u16, x1: u16) {
    if x0 > x1 {
        return;
    }
    let mut x = x0;
    while x <= x1 && (x & 7) != 0 {
        set_black(row, x);
        x += 1;
    }
    let b0 = usize::from(x >> 3);
    let b1 = usize::from((x1 + 1) >> 3).min(row.len());
    if b0 < b1 {
        row[b0..b1].fill(0x00);
        x = (b1 as u16) << 3;
    }
    while x <= x1 {
        set_black(row, x);
        x += 1;
    }
}

/// Fast row-oriented scanline renderer (zero division in inner pixel loops).
fn render_row(row: &mut [u8], y: u16, w: u16, h: u16, lines: &FormattedLines, phase: u8) {
    let row_bytes = usize::from(w).div_ceil(8).min(row.len());
    let bayer_row = BAYER4[usize::from(y & 3)];
    let title_scale: u16 = if w >= 600 {
        4
    } else if w >= 360 {
        2
    } else {
        1
    };
    let sub_scale: u16 = if w >= 600 { 2 } else { 1 };
    let banner_h = (title_scale * 7 + 24).min(h / 4).max(28);
    let ticker_h = (sub_scale * 7 + 26).min(h / 5).max(24);
    let ticker_top = h.saturating_sub(ticker_h);

    // 1. Top demoscene raster-bar banner.
    if y < banner_h {
        if y + 8 >= banner_h {
            row[..row_bytes].fill(0xFF);
            let dist = banner_h - y;
            let level = ((dist * 2 + u16::from((phase * 3) & 7)) & 15) as u8;
            let mut pat = 0xFFu8;
            for bit in 0..8u8 {
                if level >= bayer_row[usize::from(bit & 3)] {
                    pat &= !(0x80u8 >> bit);
                }
            }
            row[..row_bytes].fill(pat);
        } else {
            row[..row_bytes].fill(0x00);
        }
        let title = "OPENDISPLAY";
        let tw = text_width(title, title_scale);
        let tx = 20u16.min(w.saturating_sub(tw) / 2);
        let ty = banner_h.saturating_sub(title_scale * 7) / 2;
        draw_text_row(row, w, title, y, tx, ty, title_scale, false);
        let sub = lines.header_sub.as_str();
        let sw = text_width(sub, sub_scale);
        if w > tx + tw + sw + 32 {
            let sx = w - sw - 20;
            let sy = banner_h.saturating_sub(sub_scale * 7) / 2;
            draw_text_row(row, w, sub, y, sx, sy, sub_scale, false);
        }
        return;
    }

    row[..row_bytes].fill(0xFF);

    // 2. Bottom animated sine-wave demoscene ticker.
    if y >= ticker_top {
        if y == ticker_top || y == ticker_top + 2 {
            row[..row_bytes].fill(0x00);
            return;
        }
        let ticker = "*** RODIE PURE RUST // DEMOSCENE BOOT ***";
        let tw = text_width(ticker, sub_scale);
        let tx = w.saturating_sub(tw) / 2;
        let base_y = ticker_top + ticker_h.saturating_sub(sub_scale * 7) / 2;
        let amp: i16 = if ticker_h >= 36 { 7 } else { 3 };
        draw_wave_text_row(row, w, ticker, y, tx, base_y, sub_scale, amp, phase);
        return;
    }

    // 3. Middle canvas: left = synthwave scene, right = pairing card.
    let mid_top = banner_h;
    let mid_h = ticker_top.saturating_sub(mid_top);
    let split_x = if w >= 560 { (w * 42) / 100 } else { 0 };

    if split_x > 0 {
        let horizon_y = mid_top + (mid_h * 56) / 100;
        let cx = split_x / 2;
        if y < horizon_y {
            // Subtle dithered sky gradient at top 40 px.
            let sky_rel = y.saturating_sub(mid_top);
            if sky_rel < 40 {
                let shade = ((40 - sky_rel) / 10) as u8;
                let mut pat = 0xFFu8;
                for bit in 0..8u8 {
                    if shade > bayer_row[usize::from(bit & 3)] {
                        pat &= !(0x80u8 >> bit);
                    }
                }
                let b_end = usize::from(split_x >> 3).min(row_bytes);
                row[..b_end].fill(pat);
            }
            // Sparse deterministic starfield (evaluated on 1-in-4 rows).
            if (y & 3) == 1 {
                let sy = u32::from(y).wrapping_mul(668_265_263);
                for x in (0..split_x).step_by(4) {
                    let hval = u32::from(x).wrapping_mul(374_761_393).wrapping_add(sy)
                        ^ (u32::from(x) >> 3);
                    if (hval & 0x3F) == 0 {
                        set_black(row, x);
                    }
                }
            }
            // Bayer-dithered synthwave sun with animated horizontal scanline cutouts.
            let sun_cy = i32::from(horizon_y) - i32::from(mid_h / 10);
            let dy = i32::from(y) - sun_cy;
            let r = i32::from((split_x.min(mid_h) * 32) / 100).max(20);
            if dy.abs() <= r {
                let from_top = (dy + r).max(0);
                let cut_zone = from_top > r;
                let stripe = ((from_top + i32::from(phase) * 3) / 6) & 1;
                if !(cut_zone && stripe == 0) {
                    let half_w = isqrt_u32((r * r - dy * dy) as u32) as u16;
                    let x0 = cx.saturating_sub(half_w);
                    let x1 = cx.saturating_add(half_w).min(split_x.saturating_sub(1));
                    let shade = ((from_top * 14) / (2 * r).max(1)).clamp(2, 15) as u8;
                    for x in x0..=x1 {
                        if shade > bayer_row[usize::from(x & 3)] {
                            set_black(row, x);
                        } else {
                            set_white(row, x);
                        }
                    }
                }
            }
        } else {
            // Ground: animated 3D perspective synthwave grid (zero per-pixel division!).
            let gy = u32::from(y - horizon_y) + 1;
            let depth = 512 / (gy + 6) + u32::from(phase) * 3;
            if gy <= 2 || (depth % 10) == 0 {
                fill_black_span(row, 0, split_x.saturating_sub(1));
            } else {
                // Radiating perspective rays: dx = k * (gy + 12) / 2 for k = 0, 1, 2, ...
                let step_2 = gy + 12;
                let mut k = 0u32;
                loop {
                    let dx = (k * step_2) / 2;
                    if dx > u32::from(cx) {
                        break;
                    }
                    let d = dx as u16;
                    if cx >= d {
                        set_black(row, cx - d);
                    }
                    if cx + d < split_x {
                        set_black(row, cx + d);
                    }
                    k += 1;
                }
            }
        }
    }

    // 4. Right (or full-width) crisp OpenDisplay pairing & telemetry card.
    let pad: u16 = if w >= 560 { 20 } else { 10 };
    let card_x0 = split_x + pad;
    let card_y0 = mid_top + pad;
    let card_x1 = w.saturating_sub(pad + 1);
    let card_y1 = ticker_top.saturating_sub(pad + 1);
    if y < card_y0 || y > card_y1 || card_x0 >= card_x1 {
        return;
    }

    if y == card_y0 || y == card_y1 {
        fill_black_span(row, card_x0, card_x1);
        return;
    }
    set_black(row, card_x0);
    set_black(row, card_x1);
    if y == card_y0 + 3 || y == card_y1.saturating_sub(3) {
        fill_black_span(row, card_x0 + 3, card_x1.saturating_sub(3));
        return;
    }
    if y > card_y0 + 3 && y < card_y1.saturating_sub(3) {
        set_black(row, card_x0 + 3);
        set_black(row, card_x1.saturating_sub(3));
    }

    let inner_x = card_x0 + 18;
    let inner_y = card_y0 + 18;
    let card_w = card_x1.saturating_sub(card_x0);
    let mac_scale: u16 = if card_w >= 360 { 3 } else { 2 };
    let body_scale: u16 = if card_w >= 360 { 2 } else { 1 };
    let step = body_scale * 7 + 16;

    draw_text_row(
        row,
        card_x1.saturating_sub(6),
        lines.name_line.as_str(),
        y,
        inner_x,
        inner_y,
        body_scale,
        true,
    );
    let div_y = inner_y + body_scale * 7 + 10;
    if y == div_y {
        fill_black_span(row, inner_x, card_x1.saturating_sub(18));
    }
    let mac_y = div_y + 14;
    draw_text_row(
        row,
        card_x1.saturating_sub(6),
        lines.mac_line.as_str(),
        y,
        inner_x,
        mac_y,
        mac_scale,
        true,
    );
    let info_y0 = mac_y + mac_scale * 7 + 20;
    draw_text_row(
        row,
        card_x1.saturating_sub(6),
        lines.board_line.as_str(),
        y,
        inner_x,
        info_y0,
        body_scale,
        true,
    );
    draw_text_row(
        row,
        card_x1.saturating_sub(6),
        lines.power_line.as_str(),
        y,
        inner_x,
        info_y0 + step,
        body_scale,
        true,
    );
    draw_text_row(
        row,
        card_x1.saturating_sub(6),
        lines.pair_line.as_str(),
        y,
        inner_x,
        info_y0 + step * 2,
        body_scale,
        true,
    );
}

/// Evaluate one pixel of the demoscene boot screen (`true` = black ink, `false` = white paper).
pub fn sample_pixel(x: u16, y: u16, w: u16, h: u16, info: &BootScreenInfo<'_>, phase: u8) -> bool {
    let lines = FormattedLines::from_info(info, w, h);
    let mut row = [0xFFu8; MAX_ROW_BYTES];
    render_row(&mut row, y, w, h, &lines, phase);
    let idx = usize::from(x >> 3);
    if idx >= row.len() {
        return false;
    }
    (row[idx] & (0x80u8 >> (x & 7))) == 0
}

/// Stream one full plane (`phase`) row-by-row into `sink` using a tiny stack buffer.
async fn stream_mono_plane<S: DisplaySink>(
    sink: &mut S,
    w: u16,
    h: u16,
    lines: &FormattedLines,
    phase: u8,
    base_offset: usize,
) -> Result<(), S::Error> {
    let row_bytes = usize::from(w).div_ceil(8).min(MAX_ROW_BYTES);
    let mut row_buf = [0xFFu8; MAX_ROW_BYTES];
    let mut offset = base_offset;

    for y in 0..h {
        render_row(&mut row_buf[..row_bytes], y, w, h, lines, phase);
        sink.write_chunk(offset, &row_buf[..row_bytes]).await?;
        offset += row_bytes;
    }
    Ok(())
}

/// Stream a blank (all-white / zero-accent) 1bpp plane for dual-plane color schemes (`Bwr`/`Bwy`/`Gray4`).
async fn stream_blank_plane<S: DisplaySink>(
    sink: &mut S,
    w: u16,
    h: u16,
    fill: u8,
    base_offset: usize,
) -> Result<(), S::Error> {
    let row_bytes = usize::from(w).div_ceil(8).min(MAX_ROW_BYTES);
    let row_buf = [fill; MAX_ROW_BYTES];
    let mut offset = base_offset;
    for _ in 0..h {
        sink.write_chunk(offset, &row_buf[..row_bytes]).await?;
        offset += row_bytes;
    }
    Ok(())
}

/// Render the shared demoscene OpenDisplay boot screen into any [`DisplaySink`].
///
/// - Renders Frame 0 (`phase = 0`) with `RefreshMode::Full` to establish a crisp baseline.
/// - When `display.supports_partial` is `true`, `display.color_scheme == Mono`, and
///   `info.animate_frames > 0`, streams `animate_frames` non-blinking 2-plane differential
///   partial frames (`OLD = phase - 1`, `NEW = phase`) using `RefreshMode::Partial`.
pub async fn render_boot_screen<S: DisplaySink>(
    sink: &mut S,
    display: DisplayConfiguration,
    info: &BootScreenInfo<'_>,
) -> Result<(), S::Error> {
    let w = display.width;
    let h = display.height;
    if w == 0 || h == 0 || usize::from(w).div_ceil(8) > MAX_ROW_BYTES {
        return Ok(());
    }
    let lines = FormattedLines::from_info(info, w, h);
    let plane_len = usize::from(w).div_ceil(8) * usize::from(h);

    // Frame 0: full crisp baseline.
    sink.select_drive_mode(None);
    sink.begin_frame(display, None).await?;
    let scheme = wire::ColorScheme::from_wire(u32::from(display.color_scheme));
    match scheme {
        Some(wire::ColorScheme::Mono) => {
            stream_mono_plane(sink, w, h, &lines, 0, 0).await?;
        }
        Some(wire::ColorScheme::Bwr | wire::ColorScheme::Bwy) => {
            stream_mono_plane(sink, w, h, &lines, 0, 0).await?;
            stream_blank_plane(sink, w, h, 0x00, plane_len).await?;
        }
        Some(wire::ColorScheme::Gray4) => {
            stream_mono_plane(sink, w, h, &lines, 0, 0).await?;
            stream_mono_plane(sink, w, h, &lines, 0, plane_len).await?;
        }
        _ => {
            // Fallback: 1bpp stream for unsupported multi-bit schemes (abort cleanly on mismatch).
            stream_mono_plane(sink, w, h, &lines, 0, 0).await?;
        }
    }
    sink.refresh(RefreshMode::Full).await?;

    // Frames 1..=animate_frames: demoscene non-blinking 2-plane partial animation!
    if display.supports_partial
        && display.color_scheme == wire::ColorScheme::Mono as u8
        && info.animate_frames > 0
    {
        let full_rect = PartialRect { x: 0, y: 0, w, h };
        for frame in 1..=info.animate_frames {
            sink.select_drive_mode(None);
            if sink.begin_frame(display, Some(full_rect)).await.is_err() {
                sink.abort().await;
                break;
            }
            if stream_mono_plane(sink, w, h, &lines, frame - 1, 0)
                .await
                .is_err()
                || stream_mono_plane(sink, w, h, &lines, frame, plane_len)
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
        };
        let mut black_p0 = 0usize;
        let mut diff_p0_p1 = 0usize;
        for y in (0..480u16).step_by(4) {
            for x in (0..800u16).step_by(4) {
                let p0 = sample_pixel(x, y, 800, 480, &info, 0);
                let p1 = sample_pixel(x, y, 800, 480, &info, 1);
                if p0 {
                    black_p0 += 1;
                }
                if p0 != p1 {
                    diff_p0_p1 += 1;
                }
            }
        }
        assert!(black_p0 > 500, "boot screen should draw substantial ink");
        assert!(
            diff_p0_p1 > 50,
            "animated demoscene phases should differ cleanly"
        );
    }

    fn block_on_ready<F: core::future::Future>(fut: F) -> F::Output {
        use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
        const VTABLE: RawWakerVTable =
            RawWakerVTable::new(|p| RawWaker::new(p, &VTABLE), |_| {}, |_| {}, |_| {});
        let waker = unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) };
        let mut cx = Context::from_waker(&waker);
        let mut fut = core::pin::pin!(fut);
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(out) => out,
            Poll::Pending => panic!("CountingSink future should complete immediately"),
        }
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
}
