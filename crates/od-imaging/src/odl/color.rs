//! Canonical ODL color names, halftone patterns, and panel/RGBA mapping.

use crate::scheme::ColorScheme;

/// Canonical ODL color value matching upstream OpenDisplay Language names,
/// short-codes, 2×2 Bayer halftone patterns, and hex RGB literals.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OdlColor {
    Transparent,
    Black,
    White,
    Red,
    Yellow,
    Blue,
    Green,
    Gray,
    /// Panel accent ink: Red on BWR/BWRY/Spectra6/7-Color, Yellow on BWY, halftone on Mono/Gray.
    Accent,
    HalfBlack,
    HalfRed,
    HalfYellow,
    HalfAccent,
    Rgb(u8, u8, u8),
}

impl OdlColor {
    /// Parses upstream ODL color names, short-codes, and `#RGB`/`#RRGGBB` hex literals.
    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        if let Some(hex) = s.strip_prefix('#') {
            return parse_hex_rgb(hex);
        }
        match s {
            "none" | "transparent" => Some(Self::Transparent),
            "black" | "b" | "BLACK" | "B" => Some(Self::Black),
            "white" | "w" | "WHITE" | "W" => Some(Self::White),
            "red" | "r" | "RED" | "R" => Some(Self::Red),
            "yellow" | "y" | "YELLOW" | "Y" => Some(Self::Yellow),
            "blue" | "bl" | "BLUE" | "BL" => Some(Self::Blue),
            "green" | "gr" | "g" | "GREEN" | "GR" | "G" => Some(Self::Green),
            "orange" | "o" | "ORANGE" | "O" => Some(Self::Rgb(224, 108, 31)),
            "gray" | "grey" | "GRAY" | "GREY" => Some(Self::Gray),
            "accent" | "a" | "ACCENT" | "A" => Some(Self::Accent),
            "half_black" | "hb" | "HALF_BLACK" | "HB" => Some(Self::HalfBlack),
            "half_red" | "hr" | "HALF_RED" | "HR" => Some(Self::HalfRed),
            "half_yellow" | "hy" | "HALF_YELLOW" | "HY" => Some(Self::HalfYellow),
            "half_accent" | "ha" | "HALF_ACCENT" | "HA" => Some(Self::HalfAccent),
            _ => None,
        }
    }

    /// Maps this color at pixel `(x, y)` to a canonical palette index for `scheme`.
    /// Returns `None` for `OdlColor::Transparent`.
    pub const fn to_palette_index(self, scheme: ColorScheme, x: u16, y: u16) -> Option<u8> {
        let checker = ((x ^ y) & 1) == 0;
        let resolved = match self {
            Self::Transparent => return None,
            Self::HalfBlack => {
                if checker {
                    Self::Black
                } else {
                    Self::White
                }
            }
            Self::HalfRed => {
                if checker {
                    Self::Red
                } else {
                    Self::White
                }
            }
            Self::HalfYellow => {
                if checker {
                    Self::Yellow
                } else {
                    Self::White
                }
            }
            Self::HalfAccent => {
                if checker {
                    Self::Accent
                } else {
                    Self::White
                }
            }
            other => other,
        };

        let idx = match scheme {
            ColorScheme::Mono1Bpp => match resolved {
                Self::White => 1,
                Self::Black => 0,
                Self::Gray | Self::Accent | Self::Red | Self::Yellow | Self::Blue | Self::Green => {
                    if checker {
                        0
                    } else {
                        1
                    }
                }
                Self::Rgb(r, g, b) => {
                    let luma = luma_u8(r, g, b);
                    if luma >= 128 {
                        1
                    } else {
                        0
                    }
                }
                _ => 0,
            },
            ColorScheme::BwrDualPlane => match resolved {
                Self::Black => 0,
                Self::White => 1,
                Self::Red | Self::Accent => 2,
                Self::Yellow | Self::Gray | Self::Blue | Self::Green => {
                    if checker {
                        0
                    } else {
                        1
                    }
                }
                Self::Rgb(r, g, b) => nearest_bwr(r, g, b),
                _ => 0,
            },
            ColorScheme::BwyDualPlane => match resolved {
                Self::Black => 0,
                Self::White => 1,
                Self::Yellow | Self::Accent | Self::Red => 2,
                Self::Gray | Self::Blue | Self::Green => {
                    if checker {
                        0
                    } else {
                        1
                    }
                }
                Self::Rgb(r, g, b) => nearest_bwy(r, g, b),
                _ => 0,
            },
            ColorScheme::Bwry2Bpp => match resolved {
                Self::Black => 0,
                Self::White => 1,
                Self::Yellow => 2,
                Self::Red | Self::Accent => 3,
                Self::Gray | Self::Blue | Self::Green => {
                    if checker {
                        0
                    } else {
                        1
                    }
                }
                Self::Rgb(r, g, b) => nearest_bwry(r, g, b),
                _ => 0,
            },
            ColorScheme::Spectra6Nibble => match resolved {
                Self::Black => 0,
                Self::White => 1,
                Self::Yellow => 2,
                Self::Red | Self::Accent => 3,
                Self::Blue => 4,
                Self::Green => 5,
                Self::Gray => {
                    if checker {
                        0
                    } else {
                        1
                    }
                }
                Self::Rgb(r, g, b) => nearest_spectra6(r, g, b),
                _ => 0,
            },
            ColorScheme::Gray4Bpp2 => match resolved {
                Self::Black => 0,
                Self::Gray => 1,
                Self::Accent | Self::Red | Self::Blue | Self::Green => 1,
                Self::Yellow => 2,
                Self::White => 3,
                Self::Rgb(r, g, b) => luma_u8(r, g, b) >> 6,
                _ => 0,
            },
            ColorScheme::Gray16Bpp4 => match resolved {
                Self::Black => 0,
                Self::Gray => 8,
                Self::Accent | Self::Red => 6,
                Self::Blue | Self::Green => 7,
                Self::Yellow => 12,
                Self::White => 15,
                Self::Rgb(r, g, b) => luma_u8(r, g, b) >> 4,
                _ => 0,
            },
            ColorScheme::SevenColor => match resolved {
                Self::Black => 0,
                Self::White => 1,
                Self::Yellow => 2,
                Self::Red | Self::Accent => 3,
                Self::Blue => 4,
                Self::Green => 5,
                Self::Gray => {
                    if checker {
                        0
                    } else {
                        1
                    }
                }
                Self::Rgb(r, g, b) => nearest_seven_color(r, g, b),
                _ => 0,
            },
        };
        Some(idx)
    }

    /// Maps this color to a solid, position-independent canonical palette index for
    /// `scheme`, eliminating checkerboard halftone speckling on post-dither overlays
    /// (`OD-36`).
    ///
    /// Returns `None` for `OdlColor::Transparent`.
    pub const fn to_crisp_palette_index(self, scheme: ColorScheme) -> Option<u8> {
        let solid = match self {
            Self::Transparent => return None,
            Self::HalfBlack => Self::Black,
            Self::HalfRed => Self::Red,
            Self::HalfYellow => Self::Yellow,
            Self::HalfAccent => Self::Accent,
            other => other,
        };

        let idx = match scheme {
            ColorScheme::Mono1Bpp => match solid {
                Self::White => 1,
                Self::Rgb(r, g, b) if luma_u8(r, g, b) >= 128 => 1,
                _ => 0,
            },
            ColorScheme::BwrDualPlane => match solid {
                Self::White => 1,
                Self::Red | Self::Accent => 2,
                Self::Rgb(r, g, b) => nearest_bwr(r, g, b),
                _ => 0,
            },
            ColorScheme::BwyDualPlane => match solid {
                Self::White => 1,
                Self::Yellow | Self::Accent | Self::Red => 2,
                Self::Rgb(r, g, b) => nearest_bwy(r, g, b),
                _ => 0,
            },
            ColorScheme::Bwry2Bpp => match solid {
                Self::White => 1,
                Self::Yellow => 2,
                Self::Red | Self::Accent => 3,
                Self::Rgb(r, g, b) => nearest_bwry(r, g, b),
                _ => 0,
            },
            ColorScheme::Spectra6Nibble => match solid {
                Self::White => 1,
                Self::Yellow => 2,
                Self::Red | Self::Accent => 3,
                Self::Blue => 4,
                Self::Green => 5,
                Self::Rgb(r, g, b) => nearest_spectra6(r, g, b),
                _ => 0,
            },
            ColorScheme::Gray4Bpp2 => match solid {
                Self::Black => 0,
                Self::Gray | Self::Accent | Self::Red | Self::Blue | Self::Green => 1,
                Self::Yellow => 2,
                Self::White => 3,
                Self::Rgb(r, g, b) => luma_u8(r, g, b) >> 6,
                _ => 0,
            },
            ColorScheme::Gray16Bpp4 => match solid {
                Self::Black => 0,
                Self::Accent | Self::Red => 6,
                Self::Blue | Self::Green => 7,
                Self::Gray => 8,
                Self::Yellow => 12,
                Self::White => 15,
                Self::Rgb(r, g, b) => luma_u8(r, g, b) >> 4,
                _ => 0,
            },
            ColorScheme::SevenColor => match solid {
                Self::White => 1,
                Self::Yellow => 2,
                Self::Red | Self::Accent => 3,
                Self::Blue => 4,
                Self::Green => 5,
                Self::Rgb(r, g, b) => nearest_seven_color(r, g, b),
                _ => 0,
            },
        };
        Some(idx)
    }

    /// Converts a canonical palette index for `scheme` into an `RGBA8888` preview pixel.
    pub const fn palette_index_to_rgba(scheme: ColorScheme, index: u8) -> [u8; 4] {
        match scheme {
            ColorScheme::Mono1Bpp => match index {
                0 => [0x17, 0x16, 0x15, 0xFF],
                _ => [0xF8, 0xF6, 0xF1, 0xFF],
            },
            ColorScheme::BwrDualPlane => match index {
                0 => [0x17, 0x16, 0x15, 0xFF],
                1 => [0xF8, 0xF6, 0xF1, 0xFF],
                2 => [0xC8, 0x28, 0x29, 0xFF],
                _ => [0xF8, 0xF6, 0xF1, 0xFF],
            },
            ColorScheme::BwyDualPlane => match index {
                0 => [0x17, 0x16, 0x15, 0xFF],
                1 => [0xF8, 0xF6, 0xF1, 0xFF],
                2 => [0xE6, 0xB8, 0x00, 0xFF],
                _ => [0xF8, 0xF6, 0xF1, 0xFF],
            },
            ColorScheme::Bwry2Bpp => match index {
                0 => [0x17, 0x16, 0x15, 0xFF],
                1 => [0xF8, 0xF6, 0xF1, 0xFF],
                2 => [0xE6, 0xB8, 0x00, 0xFF],
                _ => [0xC8, 0x28, 0x29, 0xFF],
            },
            ColorScheme::Spectra6Nibble => match index {
                0 => [0x17, 0x16, 0x15, 0xFF],
                1 => [0xF8, 0xF6, 0xF1, 0xFF],
                2 => [0xE6, 0xB8, 0x00, 0xFF],
                3 => [0xC8, 0x28, 0x29, 0xFF],
                4 => [0x1D, 0x5B, 0xB5, 0xFF],
                _ => [0x24, 0x7A, 0x45, 0xFF],
            },
            ColorScheme::Gray4Bpp2 => {
                let v = match index {
                    0 => 0x17,
                    1 => 0x62,
                    2 => 0xAD,
                    _ => 0xF8,
                };
                [v, v, v, 0xFF]
            }
            ColorScheme::Gray16Bpp4 => {
                let clamped = if index > 15 { 15 } else { index };
                let v = clamped * 17;
                [v, v, v, 0xFF]
            }
            ColorScheme::SevenColor => match index {
                0 => [0x17, 0x16, 0x15, 0xFF],
                1 => [0xF8, 0xF6, 0xF1, 0xFF],
                2 => [0xE6, 0xB8, 0x00, 0xFF],
                3 => [0xC8, 0x28, 0x29, 0xFF],
                4 => [0x1D, 0x5B, 0xB5, 0xFF],
                5 => [0x24, 0x7A, 0x45, 0xFF],
                _ => [0xE0, 0x6C, 0x1F, 0xFF],
            },
        }
    }
}

