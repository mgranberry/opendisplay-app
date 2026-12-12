//! Bounded decoding and validation of drive sequences.

use crate::compress::{RawDeflateDecoder, RawDeflateStatus};
use crate::config::{display_mode_sequence, display_mode_stored_sequence, ConfigError};
use crate::generated::tlv_schema::DisplayMode;

use super::{ModeResolveError, MODE_SEQUENCE_OUTPUT_MAX};

// DriveSeqEscape wire values from pinned upstream opendisplay_structs.h.
const DRIVE_SEQ_ESCAPE_END: u8 = 0;
const DRIVE_SEQ_ESCAPE_BUSY: u8 = 1;
const DRIVE_SEQ_ESCAPE_SUBST: u8 = 2;
const DRIVE_SEQ_ESCAPE_IMAGE: u8 = 3;
const DRIVE_SEQ_ESCAPE_LUT: u8 = 4;
const DRIVE_SEQ_ESCAPE_DELAY: u8 = 5;
const DRIVE_SEQ_ESCAPE_SET_PIN: u8 = 6;
const DRIVE_SEQ_ESCAPE_IMAGE_SLICE: u8 = 7;
const DRIVE_SEQ_ESCAPE_CS_SELECT: u8 = 8;
const DRIVE_SEQ_ESCAPE_READ_SCRATCH: u8 = 9;
const DRIVE_SEQ_ESCAPE_WRITE_SCRATCH: u8 = 10;
const DRIVE_SEQ_ESCAPE_LUT_SLICE: u8 = 11;
const DRIVE_SEQ_ESCAPE_WINDOW: u8 = 12;
const DRIVE_SEQ_ESCAPE_FILL: u8 = 13;
const DRIVE_SEQ_WINDOW_MAX_COMMANDS: u8 = 32;
const DRIVE_SEQ_SCRATCH_LEN: u8 = 16;
const WINDOW_KIND_LITERAL: u8 = 0;
const WINDOW_KIND_GEOMETRY: u8 = 1;
const WINDOW_GEOMETRY_RESERVED_MASK: u8 = 0xc0;
const WINDOW_GEOMETRY_MIRROR: u8 = 0x10;
const WINDOW_GEOMETRY_SELECTOR_MASK: u8 = 0x07;
const WINDOW_GEOMETRY_WIDTH_SELECTOR: u8 = 6;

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
    pub(super) selects_second_cs: bool,
    pub(super) image_slice_of: u8,
}

pub(super) fn mode_sequence_features(mode: &DisplayMode<'_>) -> Option<SequenceFeatures> {
    Some(scan_drive_sequence(display_mode_sequence(
        mode.seq_len(),
        mode.tail(),
    )?))
}

