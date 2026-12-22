//! Bounded decoding and validation of Flex drive-mode bytecode sequences.
//!
//! [`FlexSeqCursor`] and [`FlexSeqStep`] are the single source of truth for Flex
//! escape opcodes, payload lengths, wire bit-fields, and differential plane-byte
//! arithmetic across both host mode inspection and device EPD execution.

use crate::compress::{RawDeflateDecoder, RawDeflateStatus};
use crate::config::{
    display_mode_sequence, display_mode_sequence_is_compressed, display_mode_stored_sequence,
    ConfigError,
};
use crate::generated::tlv_schema::DisplayMode;
use crate::generated::wire_constants as wire;

use super::{ModeResolveError, PartialRect, MODE_SEQUENCE_OUTPUT_MAX};

/// Maximum number of command/argument pairs in `Window` or `Subst` escapes.
pub const DRIVE_SEQ_MAX_PAIRS: usize = 32;
/// Drive sequence scratchpad capacity (`ReadScratch` / `WriteScratch`).
pub const DRIVE_SEQ_SCRATCH_LEN: usize = 16;
/// Active-pass LUT header byte offset selected by `Subst` LUT value `0xFF` (VCOM).
pub const SUBST_LUT_VCOM_OFFSET: u8 = 5;

// Private wire-level escape constants from pinned upstream `opendisplay_structs.h`.
const WINDOW_KIND_LITERAL: u8 = 0;
const WINDOW_KIND_GEOMETRY: u8 = 1;
const WINDOW_GEOMETRY_SELECTOR_MASK: u8 = 0x07;
const WINDOW_GEOMETRY_DIV8: u8 = 0x08;
const WINDOW_GEOMETRY_MIRROR: u8 = 0x10;
const WINDOW_GEOMETRY_HI_BYTE: u8 = 0x20;
const WINDOW_GEOMETRY_RESERVED_MASK: u8 = 0xc0;
const WINDOW_GEOMETRY_WIDTH_SELECTOR: u8 = 6;

const FILL_BPP_MASK: u8 = 0x03;
const FILL_RESERVED_MASK: u8 = 0x7c;
const FILL_FLAG_WINDOW: u8 = 0x80;

const SET_PIN_STATE_LOW: u8 = 0;
const SET_PIN_STATE_HIGH: u8 = 1;
const SET_PIN_STATE_HIGH_Z: u8 = 2;

const SUBST_KIND_LITERAL: u8 = 0;
const SUBST_KIND_TEMPERATURE: u8 = 1;
const SUBST_KIND_LUT: u8 = 0xff;
const SUBST_LUT_VCOM_SENTINEL: u8 = 0xff;

/// Errors produced by [`FlexSeqCursor::next_step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlexSeqError {
    /// Truncated command/escape or out-of-range argument field.
    InvalidSequence,
    /// Unrecognized `DriveSeqEscape` wire opcode byte.
    UnknownEscape(u8),
}

/// Logical pin drive state encoded by `DriveSeqEscape::SetPin`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetPinState {
    Low,
    High,
    HighZ,
}

/// Coordinate selector encoded in the low 3 bits of a `Window` geometry pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowGeometrySelector {
    RectX,
    RectXEnd,
    RectY,
    RectYEnd,
    DisplayWidthMinus1,
    DisplayHeightMinus1,
    RectWidth,
    RectHeight,
}

/// Validated geometry descriptor for a `Window` escape pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowGeometry {
    pub selector: WindowGeometrySelector,
    pub div8: bool,
    pub mirror: bool,
    pub hi_byte: bool,
}

impl WindowGeometry {
    /// Evaluate this geometry descriptor against display dimensions and active partial rect.
    pub const fn eval(self, display_width: u16, display_height: u16, rect: PartialRect) -> u8 {
        let mut coord: u16 = match self.selector {
            WindowGeometrySelector::RectX => rect.x,
            WindowGeometrySelector::RectXEnd => rect.x.saturating_add(rect.w).saturating_sub(1),
            WindowGeometrySelector::RectY => rect.y,
            WindowGeometrySelector::RectYEnd => rect.y.saturating_add(rect.h).saturating_sub(1),
            WindowGeometrySelector::DisplayWidthMinus1 => display_width.saturating_sub(1),
            WindowGeometrySelector::DisplayHeightMinus1 => display_height.saturating_sub(1),
            WindowGeometrySelector::RectWidth => rect.w,
            WindowGeometrySelector::RectHeight => rect.h,
        };
        if self.mirror {
            coord = match self.selector {
                WindowGeometrySelector::RectX
                | WindowGeometrySelector::RectXEnd
                | WindowGeometrySelector::DisplayWidthMinus1 => {
                    display_width.saturating_sub(1).saturating_sub(coord)
                }
                WindowGeometrySelector::RectY
                | WindowGeometrySelector::RectYEnd
                | WindowGeometrySelector::DisplayHeightMinus1
                | WindowGeometrySelector::RectWidth
                | WindowGeometrySelector::RectHeight => {
                    display_height.saturating_sub(1).saturating_sub(coord)
                }
            };
        }
        if self.div8 {
            coord >>= 3;
        }
        if self.hi_byte {
            (coord >> 8) as u8
        } else {
            (coord & 0xff) as u8
        }
    }
}

