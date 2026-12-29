use super::*;
use od_imaging::{ColorScheme, FrameLayout};

/// Build a synthetic RGB24 fixture with a flat neutral background and a
/// high-contrast red/black checkerboard subject placed at `(bx, by, bw, bh)`.
fn make_subject_fixture(w: u32, h: u32, bx: u32, by: u32, bw: u32, bh: u32) -> Vec<u8> {
    let mut rgb = vec![240u8; (w as usize) * (h as usize) * 3];
    for y in by..(by + bh).min(h) {
        for x in bx..(bx + bw).min(w) {
            let idx = ((y * w + x) * 3) as usize;
            let px = if ((x + y) & 1) == 0 {
                [200, 20, 20]
            } else {
                [10, 10, 10]
            };
            rgb[idx..idx + 3].copy_from_slice(&px);
        }
    }
    rgb
}

#[test]
fn smart_crop_portrait_wide_rotated_and_low_res_return_exact_panel_dimensions() {
    let target_w: u16 = 400;
    let target_h: u16 = 300;
    let palette = DisplayPalette::builtin(ColorScheme::BwrDualPlane).unwrap();
    let settings = RenderSettings {
        algorithm: crate::DitherAlgorithm::FloydSteinberg,
        ..Default::default()
    };

    // 1. Portrait input (180x360) with subject near top -> exact 400x300
    let portrait = make_subject_fixture(180, 360, 20, 20, 140, 110);
    let (p_norm, p_dither) = smart_crop_and_dither_rgb(
        180,
        360,
        &portrait,
        target_w,
        target_h,
        &SmartCropTransform::default(),
        &palette,
        &settings,
    )
    .unwrap();
    assert_eq!((p_norm.width, p_norm.height), (target_w, target_h));
    assert_eq!(
        p_norm.rgb.len(),
        usize::from(target_w) * usize::from(target_h) * 3
    );
    assert_eq!(
        p_dither.canonical_pixels.len(),
        usize::from(target_w) * usize::from(target_h)
    );
    assert_eq!(
        p_dither.preview_rgb.len(),
        usize::from(target_w) * usize::from(target_h) * 3
    );
    // Saliency should select a top-biased crop window (y < 0.25) rather than center.
    let p_focus = analyze_saliency_rgb(180, 360, &portrait, target_w, target_h).unwrap();
    assert!(
        p_focus.suggested_crop.y < 0.20,
        "portrait saliency should frame top subject, got y={}",
        p_focus.suggested_crop.y
    );

    // 2. Wide panorama input (480x120) with subject on far right -> exact 400x300
    let wide = make_subject_fixture(480, 120, 340, 15, 110, 90);
    let w_focus = analyze_saliency_rgb(480, 120, &wide, target_w, target_h).unwrap();
    assert!(
        w_focus.suggested_crop.x > 0.50,
        "wide saliency should frame right subject, got x={}",
        w_focus.suggested_crop.x
    );
    let (w_norm, w_dither) = smart_crop_and_dither_rgb(
        480,
        120,
        &wide,
        target_w,
        target_h,
        &SmartCropTransform::default(),
        &palette,
        &settings,
    )
    .unwrap();
    assert_eq!((w_norm.width, w_norm.height), (target_w, target_h));
    assert_eq!(w_dither.canonical_pixels.len(), 400 * 300);

    // 3. Rotated input (radial -37.5 deg + device 90 deg + flip H) -> exact 400x300
    let rotated_transform = SmartCropTransform {
        device_rotation: Rotation::Deg90,
        user_rotation_deg: -37.5,
        flip_horizontal: true,
        flip_vertical: false,
        fit: FitMode::Cover,
        aspect: AspectPreset::Panel,
        manual_crop: None,
        saliency_framing: true,
        background_rgb: [255, 255, 255],
    };
    let (r_norm, r_dither) = smart_crop_and_dither_rgb(
        180,
        360,
        &portrait,
        target_w,
        target_h,
        &rotated_transform,
        &palette,
        &settings,
    )
    .unwrap();
    assert_eq!((r_norm.width, r_norm.height), (target_w, target_h));
    assert_eq!(r_norm.rgb.len(), 400 * 300 * 3);
    assert_eq!(r_dither.canonical_pixels.len(), 400 * 300);

    // 4. Low-resolution input (16x12) upscaled cleanly -> exact 400x300
    let low_res = make_subject_fixture(16, 12, 4, 3, 8, 6);
    let (l_norm, l_dither) = smart_crop_and_dither_rgb(
        16,
        12,
        &low_res,
        target_w,
        target_h,
        &SmartCropTransform::default(),
        &palette,
        &settings,
    )
    .unwrap();
    assert_eq!((l_norm.width, l_norm.height), (target_w, target_h));
    assert_eq!(l_norm.rgb.len(), 400 * 300 * 3);
    assert_eq!(l_dither.canonical_pixels.len(), 400 * 300);
    // Same cropped+dithered pixels pack cleanly into a valid wire framebuffer.
    let packed = l_dither.pack_with_layout(FrameLayout::default()).unwrap();
    assert_eq!(
        packed.len(),
        ColorScheme::BwrDualPlane
            .required_len(target_w, target_h)
            .unwrap()
    );
}

