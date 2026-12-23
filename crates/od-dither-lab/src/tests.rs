use od_imaging::ColorScheme;
use od_photo::DisplayPalette;

use crate::color::{linear_rgb_to_oklab, srgb_u8_to_linear_lut};
use crate::preprocess::preprocess_rgba;
use crate::{all_methods, run_experiment, LabError, LabMethod, LabTuneParams};

fn make_gradient_rgba(width: u16, height: u16) -> Vec<u8> {
    let w = usize::from(width);
    let h = usize::from(height);
    let mut rgba = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            let r = ((x * 255) / w.max(1)) as u8;
            let g = ((y * 255) / h.max(1)) as u8;
            let b = (((x + y) * 255) / (w + h).max(1)) as u8;
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
    }
    rgba
}

#[test]
fn all_methods_round_trip_ids() {
    let infos = all_methods();
    assert_eq!(infos.len(), 5);
    let mut seen = std::collections::HashSet::new();
    for info in infos {
        assert!(seen.insert(info.id), "duplicate method id {}", info.id);
        let parsed = LabMethod::from_id(info.id).expect("known method id");
        assert_eq!(parsed.id(), info.id);
        assert!(!info.name.is_empty());
        assert!(!info.summary.is_empty());
    }
    assert!(matches!(
        LabMethod::from_id("no_such_method"),
        Err(LabError::UnknownMethod(_))
    ));
}

#[test]
fn all_five_methods_succeed_deterministically_on_spectra6_bwry_and_mono() {
    let palettes = [
        DisplayPalette::builtin_by_name("spectra_7_3_6color_v2").expect("spectra6 v2"),
        DisplayPalette::builtin(ColorScheme::Bwry2Bpp).expect("bwry"),
        DisplayPalette::builtin(ColorScheme::Mono1Bpp).expect("mono"),
    ];
    let width = 32u16;
    let height = 24u16;
    let rgba = make_gradient_rgba(width, height);
    let params = LabTuneParams {
        gamma: 1.15,
        vibrance: 1.2,
        sharpen: 0.3,
        contrast: 1.05,
        auto_contrast: true,
        edge_weight: 0.6,
        dbs_passes: 2,
        matte_px: 0,
    };

    for palette in &palettes {
        let max_idx = palette.provenance().scheme.palette_len();
        for info in all_methods() {
            let method = LabMethod::from_id(info.id).unwrap();
            let first = run_experiment(width, height, &rgba, palette, method, &params)
                .unwrap_or_else(|e| {
                    panic!("{:?} failed on {}: {e}", method, palette.provenance().id)
                });
            let second = run_experiment(width, height, &rgba, palette, method, &params).unwrap();

            assert_eq!(first.method, method);
            assert_eq!(first.result.width, width);
            assert_eq!(first.result.height, height);
            assert_eq!(
                first.result.canonical_pixels.len(),
                usize::from(width) * usize::from(height)
            );
            assert_eq!(
                first.result.preview_rgb.len(),
                usize::from(width) * usize::from(height) * 3
            );
            assert_eq!(
                first.result.canonical_pixels, second.result.canonical_pixels,
                "{:?} must be deterministic",
                method
            );
            assert_eq!(first.result.fingerprint, second.result.fingerprint);
            assert!(
                first.result.canonical_pixels.iter().all(|&c| c < max_idx),
                "{:?} produced out-of-bounds canonical index on {}",
                method,
                palette.provenance().id
            );
            assert!(!first.notes.is_empty());
            // elapsed_ms is populated (u32, always >= 0; ensure it doesn't overflow/sentinel).
            assert!(first.elapsed_ms < 60_000);
        }
    }
}

#[test]
fn gamma_pins_endpoints_and_lifts_midtones_monotonically() {
    let mut rgba = Vec::new();
    let ramps: [u8; 5] = [0, 64, 128, 192, 255];
    for &v in &ramps {
        rgba.extend_from_slice(&[v, v, v, 255]);
    }
    let params = LabTuneParams {
        gamma: 1.4,
        ..LabTuneParams::default()
    };
    let out = preprocess_rgba(5, 1, &rgba, &params);

    // Endpoints 0 and 255 remain pinned.
    assert_eq!(&out[0..4], &[0, 0, 0, 255]);
    assert_eq!(&out[16..20], &[255, 255, 255, 255]);

    // Midtones are strictly lifted and strictly monotonic.
    let vals: Vec<u8> = (0..5).map(|i| out[i * 4]).collect();
    assert!(
        vals[1] > ramps[1],
        "dark midtone should lift: {} > {}",
        vals[1],
        ramps[1]
    );
    assert!(
        vals[2] > ramps[2],
        "mid gray should lift: {} > {}",
        vals[2],
        ramps[2]
    );
    assert!(
        vals[3] > ramps[3],
        "upper midtone should lift: {} > {}",
        vals[3],
        ramps[3]
    );
    for pair in vals.windows(2) {
        assert!(
            pair[0] < pair[1],
            "gamma must stay strictly monotonic: {vals:?}"
        );
    }
}

