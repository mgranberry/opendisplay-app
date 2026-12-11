use crate::layout::{
    pack_plane_by, resolve_layout, FrameLayout, FrameLayoutError, PlanePackOptions,
};
use crate::scheme::{palette_plane_code, validate_index, ColorScheme};

fn set_cell(byte: &mut u8, position: usize, bits: usize, value: u8) {
    let shift = 8 - bits * (position + 1);
    let mask = (((1u16 << bits) - 1) as u8) << shift;
    *byte = (*byte & !mask) | ((value << shift) & mask);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FramebufferError {
    ZeroDimension,
    SizeOverflow,
    BufferTooSmall { required: usize, available: usize },
    OutOfBounds { x: u16, y: u16 },
    InvalidPaletteIndex { index: u8, scheme: ColorScheme },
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

    /// Write this framebuffer through the configured panel layout into caller-owned storage.
    /// The input framebuffer remains unchanged; plane transforms and concatenation are shared
    /// with scanline producers through [`pack_plane`].
    pub fn pack_layout(
        &self,
        layout: FrameLayout,
        output: &mut [u8],
    ) -> Result<usize, FrameLayoutError> {
        let width = usize::from(self.width);
        let height = usize::from(self.height);
        let planes = self.scheme.planes();
        let bits = self.scheme.bits();
        let geometry = resolve_layout(layout, bits, width, height, planes)?;
        let required = geometry
            .plane_bytes
            .checked_mul(planes)
            .ok_or(FrameLayoutError::SizeOverflow)?;
        if output.len() < required {
            return Err(FrameLayoutError::BufferTooSmall {
                required,
                available: output.len(),
            });
        }
        let source_row_bytes = self.row_bytes;
        let source_plane_bytes = self.plane_bytes;
        for plane in 0..planes {
            let packed_plane =
                &self.buf[plane * source_plane_bytes..(plane + 1) * source_plane_bytes];
            let output_plane =
                &mut output[plane * geometry.plane_bytes..(plane + 1) * geometry.plane_bytes];
            pack_plane_by(
                width * height,
                width,
                height,
                PlanePackOptions {
                    bits: bits as u8,
                    layout,
                    white_code: palette_plane_code(self.scheme, self.scheme.white_index(), plane)
                        .expect("the scheme white index is valid for each plane"),
                    plane: plane as u8,
                    plane_count: planes as u8,
                },
                output_plane,
                |i| {
                    let y = i / width;
                    let x = i % width;
                    let bits = self.scheme.bits();
                    let bit_offset = x * bits;
                    (packed_plane[y * source_row_bytes + bit_offset / 8]
                        >> (8 - bits - bit_offset % 8))
                        & ((1 << bits) - 1) as u8
                },
            )?;
        }
        Ok(required)
    }

    pub fn set_pixel(&mut self, x: u16, y: u16, index: u8) -> Result<(), FramebufferError> {
        if x >= self.width || y >= self.height {
            return Err(FramebufferError::OutOfBounds { x, y });
        }
        validate_index(self.scheme, index)?;
        let row = usize::from(y) * self.row_bytes;
        let column = usize::from(x);
        for plane in 0..self.scheme.planes() {
            let code = palette_plane_code(self.scheme, index, plane).ok_or(
                FramebufferError::InvalidPaletteIndex {
                    index,
                    scheme: self.scheme,
                },
            )?;
            let plane_offset = plane * self.plane_bytes;
            let bits = self.scheme.bits();
            let cells_per_byte = 8 / bits;
            let byte_index = plane_offset + row + column / cells_per_byte;
            set_cell(
                &mut self.buf[byte_index],
                column % cells_per_byte,
                bits,
                code,
            );
        }
        Ok(())
    }
}
