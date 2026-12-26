//! Non-generic Flex-bytecode lookup, decompression, and preflight validation helpers.
//!
//! All scratch/stage buffers are borrowed via `&mut [u8]` so no large arrays are
//! allocated on async poll frames or duplicated across `FlexDisplaySink` instantiations.

use od_proto::config::FlexEnvelope;
use od_proto::drive_modes::sequence::{
    stored_mode_sequence, FlexSeqCursor, FlexSeqStep, SequenceSummary, SetPinState, SubstItem,
};
use od_proto::generated::tlv_schema::{DisplayConfigRef, DisplayLut, DisplayMode, DisplayPanel};
use od_proto::generated::wire_constants as wire;
use od_proto::inflate::BoundedZlibInflater;

use super::types::{compressed_stage_partition, FlexEpdError, ModeSpan, ModeTarget, PanelInfo};
use crate::{DisplayConfiguration, PartialRect};

const COLOR_SCHEME_INHERIT: u8 = 0xFF;
const LUT_SLOT_NONE: u8 = 0xFF;
const LUT_SLOT_ID_MASK: u8 = 0x0F;
pub(super) const LUT_SLOT_FLAG_COMPRESSED: u8 = 0x80;
/// Reserved bits `6..4` of `DisplayLutHead.lut_slot`: must be 0 or the LUT packet is ignored.
const LUT_SLOT_RESERVED_MASK: u8 = 0x70;
const PANEL_FLAG_BUSY_USABLE: u8 = 0x01;

pub(super) fn find_panel_in(config_blob: &[u8]) -> Option<PanelInfo> {
    let env = FlexEnvelope::parse(config_blob).ok()?;
    let panel = env.tlvs().get::<DisplayPanel<'_>>().ok().flatten()?;
    let sleep_seq = panel.sleep_sequence();
    let base_ptr = config_blob.as_ptr() as usize;
    let offset = (sleep_seq.as_ptr() as usize).checked_sub(base_ptr)?;
    Some(PanelInfo {
        busy_usable: (panel.panel_flags() & PANEL_FLAG_BUSY_USABLE) != 0,
        busy_idle_high: panel.busy_idle_level() != 0,
        busy_timeout_ms: u64::from(panel.busy_timeout_ms()),
        busy_fixed_delay_ms: u64::from(panel.busy_fixed_delay_ms()),
        sleep_offset: offset,
        sleep_len: sleep_seq.len(),
    })
}

pub(super) fn mode_is_fast_ext(mode: &DisplayMode<'_>) -> bool {
    let Some(ext) = od_proto::config::display_mode_extension(mode.seq_len(), mode.tail()) else {
        return false;
    };
    if ext.first() != Some(&(wire::OD_DRIVE_MODE_EXT_VERSION as u8)) {
        return false;
    }
    let flags = ext
        .get(wire::OD_DRIVE_MODE_EXT_OFF_FLAGS as usize)
        .copied()
        .unwrap_or(0);
    (flags & (wire::OD_DRIVE_MODE_FLAG_FAST as u8)) != 0
}

pub(super) fn mode_span_from(base_ptr: usize, mode: &DisplayMode<'_>) -> Option<ModeSpan> {
    let (seq, compressed) = stored_mode_sequence(mode)?;
    let offset = (seq.as_ptr() as usize).checked_sub(base_ptr)?;
    Some(ModeSpan {
        offset,
        len: seq.len(),
        lut_slots: *mode.lut_slot(),
        vsn1: *mode.vsn1(),
        passes: mode.passes().clamp(1, 8),
        is_fast_ext: mode_is_fast_ext(mode),
        compressed,
    })
}

pub(super) fn find_mode_span_in(
    config_blob: &[u8],
    color_scheme: u8,
    target: ModeTarget,
) -> Option<ModeSpan> {
    let env = FlexEnvelope::parse(config_blob).ok()?;
    let base_ptr = config_blob.as_ptr() as usize;
    let default_cs = env
        .tlvs()
        .get::<DisplayConfigRef<'_>>()
        .ok()
        .flatten()
        .map_or(color_scheme, |d| d.color_scheme());
    let mut fallback: Option<ModeSpan> = None;
    for item in env.tlvs().iter_of::<DisplayMode<'_>>() {
        let Ok((_, mode)) = item else { continue };
        if mode.instance_number() != 0 {
            continue;
        }
        let effective_cs = if mode.color_scheme() == COLOR_SCHEME_INHERIT {
            default_cs
        } else {
            mode.color_scheme()
        };
        if effective_cs != color_scheme {
            continue;
        }
        let Some(span) = mode_span_from(base_ptr, &mode) else {
            continue;
        };
        let is_partial = mode.mode_name().starts_with(b"partial");
        let is_fast = span.is_fast_ext || mode.mode_name().starts_with(b"fast");
        match target {
            ModeTarget::Partial => {
                if is_partial {
                    return Some(span);
                }
            }
            ModeTarget::Fast => {
                if !is_partial && is_fast {
                    return Some(span);
                }
            }
            ModeTarget::Full => {
                if !is_partial {
                    if !is_fast {
                        return Some(span);
                    }
                    if fallback.is_none() {
                        fallback = Some(span);
                    }
                }
            }
        }
    }
    fallback
}

