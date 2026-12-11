//! Color scheme metadata and palette-to-plane code mappings.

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
}

impl ColorScheme {
    pub(crate) const fn planes(self) -> usize {
        match self {
            Self::BwrDualPlane | Self::BwyDualPlane | Self::Gray4Bpp2 => 2,
            _ => 1,
        }
    }

    pub(crate) const fn bits(self) -> usize {
        match self {
            Self::Mono1Bpp | Self::BwrDualPlane | Self::BwyDualPlane | Self::Gray4Bpp2 => 1,
            Self::Bwry2Bpp => 2,
            Self::Spectra6Nibble | Self::Gray16Bpp4 => 4,
        }
    }

    pub(crate) const fn white_index(self) -> u8 {
        match self {
            Self::Gray16Bpp4 => 15,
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
    let palette_size = match scheme {
        ColorScheme::Mono1Bpp => 2,
        ColorScheme::BwrDualPlane
        | ColorScheme::BwyDualPlane
        | ColorScheme::Bwry2Bpp
        | ColorScheme::Gray4Bpp2 => 4,
        ColorScheme::Spectra6Nibble => 6,
        ColorScheme::Gray16Bpp4 => 16,
    };
    let valid = index < palette_size;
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
        ColorScheme::Gray4Bpp2 => ([3u8, 1, 2, 0][usize::from(index)] >> plane) & 1,
        ColorScheme::Bwry2Bpp | ColorScheme::Gray16Bpp4 => index,
        ColorScheme::Spectra6Nibble => match index {
            0..=3 => index,
            4 => 5,
            5 => 6,
            _ => return None,
        },
    })
}
