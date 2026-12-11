//! Allocation-free framebuffer packing for OpenDisplay palette indices.
#![forbid(unsafe_code)]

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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FramebufferError {
    ZeroDimension,
    SizeOverflow,
    BufferTooSmall { required: usize, available: usize },
    OutOfBounds { x: u16, y: u16 },
    InvalidPaletteIndex { index: u8, scheme: ColorScheme },
}

impl ColorScheme {
    const fn planes(self) -> usize {
        match self {
            Self::BwrDualPlane | Self::BwyDualPlane | Self::Gray4Bpp2 => 2,
            _ => 1,
        }
    }

    fn row_bytes(self, width: usize) -> Option<usize> {
        let bits = match self {
            Self::Mono1Bpp | Self::BwrDualPlane | Self::BwyDualPlane | Self::Gray4Bpp2 => 1,
            Self::Bwry2Bpp => 2,
            Self::Spectra6Nibble | Self::Gray16Bpp4 => 4,
        };
        width.checked_mul(bits)?.checked_add(7).map(|n| n / 8)
    }

    pub fn required_len(self, width: u16, height: u16) -> Result<usize, FramebufferError> {
        if width == 0 || height == 0 {
            return Err(FramebufferError::ZeroDimension);
        }
        self.row_bytes(usize::from(width))
            .and_then(|row| row.checked_mul(usize::from(height)))
            .and_then(|plane| plane.checked_mul(self.planes()))
            .ok_or(FramebufferError::SizeOverflow)
    }
}

/// Row-padded, plane-major framebuffer. Each packed row starts on a byte boundary.
pub struct Framebuffer<'a> {
    buf: &'a mut [u8],
    width: u16,
    height: u16,
    scheme: ColorScheme,
    row_bytes: usize,
    plane_bytes: usize,
}

impl<'a> Framebuffer<'a> {
    pub fn new(
        buf: &'a mut [u8],
        width: u16,
        height: u16,
        scheme: ColorScheme,
    ) -> Result<Self, FramebufferError> {
        let required = scheme.required_len(width, height)?;
        if buf.len() < required {
            return Err(FramebufferError::BufferTooSmall {
                required,
                available: buf.len(),
            });
        }
        let row_bytes = scheme
            .row_bytes(usize::from(width))
            .ok_or(FramebufferError::SizeOverflow)?;
        let plane_bytes = row_bytes
            .checked_mul(usize::from(height))
            .ok_or(FramebufferError::SizeOverflow)?;
        buf[..required].fill(0);
        Ok(Self {
            buf: &mut buf[..required],
            width,
            height,
            scheme,
            row_bytes,
            plane_bytes,
        })
    }

    pub const fn width(&self) -> u16 {
        self.width
    }
    pub const fn height(&self) -> u16 {
        self.height
    }
    pub const fn scheme(&self) -> ColorScheme {
        self.scheme
    }
    pub fn as_bytes(&self) -> &[u8] {
        self.buf
    }
    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        self.buf
    }

    pub fn set_pixel(&mut self, x: u16, y: u16, index: u8) -> Result<(), FramebufferError> {
        if x >= self.width || y >= self.height {
            return Err(FramebufferError::OutOfBounds { x, y });
        }
        validate_index(self.scheme, index)?;
        let row = usize::from(y) * self.row_bytes;
        let column = usize::from(x);
        match self.scheme {
            ColorScheme::Mono1Bpp => {
                set_bit(&mut self.buf[row + column / 8], column % 8, index != 0)
            }
            ColorScheme::BwrDualPlane | ColorScheme::BwyDualPlane => {
                let (bw, accent) = if self.scheme == ColorScheme::BwrDualPlane {
                    (index == 1 || index == 2, index == 2)
                } else {
                    (index == 1, index == 2)
                };
                set_bit(&mut self.buf[row + column / 8], column % 8, bw);
                set_bit(
                    &mut self.buf[self.plane_bytes + row + column / 8],
                    column % 8,
                    accent,
                );
            }
            ColorScheme::Gray4Bpp2 => {
                // Firmware u8Colors_4gray mapping, split code bit 0 into plane 0 and bit 1 into plane 1.
                let code = [3u8, 1, 2, 0][usize::from(index)];
                set_bit(&mut self.buf[row + column / 8], column % 8, code & 1 != 0);
                set_bit(
                    &mut self.buf[self.plane_bytes + row + column / 8],
                    column % 8,
                    code & 2 != 0,
                );
            }
            ColorScheme::Bwry2Bpp => {
                set_cell(&mut self.buf[row + column / 4], column % 4, 2, index)
            }
            ColorScheme::Spectra6Nibble => {
                let code = match index {
                    0..=3 => index,
                    4 => 5,
                    5 => 6,
                    _ => unreachable!(),
                };
                set_cell(&mut self.buf[row + column / 2], column % 2, 4, code);
            }
            ColorScheme::Gray16Bpp4 => {
                set_cell(&mut self.buf[row + column / 2], column % 2, 4, index)
            }
        }
        Ok(())
    }
}

fn validate_index(scheme: ColorScheme, index: u8) -> Result<(), FramebufferError> {
    let valid = match scheme {
        ColorScheme::Mono1Bpp => index <= 1,
        ColorScheme::BwrDualPlane | ColorScheme::BwyDualPlane | ColorScheme::Bwry2Bpp => index <= 3,
        ColorScheme::Spectra6Nibble => index <= 5,
        ColorScheme::Gray4Bpp2 => index <= 3,
        ColorScheme::Gray16Bpp4 => index <= 15,
    };
    if valid {
        Ok(())
    } else {
        Err(FramebufferError::InvalidPaletteIndex { index, scheme })
    }
}

