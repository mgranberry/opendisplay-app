//! Allocation-free transforms for the seven DisplayConfig frame-layout fields.
//!
//! Ordering follows `py-opendisplay/src/opendisplay/encoding/layout.py`: select each part,
//! mirror X and Y, apply row order, pack cells, apply column-major order, then invert the plane.
// Keep modulo-based parity/alignment checks portable across target toolchains.
#![allow(clippy::manual_is_multiple_of)]

/// DisplayConfig bytes 33–41 describing panel wire order. Zero values select the legacy layout.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FrameLayout {
    /// `NONE` (0) or `HALVES` (1).
    pub frame_split: u8,
    /// Bit flags: column-major, mirror X, mirror Y, and LSB-first in bits 0–3.
    pub frame_scan: u8,
    /// Columns per part; zero selects half the frame width for `HALVES`.
    pub part_width: u16,
    /// Source column stride between parts; zero selects `part_width`.
    pub part_stride: u16,
    /// Bit 0 inverts plane 0; bit 1 inverts plane 1.
    pub plane_invert: u8,
    /// `SCHEME` (0) or 2-bit-code `NIBBLE` (1).
    pub pixel_pack: u8,
    /// `LINEAR` (0), `FOLD` (1), or `INTERLEAVE` (2).
    pub row_order: u8,
    /// Four reserved bytes in DisplayConfig; they must remain zero.
    pub reserved: [u8; 4],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameLayoutError {
    UndefinedField,
    ReservedBits,
    ReservedBytes,
    InvalidGeometry,
    IncompatiblePlanes,
    InvalidCode,
    SizeOverflow,
    BufferTooSmall { required: usize, available: usize },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameGeometry {
    pub parts: usize,
    pub part_width: usize,
    pub part_stride: usize,
    pub cell_bits: usize,
    pub row_bytes: usize,
    pub stream_rows: usize,
    pub bytes_per_part: usize,
    pub plane_bytes: usize,
}

/// Per-plane inputs for layout packing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlanePackOptions {
    pub bits: u8,
    pub layout: FrameLayout,
    pub white_code: u8,
    pub plane: u8,
    pub plane_count: u8,
}

pub(crate) const COLUMN_MAJOR: u8 = 1;
pub(crate) const MIRROR_X: u8 = 2;
pub(crate) const MIRROR_Y: u8 = 4;
const LSB_FIRST: u8 = 8;
const FRAME_SPLIT_NONE: u8 = 0;
const FRAME_SPLIT_HALVES: u8 = 1;
const PIXEL_PACK_SCHEME: u8 = 0;
const PIXEL_PACK_NIBBLE: u8 = 1;
const ROW_ORDER_FOLD: u8 = 1;
const ROW_ORDER_INTERLEAVE: u8 = 2;
const ONE_PLANE: usize = 1;
const TWO_PLANES: usize = 2;
pub(crate) const MAX_CELLS_PER_BYTE: usize = 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LayoutCell {
    pub source_x: usize,
    pub source_y: usize,
    pub inside_panel: bool,
}

/// Maps one packed cell to its source coordinate after split, mirrors, and row order.
pub(crate) fn map_layout_cell(
    layout: FrameLayout,
    geometry: FrameGeometry,
    width: usize,
    height: usize,
    part: usize,
    row: usize,
    stream_col: usize,
) -> Option<LayoutCell> {
    let cells_per_stream_row = if layout.row_order == ROW_ORDER_INTERLEAVE {
        geometry.part_width.checked_mul(2)?
    } else {
        geometry.part_width
    };
    if part >= geometry.parts || row >= geometry.stream_rows || stream_col >= cells_per_stream_row {
        return None;
    }
    let col = if layout.row_order == ROW_ORDER_INTERLEAVE {
        stream_col / 2
    } else {
        stream_col
    };
    let part_col = if layout.frame_scan & MIRROR_X != 0 {
        geometry.part_width - 1 - col
    } else {
        col
    };
    let mut source_y = match layout.row_order {
        ROW_ORDER_FOLD => {
            if row % 2 == 0 {
                height - 1 - row / 2
            } else {
                row / 2
            }
        }
        ROW_ORDER_INTERLEAVE => 2 * row + if stream_col % 2 == 0 { 1 } else { 0 },
        _ => row,
    };
    if layout.frame_scan & MIRROR_Y != 0 {
        source_y = height - 1 - source_y;
    }
    let source_x = part
        .checked_mul(geometry.part_stride)?
        .checked_add(part_col)?;
    Some(LayoutCell {
        source_x,
        source_y,
        inside_panel: source_x < width,
    })
}

