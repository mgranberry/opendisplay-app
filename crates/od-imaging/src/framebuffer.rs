use crate::layout::{
    pack_plane_by, resolve_layout, FrameLayout, FrameLayoutError, PlanePackOptions,
};
use crate::scheme::{palette_plane_code, validate_index, ColorScheme};
use crate::ColorProfile;
use core::marker::PhantomData;
use embedded_graphics_core::{
    geometry::{OriginDimensions, Size},
    pixelcolor::PixelColor,
    prelude::{DrawTarget, Pixel},
};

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
    ProfileDrawTargetRequired,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FramebufferProfileError {
    SchemeMismatch,
    GeometryMismatch,
    CodeModeMismatch,
    PassOutOfRange,
    Layout(FrameLayoutError),
}

/// Row-padded, plane-major framebuffer. Each packed row starts on a byte boundary.
pub struct Framebuffer<'a> {
    buf: &'a mut [u8],
    width: u16,
    height: u16,
    scheme: ColorScheme,
    row_bytes: usize,
    plane_bytes: usize,
    raw_panel_codes: bool,
    raw_white_code: u8,
}

impl<'a> Framebuffer<'a> {
    /// Creates a framebuffer for the resolved mode profile's per-frame packing scheme.
    /// For profiles with raw per-pixel panel codes, draw through `draw_profile_target` so the
    /// calibration or panel code map is applied exactly once.
    pub fn new_for_profile(
        buf: &'a mut [u8],
        profile: ColorProfile<'_>,
    ) -> Result<Self, FramebufferError> {
        let mut framebuffer = Self::new(
            buf,
            profile.width(),
            profile.height(),
            profile.frame_scheme(),
        )?;
        framebuffer.raw_panel_codes = profile.uses_raw_panel_codes();
        framebuffer.raw_white_code = profile.white_panel_code();
        Ok(framebuffer)
    }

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
            raw_panel_codes: false,
            raw_white_code: scheme.white_index(),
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

    /// Borrows this packed framebuffer as an embedded-graphics drawing target.
    ///
    /// `color_to_index` must map the selected embedded-graphics color space to
    /// this OpenDisplay scheme's palette. It uses static dispatch and does not
    /// allocate. If the mapper returns an invalid palette index for a later
    /// pixel, pixels earlier in the iterator may already have been written.
    pub fn draw_target_with<C, M>(
        &mut self,
        color_to_index: M,
    ) -> FramebufferDrawTarget<'_, 'a, C, impl Fn(C) -> Result<u8, FramebufferError>>
    where
        C: PixelColor,
        M: Fn(C) -> u8,
    {
        let map = move |color| Ok(color_to_index(color));
        FramebufferDrawTarget {
            framebuffer: self,
            color_to_index: map,
            raw_panel_codes: false,
            _color: PhantomData,
        }
    }

