//! Allocation-free resolution of a display mode's color and calibration profile.

use od_proto::{
    config::{ConfigError, FlexEnvelope},
    generated::tlv_schema::{DisplayCalibration, DisplayConfigRef, DisplayMode, DisplayPanel},
};

use crate::scheme::{palette_panel_code, GRAY4_DEFAULT_CODE_MAP};
use crate::{resolve_layout, ColorScheme, FrameLayout, FrameLayoutError};
use od_proto::generated::wire_constants as wire;

// Values follow DisplayMode.color_scheme in the pinned upstream structs header.
const COLOR_SCHEME_INHERIT: u8 = 0xff;
const MAX_MODE_PASSES: u8 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorProfileError {
    Config(ConfigError),
    MissingDisplay,
    DuplicateDisplay,
    MissingMode,
    DuplicateMode,
    UnsupportedScheme(u8),
    MissingCalibration,
    DuplicateCalibration,
    DuplicatePanel,
    InvalidCalibration,
    InvalidPanelCodeMap,
    InvalidPassCount,
    Layout(FrameLayoutError),
}

/// Validate and decode the per-pass bit width (`code_bits`) for a multi-pass
/// `DisplayCalibration` (`0xB0`) record.
///
/// Single source of truth shared by [`ColorProfile::resolve`] and host-side
/// multi-pass frame packers.
pub fn multipass_code_bits(
    wire_scheme: u8,
    frame_scheme: ColorScheme,
    passes: u8,
    cal_flags: u8,
) -> Result<u8, ColorProfileError> {
    if passes <= 1 || passes > MAX_MODE_PASSES {
        return Err(ColorProfileError::InvalidPassCount);
    }
    if cal_flags
        & !(wire::OD_DRIVE_CAL_FLAG_MEASURED as u8
            | wire::OD_DRIVE_CAL_FLAG_CODES_3BIT as u8
            | wire::OD_DRIVE_CAL_FLAG_CODES_4BIT as u8
            | wire::OD_DRIVE_CAL_FLAG_ABS_WHITE as u8)
        != 0
    {
        return Err(ColorProfileError::InvalidCalibration);
    }
    let three_bit = cal_flags & wire::OD_DRIVE_CAL_FLAG_CODES_3BIT as u8 != 0;
    let four_bit = cal_flags & wire::OD_DRIVE_CAL_FLAG_CODES_4BIT as u8 != 0;
    if three_bit && four_bit {
        return Err(ColorProfileError::InvalidCalibration);
    }
    let code_bits = if four_bit {
        4
    } else if three_bit {
        3
    } else {
        2
    };
    let is_bwry16 =
        wire::ColorScheme::from_wire(u32::from(wire_scheme)) == Some(wire::ColorScheme::Bwry16);
    let valid_multipass = (is_bwry16 && frame_scheme == ColorScheme::Bwry2Bpp && code_bits == 2)
        || (frame_scheme == ColorScheme::Spectra6Nibble && code_bits == 3);
    if !valid_multipass || passes > 16 / code_bits {
        return Err(ColorProfileError::InvalidCalibration);
    }
    Ok(code_bits)
}

/// Extract one pass's already-panel-mapped ink code from a packed `0xB0` entry.
///
/// Returns `None` when `pass >= passes`, `code_bits` is unsupported, or bit 15
/// is set on a 3-bit packed code (reserved by the wire format).
pub const fn unpack_pass_code(codes: u16, code_bits: u8, passes: u8, pass: u8) -> Option<u8> {
    if pass >= passes || code_bits == 0 || code_bits > 8 {
        return None;
    }
    if code_bits == 3 && codes & (1 << 15) != 0 {
        return None;
    }
    let shift = (code_bits as u32) * (pass as u32);
    if shift >= 16 {
        return None;
    }
    let mask = (1u16 << code_bits) - 1;
    Some(((codes >> shift) & mask) as u8)
}

