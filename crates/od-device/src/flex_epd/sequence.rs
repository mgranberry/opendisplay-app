//! Non-generic Flex-bytecode lookup, decompression, decoding, and preflight validation helpers.
//!
//! All scratch/stage buffers are borrowed via `&mut [u8]` and errors use the
//! non-generic [`SeqError`] so zero codegen is duplicated across
//! `FlexDisplaySink<SPI, DC, RST, BUSY, PWR, SPI2>` instantiations.

use od_proto::config::FlexEnvelope;
use od_proto::drive_modes::sequence::{
    stored_mode_sequence, FillSpec, FlexSeqCursor, FlexSeqError, FlexSeqStep, SequenceSummary,
    SetPinState, SubstItem, DRIVE_SEQ_MAX_PAIRS,
};
use od_proto::generated::tlv_schema::{DisplayConfigRef, DisplayLut, DisplayMode, DisplayPanel};
use od_proto::generated::wire_constants as wire;
use od_proto::inflate::BoundedZlibInflater;

use super::types::{
    compressed_stage_partition, plane_bytes_for_mode, FlexEpdError, ModeSpan, ModeTarget,
    PanelInfo, PreparedMode,
};
use crate::{DisplayConfiguration, PartialRect};

const COLOR_SCHEME_INHERIT: u8 = 0xFF;
const LUT_SLOT_NONE: u8 = 0xFF;
const LUT_SLOT_ID_MASK: u8 = 0x0F;
pub(super) const LUT_SLOT_FLAG_COMPRESSED: u8 = 0x80;
/// Reserved bits `6..4` of `DisplayLutHead.lut_slot`: must be 0 or the LUT packet is ignored.
const LUT_SLOT_RESERVED_MASK: u8 = 0x70;
const PANEL_FLAG_BUSY_USABLE: u8 = 0x01;
pub(super) const LUT_VSN1_PATCH_OFFSET: usize = 3;

/// Non-generic Flex sequence lookup/validation error mapped into [`FlexEpdError`] at call sites.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SeqError {
    InvalidSequence,
    UnsupportedEscape(u8),
}

impl From<FlexSeqError> for SeqError {
    fn from(value: FlexSeqError) -> Self {
        match value {
            FlexSeqError::InvalidSequence => Self::InvalidSequence,
            FlexSeqError::UnknownEscape(esc) => Self::UnsupportedEscape(esc),
        }
    }
}

impl<S, P> From<SeqError> for FlexEpdError<S, P> {
    fn from(value: SeqError) -> Self {
        match value {
            SeqError::InvalidSequence => Self::InvalidSequence,
            SeqError::UnsupportedEscape(esc) => Self::UnsupportedEscape(esc),
        }
    }
}

/// Decoded single bytecode step handed from [`decode_next_action`] to `FlexDisplaySink`.
pub(super) enum ExecAction {
    End,
    Command {
        cmd: u8,
        data_start: usize,
        data_end: usize,
    },
    Busy,
    Subst {
        items: [SubstItem; DRIVE_SEQ_MAX_PAIRS],
        count: usize,
        needs_lut: bool,
    },
    Image,
    DelayMs(u16),
    SetPin {
        pin_id: u8,
        state: SetPinState,
    },
    Lut,
    LutSlice {
        offset: u16,
        length: u16,
    },
    Window {
        buf: [u8; DRIVE_SEQ_MAX_PAIRS],
        count: usize,
    },
    Fill(FillSpec),
    CsSelect(u8),
    ReadScratch,
    WriteScratch {
        command: u8,
        offset: u8,
        length: u8,
    },
}