const fn luma_u8(r: u8, g: u8, b: u8) -> u8 {
    (((r as u32) * 77 + (g as u32) * 150 + (b as u32) * 29) >> 8) as u8
}

const fn sq_dist(r0: u8, g0: u8, b0: u8, r1: u8, g1: u8, b1: u8) -> u32 {
    let dr = (r0 as i32) - (r1 as i32);
    let dg = (g0 as i32) - (g1 as i32);
    let db = (b0 as i32) - (b1 as i32);
    (dr * dr + dg * dg + db * db) as u32
}

const fn nearest_bwr(r: u8, g: u8, b: u8) -> u8 {
    let d0 = sq_dist(r, g, b, 0, 0, 0);
    let d1 = sq_dist(r, g, b, 255, 255, 255);
    let d2 = sq_dist(r, g, b, 210, 35, 35);
    if d2 <= d0 && d2 <= d1 {
        2
    } else if d1 <= d0 {
        1
    } else {
        0
    }
}

const fn nearest_bwy(r: u8, g: u8, b: u8) -> u8 {
    let d0 = sq_dist(r, g, b, 0, 0, 0);
    let d1 = sq_dist(r, g, b, 255, 255, 255);
    let d2 = sq_dist(r, g, b, 235, 200, 0);
    if d2 <= d0 && d2 <= d1 {
        2
    } else if d1 <= d0 {
        1
    } else {
        0
    }
}