/// A borrowed, resolved color profile for one configured display mode.
///
/// The profile stores no palette copy. Calibration records remain borrowed from
/// the parsed configuration, keeping the representation bounded and zero-copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorProfile<'a> {
    instance_number: u8,
    mode_index: u8,
    wire_scheme: u8,
    frame_scheme: ColorScheme,
    frame_layout: FrameLayout,
    width: u16,
    height: u16,
    passes: u8,
    calibration: Option<CalibrationPalette<'a>>,
    panel_code_map: Option<[u8; 4]>,
}

/// Borrowed calibration entries selected by display instance and mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CalibrationPalette<'a> {
    record: DisplayCalibration<'a>,
    entries: u8,
    code_bits: u8,
    passes: u8,
    measured: bool,
    absolute_white_lab_x100: Option<[i16; 3]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CalibrationEntry {
    /// Already panel-mapped code word, packed least-significant pass first.
    pub codes: u16,
    /// CIELAB D50 values in hundredths, signed as specified by the wire format.
    pub lab_x100: [i16; 3],
}

impl<'a> ColorProfile<'a> {
    /// Resolve a display and mode from a validated Flex configuration.
    pub fn from_flex(
        envelope: &FlexEnvelope<'a>,
        instance_number: u8,
        mode_index: u8,
    ) -> Result<Self, ColorProfileError> {
        let display = find_display(envelope, instance_number)?;
        let mode = find_mode(envelope, instance_number, mode_index)?;
        if mode.passes() == 0 || mode.passes() > MAX_MODE_PASSES {
            return Err(ColorProfileError::InvalidPassCount);
        }

        let (wire_scheme, frame_scheme, required_code_bits) = resolve_schemes(display, mode)?;
        let panel_code_map =
            resolve_panel_code_map(envelope, display, instance_number, frame_scheme)?;
        let calibration = resolve_calibration(
            envelope,
            instance_number,
            mode_index,
            wire_scheme,
            frame_scheme,
            mode.passes(),
            required_code_bits,
        )?;

        let frame_layout = FrameLayout {
            frame_split: display.frame_split(),
            frame_scan: display.frame_scan(),
            part_width: display.part_width(),
            part_stride: display.part_stride(),
            plane_invert: display.plane_invert(),
            pixel_pack: display.pixel_pack(),
            row_order: display.row_order(),
            reserved: *display.reserved(),
        };
        resolve_layout(
            frame_layout,
            frame_scheme.bits(),
            usize::from(display.pixel_width()),
            usize::from(display.pixel_height()),
            frame_scheme.planes(),
        )
        .map_err(ColorProfileError::Layout)?;

        // A resolved profile always exposes final panel codes. Multi-plane
        // schemes combine their plane bits into that code before returning it.
        Ok(Self {
            instance_number,
            mode_index,
            wire_scheme,
            frame_scheme,
            frame_layout,
            width: display.pixel_width(),
            height: display.pixel_height(),
            passes: mode.passes(),
            calibration,
            panel_code_map,
        })
    }

    pub const fn instance_number(self) -> u8 {
        self.instance_number
    }

    pub const fn mode_index(self) -> u8 {
        self.mode_index
    }

    /// Configured scheme for the mode. May be 10 (BWRY16), which is not a
    /// DisplayConfig scheme and therefore has no `ColorScheme` representation.
    pub const fn wire_scheme(self) -> u8 {
        self.wire_scheme
    }

    /// Scheme used to pack each frame/pass for this mode.
    pub const fn frame_scheme(self) -> ColorScheme {
        self.frame_scheme
    }

    pub const fn frame_layout(self) -> FrameLayout {
        self.frame_layout
    }

    pub const fn width(self) -> u16 {
        self.width
    }

    pub const fn height(self) -> u16 {
        self.height
    }

    pub const fn passes(self) -> u8 {
        self.passes
    }

