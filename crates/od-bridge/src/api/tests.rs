use super::*;

#[test]
fn discovery_preview_scripted_upload_cancel_and_resend() {
    let _guard = crate::fleet::tests::vault_test_lock();
    let devices = list_scripted_devices();
    assert!(devices.iter().any(|d| d.id == "scripted-mono-odd"));
    assert!(devices.iter().any(|d| d.id == "scripted-pipe-24x8"));

    // 1) Preview RGBA with generation tag.
    let mut rgba = Vec::with_capacity(9 * 3 * 4);
    for i in 0..(9 * 3) {
        let v = if i % 2 == 0 { 0u8 } else { 255u8 };
        rgba.extend_from_slice(&[v, v, v, 255]);
    }
    let prev = render_preview_rgba(PreviewRequest {
        generation: 42,
        width: 9,
        height: 3,
        rgba,
        color_scheme_wire: 0,
        palette_name: None,
        device_key: None,
        drive_mode: None,
        algorithm: "ordered".to_owned(),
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
        refine_dithering: None,
        dbs_max_passes: None,
        source_handle: None,
        target_surface_id: None,
    })
    .unwrap();
    assert_eq!(prev.generation, 42);
    assert_eq!(prev.preview_rgba.len(), 9 * 3 * 4);
    assert_eq!(prev.canonical_pixels.len(), 9 * 3);
    assert_eq!(prev.fingerprint_hex.len(), 64);

    // 2) Scripted upload from rendered preview pixels.
    let j1 = allocate_job_id();
    let s1 = run_scripted_upload_once(ScriptedUploadRequest {
        job_id: j1,
        device_id: "scripted-mono-odd".to_owned(),
        fixture_name: None,
        width: prev.width,
        height: prev.height,
        color_scheme_wire: prev.color_scheme_wire,
        canonical_pixels: prev.canonical_pixels.clone(),
        refresh_mode: "full".to_owned(),
    })
    .unwrap();
    assert_eq!(s1.outcome, "completed");
    assert!(s1.writes > 0);
    assert_eq!(s1.retransmissions, 0);

    // 3) Pre-cancelled job returns cancelled without emitting writes.
    let j2 = allocate_job_id();
    let guard = JobGuard::register(j2);
    assert!(cancel_upload(j2));
    let mut progress_count = 0usize;
    let s2 = execute_scripted_upload_inner(
        ScriptedUploadRequest {
            job_id: j2,
            device_id: "scripted-mono-odd".to_owned(),
            fixture_name: Some("mono_odd".to_owned()),
            width: 9,
            height: 3,
            color_scheme_wire: 0,
            canonical_pixels: Vec::new(),
            refresh_mode: "full".to_owned(),
        },
        &guard,
        |_| progress_count += 1,
    )
    .unwrap();
    assert_eq!(s2.outcome, "cancelled");
    assert_eq!(progress_count, 0);
    drop(guard);

    // 4) Resend on scripted-pipe-24x8 succeeds cleanly.
    let j3 = allocate_job_id();
    let s3 = run_scripted_upload_once(ScriptedUploadRequest {
        job_id: j3,
        device_id: "scripted-pipe-24x8".to_owned(),
        fixture_name: Some("aligned_24x8_zero".to_owned()),
        width: 24,
        height: 8,
        color_scheme_wire: 0,
        canonical_pixels: Vec::new(),
        refresh_mode: "full".to_owned(),
    })
    .unwrap();
    assert_eq!(s3.outcome, "completed");
}

#[test]
fn resolve_render_settings_uses_dbs_for_color_and_contrast_for_mono() {
    let color = resolve_render_settings(
        ColorScheme::Spectra6Nibble,
        DitherAlgorithm::Dizzy,
        1.15,
        1.0,
        1.0,
        true,
    );
    assert!(!color.auto_contrast);
    assert_eq!(color.contrast, 1.0);
    assert_eq!(color.tone, 0.0);
    assert_eq!(color.gamut, 0.0);
    assert!(color.refine_dithering);

    let mono = resolve_render_settings(
        ColorScheme::Mono1Bpp,
        DitherAlgorithm::Dizzy,
        1.15,
        1.0,
        1.0,
        true,
    );
    assert!(mono.auto_contrast);
    assert_eq!(mono.contrast, 1.15);
    assert_eq!(mono.tone, 0.0);
    assert_eq!(mono.gamut, 0.0);
    assert!(!mono.refine_dithering);
}