#[test]
fn flip_and_manual_crop_produce_exact_expected_pixels() {
    // 4x2 image: left half black, right half white.
    let mut rgb = Vec::with_capacity(4 * 2 * 3);
    for _y in 0..2 {
        for x in 0..4 {
            rgb.extend_from_slice(if x < 2 { &[0, 0, 0] } else { &[255, 255, 255] });
        }
    }
    // Flip horizontal: left half becomes white, right half becomes black.
    let flipped = smart_crop_rgb(
        4,
        2,
        &rgb,
        4,
        2,
        &SmartCropTransform {
            flip_horizontal: true,
            fit: FitMode::Stretch,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(&flipped.rgb[0..3], &[255, 255, 255]);
    assert_eq!(&flipped.rgb[9..12], &[0, 0, 0]);

    // Manual crop right half of unflipped image -> solid white 6x4 panel.
    let cropped = smart_crop_rgb(
        4,
        2,
        &rgb,
        6,
        4,
        &SmartCropTransform {
            manual_crop: Some(CropRect {
                x: 0.5,
                y: 0.0,
                width: 0.5,
                height: 1.0,
            }),
            fit: FitMode::Cover,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!((cropped.width, cropped.height), (6, 4));
    assert!(cropped.rgb.iter().all(|&b| b == 255));
}

#[test]
fn rejects_invalid_rotation_and_crop_bounds() {
    let rgb = vec![128u8; 4 * 4 * 3];
    assert!(matches!(
        smart_crop_rgb(
            4,
            4,
            &rgb,
            4,
            4,
            &SmartCropTransform {
                user_rotation_deg: 181.0,
                ..Default::default()
            }
        ),
        Err(PhotoError::InvalidSetting {
            name: "user_rotation_deg",
            ..
        })
    ));
    assert!(matches!(
        smart_crop_rgb(
            4,
            4,
            &rgb,
            4,
            4,
            &SmartCropTransform {
                manual_crop: Some(CropRect {
                    x: 0.8,
                    y: 0.0,
                    width: 0.5,
                    height: 1.0,
                }),
                ..Default::default()
            }
        ),
        Err(PhotoError::InvalidSetting {
            name: "crop_rect",
            ..
        })
    ));
}

#[cfg(feature = "decode")]
#[test]
fn decode_and_smart_crop_bytes_applies_exif_and_radial_rotation_before_dither() {
    // 8x4 JPEG where top half is dark and bottom half is bright; EXIF Orientation=6
    // rotates 90 deg CW -> 4x8 with dark on right, bright on left.
    let mut src = image::RgbImage::new(8, 4);
    for y in 0..4 {
        for x in 0..8 {
            let px = if y < 2 { [10, 10, 10] } else { [245, 245, 245] };
            src.put_pixel(x, y, image::Rgb(px));
        }
    }
    let mut raw_jpg = Vec::new();
    src.write_to(
        &mut std::io::Cursor::new(&mut raw_jpg),
        image::ImageFormat::Jpeg,
    )
    .expect("encode jpeg");
    let tiff_exif: [u8; 26] = [
        b'M', b'M', 0x00, 0x2A, 0x00, 0x00, 0x00, 0x08, 0x00, 0x01, 0x01, 0x12, 0x00, 0x03, 0x00,
        0x00, 0x00, 0x01, 0x00, 0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    let seg_len = (2 + 6 + tiff_exif.len()) as u16;
    let mut exif_jpg = Vec::with_capacity(raw_jpg.len() + usize::from(seg_len) + 2);
    exif_jpg.extend_from_slice(&raw_jpg[..2]);
    exif_jpg.extend_from_slice(&[0xFF, 0xE1]);
    exif_jpg.extend_from_slice(&seg_len.to_be_bytes());
    exif_jpg.extend_from_slice(b"Exif\0\0");
    exif_jpg.extend_from_slice(&tiff_exif);
    exif_jpg.extend_from_slice(&raw_jpg[2..]);

    let palette = DisplayPalette::builtin(ColorScheme::Mono1Bpp).unwrap();
    let (norm, rendered) = dither_smart_crop_bytes(
        &exif_jpg,
        16,
        32,
        &SmartCropTransform {
            fit: FitMode::Stretch,
            ..Default::default()
        },
        crate::DecodeLimits::default(),
        &palette,
        &RenderSettings {
            algorithm: crate::DitherAlgorithm::None,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!((norm.width, norm.height), (16, 32));
    assert_eq!(rendered.canonical_pixels.len(), 16 * 32);
    // Left side (x=0, y=0) is bright (canonical white = 1), right side (x=15, y=0) is dark (black = 0).
    assert_eq!(rendered.canonical_pixels[0], 1);
    assert_eq!(rendered.canonical_pixels[15], 0);
}