/// One validated byte entry in a `Window` escape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowItem {
    Literal(u8),
    Geometry(WindowGeometry),
}

impl WindowItem {
    /// Evaluate this item to a wire byte.
    pub const fn eval(self, display_width: u16, display_height: u16, rect: PartialRect) -> u8 {
        match self {
            Self::Literal(value) => value,
            Self::Geometry(geom) => geom.eval(display_width, display_height, rect),
        }
    }
}

/// Zero-allocation borrowed view over validated `Window` escape pairs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowPairs<'a> {
    pairs: &'a [u8],
}

impl<'a> WindowPairs<'a> {
    /// Number of command/argument bytes produced by this `Window` escape (`1..=32`).
    pub const fn len(&self) -> usize {
        self.pairs.len() / 2
    }

    /// Always `false` for cursor-produced `WindowPairs` (`1..=32` pairs).
    pub const fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    /// Decode the `idx`-th validated pair.
    pub fn get(&self, idx: usize) -> Option<WindowItem> {
        let base = idx.checked_mul(2)?;
        let kind = *self.pairs.get(base)?;
        let value = *self.pairs.get(base + 1)?;
        decode_window_pair(kind, value).ok()
    }

    /// Evaluate the `idx`-th pair against display dimensions and active partial rect.
    pub fn eval(
        &self,
        idx: usize,
        display_width: u16,
        display_height: u16,
        rect: PartialRect,
    ) -> Option<u8> {
        Some(self.get(idx)?.eval(display_width, display_height, rect))
    }
}

/// One validated byte entry in a `Subst` escape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubstItem {
    Literal(u8),
    Temperature,
    /// Resolved byte offset into the active pass's LUT (`0xFF` normalized to [`SUBST_LUT_VCOM_OFFSET`]).
    LutByte(u8),
}

/// Zero-allocation borrowed view over validated `Subst` escape pairs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubstPairs<'a> {
    pairs: &'a [u8],
}

impl<'a> SubstPairs<'a> {
    /// Number of command/argument bytes produced by this `Subst` escape (`1..=32`).
    pub const fn len(&self) -> usize {
        self.pairs.len() / 2
    }

    /// Always `false` for cursor-produced `SubstPairs` (`1..=32` pairs).
    pub const fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    /// Decode the `idx`-th validated pair.
    pub fn get(&self, idx: usize) -> Option<SubstItem> {
        let base = idx.checked_mul(2)?;
        let kind = *self.pairs.get(base)?;
        let value = *self.pairs.get(base + 1)?;
        decode_subst_pair(kind, value).ok()
    }
}

/// Bits-per-pixel encoding for `DriveSeqEscape::Fill`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FillBpp {
    Bpp1 = 1,
    Bpp2 = 2,
    Bpp4 = 4,
}

/// Validated `DriveSeqEscape::Fill` parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FillSpec {
    pub command: u8,
    pub fill_byte: u8,
    pub bpp: FillBpp,
    pub use_window: bool,
}

impl FillSpec {
    /// Compute the total byte count to stream for this `Fill` escape without overflow.
    pub const fn byte_count(
        self,
        display_width: u16,
        display_height: u16,
        rect: PartialRect,
    ) -> Option<usize> {
        let (w, h) = if self.use_window {
            (rect.w as usize, rect.h as usize)
        } else {
            (display_width as usize, display_height as usize)
        };
        let Some(row_bits) = w.checked_mul(self.bpp as usize) else {
            return None;
        };
        let row_bytes = row_bits.div_ceil(8);
        row_bytes.checked_mul(h)
    }
}

