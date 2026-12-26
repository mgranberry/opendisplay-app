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
    let mut framebuffer = Framebuffer::new_for_profile(&mut framebuffer_bytes, profile).unwrap();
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
