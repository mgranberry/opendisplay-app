use od_bridge::api::{render_preview_rgba, PreviewRequest};
use od_host::update::{IndexedFrame, MultipassEncoding, MultipassFrame};
use od_imaging::{
    ColorProfile, ColorScheme, FrameLayout, ScanlinePacker, ScanlineShape, ScanlineSource,
};
use od_photo::{dither_rgba, CalibrationEntry, DisplayPalette, DitherAlgorithm, RenderSettings};
use od_proto::config::{FlexBuilder, FlexEnvelope};
use od_proto::generated::tlv_schema::{DisplayConfig, DisplayMode};
use od_proto::generated::wire_constants::{
    OD_DRIVE_CAL_FLAG_CODES_3BIT, OD_DRIVE_CAL_FLAG_MEASURED,
};

struct SliceRaster<'a> {
    width: usize,
    pixels: &'a [u8],
}

impl ScanlineSource for SliceRaster<'_> {
    type Error = core::convert::Infallible;

    fn render_block(
        &mut self,
        plan: &od_imaging::ScanlinePlan,
        request: od_imaging::ScanlineRequest,
        pixels: &mut [u8],
    ) -> Result<(), Self::Error> {
        for (slot, out) in pixels.iter_mut().take(request.pixel_count()).enumerate() {
            *out = if let Some((sx, sy)) = request.source_pixel(plan, slot) {
                self.pixels[sy * self.width + sx]
            } else {
                0
            };
        }
        Ok(())
    }
}