    /// Creates a DrawTarget that maps source colors to profile palette entries,
    /// then to the panel code for the requested mode pass.
    #[allow(clippy::type_complexity)]
    pub fn draw_profile_target<'p, C, M>(
        &mut self,
        profile: ColorProfile<'p>,
        pass: u8,
        palette_index: M,
    ) -> Result<
        FramebufferDrawTarget<'_, 'a, C, impl Fn(C) -> Result<u8, FramebufferError> + 'p>,
        FramebufferProfileError,
    >
    where
        C: PixelColor,
        M: Fn(C) -> u8 + 'p,
    {
        if self.scheme != profile.frame_scheme() {
            return Err(FramebufferProfileError::SchemeMismatch);
        }
        if self.width != profile.width() || self.height != profile.height() {
            return Err(FramebufferProfileError::GeometryMismatch);
        }
        if self.raw_panel_codes != profile.uses_raw_panel_codes() {
            return Err(FramebufferProfileError::CodeModeMismatch);
        }
        if pass >= profile.passes() {
            return Err(FramebufferProfileError::PassOutOfRange);
        }
        let map = move |color| {
            let index = palette_index(color);
            profile
                .pixel_code(index, pass)
                .ok_or(FramebufferError::InvalidPaletteIndex {
                    index,
                    scheme: profile.frame_scheme(),
                })
        };
        Ok(FramebufferDrawTarget {
            framebuffer: self,
            color_to_index: map,
            raw_panel_codes: profile.uses_raw_panel_codes(),
            _color: PhantomData,
        })
    }

    /// Write this framebuffer through the configured panel layout into caller-owned storage.
    /// The input framebuffer remains unchanged; plane transforms and concatenation are shared
    /// with scanline producers through [`pack_plane`].
    pub fn pack_layout(
        &self,
        layout: FrameLayout,
        output: &mut [u8],
    ) -> Result<usize, FrameLayoutError> {
        self.pack_layout_with_white(layout, self.raw_white_code, output)
    }

    fn pack_layout_with_white(
        &self,
        layout: FrameLayout,
        raw_white_code: u8,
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
                    white_code: if self.raw_panel_codes {
                        if planes > 1 {
                            (raw_white_code >> plane) & 1
                        } else {
                            raw_white_code
                        }
                    } else {
                        palette_plane_code(self.scheme, self.scheme.white_index(), plane)
                            .expect("the scheme white index is valid for each plane")
                    },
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

    /// Packs this framebuffer using the display layout resolved into `profile`.
    /// Pass the same profile used to map colors while drawing so edge white codes agree.
    pub fn pack_profile_layout(
        &self,
        profile: ColorProfile<'_>,
        output: &mut [u8],
    ) -> Result<usize, FramebufferProfileError> {
        if self.scheme != profile.frame_scheme() {
            return Err(FramebufferProfileError::SchemeMismatch);
        }
        if self.width != profile.width() || self.height != profile.height() {
            return Err(FramebufferProfileError::GeometryMismatch);
        }
        if self.raw_panel_codes != profile.uses_raw_panel_codes() {
            return Err(FramebufferProfileError::CodeModeMismatch);
        }
        self.pack_layout_with_white(profile.frame_layout(), profile.white_panel_code(), output)
            .map_err(FramebufferProfileError::Layout)
    }

    pub fn set_pixel(&mut self, x: u16, y: u16, index: u8) -> Result<(), FramebufferError> {
        if self.raw_panel_codes {
            return Err(FramebufferError::ProfileDrawTargetRequired);
        }
        self.set_pixel_with_code_mode(x, y, index, false)
    }

    fn set_panel_code(&mut self, x: u16, y: u16, code: u8) -> Result<(), FramebufferError> {
        self.set_pixel_with_code_mode(x, y, code, true)
    }

    fn set_pixel_with_code_mode(
        &mut self,
        x: u16,
        y: u16,
        index: u8,
        raw_code: bool,
    ) -> Result<(), FramebufferError> {
        if x >= self.width || y >= self.height {
            return Err(FramebufferError::OutOfBounds { x, y });
        }
        if raw_code {
            let code_bits = self.scheme.bits().max(self.scheme.planes());
            if usize::from(index) >= (1usize << code_bits) {
                return Err(FramebufferError::InvalidPaletteIndex {
                    index,
                    scheme: self.scheme,
                });
            }
        } else {
            validate_index(self.scheme, index)?;
        }
        let row = usize::from(y) * self.row_bytes;
        let column = usize::from(x);
        for plane in 0..self.scheme.planes() {
            let code = if raw_code {
                if self.scheme.planes() > 1 {
                    (index >> plane) & 1
                } else {
                    index
                }
            } else {
                palette_plane_code(self.scheme, index, plane).ok_or(
                    FramebufferError::InvalidPaletteIndex {
                        index,
                        scheme: self.scheme,
                    },
                )?
            };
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

pub struct FramebufferDrawTarget<'f, 'buf, C, M> {
    framebuffer: &'f mut Framebuffer<'buf>,
    color_to_index: M,
    raw_panel_codes: bool,
    _color: PhantomData<C>,
}

impl<C, M> OriginDimensions for FramebufferDrawTarget<'_, '_, C, M>
where
    C: PixelColor,
    M: Fn(C) -> Result<u8, FramebufferError>,
{
    fn size(&self) -> Size {
        Size::new(
            u32::from(self.framebuffer.width),
            u32::from(self.framebuffer.height),
        )
    }
}

impl<C, M> DrawTarget for FramebufferDrawTarget<'_, '_, C, M>
where
    C: PixelColor,
    M: Fn(C) -> Result<u8, FramebufferError>,
{
    type Color = C;
    type Error = FramebufferError;

    fn draw_iter<I>(&mut self, pixels: I) -> Result<(), Self::Error>
    where
        I: IntoIterator<Item = Pixel<Self::Color>>,
    {
        for Pixel(point, color) in pixels {
            let (Ok(x), Ok(y)) = (u16::try_from(point.x), u16::try_from(point.y)) else {
                continue;
            };
            if x >= self.framebuffer.width || y >= self.framebuffer.height {
                continue;
            }
            let index = (self.color_to_index)(color)?;
            if self.raw_panel_codes {
                self.framebuffer.set_panel_code(x, y, index)?;
            } else {
                self.framebuffer.set_pixel(x, y, index)?;
            }
        }
        Ok(())
    }
}