#[test]
fn vibrance_protects_saturated_red_more_than_muted_blue() {
    // Pixel 0: already-saturated tomato red/orange; Pixel 1: muted slate blue.
    let rgba = vec![
        220, 60, 40, 255, // saturated warm red
        110, 125, 155, 255, // muted blue
    ];
    let params = LabTuneParams {
        vibrance: 1.8,
        ..LabTuneParams::default()
    };
    let out = preprocess_rgba(2, 1, &rgba, &params);
    let lut = srgb_u8_to_linear_lut();

    let chroma = |px: &[u8]| {
        let lab = linear_rgb_to_oklab(
            lut[usize::from(px[0])],
            lut[usize::from(px[1])],
            lut[usize::from(px[2])],
        );
        (lab[1] * lab[1] + lab[2] * lab[2]).sqrt()
    };

    let red_before = chroma(&rgba[0..4]);
    let red_after = chroma(&out[0..4]);
    let blue_before = chroma(&rgba[4..8]);
    let blue_after = chroma(&out[4..8]);

    let red_ratio = red_after / red_before;
    let blue_ratio = blue_after / blue_before;
    assert!(
        blue_ratio > red_ratio + 0.15,
        "muted blue should receive substantially more vibrance boost than saturated red (blue_ratio={blue_ratio:.3}, red_ratio={red_ratio:.3})"
    );
}

#[test]
fn matte_border_produces_pure_white_frame() {
    let w = 20u16;
    let h = 16u16;
    // Solid dark charcoal input.
    let mut rgba = Vec::with_capacity(usize::from(w) * usize::from(h) * 4);
    for _ in 0..(usize::from(w) * usize::from(h)) {
        rgba.extend_from_slice(&[20, 25, 30, 255]);
    }
    let matte = 3u16;
    let params = LabTuneParams {
        matte_px: matte,
        ..LabTuneParams::default()
    };
    let out = preprocess_rgba(w, h, &rgba, &params);

    let wu = usize::from(w);
    let hu = usize::from(h);
    let mu = usize::from(matte);
    for y in 0..hu {
        for x in 0..wu {
            let i = (y * wu + x) * 4;
            let on_border = x < mu || x >= wu - mu || y < mu || y >= hu - mu;
            if on_border {
                assert_eq!(
                    &out[i..i + 4],
                    &[255, 255, 255, 255],
                    "border pixel ({x},{y}) must be pure white"
                );
            } else {
                assert!(
                    out[i] < 80,
                    "interior pixel ({x},{y}) should remain dark, got {}",
                    out[i]
                );
            }
        }
    }
}

#[test]
fn invalid_inputs_return_typed_errors() {
    let palette = DisplayPalette::builtin(ColorScheme::Mono1Bpp).unwrap();
    let params = LabTuneParams::default();
    assert_eq!(
        run_experiment(0, 8, &[], &palette, LabMethod::SimplexBlueNoise, &params),
        Err(LabError::ZeroDimension)
    );
    assert!(matches!(
        run_experiment(
            4,
            4,
            &[0u8; 12],
            &palette,
            LabMethod::SimplexBlueNoise,
            &params
        ),
        Err(LabError::InvalidRgbaLength {
            expected: 64,
            actual: 12
        })
    ));
    let bad_gamma = LabTuneParams {
        gamma: 0.0,
        ..params
    };
    assert!(matches!(
        run_experiment(
            2,
            2,
            &[0u8; 16],
            &palette,
            LabMethod::SimplexBlueNoise,
            &bad_gamma
        ),
        Err(LabError::InvalidParam { name: "gamma", .. })
    ));
}

#[test]
#[ignore]
fn bench_800x480_spectra6() {
    let palette = DisplayPalette::builtin_by_name("spectra_7_3_6color_v2").unwrap();
    let rgba = make_gradient_rgba(800, 480);
    let params = LabTuneParams::default();
    // Warm up one-time LUTs (sRGB + 64x64 blue noise) before timing.
    let _ = run_experiment(
        8,
        8,
        &rgba[..256],
        &palette,
        LabMethod::SimplexBlueNoise,
        &params,
    );
    for info in all_methods() {
        let method = LabMethod::from_id(info.id).unwrap();
        let out = run_experiment(800, 480, &rgba, &palette, method, &params).unwrap();
        eprintln!(
            "800x480 Spectra6 | {:24} | {:5} ms | {}",
            info.id, out.elapsed_ms, out.notes
        );
    }
}