fn scan_drive_sequence(mut remaining: &[u8]) -> SequenceFeatures {
    let mut features = SequenceFeatures {
        valid: true,
        ..SequenceFeatures::default()
    };
    while !remaining.is_empty() {
        let step_len = usize::from(remaining[0]);
        if step_len != 0 {
            let Some(next) = remaining.get(1 + step_len..) else {
                return invalid_sequence_features();
            };
            remaining = next;
            continue;
        }
        let Some((&escape, args)) = remaining.get(1..).and_then(|bytes| bytes.split_first()) else {
            return invalid_sequence_features();
        };
        let consumed = match escape {
            DRIVE_SEQ_ESCAPE_END => return features,
            DRIVE_SEQ_ESCAPE_BUSY | DRIVE_SEQ_ESCAPE_LUT => 2,
            DRIVE_SEQ_ESCAPE_IMAGE => {
                features.has_image = true;
                features.window_precedes_image |= features.has_window;
                2
            }
            DRIVE_SEQ_ESCAPE_SUBST => {
                let Some(&count) = args.first() else {
                    return invalid_sequence_features();
                };
                if count == 0 || count > DRIVE_SEQ_WINDOW_MAX_COMMANDS {
                    return invalid_sequence_features();
                }
                3 + usize::from(count) * 2
            }
            DRIVE_SEQ_ESCAPE_DELAY => 4,
            DRIVE_SEQ_ESCAPE_SET_PIN => {
                let Some(&value) = args.get(1) else {
                    return invalid_sequence_features();
                };
                if value > 2 {
                    return invalid_sequence_features();
                }
                4
            }
            DRIVE_SEQ_ESCAPE_READ_SCRATCH => {
                let Some(&length) = args.get(1) else {
                    return invalid_sequence_features();
                };
                if length == 0 || length > DRIVE_SEQ_SCRATCH_LEN {
                    return invalid_sequence_features();
                }
                4
            }
            DRIVE_SEQ_ESCAPE_IMAGE_SLICE => {
                let (Some(&slice), Some(&slice_of)) = (args.first(), args.get(1)) else {
                    return invalid_sequence_features();
                };
                if slice_of == 0 || slice >= slice_of {
                    return invalid_sequence_features();
                }
                features.has_image = true;
                features.window_precedes_image |= features.has_window;
                features.image_slice_of = features.image_slice_of.max(slice_of);
                4
            }
            DRIVE_SEQ_ESCAPE_CS_SELECT => {
                let Some(&select) = args.first() else {
                    return invalid_sequence_features();
                };
                if select > 1 {
                    return invalid_sequence_features();
                }
                features.selects_second_cs |= select == 1;
                3
            }
            DRIVE_SEQ_ESCAPE_WRITE_SCRATCH => {
                let (Some(&offset), Some(&length)) = (args.get(1), args.get(2)) else {
                    return invalid_sequence_features();
                };
                if offset.saturating_add(length) > DRIVE_SEQ_SCRATCH_LEN {
                    return invalid_sequence_features();
                }
                5
            }
            DRIVE_SEQ_ESCAPE_LUT_SLICE => 6,
            DRIVE_SEQ_ESCAPE_WINDOW => {
                let Some(&count) = args.first() else {
                    return invalid_sequence_features();
                };
                if count == 0 || count > DRIVE_SEQ_WINDOW_MAX_COMMANDS {
                    return invalid_sequence_features();
                }
                let needed = 3 + usize::from(count) * 2;
                if remaining.len() < needed {
                    return invalid_sequence_features();
                }
                let pairs_end = 1 + usize::from(count) * 2;
                let mut pair_offset = 1;
                while pair_offset < pairs_end {
                    let kind = args[pair_offset];
                    let value = args[pair_offset + 1];
                    if kind == WINDOW_KIND_GEOMETRY {
                        let selector = value & WINDOW_GEOMETRY_SELECTOR_MASK;
                        if value & WINDOW_GEOMETRY_RESERVED_MASK != 0
                            || (value & WINDOW_GEOMETRY_MIRROR != 0
                                && selector >= WINDOW_GEOMETRY_WIDTH_SELECTOR)
                        {
                            return invalid_sequence_features();
                        }
                    } else if kind != WINDOW_KIND_LITERAL {
                        return invalid_sequence_features();
                    }
                    pair_offset += 2;
                }
                features.window_precedes_image |= !features.has_image;
                features.has_window = true;
                needed
            }
            DRIVE_SEQ_ESCAPE_FILL => {
                let Some(&format) = args.get(2) else {
                    return invalid_sequence_features();
                };
                if format & 0x03 > 2 || format & 0x7c != 0 {
                    return invalid_sequence_features();
                }
                5
            }
            _ => {
                return invalid_sequence_features();
            }
        };
        let Some(next) = remaining.get(consumed..) else {
            return invalid_sequence_features();
        };
        remaining = next;
    }
    features
}

fn invalid_sequence_features() -> SequenceFeatures {
    SequenceFeatures {
        valid: false,
        ..SequenceFeatures::default()
    }
}
