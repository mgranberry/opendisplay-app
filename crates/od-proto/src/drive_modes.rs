//! FW 3.x drive-mode capability mapping and per-device partial/ETag state.

use crate::compress::RawDeflateDecoder;
use crate::config::{ConfigError, FlexEnvelope};
use crate::generated::tlv_schema::DisplayMode;
use crate::generated::wire_constants as wire;

mod config;
mod partial;
mod rectangle;
pub mod sequence;
pub use config::{
    derive_primary_display_capabilities, DisplayCapabilitiesError, PrimaryDisplayCapabilities,
};
use config::{display_context, mode_extension, mode_is_fast, ModeSelection};
pub use partial::{DriveModeError, InvalidationReason, PartialOutcome, PartialRect, PartialState};
use rectangle::{assess_rectangle_support, configured_mode, RectangleAssessmentInput};
use sequence::inflate_mode_sequence;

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

impl<E> From<ConfigError> for ModeResolveError<E> {
    fn from(error: ConfigError) -> Self {
        Self::Config(error)
    }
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
    color_scheme: u8,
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
    image_count: u8,
    rectangle_support: RectangleModeSupport,
    width: u16,
    height: u16,
    temp_min_c: i8,
    temp_max_c: i8,
    temp_policy: u8,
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
    pub const fn image_count(&self) -> u8 {
        self.image_count
    }
    /// Returns `true` when this mode streams `[old_plane, new_plane]` (`2 * frame_len`)
    /// per pass — either because `OD_DRIVE_MODE_FLAG_FAST` is set on a sequence mode or
    /// because the Flex sequence is a 2-plane windowed monochrome differential update.
    pub const fn requires_old_and_new_planes(&self) -> bool {
        matches!(
            self.fast_stream_requirement,
            FastStreamRequirement::OldAndNewPlanes
        ) || sequence::is_differential_two_plane(
            self.color_scheme,
            self.image_count as usize,
            self.sequence_has_window,
            false,
        )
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
    /// Validates a rectangle against this mode's rectangle support, panel bounds,
    /// declared X/width alignment, and `FullFrameOnly` coverage rule.
    pub const fn validate_rectangle(&self, rect: PartialRect) -> Result<(), DriveModeError> {
        if !self.supports_rectangle() {
            return Err(DriveModeError::UnsupportedMode);
        }
        if let Err(err) =
            rect.validate_alignment(self.width, self.height, self.rectangle_alignment as u16)
        {
            return Err(err);
        }
        if matches!(self.rectangle_support, RectangleModeSupport::FullFrameOnly)
            && (rect.x != 0 || rect.y != 0 || rect.w != self.width || rect.h != self.height)
        {
            return Err(DriveModeError::UnsupportedMode);
        }
        Ok(())
    }
    pub const fn width(&self) -> u16 {
        self.width
    }
    pub const fn height(&self) -> u16 {
        self.height
    }
    pub const fn temp_min_c(&self) -> i8 {
        self.temp_min_c
    }
    pub const fn temp_max_c(&self) -> i8 {
        self.temp_max_c
    }
    pub const fn temp_policy(&self) -> u8 {
        self.temp_policy
    }

    /// Resolves panel geometry and a specific mode from one parsed config.
    pub fn from_flex(
        envelope: &FlexEnvelope<'_>,
        instance_number: u8,
        mode_index: u8,
    ) -> Result<Option<Self>, ConfigError> {
        config::resolve_selected_mode(envelope, instance_number, mode_index, |selection| {
            Ok(configured_mode(selection, None))
        })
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
        let mut scratch = sequence_scratch;
        config::resolve_selected_mode(envelope, instance_number, mode_index, |selection| {
            let decoded_sequence = if !selection.native_controller
                && crate::config::display_mode_sequence_is_compressed(selection.mode.seq_len())
            {
                match scratch.as_deref_mut() {
                    Some(output) => Some(inflate_mode_sequence(&selection.mode, decoder, output)?),
                    None => None,
                }
            } else {
                None
            };
            Ok(configured_mode(selection, decoded_sequence))
        })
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
    #[allow(clippy::too_many_arguments)]
    pub const fn from_parts(
        supports_fast_mono: bool,
        supports_colour16: bool,
        supports_rectangle: bool,
        supports_hold_code: bool,
        supports_partial_update: bool,
        is_1bpp: bool,
        color_scheme: u8,
        width: u16,
        height: u16,
        partial_requires_full_frame: bool,
    ) -> Self {
        Self {
            supports_fast_mono,
            supports_colour16,
            supports_rectangle,
            supports_hold_code,
            supports_partial_update,
            is_1bpp,
            color_scheme,
            width,
            height,
            partial_requires_full_frame,
        }
    }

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
    pub const fn color_scheme(&self) -> u8 {
        self.color_scheme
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
        let context = display_context(envelope, instance_number)?;
        let display = context.display;
        let partial_support =
            wire::PartialUpdateSupport::try_from(u32::from(display.partial_update_support()))
                .map_err(|_| ConfigError::InvalidBody)?;

        let mut result = Self {
            supports_fast_mono: false,
            supports_colour16: false,
            supports_rectangle: false,
            supports_hold_code: false,
            supports_partial_update: partial_support != wire::PartialUpdateSupport::None,
            is_1bpp: wire::ColorScheme::try_from(u32::from(display.color_scheme())).ok()
                == Some(wire::ColorScheme::Mono),
            color_scheme: display.color_scheme(),
            width: display.pixel_width(),
            height: display.pixel_height(),
            partial_requires_full_frame: partial_support == wire::PartialUpdateSupport::FullFrame,
        };

        for item in envelope.tlvs().iter_of::<DisplayMode<'_>>() {
            let (_, mode) = item?;
            if mode.instance_number() != instance_number {
                continue;
            }
            let selected = ModeSelection::new(context, mode);
            let extension = mode_extension(&mode);
            result.supports_fast_mono |= selected.color_scheme == Some(wire::ColorScheme::Mono)
                && (mode_is_fast(extension.flags) || is_named_fast_mode(mode.mode_name()));
            result.supports_colour16 |= selected.color_scheme == Some(wire::ColorScheme::Bwry16);
            let assessment = assess_rectangle_support(RectangleAssessmentInput {
                selected,
                extension,
                decoded_sequence: None,
            });
            result.supports_rectangle |= assessment.support == RectangleModeSupport::Supported;
            result.supports_hold_code |=
                extension.hold_code_mask != 0 && extension.hold_code_mask != u8::MAX;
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

fn is_named_fast_mode(name: &[u8; 12]) -> bool {
    name.starts_with(b"fast\0")
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Prove that [`ConfiguredDriveMode::validate_rectangle`] returns the exact
    /// [`DriveModeError`] variant for every combination of mode support, empty dimensions,
    /// X/width alignment (including 0 and non-power-of-two alignments), checked `u16` bounds,
    /// and `FullFrameOnly` coverage.
    #[kani::proof]
    fn prove_validate_rectangle_bounds_alignment_and_full_frame_only() {
        let width: u16 = kani::any();
        let height: u16 = kani::any();
        let align_sel: u8 = kani::any();
        kani::assume(align_sel <= 6);
        // Covers 0 (invalid), power-of-two alignments (1, 2, 4, 8, 16), and a non-power-of-two
        // alignment (3) so modulo logic is checked beyond bitmasks while staying < 1 s.
        let align: u8 = match align_sel {
            0 => 0,
            1 => 1,
            2 => 2,
            3 => 3,
            4 => 4,
            5 => 8,
            _ => 16,
        };
        let support_sel: u8 = kani::any();
        kani::assume(support_sel <= 3);
        let rectangle_support = match support_sel {
            0 => RectangleModeSupport::Unsupported,
            1 => RectangleModeSupport::FullFrameOnly,
            2 => RectangleModeSupport::Supported,
            _ => RectangleModeSupport::CompressedSequenceUninspected,
        };
        let mode = ConfiguredDriveMode {
            mode_index: 0,
            color_scheme: 0,
            passes: 1,
            fast_stream_requirement: FastStreamRequirement::NotFast,
            sequence_has_window: true,
            image_count: 1,
            rectangle_alignment: align,
            rectangle_support,
            width,
            height,
            temp_min_c: 0,
            temp_max_c: 0,
            temp_policy: 0,
        };
        let rect = PartialRect {
            x: kani::any(),
            y: kani::any(),
            w: kani::any(),
            h: kani::any(),
        };

        let res = mode.validate_rectangle(rect);

        let align_u16 = u16::from(align);
        let in_bounds = rect.x.checked_add(rect.w).is_some_and(|e| e <= width)
            && rect.y.checked_add(rect.h).is_some_and(|e| e <= height);
        let is_full_frame = rect.x == 0 && rect.y == 0 && rect.w == width && rect.h == height;

        let expected = match rectangle_support {
            RectangleModeSupport::Unsupported
            | RectangleModeSupport::CompressedSequenceUninspected => {
                Err(DriveModeError::UnsupportedMode)
            }
            RectangleModeSupport::FullFrameOnly | RectangleModeSupport::Supported => {
                if rect.w == 0 || rect.h == 0 {
                    Err(DriveModeError::EmptyRect)
                } else if align_u16 == 0 || rect.x % align_u16 != 0 || rect.w % align_u16 != 0 {
                    Err(DriveModeError::RectUnaligned)
                } else if !in_bounds {
                    Err(DriveModeError::RectOutOfBounds)
                } else if matches!(rectangle_support, RectangleModeSupport::FullFrameOnly)
                    && !is_full_frame
                {
                    Err(DriveModeError::UnsupportedMode)
                } else {
                    Ok(())
                }
            }
        };
        assert_eq!(res, expected);
        kani::cover!(res == Ok(()) && align == 3);
        kani::cover!(res == Err(DriveModeError::UnsupportedMode));
        kani::cover!(res == Err(DriveModeError::EmptyRect));
        kani::cover!(res == Err(DriveModeError::RectUnaligned));
        kani::cover!(res == Err(DriveModeError::RectOutOfBounds));
    }
}