/// Packs already mapped code values into one byte and applies this plane's inversion.
pub(crate) fn pack_code_byte(
    codes: &[u8; MAX_CELLS_PER_BYTE],
    bits: usize,
    cell_bits: usize,
    layout: FrameLayout,
    plane: usize,
) -> u8 {
    let cells_per_byte = 8 / cell_bits;
    let code_mask = ((1u16 << bits) - 1) as u8;
    let mut byte = 0;
    for (slot, code) in codes.iter().copied().enumerate().take(cells_per_byte) {
        let shift = if layout.frame_scan & LSB_FIRST != 0 {
            slot * cell_bits
        } else {
            (cells_per_byte - 1 - slot) * cell_bits
        };
        byte |= (code & code_mask) << shift;
    }
    if layout.plane_invert & (1 << plane) != 0 {
        !byte
    } else {
        byte
    }
}

pub fn resolve_layout(
    layout: FrameLayout,
    bits: usize,
    width: usize,
    height: usize,
    planes: usize,
) -> Result<FrameGeometry, FrameLayoutError> {
    if width == 0
        || height == 0
        || !matches!(bits, 1 | 2 | 4)
        || !(ONE_PLANE..=TWO_PLANES).contains(&planes)
    {
        return Err(FrameLayoutError::InvalidGeometry);
    }
    if layout.frame_split > FRAME_SPLIT_HALVES
        || layout.row_order > ROW_ORDER_INTERLEAVE
        || layout.pixel_pack > PIXEL_PACK_NIBBLE
    {
        return Err(FrameLayoutError::UndefinedField);
    }
    if layout.frame_scan & !0x0f != 0 || layout.plane_invert & !0x03 != 0 {
        return Err(FrameLayoutError::ReservedBits);
    }
    if layout.reserved != [0; 4] {
        return Err(FrameLayoutError::ReservedBytes);
    }
    if layout.plane_invert & 2 != 0 && planes < TWO_PLANES {
        return Err(FrameLayoutError::IncompatiblePlanes);
    }
    let cell_bits = if layout.pixel_pack == PIXEL_PACK_NIBBLE {
        if bits != 2 {
            return Err(FrameLayoutError::InvalidGeometry);
        }
        4
    } else {
        bits
    };
    if layout.row_order == ROW_ORDER_INTERLEAVE
        && (bits != 2
            || layout.pixel_pack != PIXEL_PACK_SCHEME
            || height % 2 != 0
            || layout.frame_scan & COLUMN_MAJOR != 0)
    {
        return Err(FrameLayoutError::InvalidGeometry);
    }
    let (parts, part_width, part_stride) = if layout.frame_split == FRAME_SPLIT_NONE {
        if layout.part_width != 0 || layout.part_stride != 0 {
            return Err(FrameLayoutError::InvalidGeometry);
        }
        (1, width, 0)
    } else {
        if planes != ONE_PLANE {
            return Err(FrameLayoutError::IncompatiblePlanes);
        }
        let pw = if layout.part_width == 0 {
            width / 2
        } else {
            usize::from(layout.part_width)
        };
        let stride = if layout.part_stride == 0 {
            pw
        } else {
            usize::from(layout.part_stride)
        };
        // Python and Firmware_Unified align the source stride at the scheme's code width.
        // The protocol text and website JavaScript instead use cell_bits here, which permits
        // HALVES + NIBBLE strides that firmware truncates when computing the source byte offset.
        if pw == 0
            || stride >= width
            || pw
                .checked_mul(cell_bits)
                .ok_or(FrameLayoutError::SizeOverflow)?
                % 8
                != 0
            || stride
                .checked_mul(bits)
                .ok_or(FrameLayoutError::SizeOverflow)?
                % 8
                != 0
        {
            return Err(FrameLayoutError::InvalidGeometry);
        }
        (2, pw, stride)
    };
    if layout.row_order == ROW_ORDER_INTERLEAVE
        && part_width
            .checked_mul(2)
            .ok_or(FrameLayoutError::SizeOverflow)?
            % 8
            != 0
    {
        return Err(FrameLayoutError::InvalidGeometry);
    }
    if layout.frame_scan & COLUMN_MAJOR != 0
        && part_width
            .checked_mul(cell_bits)
            .ok_or(FrameLayoutError::SizeOverflow)?
            % 8
            != 0
    {
        return Err(FrameLayoutError::InvalidGeometry);
    }
    let stream_rows = if layout.row_order == ROW_ORDER_INTERLEAVE {
        height / 2
    } else {
        height
    };
    let stream_cells = if layout.row_order == ROW_ORDER_INTERLEAVE {
        part_width
            .checked_mul(2)
            .ok_or(FrameLayoutError::SizeOverflow)?
    } else {
        part_width
    };
    let row_bytes = stream_cells
        .checked_mul(cell_bits)
        .and_then(|n| n.checked_add(7))
        .ok_or(FrameLayoutError::SizeOverflow)?
        / 8;
    let bytes_per_part = row_bytes
        .checked_mul(stream_rows)
        .ok_or(FrameLayoutError::SizeOverflow)?;
    let plane_bytes = bytes_per_part
        .checked_mul(parts)
        .ok_or(FrameLayoutError::SizeOverflow)?;
    Ok(FrameGeometry {
        parts,
        part_width,
        part_stride,
        cell_bits,
        row_bytes,
        stream_rows,
        bytes_per_part,
        plane_bytes,
    })
}