/// Typed, validated step decoded by [`FlexSeqCursor`].
///
/// Exhaustive matching across host inspection, device validation, and device
/// execution guarantees that every consumer handles every Flex bytecode step.
///
/// ```compile_fail
/// use od_proto::drive_modes::sequence::{FlexSeqCursor, FlexSeqStep};
/// let mut cur = FlexSeqCursor::new(&[0x00, 0x01]);
/// if let Ok(Some(step)) = cur.next_step() {
///     match step {
///         FlexSeqStep::Busy => {}
///     }
/// }
/// ```
///
/// Compiling twin: handling every [`FlexSeqStep`] variant compiles cleanly:
///
/// ```
/// use od_proto::drive_modes::sequence::{FlexSeqCursor, FlexSeqStep};
/// let mut cur = FlexSeqCursor::new(&[0x00, 0x01]);
/// let step = cur.next_step().unwrap().unwrap();
/// let is_busy = match step {
///     FlexSeqStep::Busy => true,
///     FlexSeqStep::Command { .. }
///     | FlexSeqStep::Subst(_)
///     | FlexSeqStep::Image
///     | FlexSeqStep::Lut
///     | FlexSeqStep::DelayMs(_)
///     | FlexSeqStep::SetPin { .. }
///     | FlexSeqStep::ImageSlice { .. }
///     | FlexSeqStep::CsSelect(_)
///     | FlexSeqStep::ReadScratch { .. }
///     | FlexSeqStep::WriteScratch { .. }
///     | FlexSeqStep::LutSlice { .. }
///     | FlexSeqStep::Window(_)
///     | FlexSeqStep::Fill(_) => false,
/// };
/// assert!(is_busy);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlexSeqStep<'a> {
    /// Normal SPI command byte followed by zero or more data bytes.
    Command { cmd: u8, data: &'a [u8] },
    /// Wait for panel BUSY idle.
    Busy,
    /// Substituted command+data bytes (`1..=32` pairs).
    Subst(SubstPairs<'a>),
    /// Stream one full image plane.
    Image,
    /// Stream the active pass's full LUT.
    Lut,
    /// Delay in milliseconds.
    DelayMs(u16),
    /// Drive a logical pin (`pin_id` maps to `wire::DriveSeqPinRef`).
    SetPin { pin_id: u8, state: SetPinState },
    /// Stream one slice (`slice` of `slice_of`) of an image plane.
    ImageSlice { slice: u8, slice_of: u8 },
    /// Select primary (`0`) or secondary (`1`) SPI chip-select.
    CsSelect(u8),
    /// Read `length` (`1..=16`) bytes from `pin_ref` into the scratchpad.
    ReadScratch {
        pin_ref: wire::DriveSeqPinRef,
        length: u8,
    },
    /// Send `command` followed by `scratch[offset..offset + length]`.
    WriteScratch { command: u8, offset: u8, length: u8 },
    /// Stream `lut[offset..offset + length]`.
    LutSlice { offset: u16, length: u16 },
    /// Window command+data bytes evaluated against display/rect geometry (`1..=32` pairs).
    Window(WindowPairs<'a>),
    /// Fill panel RAM with a constant byte.
    Fill(FillSpec),
}

/// Summary of image planes and windowing discovered in a Flex drive sequence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SequenceSummary {
    pub image_count: usize,
    pub has_window: bool,
}

/// Zero-allocation, strictly monotonic cursor over a Flex drive-mode bytecode slice.
///
/// Internal fields are private so consumers outside `od-proto` cannot forge an
/// out-of-bounds cursor state:
///
/// ```compile_fail
/// use od_proto::drive_modes::sequence::FlexSeqCursor;
/// let _ = FlexSeqCursor { bytes: &[], pos: 0 };
/// ```
///
/// Compiling twin: construct a cursor through [`FlexSeqCursor::new`]:
///
/// ```
/// use od_proto::drive_modes::sequence::{FlexSeqCursor, FlexSeqStep};
/// let mut cur = FlexSeqCursor::new(&[0x00, 0x01]);
/// assert_eq!(cur.position(), 0);
/// assert_eq!(cur.next_step(), Ok(Some(FlexSeqStep::Busy)));
/// assert_eq!(cur.position(), 2);
/// assert_eq!(cur.next_step(), Ok(None));
/// ```
#[derive(Clone, Copy, Debug)]
pub struct FlexSeqCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> FlexSeqCursor<'a> {
    /// Create a cursor at offset 0 of `bytes`.
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    /// Create a cursor starting at `pos` (clamped to `bytes.len()`).
    pub const fn new_at(bytes: &'a [u8], pos: usize) -> Self {
        let clamped = if pos <= bytes.len() { pos } else { bytes.len() };
        Self {
            bytes,
            pos: clamped,
        }
    }

    /// Current byte offset within the underlying sequence slice.
    pub const fn position(&self) -> usize {
        self.pos
    }

    /// Unread suffix of the sequence slice.
    pub fn remaining(&self) -> &'a [u8] {
        self.bytes.get(self.pos..).unwrap_or(&[])
    }

    /// Decode and validate the next step, advancing the cursor strictly monotonically.
    ///
    /// Returns `Ok(None)` at end-of-slice or upon encountering `DriveSeqEscape::End`.
    /// On error, the cursor position is left unchanged.
    pub fn next_step(&mut self) -> Result<Option<FlexSeqStep<'a>>, FlexSeqError> {
        let Some(remaining) = self.bytes.get(self.pos..) else {
            return Ok(None);
        };
        let Some((&step_len_u8, after_len)) = remaining.split_first() else {
            return Ok(None);
        };
        if step_len_u8 != 0 {
            let step_len = usize::from(step_len_u8);
            let Some(body) = after_len.get(..step_len) else {
                return Err(FlexSeqError::InvalidSequence);
            };
            let Some((&cmd, data)) = body.split_first() else {
                return Err(FlexSeqError::InvalidSequence);
            };
            self.pos += 1 + step_len;
            return Ok(Some(FlexSeqStep::Command { cmd, data }));
        }

        let Some((&escape_byte, args)) = after_len.split_first() else {
            return Err(FlexSeqError::InvalidSequence);
        };
        let Ok(escape) = wire::DriveSeqEscape::try_from(u32::from(escape_byte)) else {
            return Err(FlexSeqError::UnknownEscape(escape_byte));
        };

        let (consumed, step) = match escape {
            wire::DriveSeqEscape::End => {
                self.pos = self.bytes.len();
                return Ok(None);
            }
            wire::DriveSeqEscape::Busy => (2, FlexSeqStep::Busy),
            wire::DriveSeqEscape::Image => (2, FlexSeqStep::Image),
            wire::DriveSeqEscape::Lut => (2, FlexSeqStep::Lut),
            wire::DriveSeqEscape::Subst => {
                let Some(&count_u8) = args.first() else {
                    return Err(FlexSeqError::InvalidSequence);
                };
                let count = usize::from(count_u8);
                if count == 0 || count > DRIVE_SEQ_MAX_PAIRS {
                    return Err(FlexSeqError::InvalidSequence);
                }
                let pair_bytes = count * 2;
                let Some(pairs) = args.get(1..1 + pair_bytes) else {
                    return Err(FlexSeqError::InvalidSequence);
                };
                let mut offset = 0;
                while offset < pair_bytes {
                    if !is_valid_subst_kind(pairs[offset]) {
                        return Err(FlexSeqError::InvalidSequence);
                    }
                    offset += 2;
                }
                (3 + pair_bytes, FlexSeqStep::Subst(SubstPairs { pairs }))
            }
            wire::DriveSeqEscape::Delay => {
                let (Some(&lo), Some(&hi)) = (args.first(), args.get(1)) else {
                    return Err(FlexSeqError::InvalidSequence);
                };
                (4, FlexSeqStep::DelayMs(u16::from_le_bytes([lo, hi])))
            }
            wire::DriveSeqEscape::SetPin => {
                let (Some(&pin_id), Some(&state_raw)) = (args.first(), args.get(1)) else {
                    return Err(FlexSeqError::InvalidSequence);
                };
                let state = match state_raw {
                    SET_PIN_STATE_LOW => SetPinState::Low,
                    SET_PIN_STATE_HIGH => SetPinState::High,
                    SET_PIN_STATE_HIGH_Z => SetPinState::HighZ,
                    _ => return Err(FlexSeqError::InvalidSequence),
                };
                (4, FlexSeqStep::SetPin { pin_id, state })
            }
            wire::DriveSeqEscape::ImageSlice => {
                let (Some(&slice), Some(&slice_of)) = (args.first(), args.get(1)) else {
                    return Err(FlexSeqError::InvalidSequence);
                };
                if slice_of == 0 || slice >= slice_of {
                    return Err(FlexSeqError::InvalidSequence);
                }
                (4, FlexSeqStep::ImageSlice { slice, slice_of })
            }
            wire::DriveSeqEscape::CsSelect => {
                let Some(&select) = args.first() else {
                    return Err(FlexSeqError::InvalidSequence);
                };
                if select > 1 {
                    return Err(FlexSeqError::InvalidSequence);
                }
                (3, FlexSeqStep::CsSelect(select))
            }
            wire::DriveSeqEscape::ReadScratch => {
                let (Some(&pin_ref_raw), Some(&length)) = (args.first(), args.get(1)) else {
                    return Err(FlexSeqError::InvalidSequence);
                };
                let Ok(pin_ref) = wire::DriveSeqPinRef::try_from(u32::from(pin_ref_raw)) else {
                    return Err(FlexSeqError::InvalidSequence);
                };
                if length == 0 || usize::from(length) > DRIVE_SEQ_SCRATCH_LEN {
                    return Err(FlexSeqError::InvalidSequence);
                }
                (4, FlexSeqStep::ReadScratch { pin_ref, length })
            }
            wire::DriveSeqEscape::WriteScratch => {
                let (Some(&command), Some(&offset), Some(&length)) =
                    (args.first(), args.get(1), args.get(2))
                else {
                    return Err(FlexSeqError::InvalidSequence);
                };
                if usize::from(offset).saturating_add(usize::from(length)) > DRIVE_SEQ_SCRATCH_LEN {
                    return Err(FlexSeqError::InvalidSequence);
                }
                (
                    5,
                    FlexSeqStep::WriteScratch {
                        command,
                        offset,
                        length,
                    },
                )
            }
            wire::DriveSeqEscape::LutSlice => {
                let (Some(&off_lo), Some(&off_hi), Some(&len_lo), Some(&len_hi)) =
                    (args.first(), args.get(1), args.get(2), args.get(3))
                else {
                    return Err(FlexSeqError::InvalidSequence);
                };
                (
                    6,
                    FlexSeqStep::LutSlice {
                        offset: u16::from_le_bytes([off_lo, off_hi]),
                        length: u16::from_le_bytes([len_lo, len_hi]),
                    },
                )
            }
            wire::DriveSeqEscape::Window => {
                let Some(&count_u8) = args.first() else {
                    return Err(FlexSeqError::InvalidSequence);
                };
                let count = usize::from(count_u8);
                if count == 0 || count > DRIVE_SEQ_MAX_PAIRS {
                    return Err(FlexSeqError::InvalidSequence);
                }
                let pair_bytes = count * 2;
                let Some(pairs) = args.get(1..1 + pair_bytes) else {
                    return Err(FlexSeqError::InvalidSequence);
                };
                let mut offset = 0;
                while offset < pair_bytes {
                    if !is_valid_window_pair(pairs[offset], pairs[offset + 1]) {
                        return Err(FlexSeqError::InvalidSequence);
                    }
                    offset += 2;
                }
                (3 + pair_bytes, FlexSeqStep::Window(WindowPairs { pairs }))
            }
            wire::DriveSeqEscape::Fill => {
                let (Some(&command), Some(&fill_byte), Some(&flags)) =
                    (args.first(), args.get(1), args.get(2))
                else {
                    return Err(FlexSeqError::InvalidSequence);
                };
                if (flags & FILL_RESERVED_MASK) != 0 {
                    return Err(FlexSeqError::InvalidSequence);
                }
                let bpp = match flags & FILL_BPP_MASK {
                    0 => FillBpp::Bpp1,
                    1 => FillBpp::Bpp2,
                    2 => FillBpp::Bpp4,
                    _ => return Err(FlexSeqError::InvalidSequence),
                };
                (
                    5,
                    FlexSeqStep::Fill(FillSpec {
                        command,
                        fill_byte,
                        bpp,
                        use_window: (flags & FILL_FLAG_WINDOW) != 0,
                    }),
                )
            }
        };

        self.pos += consumed;
        Ok(Some(step))
    }
}

