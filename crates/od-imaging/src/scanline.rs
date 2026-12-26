use crate::layout::{
    map_layout_cell, pack_code_byte, resolve_layout, FrameGeometry, FrameLayout, FrameLayoutError,
    COLUMN_MAJOR, MAX_CELLS_PER_BYTE,
};
use crate::scheme::{palette_plane_code, ColorScheme};
use crate::ColorProfile;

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

/// One contiguous rectangle of bytes in the next required part of the wire stream.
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

    /// Map a pixel slot in the callback buffer to its source coordinate. `None` is layout padding.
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

/// Supplies palette indices to the pull packer in transformed wire order.
///
/// A source can render requested regions directly, read logical palette indices from caller-owned
/// storage, or generate them on demand. A push-style `DrawTarget` does not become a pull source
/// automatically: adapting one requires retained pixels or rerunning the renderer for each request.
///
/// The caller chooses a maximum `ScanlineShape`; the packer requests only the next contiguous
/// rectangle in protocol stream order. Fill `pixels` in request order, using
/// [`ScanlineRequest::source_pixel`] to map each slot to its source coordinate. Padding slots map
/// to `None` and are ignored by the packer. Requests may be split differently as output and pixel
/// scratch capacities change, and consumers may retry a failed request. Therefore each source
/// coordinate must produce the same palette index throughout a frame, including any dither-neighbor
/// context. The OpenDisplay `ScanlinePacker` requests regions in sequential wire order. Other
/// consumers can request any region and order their protocol allows that can be expressed by
/// [`ScanlinePlan`] and [`ScanlineRequest`].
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScanlineProfileError {
    PassOutOfRange,
    Layout(FrameLayoutError),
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
pub struct ScanlinePacker<'a> {
    plan: ScanlinePlan,
    total_bytes: usize,
    cursor: usize,
    profile: Option<ColorProfile<'a>>,
    profile_pass: u8,
    raw_panel_codes: bool,
    raw_white_code: u8,
}

impl<'a> ScanlinePacker<'a> {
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
            profile: None,
            profile_pass: 0,
            raw_panel_codes: false,
            raw_white_code: scheme.white_index(),
        })
    }

    /// Builds a pull packer whose source pixels are already panel-mapped raw codes
    /// (for example, unpacked per-pass codes from a multi-pass `0xB0` calibration).
    pub fn new_raw(
        width: u16,
        height: u16,
        scheme: ColorScheme,
        layout: FrameLayout,
        raw_white_code: u8,
    ) -> Result<Self, FrameLayoutError> {
        let mut packer = Self::new(width, height, scheme, layout)?;
        packer.raw_panel_codes = true;
        packer.raw_white_code = raw_white_code;
        Ok(packer)
    }

    /// Builds a pull packer from a resolved display profile and output pass.
    pub fn new_for_profile(
        profile: ColorProfile<'a>,
        pass: u8,
    ) -> Result<Self, ScanlineProfileError> {
        if pass >= profile.passes() {
            return Err(ScanlineProfileError::PassOutOfRange);
        }
        let mut packer = Self::new(
            profile.width(),
            profile.height(),
            profile.frame_scheme(),
            profile.frame_layout(),
        )
        .map_err(ScanlineProfileError::Layout)?;
        packer.profile = Some(profile);
        packer.profile_pass = pass;
        Ok(packer)
    }

    pub const fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Number of wire bytes already emitted by this packer.
    pub const fn bytes_written(&self) -> usize {
        self.cursor
    }

    pub const fn plan(&self) -> ScanlinePlan {
        self.plan
    }

    pub const fn is_complete(&self) -> bool {
        self.cursor == self.total_bytes
    }

    /// Rewind the output byte cursor to `0` so a deterministic [`ScanlineSource`] can
    /// replay raw packing from the start after Direct compression refusal (`OD-114`).
    pub fn reset(&mut self) {
        self.cursor = 0;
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
                let first_pixel = byte_offset * cells_per_byte;
                let byte = match self.pack_request_byte(
                    request,
                    first_pixel,
                    cells_per_byte,
                    pixel_scratch,
                ) {
                    Ok(byte) => byte,
                    Err(index) => {
                        return Err(ScanlineWriteError {
                            written,
                            error: ScanlineError::InvalidPaletteIndex {
                                index,
                                scheme: self.plan.scheme,
                            },
                        });
                    }
                };
                output[written] = byte;
                written += 1;
                self.cursor += 1;
            }
        }
        Ok(written)
    }

    fn pack_request_byte(
        &self,
        request: ScanlineRequest,
        first_pixel: usize,
        cells_per_byte: usize,
        pixel_scratch: &[u8],
    ) -> Result<u8, u8> {
        let mut codes = [0u8; MAX_CELLS_PER_BYTE];
        for (slot, code) in codes.iter_mut().enumerate().take(cells_per_byte) {
            let cell = first_pixel + slot;
            *code = self.resolve_cell_code(request, cell, pixel_scratch[cell])?;
        }
        Ok(pack_code_byte(
            &codes,
            self.plan.scheme.bits(),
            self.plan.geometry.cell_bits,
            self.plan.layout,
            request.plane,
        ))
    }

    fn resolve_cell_code(
        &self,
        request: ScanlineRequest,
        cell: usize,
        pixel: u8,
    ) -> Result<u8, u8> {
        let Some(source_cell) = request.source_cell(&self.plan, cell) else {
            return Ok(0);
        };
        if !source_cell.inside_panel {
            return Ok(self
                .mapped_padding_code(request.plane)
                .expect("the scheme padding code is valid for each plane"));
        }
        self.mapped_palette_code(pixel, request.plane).ok_or(pixel)
    }

    fn mapped_palette_code(&self, index: u8, plane: usize) -> Option<u8> {
        if let Some(profile) = self.profile {
            let panel_code = profile.pixel_code(index, self.profile_pass)?;
            return if profile.uses_raw_panel_codes() {
                Some(if self.plan.scheme.planes() > 1 {
                    (panel_code >> plane) & 1
                } else {
                    panel_code
                })
            } else {
                palette_plane_code(self.plan.scheme, panel_code, plane)
            };
        }
        if self.raw_panel_codes {
            return Some(if self.plan.scheme.planes() > 1 {
                (index >> plane) & 1
            } else {
                index
            });
        }
        palette_plane_code(self.plan.scheme, index, plane)
    }

    fn mapped_padding_code(&self, plane: usize) -> Option<u8> {
        if let Some(profile) = self.profile {
            return profile.padding_code(self.profile_pass, plane);
        }
        if self.raw_panel_codes {
            return Some(if self.plan.scheme.planes() > 1 {
                (self.raw_white_code >> plane) & 1
            } else {
                self.raw_white_code
            });
        }
        palette_plane_code(self.plan.scheme, self.plan.scheme.white_index(), plane)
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
