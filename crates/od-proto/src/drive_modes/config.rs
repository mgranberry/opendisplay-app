//! Config lookup and selected-mode extraction.

use crate::config::{ConfigError, FlexEnvelope, PacketReader};
use crate::generated::tlv_schema::{DisplayConfigRef, DisplayMode};

use super::{COLOR_SCHEME_INHERIT, MODE_FLAG_AREA, MODE_FLAG_FAST};

const DISPLAY_CONTROLLER_PACKET_ID: u8 = 0xb3;
const DISPLAY_CONTROLLER_BODY_LEN: usize = 12;
const DISPLAY_CONTROLLER_VERSION: u8 = 0;
const DISPLAY_CONTROLLER_CLASS_IT8951: u8 = 1;

#[derive(Clone, Copy)]
pub(super) struct DisplayContext<'a> {
    pub(super) display: DisplayConfigRef<'a>,
    pub(super) native_controller: bool,
}

#[derive(Clone, Copy)]
pub(super) struct ModeExtension {
    pub(super) flags: u8,
    pub(super) hold_code_mask: u8,
    pub(super) rectangle_alignment: u8,
}

pub(super) fn display_context<'a>(
    envelope: &FlexEnvelope<'a>,
    instance_number: u8,
) -> Result<DisplayContext<'a>, ConfigError> {
    let display = find_display_config(envelope, instance_number)?;
    let native_controller = has_native_controller(envelope, instance_number)?;
    Ok(DisplayContext {
        display,
        native_controller,
    })
}

/// Resolves a matching mode as it is encountered, preserving decoder and duplicate error order.
pub(super) fn resolve_selected_mode<'a, T, E, F>(
    envelope: &FlexEnvelope<'a>,
    instance_number: u8,
    mode_index: u8,
    mut resolve: F,
) -> Result<Option<T>, E>
where
    E: From<ConfigError>,
    F: FnMut(ModeSelection<'a>) -> Result<T, E>,
{
    let context = display_context(envelope, instance_number).map_err(E::from)?;
    let mut selected = None;
    for item in envelope.tlvs().iter_of::<DisplayMode<'_>>() {
        let (_, mode) = item.map_err(E::from)?;
        if mode.instance_number() != instance_number || mode.mode_index() != mode_index {
            continue;
        }
        if selected.is_some() {
            return Err(E::from(ConfigError::InvalidBody));
        }
        selected = Some(resolve(ModeSelection::new(context, mode))?);
    }
    Ok(selected)
}

#[derive(Clone, Copy)]
pub(super) struct ModeSelection<'a> {
    pub(super) display: DisplayConfigRef<'a>,
    pub(super) mode: DisplayMode<'a>,
    pub(super) native_controller: bool,
    pub(super) effective_color_scheme: u8,
}

impl<'a> ModeSelection<'a> {
    pub(super) fn new(context: DisplayContext<'a>, mode: DisplayMode<'a>) -> Self {
        let effective_color_scheme = if mode.color_scheme() == COLOR_SCHEME_INHERIT {
            context.display.color_scheme()
        } else {
            mode.color_scheme()
        };
        Self {
            display: context.display,
            mode,
            native_controller: context.native_controller,
            effective_color_scheme,
        }
    }
}

fn find_display_config<'a>(
    envelope: &FlexEnvelope<'a>,
    instance_number: u8,
) -> Result<DisplayConfigRef<'a>, ConfigError> {
    let mut selected = None;
    for item in envelope.tlvs().iter_of::<DisplayConfigRef<'_>>() {
        let (_, display) = item?;
        if display.instance_number() == instance_number {
            if selected.is_some() {
                return Err(ConfigError::InvalidBody);
            }
            selected = Some(display);
        }
    }
    selected.ok_or(ConfigError::InvalidBody)
}

fn has_native_controller(
    envelope: &FlexEnvelope<'_>,
    instance_number: u8,
) -> Result<bool, ConfigError> {
    let mut packets = PacketReader::new(envelope.tlvs().packets());
    while let Some(packet) = packets.next_packet()? {
        if packet.id != DISPLAY_CONTROLLER_PACKET_ID
            || packet.body.first() != Some(&instance_number)
        {
            continue;
        }
        if packet.body.len() < DISPLAY_CONTROLLER_BODY_LEN {
            return Err(ConfigError::InvalidBody);
        }
        let Some((&version, rest)) = packet.body.get(1..).and_then(|body| body.split_first())
        else {
            return Err(ConfigError::InvalidBody);
        };
        let Some(&class) = rest.first() else {
            return Err(ConfigError::InvalidBody);
        };
        // Firmware treats the first controller record for an instance as authoritative.
        return Ok(
            version == DISPLAY_CONTROLLER_VERSION && class == DISPLAY_CONTROLLER_CLASS_IT8951
        );
    }
    Ok(false)
}

/// Reads the optional v1 extension after the encoded drive sequence.
/// Unknown extension versions have no semantics here and are ignored.
pub(super) fn mode_extension(mode: &DisplayMode<'_>) -> ModeExtension {
    let Some(extension) = crate::config::display_mode_extension(mode.seq_len(), mode.tail()) else {
        return default_mode_extension();
    };
    if extension.first() != Some(&MODE_TAIL_VERSION_1) {
        return default_mode_extension();
    }
    let flags = extension.get(MODE_TAIL_FLAGS_OFFSET).copied().unwrap_or(0);
    let hold_code_mask = extension
        .get(MODE_TAIL_HOLD_MASK_OFFSET)
        .copied()
        .unwrap_or(0);
    let rectangle_alignment = extension
        .get(MODE_TAIL_RECT_ALIGN_OFFSET)
        .copied()
        .filter(|&alignment| alignment != 0)
        .unwrap_or(RECT_ALIGN_DEFAULT);
    ModeExtension {
        flags,
        hold_code_mask,
        rectangle_alignment,
    }
}

fn default_mode_extension() -> ModeExtension {
    ModeExtension {
        flags: 0,
        hold_code_mask: 0,
        rectangle_alignment: RECT_ALIGN_DEFAULT,
    }
}

pub(super) const fn mode_is_fast(flags: u8) -> bool {
    flags & MODE_FLAG_FAST != 0
}

pub(super) const fn mode_allows_area(flags: u8) -> bool {
    flags & MODE_FLAG_AREA != 0
}

const MODE_TAIL_VERSION_1: u8 = 1;
const MODE_TAIL_HOLD_MASK_OFFSET: usize = 4;
const MODE_TAIL_RECT_ALIGN_OFFSET: usize = 6;
const MODE_TAIL_FLAGS_OFFSET: usize = 1;
pub(super) const RECT_ALIGN_DEFAULT: u8 = 8;
