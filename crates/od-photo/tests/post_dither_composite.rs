//! End-to-end `OD-190` + `OD-34` + `OD-35`/`OD-36` integration test:
//! Dither a photo with curated e-paper presets & measured palettes in `od-photo`,
//! then composite crisp post-dither ODL clock/weather/badge overlays in `od-imaging`
//! without halftone speckling or re-dithering on label updates.

use od_imaging::odl::{
    OdlAnchor, OdlBackdrop, OdlBuiltinIcon, OdlColor, OdlCoord, OdlElement, OdlIcon, OdlIconSource,
    OdlPostDitherOverlay, OdlRect, OdlText,
};
use od_imaging::{FrameLayout, Framebuffer, ScanlinePacker, ScanlineShape};
use od_photo::{
    dither_rgb, DisplayPalette, PhysicalPreviewOptions, PreviewIlluminant, PreviewViewMode,
    RenderSettings, StudioTonePreset,
};

fn synthetic_landscape_rgb(w: u16, h: u16) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(usize::from(w) * usize::from(h) * 3);
    for y in 0..h {
        for x in 0..w {
            let fy = f64::from(y) / f64::from(h - 1);
            let fx = f64::from(x) / f64::from(w - 1);
            let (r, g, b) = if fy < 0.5 {
                // Warm sunset sky gradient
                (
                    (220.0 - 70.0 * fy) as u8,
                    (130.0 + 60.0 * fx) as u8,
                    (110.0 + 90.0 * (1.0 - fy)) as u8,
                )
            } else {
                // Dark forest foreground
                (
                    (35.0 + 30.0 * fx) as u8,
                    (70.0 + 55.0 * (1.0 - fy)) as u8,
                    (40.0 + 25.0 * fx) as u8,
                )
            };
            rgb.extend_from_slice(&[r, g, b]);
        }
    }
    rgb
}

