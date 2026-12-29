//! Config lookup and selected-mode extraction.

use crate::config::{ConfigError, FlexEnvelope, PacketReader};
use crate::generated::tlv_schema::{DisplayConfigRef, DisplayMode};
use crate::generated::wire_constants as wire;

// DisplayMode.color_scheme uses 0xff to inherit DisplayConfig.color_scheme.
const COLOR_SCHEME_INHERIT: u8 = 0xff;
// Display-controller v0's documented fixed body prefix in opendisplay_structs.h.
const DISPLAY_CONTROLLER_BODY_LEN: usize = 12;
// The header documents v0 and class 1 as the IT8951 controller.
const DISPLAY_CONTROLLER_VERSION: u8 = 0;
const DISPLAY_CONTROLLER_CLASS_IT8951: u8 = 1;
// The extension offsets below implement the currently specified v1 layout.
const _: () = assert!(wire::OD_DRIVE_MODE_EXT_VERSION == 1);

#[derive(Clone, Copy)]
pub(super) struct DisplayContext<'a> {
    pub(super) display: DisplayConfigRef<'a>,
    pub(super) native_controller: bool,
}

#[derive(Clone, Copy)]
pub(super) struct ModeExtension {
    pub(super) flags: u8,
    pub(super) hold_code_mask: Option<u8>,
    pub(super) held_k_code: Option<u8>,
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
    pub(super) color_scheme: Option<wire::ColorScheme>,
}

impl<'a> ModeSelection<'a> {
    pub(super) fn new(context: DisplayContext<'a>, mode: DisplayMode<'a>) -> Self {
        let effective_color_scheme = if mode.color_scheme() == COLOR_SCHEME_INHERIT {
            context.display.color_scheme()
        } else {
            mode.color_scheme()
        };
        let color_scheme = wire::ColorScheme::try_from(u32::from(effective_color_scheme)).ok();
        Self {
            display: context.display,
            mode,
            native_controller: context.native_controller,
            effective_color_scheme,
            color_scheme,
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
        if !matches!(
            wire::ConfigPacketType::try_from(u32::from(packet.id)),
            Ok(wire::ConfigPacketType::DisplayController)
        ) || packet.body.first() != Some(&instance_number)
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
    if extension.first() != Some(&(wire::OD_DRIVE_MODE_EXT_VERSION as u8)) {
        return default_mode_extension();
    }
    let flags = extension
        .get(wire::OD_DRIVE_MODE_EXT_OFF_FLAGS as usize)
        .copied()
        .unwrap_or(0);
    let hold_code_mask = extension
        .get(wire::OD_DRIVE_MODE_EXT_OFF_HOLD as usize)
        .copied();
    let held_k_code = extension
        .get(wire::OD_DRIVE_MODE_EXT_OFF_HELD_K as usize)
        .copied();
    let rectangle_alignment = extension
        .get(wire::OD_DRIVE_MODE_EXT_OFF_ALIGN as usize)
        .copied()
        .filter(|&alignment| alignment != 0)
        .unwrap_or(wire::OD_DRIVE_MODE_RECT_ALIGN_DEFAULT as u8);
    ModeExtension {
        flags,
        hold_code_mask,
        held_k_code,
        rectangle_alignment,
    }
}

fn default_mode_extension() -> ModeExtension {
    ModeExtension {
        flags: 0,
        hold_code_mask: None,
        held_k_code: None,
        rectangle_alignment: wire::OD_DRIVE_MODE_RECT_ALIGN_DEFAULT as u8,
    }
}

pub(super) const fn mode_is_fast(flags: u8) -> bool {
    flags & wire::OD_DRIVE_MODE_FLAG_FAST as u8 != 0
}

pub(super) const fn mode_allows_area(flags: u8) -> bool {
    flags & wire::OD_DRIVE_MODE_FLAG_AREA as u8 != 0
}

/// Primary display panel dimensions, drive-mode capabilities, and transfer capabilities
/// derived from a validated [`FlexEnvelope`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrimaryDisplayCapabilities {
    pub panel: Option<(u16, u16)>,
    pub drive_caps: super::DriveModeCapabilities,
    pub transfer_caps: crate::direct::TransferCapabilities,
}

/// Error returned when deriving capabilities for instance 0 from a [`FlexEnvelope`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayCapabilitiesError {
    Config(ConfigError),
    DuplicatePrimaryDisplay,
    DriveMode(super::DriveModeError),
}

impl From<ConfigError> for DisplayCapabilitiesError {
    fn from(error: ConfigError) -> Self {
        Self::Config(error)
    }
}

impl From<super::DriveModeError> for DisplayCapabilitiesError {
    fn from(error: super::DriveModeError) -> Self {
        Self::DriveMode(error)
    }
}

/// Derives panel dimensions, [`DriveModeCapabilities`], and [`TransferCapabilities`]
/// for primary display instance `0` from `envelope`. Returns `Ok(None)` if no primary
/// `DisplayConfig` TLV is present.
pub fn derive_primary_display_capabilities(
    envelope: &FlexEnvelope<'_>,
) -> Result<Option<PrimaryDisplayCapabilities>, DisplayCapabilitiesError> {
    let mut primary_display: Option<DisplayConfigRef<'_>> = None;
    for item in envelope.tlvs().iter_of::<DisplayConfigRef<'_>>() {
        let (_, display) = item?;
        if display.instance_number() == 0 {
            if primary_display.is_some() {
                return Err(DisplayCapabilitiesError::DuplicatePrimaryDisplay);
            }
            primary_display = Some(display);
        }
    }
    let Some(display) = primary_display else {
        return Ok(None);
    };
    let drive_caps = super::DriveModeCapabilities::from_flex(envelope, 0)?;
    let w = display.pixel_width();
    let h = display.pixel_height();
    let panel = (w > 0 && h > 0).then_some((w, h));
    let tm = u32::from(display.transmission_modes());
    let supports_pipe = (tm & wire::OD_TRANSMISSION_MODE_PIPE_WRITE) != 0;
    let supports_compression = (tm
        & (wire::OD_TRANSMISSION_MODE_STREAMING_DECOMPRESSION | wire::OD_TRANSMISSION_MODE_ZIP))
        != 0;
    let transfer_caps = crate::direct::TransferCapabilities {
        supports_pipe,
        supports_compression,
        supports_partial: drive_caps.supports_partial_update(),
        is_1bpp: drive_caps.is_1bpp(),
    };
    Ok(Some(PrimaryDisplayCapabilities {
        panel,
        drive_caps,
        transfer_caps,
    }))
}
