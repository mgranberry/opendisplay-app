//! FW 3.x drive-mode capability mapping and per-device partial/ETag state.

use crate::compress::{RawDeflateDecoder, RawDeflateStatus};
use crate::config::{
    display_mode_extension as mode_extension_bytes, display_mode_sequence,
    display_mode_sequence_is_compressed, display_mode_stored_sequence, ConfigError, FlexEnvelope,
    PacketReader,
};
use crate::generated::tlv_schema::{DisplayConfigRef, DisplayMode};

// Values are pinned from upstream opendisplay_structs.h (PartialUpdateSupport,
// ColorScheme and DriveModeFlags). The TLV IDs and all field offsets come from
// the generated schema views below.
const PARTIAL_UPDATE_NONE: u8 = 0;
const PARTIAL_UPDATE_SUPPORTED: u8 = 1;
const PARTIAL_UPDATE_FULL_FRAME: u8 = 2;
const COLOR_SCHEME_MONO: u8 = 0;
const COLOR_SCHEME_BWRY16: u8 = 10;
const COLOR_SCHEME_BWR: u8 = 1;
const COLOR_SCHEME_BWY: u8 = 2;
const COLOR_SCHEME_BWRY: u8 = 3;
const COLOR_SCHEME_BWGBRY: u8 = 4;
const COLOR_SCHEME_GRAY4: u8 = 5;
const COLOR_SCHEME_GRAY16: u8 = 6;
const COLOR_SCHEME_SEVEN_COLOR: u8 = 7;
const COLOR_SCHEME_INHERIT: u8 = 0xff;
const MODE_FLAG_AREA: u8 = 1 << 1;
const MODE_FLAG_FAST: u8 = 1 << 2;
const MODE_TAIL_VERSION_1: u8 = 1;
const MODE_TAIL_HOLD_MASK_OFFSET: usize = 4;
const MODE_TAIL_RECT_ALIGN_OFFSET: usize = 6;
const RECT_ALIGN_DEFAULT: u8 = 8;
const MODE_TAIL_FLAGS_OFFSET: usize = 1;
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
const DISPLAY_CONTROLLER_PACKET_ID: u8 = 0xb3;
const DISPLAY_CONTROLLER_BODY_LEN: usize = 12;
const DISPLAY_CONTROLLER_VERSION: u8 = 0;
const DISPLAY_CONTROLLER_CLASS_IT8951: u8 = 1;
const NATIVE_LOAD_STATE: u8 = 0xfe;
const NATIVE_WAVEFORM_MAX: u8 = 7;
const NATIVE_WAVEFORM_NONE: u8 = 0xff;
const WINDOW_KIND_LITERAL: u8 = 0;
const WINDOW_KIND_GEOMETRY: u8 = 1;
const WINDOW_GEOMETRY_RESERVED_MASK: u8 = 0xc0;
const WINDOW_GEOMETRY_MIRROR: u8 = 0x10;
const WINDOW_GEOMETRY_SELECTOR_MASK: u8 = 0x07;
const WINDOW_GEOMETRY_WIDTH_SELECTOR: u8 = 6;
pub const MODE_SEQUENCE_OUTPUT_MAX: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RectangleModeSupport {
    Supported,
    FullFrameOnly,
    Unsupported,
    CompressedSequenceUninspected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FastStreamRequirement {
    NotFast,
    CurrentFrameOnly,
    OldAndNewPlanes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModeResolveError<E> {
    Config(ConfigError),
    Decoder(E),
    OutputBufferTooSmall,
    InvalidDecoderProgress,
    IncompleteStream,
    TrailingInput,
    EmptySequence,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RectanglePlanError<E> {
    Plan(DriveModeError),
    Resolve(ModeResolveError<E>),
    CompressedSequenceUninspected,
}

/// Drive-mode capabilities declared for a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DriveModeCapabilities {
    supports_fast_mono: bool,
    supports_colour16: bool,
    supports_rectangle: bool,
    supports_hold_code: bool,
    supports_partial_update: bool,
    is_1bpp: bool,
    width: u16,
    height: u16,
    /// Panel reports partial updates that still require a full-frame stream.
    partial_requires_full_frame: bool,
}

/// Exact metadata for one config-declared drive mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfiguredDriveMode {
    mode_index: u8,
    color_scheme: u8,
    passes: u8,
    fast_stream_requirement: FastStreamRequirement,
    rectangle_alignment: u8,
    sequence_has_window: bool,
    rectangle_support: RectangleModeSupport,
    width: u16,
    height: u16,
}

impl ConfiguredDriveMode {
    pub const fn mode_index(&self) -> u8 {
        self.mode_index
    }
    pub const fn color_scheme(&self) -> u8 {
        self.color_scheme
    }
    pub const fn passes(&self) -> u8 {
        self.passes
    }
    pub const fn is_fast(&self) -> bool {
        !matches!(self.fast_stream_requirement, FastStreamRequirement::NotFast)
    }
    pub const fn fast_stream_requirement(&self) -> FastStreamRequirement {
        self.fast_stream_requirement
    }
    pub const fn sequence_has_window(&self) -> bool {
        self.sequence_has_window
    }
    pub const fn rectangle_alignment(&self) -> u8 {
        self.rectangle_alignment
    }
    pub const fn supports_rectangle(&self) -> bool {
        matches!(
            self.rectangle_support,
            RectangleModeSupport::Supported | RectangleModeSupport::FullFrameOnly
        )
    }
    pub const fn rectangle_support(&self) -> RectangleModeSupport {
        self.rectangle_support
    }

    /// Resolves panel geometry and a specific mode from one parsed config.
    pub fn from_flex(
        envelope: &FlexEnvelope<'_>,
        instance_number: u8,
        mode_index: u8,
    ) -> Result<Option<Self>, ConfigError> {
        let display = find_display_config(envelope, instance_number)?;
        let native_controller = has_native_controller(envelope, instance_number)?;
        let mut selected = None;
        for item in envelope.tlvs().iter_of::<DisplayMode<'_>>() {
            let (_, mode) = item?;
            if mode.instance_number() != instance_number || mode.mode_index() != mode_index {
                continue;
            }
            if selected.is_some() {
                return Err(ConfigError::InvalidBody);
            }
            let color_scheme = if mode.color_scheme() == COLOR_SCHEME_INHERIT {
                display.color_scheme()
            } else {
                mode.color_scheme()
            };
            selected = Some(configured_mode_from_wire(
                &display,
                &mode,
                color_scheme,
                native_controller,
                None,
            ));
        }
        Ok(selected)
    }

    /// Resolves a mode while optionally inflating its compressed sequence into
    /// caller-provided scratch. `None` scratch leaves compressed sequences
    /// explicitly uninspected without invoking the decoder.
    pub fn from_flex_with_decoder<D: RawDeflateDecoder>(
        envelope: &FlexEnvelope<'_>,
        instance_number: u8,
        mode_index: u8,
        decoder: &mut D,
        sequence_scratch: Option<&mut [u8]>,
    ) -> Result<Option<Self>, ModeResolveError<D::Error>> {
        let display =
            find_display_config(envelope, instance_number).map_err(ModeResolveError::Config)?;
        let native_controller =
            has_native_controller(envelope, instance_number).map_err(ModeResolveError::Config)?;
        let mut scratch = sequence_scratch;
        let mut selected = None;
        for item in envelope.tlvs().iter_of::<DisplayMode<'_>>() {
            let (_, mode) = item.map_err(ModeResolveError::Config)?;
            if mode.instance_number() != instance_number || mode.mode_index() != mode_index {
                continue;
            }
            if selected.is_some() {
                return Err(ModeResolveError::Config(ConfigError::InvalidBody));
            }
            let color_scheme = if mode.color_scheme() == COLOR_SCHEME_INHERIT {
                display.color_scheme()
            } else {
                mode.color_scheme()
            };
            let decoded_sequence =
                if !native_controller && display_mode_sequence_is_compressed(mode.seq_len()) {
                    match scratch.as_deref_mut() {
                        Some(output) => Some(inflate_mode_sequence(&mode, decoder, output)?),
                        None => None,
                    }
                } else {
                    None
                };
            selected = Some(configured_mode_from_wire(
                &display,
                &mode,
                color_scheme,
                native_controller,
                decoded_sequence,
            ));
        }
        Ok(selected)
    }
}