    pub const fn palette(self) -> Option<CalibrationPalette<'a>> {
        self.calibration
    }

    pub const fn palette_len(self) -> u8 {
        match self.calibration {
            Some(palette) => palette.entries,
            None if matches!(
                self.frame_scheme,
                ColorScheme::BwrDualPlane | ColorScheme::BwyDualPlane
            ) =>
            {
                3
            }
            None => self.frame_scheme.palette_len(),
        }
    }

    pub const fn uses_raw_panel_codes(self) -> bool {
        true
    }

    pub fn white_panel_code(self) -> u8 {
        if self.wire_scheme == wire::ColorScheme::Bwry16 as u8 {
            return self.panel_code_map.map_or(1, |map| map[1]);
        }
        if matches!(self.calibration, Some(palette) if palette.code_bits == 3) {
            return 1;
        }
        self.pixel_code(self.frame_scheme.white_index(), 0)
            .unwrap_or(self.frame_scheme.white_index())
    }

    pub(crate) fn padding_code(self, pass: u8, plane: usize) -> Option<u8> {
        if pass >= self.passes {
            return None;
        }
        let code = if self.wire_scheme == wire::ColorScheme::Bwry16 as u8 {
            self.panel_code_map.map_or(1, |map| map[1])
        } else if matches!(self.calibration, Some(palette) if palette.code_bits == 3) {
            1
        } else {
            self.pixel_code(self.frame_scheme.white_index(), pass)?
        };
        if self.frame_scheme.planes() > 1 {
            Some((code >> plane) & 1)
        } else {
            Some(code)
        }
    }

    /// Map a logical palette index to the per-pixel panel code for one frame pass.
    pub fn pixel_code(self, palette_index: u8, pass: u8) -> Option<u8> {
        if pass >= self.passes || palette_index >= self.palette_len() {
            return None;
        }
        match self.calibration {
            Some(palette) => palette.code_for_pass(palette_index, pass),
            None => match self.panel_code_map {
                Some(map) if palette_index < 4 => Some(map[usize::from(palette_index)]),
                Some(_) => None,
                None => palette_panel_code(self.frame_scheme, palette_index),
            },
        }
    }
}

fn find_display<'a>(
    envelope: &FlexEnvelope<'a>,
    instance_number: u8,
) -> Result<DisplayConfigRef<'a>, ColorProfileError> {
    let mut display = None;
    for item in envelope.tlvs().iter_of::<DisplayConfigRef<'_>>() {
        let (_, candidate) = item.map_err(ColorProfileError::Config)?;
        if candidate.instance_number() == instance_number && display.replace(candidate).is_some() {
            return Err(ColorProfileError::DuplicateDisplay);
        }
    }
    display.ok_or(ColorProfileError::MissingDisplay)
}

fn find_mode<'a>(
    envelope: &FlexEnvelope<'a>,
    instance_number: u8,
    mode_index: u8,
) -> Result<DisplayMode<'a>, ColorProfileError> {
    let mut selected_mode = None;
    for item in envelope.tlvs().iter_of::<DisplayMode<'_>>() {
        let (_, candidate) = item.map_err(ColorProfileError::Config)?;
        if candidate.instance_number() == instance_number
            && candidate.mode_index() == mode_index
            && selected_mode.replace(candidate).is_some()
        {
            return Err(ColorProfileError::DuplicateMode);
        }
    }
    selected_mode.ok_or(ColorProfileError::MissingMode)
}

fn resolve_schemes(
    display: DisplayConfigRef<'_>,
    mode: DisplayMode<'_>,
) -> Result<(u8, ColorScheme, Option<u8>), ColorProfileError> {
    // The Python encoder still normalizes scheme 8 for legacy stored configs.
    // This resolver handles current Unified profiles, whose DisplayConfig must reject it.
    let panel_scheme = ColorScheme::from_display_config(display.color_scheme())
        .ok_or(ColorProfileError::UnsupportedScheme(display.color_scheme()))?;
    let wire_scheme = if mode.color_scheme() == COLOR_SCHEME_INHERIT {
        display.color_scheme()
    } else {
        mode.color_scheme()
    };
    let is_bwry16 =
        wire::ColorScheme::from_wire(u32::from(wire_scheme)) == Some(wire::ColorScheme::Bwry16);

    // BWRY16 only describes a multi-pass mode. The Python reference routes
    // one-pass modes through ordinary ColorScheme resolution, where 10 is
    // intentionally unsupported.
    if is_bwry16 && mode.passes() == 1 {
        return Err(ColorProfileError::UnsupportedScheme(wire_scheme));
    }

    // BWRY16 is mode-only. Its pass images use the panel's BWRY packing;
    // the 16-entry palette and per-pass panel codes come from 0xB0.
    if is_bwry16 {
        if panel_scheme != ColorScheme::Bwry2Bpp {
            return Err(ColorProfileError::UnsupportedScheme(wire_scheme));
        }
        return Ok((wire_scheme, panel_scheme, Some(2)));
    }
    let frame_scheme = ColorScheme::from_display_config(wire_scheme)
        .ok_or(ColorProfileError::UnsupportedScheme(wire_scheme))?;
    Ok((wire_scheme, frame_scheme, None))
}

