//! Color scheme metadata and palette-to-plane code mappings.

use od_proto::drive_modes::PanelCode;
use od_proto::generated::wire_constants as wire;

/// Validated canonical OpenDisplay palette index (`0..scheme.palette_len()`),
/// distinct from a hardware [`PanelCode`].
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PaletteIndex(u8);

impl PaletteIndex {
    pub const fn raw(self) -> u8 {
        self.0
    }
}

// Values follow OD_COLOR_SCHEME_* in the pinned
// `upstream/opendisplay-protocol/src/opendisplay_structs.h` enum.
pub(crate) const GRAY4_DEFAULT_CODE_MAP: [u8; 4] = [3, 1, 2, 0];

/// Pixel packing used by the supported OpenDisplay panel color schemes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ColorScheme {
    Mono1Bpp = wire::ColorScheme::Mono as u8,
    BwrDualPlane = wire::ColorScheme::Bwr as u8,
    BwyDualPlane = wire::ColorScheme::Bwy as u8,
    Bwry2Bpp = wire::ColorScheme::Bwry as u8,
    Spectra6Nibble = wire::ColorScheme::Bwgbry as u8,
    Gray4Bpp2 = wire::ColorScheme::Gray4 as u8,
    Gray16Bpp4 = wire::ColorScheme::Gray16 as u8,
    SevenColor = wire::ColorScheme::SevenColor as u8,
}

impl ColorScheme {
    /// Resolve a DisplayConfig `color_scheme` value supported by this packer.
    /// Mode-only schemes such as BWRY16 (10) need calibration and pass selection.
    pub const fn from_display_config(value: u8) -> Option<Self> {
        let Some(scheme) = wire::ColorScheme::from_wire(value as u32) else {
            return None;
        };
        match scheme {
            wire::ColorScheme::Mono => Some(Self::Mono1Bpp),
            wire::ColorScheme::Bwr => Some(Self::BwrDualPlane),
            wire::ColorScheme::Bwy => Some(Self::BwyDualPlane),
            wire::ColorScheme::Bwry => Some(Self::Bwry2Bpp),
            wire::ColorScheme::Bwgbry => Some(Self::Spectra6Nibble),
            wire::ColorScheme::Gray4 => Some(Self::Gray4Bpp2),
            wire::ColorScheme::Gray16 => Some(Self::Gray16Bpp4),
            wire::ColorScheme::SevenColor => Some(Self::SevenColor),
            _ => None,
        }
    }

    /// Number of sequential wire planes emitted for this color scheme (`1` or `2`).
    pub const fn planes(self) -> usize {
        match self {
            Self::BwrDualPlane | Self::BwyDualPlane | Self::Gray4Bpp2 => 2,
            _ => 1,
        }
    }

    /// Number of canonical palette indices accepted for this scheme.
    pub const fn palette_len(self) -> u8 {
        match self {
            Self::Mono1Bpp => 2,
            Self::BwrDualPlane | Self::BwyDualPlane | Self::Bwry2Bpp | Self::Gray4Bpp2 => 4,
            Self::Spectra6Nibble => 6,
            Self::Gray16Bpp4 => 16,
            Self::SevenColor => 7,
        }
    }

    /// Bits per pixel packed into each plane (`1`, `2`, or `4`).
    pub const fn bits_per_pixel(self) -> usize {
        self.bits()
    }

    pub(crate) const fn bits(self) -> usize {
        match self {
            Self::Mono1Bpp | Self::BwrDualPlane | Self::BwyDualPlane | Self::Gray4Bpp2 => 1,
            Self::Bwry2Bpp => 2,
            Self::Spectra6Nibble | Self::Gray16Bpp4 | Self::SevenColor => 4,
        }
    }

    /// Canonical white palette index for this color scheme.
    pub const fn white_index(self) -> u8 {
        match self {
            Self::Gray16Bpp4 => 15,
            Self::Gray4Bpp2 => 3,
            _ => 1,
        }
    }

    /// Number of packed bytes required for one row of `width` pixels in a single plane.
    pub const fn row_bytes(self, width: usize) -> Option<usize> {
        let Some(bits) = width.checked_mul(self.bits()) else {
            return None;
        };
        let Some(padded) = bits.checked_add(7) else {
            return None;
        };
        Some(padded / 8)
    }

    /// Map a canonical palette `index` to its packed code for `plane`.
    pub const fn plane_code(self, index: u8, plane: usize) -> Option<u8> {
        palette_plane_code(self, index, plane)
    }

    /// Validates that `raw` is a legal canonical palette index for `self`.
    pub const fn validate_palette_index(self, raw: u8) -> Option<PaletteIndex> {
        if raw < self.palette_len() {
            Some(PaletteIndex(raw))
        } else {
            None
        }
    }