#[test]
fn dithered_photo_with_post_dither_odl_overlay_has_wire_and_preview_parity() {
    let w = 64u16;
    let h = 48u16;
    let rgb = synthetic_landscape_rgb(w, h);

    let cases = [
        ("spectra_7_3_6color_v2", StudioTonePreset::Vivid),
        ("ep397yr_bwry", StudioTonePreset::Auto),
        ("ideal_mono", StudioTonePreset::CrispBw),
    ];

    for (palette_name, preset) in cases {
        let palette = DisplayPalette::builtin_by_name(palette_name).unwrap();
        let scheme = palette.provenance().scheme;
        let mut settings = RenderSettings::default();
        preset.apply_to(&mut settings);

        // Stage 1 (OD-190 / OD-34): Dither photo once with curated preset + measured palette.
        let rendered = dither_rgb(w, h, &rgb, &palette, &settings).unwrap();
        let backdrop = OdlBackdrop::new(w, h, scheme, &rendered.canonical_pixels).unwrap();

        // Physical preview (Daylight D65 + Wall View @ 50cm) succeeds cleanly.
        let phys_wall = rendered
            .render_physical_preview_rgba(&PhysicalPreviewOptions {
                illuminant: PreviewIlluminant::DaylightD65,
                view_mode: PreviewViewMode::wall_view_50cm(150.0),
                unnormalized_reflectance: true,
            })
            .unwrap();
        assert_eq!(phys_wall.len(), usize::from(w) * usize::from(h) * 4);

        // Stage 2 (OD-35 / OD-36): Composite crisp badge, clock, and weather icon over photo.
        let overlay_elements = [
            OdlElement::Rectangle(OdlRect {
                x_start: OdlCoord::Px(4),
                y_start: OdlCoord::Px(4),
                x_end: OdlCoord::Px(56),
                y_end: OdlCoord::Px(18),
                fill: OdlColor::White,
                outline: OdlColor::Black,
                width: 1,
                radius: 2,
                y_padding: 0,
            }),
            OdlElement::Text(OdlText {
                x: OdlCoord::Px(8),
                y: OdlCoord::Px(8),
                text: "08:30",
                scale: 1,
                color: OdlColor::Black,
                anchor: OdlAnchor::Lt,
                max_width: Some(32),
                ellipsis: false,
                y_padding: 0,
            }),
            OdlElement::Icon(OdlIcon {
                x: OdlCoord::Px(44),
                y: OdlCoord::Px(7),
                source: OdlIconSource::Builtin(OdlBuiltinIcon::Sun),
                scale: 1,
                color: OdlColor::Accent,
                anchor: OdlAnchor::Lt,
                y_padding: 0,
            }),
        ];
        let overlay = OdlPostDitherOverlay::new(w, h, &overlay_elements).unwrap();

        // Composite onto canonical buffer and pack via Framebuffer.
        let mut composited_canonical = rendered.canonical_pixels.clone();
        overlay
            .composite_onto_canonical(scheme, &mut composited_canonical)
            .unwrap();

        // Untouched photo rows (y >= 20) match the dithered photo bit-for-bit.
        assert_eq!(
            &composited_canonical[20 * usize::from(w)..],
            &rendered.canonical_pixels[20 * usize::from(w)..]
        );

        let req = scheme.required_len(w, h).unwrap();
        let mut fb_buf = vec![0u8; req];
        let mut fb = Framebuffer::new(&mut fb_buf, w, h, scheme).unwrap();
        for y in 0..h {
            for x in 0..w {
                fb.set_pixel(
                    x,
                    y,
                    composited_canonical[usize::from(y) * usize::from(w) + usize::from(x)],
                )
                .unwrap();
            }
        }
        let mut expected_wire = vec![0u8; req];
        let packed_len = fb
            .pack_layout(FrameLayout::default(), &mut expected_wire)
            .unwrap();
        expected_wire.truncate(packed_len);

        // Streaming zero-framebuffer ScanlinePacker matches Framebuffer wire bytes bit-for-bit.
        let mut packer = ScanlinePacker::new(w, h, scheme, FrameLayout::default()).unwrap();
        let mut source = overlay.stream_over_backdrop(backdrop).unwrap();
        let mut streamed_wire = vec![0u8; packer.total_bytes()];
        let mut scratch = vec![0u8; 4096];
        let mut cursor = 0usize;
        while cursor < streamed_wire.len() {
            let n = packer
                .write_next(
                    &mut source,
                    ScanlineShape {
                        byte_columns: 4,
                        rows: 2,
                    },
                    &mut scratch,
                    &mut streamed_wire[cursor..],
                )
                .unwrap();
            cursor += n;
        }
        assert_eq!(
            streamed_wire, expected_wire,
            "streamed post-dither wire mismatch on {palette_name}"
        );

        // Preview RGBA composited with measured palette LUT matches canonical expansion byte-for-byte.
        let mut preview_rgba = rendered.preview_rgba();
        overlay
            .composite_onto_rgba8888(
                scheme,
                &mut preview_rgba,
                Some(palette.canonical_preview_srgb()),
            )
            .unwrap();
        let mut expected_rgba = Vec::with_capacity(preview_rgba.len());
        let lut = palette.canonical_preview_srgb();
        for &idx in &composited_canonical {
            let [r, g, b] = lut[usize::from(idx)];
            expected_rgba.extend_from_slice(&[r, g, b, 255]);
        }
        assert_eq!(
            preview_rgba, expected_rgba,
            "preview RGBA parity mismatch on {palette_name}"
        );

        // Updating clock label ("08:30" -> "08:31") re-composites over cached backdrop
        // without re-dithering the photo.
        let mut next_elements = overlay_elements;
        next_elements[1] = OdlElement::Text(OdlText {
            text: "08:31",
            ..match overlay_elements[1] {
                OdlElement::Text(t) => t,
                _ => unreachable!(),
            }
        });
        let next_overlay = OdlPostDitherOverlay::new(w, h, &next_elements).unwrap();
        let mut updated_canonical = rendered.canonical_pixels.clone();
        next_overlay
            .composite_onto_canonical(scheme, &mut updated_canonical)
            .unwrap();
        assert_ne!(updated_canonical, composited_canonical);
        assert_eq!(
            &updated_canonical[20 * usize::from(w)..],
            &rendered.canonical_pixels[20 * usize::from(w)..]
        );
    }
}
