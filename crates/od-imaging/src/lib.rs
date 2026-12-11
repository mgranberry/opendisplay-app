//! Allocation-free framebuffer packing for OpenDisplay palette indices.
#![forbid(unsafe_code)]

mod layout;
use layout::{map_layout_cell, pack_code_byte, pack_plane_by, COLUMN_MAJOR, MAX_CELLS_PER_BYTE};
pub use layout::{pack_plane, resolve_layout, FrameGeometry, FrameLayout, FrameLayoutError};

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

    const fn bits(self) -> usize {
        match self {
            Self::Mono1Bpp | Self::BwrDualPlane | Self::BwyDualPlane | Self::Gray4Bpp2 => 1,
            Self::Bwry2Bpp => 2,
            Self::Spectra6Nibble | Self::Gray16Bpp4 => 4,
        }
    }

    const fn white_index(self) -> u8 {
        match self {
            Self::Gray16Bpp4 => 15,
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
                bits,
                layout,
                palette_plane_code(self.scheme, self.scheme.white_index(), plane)
                    .expect("the scheme white index is valid for each plane"),
                plane,
                planes,
                output_plane,
                |i| {
                    let y = i / width;
                    let x = i % width;
                    match self.scheme {
                        ColorScheme::Mono1Bpp
                        | ColorScheme::BwrDualPlane
                        | ColorScheme::BwyDualPlane
                        | ColorScheme::Gray4Bpp2 => {
                            (packed_plane[y * source_row_bytes + x / 8] >> (7 - x % 8)) & 1
                        }
                        ColorScheme::Bwry2Bpp => {
                            (packed_plane[y * source_row_bytes + x / 4] >> (6 - 2 * (x % 4))) & 3
                        }
                        ColorScheme::Spectra6Nibble | ColorScheme::Gray16Bpp4 => {
                            (packed_plane[y * source_row_bytes + x / 2] >> (4 - 4 * (x % 2))) & 0x0f
                        }
                    }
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
            match self.scheme.bits() {
                1 => set_bit(
                    &mut self.buf[plane_offset + row + column / 8],
                    column % 8,
                    code != 0,
                ),
                2 => set_cell(&mut self.buf[row + column / 4], column % 4, 2, code),
                4 => set_cell(&mut self.buf[row + column / 2], column % 2, 4, code),
                _ => unreachable!(),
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

fn palette_plane_code(scheme: ColorScheme, index: u8, plane: usize) -> Option<u8> {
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

/// Immutable transform information shared by framebuffer and framebuffer-free renderers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScanlinePlan {
    width: u16,
    height: u16,
    scheme: ColorScheme,
    layout: FrameLayout,
    geometry: FrameGeometry,
}

impl ScanlinePlan {
    pub const fn width(&self) -> u16 {
        self.width
    }

    pub const fn height(&self) -> u16 {
        self.height
    }

    pub const fn scheme(&self) -> ColorScheme {
        self.scheme
    }

    pub const fn layout(&self) -> FrameLayout {
        self.layout
    }

    pub const fn geometry(&self) -> FrameGeometry {
        self.geometry
    }

    pub fn source_cell(
        &self,
        part: usize,
        stream_row: usize,
        stream_col: usize,
    ) -> Option<ScanlineCell> {
        map_layout_cell(
            self.layout,
            self.geometry,
            usize::from(self.width),
            usize::from(self.height),
            part,
            stream_row,
            stream_col,
        )
        .map(|cell| ScanlineCell {
            x: cell.source_x,
            y: cell.source_y,
            inside_panel: cell.inside_panel,
        })
    }

    /// Map one cell in the transformed stream grid to its source pixel.
    /// `stream_col` includes interleaved cells and `None` means layout padding.
    pub fn source_pixel(
        &self,
        part: usize,
        stream_row: usize,
        stream_col: usize,
    ) -> Option<(usize, usize)> {
        self.source_cell(part, stream_row, stream_col)
            .filter(|cell| cell.inside_panel)
            .map(|cell| (cell.x, cell.y))
    }
}

/// Coordinate information for a transformed stream cell. `inside_panel` distinguishes white split
/// padding from unused bit slots at the end of a packed byte.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScanlineCell {
    pub x: usize,
    pub y: usize,
    pub inside_panel: bool,
}

/// Maximum rectangle of packed bytes a client can render in one pull.
///
/// For row-major layouts, width is a horizontal byte stripe and height can exceed one only when
/// the full stream row fits. For column-major layouts, height is a vertical stripe and width can
/// exceed one only when the full stream height fits. This keeps each request contiguous in wire
/// order while letting clients choose a shape that matches their renderer and scratch storage.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScanlineShape {
    pub byte_columns: usize,
    pub rows: usize,
}

/// One contiguous rectangle of bytes in the transformed wire stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScanlineRequest {
    pub plane: usize,
    pub part: usize,
    pub first_stream_row: usize,
    pub first_packed_column: usize,
    pub rows: usize,
    pub byte_columns: usize,
    pub cells_per_byte: usize,
    pub column_major: bool,
}

impl ScanlineRequest {
    pub fn pixel_count(self) -> usize {
        self.rows
            .saturating_mul(self.byte_columns)
            .saturating_mul(self.cells_per_byte)
    }

    /// Map a pixel slot in the callback buffer to its source coordinate. `None` is padding.
    pub fn source_cell(self, plan: &ScanlinePlan, pixel_offset: usize) -> Option<ScanlineCell> {
        if self.rows == 0
            || self.byte_columns == 0
            || self.cells_per_byte == 0
            || pixel_offset >= self.pixel_count()
        {
            return None;
        }
        let slot = pixel_offset % self.cells_per_byte;
        let byte_offset = pixel_offset / self.cells_per_byte;
        let (stream_row, packed_column) = if self.column_major {
            (
                self.first_stream_row.checked_add(byte_offset % self.rows)?,
                self.first_packed_column
                    .checked_add(byte_offset / self.rows)?,
            )
        } else {
            (
                self.first_stream_row
                    .checked_add(byte_offset / self.byte_columns)?,
                self.first_packed_column
                    .checked_add(byte_offset % self.byte_columns)?,
            )
        };
        let stream_col = packed_column
            .checked_mul(self.cells_per_byte)?
            .checked_add(slot)?;
        plan.source_cell(self.part, stream_row, stream_col)
    }

    pub fn source_pixel(self, plan: &ScanlinePlan, pixel_offset: usize) -> Option<(usize, usize)> {
        self.source_cell(plan, pixel_offset)
            .filter(|cell| cell.inside_panel)
            .map(|cell| (cell.x, cell.y))
    }
}

/// Renders palette indices directly in transformed wire order into caller-owned scratch.
///
/// The client chooses a supported `ScanlineShape` for each pull. The packer clips it to the next
/// contiguous wire rectangle and passes the transform plan and coordinate mapping to the source.
/// Fill `pixels` in request order; this lets a renderer visit the source coordinates in the needed
/// order without a framebuffer or a reorder buffer. Callbacks can be split differently as output
/// capacity changes and may repeat on retry, so each source coordinate must produce the same index
/// throughout a frame. Dithering across block boundaries must preserve the same neighbor context.
pub trait ScanlineSource {
    type Error;

    fn render_block(
        &mut self,
        plan: &ScanlinePlan,
        request: ScanlineRequest,
        pixels: &mut [u8],
    ) -> Result<(), Self::Error>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScanlineError<E> {
    EmptyPixelScratch,
    EmptyShape,
    Source(E),
    InvalidPaletteIndex { index: u8, scheme: ColorScheme },
}

/// Error while filling caller output. `written` bytes form a valid prefix; the byte that failed
/// was not written and can be retried if the source is repeatable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScanlineWriteError<E> {
    pub written: usize,
    pub error: ScanlineError<E>,
}

/// Stateful pull encoder that emits a complete frame without owning pixel or output storage.
///
/// The caller owns scratch and output storage and chooses a shape per call. Each callback receives
/// a contiguous rectangle in wire order; the client can choose narrow stripes when that best fits
/// its renderer. Dual-plane schemes request every row for plane 0 before any row for plane 1.
pub struct ScanlinePacker {
    plan: ScanlinePlan,
    total_bytes: usize,
    cursor: usize,
}

impl ScanlinePacker {
    pub fn new(
        width: u16,
        height: u16,
        scheme: ColorScheme,
        layout: FrameLayout,
    ) -> Result<Self, FrameLayoutError> {
        let width_usize = usize::from(width);
        let height_usize = usize::from(height);
        let planes = scheme.planes();
        let geometry = resolve_layout(layout, scheme.bits(), width_usize, height_usize, planes)?;
        let total_bytes = geometry
            .plane_bytes
            .checked_mul(planes)
            .ok_or(FrameLayoutError::SizeOverflow)?;
        Ok(Self {
            plan: ScanlinePlan {
                width,
                height,
                scheme,
                layout,
                geometry,
            },
            total_bytes,
            cursor: 0,
        })
    }

    pub const fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub const fn plan(&self) -> ScanlinePlan {
        self.plan
    }

    pub const fn is_complete(&self) -> bool {
        self.cursor == self.total_bytes
    }

    /// Fill `output` with the next wire bytes. On error, `written` bytes are valid and the failing
    /// byte remains pending. Reuse the same source content if retrying that byte.
    pub fn write_next<S: ScanlineSource>(
        &mut self,
        source: &mut S,
        shape: ScanlineShape,
        pixel_scratch: &mut [u8],
        output: &mut [u8],
    ) -> Result<usize, ScanlineWriteError<S::Error>> {
        if output.is_empty() {
            return Ok(0);
        }
        if self.is_complete() {
            return Ok(0);
        }
        if shape.byte_columns == 0 || shape.rows == 0 {
            return Err(ScanlineWriteError {
                written: 0,
                error: ScanlineError::EmptyShape,
            });
        }
        let cells_per_byte = 8 / self.plan.geometry.cell_bits;
        let bytes_in_scratch = pixel_scratch.len() / cells_per_byte;
        if bytes_in_scratch == 0 {
            return Err(ScanlineWriteError {
                written: 0,
                error: ScanlineError::EmptyPixelScratch,
            });
        }
        let mut written = 0;
        while written < output.len() && !self.is_complete() {
            let request = self.next_request(shape, bytes_in_scratch.min(output.len() - written));
            let pixel_count = request.pixel_count();
            if let Err(error) =
                source.render_block(&self.plan, request, &mut pixel_scratch[..pixel_count])
            {
                return Err(ScanlineWriteError {
                    written,
                    error: ScanlineError::Source(error),
                });
            }
            for byte_offset in 0..request.rows * request.byte_columns {
                let mut codes = [0u8; MAX_CELLS_PER_BYTE];
                let first_pixel = byte_offset * cells_per_byte;
                for slot in 0..cells_per_byte {
                    let cell = first_pixel + slot;
                    codes[slot] = match request.source_cell(&self.plan, cell) {
                        None => 0,
                        Some(source_cell) if !source_cell.inside_panel => palette_plane_code(
                            self.plan.scheme,
                            self.plan.scheme.white_index(),
                            request.plane,
                        )
                        .expect("the scheme white index is valid for each plane"),
                        Some(_) => match palette_plane_code(
                            self.plan.scheme,
                            pixel_scratch[cell],
                            request.plane,
                        ) {
                            Some(code) => code,
                            None => {
                                return Err(ScanlineWriteError {
                                    written,
                                    error: ScanlineError::InvalidPaletteIndex {
                                        index: pixel_scratch[cell],
                                        scheme: self.plan.scheme,
                                    },
                                });
                            }
                        },
                    };
                }
                output[written] = pack_code_byte(
                    &codes,
                    self.plan.scheme.bits(),
                    self.plan.geometry.cell_bits,
                    self.plan.layout,
                    request.plane,
                );
                written += 1;
                self.cursor += 1;
            }
        }
        Ok(written)
    }

    fn next_request(&self, shape: ScanlineShape, maximum_bytes: usize) -> ScanlineRequest {
        let plane_bytes = self.plan.geometry.plane_bytes;
        let plane = self.cursor / plane_bytes;
        let plane_offset = self.cursor % plane_bytes;
        let bytes_per_part = self.plan.geometry.bytes_per_part;
        let part = plane_offset / bytes_per_part;
        let part_offset = plane_offset % bytes_per_part;
        let column_major = self.plan.layout.frame_scan & COLUMN_MAJOR != 0;
        let geometry = self.plan.geometry;
        let (stream_row, packed_column) = if column_major {
            (
                part_offset % geometry.stream_rows,
                part_offset / geometry.stream_rows,
            )
        } else {
            (
                part_offset / geometry.row_bytes,
                part_offset % geometry.row_bytes,
            )
        };

        let (rows, byte_columns) = if column_major {
            if stream_row == 0 && shape.rows >= geometry.stream_rows {
                let columns_left = geometry.row_bytes - packed_column;
                let columns = shape
                    .byte_columns
                    .min(columns_left)
                    .min(maximum_bytes / geometry.stream_rows);
                (geometry.stream_rows, columns.max(1))
            } else {
                let rows_left = geometry.stream_rows - stream_row;
                (shape.rows.min(rows_left).min(maximum_bytes), 1)
            }
        } else if packed_column == 0 && shape.byte_columns >= geometry.row_bytes {
            let rows_left = geometry.stream_rows - stream_row;
            let rows = shape
                .rows
                .min(rows_left)
                .min(maximum_bytes / geometry.row_bytes);
            (rows.max(1), geometry.row_bytes)
        } else {
            let columns_left = geometry.row_bytes - packed_column;
            (
                1,
                shape
                    .byte_columns
                    .min(columns_left)
                    .min(maximum_bytes)
                    .max(1),
            )
        };

        // A client shape can be smaller than the full row/column. Keep a request within its
        // declared capacity and contiguous in stream order.
        let (rows, byte_columns) = if rows * byte_columns > maximum_bytes {
            if column_major {
                (maximum_bytes, 1)
            } else {
                (1, maximum_bytes)
            }
        } else {
            (rows, byte_columns)
        };
        ScanlineRequest {
            plane,
            part,
            first_stream_row: stream_row,
            first_packed_column: packed_column,
            rows,
            byte_columns,
            cells_per_byte: 8 / geometry.cell_bits,
            column_major,
        }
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

    #[test]
    fn framebuffer_layout_matches_direct_plane_packing() {
        let pixels = [1, 0, 1, 1, 0, 1, 0, 0, 1, 1, 0, 1, 1, 0, 0, 1];
        let layout = FrameLayout {
            frame_scan: 2 | 4 | 8,
            plane_invert: 1,
            ..FrameLayout::default()
        };
        let mut storage = [0; 2];
        let mut framebuffer = Framebuffer::new(&mut storage, 8, 2, ColorScheme::Mono1Bpp).unwrap();
        for (i, pixel) in pixels.iter().copied().enumerate() {
            framebuffer
                .set_pixel((i % 8) as u16, (i / 8) as u16, pixel)
                .unwrap();
        }
        let mut expected = [0; 2];
        pack_plane(&pixels, 8, 2, 1, layout, 1, 0, 1, &mut expected).unwrap();
        let mut actual = [0; 2];
        assert_eq!(framebuffer.pack_layout(layout, &mut actual), Ok(2));
        assert_eq!(actual, expected);
    }

    #[test]
    fn identity_layout_preserves_every_scheme_and_plane() {
        let schemes = [
            ColorScheme::Mono1Bpp,
            ColorScheme::BwrDualPlane,
            ColorScheme::BwyDualPlane,
            ColorScheme::Bwry2Bpp,
            ColorScheme::Spectra6Nibble,
            ColorScheme::Gray4Bpp2,
            ColorScheme::Gray16Bpp4,
        ];
        for scheme in schemes {
            let required = scheme.required_len(5, 3).unwrap();
            let mut storage = [0; 64];
            let mut frame = Framebuffer::new(&mut storage[..required], 5, 3, scheme).unwrap();
            let max = match scheme {
                ColorScheme::Mono1Bpp => 2,
                ColorScheme::BwrDualPlane
                | ColorScheme::BwyDualPlane
                | ColorScheme::Bwry2Bpp
                | ColorScheme::Gray4Bpp2 => 4,
                ColorScheme::Spectra6Nibble => 6,
                ColorScheme::Gray16Bpp4 => 16,
            };
            for y in 0..3 {
                for x in 0..5 {
                    frame.set_pixel(x, y, ((x + y * 5) % max) as u8).unwrap();
                }
            }
            let expected = frame.as_bytes().to_vec();
            let mut packed = [0; 64];
            assert_eq!(
                frame.pack_layout(FrameLayout::default(), &mut packed),
                Ok(required)
            );
            assert_eq!(&packed[..required], expected);
        }
    }

    #[test]
    fn invalid_layout_and_short_output_leave_storage_unchanged() {
        let codes = [0, 1, 2, 3];
        let invalid = FrameLayout {
            frame_split: 1,
            part_width: 1,
            part_stride: 1,
            ..FrameLayout::default()
        };
        let mut output = [0xa5; 4];
        assert!(pack_plane(&codes, 4, 1, 2, invalid, 1, 0, 1, &mut output).is_err());
        assert_eq!(output, [0xa5; 4]);

        let mut short = [0x5a; 1];
        let two_rows = [0, 1, 2, 3, 0, 1, 2, 3];
        assert!(matches!(
            pack_plane(
                &two_rows,
                4,
                2,
                2,
                FrameLayout::default(),
                1,
                0,
                1,
                &mut short
            ),
            Err(FrameLayoutError::BufferTooSmall { .. })
        ));
        assert_eq!(short, [0x5a]);

        let nibble_halves = FrameLayout {
            frame_split: 1,
            part_width: 2,
            part_stride: 2,
            pixel_pack: 1,
            ..FrameLayout::default()
        };
        let mut untouched = [0x33; 2];
        assert!(pack_plane(&codes, 4, 1, 2, nibble_halves, 1, 0, 1, &mut untouched).is_err());
        assert_eq!(untouched, [0x33; 2]);
    }
}