    /// Maps a validated [`PaletteIndex`] to its hardware [`PanelCode`] for single-plane schemes.
    pub const fn single_plane_panel_code(self, idx: PaletteIndex) -> Option<PanelCode> {
        if self.planes() != 1 {
            return None;
        }
        match palette_plane_code(self, idx.raw(), 0) {
            Some(code) => Some(PanelCode::from_raw(code)),
            None => None,
        }
    }

    /// Packs one row of `width` canonical palette indices for `plane` into `out`
    /// (MSB-first, padding any trailing sub-byte slots with `pad_index`'s plane code).
    ///
    /// Returns the number of packed bytes written (`row_bytes(width).min(out.len())`).
    /// Out-of-range palette indices fall back to `pad_index`'s plane code (or `0`).
    pub fn pack_row_plane_by(
        self,
        plane: usize,
        width: usize,
        pad_index: u8,
        out: &mut [u8],
        mut index_at: impl FnMut(usize) -> u8,
    ) -> usize {
        if plane >= self.planes() {
            return 0;
        }
        let Some(row_bytes) = self.row_bytes(width) else {
            return 0;
        };
        let bytes = row_bytes.min(out.len());
        let bits = self.bits();
        let cells_per_byte = 8 / bits;
        let pad_code = palette_plane_code(self, pad_index, plane).unwrap_or_default();
        for (byte_idx, dst) in out[..bytes].iter_mut().enumerate() {
            let base_x = byte_idx * cells_per_byte;
            let mut byte = 0u8;
            let mut slot = 0usize;
            while slot < cells_per_byte {
                let x = base_x + slot;
                let code = if x < width {
                    palette_plane_code(self, index_at(x), plane).unwrap_or(pad_code)
                } else {
                    pad_code
                };
                let shift = (cells_per_byte - 1 - slot) * bits;
                byte |= code << shift;
                slot += 1;
            }
            *dst = byte;
        }
        bytes
    }

    /// Packs one row slice of canonical palette `indices` for `plane` into `out`
    /// (MSB-first, padding any trailing sub-byte slots with `pad_index`'s plane code).
    pub fn pack_row_plane(
        self,
        plane: usize,
        indices: &[u8],
        pad_index: u8,
        out: &mut [u8],
    ) -> usize {
        self.pack_row_plane_by(plane, indices.len(), pad_index, out, |x| indices[x])
    }

    pub fn required_len(self, width: u16, height: u16) -> Result<usize, super::FramebufferError> {
        if width == 0 || height == 0 {
            return Err(super::FramebufferError::ZeroDimension);
        }
        self.row_bytes(usize::from(width))
            .and_then(|row| row.checked_mul(usize::from(height)))
            .and_then(|plane| plane.checked_mul(self.planes()))
            .ok_or(super::FramebufferError::SizeOverflow)
    }
}

pub(crate) fn validate_index(
    scheme: ColorScheme,
    index: u8,
) -> Result<(), super::FramebufferError> {
    let valid = index < scheme.palette_len();
    if valid {
        Ok(())
    } else {
        Err(super::FramebufferError::InvalidPaletteIndex { index, scheme })
    }
}

pub(crate) const fn palette_plane_code(scheme: ColorScheme, index: u8, plane: usize) -> Option<u8> {
    if plane >= scheme.planes() || index >= scheme.palette_len() {
        return None;
    }
    Some(match scheme {
        ColorScheme::Mono1Bpp => index,
        ColorScheme::BwrDualPlane => match plane {
            0 => {
                if index == 1 || index == 2 {
                    1
                } else {
                    0
                }
            }
            _ => {
                if index == 2 {
                    1
                } else {
                    0
                }
            }
        },
        ColorScheme::BwyDualPlane => match plane {
            0 => {
                if index == 1 {
                    1
                } else {
                    0
                }
            }
            _ => {
                if index == 2 {
                    1
                } else {
                    0
                }
            }
        },
        ColorScheme::Gray4Bpp2 => (GRAY4_DEFAULT_CODE_MAP[index as usize] >> plane) & 1,
        ColorScheme::Bwry2Bpp | ColorScheme::Gray16Bpp4 | ColorScheme::SevenColor => index,
        ColorScheme::Spectra6Nibble => match spectra6_panel_code(index) {
            Some(code) => code,
            None => return None,
        },
    })
}

/// Convert a logical palette entry to its final packed panel code.
pub(crate) fn palette_panel_code(scheme: ColorScheme, index: u8) -> Option<u8> {
    if validate_index(scheme, index).is_err() {
        return None;
    }
    let mut code = 0;
    for plane in 0..scheme.planes() {
        code |= palette_plane_code(scheme, index, plane)? << plane;
    }
    Some(code)
}

pub(crate) const fn spectra6_panel_code(index: u8) -> Option<u8> {
    match index {
        0..=3 => Some(index),
        4 => Some(5),
        5 => Some(6),
        _ => None,
    }
}