const fn nearest_bwry(r: u8, g: u8, b: u8) -> u8 {
    let palette = [(0, 0, 0), (255, 255, 255), (235, 200, 0), (210, 35, 35)];
    nearest_in_palette(r, g, b, &palette)
}

const fn nearest_spectra6(r: u8, g: u8, b: u8) -> u8 {
    let palette = [
        (0, 0, 0),
        (255, 255, 255),
        (235, 200, 0),
        (210, 35, 35),
        (30, 90, 180),
        (36, 122, 69),
    ];
    nearest_in_palette(r, g, b, &palette)
}

const fn nearest_seven_color(r: u8, g: u8, b: u8) -> u8 {
    let palette = [
        (0, 0, 0),
        (255, 255, 255),
        (235, 200, 0),
        (210, 35, 35),
        (30, 90, 180),
        (36, 122, 69),
        (224, 108, 31),
    ];
    nearest_in_palette(r, g, b, &palette)
}

const fn nearest_in_palette(r: u8, g: u8, b: u8, palette: &[(u8, u8, u8)]) -> u8 {
    let mut best_idx = 0usize;
    let mut best_dist = u32::MAX;
    let mut i = 0usize;
    while i < palette.len() {
        let (pr, pg, pb) = palette[i];
        let d = sq_dist(r, g, b, pr, pg, pb);
        if d < best_dist {
            best_dist = d;
            best_idx = i;
        }
        i += 1;
    }
    best_idx as u8
}

