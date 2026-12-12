//! Color scheme metadata and palette-to-plane code mappings.

// Values follow OD_COLOR_SCHEME_* in the pinned
// `upstream/opendisplay-protocol/src/opendisplay_structs.h` enum.
pub(crate) const GRAY4_DEFAULT_CODE_MAP: [u8; 4] = [3, 1, 2, 0];

const DISPLAY_SCHEME_MONO: u8 = 0;
const DISPLAY_SCHEME_BWR: u8 = 1;
const DISPLAY_SCHEME_BWY: u8 = 2;
const DISPLAY_SCHEME_BWRY: u8 = 3;
const DISPLAY_SCHEME_BWGBRY: u8 = 4;
const DISPLAY_SCHEME_GRAY4: u8 = 5;
const DISPLAY_SCHEME_GRAY16: u8 = 6;
const DISPLAY_SCHEME_SEVEN_COLOR: u8 = 7;

/// Pixel packing used by the supported OpenDisplay panel color schemes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ColorScheme {
    Mono1Bpp = 0,
    BwrDualPlane = 1,
    BwyDualPlane = 2,
    Bwry2Bpp = 3,
    Spectra6Nibble = 4,
    Gray4Bpp2 = 5,
    Gray16Bpp4 = 6,
    SevenColor = 7,
}

impl ColorScheme {
    /// Resolve a DisplayConfig `color_scheme` value supported by this packer.
    /// Mode-only schemes such as BWRY16 (10) need calibration and pass selection.
    pub const fn from_display_config(value: u8) -> Option<Self> {
        match value {
            DISPLAY_SCHEME_MONO => Some(Self::Mono1Bpp),
            DISPLAY_SCHEME_BWR => Some(Self::BwrDualPlane),
            DISPLAY_SCHEME_BWY => Some(Self::BwyDualPlane),
            DISPLAY_SCHEME_BWRY => Some(Self::Bwry2Bpp),
            DISPLAY_SCHEME_BWGBRY => Some(Self::Spectra6Nibble),
            DISPLAY_SCHEME_GRAY4 => Some(Self::Gray4Bpp2),
            DISPLAY_SCHEME_GRAY16 => Some(Self::Gray16Bpp4),
            DISPLAY_SCHEME_SEVEN_COLOR => Some(Self::SevenColor),
            _ => None,
        }
    }

    pub(crate) const fn planes(self) -> usize {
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

    pub(crate) const fn bits(self) -> usize {
        match self {
            Self::Mono1Bpp | Self::BwrDualPlane | Self::BwyDualPlane | Self::Gray4Bpp2 => 1,
            Self::Bwry2Bpp => 2,
            Self::Spectra6Nibble | Self::Gray16Bpp4 | Self::SevenColor => 4,
        }
    }

    pub(crate) const fn white_index(self) -> u8 {
        match self {
            Self::Gray16Bpp4 => 15,
            Self::Gray4Bpp2 => 3,
            _ => 1,
        }
    }

    pub(crate) fn row_bytes(self, width: usize) -> Option<usize> {
        width
            .checked_mul(self.bits())?
            .checked_add(7)
            .map(|bits| bits / 8)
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

pub(crate) fn palette_plane_code(scheme: ColorScheme, index: u8, plane: usize) -> Option<u8> {
    if plane >= scheme.planes() || validate_index(scheme, index).is_err() {
        return None;
    }
    Some(match scheme {
        ColorScheme::Mono1Bpp => index,
        ColorScheme::BwrDualPlane => match plane {
            0 => u8::from(index == 1 || index == 2),
            _ => u8::from(index == 2),
        },
        ColorScheme::BwyDualPlane => match plane {
            0 => u8::from(index == 1),
            _ => u8::from(index == 2),
        },
        ColorScheme::Gray4Bpp2 => (GRAY4_DEFAULT_CODE_MAP[usize::from(index)] >> plane) & 1,
        ColorScheme::Bwry2Bpp | ColorScheme::Gray16Bpp4 | ColorScheme::SevenColor => index,
        ColorScheme::Spectra6Nibble => spectra6_panel_code(index)?,
    })
}

pub(crate) const fn spectra6_panel_code(index: u8) -> Option<u8> {
    match index {
        0..=3 => Some(index),
        4 => Some(5),
        5 => Some(6),
        _ => None,
    }
}
