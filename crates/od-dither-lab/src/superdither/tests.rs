use od_imaging::ColorScheme;
use od_photo::DisplayPalette;

use crate::superdither::kernels::{SuperditherKernels, LUMA_P_R};
use crate::superdither::palette::{
    evaluate_forward_model_5site, rgba_to_superdither_targets, SuperditherPalette,
};
use crate::{run_experiment, LabMethod, LabTuneParams};

pub(super) fn make_rich_test_image(width: u16, height: u16) -> Vec<u8> {
    let w = usize::from(width);
    let h = usize::from(height);
    let mut rgba = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            let fx = x as f32 / w.max(1) as f32;
            let fy = y as f32 / h.max(1) as f32;
            // Mix smooth ramps, dark shadows, and sharp edges.
            let stripe = if ((x / 16) + (y / 16)) & 1 == 0 {
                0.08
            } else {
                -0.08
            };
            let r = ((0.15 + 0.80 * fx + stripe).clamp(0.0, 1.0) * 255.0) as u8;
            let g = ((0.10 + 0.85 * fy - stripe).clamp(0.0, 1.0) * 255.0) as u8;
            let b = ((0.50 * (1.0 - fx) + 0.45 * fy).clamp(0.0, 1.0) * 255.0) as u8;
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
    }
    rgba
}

/// Direct full evaluation of `||p_1 * e_1||^2 + lambda_g * ||grad(p_1 * e_1)||^2`
/// over the full padded support (zero-padded outside image bounds).
fn direct_sobolev_energy(w: usize, h: usize, e1: &[f32], p1: &[f32], lambda_g: f32) -> f64 {
    let r = LUMA_P_R as isize;
    let pw = w + 2 * LUMA_P_R;
    let ph = h + 2 * LUMA_P_R;
    let mut tmp = vec![0.0f64; ph * pw];
    let mut u = vec![0.0f64; ph * pw];

    // Separable horizontal p1 * e1 into padded grid.
    for y in 0..h {
        let py = y + LUMA_P_R;
        for px in 0..pw {
            let x = px as isize - r;
            let mut acc = 0.0f64;
            for (k, &wk) in p1.iter().enumerate() {
                let sx = x + (k as isize - r);
                if sx >= 0 && (sx as usize) < w {
                    acc += f64::from(wk) * f64::from(e1[y * w + sx as usize]);
                }
            }
            tmp[py * pw + px] = acc;
        }
    }

    // Separable vertical p1 * tmp into padded grid.
    for py in 0..ph {
        for px in 0..pw {
            let mut acc = 0.0f64;
            for (k, &wk) in p1.iter().enumerate() {
                let sy = py as isize + (k as isize - r);
                if sy >= 0 && (sy as usize) < ph {
                    acc += f64::from(wk) * tmp[sy as usize * pw + px];
                }
            }
            u[py * pw + px] = acc;
        }
    }

    let mut l2 = 0.0f64;
    let mut grad2 = 0.0f64;
    for py in 0..ph {
        for px in 0..pw {
            let v = u[py * pw + px];
            l2 += v * v;
            let vx = if px + 1 < pw {
                u[py * pw + px + 1]
            } else {
                0.0
            };
            let vy = if py + 1 < ph {
                u[(py + 1) * pw + px]
            } else {
                0.0
            };
            let dx = vx - v;
            let dy = vy - v;
            grad2 += dx * dx + dy * dy;
            // Include left/top boundary forward differences from 0 into u[0].
            if px == 0 {
                grad2 += v * v;
            }
            if py == 0 {
                grad2 += v * v;
            }
        }
    }
    l2 + f64::from(lambda_g) * grad2
}

#[test]
fn superdither_sobolev_o1_delta_matches_direct_energy() {
    let w = 24usize;
    let h = 20usize;
    let kernels = SuperditherKernels::build(0.75);

    // Deterministic non-trivial error field.
    let mut err = vec![[0.0f32; 3]; w * h];
    for y in 0..h {
        for x in 0..w {
            let v = (((x * 37 + y * 53) % 97) as f32 / 97.0) - 0.5;
            err[y * w + x][0] = v;
        }
    }
    let c_pe = kernels.init_cpe(w, h, &err, true);
    let e1: Vec<f32> = err.iter().map(|v| v[0]).collect();
    let base_energy = direct_sobolev_energy(w, h, &e1, &kernels.p1, kernels.lambda_g);

    // Test interior, edge, and corner single-pixel toggles.
    let probes = [
        (0, 0, 0.37f32),
        (12, 10, -0.42),
        (23, 19, 0.29),
        (5, 0, -0.18),
    ];
    for (x, y, delta) in probes {
        let idx = y * w + x;
        let o1_de = 2.0 * delta * c_pe[idx][0] + delta * delta * kernels.stencil[0].c00;

        let mut e1_after = e1.clone();
        e1_after[idx] += delta;
        let direct_de =
            direct_sobolev_energy(w, h, &e1_after, &kernels.p1, kernels.lambda_g) - base_energy;

        let diff = (f64::from(o1_de) - direct_de).abs();
        assert!(
            diff < 1e-4,
            "Sobolev O(1) ΔE mismatch at ({x},{y}): o1={o1_de:.6}, direct={direct_de:.6}, diff={diff:.2e}"
        );
    }
}

