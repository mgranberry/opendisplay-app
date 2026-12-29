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

/// Packed hardware panel/waveform code (post palette-to-panel mapping), distinct
/// from a logical canonical OpenDisplay palette index (`PaletteIndex`).
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PanelCode(u8);

impl PanelCode {
    /// Hardware black panel code (`0`).
    pub const BLACK: Self = Self(0);

    pub const fn from_raw(code: u8) -> Self {
        Self(code)
    }

    pub const fn raw(self) -> u8 {
        self.0
    }
}

/// Validated single-pass hold-code substitution parameters for one configured drive mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HoldCodeSpec {
    /// Panel code emitted for unchanged non-black pixels (or all unchanged pixels when
    /// `held_k_code` is `None`).
    pub hold_code: PanelCode,
    /// Optional black-specific hold code emitted for unchanged black (code `0`) pixels.
    pub held_k_code: Option<PanelCode>,
}

/// Wire byte-density and sequential plane count for partial-update payload validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PartialWireLayout {
    /// Bits per pixel packed into each wire plane (`1`, `2`, or `4`).
    pub bits_per_pixel: u8,
    /// Total sequential wire planes in the partial payload (e.g. `2` for legacy
    /// 1-bpp `[old, new]` partial, `1` for single-plane 2bpp/4bpp hold or RECT).
    pub plane_count: u8,
}

impl PartialWireLayout {
    /// Legacy two-plane 1-bpp `[old_plane, new_plane]` partial layout (`0x0076` / `0x0080`).
    pub const LEGACY_TWO_PLANE_1BPP: Self = Self {
        bits_per_pixel: 1,
        plane_count: 2,
    };

    /// Resolves wire density and plane count from a wire `ColorScheme` discriminant and
    /// whether the mode transmits `[old_plane, new_plane]` differential planes.
    pub const fn from_wire_scheme(
        color_scheme: u8,
        requires_old_and_new_planes: bool,
    ) -> Option<Self> {
        let Some(scheme) = wire::ColorScheme::from_wire(color_scheme as u32) else {
            return None;
        };
        let (bits_per_pixel, base_planes) = match scheme {
            wire::ColorScheme::Mono => (1u8, 1u8),
            wire::ColorScheme::Bwr | wire::ColorScheme::Bwy | wire::ColorScheme::Gray4 => {
                (1u8, 2u8)
            }
            wire::ColorScheme::Bwry | wire::ColorScheme::Bwry16 => (2u8, 1u8),
            wire::ColorScheme::Bwgbry
            | wire::ColorScheme::Gray16
            | wire::ColorScheme::SevenColor => (4u8, 1u8),
            _ => return None,
        };
        let plane_count = if requires_old_and_new_planes {
            base_planes * 2
        } else {
            base_planes
        };
        Some(Self {
            bits_per_pixel,
            plane_count,
        })
    }

    /// Pixels packed into a single byte for one plane (`8`, `4`, or `2`).
    pub const fn pixels_per_byte(self) -> Option<u16> {
        match self.bits_per_pixel {
            1 => Some(8),
            2 => Some(4),
            4 => Some(2),
            _ => None,
        }
    }

    /// Computes the exact expected uncompressed byte length for `rect` using checked arithmetic.
    pub const fn expected_bytes(self, rect: PartialRect) -> Option<u32> {
        if self.bits_per_pixel == 0 || self.plane_count == 0 {
            return None;
        }
        let Some(row_bits) = (rect.w as u32).checked_mul(self.bits_per_pixel as u32) else {
            return None;
        };
        let Some(padded_bits) = row_bits.checked_add(7) else {
            return None;
        };
        let row_bytes = padded_bits / 8;
        let Some(plane_bytes) = row_bytes.checked_mul(rect.h as u32) else {
            return None;
        };
        plane_bytes.checked_mul(self.plane_count as u32)
    }
}