/// Scan a Flex drive sequence and return its [`SequenceSummary`].
pub fn summarize_sequence(bytes: &[u8]) -> Result<SequenceSummary, FlexSeqError> {
    let mut cursor = FlexSeqCursor::new(bytes);
    let mut summary = SequenceSummary::default();
    while let Some(step) = cursor.next_step()? {
        match step {
            FlexSeqStep::Image | FlexSeqStep::ImageSlice { .. } => {
                summary.image_count += 1;
            }
            FlexSeqStep::Window(_) => {
                summary.has_window = true;
            }
            FlexSeqStep::Command { .. }
            | FlexSeqStep::Busy
            | FlexSeqStep::Subst(_)
            | FlexSeqStep::Lut
            | FlexSeqStep::DelayMs(_)
            | FlexSeqStep::SetPin { .. }
            | FlexSeqStep::CsSelect(_)
            | FlexSeqStep::ReadScratch { .. }
            | FlexSeqStep::WriteScratch { .. }
            | FlexSeqStep::LutSlice { .. }
            | FlexSeqStep::Fill(_) => {}
        }
    }
    Ok(summary)
}

/// Extract the stored sequence bytes and compression flag from a `DisplayMode` TLV.
pub fn stored_mode_sequence<'a>(mode: &DisplayMode<'a>) -> Option<(&'a [u8], bool)> {
    let compressed = display_mode_sequence_is_compressed(mode.seq_len());
    let seq = display_mode_stored_sequence(mode.seq_len(), mode.tail())?;
    Some((seq, compressed))
}