#[test]
fn spectra6_colour24_multipass_dither_and_pack_matches_od_imaging_profile() {
    // 3-pass Spectra 6 `colour24` calibration (3-bit per pass, 3 passes = 9 bits).
    let raw_entries: &[(u16, [i16; 3])] = &[
        (33, [10243, -147, 425]),
        (288, [3158, 1116, -2157]),
        (363, [7357, 3119, 3027]),
        (294, [6081, -1679, 623]),
        (297, [7551, 67, -3762]),
        (290, [10163, -499, 7098]),
        (234, [7837, 329, 3026]),
        (275, [4364, 3051, 459]),
        (24, [6904, 535, 78]),
        (302, [5412, -566, -1758]),
        (70, [7996, -1823, 2671]),
        (113, [8590, -565, -1051]),
        (441, [9899, -20, 2770]),
        (352, [8608, 1545, 1953]),
        (59, [4814, 651, -284]),
        (157, [8538, -78, 961]),
        (451, [8936, 955, 5240]),
        (35, [5660, 4078, 2223]),
        (230, [9103, -1339, 4692]),
        (10, [6633, 108, 1493]),
        (313, [5508, 694, -4545]),
        (115, [5679, 1891, 758]),
        (26, [5727, -157, 104]),
        (304, [5115, 602, -2179]),
    ];

    let cal_entries: Vec<CalibrationEntry> = raw_entries
        .iter()
        .map(|&(code, lab)| CalibrationEntry {
            code,
            l_x100: lab[0],
            a_x100: lab[1],
            b_x100: lab[2],
        })
        .collect();

    let pal = DisplayPalette::from_multipass_calibration(
        "test-colour24",
        ColorScheme::Spectra6Nibble,
        true,
        &cal_entries,
    )
    .expect("multipass palette");
    assert_eq!(pal.canonical_preview_srgb().len(), raw_entries.len());
    for (i, rgb) in pal.canonical_preview_srgb().iter().enumerate() {
        eprintln!("  entry[{i:2}] srgb={rgb:?} code={}", raw_entries[i].0);
    }

    let w = 8u16;
    let h = 4u16;
    let mut rgba = Vec::with_capacity(usize::from(w) * usize::from(h) * 4);
    for y in 0..h {
        for x in 0..w {
            rgba.extend_from_slice(&[(x * 32) as u8, (y * 70) as u8, 120, 255]);
        }
    }
    let settings = RenderSettings {
        algorithm: DitherAlgorithm::Atkinson,
        refine_dithering: true,
        dbs_max_passes: Some(2),
        ..RenderSettings::default()
    };
    let rendered = dither_rgba(w, h, &rgba, &pal, &settings).expect("dither colour24");
    assert_eq!(
        rendered.canonical_pixels.len(),
        usize::from(w) * usize::from(h)
    );
    assert!(rendered
        .canonical_pixels
        .iter()
        .all(|&p| usize::from(p) < raw_entries.len()));

    // Pack via od-host MultipassFrame.
    let mp_frame = MultipassFrame {
        frame: IndexedFrame {
            width: w,
            height: h,
            scheme: ColorScheme::Spectra6Nibble,
            layout: FrameLayout::default(),
            pixels: rendered.canonical_pixels.clone(),
        },
        encoding: MultipassEncoding {
            passes: 3,
            code_bits: 3,
            white_code: 1,
            entry_codes: raw_entries.iter().map(|e| e.0).collect(),
        },
    };
    let host_packed = mp_frame.pack_full().expect("host multipass pack");

    // Build an equivalent FlexEnvelope and pack via od-imaging ColorProfile::from_flex
    // + ScanlinePacker::new_for_profile for each pass 0..3 as an independent oracle.
    let mut storage = [0u8; 512];
    let mut builder = FlexBuilder::new(&mut storage).unwrap();
    let mut display = DisplayConfig::zeroed();
    display.set_instance_number(0);
    display.set_pixel_width(w);
    display.set_pixel_height(h);
    display.set_color_scheme(ColorScheme::Spectra6Nibble as u8);
    builder.push(&display).unwrap();

    let mut mode_bytes = [0u8; DisplayMode::HEAD_LEN];
    mode_bytes[0] = 0; // instance_number
    mode_bytes[1] = 9; // mode_index
    mode_bytes[14] = ColorScheme::Spectra6Nibble as u8;
    mode_bytes[15] = 3; // passes
    let mode = DisplayMode::decode(&mode_bytes).unwrap();
    builder.push(&mode).unwrap();

    let mut cal_bytes = vec![
        0, // instance_number
        9, // mode_index
        (OD_DRIVE_CAL_FLAG_MEASURED | OD_DRIVE_CAL_FLAG_CODES_3BIT) as u8,
        raw_entries.len() as u8,
    ];
    for &(code, lab) in raw_entries {
        cal_bytes.extend_from_slice(&code.to_le_bytes());
        for c in lab {
            cal_bytes.extend_from_slice(&c.to_le_bytes());
        }
    }
    builder.push_raw(0xB0, &cal_bytes).unwrap();
    let blob = builder.finish().unwrap();
    let env = FlexEnvelope::parse(blob).unwrap();
    let profile = ColorProfile::from_flex(&env, 0, 9).expect("resolve profile");
    assert_eq!(profile.passes(), 3);

    let mut oracle_packed = Vec::new();
    for pass in 0..3u8 {
        let mut src = SliceRaster {
            width: usize::from(w),
            pixels: &rendered.canonical_pixels,
        };
        let mut packer = ScanlinePacker::new_for_profile(profile, pass).unwrap();
        let mut scratch = [0u8; 8];
        let mut out = [0u8; 1];
        while !packer.is_complete() {
            let n = packer
                .write_next(
                    &mut src,
                    ScanlineShape {
                        byte_columns: 1,
                        rows: 1,
                    },
                    &mut scratch,
                    &mut out,
                )
                .unwrap();
            oracle_packed.extend_from_slice(&out[..n]);
        }
    }

    assert_eq!(host_packed.len(), usize::from(w) * usize::from(h) / 2 * 3);
    assert_eq!(host_packed, oracle_packed);

    let prev = render_preview_rgba(PreviewRequest {
        generation: 1,
        width: w,
        height: h,
        rgba,
        color_scheme_wire: ColorScheme::Spectra6Nibble as u8,
        palette_name: None,
        device_key: None,
        drive_mode: None,
        algorithm: "atkinson".to_owned(),
        contrast: 1.0,
        exposure: 1.0,
        saturation: 1.0,
        auto_contrast: false,
        tone_map_knee: None,
        gamma: None,
        shadow_boost: None,
        highlight_compress: None,
        vibrance: None,
        sharpen: None,
        matte_px: None,
        refine_dithering: Some(false),
        dbs_max_passes: Some(0),
        source_handle: None,
        target_surface_id: None,
    })
    .expect("preview ok");
    assert_eq!(prev.width, w);
}