/// Validated configured-drive partial-update witness minted exclusively by
/// [`ConfiguredDriveMode::validate_partial_for_scheme`] or
/// [`ValidatedConfiguredPartial::validate_mode_contract`].
///
/// Witnesses all four invariants in one place so `ImageUpload`, `od-imaging::hold`,
/// and `od-host::update` can never diverge:
/// 1. `frame_wire_scheme == mode.color_scheme`
/// 2. `rect` satisfies rectangle support, panel bounds, `rectangle_alignment`, byte-packing
///    alignment, and full-frame-only coverage rules
/// 3. `wire_layout` and `expected_wire_bytes` match the mode's exact wire density & plane count
/// 4. `hold_spec` is validated for the mode
///
/// Forging a witness directly fails to compile because all fields are private:
/// ```compile_fail
/// use od_proto::drive_modes::{PartialRect, PartialWireLayout, ValidatedConfiguredPartial};
/// let _ = ValidatedConfiguredPartial {
///     mode_index: 1,
///     wire_scheme: 6,
///     rect: PartialRect { x: 0, y: 0, w: 8, h: 4 },
///     alignment: 8,
///     wire_layout: PartialWireLayout::LEGACY_TWO_PLANE_1BPP,
///     expected_wire_bytes: 16,
///     requires_old_and_new_planes: false,
///     supports_rectangle: true,
///     hold_spec: None,
/// };
/// ```
///
/// Compiling twin: minting through [`ValidatedConfiguredPartial::validate_mode_contract`]:
/// ```
/// use od_proto::drive_modes::{PartialRect, ValidatedConfiguredPartial};
/// use od_proto::generated::wire_constants as wire;
///
/// let v = ValidatedConfiguredPartial::validate_mode_contract(
///     1,
///     wire::ColorScheme::Gray16 as u8,
///     wire::ColorScheme::Gray16 as u8,
///     64,
///     32,
///     PartialRect { x: 0, y: 0, w: 8, h: 4 },
///     true,
///     false,
///     8,
///     false,
///     None,
/// )
/// .expect("valid Gray16 8x4 RECT");
/// assert_eq!(v.expected_wire_bytes(), 16);
/// assert_eq!(v.alignment(), 8);
/// ```
#[must_use]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ValidatedConfiguredPartial {
    mode_index: u8,
    wire_scheme: u8,
    rect: PartialRect,
    alignment: u16,
    wire_layout: PartialWireLayout,
    expected_wire_bytes: u32,
    requires_old_and_new_planes: bool,
    supports_rectangle: bool,
    hold_spec: Option<HoldCodeSpec>,
}

impl ValidatedConfiguredPartial {
    /// Single authoritative validation boundary for configured-drive partial updates.
    #[allow(clippy::too_many_arguments)]
    pub const fn validate_mode_contract(
        mode_index: u8,
        mode_wire_scheme: u8,
        frame_wire_scheme: u8,
        panel_width: u16,
        panel_height: u16,
        rect: PartialRect,
        supports_rectangle: bool,
        full_frame_only: bool,
        rectangle_alignment: u8,
        requires_old_and_new_planes: bool,
        hold_spec: Option<HoldCodeSpec>,
    ) -> Result<Self, DriveModeError> {
        if frame_wire_scheme != mode_wire_scheme {
            return Err(DriveModeError::ColorSchemeMismatch);
        }
        let Some(wire_layout) =
            PartialWireLayout::from_wire_scheme(mode_wire_scheme, requires_old_and_new_planes)
        else {
            return Err(DriveModeError::UnsupportedMode);
        };
        let Some(ppb) = wire_layout.pixels_per_byte() else {
            return Err(DriveModeError::UnsupportedMode);
        };
        let is_mono_diff =
            mode_wire_scheme == wire::ColorScheme::Mono as u8 && requires_old_and_new_planes;
        if !supports_rectangle && hold_spec.is_none() && !is_mono_diff {
            return Err(DriveModeError::UnsupportedMode);
        }
        let alignment = if supports_rectangle || rectangle_alignment != 0 {
            rectangle_alignment as u16
        } else {
            ppb
        };
        if let Err(err) = rect.validate_alignment(panel_width, panel_height, alignment) {
            return Err(err);
        }
        if !rect.x.is_multiple_of(ppb) || !rect.w.is_multiple_of(ppb) {
            return Err(DriveModeError::RectUnaligned);
        }
        if (!supports_rectangle || full_frame_only)
            && (rect.x != 0 || rect.y != 0 || rect.w != panel_width || rect.h != panel_height)
        {
            return Err(DriveModeError::UnsupportedMode);
        }
        let Some(expected_wire_bytes) = wire_layout.expected_bytes(rect) else {
            return Err(DriveModeError::RectOutOfBounds);
        };
        if expected_wire_bytes == 0 {
            return Err(DriveModeError::EmptyRect);
        }
        Ok(Self {
            mode_index,
            wire_scheme: mode_wire_scheme,
            rect,
            alignment,
            wire_layout,
            expected_wire_bytes,
            requires_old_and_new_planes,
            supports_rectangle,
            hold_spec,
        })
    }