/// Returns `true` when a monochrome 2-image-escape Flex sequence streams separate
/// `[old_plane, new_plane]` buffers (`frame_bytes` per `Image` escape) rather than
/// splitting `frame_bytes` across `image_count` planes.
pub const fn is_differential_two_plane(
    color_scheme: u8,
    image_count: usize,
    has_window_or_partial: bool,
    is_fast_ext: bool,
) -> bool {
    color_scheme == wire::ColorScheme::Mono as u8
        && image_count == 2
        && (has_window_or_partial || is_fast_ext)
}

/// Compute per-`Image`-escape plane byte count without silent truncation.
pub const fn compute_plane_bytes(
    frame_bytes: usize,
    image_count: usize,
    is_differential_2plane: bool,
) -> Option<usize> {
    if frame_bytes == 0 || image_count == 0 {
        return None;
    }
    if is_differential_2plane {
        Some(frame_bytes)
    } else if frame_bytes.is_multiple_of(image_count) {
        Some(frame_bytes / image_count)
    } else {
        None
    }
}

const fn is_valid_window_pair(kind: u8, value: u8) -> bool {
    if kind == WINDOW_KIND_LITERAL {
        true
    } else if kind == WINDOW_KIND_GEOMETRY {
        (value & WINDOW_GEOMETRY_RESERVED_MASK) == 0
            && !((value & WINDOW_GEOMETRY_MIRROR) != 0
                && (value & WINDOW_GEOMETRY_SELECTOR_MASK) >= WINDOW_GEOMETRY_WIDTH_SELECTOR)
    } else {
        false
    }
}