fn set_bit(byte: &mut u8, position: usize, value: bool) {
    let mask = 1 << (7 - position);
    if value {
        *byte |= mask;
    } else {
        *byte &= !mask;
    }
}

fn set_cell(byte: &mut u8, position: usize, bits: usize, value: u8) {
    let shift = 8 - bits * (position + 1);
    let mask = (((1u16 << bits) - 1) as u8) << shift;
    *byte = (*byte & !mask) | ((value << shift) & mask);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mono_rows_pad_and_pack_msb_first() {
        let mut bytes = [0xff; 2];
        let mut fb = Framebuffer::new(&mut bytes, 9, 1, ColorScheme::Mono1Bpp).unwrap();
        for x in [0, 2, 8] {
            fb.set_pixel(x, 0, 1).unwrap();
        }
        assert_eq!(fb.as_bytes(), &[0xa0, 0x80]);
    }

    #[test]
    fn dual_planes_are_plane_major_and_map_bwr_bwy_differently() {
        let mut bytes = [0; 2];
        let mut bwr = Framebuffer::new(&mut bytes, 1, 1, ColorScheme::BwrDualPlane).unwrap();
        bwr.set_pixel(0, 0, 2).unwrap();
        assert_eq!(bwr.as_bytes(), &[0x80, 0x80]);
        let mut bwy = Framebuffer::new(&mut bytes, 1, 1, ColorScheme::BwyDualPlane).unwrap();
        bwy.set_pixel(0, 0, 2).unwrap();
        assert_eq!(bwy.as_bytes(), &[0, 0x80]);
    }

    #[test]
    fn packed_cells_and_spectra_codes_match_upstream_mapping() {
        let mut bwry = [0; 1];
        let mut fb = Framebuffer::new(&mut bwry, 4, 1, ColorScheme::Bwry2Bpp).unwrap();
        for (x, i) in [0, 1, 2, 3].into_iter().enumerate() {
            fb.set_pixel(x as u16, 0, i).unwrap();
        }
        assert_eq!(fb.as_bytes(), &[0x1b]);
        let mut spectra = [0; 1];
        let mut fb = Framebuffer::new(&mut spectra, 2, 1, ColorScheme::Spectra6Nibble).unwrap();
        fb.set_pixel(0, 0, 4).unwrap();
        fb.set_pixel(1, 0, 5).unwrap();
        assert_eq!(fb.as_bytes(), &[0x56]);
        assert!(matches!(
            fb.set_pixel(0, 0, 6),
            Err(FramebufferError::InvalidPaletteIndex { .. })
        ));
    }

    #[test]
    fn odd_width_cells_zero_pad_each_row() {
        let mut bwry = [0; 1];
        let mut fb = Framebuffer::new(&mut bwry, 3, 1, ColorScheme::Bwry2Bpp).unwrap();
        for (x, index) in [1, 2, 3].into_iter().enumerate() {
            fb.set_pixel(x as u16, 0, index).unwrap();
        }
        assert_eq!(fb.as_bytes(), &[0x6c]);

        let mut spectra = [0; 2];
        let mut fb = Framebuffer::new(&mut spectra, 3, 1, ColorScheme::Spectra6Nibble).unwrap();
        for (x, index) in [4, 5, 0].into_iter().enumerate() {
            fb.set_pixel(x as u16, 0, index).unwrap();
        }
        assert_eq!(fb.as_bytes(), &[0x56, 0x00]);

        let mut gray16 = [0; 2];
        let mut fb = Framebuffer::new(&mut gray16, 3, 1, ColorScheme::Gray16Bpp4).unwrap();
        for (x, index) in [10, 11, 12].into_iter().enumerate() {
            fb.set_pixel(x as u16, 0, index).unwrap();
        }
        assert_eq!(fb.as_bytes(), &[0xab, 0xc0]);

        let mut gray4 = [0; 2];
        let mut fb = Framebuffer::new(&mut gray4, 3, 1, ColorScheme::Gray4Bpp2).unwrap();
        for (x, index) in [0, 1, 2].into_iter().enumerate() {
            fb.set_pixel(x as u16, 0, index).unwrap();
        }
        assert_eq!(fb.as_bytes(), &[0xc0, 0xa0]);
    }

    #[test]
    fn gray_formats_and_invalid_storage_are_checked() {
        let mut planes = [0; 2];
        let mut gray4 = Framebuffer::new(&mut planes, 1, 1, ColorScheme::Gray4Bpp2).unwrap();
        gray4.set_pixel(0, 0, 0).unwrap();
        assert_eq!(gray4.as_bytes(), &[0x80, 0x80]);
        let mut gray16 = [0; 1];
        let mut gray = Framebuffer::new(&mut gray16, 2, 1, ColorScheme::Gray16Bpp4).unwrap();
        gray.set_pixel(0, 0, 10).unwrap();
        gray.set_pixel(1, 0, 15).unwrap();
        assert_eq!(gray.as_bytes(), &[0xaf]);
        assert!(matches!(
            Framebuffer::new(&mut [], 1, 1, ColorScheme::Mono1Bpp),
            Err(FramebufferError::BufferTooSmall { .. })
        ));
        assert_eq!(
            ColorScheme::Mono1Bpp.required_len(0, 2),
            Err(FramebufferError::ZeroDimension)
        );
    }
}