#[test]
fn superdither_5site_dot_gain_reproduces_solid_and_checkerboard() {
    let disp = DisplayPalette::builtin_by_name("spectra_7_3_6color_v2").unwrap();
    let pal = SuperditherPalette::from_palette(&disp);
    let w = 12usize;
    let h = 12usize;

    // 1. Solid region reproduces exact ink opponent reflectance everywhere.
    for ink in 0..pal.len() {
        let solid = vec![ink as u8; w * h];
        let fwd = evaluate_forward_model_5site(w, h, &solid, &pal);
        for &o in &fwd {
            for ch in 0..3 {
                assert!(
                    (o[ch] - pal.opp[ink][ch]).abs() < 1e-6,
                    "solid ink {ink} mismatch on ch {ch}"
                );
            }
        }
    }

    // 2. Interior of a 2×2 checkerboard of any pair (a, b) reproduces exact o_yn(a, b).
    for a in 0..pal.len() {
        for b in (a + 1)..pal.len() {
            let mut chk = vec![0u8; w * h];
            for y in 0..h {
                for x in 0..w {
                    chk[y * w + x] = if (x + y) & 1 == 0 { a as u8 } else { b as u8 };
                }
            }
            let fwd = evaluate_forward_model_5site(w, h, &chk, &pal);
            // Average over an interior 2×2 block (all 4 neighbors strictly in bounds).
            let mut avg = [0.0f32; 3];
            for dy in 4..6 {
                for dx in 4..6 {
                    let o = fwd[dy * w + dx];
                    avg[0] += 0.25 * o[0];
                    avg[1] += 0.25 * o[1];
                    avg[2] += 0.25 * o[2];
                }
            }
            let expected = pal.o_yn[a][b];
            for ch in 0..3 {
                assert!(
                    (avg[ch] - expected[ch]).abs() < 1e-5,
                    "checkerboard ({a},{b}) ch {ch}: got {}, expected {}",
                    avg[ch],
                    expected[ch]
                );
            }
        }
    }
    // 3. Spectra 6 dynamically derives non-empty metameric replacement pairs for {W, K}.
    let wk_cands = pal.metameric_candidates(pal.white_idx, pal.black_idx);
    assert!(
        !wk_cands.is_empty(),
        "Spectra 6 must dynamically derive near-isoluminant metameric pairs for {{W, K}}"
    );
}

#[test]
fn superdither_strip_parallel_is_deterministic_across_palettes() {
    let palettes = [
        DisplayPalette::builtin_by_name("spectra_7_3_6color_v2").unwrap(),
        DisplayPalette::builtin(ColorScheme::Bwry2Bpp).unwrap(),
        DisplayPalette::builtin(ColorScheme::Mono1Bpp).unwrap(),
    ];
    // 64×64 exercises multi-strip 2-phase parallel sweeps (>= 2 strips).
    let w = 64u16;
    let h = 64u16;
    let rgba = make_rich_test_image(w, h);
    let params = LabTuneParams {
        edge_weight: 0.6,
        dbs_passes: 3,
        ..LabTuneParams::default()
    };

    for pal in &palettes {
        let max_idx = pal.provenance().scheme.palette_len();
        let a = run_experiment(w, h, &rgba, pal, LabMethod::SuperditherV1, &params).unwrap();
        let b = run_experiment(w, h, &rgba, pal, LabMethod::SuperditherV1, &params).unwrap();
        assert_eq!(a.result.canonical_pixels, b.result.canonical_pixels);
        assert_eq!(a.result.fingerprint, b.result.fingerprint);
        assert!(a.result.canonical_pixels.iter().all(|&c| c < max_idx));
    }
}

