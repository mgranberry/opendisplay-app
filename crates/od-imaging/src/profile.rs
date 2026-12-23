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
        let mut display = None;
        for item in envelope.tlvs().iter_of::<DisplayConfigRef<'_>>() {
            let (_, candidate) = item.map_err(ColorProfileError::Config)?;
            if candidate.instance_number() == instance_number
                && display.replace(candidate).is_some()
            {
                return Err(ColorProfileError::DuplicateDisplay);
            }
        }
        let display = display.ok_or(ColorProfileError::MissingDisplay)?;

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
        let mode = selected_mode.ok_or(ColorProfileError::MissingMode)?;
        if mode.passes() == 0 || mode.passes() > MAX_MODE_PASSES {
            return Err(ColorProfileError::InvalidPassCount);
        }
        // The Python encoder still normalizes scheme 8 for legacy stored configs.
        // This resolver handles current Unified profiles, whose DisplayConfig must reject it.
        let panel_scheme = ColorScheme::from_display_config(display.color_scheme())
            .ok_or(ColorProfileError::UnsupportedScheme(display.color_scheme()))?;
        let wire_scheme = if mode.color_scheme() == COLOR_SCHEME_INHERIT {
            display.color_scheme()
        } else {
            mode.color_scheme()
        };
        let wire_scheme_type = wire::ColorScheme::from_wire(u32::from(wire_scheme));
        let is_bwry16 = wire_scheme_type == Some(wire::ColorScheme::Bwry16);

        // BWRY16 only describes a multi-pass mode. The Python reference routes
        // one-pass modes through ordinary ColorScheme resolution, where 10 is
        // intentionally unsupported.
        if is_bwry16 && mode.passes() == 1 {
            return Err(ColorProfileError::UnsupportedScheme(wire_scheme));
        }

        // BWRY16 is mode-only. Its pass images use the panel's BWRY packing;
        // the 16-entry palette and per-pass panel codes come from 0xB0.
        let (frame_scheme, required_code_bits) = if is_bwry16 {
            if panel_scheme != ColorScheme::Bwry2Bpp {
                return Err(ColorProfileError::UnsupportedScheme(wire_scheme));
            }
            (panel_scheme, Some(2))
        } else {
            (
                ColorScheme::from_display_config(wire_scheme)
                    .ok_or(ColorProfileError::UnsupportedScheme(wire_scheme))?,
                None,
            )
        };

        let mut panel = None;
        for item in envelope.tlvs().iter_of::<DisplayPanel<'_>>() {
            let (_, candidate) = item.map_err(ColorProfileError::Config)?;
            if candidate.instance_number() == instance_number && panel.replace(candidate).is_some()
            {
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

        let calibration = match calibration {
            Some(record) => {
                let flags = record.cal_flags();
                if flags
                    & !(wire::OD_DRIVE_CAL_FLAG_MEASURED as u8
                        | wire::OD_DRIVE_CAL_FLAG_CODES_3BIT as u8
                        | wire::OD_DRIVE_CAL_FLAG_CODES_4BIT as u8
                        | wire::OD_DRIVE_CAL_FLAG_ABS_WHITE as u8)
                    != 0
                {
                    return Err(ColorProfileError::InvalidCalibration);
                }
                let three_bit = flags & wire::OD_DRIVE_CAL_FLAG_CODES_3BIT as u8 != 0;
                let four_bit = flags & wire::OD_DRIVE_CAL_FLAG_CODES_4BIT as u8 != 0;
                if three_bit && four_bit {
                    if mode.passes() > 1 {
                        return Err(ColorProfileError::InvalidCalibration);
                    }
                    None
                } else {
                    let code_bits = if mode.passes() > 1 {
                        multipass_code_bits(wire_scheme, frame_scheme, mode.passes(), flags)?
                    } else if four_bit {
                        4
                    } else if three_bit {
                        3
                    } else {
                        2
                    };
                    let absolute_white_lab_x100 = record.absolute_white_lab_x100();
                    if flags & wire::OD_DRIVE_CAL_FLAG_ABS_WHITE as u8 != 0
                        && absolute_white_lab_x100.is_none()
                    {
                        return Err(ColorProfileError::InvalidCalibration);
                    }
                    let palette = CalibrationPalette {
                        record,
                        entries: record.entry_count(),
                        code_bits,
                        passes: mode.passes(),
                        measured: flags & wire::OD_DRIVE_CAL_FLAG_MEASURED as u8 != 0,
                        absolute_white_lab_x100,
                    };
                    if mode.passes() > 1 && code_bits == 3 {
                        for index in 0..record.entry_count() {
                            let entry = record
                                .entry(index)
                                .ok_or(ColorProfileError::InvalidCalibration)?;
                            if entry.codes & (1 << 15) != 0 {
                                return Err(ColorProfileError::InvalidCalibration);
                            }
                        }
                    }
                    if mode.passes() > 1 {
                        Some(palette)
                    } else {
                        single_pass_palette_matches(frame_scheme, palette).then_some(palette)
                    }
                }
            }
            None if required_code_bits.is_some() || mode.passes() > 1 => {
                return Err(ColorProfileError::MissingCalibration)
            }
            None => None,
        };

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
mod tests {
    use super::*;
    use crate::Framebuffer;
    use embedded_graphics_core::{
        pixelcolor::{Gray2, IntoStorage},
        prelude::{DrawTarget, Point},
        Pixel,
    };
    use od_proto::{
        config::{FlexBuilder, FlexEnvelope},
        generated::tlv_schema::{DisplayConfig, DisplayMode, DisplayPanel},
    };

    struct TwoEntrySource;

    struct FixedIndexSource(u8);

    fn render_generic_fixture<T>(target: &mut T) -> Result<(), T::Error>
    where
        T: DrawTarget<Color = Gray2>,
    {
        target.draw_iter([
            Pixel(Point::new(0, 0), Gray2::new(1)),
            Pixel(Point::new(1, 0), Gray2::new(2)),
        ])
    }

    impl crate::ScanlineSource for FixedIndexSource {
        type Error = core::convert::Infallible;

        fn render_block(
            &mut self,
            _plan: &crate::ScanlinePlan,
            _request: crate::ScanlineRequest,
            pixels: &mut [u8],
        ) -> Result<(), Self::Error> {
            pixels.fill(self.0);
            Ok(())
        }
    }

    impl crate::ScanlineSource for TwoEntrySource {
        type Error = core::convert::Infallible;

        fn render_block(
            &mut self,
            plan: &crate::ScanlinePlan,
            request: crate::ScanlineRequest,
            pixels: &mut [u8],
        ) -> Result<(), Self::Error> {
            for (cell, pixel) in pixels.iter_mut().enumerate() {
                *pixel = request
                    .source_cell(plan, cell)
                    .filter(|source| source.inside_panel)
                    .map_or(0, |source| source.x as u8);
            }
            Ok(())
        }
    }

    #[test]
    fn resolves_seven_color_mode_without_allocating_palette_storage() {
        let mut display = DisplayConfig::zeroed();
        display.set_instance_number(3);
        display.set_pixel_width(2);
        display.set_pixel_height(1);
        display.set_color_scheme(7);

        let mut mode_bytes = [0; DisplayMode::HEAD_LEN];
        mode_bytes[0] = 3;
        mode_bytes[1] = 4;
        mode_bytes[14] = COLOR_SCHEME_INHERIT;
        mode_bytes[15] = 1;
        let mode = DisplayMode::decode(&mode_bytes).unwrap();

        let mut wire = [0; 160];
        let mut builder = FlexBuilder::new(&mut wire).unwrap();
        builder.push(&display).unwrap();
        builder.push(&mode).unwrap();
        let bytes = builder.finish().unwrap();
        let envelope = FlexEnvelope::parse_validated(bytes).unwrap();

        let profile = ColorProfile::from_flex(&envelope, 3, 4).unwrap();
        assert_eq!(profile.frame_scheme(), ColorScheme::SevenColor);
        assert_eq!(profile.wire_scheme(), 7);
        assert_eq!(profile.palette(), None);
        assert_eq!(profile.pixel_code(6, 0), Some(6));
        assert_eq!(profile.pixel_code(7, 0), None);
    }

    #[test]
    fn uncalibrated_spectra_profile_exposes_panel_codes() {
        let mut display = DisplayConfig::zeroed();
        display.set_pixel_width(1);
        display.set_pixel_height(1);
        display.set_color_scheme(4);
        let mut mode_bytes = [0; DisplayMode::HEAD_LEN];
        mode_bytes[1] = 1;
        mode_bytes[14] = COLOR_SCHEME_INHERIT;
        mode_bytes[15] = 1;
        let mode = DisplayMode::decode(&mode_bytes).unwrap();
        let mut wire = [0; 160];
        let mut builder = FlexBuilder::new(&mut wire).unwrap();
        builder.push(&display).unwrap();
        builder.push(&mode).unwrap();
        let bytes = builder.finish().unwrap();
        let envelope = FlexEnvelope::parse_validated(bytes).unwrap();
        let profile = ColorProfile::from_flex(&envelope, 0, 1).unwrap();
        assert_eq!(profile.pixel_code(4, 0), Some(5));
        assert_eq!(profile.pixel_code(5, 0), Some(6));
        assert_eq!(profile.pixel_code(6, 0), None);

        let mut framebuffer_bytes = [0];
        let mut framebuffer =
            Framebuffer::new_for_profile(&mut framebuffer_bytes, profile).unwrap();
        assert_eq!(
            framebuffer
                .draw_profile_target(profile, 0, |_| 6)
                .unwrap()
                .draw_iter([Pixel(Point::new(0, 0), Gray2::new(0))]),
            Err(crate::FramebufferError::InvalidPaletteIndex {
                index: 6,
                scheme: ColorScheme::Spectra6Nibble
            })
        );
        assert_eq!(framebuffer.as_bytes(), &[0]);
        framebuffer
            .draw_profile_target(profile, 0, |_| 4)
            .unwrap()
            .draw_iter([Pixel(Point::new(0, 0), Gray2::new(0))])
            .unwrap();
        assert_eq!(framebuffer.as_bytes(), &[0x50]);

        let mut packer = crate::ScanlinePacker::new_for_profile(profile, 0).unwrap();
        let mut source = FixedIndexSource(4);
        let mut pixels = [0; 4];
        let mut output = [0];
        assert_eq!(
            packer.write_next(
                &mut source,
                crate::ScanlineShape {
                    byte_columns: 1,
                    rows: 1,
                },
                &mut pixels,
                &mut output,
            ),
            Ok(1)
        );
        assert_eq!(output, framebuffer.as_bytes());
    }

    #[test]
    fn bwr_and_bwy_profiles_expose_three_logical_colors_and_final_panel_codes() {
        for (scheme, expected_accent_code, expected_bytes) in [
            (wire::ColorScheme::Bwr as u8, 3, [0x80, 0x80]),
            (wire::ColorScheme::Bwy as u8, 2, [0x00, 0x80]),
        ] {
            let mut display = DisplayConfig::zeroed();
            display.set_pixel_width(1);
            display.set_pixel_height(1);
            display.set_color_scheme(scheme);
            let mut mode_bytes = [0; DisplayMode::HEAD_LEN];
            mode_bytes[1] = 1;
            mode_bytes[14] = COLOR_SCHEME_INHERIT;
            mode_bytes[15] = 1;
            let mode = DisplayMode::decode(&mode_bytes).unwrap();
            let mut wire_bytes = [0; 160];
            let mut builder = FlexBuilder::new(&mut wire_bytes).unwrap();
            builder.push(&display).unwrap();
            builder.push(&mode).unwrap();
            let bytes = builder.finish().unwrap();
            let envelope = FlexEnvelope::parse_validated(bytes).unwrap();
            let profile = ColorProfile::from_flex(&envelope, 0, 1).unwrap();

            assert_eq!(profile.palette_len(), 3);
            assert_eq!(profile.pixel_code(2, 0), Some(expected_accent_code));
            assert_eq!(profile.pixel_code(3, 0), None);

            let mut framebuffer_bytes = [0; 2];
            let mut framebuffer =
                Framebuffer::new_for_profile(&mut framebuffer_bytes, profile).unwrap();
            framebuffer
                .draw_profile_target(profile, 0, |_| 2)
                .unwrap()
                .draw_iter([Pixel(Point::new(0, 0), Gray2::new(0))])
                .unwrap();
            let mut packed = [0; 2];
            assert_eq!(framebuffer.pack_profile_layout(profile, &mut packed), Ok(2));
            assert_eq!(packed, expected_bytes);

            let mut packer = crate::ScanlinePacker::new_for_profile(profile, 0).unwrap();
            let mut source = FixedIndexSource(2);
            let mut pixels = [0; 8];
            let mut scanline = [0; 2];
            assert_eq!(
                packer.write_next(
                    &mut source,
                    crate::ScanlineShape {
                        byte_columns: 1,
                        rows: 1,
                    },
                    &mut pixels,
                    &mut scanline,
                ),
                Ok(2)
            );
            assert_eq!(scanline, expected_bytes);
        }
    }

    #[test]
    fn resolves_bwry16_calibration_entries_and_pass_codes() {
        let mut display = DisplayConfig::zeroed();
        display.set_instance_number(1);
        display.set_pixel_width(2);
        display.set_pixel_height(1);
        display.set_color_scheme(3);

        let mut mode_bytes = [0; DisplayMode::HEAD_LEN];
        mode_bytes[0] = 1;
        mode_bytes[1] = 2;
        mode_bytes[14] = 10;
        mode_bytes[15] = 2;
        let mode = DisplayMode::decode(&mode_bytes).unwrap();

        // Two palette records: codes are pass 0 in bits 1:0 and pass 1 in bits 3:2.
        let mut calibration_bytes = [0; DisplayCalibration::HEAD_LEN + 2 * 8 + 6];
        calibration_bytes[0] = 1;
        calibration_bytes[1] = 2;
        calibration_bytes[3] = 2;
        calibration_bytes[2] = 0x09;
        calibration_bytes[4..6].copy_from_slice(&9u16.to_le_bytes());
        calibration_bytes[6..8].copy_from_slice(&[0x10, 0x27]); // L*=100.00
        calibration_bytes[12..14].copy_from_slice(&14u16.to_le_bytes());
        calibration_bytes[14..16].copy_from_slice(&[0x20, 0x03]); // L*=8.00
        calibration_bytes[20..26].copy_from_slice(&[0x1c, 0x25, 0x38, 0xff, 0x82, 0x00]);
        let calibration = DisplayCalibration::decode(&calibration_bytes).unwrap();

        let mut wire = [0; 192];
        let mut builder = FlexBuilder::new(&mut wire).unwrap();
        builder.push(&display).unwrap();
        builder.push(&mode).unwrap();
        builder.push(&calibration).unwrap();
        let bytes = builder.finish().unwrap();
        let envelope = FlexEnvelope::parse_validated(bytes).unwrap();

        let profile = ColorProfile::from_flex(&envelope, 1, 2).unwrap();
        assert_eq!(profile.frame_scheme(), ColorScheme::Bwry2Bpp);
        assert_eq!(profile.passes(), 2);
        let palette = profile.palette().unwrap();
        assert_eq!(palette.len(), 2);
        assert_eq!(palette.code_bits(), 2);
        assert!(palette.is_measured());
        assert_eq!(palette.absolute_white_lab_x100(), Some([9500, -200, 130]));
        assert_eq!(palette.code_for_pass(0, 0), Some(1));
        assert_eq!(palette.code_for_pass(0, 1), Some(2));
        assert_eq!(palette.code_for_pass(1, 0), Some(2));
        assert_eq!(palette.code_for_pass(1, 1), Some(3));
        assert_eq!(palette.entry(0).unwrap().lab_x100, [10000, 0, 0]);
        assert_eq!(palette.code_for_pass(2, 0), None);
        assert_eq!(palette.code_for_pass(0, 2), None);

        let mut bytes = [0; 1];
        let mut framebuffer = Framebuffer::new_for_profile(&mut bytes, profile).unwrap();
        assert_eq!((framebuffer.width(), framebuffer.height()), (2, 1));
        framebuffer
            .draw_profile_target(profile, 0, |gray: Gray2| gray.into_storage())
            .unwrap()
            .draw_iter([
                Pixel(Point::new(0, 0), Gray2::new(0)),
                Pixel(Point::new(1, 0), Gray2::new(1)),
            ])
            .unwrap();
        assert_eq!(framebuffer.as_bytes(), &[0x60]);

        let mut pass_bytes = [0; 1];
        let mut pass_frame = Framebuffer::new_for_profile(&mut pass_bytes, profile).unwrap();
        let mut profile_target = pass_frame
            .draw_profile_target(profile, 1, |gray: Gray2| gray.into_storage() - 1)
            .unwrap();
        render_generic_fixture(&mut profile_target).unwrap();
        assert_eq!(pass_frame.as_bytes(), &[0xb0]);

        for (pass, expected) in [(0, 0x60), (1, 0xb0)] {
            let mut packer = crate::ScanlinePacker::new_for_profile(profile, pass).unwrap();
            let mut source = TwoEntrySource;
            let mut pixels = [0; 4];
            let mut output = [0];
            assert_eq!(
                packer.write_next(
                    &mut source,
                    crate::ScanlineShape {
                        byte_columns: 1,
                        rows: 1,
                    },
                    &mut pixels,
                    &mut output,
                ),
                Ok(1)
            );
            assert_eq!(output[0], expected);
        }
    }

    #[test]
    fn calibrated_three_bit_pass_codes_are_packed_as_panel_codes() {
        let mut display = DisplayConfig::zeroed();
        display.set_instance_number(0);
        display.set_pixel_width(6);
        display.set_pixel_height(1);
        display.set_color_scheme(4);
        display.set_frame_split(1);
        display.set_part_width(4);
        display.set_part_stride(4);

        let mut mode_bytes = [0; DisplayMode::HEAD_LEN];
        mode_bytes[0] = 0;
        mode_bytes[1] = 1;
        mode_bytes[14] = COLOR_SCHEME_INHERIT;
        mode_bytes[15] = 2;
        let mode = DisplayMode::decode(&mode_bytes).unwrap();

        let mut calibration_bytes = [0; DisplayCalibration::HEAD_LEN + 8];
        calibration_bytes[1] = 1;
        calibration_bytes[2] = 0x02;
        calibration_bytes[3] = 1;
        // Codes 4 and 7 are valid hold-previous-color slots in this 3-bit
        // palette, not reserved values.
        calibration_bytes[4..6].copy_from_slice(&((4u16 << 3) | 7).to_le_bytes());
        let calibration = DisplayCalibration::decode(&calibration_bytes).unwrap();

        let mut wire = [0; 160];
        let mut builder = FlexBuilder::new(&mut wire).unwrap();
        builder.push(&display).unwrap();
        builder.push(&mode).unwrap();
        builder.push(&calibration).unwrap();
        let bytes = builder.finish().unwrap();
        let envelope = FlexEnvelope::parse_validated(bytes).unwrap();
        let profile = ColorProfile::from_flex(&envelope, 0, 1).unwrap();
        let palette = profile.palette().unwrap();
        assert_eq!(palette.code_for_pass(0, 0), Some(7));
        assert_eq!(palette.code_for_pass(0, 1), Some(4));

        let mut bytes = [0; 4];
        let mut framebuffer = Framebuffer::new_for_profile(&mut bytes, profile).unwrap();
        assert_eq!(
            framebuffer.set_pixel(0, 0, 5),
            Err(crate::FramebufferError::ProfileDrawTargetRequired)
        );
        framebuffer
            .draw_profile_target(profile, 0, |_| 0)
            .unwrap()
            .draw_iter((0..6).map(|x| Pixel(Point::new(x, 0), Gray2::new(0))))
            .unwrap();
        let mut packed = [0; 4];
        assert_eq!(framebuffer.pack_profile_layout(profile, &mut packed), Ok(4));
        assert_eq!(packed, [0x77, 0x77, 0x77, 0x11]);

        let mut packer = crate::ScanlinePacker::new_for_profile(profile, 0).unwrap();
        let mut source = FixedIndexSource(0);
        let mut pixels = [0; 16];
        let mut output = [0; 4];
        assert_eq!(
            packer.write_next(
                &mut source,
                crate::ScanlineShape {
                    byte_columns: 2,
                    rows: 1,
                },
                &mut pixels,
                &mut output,
            ),
            Ok(4)
        );
        assert_eq!(output, packed);
    }

    #[test]
    fn bwry16_padding_uses_panel_white_code_not_palette_entry() {
        let mut display = DisplayConfig::zeroed();
        display.set_pixel_width(6);
        display.set_pixel_height(1);
        display.set_color_scheme(3);
        display.set_frame_split(1);
        display.set_part_width(4);
        display.set_part_stride(4);
        let mut mode_bytes = [0; DisplayMode::HEAD_LEN];
        mode_bytes[1] = 2;
        mode_bytes[14] = 10;
        mode_bytes[15] = 2;
        let mode = DisplayMode::decode(&mode_bytes).unwrap();
        let mut panel_bytes = [0; DisplayPanel::HEAD_LEN];
        panel_bytes[7..11].copy_from_slice(&[0, 3, 2, 1]);
        let panel = DisplayPanel::decode(&panel_bytes).unwrap();
        let mut calibration_bytes = [0; DisplayCalibration::HEAD_LEN + 8];
        calibration_bytes[1] = 2;
        calibration_bytes[3] = 1;
        calibration_bytes[4..6].copy_from_slice(&0u16.to_le_bytes());
        let calibration = DisplayCalibration::decode(&calibration_bytes).unwrap();

        let mut wire = [0; 192];
        let mut builder = FlexBuilder::new(&mut wire).unwrap();
        builder.push(&display).unwrap();
        builder.push(&mode).unwrap();
        builder.push(&panel).unwrap();
        builder.push(&calibration).unwrap();
        let bytes = builder.finish().unwrap();
        let envelope = FlexEnvelope::parse_validated(bytes).unwrap();
        let profile = ColorProfile::from_flex(&envelope, 0, 2).unwrap();

        for pass in 0..2 {
            let mut framebuffer_bytes = [0; 4];
            let mut construction_profile = profile;
            construction_profile.panel_code_map = Some([0, 1, 2, 3]);
            let mut framebuffer =
                Framebuffer::new_for_profile(&mut framebuffer_bytes, construction_profile).unwrap();
            framebuffer
                .draw_profile_target(profile, pass, |_| 0)
                .unwrap()
                .draw_iter((0..6).map(|x| Pixel(Point::new(x, 0), Gray2::new(0))))
                .unwrap();
            let mut packed = [0; 2];
            assert_eq!(framebuffer.pack_profile_layout(profile, &mut packed), Ok(2));
            assert_eq!(packed, [0x00, 0x0f]);

            let mut packer = crate::ScanlinePacker::new_for_profile(profile, pass).unwrap();
            let mut source = FixedIndexSource(0);
            let mut pixels = [0; 8];
            let mut output = [0; 2];
            assert_eq!(
                packer.write_next(
                    &mut source,
                    crate::ScanlineShape {
                        byte_columns: 2,
                        rows: 1,
                    },
                    &mut pixels,
                    &mut output,
                ),
                Ok(2)
            );
            assert_eq!(output, packed);
        }
    }

    #[test]
    fn bwry16_requires_matching_calibration_and_rejects_wrong_code_width() {
        let mut display = DisplayConfig::zeroed();
        display.set_instance_number(0);
        display.set_pixel_width(1);
        display.set_pixel_height(1);
        display.set_color_scheme(3);
        let mut mode_bytes = [0; DisplayMode::HEAD_LEN];
        mode_bytes[0] = 0;
        mode_bytes[1] = 1;
        mode_bytes[14] = 10;
        mode_bytes[15] = 2;
        let mode = DisplayMode::decode(&mode_bytes).unwrap();

        let mut wire = [0; 160];
        let mut builder = FlexBuilder::new(&mut wire).unwrap();
        builder.push(&display).unwrap();
        builder.push(&mode).unwrap();
        let bytes = builder.finish().unwrap();
        let envelope = FlexEnvelope::parse_validated(bytes).unwrap();
        assert_eq!(
            ColorProfile::from_flex(&envelope, 0, 1),
            Err(ColorProfileError::MissingCalibration)
        );

        let mut calibration_bytes = [0; DisplayCalibration::HEAD_LEN + 8];
        calibration_bytes[1] = 1;
        calibration_bytes[2] = 0x02;
        calibration_bytes[3] = 1;
        let calibration = DisplayCalibration::decode(&calibration_bytes).unwrap();
        let mut wire = [0; 192];
        let mut builder = FlexBuilder::new(&mut wire).unwrap();
        builder.push(&display).unwrap();
        builder.push(&mode).unwrap();
        builder.push(&calibration).unwrap();
        let bytes = builder.finish().unwrap();
        let envelope = FlexEnvelope::parse_validated(bytes).unwrap();
        assert_eq!(
            ColorProfile::from_flex(&envelope, 0, 1),
            Err(ColorProfileError::InvalidCalibration)
        );
    }

    #[test]
    fn rejects_reserved_calibration_flags_and_three_bit_top_code_bit() {
        let mut display = DisplayConfig::zeroed();
        display.set_pixel_width(1);
        display.set_pixel_height(1);
        display.set_color_scheme(4);
        let mut mode_bytes = [0; DisplayMode::HEAD_LEN];
        mode_bytes[1] = 1;
        mode_bytes[14] = COLOR_SCHEME_INHERIT;
        mode_bytes[15] = 2;
        let mode = DisplayMode::decode(&mode_bytes).unwrap();

        let mut reserved_flag_bytes = [0; DisplayCalibration::HEAD_LEN + 8];
        reserved_flag_bytes[1] = 1;
        reserved_flag_bytes[2] = 0x10;
        reserved_flag_bytes[3] = 1;
        let decoded_reserved = DisplayCalibration::decode(&reserved_flag_bytes).unwrap();
        assert_eq!(
            decoded_reserved.validate_reserved_bits(),
            Err(ConfigError::ReservedBits)
        );

        let flags = 0x02;
        let codes = 1u16 << 15;
        let mut calibration_bytes = [0; DisplayCalibration::HEAD_LEN + 8];
        calibration_bytes[1] = 1;
        calibration_bytes[2] = flags;
        calibration_bytes[3] = 1;
        calibration_bytes[4..6].copy_from_slice(&codes.to_le_bytes());
        let calibration = DisplayCalibration::decode(&calibration_bytes).unwrap();
        let mut wire = [0; 192];
        let mut builder = FlexBuilder::new(&mut wire).unwrap();
        builder.push(&display).unwrap();
        builder.push(&mode).unwrap();
        builder.push(&calibration).unwrap();
        let bytes = builder.finish().unwrap();
        let envelope = FlexEnvelope::parse_validated(bytes).unwrap();
        assert_eq!(
            ColorProfile::from_flex(&envelope, 0, 1),
            Err(ColorProfileError::InvalidCalibration)
        );
    }

    #[test]
    fn rejects_mode_pass_count_above_wire_limit() {
        let mut display = DisplayConfig::zeroed();
        display.set_pixel_width(1);
        display.set_pixel_height(1);
        display.set_color_scheme(0);
        let mut mode_bytes = [0; DisplayMode::HEAD_LEN];
        mode_bytes[1] = 1;
        mode_bytes[14] = COLOR_SCHEME_INHERIT;
        mode_bytes[15] = MAX_MODE_PASSES + 1;
        let mode = DisplayMode::decode(&mode_bytes).unwrap();
        let mut wire = [0; 160];
        let mut builder = FlexBuilder::new(&mut wire).unwrap();
        builder.push(&display).unwrap();
        builder.push(&mode).unwrap();
        let bytes = builder.finish().unwrap();
        let envelope = FlexEnvelope::parse_validated(bytes).unwrap();
        assert_eq!(
            ColorProfile::from_flex(&envelope, 0, 1),
            Err(ColorProfileError::InvalidPassCount)
        );
    }

    #[test]
    fn profile_applies_bwry_panel_code_map_once() {
        let mut display = DisplayConfig::zeroed();
        display.set_pixel_width(1);
        display.set_pixel_height(1);
        display.set_color_scheme(3);
        let mut mode_bytes = [0; DisplayMode::HEAD_LEN];
        mode_bytes[1] = 2;
        mode_bytes[14] = COLOR_SCHEME_INHERIT;
        mode_bytes[15] = 1;
        let mode = DisplayMode::decode(&mode_bytes).unwrap();
        let mut panel_bytes = [0; DisplayPanel::HEAD_LEN];
        panel_bytes[7..11].copy_from_slice(&[0, 2, 1, 3]);
        let panel = DisplayPanel::decode(&panel_bytes).unwrap();

        let mut wire = [0; 192];
        let mut builder = FlexBuilder::new(&mut wire).unwrap();
        builder.push(&display).unwrap();
        builder.push(&mode).unwrap();
        builder.push(&panel).unwrap();
        let bytes = builder.finish().unwrap();
        let envelope = FlexEnvelope::parse_validated(bytes).unwrap();
        let profile = ColorProfile::from_flex(&envelope, 0, 2).unwrap();
        assert_eq!(profile.pixel_code(2, 0), Some(1));

        let mut bytes = [0];
        let mut framebuffer = Framebuffer::new_for_profile(&mut bytes, profile).unwrap();
        framebuffer
            .draw_profile_target(profile, 0, |_| 2)
            .unwrap()
            .draw_iter([Pixel(Point::new(0, 0), Gray2::new(0))])
            .unwrap();
        assert_eq!(framebuffer.as_bytes(), &[0x40]);
    }

    #[test]
    fn rejects_duplicate_panel_codes_and_retired_display_scheme_under_override() {
        let mut display = DisplayConfig::zeroed();
        display.set_pixel_width(1);
        display.set_pixel_height(1);
        display.set_color_scheme(3);
        let mut mode_bytes = [0; DisplayMode::HEAD_LEN];
        mode_bytes[1] = 2;
        mode_bytes[14] = COLOR_SCHEME_INHERIT;
        mode_bytes[15] = 1;
        let mode = DisplayMode::decode(&mode_bytes).unwrap();
        let mut panel_bytes = [0; DisplayPanel::HEAD_LEN];
        panel_bytes[7..11].copy_from_slice(&[0, 0, 2, 3]);
        let panel = DisplayPanel::decode(&panel_bytes).unwrap();

        let mut wire = [0; 192];
        let mut builder = FlexBuilder::new(&mut wire).unwrap();
        builder.push(&display).unwrap();
        builder.push(&mode).unwrap();
        builder.push(&panel).unwrap();
        let bytes = builder.finish().unwrap();
        let envelope = FlexEnvelope::parse_validated(bytes).unwrap();
        assert_eq!(
            ColorProfile::from_flex(&envelope, 0, 2),
            Err(ColorProfileError::InvalidPanelCodeMap)
        );

        display.set_color_scheme(8);
        mode_bytes[14] = 4;
        let overridden_mode = DisplayMode::decode(&mode_bytes).unwrap();
        let mut wire = [0; 192];
        let mut builder = FlexBuilder::new(&mut wire).unwrap();
        builder.push(&display).unwrap();
        builder.push(&overridden_mode).unwrap();
        let bytes = builder.finish().unwrap();
        let envelope = FlexEnvelope::parse_validated(bytes).unwrap();
        assert_eq!(
            ColorProfile::from_flex(&envelope, 0, 2),
            Err(ColorProfileError::UnsupportedScheme(8))
        );
    }

    #[test]
    fn accepts_single_pass_mono_calibration_only_when_codes_match_palette() {
        let mut display = DisplayConfig::zeroed();
        display.set_pixel_width(1);
        display.set_pixel_height(1);
        display.set_color_scheme(0);
        let mut mode_bytes = [0; DisplayMode::HEAD_LEN];
        mode_bytes[1] = 1;
        mode_bytes[14] = COLOR_SCHEME_INHERIT;
        mode_bytes[15] = 1;
        let mode = DisplayMode::decode(&mode_bytes).unwrap();
        let mut calibration_bytes = [0; DisplayCalibration::HEAD_LEN + 2 * 8];
        calibration_bytes[1] = 1;
        calibration_bytes[3] = 2;
        calibration_bytes[4..6].copy_from_slice(&0u16.to_le_bytes());
        calibration_bytes[12..14].copy_from_slice(&1u16.to_le_bytes());
        let calibration = DisplayCalibration::decode(&calibration_bytes).unwrap();
        let mut wire = [0; 192];
        let mut builder = FlexBuilder::new(&mut wire).unwrap();
        builder.push(&display).unwrap();
        builder.push(&mode).unwrap();
        builder.push(&calibration).unwrap();
        let bytes = builder.finish().unwrap();
        let envelope = FlexEnvelope::parse_validated(bytes).unwrap();
        let profile = ColorProfile::from_flex(&envelope, 0, 1).unwrap();
        assert!(profile.palette().is_some());
        assert_eq!(profile.palette_len(), 2);
        assert_eq!(profile.pixel_code(0, 0), Some(0));
        assert_eq!(profile.pixel_code(1, 0), Some(1));
        assert_eq!(profile.pixel_code(2, 0), None);

        calibration_bytes[4..6].copy_from_slice(&1u16.to_le_bytes());
        calibration_bytes[12..14].copy_from_slice(&0u16.to_le_bytes());
        let reordered_calibration = DisplayCalibration::decode(&calibration_bytes).unwrap();
        let mut wire = [0; 192];
        let mut builder = FlexBuilder::new(&mut wire).unwrap();
        builder.push(&display).unwrap();
        builder.push(&mode).unwrap();
        builder.push(&reordered_calibration).unwrap();
        let bytes = builder.finish().unwrap();
        let envelope = FlexEnvelope::parse_validated(bytes).unwrap();
        let native_profile = ColorProfile::from_flex(&envelope, 0, 1).unwrap();
        assert_eq!(native_profile.palette(), None);
        assert_eq!(native_profile.pixel_code(0, 0), Some(0));
        assert_eq!(native_profile.pixel_code(1, 0), Some(1));
    }

    #[test]
    fn profile_uses_explicit_gray4_code_map_in_framebuffer_and_scanline_paths() {
        let mut display = DisplayConfig::zeroed();
        display.set_pixel_width(1);
        display.set_pixel_height(1);
        display.set_color_scheme(5);
        let mut mode_bytes = [0; DisplayMode::HEAD_LEN];
        mode_bytes[1] = 3;
        mode_bytes[14] = COLOR_SCHEME_INHERIT;
        mode_bytes[15] = 1;
        let mode = DisplayMode::decode(&mode_bytes).unwrap();
        let mut panel_bytes = [0; DisplayPanel::HEAD_LEN];
        panel_bytes[1] = 0x04;
        panel_bytes[7..11].copy_from_slice(&[2, 3, 0, 1]);
        let panel = DisplayPanel::decode(&panel_bytes).unwrap();

        let mut wire = [0; 192];
        let mut builder = FlexBuilder::new(&mut wire).unwrap();
        builder.push(&display).unwrap();
        builder.push(&mode).unwrap();
        builder.push(&panel).unwrap();
        let bytes = builder.finish().unwrap();
        let envelope = FlexEnvelope::parse_validated(bytes).unwrap();
        let profile = ColorProfile::from_flex(&envelope, 0, 3).unwrap();
        assert_eq!(profile.pixel_code(0, 0), Some(2));
        assert_eq!(profile.white_panel_code(), 1);

        let mut bytes = [0; 2];
        let mut framebuffer = Framebuffer::new_for_profile(&mut bytes, profile).unwrap();
        framebuffer
            .draw_profile_target(profile, 0, |_| 0)
            .unwrap()
            .draw_iter([Pixel(Point::new(0, 0), Gray2::new(0))])
            .unwrap();
        let mut framebuffer_bytes = [0; 2];
        assert_eq!(
            framebuffer.pack_profile_layout(profile, &mut framebuffer_bytes),
            Ok(2)
        );

        let mut packer = crate::ScanlinePacker::new_for_profile(profile, 0).unwrap();
        let mut source = TwoEntrySource;
        let mut pixels = [0; 8];
        let mut scanline_bytes = [0; 2];
        assert_eq!(
            packer.write_next(
                &mut source,
                crate::ScanlineShape {
                    byte_columns: 1,
                    rows: 1,
                },
                &mut pixels,
                &mut scanline_bytes,
            ),
            Ok(2)
        );
        assert_eq!(framebuffer_bytes, [0, 0x80]);
        assert_eq!(scanline_bytes, framebuffer_bytes);
    }

    #[test]
    fn gray4_panel_ic_fallback_uses_v2_code_map_without_panel_record() {
        let mut display = DisplayConfig::zeroed();
        display.set_pixel_width(1);
        display.set_pixel_height(1);
        display.set_color_scheme(wire::ColorScheme::Gray4 as u8);
        display.set_panel_ic_type(wire::PanelIC::Ep426800x4804gray as u16);
        let mut mode_bytes = [0; DisplayMode::HEAD_LEN];
        mode_bytes[1] = 3;
        mode_bytes[14] = COLOR_SCHEME_INHERIT;
        mode_bytes[15] = 1;
        let mode = DisplayMode::decode(&mode_bytes).unwrap();
        let mut wire_bytes = [0; 160];
        let mut builder = FlexBuilder::new(&mut wire_bytes).unwrap();
        builder.push(&display).unwrap();
        builder.push(&mode).unwrap();
        let bytes = builder.finish().unwrap();
        let envelope = FlexEnvelope::parse_validated(bytes).unwrap();
        let profile = ColorProfile::from_flex(&envelope, 0, 3).unwrap();

        assert_eq!(profile.panel_code_map, Some([3, 2, 1, 0]));
        assert_eq!(profile.pixel_code(0, 0), Some(3));
        assert_eq!(profile.pixel_code(1, 0), Some(2));
    }

    #[test]
    fn single_pass_gray16_uses_calibration_only_for_identity_code_palette() {
        let mut display = DisplayConfig::zeroed();
        display.set_pixel_width(2);
        display.set_pixel_height(1);
        display.set_color_scheme(6);
        let mut mode_bytes = [0; DisplayMode::HEAD_LEN];
        mode_bytes[1] = 5;
        mode_bytes[14] = COLOR_SCHEME_INHERIT;
        mode_bytes[15] = 1;
        let mode = DisplayMode::decode(&mode_bytes).unwrap();
        let mut calibration_bytes = [0; DisplayCalibration::HEAD_LEN + 16 * 8];
        calibration_bytes[1] = 5;
        calibration_bytes[2] = 0x04;
        calibration_bytes[3] = 16;
        for index in 0..16usize {
            let offset = DisplayCalibration::HEAD_LEN + index * 8;
            calibration_bytes[offset..offset + 2].copy_from_slice(&(index as u16).to_le_bytes());
        }
        let calibration = DisplayCalibration::decode(&calibration_bytes).unwrap();

        let mut wire = [0; 256];
        let mut builder = FlexBuilder::new(&mut wire).unwrap();
        builder.push(&display).unwrap();
        builder.push(&mode).unwrap();
        builder.push(&calibration).unwrap();
        let bytes = builder.finish().unwrap();
        let envelope = FlexEnvelope::parse_validated(bytes).unwrap();
        let profile = ColorProfile::from_flex(&envelope, 0, 5).unwrap();
        assert!(profile.palette().is_some());
        assert_eq!(profile.palette_len(), 16);
        assert_eq!(profile.pixel_code(15, 0), Some(15));

        let mut bytes = [0];
        let mut framebuffer = Framebuffer::new_for_profile(&mut bytes, profile).unwrap();
        framebuffer
            .draw_profile_target(profile, 0, |gray: Gray2| gray.into_storage())
            .unwrap()
            .draw_iter([
                Pixel(Point::new(0, 0), Gray2::new(0)),
                Pixel(Point::new(1, 0), Gray2::new(1)),
            ])
            .unwrap();
        assert_eq!(framebuffer.as_bytes(), &[0x01]);

        calibration_bytes[DisplayCalibration::HEAD_LEN..DisplayCalibration::HEAD_LEN + 2]
            .copy_from_slice(&1u16.to_le_bytes());
        let reordered_calibration = DisplayCalibration::decode(&calibration_bytes).unwrap();
        let mut wire = [0; 256];
        let mut builder = FlexBuilder::new(&mut wire).unwrap();
        builder.push(&display).unwrap();
        builder.push(&mode).unwrap();
        builder.push(&reordered_calibration).unwrap();
        let bytes = builder.finish().unwrap();
        let envelope = FlexEnvelope::parse_validated(bytes).unwrap();
        let native_profile = ColorProfile::from_flex(&envelope, 0, 5).unwrap();
        assert_eq!(native_profile.palette(), None);
        assert_eq!(native_profile.pixel_code(15, 0), Some(15));
    }
}