const fn is_valid_subst_kind(kind: u8) -> bool {
    matches!(
        kind,
        SUBST_KIND_LITERAL | SUBST_KIND_TEMPERATURE | SUBST_KIND_LUT
    )
}

fn decode_window_pair(kind: u8, value: u8) -> Result<WindowItem, FlexSeqError> {
    if kind == WINDOW_KIND_LITERAL {
        return Ok(WindowItem::Literal(value));
    }
    if kind != WINDOW_KIND_GEOMETRY {
        return Err(FlexSeqError::InvalidSequence);
    }
    if (value & WINDOW_GEOMETRY_RESERVED_MASK) != 0 {
        return Err(FlexSeqError::InvalidSequence);
    }
    let selector_raw = value & WINDOW_GEOMETRY_SELECTOR_MASK;
    let mirror = (value & WINDOW_GEOMETRY_MIRROR) != 0;
    if mirror && selector_raw >= WINDOW_GEOMETRY_WIDTH_SELECTOR {
        return Err(FlexSeqError::InvalidSequence);
    }
    let selector = match selector_raw {
        0 => WindowGeometrySelector::RectX,
        1 => WindowGeometrySelector::RectXEnd,
        2 => WindowGeometrySelector::RectY,
        3 => WindowGeometrySelector::RectYEnd,
        4 => WindowGeometrySelector::DisplayWidthMinus1,
        5 => WindowGeometrySelector::DisplayHeightMinus1,
        6 => WindowGeometrySelector::RectWidth,
        7 => WindowGeometrySelector::RectHeight,
        _ => return Err(FlexSeqError::InvalidSequence),
    };
    Ok(WindowItem::Geometry(WindowGeometry {
        selector,
        div8: (value & WINDOW_GEOMETRY_DIV8) != 0,
        mirror,
        hi_byte: (value & WINDOW_GEOMETRY_HI_BYTE) != 0,
    }))
}

fn decode_subst_pair(kind: u8, value: u8) -> Result<SubstItem, FlexSeqError> {
    match kind {
        SUBST_KIND_LITERAL => Ok(SubstItem::Literal(value)),
        SUBST_KIND_TEMPERATURE => Ok(SubstItem::Temperature),
        SUBST_KIND_LUT => {
            let lut_idx = if value == SUBST_LUT_VCOM_SENTINEL {
                SUBST_LUT_VCOM_OFFSET
            } else {
                value
            };
            Ok(SubstItem::LutByte(lut_idx))
        }
        _ => Err(FlexSeqError::InvalidSequence),
    }
}

pub(super) fn inflate_mode_sequence<D: RawDeflateDecoder>(
    mode: &DisplayMode<'_>,
    decoder: &mut D,
    scratch: &mut [u8],
) -> Result<SequenceFeatures, ModeResolveError<D::Error>> {
    let stored = display_mode_stored_sequence(mode.seq_len(), mode.tail())
        .ok_or(ModeResolveError::Config(ConfigError::InvalidBody))?;
    if stored.is_empty() {
        return Err(ModeResolveError::Config(ConfigError::InvalidBody));
    }
    let output_capacity = scratch.len().min(MODE_SEQUENCE_OUTPUT_MAX);
    let output = scratch
        .get_mut(..output_capacity)
        .ok_or(ModeResolveError::OutputBufferTooSmall)?;
    if output.is_empty() {
        return Err(ModeResolveError::OutputBufferTooSmall);
    }
    let progress = decoder
        .decode_raw(stored, output)
        .map_err(ModeResolveError::Decoder)?;
    if progress.consumed > stored.len() || progress.written > output.len() {
        return Err(ModeResolveError::InvalidDecoderProgress);
    }
    match progress.status {
        RawDeflateStatus::Finished => {}
        RawDeflateStatus::NeedOutput => return Err(ModeResolveError::OutputBufferTooSmall),
        RawDeflateStatus::NeedInput => return Err(ModeResolveError::IncompleteStream),
    }
    if progress.consumed != stored.len() {
        return Err(ModeResolveError::TrailingInput);
    }
    if progress.written == 0 {
        return Err(ModeResolveError::EmptySequence);
    }
    Ok(scan_drive_sequence(&output[..progress.written]))
}