    pub const fn mode_index(&self) -> u8 {
        self.mode_index
    }
    pub const fn wire_scheme(&self) -> u8 {
        self.wire_scheme
    }
    pub const fn rect(&self) -> PartialRect {
        self.rect
    }
    pub const fn alignment(&self) -> u16 {
        self.alignment
    }
    pub const fn wire_layout(&self) -> PartialWireLayout {
        self.wire_layout
    }
    pub const fn expected_wire_bytes(&self) -> u32 {
        self.expected_wire_bytes
    }
    pub const fn requires_old_and_new_planes(&self) -> bool {
        self.requires_old_and_new_planes
    }
    pub const fn supports_rectangle(&self) -> bool {
        self.supports_rectangle
    }
    pub const fn hold_spec(&self) -> Option<HoldCodeSpec> {
        self.hold_spec
    }
}

/// Exact metadata for one config-declared drive mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfiguredDriveMode {
    mode_index: u8,
    color_scheme: u8,
    passes: u8,
    fast_stream_requirement: FastStreamRequirement,
    rectangle_alignment: u8,
    linear_layout: bool,
    hold_code_mask: Option<u8>,
    held_k_code: Option<u8>,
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
    /// Exact raw `hold_code_mask` byte from the v1 drive-mode extension, preserving
    /// absent fields (`None`) and sentinel values (`Some(0)`, `Some(0xFF)`).
    pub const fn hold_code_mask(&self) -> Option<u8> {
        self.hold_code_mask
    }
    /// Exact raw `held_k_code` byte from the v1 drive-mode extension, preserving
    /// absent fields (`None`) and the `0xFF` (`OD_DRIVE_MODE_HELD_K_NONE`) sentinel.
    pub const fn held_k_code(&self) -> Option<u8> {
        self.held_k_code
    }
    /// Returns validated single-pass hold-code substitution parameters when this mode
    /// is a proven single-pass, linear-layout, non-differential multi-bit mode with a
    /// valid hold mask (no out-of-range bits above the scheme's max code).
    pub const fn single_pass_hold_spec(&self) -> Option<HoldCodeSpec> {
        if self.passes != 1 || self.requires_old_and_new_planes() || !self.linear_layout {
            return None;
        }
        let Some(mask) = self.hold_code_mask else {
            return None;
        };
        if mask == 0 || mask == u8::MAX {
            return None;
        }
        let Some(max_code) = hold_scheme_max_code(self.color_scheme) else {
            return None;
        };
        if ((mask as u32) >> ((max_code as u32) + 1)) != 0 {
            return None;
        }
        let hold_code = mask.trailing_zeros() as u8;
        if hold_code > max_code {
            return None;
        }
        let held_k_code = match self.held_k_code {
            None => None,
            Some(k) if k == wire::OD_DRIVE_MODE_HELD_K_NONE as u8 => None,
            Some(k) if k <= max_code => Some(k),
            Some(_) => return None,
        };
        Some(HoldCodeSpec {
            hold_code: PanelCode::from_raw(hold_code),
            held_k_code: match held_k_code {
                Some(k) => Some(PanelCode::from_raw(k)),
                None => None,
            },
        })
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

    /// Validates a partial update for `frame_wire_scheme` and `rect` against this mode's
    /// color scheme, rectangle support, declared alignment, wire density, and hold-code spec.
    pub const fn validate_partial_for_scheme(
        &self,
        frame_wire_scheme: u8,
        rect: PartialRect,
    ) -> Result<ValidatedConfiguredPartial, DriveModeError> {
        ValidatedConfiguredPartial::validate_mode_contract(
            self.mode_index,
            self.color_scheme,
            frame_wire_scheme,
            self.width,
            self.height,
            rect,
            self.supports_rectangle(),
            matches!(self.rectangle_support, RectangleModeSupport::FullFrameOnly),
            self.rectangle_alignment,
            self.requires_old_and_new_planes(),
            self.single_pass_hold_spec(),
        )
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
            result.supports_hold_code |= matches!(
                extension.hold_code_mask,
                Some(mask) if mask != 0 && mask != u8::MAX
            );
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

/// Returns the maximum valid panel code for proven single-plane multi-bit schemes
/// supported by single-pass hold-code raster encoding (`od_imaging::hold`).
const fn hold_scheme_max_code(color_scheme: u8) -> Option<u8> {
    match color_scheme as u32 {
        x if x == wire::ColorScheme::Bwry as u32 => Some(3),
        x if x == wire::ColorScheme::Bwgbry as u32
            || x == wire::ColorScheme::Gray16 as u32
            || x == wire::ColorScheme::SevenColor as u32 =>
        {
            Some(15)
        }
        _ => None,
    }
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
            linear_layout: true,
            hold_code_mask: None,
            held_k_code: None,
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

    /// Prove that [`ConfiguredDriveMode::single_pass_hold_spec`] rejects multi-pass,
    /// differential two-plane, 1-bpp Mono, absent/sentinel `hold_code_mask` (`None`/`0`/`0xFF`),
    /// and out-of-range `hold_code`/`held_k_code`, while preserving valid single-pass specs
    /// and mapping `OD_DRIVE_MODE_HELD_K_NONE` (`0xFF`) to `None`.
    #[kani::proof]
    fn prove_single_pass_hold_spec_validation() {
        let passes: u8 = kani::any();
        kani::assume(passes <= 3);
        let color_scheme: u8 = kani::any();
        kani::assume(color_scheme <= 11);
        let has_mask: bool = kani::any();
        let mask_val: u8 = kani::any();
        let hold_code_mask = has_mask.then_some(mask_val);
        let has_held_k: bool = kani::any();
        let held_k_val: u8 = kani::any();
        let held_k_code = has_held_k.then_some(held_k_val);
        let fast_diff: bool = kani::any();
        let linear_layout: bool = kani::any();

        let mode = ConfiguredDriveMode {
            mode_index: 1,
            color_scheme,
            passes,
            fast_stream_requirement: if fast_diff {
                FastStreamRequirement::OldAndNewPlanes
            } else {
                FastStreamRequirement::NotFast
            },
            rectangle_alignment: 8,
            linear_layout,
            hold_code_mask,
            held_k_code,
            sequence_has_window: false,
            image_count: 1,
            rectangle_support: RectangleModeSupport::Supported,
            width: 64,
            height: 64,
            temp_min_c: 0,
            temp_max_c: 50,
            temp_policy: 0,
        };

        let spec = mode.single_pass_hold_spec();
        if passes != 1
            || fast_diff
            || !linear_layout
            || hold_scheme_max_code(color_scheme).is_none()
        {
            assert!(spec.is_none());
        }
        if matches!(hold_code_mask, None | Some(0) | Some(0xFF)) {
            assert!(spec.is_none());
        }
        if let Some(s) = spec {
            assert!(passes == 1);
            assert!(!fast_diff);
            assert!(linear_layout);
            assert!(s.held_k_code != Some(PanelCode::from_raw(0xFF)));
            let Some(max_code) = hold_scheme_max_code(color_scheme) else {
                panic!("valid spec must have a single-plane multi-bit color scheme");
            };
            assert!(s.hold_code.raw() <= max_code);
            if let Some(mask) = hold_code_mask {
                assert!((u32::from(mask) >> (u32::from(max_code) + 1)) == 0);
            }
            if let Some(k) = s.held_k_code {
                assert!(k.raw() <= max_code);
            }
        }
        kani::cover!(spec.is_none());
        kani::cover!(spec.is_some() && spec.unwrap().held_k_code.is_none());
        kani::cover!(spec.is_some() && spec.unwrap().held_k_code.is_some());
    }
}