/// Filtered perceptual RMS residual in S-CIELAB opponent space (Näsänen-Sullivan
/// + Mullen CSFs) for apples-to-apples quality benchmarking.
pub(super) fn filtered_perceptual_rms(
    w: usize,
    h: usize,
    rgba: &[u8],
    canonical: &[u8],
    display_palette: &DisplayPalette,
) -> f32 {
    let pal = SuperditherPalette::from_palette(display_palette);
    let targets = rgba_to_superdither_targets(rgba);
    let rendered_opp = evaluate_forward_model_5site(w, h, canonical, &pal);
    let n = w * h;
    let mut err = Vec::with_capacity(n);
    for i in 0..n {
        err.push([
            rendered_opp[i][0] - targets.opp[i][0],
            rendered_opp[i][1] - targets.opp[i][1],
            rendered_opp[i][2] - targets.opp[i][2],
        ]);
    }
    // Filtered MSE = <e, c_pp * e> / N (pure Näsänen-Sullivan + Mullen CSFs, lambda_g = 0).
    let kernels_pure = SuperditherKernels::build_with_lambda(0.0);
    let cpe = kernels_pure.init_cpe(w, h, &err, pal.is_grayscale);
    let mut sum = 0.0f64;
    for i in 0..n {
        let e = err[i];
        let c = cpe[i];
        sum += f64::from(e[0] * c[0] + 0.70 * e[1] * c[1] + 0.50 * e[2] * c[2]);
    }
    (sum.max(0.0) / n as f64).sqrt() as f32
}

#[test]
#[ignore]
fn bench_superdither_v1_vs_baseline_800x480() {
    let w = 800u16;
    let h = 480u16;
    let rgba = make_rich_test_image(w, h);
    let palettes = [
        (
            "Spectra6",
            DisplayPalette::builtin_by_name("spectra_7_3_6color_v2").unwrap(),
        ),
        (
            "Mono",
            DisplayPalette::builtin(ColorScheme::Mono1Bpp).unwrap(),
        ),
    ];

    // Warm up LUTs.
    let _ = run_experiment(
        8,
        8,
        &rgba[..256],
        &palettes[0].1,
        LabMethod::SuperditherV1,
        &LabTuneParams::default(),
    );

    for (label, pal) in &palettes {
        for (method, passes) in [
            (LabMethod::BaselineAtkinsonDbs, 2u8),
            (LabMethod::SuperditherV1, 2u8),
            (LabMethod::SuperditherV1, 4u8),
        ] {
            let params = LabTuneParams {
                dbs_passes: passes,
                ..LabTuneParams::default()
            };
            let out = run_experiment(w, h, &rgba, pal, method, &params).unwrap();
            let rms = filtered_perceptual_rms(
                usize::from(w),
                usize::from(h),
                &rgba,
                &out.result.canonical_pixels,
                pal,
            );
            eprintln!(
                "800x480 {:8} | {:24} (p={}) | {:5} ms | filtered_rms = {:.5}",
                label,
                method.id(),
                passes,
                out.elapsed_ms,
                rms
            );
        }
    }
}

#[test]
fn skin_tone_patch_preserves_warm_balance_without_blue_green_artifacts() {
    let pal = DisplayPalette::builtin_by_name("spectra_7_3_6color_v2").unwrap();
    let w = 64u16;
    let h = 64u16;
    let n = usize::from(w) * usize::from(h);
    let mut rgba = Vec::with_capacity(n * 4);
    for _ in 0..n {
        rgba.extend_from_slice(&[224, 172, 140, 255]);
    }
    let params = LabTuneParams {
        edge_weight: 0.5,
        dbs_passes: 2,
        ..LabTuneParams::default()
    };

    // Spectra 6 canonical indices: 0=Black, 1=White, 2=Yellow, 3=Red, 4=Blue, 5=Green.
    for method in [LabMethod::SuperditherV1, LabMethod::SuperditherFinal] {
        let out = run_experiment(w, h, &rgba, &pal, method, &params).unwrap();
        let mut counts = [0usize; 6];
        for &idx in &out.result.canonical_pixels {
            counts[usize::from(idx)] += 1;
        }
        let pct = |i: usize| 100.0 * counts[i] as f32 / n as f32;
        let bg_pct = pct(4) + pct(5);
        eprintln!(
            "{:20} skin(224,172,140): K={:.1}% W={:.1}% Y={:.1}% R={:.1}% B={:.1}% G={:.1}% (B+G={:.2}%)",
            method.id(),
            pct(0),
            pct(1),
            pct(2),
            pct(3),
            pct(4),
            pct(5),
            bg_pct
        );
        assert!(
            bg_pct < 2.0,
            "{}: skin tone patch used {:.2}% Blue+Green pixels (expected < 2%): counts={counts:?}",
            method.id(),
            bg_pct
        );
        assert!(
            pct(3) >= 10.0 && pct(1) >= 20.0 && pct(2) >= 5.0,
            "{}: skin tone patch lost warm Red/Yellow/White balance: K={:.1}% W={:.1}% Y={:.1}% R={:.1}%",
            method.id(),
            pct(0),
            pct(1),
            pct(2),
            pct(3),
        );
    }
}