/// Selectable FW 3.x drive mode for an update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriveModeKind {
    Full,
    FastMono,
    Colour16,
    Rectangle,
    HoldCode,
}

impl DriveModeCapabilities {
    pub const fn supports_fast_mono(&self) -> bool {
        self.supports_fast_mono
    }
    pub const fn supports_colour16(&self) -> bool {
        self.supports_colour16
    }
    pub const fn supports_rectangle(&self) -> bool {
        self.supports_rectangle
    }
    pub const fn supports_hold_code(&self) -> bool {
        self.supports_hold_code
    }
    pub const fn supports_partial_update(&self) -> bool {
        self.supports_partial_update
    }
    pub const fn is_1bpp(&self) -> bool {
        self.is_1bpp
    }
    pub const fn width(&self) -> u16 {
        self.width
    }
    pub const fn height(&self) -> u16 {
        self.height
    }
    pub const fn partial_requires_full_frame(&self) -> bool {
        self.partial_requires_full_frame
    }
    /// Derives capabilities for one display instance from parsed Flex TLVs.
    /// Modes are matched by `DisplayMode.instance_number`; unrelated displays
    /// cannot contribute capabilities.
    pub fn from_flex(
        envelope: &FlexEnvelope<'_>,
        instance_number: u8,
    ) -> Result<Self, ConfigError> {
        let display = find_display_config(envelope, instance_number)?;
        let native_controller = has_native_controller(envelope, instance_number)?;
        let partial_support = display.partial_update_support();
        if !matches!(
            partial_support,
            PARTIAL_UPDATE_NONE | PARTIAL_UPDATE_SUPPORTED | PARTIAL_UPDATE_FULL_FRAME
        ) {
            return Err(ConfigError::InvalidBody);
        }

        let mut result = Self {
            supports_fast_mono: false,
            supports_colour16: false,
            supports_rectangle: false,
            supports_hold_code: false,
            supports_partial_update: partial_support != PARTIAL_UPDATE_NONE,
            is_1bpp: display.color_scheme() == COLOR_SCHEME_MONO,
            width: display.pixel_width(),
            height: display.pixel_height(),
            partial_requires_full_frame: partial_support == PARTIAL_UPDATE_FULL_FRAME,
        };

        for item in envelope.tlvs().iter_of::<DisplayMode<'_>>() {
            let (_, mode) = item?;
            if mode.instance_number() != instance_number {
                continue;
            }
            let mode_scheme = mode.color_scheme();
            let effective_scheme = if mode_scheme == COLOR_SCHEME_INHERIT {
                display.color_scheme()
            } else {
                mode_scheme
            };
            let (flags, hold_mask, rect_align) = mode_extension(&mode);
            result.supports_fast_mono |= effective_scheme == COLOR_SCHEME_MONO
                && (flags & MODE_FLAG_FAST != 0 || is_named_fast_mode(mode.mode_name()));
            result.supports_colour16 |= effective_scheme == COLOR_SCHEME_BWRY16;
            let (rect_support, _, _) = rectangle_support_for(
                &display,
                &mode,
                effective_scheme,
                flags,
                rect_align,
                native_controller,
                None,
            );
            result.supports_rectangle |= rect_support == RectangleModeSupport::Supported;
            result.supports_hold_code |= hold_mask != 0 && hold_mask != u8::MAX;
        }
        Ok(result)
    }

    /// Returns `true` if `mode` is supported by these capabilities.
    pub const fn supports_mode(&self, mode: DriveModeKind) -> bool {
        match mode {
            DriveModeKind::Full => true,
            DriveModeKind::FastMono => {
                self.supports_fast_mono || (self.supports_partial_update && self.is_1bpp)
            }
            DriveModeKind::Colour16 => self.supports_colour16,
            DriveModeKind::Rectangle => self.supports_rectangle,
            DriveModeKind::HoldCode => self.supports_hold_code,
        }
    }
}