#[test]
fn preview_render_binds_exposure_contrast_saturation_tone_knee_and_algorithm() {
    let _guard = crate::fleet::tests::vault_test_lock();
    let width = 16u16;
    let height = 16u16;
    let mut rgba = Vec::with_capacity(usize::from(width) * usize::from(height) * 4);
    for y in 0..height {
        for x in 0..width {
            let r = ((x as u32 * 255) / (width as u32 - 1)) as u8;
            let g = ((y as u32 * 255) / (height as u32 - 1)) as u8;
            let b = (((x + y) as u32 * 127) / (width as u32)) as u8;
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
    }

    let base = render_preview_rgba(PreviewRequest {
        generation: 1,
        width,
        height,
        rgba: rgba.clone(),
        color_scheme_wire: 1, // BWR
        palette_name: None,
        device_key: None,
        drive_mode: None,
        algorithm: "floyd_steinberg".to_owned(),
        contrast: 1.0,
        exposure: 1.0,
        saturation: 1.0,
        auto_contrast: false,
        tone_map_knee: Some(0.0),
        gamma: None,
        shadow_boost: None,
        highlight_compress: None,
        vibrance: None,
        sharpen: None,
        matte_px: None,
        refine_dithering: None,
        dbs_max_passes: None,
        source_handle: None,
        target_surface_id: None,
    })
    .unwrap();
    assert_eq!(base.generation, 1);
    assert!(base.source_rgba.is_none());

    let with_knee = render_preview_rgba(PreviewRequest {
        generation: 2,
        width,
        height,
        rgba: rgba.clone(),
        color_scheme_wire: 1,
        palette_name: None,
        device_key: None,
        drive_mode: None,
        algorithm: "floyd_steinberg".to_owned(),
        contrast: 1.25,
        exposure: 1.15,
        saturation: 1.35,
        auto_contrast: false,
        tone_map_knee: Some(0.6),
        gamma: None,
        shadow_boost: None,
        highlight_compress: None,
        vibrance: None,
        sharpen: None,
        matte_px: None,
        refine_dithering: None,
        dbs_max_passes: None,
        source_handle: None,
        target_surface_id: None,
    })
    .unwrap();
    assert_eq!(with_knee.generation, 2);
    assert_ne!(base.fingerprint_hex, with_knee.fingerprint_hex);

    let with_atkinson = render_preview_rgba(PreviewRequest {
        generation: 3,
        width,
        height,
        rgba: rgba.clone(),
        color_scheme_wire: 1,
        palette_name: None,
        device_key: None,
        drive_mode: None,
        algorithm: "atkinson".to_owned(),
        contrast: 1.0,
        exposure: 1.0,
        saturation: 1.0,
        auto_contrast: false,
        tone_map_knee: Some(0.0),
        gamma: None,
        shadow_boost: None,
        highlight_compress: None,
        vibrance: None,
        sharpen: None,
        matte_px: None,
        refine_dithering: None,
        dbs_max_passes: None,
        source_handle: None,
        target_surface_id: None,
    })
    .unwrap();
    assert_ne!(base.fingerprint_hex, with_atkinson.fingerprint_hex);

    // Negative tone_map_knee is rejected by od-photo validation.
    let invalid = render_preview_rgba(PreviewRequest {
        generation: 4,
        width,
        height,
        rgba,
        color_scheme_wire: 1,
        palette_name: None,
        device_key: None,
        drive_mode: None,
        algorithm: "floyd_steinberg".to_owned(),
        contrast: 1.0,
        exposure: 1.0,
        saturation: 1.0,
        auto_contrast: false,
        tone_map_knee: Some(-0.25),
        gamma: None,
        shadow_boost: None,
        highlight_compress: None,
        vibrance: None,
        sharpen: None,
        matte_px: None,
        refine_dithering: None,
        dbs_max_passes: None,
        source_handle: None,
        target_surface_id: None,
    });
    assert!(invalid.is_err());
}

#[test]
fn resolve_preview_render_settings_honors_auto_contrast_and_refine_dithering_on_color_and_mono() {
    for scheme in [
        ColorScheme::Spectra6Nibble,
        ColorScheme::Bwry2Bpp,
        ColorScheme::SevenColor,
        ColorScheme::BwrDualPlane,
    ] {
        // Default refine_dithering (None) on color panels runs full DBS.
        let default_color = resolve_preview_render_settings(
            scheme,
            DitherAlgorithm::FloydSteinberg,
            1.0,
            1.0,
            1.0,
            None,
            true,
            None,
            None,
        );
        assert!(
            default_color.auto_contrast,
            "auto_contrast must be honored on {scheme:?}"
        );
        assert!(
            default_color.refine_dithering,
            "None refine_dithering must default to DBS on {scheme:?}"
        );
        assert_eq!(default_color.dbs_max_passes, None);

        // Fast interactive pass: refine_dithering: Some(false) skips DBS.
        let fast_color = resolve_preview_render_settings(
            scheme,
            DitherAlgorithm::FloydSteinberg,
            1.0,
            1.0,
            1.0,
            None,
            true,
            Some(false),
            None,
        );
        assert!(fast_color.auto_contrast);
        assert!(!fast_color.refine_dithering);

        // Explicit refine_dithering: Some(true) + auto_contrast: false + dbs_max_passes: Some(2).
        let refined_no_ac = resolve_preview_render_settings(
            scheme,
            DitherAlgorithm::FloydSteinberg,
            1.0,
            1.0,
            1.0,
            None,
            false,
            Some(true),
            Some(2),
        );
        assert!(!refined_no_ac.auto_contrast);
        assert!(refined_no_ac.refine_dithering);
        assert_eq!(refined_no_ac.dbs_max_passes, Some(2));
    }

    // Mono panel defaults to no DBS when None, honors auto_contrast and explicit refine override.
    let mono_default = resolve_preview_render_settings(
        ColorScheme::Mono1Bpp,
        DitherAlgorithm::Atkinson,
        1.2,
        1.0,
        1.0,
        None,
        true,
        None,
        None,
    );
    assert!(mono_default.auto_contrast);
    assert!(!mono_default.refine_dithering);
    assert_eq!(mono_default.contrast, 1.2);
}

#[test]
fn preview_render_returns_measured_palette_id_and_honors_fast_vs_refined_and_auto_contrast() {
    let _guard = crate::fleet::tests::vault_test_lock();
    let width = 16u16;
    let height = 16u16;
    // Low-contrast gradient (90..150) so auto_contrast produces a distinct output.
    let mut rgba = Vec::with_capacity(usize::from(width) * usize::from(height) * 4);
    for y in 0..height {
        for x in 0..width {
            let r = 90 + ((x as u32 * 60) / (width as u32 - 1)) as u8;
            let g = 95 + ((y as u32 * 55) / (height as u32 - 1)) as u8;
            let b = 100 + (((x + y) as u32 * 25) / (width as u32)) as u8;
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
    }

    // Spectra 6 uses measured palette spectra_7_3_6color_v2.
    let fast_no_ac = render_preview_rgba(PreviewRequest {
        generation: 10,
        width,
        height,
        rgba: rgba.clone(),
        color_scheme_wire: 4, // Spectra 6
        palette_name: None,
        device_key: None,
        drive_mode: None,
        algorithm: "floyd_steinberg".to_owned(),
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
        dbs_max_passes: None,
        source_handle: None,
        target_surface_id: None,
    })
    .unwrap();
    assert_eq!(fast_no_ac.palette_id, "spectra_7_3_6color_v2");

    // Auto contrast on Spectra 6 must actually alter the rendered frame.
    let fast_with_ac = render_preview_rgba(PreviewRequest {
        generation: 11,
        width,
        height,
        rgba: rgba.clone(),
        color_scheme_wire: 4, // Spectra 6
        palette_name: None,
        device_key: None,
        drive_mode: None,
        algorithm: "floyd_steinberg".to_owned(),
        contrast: 1.0,
        exposure: 1.0,
        saturation: 1.0,
        auto_contrast: true,
        tone_map_knee: None,
        gamma: None,
        shadow_boost: None,
        highlight_compress: None,
        vibrance: None,
        sharpen: None,
        matte_px: None,
        refine_dithering: Some(false),
        dbs_max_passes: None,
        source_handle: None,
        target_surface_id: None,
    })
    .unwrap();
    assert_eq!(fast_with_ac.palette_id, "spectra_7_3_6color_v2");
    assert_ne!(
        fast_no_ac.fingerprint_hex, fast_with_ac.fingerprint_hex,
        "auto_contrast: true must take effect on color panels"
    );

    // Full DBS pass succeeds and preserves measured palette_id.
    let refined = render_preview_rgba(PreviewRequest {
        generation: 12,
        width,
        height,
        rgba: rgba.clone(),
        color_scheme_wire: 4, // Spectra 6
        palette_name: None,
        device_key: None,
        drive_mode: None,
        algorithm: "floyd_steinberg".to_owned(),
        contrast: 1.0,
        exposure: 1.0,
        saturation: 1.0,
        auto_contrast: true,
        tone_map_knee: None,
        gamma: None,
        shadow_boost: None,
        highlight_compress: None,
        vibrance: None,
        sharpen: None,
        matte_px: None,
        refine_dithering: Some(true),
        dbs_max_passes: Some(2),
        source_handle: None,
        target_surface_id: None,
    })
    .unwrap();
    assert_eq!(refined.palette_id, "spectra_7_3_6color_v2");

    // BWRY and 7-color return their built-in palette_id.
    let bwry = render_preview_rgba(PreviewRequest {
        generation: 13,
        width,
        height,
        rgba: rgba.clone(),
        color_scheme_wire: 3, // BWRY
        palette_name: None,
        device_key: None,
        drive_mode: None,
        algorithm: "floyd_steinberg".to_owned(),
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
        dbs_max_passes: None,
        source_handle: None,
        target_surface_id: None,
    })
    .unwrap();
    assert_eq!(bwry.palette_id, "ideal_bwry");

    let seven = render_preview_rgba(PreviewRequest {
        generation: 14,
        width,
        height,
        rgba,
        color_scheme_wire: 7, // 7-Color
        palette_name: None,
        device_key: None,
        drive_mode: None,
        algorithm: "floyd_steinberg".to_owned(),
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
        dbs_max_passes: None,
        source_handle: None,
        target_surface_id: None,
    })
    .unwrap();
    assert_eq!(seven.palette_id, "ideal_seven_color");
}

#[test]
fn battery_bridge_helpers_delegate_to_od_proto_ssot() {
    // LiIon (1) and default (0) agree.
    assert_eq!(battery_soc_percent(0, 3790), 50);
    assert_eq!(battery_soc_percent(1, 3790), 50);
    // Lifepo4 (2) flat plateau.
    assert_eq!(battery_soc_percent(2, 3270), 50);
    // Supercap (3).
    assert_eq!(battery_soc_percent(3, 3750), 50);
    // LithiumPrimary (4) coin cell.
    assert_eq!(battery_soc_percent(4, 2800), 50);
    assert_eq!(battery_soc_percent(4, 3000), 100);
    // SeeedLiIon (5).
    assert_eq!(battery_soc_percent(5, 3750), 50);

    // Write-safety cutoffs & USB bypass.
    assert_eq!(battery_min_safe_write_mv(1, 1), 3350);
    assert_eq!(battery_min_safe_write_mv(2, 1), 2750);
    assert_eq!(battery_min_safe_write_mv(3, 1), 3075);
    assert_eq!(battery_min_safe_write_mv(4, 1), 2620);
    assert_eq!(battery_min_safe_write_mv(5, 1), 3300);
    assert_eq!(battery_min_safe_write_mv(1, 2), 0);
}

#[test]
fn od48_upload_prep_matches_preview_canonical_pixels_with_tone_controls() {
    let _guard = crate::fleet::tests::vault_test_lock();
    let width = 16u16;
    let height = 16u16;
    let mut rgba = Vec::with_capacity(usize::from(width) * usize::from(height) * 4);
    for y in 0..height {
        for x in 0..width {
            let r = 80 + ((x as u32 * 100) / (width as u32 - 1)) as u8;
            let g = 90 + ((y as u32 * 80) / (height as u32 - 1)) as u8;
            let b = 70 + (((x + y) as u32 * 40) / (width as u32)) as u8;
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
    }

    let preview = render_preview_rgba(PreviewRequest {
        generation: 1,
        width,
        height,
        rgba: rgba.clone(),
        color_scheme_wire: 1, // BWR
        palette_name: None,
        device_key: None,
        drive_mode: None,
        algorithm: "floyd_steinberg".to_owned(),
        contrast: 1.2,
        exposure: 1.15,
        saturation: 1.35,
        auto_contrast: true,
        tone_map_knee: Some(0.5),
        gamma: Some(1.18),
        shadow_boost: Some(0.35),
        highlight_compress: Some(0.20),
        vibrance: Some(1.25),
        sharpen: Some(0.45),
        matte_px: Some(2),
        refine_dithering: None,
        dbs_max_passes: None,
        source_handle: None,
        target_surface_id: None,
    })
    .unwrap();

    let palette = DisplayPalette::builtin(ColorScheme::BwrDualPlane).unwrap();
    let upload_frame = crate::prepare::dither_upload_source(
        width,
        height,
        ColorScheme::BwrDualPlane,
        &palette,
        &crate::prepare::UploadImageSource::Rgba(rgba),
        &crate::prepare::UploadImageSettings {
            rotation_deg: 0,
            fit_mode: "cover".to_owned(),
            contrast: 1.2,
            exposure: 1.15,
            saturation: 1.35,
            tone_map_knee: 0.5,
            auto_contrast: true,
            gamma: Some(1.18),
            shadow_boost: Some(0.35),
            highlight_compress: Some(0.20),
            vibrance: Some(1.25),
            sharpen: Some(0.45),
            matte_px: Some(2),
            algorithm: "floyd_steinberg".to_owned(),
            refresh_mode: "full".to_owned(),
        },
    )
    .unwrap();

    assert_eq!(
        upload_frame.pixels, preview.canonical_pixels,
        "upload preparation must produce identical canonical pixels to preview"
    );
}

#[test]
fn od56_smart_crop_frb_surface_delegates_to_od_photo_crop() {
    let cover = smart_crop_cover_fraction(1600, 900, 1.0);
    assert!((cover.height - 1.0).abs() < 1e-6);
    assert!((cover.width - 900.0 / 1600.0).abs() < 1e-6);

    let clamped = smart_crop_clamp_rect(
        SmartCropRectDto {
            x: -0.2,
            y: 0.9,
            width: 0.5,
            height: 0.5,
        },
        0.05,
    );
    assert!(clamped.x >= 0.0 && clamped.y >= 0.0);
    assert!(clamped.x + clamped.width <= 1.0 + 1e-6);
    assert!(clamped.y + clamped.height <= 1.0 + 1e-6);

    // 8x4 source with bright red subject on the right half.
    let mut rgba = vec![20u8; 8 * 4 * 4];
    for y in 0..4 {
        for x in 0..8 {
            let off = (y * 8 + x) * 4;
            if x >= 5 {
                rgba[off] = 250;
                rgba[off + 1] = 20;
                rgba[off + 2] = 20;
            }
            rgba[off + 3] = 255;
        }
    }

    let oriented = smart_crop_prepare_oriented_rgba(SmartCropOrientRequest {
        src_width: 8,
        src_height: 4,
        src_rgba: rgba.clone(),
        exif_orientation: 6, // 90 deg CW -> 4x8
        device_rotation_deg: 0,
        flip_horizontal: false,
        flip_vertical: false,
        user_rotation_deg: 0.0,
        background_r: 255,
        background_g: 255,
        background_b: 255,
    })
    .unwrap();
    assert_eq!(oriented.width, 4);
    assert_eq!(oriented.height, 8);
    assert_eq!(oriented.rgba.len(), 4 * 8 * 4);

    let saliency = smart_crop_analyze_saliency_rgba(SmartCropSaliencyRequest {
        width: 8,
        height: 4,
        rgba: rgba.clone(),
        target_aspect_ratio: 1.0,
    })
    .unwrap();
    assert!(
        saliency.center_x > 0.5,
        "saliency center should shift toward right-half subject: {}",
        saliency.center_x
    );

    let cropped = smart_crop_rgba(SmartCropRgbaRequest {
        src_width: 8,
        src_height: 4,
        src_rgba: rgba,
        target_width: 4,
        target_height: 4,
        device_rotation_deg: 0,
        user_rotation_deg: 0.0,
        flip_horizontal: false,
        flip_vertical: false,
        fit_mode: "cover".to_owned(),
        aspect_preset: "panel".to_owned(),
        manual_crop: None,
        saliency_framing: true,
        background_r: 255,
        background_g: 255,
        background_b: 255,
    })
    .unwrap();
    assert_eq!(cropped.width, 4);
    assert_eq!(cropped.height, 4);
    assert_eq!(cropped.rgba.len(), 4 * 4 * 4);
}

#[test]
fn preview_source_handle_cache_matches_rgba_byte_for_byte_and_handles_eviction() {
    let _guard = crate::fleet::tests::vault_test_lock();
    let width = 12u16;
    let height = 8u16;
    let mut rgba = Vec::with_capacity(usize::from(width) * usize::from(height) * 4);
    for y in 0..height {
        for x in 0..width {
            rgba.extend_from_slice(&[
                (x as u8).wrapping_mul(20),
                (y as u8).wrapping_mul(30),
                120,
                255,
            ]);
        }
    }

    let direct = render_preview_rgba(PreviewRequest {
        generation: 1,
        width,
        height,
        rgba: rgba.clone(),
        color_scheme_wire: 1,
        palette_name: None,
        device_key: None,
        drive_mode: None,
        algorithm: "floyd_steinberg".to_owned(),
        contrast: 1.15,
        exposure: 1.05,
        saturation: 1.2,
        auto_contrast: false,
        tone_map_knee: Some(0.25),
        gamma: None,
        shadow_boost: None,
        highlight_compress: None,
        vibrance: None,
        sharpen: None,
        matte_px: None,
        refine_dithering: Some(false),
        dbs_max_passes: None,
        source_handle: None,
        target_surface_id: None,
    })
    .unwrap();
    let handle = direct
        .source_handle
        .expect("render_preview_rgba must return a cached source_handle");

    // Zero-copy cached render (empty rgba + source_handle) must match byte-for-byte.
    let cached = render_preview_rgba(PreviewRequest {
        generation: 2,
        width,
        height,
        rgba: Vec::new(),
        color_scheme_wire: 1,
        palette_name: None,
        device_key: None,
        drive_mode: None,
        algorithm: "floyd_steinberg".to_owned(),
        contrast: 1.15,
        exposure: 1.05,
        saturation: 1.2,
        auto_contrast: false,
        tone_map_knee: Some(0.25),
        gamma: None,
        shadow_boost: None,
        highlight_compress: None,
        vibrance: None,
        sharpen: None,
        matte_px: None,
        refine_dithering: Some(false),
        dbs_max_passes: None,
        source_handle: Some(handle),
        target_surface_id: None,
    })
    .unwrap();
    assert_eq!(cached.preview_rgba, direct.preview_rgba);
    assert_eq!(cached.canonical_pixels, direct.canonical_pixels);
    assert_eq!(cached.fingerprint_hex, direct.fingerprint_hex);
    assert_eq!(cached.source_handle, Some(handle));

    // Fill 4 new entries to evict `handle` from the bounded 4-entry LRU.
    for _ in 0..PREVIEW_SOURCE_CACHE_CAP {
        let h = register_preview_source_rgba(width, height, rgba.clone()).unwrap();
        assert_ne!(h, handle);
    }

    // Evicted handle returns a clean error rather than panicking.
    let evicted = render_preview_rgba(PreviewRequest {
        generation: 3,
        width,
        height,
        rgba: Vec::new(),
        color_scheme_wire: 1,
        palette_name: None,
        device_key: None,
        drive_mode: None,
        algorithm: "floyd_steinberg".to_owned(),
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
        dbs_max_passes: None,
        source_handle: Some(handle),
        target_surface_id: None,
    });
    assert!(evicted.is_err());

    // Unknown handle also fails cleanly.
    let unknown = render_preview_rgba(PreviewRequest {
        generation: 4,
        width,
        height,
        rgba: Vec::new(),
        color_scheme_wire: 1,
        palette_name: None,
        device_key: None,
        drive_mode: None,
        algorithm: "floyd_steinberg".to_owned(),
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
        dbs_max_passes: None,
        source_handle: Some(u64::MAX),
        target_surface_id: None,
    });
    assert!(unknown.is_err());
}

#[test]
fn register_preview_source_encoded_normalizes_and_renders_thumbnail_handle() {
    let src_w: u16 = 32;
    let src_h: u16 = 24;
    let rgba = vec![180u8; usize::from(src_w) * usize::from(src_h) * 4];
    let png = encode_rgba_to_png(src_w, src_h, rgba).expect("encode PNG");

    let info = register_preview_source_encoded(png, 96, 72, 90, "cover".to_owned())
        .expect("register encoded thumbnail source");
    assert_eq!(info.width, 96);
    assert_eq!(info.height, 72);
    assert_ne!(info.handle, 0);

    let rendered = render_preview_rgba(PreviewRequest {
        generation: 1,
        width: 96,
        height: 72,
        rgba: Vec::new(),
        color_scheme_wire: 1,
        palette_name: None,
        device_key: None,
        drive_mode: None,
        algorithm: "floyd_steinberg".to_owned(),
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
        dbs_max_passes: None,
        source_handle: Some(info.handle),
        target_surface_id: None,
    })
    .expect("render 96x72 thumbnail from registered encoded handle");
    assert_eq!(rendered.width, 96);
    assert_eq!(rendered.height, 72);
    assert_eq!(rendered.preview_rgba.len(), 96 * 72 * 4);
}