pub(super) fn find_mode_span_by_index_in(config_blob: &[u8], mode_index: u8) -> Option<ModeSpan> {
    let env = FlexEnvelope::parse(config_blob).ok()?;
    let base_ptr = config_blob.as_ptr() as usize;
    for item in env.tlvs().iter_of::<DisplayMode<'_>>() {
        let Ok((_, mode)) = item else { continue };
        if mode.instance_number() != 0 || mode.mode_index() != mode_index {
            continue;
        }
        return mode_span_from(base_ptr, &mode);
    }
    None
}

/// Find the byte offset immediately after the final `Image`/`ImageSlice`
/// escape in `seq`, used to jump into a `"fast"` mode's post-RAM activation
/// tail when `RefreshMode::Fast` arrives on Direct/Pipe `END`.
pub(super) fn find_post_image_offset(seq: &[u8]) -> Option<usize> {
    let mut cursor = FlexSeqCursor::new(seq);
    let mut after_image = None;
    while let Some(step) = cursor.next_step().ok()? {
        if matches!(step, FlexSeqStep::Image | FlexSeqStep::ImageSlice { .. }) {
            after_image = Some(cursor.position());
        }
    }
    after_image
}

pub(super) fn find_lut_span_in<S, P>(
    config_blob: &[u8],
    slot: u8,
) -> Result<(usize, usize, bool), FlexEpdError<S, P>> {
    if slot == LUT_SLOT_NONE || slot > LUT_SLOT_ID_MASK {
        return Err(FlexEpdError::InvalidSequence);
    }
    let env = FlexEnvelope::parse(config_blob).map_err(|_| FlexEpdError::InvalidSequence)?;
    let base_ptr = config_blob.as_ptr() as usize;
    for item in env.tlvs().iter_of::<DisplayLut<'_>>() {
        let Ok((_, lut)) = item else { continue };
        if lut.instance_number() != 0 || (lut.lut_slot() & LUT_SLOT_RESERVED_MASK) != 0 {
            continue;
        }
        if (lut.lut_slot() & LUT_SLOT_ID_MASK) == slot {
            let compressed = (lut.lut_slot() & LUT_SLOT_FLAG_COMPRESSED) != 0;
            let tail = lut.tail();
            let offset = (tail.as_ptr() as usize)
                .checked_sub(base_ptr)
                .ok_or(FlexEpdError::InvalidSequence)?;
            return Ok((offset, tail.len(), compressed));
        }
    }
    Err(FlexEpdError::InvalidSequence)
}

#[inline(never)]
pub(super) fn decompress_lut_into_buf<S, P>(
    inflater: Option<&mut BoundedZlibInflater>,
    config_blob: &[u8],
    lut_off: usize,
    lut_len: usize,
    out: &mut [u8],
) -> Result<usize, FlexEpdError<S, P>> {
    let compressed = config_blob
        .get(lut_off..lut_off + lut_len)
        .ok_or(FlexEpdError::InvalidSequence)?;
    let inflater = inflater.ok_or(FlexEpdError::InvalidSequence)?;
    inflater
        .inflate_raw(compressed, out)
        .map_err(|_| FlexEpdError::InvalidSequence)
}

#[inline(never)]
pub(super) fn decompress_mode_into_buf<S, P>(
    inflater: Option<&mut BoundedZlibInflater>,
    config_blob: &[u8],
    span: ModeSpan,
    stage: &mut [u8],
) -> Result<(usize, usize), FlexEpdError<S, P>> {
    let seq_start = compressed_stage_partition(stage.len()).ok_or(FlexEpdError::InvalidSequence)?;
    let compressed = config_blob
        .get(span.offset..span.offset + span.len)
        .ok_or(FlexEpdError::InvalidSequence)?;
    let inflater = inflater.ok_or(FlexEpdError::InvalidSequence)?;
    let out_len = inflater
        .inflate_raw(compressed, &mut stage[seq_start..])
        .map_err(|_| FlexEpdError::InvalidSequence)?;
    Ok((seq_start, out_len))
}