fn pixels_per_byte(scheme: u8) -> Option<u16> {
    match scheme {
        COLOR_SCHEME_MONO | COLOR_SCHEME_BWR | COLOR_SCHEME_BWY | COLOR_SCHEME_GRAY4 => Some(8),
        COLOR_SCHEME_BWRY | COLOR_SCHEME_BWRY16 => Some(4),
        COLOR_SCHEME_BWGBRY | COLOR_SCHEME_GRAY16 | COLOR_SCHEME_SEVEN_COLOR => Some(2),
        _ => None,
    }
}

fn single_plane_scheme(scheme: u8) -> bool {
    matches!(
        scheme,
        COLOR_SCHEME_MONO
            | COLOR_SCHEME_BWRY
            | COLOR_SCHEME_BWRY16
            | COLOR_SCHEME_BWGBRY
            | COLOR_SCHEME_GRAY16
            | COLOR_SCHEME_SEVEN_COLOR
    )
}

fn two_plane_scheme(scheme: u8) -> bool {
    matches!(
        scheme,
        COLOR_SCHEME_BWR | COLOR_SCHEME_BWY | COLOR_SCHEME_GRAY4
    )
}

fn is_linear_frame_layout(display: &DisplayConfigRef<'_>) -> bool {
    display.frame_split() == 0
        && display.frame_scan() == 0
        && display.part_width() == 0
        && display.part_stride() == 0
        && display.pixel_pack() == 0
        && display.row_order() == 0
        && display.reserved().iter().all(|&byte| byte == 0)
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

fn rectangle_support_for(
    display: &DisplayConfigRef<'_>,
    mode: &DisplayMode<'_>,
    effective_scheme: u8,
    flags: u8,
    rectangle_alignment: u8,
    native_controller: bool,
    decoded_sequence: Option<SequenceFeatures>,
) -> (RectangleModeSupport, u8, bool) {
    let alignment = if rectangle_alignment == 0 {
        RECT_ALIGN_DEFAULT
    } else {
        rectangle_alignment
    };
    if flags & (MODE_FLAG_AREA | MODE_FLAG_FAST) == 0
        || !is_linear_frame_layout(display)
        || pixels_per_byte(effective_scheme).is_none()
        || !pixels_per_byte(effective_scheme)
            .is_some_and(|pixels| u16::from(alignment).is_multiple_of(pixels))
        || (flags & MODE_FLAG_FAST != 0 && mode.passes() != 1)
        || mode.lut_slot()[0] == NATIVE_LOAD_STATE
    {
        return (RectangleModeSupport::Unsupported, alignment, false);
    }
    if native_controller {
        let draw_waveform = mode.lut_slot()[0];
        let clear_waveform = mode.lut_slot()[1];
        let native_mode_valid = mode.passes() == 1
            && mode.seq_len() == 0
            && matches!(effective_scheme, COLOR_SCHEME_MONO | COLOR_SCHEME_GRAY16)
            && draw_waveform <= NATIVE_WAVEFORM_MAX
            && (clear_waveform == NATIVE_WAVEFORM_NONE || clear_waveform <= NATIVE_WAVEFORM_MAX);
        return (
            if native_mode_valid {
                RectangleModeSupport::Supported
            } else {
                RectangleModeSupport::Unsupported
            },
            alignment,
            false,
        );
    }
    if flags & MODE_FLAG_FAST != 0 && !single_plane_scheme(effective_scheme) {
        return (RectangleModeSupport::Unsupported, alignment, false);
    }
    let Some(sequence) = decoded_sequence.or_else(|| mode_sequence_features(mode)) else {
        return if display_mode_sequence_is_compressed(mode.seq_len()) {
            (
                RectangleModeSupport::CompressedSequenceUninspected,
                alignment,
                false,
            )
        } else {
            (RectangleModeSupport::Unsupported, alignment, false)
        };
    };
    if !sequence.valid || !sequence.has_image || sequence.selects_second_cs {
        return (
            RectangleModeSupport::Unsupported,
            alignment,
            sequence.has_window,
        );
    }
    if sequence.has_window && !sequence.window_precedes_image {
        return (RectangleModeSupport::Unsupported, alignment, true);
    }
    if sequence.has_window {
        match sequence.image_slice_of {
            0 => (RectangleModeSupport::Supported, alignment, true),
            // Firmware treats 0/1 as a whole image, but window_drawable only
            // permits slice_of 1 for a full-panel window.
            1 => (RectangleModeSupport::FullFrameOnly, alignment, true),
            2 if two_plane_scheme(effective_scheme)
                || (flags & MODE_FLAG_FAST != 0 && single_plane_scheme(effective_scheme)) =>
            {
                (RectangleModeSupport::Supported, alignment, true)
            }
            _ => (RectangleModeSupport::Unsupported, alignment, true),
        }
    } else {
        (RectangleModeSupport::FullFrameOnly, alignment, false)
    }
}

fn configured_mode_from_wire(
    display: &DisplayConfigRef<'_>,
    mode: &DisplayMode<'_>,
    color_scheme: u8,
    native_controller: bool,
    decoded_sequence: Option<SequenceFeatures>,
) -> ConfiguredDriveMode {
    let (flags, _, rect_align) = mode_extension(mode);
    let (rectangle_support, rectangle_alignment, sequence_has_window) = rectangle_support_for(
        display,
        mode,
        color_scheme,
        flags,
        rect_align,
        native_controller,
        decoded_sequence,
    );
    let fast_stream_requirement = if flags & MODE_FLAG_FAST == 0 {
        FastStreamRequirement::NotFast
    } else if native_controller {
        FastStreamRequirement::CurrentFrameOnly
    } else {
        FastStreamRequirement::OldAndNewPlanes
    };
    ConfiguredDriveMode {
        mode_index: mode.mode_index(),
        color_scheme,
        passes: mode.passes(),
        fast_stream_requirement,
        rectangle_alignment,
        sequence_has_window,
        rectangle_support,
        width: display.pixel_width(),
        height: display.pixel_height(),
    }
}

fn inflate_mode_sequence<D: RawDeflateDecoder>(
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
struct SequenceFeatures {
    valid: bool,
    has_window: bool,
    window_precedes_image: bool,
    has_image: bool,
    selects_second_cs: bool,
    image_slice_of: u8,
}

fn mode_sequence_features(mode: &DisplayMode<'_>) -> Option<SequenceFeatures> {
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

/// Reads the optional v1 extension after the encoded drive sequence. Unknown
/// extension versions have no semantics here and are ignored.
fn is_named_fast_mode(name: &[u8; 12]) -> bool {
    name.starts_with(b"fast\0")
}

fn mode_extension(mode: &DisplayMode<'_>) -> (u8, u8, u8) {
    let Some(extension) = mode_extension_bytes(mode.seq_len(), mode.tail()) else {
        return (0, 0, RECT_ALIGN_DEFAULT);
    };
    if extension.first() != Some(&MODE_TAIL_VERSION_1) {
        return (0, 0, RECT_ALIGN_DEFAULT);
    }
    let flags = extension.get(MODE_TAIL_FLAGS_OFFSET).copied().unwrap_or(0);
    let hold_mask = extension
        .get(MODE_TAIL_HOLD_MASK_OFFSET)
        .copied()
        .unwrap_or(0);
    let rect_align = extension
        .get(MODE_TAIL_RECT_ALIGN_OFFSET)
        .copied()
        .filter(|&alignment| alignment != 0)
        .unwrap_or(RECT_ALIGN_DEFAULT);
    (flags, hold_mask, rect_align)
}

/// Rectangle for a partial update.
fn invalid_sequence_features() -> SequenceFeatures {
    SequenceFeatures {
        valid: false,
        ..SequenceFeatures::default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PartialRect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

/// Reason a cached ETag was invalidated and a full refresh is required.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidationReason {
    StaleEtag,
    ExternalUpdate,
    Reboot,
    Reconnect,
    DeviceChanged,
}

/// Typed outcome for host/UI when planning an update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartialOutcome {
    PartialSupported { old_etag: u32, mode: DriveModeKind },
    RectangleSupported { old_etag: u32, mode_index: u8 },
    FullRefreshRequired(InvalidationReason),
}

/// Errors from drive-mode or rectangle validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriveModeError {
    UnsupportedMode,
    EmptyRect,
    RectOutOfBounds,
    RectUnaligned,
}

const ALIGNMENT_8PX: u16 = 8;

impl PartialRect {
    /// Validates non-empty bounds within `(width, height)` and optional 8-pixel X/W alignment.
    pub const fn validate(
        &self,
        width: u16,
        height: u16,
        require_8px_align: bool,
    ) -> Result<(), DriveModeError> {
        if self.w == 0 || self.h == 0 {
            return Err(DriveModeError::EmptyRect);
        }
        if require_8px_align
            && (!self.x.is_multiple_of(ALIGNMENT_8PX) || !self.w.is_multiple_of(ALIGNMENT_8PX))
        {
            return Err(DriveModeError::RectUnaligned);
        }
        let Some(right) = self.x.checked_add(self.w) else {
            return Err(DriveModeError::RectOutOfBounds);
        };
        let Some(bottom) = self.y.checked_add(self.h) else {
            return Err(DriveModeError::RectOutOfBounds);
        };
        if right > width || bottom > height {
            return Err(DriveModeError::RectOutOfBounds);
        }
        Ok(())
    }

    /// Validates with the selected drive mode's declared X/width alignment.
    pub const fn validate_alignment(
        &self,
        width: u16,
        height: u16,
        alignment: u16,
    ) -> Result<(), DriveModeError> {
        if self.w == 0 || self.h == 0 {
            return Err(DriveModeError::EmptyRect);
        }
        if alignment == 0 || !self.x.is_multiple_of(alignment) || !self.w.is_multiple_of(alignment)
        {
            return Err(DriveModeError::RectUnaligned);
        }
        self.validate(width, height, false)
    }
}

/// Per-device partial-update and ETag state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PartialState {
    displayed_etag: Option<u32>,
    last_invalidation: Option<InvalidationReason>,
}

impl PartialState {
    pub const fn new() -> Self {
        Self {
            displayed_etag: None,
            last_invalidation: None,
        }
    }

    pub const fn displayed_etag(&self) -> Option<u32> {
        self.displayed_etag
    }

    pub const fn last_invalidation(&self) -> Option<InvalidationReason> {
        self.last_invalidation
    }

    /// Records a completed full refresh; ignores zero ETags.
    pub fn record_full_refresh(&mut self, new_etag: Option<u32>) {
        self.displayed_etag = new_etag.filter(|&e| e != 0);
        self.last_invalidation = None;
    }

    /// Records a completed partial update; ignores zero ETags.
    pub fn record_partial_commit(&mut self, new_etag: u32) {
        self.displayed_etag = (new_etag != 0).then_some(new_etag);
        self.last_invalidation = None;
    }

    /// Invalidates the cached ETag so the next update requires a full refresh.
    pub fn invalidate(&mut self, reason: InvalidationReason) {
        self.displayed_etag = None;
        self.last_invalidation = Some(reason);
    }

    /// Plans a `0x0076` mono partial update when its capability and geometry
    /// rules pass. Use `plan_rectangle` for a selected `0x0085` mode.
    pub fn plan_partial(
        &self,
        caps: &DriveModeCapabilities,
        rect: PartialRect,
        mode: DriveModeKind,
    ) -> Result<PartialOutcome, DriveModeError> {
        match mode {
            DriveModeKind::Rectangle => {
                return Err(DriveModeError::UnsupportedMode);
            }
            DriveModeKind::FastMono => {
                if !caps.supports_mode(mode) || !caps.supports_partial_update || !caps.is_1bpp {
                    return Err(DriveModeError::UnsupportedMode);
                }
                rect.validate(caps.width, caps.height, true)?;
                if caps.partial_requires_full_frame
                    && (rect.x != 0 || rect.y != 0 || rect.w != caps.width || rect.h != caps.height)
                {
                    return Err(DriveModeError::UnsupportedMode);
                }
            }
            DriveModeKind::Colour16 | DriveModeKind::HoldCode | DriveModeKind::Full => {
                return Err(DriveModeError::UnsupportedMode);
            }
        }
        match self.displayed_etag {
            Some(old_etag) => Ok(PartialOutcome::PartialSupported { old_etag, mode }),
            None => Ok(PartialOutcome::FullRefreshRequired(
                self.last_invalidation
                    .unwrap_or(InvalidationReason::StaleEtag),
            )),
        }
    }

    /// Plans a `0x0085 RECT` write for the exact mode selected by wire index.
    pub fn plan_rectangle(
        &self,
        envelope: &FlexEnvelope<'_>,
        instance_number: u8,
        mode_index: u8,
        rect: PartialRect,
    ) -> Result<PartialOutcome, DriveModeError> {
        let mode = ConfiguredDriveMode::from_flex(envelope, instance_number, mode_index)
            .map_err(|_| DriveModeError::UnsupportedMode)?
            .ok_or(DriveModeError::UnsupportedMode)?;
        self.plan_rectangle_for_mode(&mode, rect)
    }

    /// Plans a rectangle and, when scratch is supplied, inspects compressed
    /// drive sequences using the caller's raw-DEFLATE decoder.
    pub fn plan_rectangle_with_decoder<D: RawDeflateDecoder>(
        &self,
        envelope: &FlexEnvelope<'_>,
        instance_number: u8,
        mode_index: u8,
        rect: PartialRect,
        decoder: &mut D,
        sequence_scratch: Option<&mut [u8]>,
    ) -> Result<PartialOutcome, RectanglePlanError<D::Error>> {
        let mode = ConfiguredDriveMode::from_flex_with_decoder(
            envelope,
            instance_number,
            mode_index,
            decoder,
            sequence_scratch,
        )
        .map_err(RectanglePlanError::Resolve)?
        .ok_or(RectanglePlanError::Plan(DriveModeError::UnsupportedMode))?;
        if mode.rectangle_support == RectangleModeSupport::CompressedSequenceUninspected {
            return Err(RectanglePlanError::CompressedSequenceUninspected);
        }
        self.plan_rectangle_for_mode(&mode, rect)
            .map_err(RectanglePlanError::Plan)
    }

    fn plan_rectangle_for_mode(
        &self,
        mode: &ConfiguredDriveMode,
        rect: PartialRect,
    ) -> Result<PartialOutcome, DriveModeError> {
        if !mode.supports_rectangle() {
            return Err(DriveModeError::UnsupportedMode);
        }
        rect.validate_alignment(mode.width, mode.height, u16::from(mode.rectangle_alignment))?;
        if mode.rectangle_support == RectangleModeSupport::FullFrameOnly
            && (rect.x != 0 || rect.y != 0 || rect.w != mode.width || rect.h != mode.height)
        {
            return Err(DriveModeError::UnsupportedMode);
        }
        match self.displayed_etag {
            Some(old_etag) => Ok(PartialOutcome::RectangleSupported {
                old_etag,
                mode_index: mode.mode_index,
            }),
            None => Ok(PartialOutcome::FullRefreshRequired(
                self.last_invalidation
                    .unwrap_or(InvalidationReason::StaleEtag),
            )),
        }
    }
}