fn resolve_panel_code_map(
    envelope: &FlexEnvelope<'_>,
    display: DisplayConfigRef<'_>,
    instance_number: u8,
    frame_scheme: ColorScheme,
) -> Result<Option<[u8; 4]>, ColorProfileError> {
    let mut panel = None;
    for item in envelope.tlvs().iter_of::<DisplayPanel<'_>>() {
        let (_, candidate) = item.map_err(ColorProfileError::Config)?;
        if candidate.instance_number() == instance_number && panel.replace(candidate).is_some() {
            return Err(ColorProfileError::DuplicatePanel);
        }
    }
    let panel_code_map = match frame_scheme {
        ColorScheme::Bwry2Bpp => panel.map(|panel| *panel.code_map()),
        ColorScheme::Gray4Bpp2 => match panel {
            Some(panel) if panel.panel_flags() & wire::OD_PANEL_FLAG_GRAY4_MAP as u8 != 0 => {
                Some(*panel.code_map())
            }
            _ if matches!(
                wire::PanelIC::from_wire(u32::from(display.panel_ic_type())),
                Some(wire::PanelIC::Ep426800x4804gray | wire::PanelIC::Ep368792x5284gray)
            ) =>
            {
                Some([3, 2, 1, 0])
            }
            _ => Some(GRAY4_DEFAULT_CODE_MAP),
        },
        _ => None,
    };
    if panel_code_map.is_some_and(|map| !is_code_map_permutation(map)) {
        return Err(ColorProfileError::InvalidPanelCodeMap);
    }
    Ok(panel_code_map)
}

fn resolve_calibration<'a>(
    envelope: &FlexEnvelope<'a>,
    instance_number: u8,
    mode_index: u8,
    wire_scheme: u8,
    frame_scheme: ColorScheme,
    passes: u8,
    required_code_bits: Option<u8>,
) -> Result<Option<CalibrationPalette<'a>>, ColorProfileError> {
    let mut calibration = None;
    for item in envelope.tlvs().iter_of::<DisplayCalibration<'_>>() {
        let (_, candidate) = item.map_err(ColorProfileError::Config)?;
        if candidate.instance_number() == instance_number
            && candidate.mode_index() == mode_index
            && calibration.replace(candidate).is_some()
        {
            return Err(ColorProfileError::DuplicateCalibration);
        }
    }

    let Some(record) = calibration else {
        if required_code_bits.is_some() || passes > 1 {
            return Err(ColorProfileError::MissingCalibration);
        }
        return Ok(None);
    };

    let flags = record.cal_flags();
    let known_flags = wire::OD_DRIVE_CAL_FLAG_MEASURED as u8
        | wire::OD_DRIVE_CAL_FLAG_CODES_3BIT as u8
        | wire::OD_DRIVE_CAL_FLAG_CODES_4BIT as u8
        | wire::OD_DRIVE_CAL_FLAG_ABS_WHITE as u8;
    if flags & !known_flags != 0 {
        return Err(ColorProfileError::InvalidCalibration);
    }

    let three_bit = flags & wire::OD_DRIVE_CAL_FLAG_CODES_3BIT as u8 != 0;
    let four_bit = flags & wire::OD_DRIVE_CAL_FLAG_CODES_4BIT as u8 != 0;
    if three_bit && four_bit {
        return if passes > 1 {
            Err(ColorProfileError::InvalidCalibration)
        } else {
            Ok(None)
        };
    }

    let code_bits = if passes > 1 {
        multipass_code_bits(wire_scheme, frame_scheme, passes, flags)?
    } else if four_bit {
        4
    } else if three_bit {
        3
    } else {
        2
    };

    let absolute_white_lab_x100 = record.absolute_white_lab_x100();
    if flags & wire::OD_DRIVE_CAL_FLAG_ABS_WHITE as u8 != 0 && absolute_white_lab_x100.is_none() {
        return Err(ColorProfileError::InvalidCalibration);
    }

    let palette = CalibrationPalette {
        record,
        entries: record.entry_count(),
        code_bits,
        passes,
        measured: flags & wire::OD_DRIVE_CAL_FLAG_MEASURED as u8 != 0,
        absolute_white_lab_x100,
    };

    if passes > 1 && code_bits == 3 {
        validate_three_bit_reserved_bits(record)?;
    }

    if passes > 1 {
        Ok(Some(palette))
    } else {
        Ok(single_pass_palette_matches(frame_scheme, palette).then_some(palette))
    }
}