pub(super) fn validate_cs_select<S, P>(
    sel: u8,
    has_secondary_spi: bool,
) -> Result<u8, FlexEpdError<S, P>> {
    if sel == 0 {
        Ok(0)
    } else if sel == 1 {
        if has_secondary_spi {
            Ok(1)
        } else {
            Err(FlexEpdError::UnsupportedEscape(
                wire::DriveSeqEscape::CsSelect as u8,
            ))
        }
    } else {
        Err(FlexEpdError::InvalidSequence)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn validate_sequence_bytes<S, P>(
    mut inflater: Option<&mut BoundedZlibInflater>,
    config_blob: &[u8],
    has_secondary_spi: bool,
    lut_scratch: &mut [u8],
    seq: &[u8],
    span: ModeSpan,
    display: DisplayConfiguration,
    rect: PartialRect,
) -> Result<SequenceSummary, FlexEpdError<S, P>> {
    let mut cursor = FlexSeqCursor::new(seq);
    let mut image_count = 0usize;
    let mut has_window = false;
    let mut expected_slice: Option<(u8, u8)> = None;
    while let Some(step) = cursor.next_step()? {
        match step {
            FlexSeqStep::Command { .. }
            | FlexSeqStep::Busy
            | FlexSeqStep::DelayMs(_)
            | FlexSeqStep::WriteScratch { .. } => {}
            FlexSeqStep::Image => {
                if expected_slice.is_some() {
                    return Err(FlexEpdError::InvalidSequence);
                }
                image_count += 1;
            }
            FlexSeqStep::ImageSlice {
                slice: part,
                slice_of: of,
            } => {
                match expected_slice {
                    None => {
                        if part != 0 {
                            return Err(FlexEpdError::InvalidSequence);
                        }
                        expected_slice = (of > 1).then_some((1, of));
                    }
                    Some((exp_part, exp_of)) => {
                        if part != exp_part || of != exp_of {
                            return Err(FlexEpdError::InvalidSequence);
                        }
                        expected_slice = (part + 1 < of).then_some((part + 1, of));
                    }
                }
                image_count += 1;
            }
            FlexSeqStep::SetPin { pin_id, state } => {
                if !matches!(
                    wire::DriveSeqPinRef::from_wire(u32::from(pin_id)),
                    Some(wire::DriveSeqPinRef::Reset | wire::DriveSeqPinRef::Dc)
                ) || !matches!(state, SetPinState::Low | SetPinState::High)
                {
                    return Err(FlexEpdError::UnsupportedEscape(
                        wire::DriveSeqEscape::SetPin as u8,
                    ));
                }
            }
            FlexSeqStep::Lut => {
                for &slot in &span.lut_slots[..usize::from(span.passes)] {
                    let (off, len, compressed) = find_lut_span_in(config_blob, slot)?;
                    if compressed {
                        let _ = decompress_lut_into_buf(
                            inflater.as_deref_mut(),
                            config_blob,
                            off,
                            len,
                            lut_scratch,
                        )?;
                    }
                }
            }
            FlexSeqStep::LutSlice { offset, length } => {
                let end = usize::from(offset)
                    .checked_add(usize::from(length))
                    .ok_or(FlexEpdError::InvalidSequence)?;
                for &slot in &span.lut_slots[..usize::from(span.passes)] {
                    let (lut_off, lut_len, compressed) = find_lut_span_in(config_blob, slot)?;
                    let raw_len = if compressed {
                        decompress_lut_into_buf(
                            inflater.as_deref_mut(),
                            config_blob,
                            lut_off,
                            lut_len,
                            lut_scratch,
                        )?
                    } else {
                        lut_len
                    };
                    if end > raw_len {
                        return Err(FlexEpdError::InvalidSequence);
                    }
                }
            }
            FlexSeqStep::Window(_) => {
                has_window = true;
            }
            FlexSeqStep::Fill(spec) => {
                let _ = spec
                    .byte_count(display.width, display.height, rect)
                    .ok_or(FlexEpdError::InvalidSequence)?;
            }
            FlexSeqStep::Subst(pairs) => {
                for idx in 0..pairs.len() {
                    let item = pairs.get(idx).ok_or(FlexEpdError::InvalidSequence)?;
                    if let SubstItem::LutByte(lut_idx) = item {
                        let lut_idx = usize::from(lut_idx);
                        for &slot in &span.lut_slots[..usize::from(span.passes)] {
                            let (lut_off, lut_len, compressed) =
                                find_lut_span_in(config_blob, slot)?;
                            let raw_len = if compressed {
                                decompress_lut_into_buf(
                                    inflater.as_deref_mut(),
                                    config_blob,
                                    lut_off,
                                    lut_len,
                                    lut_scratch,
                                )?
                            } else {
                                lut_len
                            };
                            if lut_idx >= raw_len {
                                return Err(FlexEpdError::InvalidSequence);
                            }
                        }
                    }
                }
            }
            FlexSeqStep::CsSelect(sel) => {
                let _ = validate_cs_select(sel, has_secondary_spi)?;
            }
            FlexSeqStep::ReadScratch { .. } => {
                // OD_SEQ_ESC_READ_SCRATCH takes [pin_ref][len] and requires pin-selectable
                // MISO sampling, which FlexDisplaySink does not yet wire. Fail closed upfront.
                return Err(FlexEpdError::UnsupportedEscape(
                    wire::DriveSeqEscape::ReadScratch as u8,
                ));
            }
        }
    }
    if expected_slice.is_some() {
        return Err(FlexEpdError::InvalidSequence);
    }
    Ok(SequenceSummary {
        image_count,
        has_window,
    })
}