fn parse_hex_rgb(hex: &str) -> Option<OdlColor> {
    let bytes = hex.as_bytes();
    match bytes.len() {
        3 => {
            let r = hex_nibble(bytes[0])?;
            let g = hex_nibble(bytes[1])?;
            let b = hex_nibble(bytes[2])?;
            Some(OdlColor::Rgb(r * 17, g * 17, b * 17))
        }
        6 => {
            let r = (hex_nibble(bytes[0])? << 4) | hex_nibble(bytes[1])?;
            let g = (hex_nibble(bytes[2])? << 4) | hex_nibble(bytes[3])?;
            let b = (hex_nibble(bytes[4])? << 4) | hex_nibble(bytes[5])?;
            Some(OdlColor::Rgb(r, g, b))
        }
        _ => None,
    }
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seven_color_matches_canonical_palette_order() {
        // Canonical SevenColor order (matching od-photo/palettes/ideal_seven_color.json):
        // 0=Black, 1=White, 2=Yellow, 3=Red, 4=Blue, 5=Green, 6=Orange.
        assert_eq!(
            OdlColor::Black.to_palette_index(ColorScheme::SevenColor, 0, 0),
            Some(0)
        );
        assert_eq!(
            OdlColor::White.to_palette_index(ColorScheme::SevenColor, 0, 0),
            Some(1)
        );
        assert_eq!(
            OdlColor::Yellow.to_palette_index(ColorScheme::SevenColor, 0, 0),
            Some(2)
        );
        assert_eq!(
            OdlColor::Red.to_palette_index(ColorScheme::SevenColor, 0, 0),
            Some(3)
        );
        assert_eq!(
            OdlColor::Blue.to_palette_index(ColorScheme::SevenColor, 0, 0),
            Some(4)
        );
        assert_eq!(
            OdlColor::Green.to_palette_index(ColorScheme::SevenColor, 0, 0),
            Some(5)
        );
        assert_eq!(
            OdlColor::Rgb(224, 108, 31).to_palette_index(ColorScheme::SevenColor, 0, 0),
            Some(6)
        );
        assert_eq!(
            OdlColor::Rgb(255, 255, 0).to_palette_index(ColorScheme::SevenColor, 0, 0),
            Some(2)
        );
        assert_eq!(
            OdlColor::Rgb(255, 0, 0).to_palette_index(ColorScheme::SevenColor, 0, 0),
            Some(3)
        );
        assert_eq!(
            OdlColor::Rgb(0, 0, 255).to_palette_index(ColorScheme::SevenColor, 0, 0),
            Some(4)
        );
        assert_eq!(
            OdlColor::Rgb(0, 255, 0).to_palette_index(ColorScheme::SevenColor, 0, 0),
            Some(5)
        );
        assert_eq!(
            OdlColor::palette_index_to_rgba(ColorScheme::SevenColor, 2),
            [0xE6, 0xB8, 0x00, 0xFF]
        );
        assert_eq!(
            OdlColor::palette_index_to_rgba(ColorScheme::SevenColor, 3),
            [0xC8, 0x28, 0x29, 0xFF]
        );
        assert_eq!(
            OdlColor::palette_index_to_rgba(ColorScheme::SevenColor, 4),
            [0x1D, 0x5B, 0xB5, 0xFF]
        );
        assert_eq!(
            OdlColor::palette_index_to_rgba(ColorScheme::SevenColor, 5),
            [0x24, 0x7A, 0x45, 0xFF]
        );
    }
}