#[derive(Clone, Copy, Default)]
pub(super) struct SequenceFeatures {
    pub(super) valid: bool,
    pub(super) has_window: bool,
    pub(super) window_precedes_image: bool,
    pub(super) has_image: bool,
    pub(super) image_count: u8,
    pub(super) selects_second_cs: bool,
    pub(super) image_slice_of: u8,
}

pub(super) fn mode_sequence_features(mode: &DisplayMode<'_>) -> Option<SequenceFeatures> {
    Some(scan_drive_sequence(display_mode_sequence(
        mode.seq_len(),
        mode.tail(),
    )?))
}

fn scan_drive_sequence(bytes: &[u8]) -> SequenceFeatures {
    let mut cursor = FlexSeqCursor::new(bytes);
    let mut features = SequenceFeatures {
        valid: true,
        ..SequenceFeatures::default()
    };
    loop {
        match cursor.next_step() {
            Ok(None) => return features,
            Err(_) => return invalid_sequence_features(),
            Ok(Some(step)) => match step {
                FlexSeqStep::Image => {
                    features.has_image = true;
                    features.image_count = features.image_count.saturating_add(1);
                    features.window_precedes_image |= features.has_window;
                }
                FlexSeqStep::ImageSlice { slice_of, .. } => {
                    features.has_image = true;
                    features.image_count = features.image_count.saturating_add(1);
                    features.window_precedes_image |= features.has_window;
                    features.image_slice_of = features.image_slice_of.max(slice_of);
                }
                FlexSeqStep::CsSelect(select) => {
                    features.selects_second_cs |= select == 1;
                }
                FlexSeqStep::Window(_) => {
                    features.window_precedes_image |= !features.has_image;
                    features.has_window = true;
                }
                FlexSeqStep::Command { .. }
                | FlexSeqStep::Busy
                | FlexSeqStep::Subst(_)
                | FlexSeqStep::Lut
                | FlexSeqStep::DelayMs(_)
                | FlexSeqStep::SetPin { .. }
                | FlexSeqStep::ReadScratch { .. }
                | FlexSeqStep::WriteScratch { .. }
                | FlexSeqStep::LutSlice { .. }
                | FlexSeqStep::Fill(_) => {}
            },
        }
    }
}