/// Transform one row-major plane of palette codes into caller-owned wire storage.
/// All validation, including output capacity and input code range, precedes the first write.
pub fn pack_plane(
    codes: &[u8],
    width: usize,
    height: usize,
    options: PlanePackOptions,
    output: &mut [u8],
) -> Result<usize, FrameLayoutError> {
    pack_plane_by(codes.len(), width, height, options, output, |i| codes[i])
}

pub(crate) fn pack_plane_by(
    code_count: usize,
    width: usize,
    height: usize,
    options: PlanePackOptions,
    output: &mut [u8],
    code_at: impl Fn(usize) -> u8,
) -> Result<usize, FrameLayoutError> {
    let PlanePackOptions {
        bits,
        layout,
        white_code,
        plane,
        plane_count,
    } = options;
    let bits = usize::from(bits);
    let plane = usize::from(plane);
    let plane_count = usize::from(plane_count);
    let geometry = resolve_layout(layout, bits, width, height, plane_count)?;
    let cells = width
        .checked_mul(height)
        .ok_or(FrameLayoutError::SizeOverflow)?;
    if code_count != cells
        || plane >= plane_count
        || (0..cells).any(|i| usize::from(code_at(i)) >= (1usize << bits))
        || usize::from(white_code) >= (1usize << bits)
    {
        return Err(FrameLayoutError::InvalidCode);
    }
    if output.len() < geometry.plane_bytes {
        return Err(FrameLayoutError::BufferTooSmall {
            required: geometry.plane_bytes,
            available: output.len(),
        });
    }
    let per_byte = 8 / geometry.cell_bits;
    for part in 0..geometry.parts {
        let base = part * geometry.bytes_per_part;
        for row in 0..geometry.stream_rows {
            for packed_col in 0..geometry.row_bytes {
                let mut cell_codes = [0u8; MAX_CELLS_PER_BYTE];
                for (slot, code) in cell_codes.iter_mut().enumerate().take(per_byte) {
                    let stream_col = packed_col * per_byte + slot;
                    if let Some(cell) =
                        map_layout_cell(layout, geometry, width, height, part, row, stream_col)
                    {
                        *code = if cell.inside_panel {
                            code_at(cell.source_y * width + cell.source_x)
                        } else {
                            white_code
                        };
                    }
                }
                let out_index = base
                    + if layout.frame_scan & COLUMN_MAJOR != 0 {
                        packed_col * geometry.stream_rows + row
                    } else {
                        row * geometry.row_bytes + packed_col
                    };
                output[out_index] =
                    pack_code_byte(&cell_codes, bits, geometry.cell_bits, layout, plane);
            }
        }
    }
    Ok(geometry.plane_bytes)
}