fn validate_three_bit_reserved_bits(
    record: DisplayCalibration<'_>,
) -> Result<(), ColorProfileError> {
    for index in 0..record.entry_count() {
        let entry = record
            .entry(index)
            .ok_or(ColorProfileError::InvalidCalibration)?;
        if entry.codes & (1 << 15) != 0 {
            return Err(ColorProfileError::InvalidCalibration);
        }
    }
    Ok(())
}

fn is_code_map_permutation(map: [u8; 4]) -> bool {
    map.iter().all(|code| *code <= 3)
        && (0..4).all(|code| map.iter().filter(|mapped| **mapped == code).count() == 1)
}

fn single_pass_palette_matches(scheme: ColorScheme, palette: CalibrationPalette<'_>) -> bool {
    // Match py-opendisplay's single_pass_palette: 0xB0 only replaces the native
    // MONO or GRAY16 palette when each entry's sole code is its palette index.
    let (expected_entries, expected_code_bits) = match scheme {
        ColorScheme::Mono1Bpp => (2, 2),
        ColorScheme::Gray16Bpp4 => (16, 4),
        _ => return false,
    };
    if palette.len() != expected_entries || palette.code_bits() != expected_code_bits {
        return false;
    }
    (0..expected_entries).all(|index| palette.code_for_pass(index, 0) == Some(index))
}

impl CalibrationPalette<'_> {
    pub const fn len(self) -> u8 {
        self.entries
    }

    pub const fn is_empty(self) -> bool {
        self.entries == 0
    }

    pub const fn code_bits(self) -> u8 {
        self.code_bits
    }

    pub const fn passes(self) -> u8 {
        self.passes
    }

    pub const fn is_measured(self) -> bool {
        self.measured
    }

    pub const fn absolute_white_lab_x100(self) -> Option<[i16; 3]> {
        self.absolute_white_lab_x100
    }

    pub fn entry(self, index: u8) -> Option<CalibrationEntry> {
        if index >= self.entries {
            return None;
        }
        let entry = self.record.entry(index)?;
        // Three-bit codes use bits 0..14 for up to five passes; bit 15 is
        // reserved by the wire format and must be zero.
        if self.code_bits == 3 && entry.codes & (1 << 15) != 0 {
            return None;
        }
        Some(CalibrationEntry {
            codes: entry.codes,
            lab_x100: entry.lab_x100,
        })
    }

    /// Get this palette color's already panel-mapped code for one output pass.
    pub fn code_for_pass(self, index: u8, pass: u8) -> Option<u8> {
        let entry = self.entry(index)?;
        unpack_pass_code(entry.codes, self.code_bits, self.passes, pass)
    }
}

#[cfg(test)]
mod tests;