fn invalid_sequence_features() -> SequenceFeatures {
    SequenceFeatures {
        valid: false,
        ..SequenceFeatures::default()
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Inductive step proof on arbitrary symbolic 32-byte bytecode slices:
    /// every `Ok(Some(_))` strictly advances `position()` by at least 2 bytes
    /// within `32`, `Ok(None)` reaches `32`, and `Err(_)` leaves `position()`
    /// unchanged without panicking. Strict monotonic progress (`>= 2 B/step`)
    /// implies termination in at most `16` steps.
    #[kani::proof]
    #[kani::unwind(17)]
    fn proof_flex_seq_cursor_step_monotonic_on_32b() {
        let raw: [u8; 32] = kani::any();
        let mut cursor = FlexSeqCursor::new(&raw);
        let res = cursor.next_step();
        match res {
            Ok(None) => {
                assert!(cursor.position() == raw.len());
            }
            Ok(Some(_)) => {
                let after = cursor.position();
                assert!(after >= 2 && after <= raw.len());
            }
            Err(_) => {
                assert!(cursor.position() == 0);
            }
        }
        kani::cover!(matches!(res, Ok(None)));
        kani::cover!(matches!(res, Ok(Some(_))) && cursor.position() >= 2);
        kani::cover!(res.is_err() && cursor.position() == 0);
    }

    /// Prove `summarize_sequence` and `scan_drive_sequence` (both backed by
    /// `FlexSeqCursor`) agree identically on plane/window counts and valid/error
    /// outcomes for arbitrary 4-byte multi-step sequences.
    #[kani::proof]
    #[kani::unwind(3)]
    fn proof_flex_seq_cursor_summary_equivalence() {
        let raw: [u8; 4] = kani::any();
        let summary_res = summarize_sequence(&raw);
        let features = scan_drive_sequence(&raw);
        match summary_res {
            Ok(summary) => {
                assert!(features.valid);
                assert!(features.has_window == summary.has_window);
                assert!(usize::from(features.image_count) == summary.image_count);
            }
            Err(_) => {
                assert!(!features.valid);
            }
        }
        kani::cover!(matches!(summary_res, Ok(s) if s.image_count == 2));
        kani::cover!(matches!(summary_res, Err(FlexSeqError::InvalidSequence)));
        kani::cover!(matches!(summary_res, Err(FlexSeqError::UnknownEscape(_))));
    }

    /// Prove symbolic `Window + Image` sequence summarizes and scans identically.
    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_flex_seq_cursor_window_image_summary() {
        let win_kind: u8 = kani::any();
        let win_val: u8 = kani::any();
        let win_seq = [0x00, 0x0c, 0x01, win_kind, win_val, 0x00, 0x03];
        let win_summary = summarize_sequence(&win_seq);
        let win_features = scan_drive_sequence(&win_seq);
        // Independent wire-bitmask specification for Window pairs:
        // - kind == 0 (literal): any value byte is valid
        // - kind == 1 (geometry): reserved bits 7..=6 (0xC0) must be 0, and
        //   mirror bit 4 (0x10) is forbidden for width/height selectors (6..=7)
        // - any other kind: invalid
        let expected_valid = match win_kind {
            0 => true,
            1 => (win_val & 0xC0) == 0 && !((win_val & 0x10) != 0 && (win_val & 0x07) >= 6),
            _ => false,
        };
        if expected_valid {
            let Ok(s) = win_summary else {
                panic!("valid window+image sequence must summarize");
            };
            assert!(s.has_window && s.image_count == 1);
            assert!(win_features.valid && win_features.has_window && win_features.image_count == 1);
        } else {
            assert!(win_summary == Err(FlexSeqError::InvalidSequence));
            assert!(!win_features.valid);
        }
        kani::cover!(win_summary.is_ok());
        kani::cover!(win_summary.is_err());
    }

    /// Prove unknown escape opcodes and truncated escape payloads are rejected
    /// without advancing cursor position or panicking.
    #[kani::proof]
    fn proof_flex_seq_cursor_rejects_unknown_and_truncated_escapes() {
        // Independent wire opcode ceiling: DriveSeqEscape::Fill == 13.
        const MAX_KNOWN_ESCAPE: u8 = 13;

        let esc: u8 = kani::any();
        let mut rejected_unknown = false;
        if esc > MAX_KNOWN_ESCAPE {
            let buf = [0x00, esc, 0x01, 0x00, 0x00, 0x00];
            let mut cur = FlexSeqCursor::new(&buf);
            let res = cur.next_step();
            assert!(res == Err(FlexSeqError::UnknownEscape(esc)));
            assert!(cur.position() == 0);
            rejected_unknown = true;
        }
        kani::cover!(rejected_unknown);
        kani::cover!(esc == MAX_KNOWN_ESCAPE + 1);
        kani::cover!(esc == u8::MAX);
        kani::cover!(esc <= MAX_KNOWN_ESCAPE);

        // Fixed-length multi-byte escapes must reject 1-byte-short inputs without advancing.
        // Delay (0x05) = 4 B, SetPin (0x06) = 4 B, ImageSlice (0x07) = 4 B,
        // CsSelect (0x08) = 3 B, ReadScratch (0x09) = 4 B, WriteScratch (0x0A) = 5 B,
        // LutSlice (0x0B) = 6 B, Fill (0x0D) = 5 B.
        fn assert_truncated(buf: &[u8]) {
            let mut cur = FlexSeqCursor::new(buf);
            assert!(cur.next_step() == Err(FlexSeqError::InvalidSequence));
            assert!(cur.position() == 0);
        }

        assert_truncated(&[0x00]); // lone escape prefix
        assert_truncated(&[0x00, 0x05, 0x01]); // Delay (needs 4 B)
        assert_truncated(&[0x00, 0x06, 0x10]); // SetPin (needs 4 B)
        assert_truncated(&[0x00, 0x07, 0x00]); // ImageSlice (needs 4 B)
        assert_truncated(&[0x00, 0x08]); // CsSelect (needs 3 B)
        assert_truncated(&[0x00, 0x09, 0x10]); // ReadScratch (needs 4 B)
        assert_truncated(&[0x00, 0x0a, 0x20, 0x00]); // WriteScratch (needs 5 B)
        assert_truncated(&[0x00, 0x0b, 0x00, 0x00, 0x01]); // LutSlice (needs 6 B)
        assert_truncated(&[0x00, 0x0d, 0x24, 0xff]); // Fill (needs 5 B)
        assert_truncated(&[0x00, 0x0c, 0x01, 0x00]); // Window count=1 (needs 5 B)
        assert_truncated(&[0x00, 0x02, 0x01, 0x00]); // Subst count=1 (needs 5 B)
    }
}