pub(super) fn find_panel_in(config_blob: &[u8]) -> Option<PanelInfo> {
    let env = FlexEnvelope::parse(config_blob).ok()?;
    let panel = env.tlvs().get::<DisplayPanel<'_>>().ok().flatten()?;
    let sleep_seq = panel.sleep_sequence();
    let base_ptr = config_blob.as_ptr() as usize;
    let offset = (sleep_seq.as_ptr() as usize).checked_sub(base_ptr)?;
    let sleep_offset = u16::try_from(offset).ok()?;
    let sleep_len = u16::try_from(sleep_seq.len()).ok()?;
    Some(PanelInfo {
        busy_usable: (panel.panel_flags() & PANEL_FLAG_BUSY_USABLE) != 0,
        busy_idle_high: panel.busy_idle_level() != 0,
        busy_timeout_ms: u32::from(panel.busy_timeout_ms()),
        busy_fixed_delay_ms: u32::from(panel.busy_fixed_delay_ms()),
        sleep_offset,
        sleep_len,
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
            ModeTarget::Partial if is_partial => return Some(span),
            ModeTarget::Fast if !is_partial && is_fast => return Some(span),
            ModeTarget::Full if !is_partial => {
                if !is_fast {
                    return Some(span);
                }
                fallback.get_or_insert(span);
            }
            _ => {}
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

pub(super) fn find_lut_span_in(
    config_blob: &[u8],
    slot: u8,
) -> Result<(usize, usize, bool), SeqError> {
    if slot == LUT_SLOT_NONE || slot > LUT_SLOT_ID_MASK {
        return Err(SeqError::InvalidSequence);
    }
    let env = FlexEnvelope::parse(config_blob).map_err(|_| SeqError::InvalidSequence)?;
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
                .ok_or(SeqError::InvalidSequence)?;
            return Ok((offset, tail.len(), compressed));
        }
    }
    Err(SeqError::InvalidSequence)
}

#[inline(never)]
pub(super) fn decompress_lut_into_buf(
    inflater: Option<&mut BoundedZlibInflater>,
    config_blob: &[u8],
    lut_off: usize,
    lut_len: usize,
    out: &mut [u8],
) -> Result<usize, SeqError> {
    let compressed = config_blob
        .get(lut_off..lut_off + lut_len)
        .ok_or(SeqError::InvalidSequence)?;
    let inflater = inflater.ok_or(SeqError::InvalidSequence)?;
    inflater
        .inflate_raw(compressed, out)
        .map_err(|_| SeqError::InvalidSequence)
}

#[inline(never)]
pub(super) fn decompress_mode_into_buf(
    inflater: Option<&mut BoundedZlibInflater>,
    config_blob: &[u8],
    span: ModeSpan,
    stage: &mut [u8],
) -> Result<(usize, usize), SeqError> {
    let seq_start = compressed_stage_partition(stage.len()).ok_or(SeqError::InvalidSequence)?;
    let compressed = config_blob
        .get(span.offset..span.offset + span.len)
        .ok_or(SeqError::InvalidSequence)?;
    let inflater = inflater.ok_or(SeqError::InvalidSequence)?;
    let out_len = inflater
        .inflate_raw(compressed, &mut stage[seq_start..])
        .map_err(|_| SeqError::InvalidSequence)?;
    Ok((seq_start, out_len))
}

pub(super) fn validate_cs_select(sel: u8, has_secondary_spi: bool) -> Result<u8, SeqError> {
    match sel {
        0 => Ok(0),
        1 if has_secondary_spi => Ok(1),
        1 => Err(SeqError::UnsupportedEscape(
            wire::DriveSeqEscape::CsSelect as u8,
        )),
        _ => Err(SeqError::InvalidSequence),
    }
}

fn advance_image_slice(
    expected_slice: &mut Option<(u8, u8)>,
    part: u8,
    of: u8,
) -> Result<(), SeqError> {
    match *expected_slice {
        None => {
            if part != 0 {
                return Err(SeqError::InvalidSequence);
            }
            *expected_slice = (of > 1).then_some((1, of));
        }
        Some((exp_part, exp_of)) => {
            if part != exp_part || of != exp_of {
                return Err(SeqError::InvalidSequence);
            }
            *expected_slice = (part + 1 < of).then_some((part + 1, of));
        }
    }
    Ok(())
}

fn validate_lut_slots_for_bound(
    inflater: &mut Option<&mut BoundedZlibInflater>,
    config_blob: &[u8],
    lut_scratch: &mut [u8],
    slots: &[u8],
    min_raw_len: usize,
) -> Result<(), SeqError> {
    for &slot in slots {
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
        if min_raw_len > raw_len {
            return Err(SeqError::InvalidSequence);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn validate_sequence_bytes(
    mut inflater: Option<&mut BoundedZlibInflater>,
    config_blob: &[u8],
    has_secondary_spi: bool,
    lut_scratch: &mut [u8],
    seq: &[u8],
    span: ModeSpan,
    display: DisplayConfiguration,
    rect: PartialRect,
) -> Result<SequenceSummary, SeqError> {
    let mut cursor = FlexSeqCursor::new(seq);
    let mut image_count = 0usize;
    let mut has_window = false;
    let mut expected_slice: Option<(u8, u8)> = None;
    let pass_slots = &span.lut_slots[..usize::from(span.passes)];

    while let Some(step) = cursor.next_step()? {
        match step {
            FlexSeqStep::Command { .. }
            | FlexSeqStep::Busy
            | FlexSeqStep::DelayMs(_)
            | FlexSeqStep::WriteScratch { .. } => {}
            FlexSeqStep::Image => {
                if expected_slice.is_some() {
                    return Err(SeqError::InvalidSequence);
                }
                image_count += 1;
            }
            FlexSeqStep::ImageSlice {
                slice: part,
                slice_of: of,
            } => {
                advance_image_slice(&mut expected_slice, part, of)?;
                image_count += 1;
            }
            FlexSeqStep::SetPin { pin_id, state } => {
                let valid_pin = matches!(
                    wire::DriveSeqPinRef::from_wire(u32::from(pin_id)),
                    Some(wire::DriveSeqPinRef::Reset | wire::DriveSeqPinRef::Dc)
                );
                let valid_state = matches!(state, SetPinState::Low | SetPinState::High);
                if !valid_pin || !valid_state {
                    return Err(SeqError::UnsupportedEscape(
                        wire::DriveSeqEscape::SetPin as u8,
                    ));
                }
            }
            FlexSeqStep::Lut => {
                validate_lut_slots_for_bound(
                    &mut inflater,
                    config_blob,
                    lut_scratch,
                    pass_slots,
                    0,
                )?;
            }
            FlexSeqStep::LutSlice { offset, length } => {
                let end = usize::from(offset)
                    .checked_add(usize::from(length))
                    .ok_or(SeqError::InvalidSequence)?;
                validate_lut_slots_for_bound(
                    &mut inflater,
                    config_blob,
                    lut_scratch,
                    pass_slots,
                    end,
                )?;
            }
            FlexSeqStep::Window(_) => {
                has_window = true;
            }
            FlexSeqStep::Fill(spec) => {
                let count = spec
                    .byte_count(display.width, display.height, rect)
                    .ok_or(SeqError::InvalidSequence)?;
                if count > 0 && lut_scratch.is_empty() {
                    return Err(SeqError::InvalidSequence);
                }
            }
            FlexSeqStep::Subst(pairs) => {
                for idx in 0..pairs.len() {
                    let item = pairs.get(idx).ok_or(SeqError::InvalidSequence)?;
                    let SubstItem::LutByte(lut_idx) = item else {
                        continue;
                    };
                    let min_len = usize::from(lut_idx)
                        .checked_add(1)
                        .ok_or(SeqError::InvalidSequence)?;
                    validate_lut_slots_for_bound(
                        &mut inflater,
                        config_blob,
                        lut_scratch,
                        pass_slots,
                        min_len,
                    )?;
                }
            }
            FlexSeqStep::CsSelect(sel) => {
                let _ = validate_cs_select(sel, has_secondary_spi)?;
            }
            FlexSeqStep::ReadScratch { .. } => {
                // OD_SEQ_ESC_READ_SCRATCH takes [pin_ref][len] and requires pin-selectable
                // MISO sampling, which FlexDisplaySink does not yet wire. Fail closed upfront.
                return Err(SeqError::UnsupportedEscape(
                    wire::DriveSeqEscape::ReadScratch as u8,
                ));
            }
        }
    }
    if expected_slice.is_some() {
        return Err(SeqError::InvalidSequence);
    }
    Ok(SequenceSummary {
        image_count,
        has_window,
    })
}

/// Decompress (when compressed) and preflight-validate a `DisplayMode` sequence
/// using caller-borrowed `stage` scratch storage.
#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_and_validate_mode_in(
    mut inflater: Option<&mut BoundedZlibInflater>,
    config_blob: &[u8],
    has_secondary_spi: bool,
    stage: &mut [u8],
    span: ModeSpan,
    display: DisplayConfiguration,
    rect: PartialRect,
) -> Result<PreparedMode, SeqError> {
    if span.compressed {
        let (seq_start, seq_len) =
            decompress_mode_into_buf(inflater.as_deref_mut(), config_blob, span, stage)?;
        let (lut_scratch, seq_area) = stage.split_at_mut(seq_start);
        let summary = validate_sequence_bytes(
            inflater,
            config_blob,
            has_secondary_spi,
            lut_scratch,
            &seq_area[..seq_len],
            span,
            display,
            rect,
        )?;
        return Ok(PreparedMode {
            summary,
            staged_seq: Some((seq_start, seq_len)),
        });
    }
    let seq = config_blob
        .get(span.offset..span.offset + span.len)
        .ok_or(SeqError::InvalidSequence)?;
    let summary = validate_sequence_bytes(
        inflater,
        config_blob,
        has_secondary_spi,
        stage,
        seq,
        span,
        display,
        rect,
    )?;
    Ok(PreparedMode {
        summary,
        staged_seq: None,
    })
}

/// Validate that a candidate Flex config blob defines an executable Full drive mode
/// for its advertised color scheme.
pub(super) fn validate_config_commit_in(
    blob: &[u8],
    has_secondary_spi: bool,
    inflater: Option<&mut BoundedZlibInflater>,
    stage: &mut [u8],
) -> bool {
    let Some(profile) = crate::DisplayProfile::from_blob(blob) else {
        return false;
    };
    let display = profile.display;
    let Some(mode_span) = find_mode_span_in(blob, display.color_scheme, ModeTarget::Full) else {
        return false;
    };
    let full_rect = PartialRect {
        x: 0,
        y: 0,
        w: display.width,
        h: display.height,
    };
    let Ok(prepared) = prepare_and_validate_mode_in(
        inflater,
        blob,
        has_secondary_spi,
        stage,
        mode_span,
        display,
        full_rect,
    ) else {
        return false;
    };
    plane_bytes_for_mode(prepared.summary, display, None, mode_span).is_some()
}

/// Resolve a compatible `"fast"` post-image tail `(offset, len, post_image_cursor)`
/// for `RefreshMode::Fast` switching when the active full-frame mode is uncompressed.
#[allow(clippy::too_many_arguments)]
pub(super) fn select_fast_tail_in(
    inflater: Option<&mut BoundedZlibInflater>,
    config_blob: &[u8],
    has_secondary_spi: bool,
    stage: &mut [u8],
    active_offset: usize,
    active_len: usize,
    seq_cursor: usize,
    active_passes: u8,
    active_lut_slots: &[u8; 8],
    active_vsn1: &[u8; 8],
    display: DisplayConfiguration,
    rect: PartialRect,
) -> Option<(usize, usize, usize)> {
    let fast = find_mode_span_in(config_blob, display.color_scheme, ModeTarget::Fast)?;
    if fast.compressed {
        return None;
    }
    let passes = usize::from(active_passes).min(active_lut_slots.len());
    if fast.passes != active_passes
        || fast.lut_slots[..passes] != active_lut_slots[..passes]
        || fast.vsn1[..passes] != active_vsn1[..passes]
    {
        return None;
    }
    let cur_seq = config_blob.get(active_offset..active_offset + active_len)?;
    let fast_seq = config_blob.get(fast.offset..fast.offset + fast.len)?;
    let cur_post_image = find_post_image_offset(cur_seq)?;
    if seq_cursor != cur_post_image || find_post_image_offset(&cur_seq[cur_post_image..]).is_some()
    {
        return None;
    }
    let fast_post_image = find_post_image_offset(fast_seq)?;
    if cur_seq[..cur_post_image] != fast_seq[..fast_post_image] {
        return None;
    }
    // Semantically preflight the candidate fast sequence before switching so an
    // unsupported fast-only escape (e.g. CsSelect(1) on a single-CS board, bad
    // SET_PIN, or missing LUT) retains the already-validated full tail.
    validate_sequence_bytes(
        inflater,
        config_blob,
        has_secondary_spi,
        stage,
        fast_seq,
        fast,
        display,
        rect,
    )
    .ok()?;
    Some((fast.offset, fast.len, fast_post_image))
}

/// Decode the next bytecode instruction at `seq_cursor` without borrowing `FlexDisplaySink`
/// across `.await` points.
pub(super) fn decode_next_action(
    seq: &[u8],
    seq_cursor: usize,
    display: DisplayConfiguration,
    rect: PartialRect,
) -> Result<(ExecAction, usize), SeqError> {
    let mut cursor = FlexSeqCursor::new_at(seq, seq_cursor);
    let before = cursor.position();
    let step = cursor.next_step()?;
    let after = cursor.position();
    let action = match step {
        None => ExecAction::End,
        Some(FlexSeqStep::Command { cmd, .. }) => ExecAction::Command {
            cmd,
            data_start: before + 2,
            data_end: after,
        },
        Some(FlexSeqStep::Busy) => ExecAction::Busy,
        Some(FlexSeqStep::Subst(pairs)) => {
            let count = pairs.len();
            let mut items = [SubstItem::Literal(0); DRIVE_SEQ_MAX_PAIRS];
            let mut needs_lut = false;
            for (idx, slot) in items.iter_mut().enumerate().take(count) {
                let item = pairs.get(idx).ok_or(SeqError::InvalidSequence)?;
                if matches!(item, SubstItem::LutByte(_)) {
                    needs_lut = true;
                }
                *slot = item;
            }
            ExecAction::Subst {
                items,
                count,
                needs_lut,
            }
        }
        Some(FlexSeqStep::Image | FlexSeqStep::ImageSlice { .. }) => ExecAction::Image,
        Some(FlexSeqStep::DelayMs(ms)) => ExecAction::DelayMs(ms),
        Some(FlexSeqStep::SetPin { pin_id, state }) => ExecAction::SetPin { pin_id, state },
        Some(FlexSeqStep::Lut) => ExecAction::Lut,
        Some(FlexSeqStep::LutSlice { offset, length }) => ExecAction::LutSlice { offset, length },
        Some(FlexSeqStep::Window(pairs)) => {
            let count = pairs.len();
            let mut buf = [0u8; DRIVE_SEQ_MAX_PAIRS];
            for (idx, slot) in buf.iter_mut().enumerate().take(count) {
                *slot = pairs
                    .eval(idx, display.width, display.height, rect)
                    .ok_or(SeqError::InvalidSequence)?;
            }
            ExecAction::Window { buf, count }
        }
        Some(FlexSeqStep::Fill(spec)) => ExecAction::Fill(spec),
        Some(FlexSeqStep::CsSelect(sel)) => ExecAction::CsSelect(sel),
        Some(FlexSeqStep::ReadScratch { .. }) => ExecAction::ReadScratch,
        Some(FlexSeqStep::WriteScratch {
            command,
            offset,
            length,
        }) => ExecAction::WriteScratch {
            command,
            offset,
            length,
        },
    };
    Ok((action, after))
}

/// Evaluate a decoded `Subst` item list into `out[..count]` using optional resolved LUT bytes.
pub(super) fn resolve_subst_bytes(
    items: &[SubstItem; DRIVE_SEQ_MAX_PAIRS],
    count: usize,
    temperature_c: i8,
    vsn1: u8,
    lut_slice: Option<&[u8]>,
    out: &mut [u8; DRIVE_SEQ_MAX_PAIRS],
) -> Result<(), SeqError> {
    for idx in 0..count {
        out[idx] = match items[idx] {
            SubstItem::Literal(val) => val,
            SubstItem::Temperature => temperature_c as u8,
            SubstItem::LutByte(lut_idx) => {
                let lut_idx = usize::from(lut_idx);
                let lut = lut_slice.ok_or(SeqError::InvalidSequence)?;
                if lut_idx >= lut.len() {
                    return Err(SeqError::InvalidSequence);
                }
                if lut_idx == LUT_VSN1_PATCH_OFFSET && vsn1 != 0 {
                    vsn1
                } else {
                    lut[lut_idx]
                }
            }
        };
    }
    Ok(())
}
