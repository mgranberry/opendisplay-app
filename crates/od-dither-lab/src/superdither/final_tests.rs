use od_imaging::ColorScheme;
use od_photo::DisplayPalette;

use crate::superdither::a4_kernels::{
    A4Kernels, A4_CHROMA_P_R, A4_LAMBDA_G, A4_LAMBDA_L, A4_LUMA_P_R,
};
use crate::superdither::a4_stencil::eval_stencil5_tensor_de;
use crate::superdither::cam16::{
    compute_cam16_metric_tensors, sym3_quad_form, Cam16ViewingConditions, SymMat3,
};
use crate::superdither::palette::{
    evaluate_forward_model_5site, rgba_to_superdither_targets, SuperditherPalette, D65_WHITE,
};
use crate::superdither::poisson::{run_screened_poisson_update, PanelGamutHull};
use crate::superdither::stencil::Stencil5;
use crate::superdither::tests::{filtered_perceptual_rms, make_rich_test_image};
use crate::superdither::warmstart::run_warm_start;
use crate::{run_experiment, LabMethod, LabTuneParams};

#[test]
fn cam16_ucs_monotonicity_neutral_axis_and_psd_metric_tensor() {
    let vc = Cam16ViewingConditions::dim_reflective(D65_WHITE);

    // 1. Strict monotonicity of J' along the neutral axis and near-zero chroma.
    let mut prev_j = -1.0f32;
    for step in 0..=10 {
        let t = step as f32 / 10.0;
        let ucs = vc.xyz_norm_to_ucs([t, t, t]);
        assert!(
            ucs[0] > prev_j,
            "J' must strictly increase along neutral axis: t={t}, prev={prev_j}, cur={}",
            ucs[0]
        );
        let chroma = ucs[1].hypot(ucs[2]);
        assert!(
            chroma < 3.0,
            "neutral axis chroma must stay small under dim L_A=20 adaptation at t={t}, got {chroma}"
        );
        prev_j = ucs[0];
    }
    assert!(
        (prev_j - 100.0).abs() < 1.0,
        "white [1,1,1] should map near J'=100, got {prev_j}"
    );

    // 2. Chromatic color produces substantial CAM16-UCS chroma.
    let red_ucs = vc.xyz_norm_to_ucs([0.45, 0.22, 0.03]);
    assert!(
        red_ucs[1].hypot(red_ucs[2]) > 20.0,
        "saturated red must have high CAM16-UCS chroma, got {:?}",
        red_ucs
    );

    // 3. Per-pixel 3x3 metric tensors G[m] are symmetric positive-semidefinite.
    let w = 24usize;
    let h = 16usize;
    let rgba = make_rich_test_image(w as u16, h as u16);
    let targets = rgba_to_superdither_targets(&rgba);
    let tensors = compute_cam16_metric_tensors(w, h, &targets.xyz_norm, &targets.lab, &vc, 0.75);
    assert_eq!(tensors.len(), w * h);

    let probes = [
        [1.0f32, 0.0, 0.0],
        [0.0, 1.0, 0.0],
        [0.0, 0.0, 1.0],
        [1.0, -1.0, 0.5],
        [-0.4, 0.7, -0.9],
    ];
    for (idx, &g) in tensors.iter().enumerate() {
        let (g00, g11, g22, g01, g02, g12) = (g[0], g[1], g[2], g[3], g[4], g[5]);
        assert!(
            g00.is_finite() && g11.is_finite() && g22.is_finite(),
            "non-finite tensor at {idx}: {g:?}"
        );
        assert!(g00 > 0.0 && g11 > 0.0 && g22 > 0.0, "diag <= 0 at {idx}");
        let m01 = g00 * g11 - g01 * g01;
        let det = g00 * (g11 * g22 - g12 * g12) - g01 * (g01 * g22 - g12 * g02)
            + g02 * (g01 * g12 - g11 * g02);
        assert!(m01 >= -1e-5, "2x2 minor < 0 at {idx}: {m01}");
        assert!(det >= -1e-5, "det(G) < 0 at {idx}: {det}");
        for &v in &probes {
            let q = sym3_quad_form(g, v);
            assert!(q >= -1e-5, "r^T G r < 0 at {idx}: {q}");
        }
    }
}

/// Direct full evaluation of `sum_m r[m]^T G r[m] + g00*(lambda_g*||grad r0||^2 + lambda_l*||Delta r0||^2)`
/// in f64 over the full padded support (zero-padded outside image bounds).
fn direct_a4_tensor_sobolev_energy(
    w: usize,
    h: usize,
    err: &[[f32; 3]],
    kernels: &A4Kernels,
    g: SymMat3,
) -> f64 {
    let pad = A4_CHROMA_P_R + 2;
    let pw = w + 2 * pad;
    let ph = h + 2 * pad;
    let ps: [&[f32]; 3] = [&kernels.p1, &kernels.p2, &kernels.p3];
    let rs = [
        A4_LUMA_P_R as isize,
        A4_CHROMA_P_R as isize,
        A4_CHROMA_P_R as isize,
    ];

    let mut r = vec![[0.0f64; 3]; ph * pw];
    for ch in 0..3 {
        let mut tmp = vec![0.0f64; ph * pw];
        let rp = rs[ch];
        for y in 0..h {
            let py = y + pad;
            for px in 0..pw {
                let x = px as isize - pad as isize;
                let mut acc = 0.0f64;
                for (k, &wk) in ps[ch].iter().enumerate() {
                    let sx = x + (k as isize - rp);
                    if sx >= 0 && (sx as usize) < w {
                        acc += f64::from(wk) * f64::from(err[y * w + sx as usize][ch]);
                    }
                }
                tmp[py * pw + px] = acc;
            }
        }
        for py in 0..ph {
            for px in 0..pw {
                let mut acc = 0.0f64;
                for (k, &wk) in ps[ch].iter().enumerate() {
                    let sy = py as isize + (k as isize - rp);
                    if sy >= 0 && (sy as usize) < ph {
                        acc += f64::from(wk) * tmp[sy as usize * pw + px];
                    }
                }
                r[py * pw + px][ch] = acc;
            }
        }
    }

    let mut total = 0.0f64;
    let mut grad2 = 0.0f64;
    let mut lap2 = 0.0f64;
    for py in 0..ph {
        for px in 0..pw {
            let v = r[py * pw + px];
            total += f64::from(g[0]) * v[0] * v[0]
                + f64::from(g[1]) * v[1] * v[1]
                + f64::from(g[2]) * v[2] * v[2]
                + 2.0
                    * (f64::from(g[3]) * v[0] * v[1]
                        + f64::from(g[4]) * v[0] * v[2]
                        + f64::from(g[5]) * v[1] * v[2]);

            let c = v[0];
            let rx = if px + 1 < pw {
                r[py * pw + px + 1][0]
            } else {
                0.0
            };
            let ry = if py + 1 < ph {
                r[(py + 1) * pw + px][0]
            } else {
                0.0
            };
            let lx = if px > 0 { r[py * pw + px - 1][0] } else { 0.0 };
            let uy = if py > 0 {
                r[(py - 1) * pw + px][0]
            } else {
                0.0
            };
            grad2 += (rx - c) * (rx - c) + (ry - c) * (ry - c);
            if px == 0 {
                grad2 += c * c;
            }
            if py == 0 {
                grad2 += c * c;
            }
            let lap = lx + rx + uy + ry - 4.0 * c;
            lap2 += lap * lap;
        }
    }
    total
        + f64::from(g[0])
            * (f64::from(kernels.lambda_g) * grad2 + f64::from(kernels.lambda_l) * lap2)
}

#[test]
fn a4_o1_tensor_and_full_sobolev_delta_matches_direct_energy() {
    let w = 22usize;
    let h = 18usize;
    let kernels = A4Kernels::build(1.0, A4_LAMBDA_G, A4_LAMBDA_L);
    let mut err = vec![[0.0f32; 3]; w * h];
    for y in 0..h {
        for x in 0..w {
            err[y * w + x] = [
                (((x * 31 + y * 47) % 89) as f32 / 89.0) - 0.5,
                (((x * 19 + y * 59) % 73) as f32 / 73.0) - 0.5,
                (((x * 43 + y * 23) % 67) as f32 / 67.0) - 0.5,
            ];
        }
    }
    // Non-diagonal symmetric positive-definite 3x3 tensor.
    let g: SymMat3 = [1.4, 0.9, 0.7, 0.25, -0.15, 0.18];
    let c_pe9 = kernels.init_cpe9(w, h, &err, false);
    let base = direct_a4_tensor_sobolev_energy(w, h, &err, &kernels, g);

    for (x, y, delta) in [
        (0, 0, [0.31f32, -0.22, 0.17]),
        (11, 9, [-0.41, 0.28, -0.19]),
        (21, 17, [0.24, 0.15, -0.33]),
    ] {
        let mut st = Stencil5 { u: [[0.0; 3]; 5] };
        st.u[0] = delta;
        let o1_de = eval_stencil5_tensor_de(w, h, x, y, &st, &c_pe9, g, &kernels.stencil, false);

        let mut err_after = err.clone();
        for ch in 0..3 {
            err_after[y * w + x][ch] += delta[ch];
        }
        let direct_de = direct_a4_tensor_sobolev_energy(w, h, &err_after, &kernels, g) - base;
        let diff = (f64::from(o1_de) - direct_de).abs();
        assert!(
            diff < 1e-4,
            "A4 O(1) 3x3 tensor + full Sobolev ΔE mismatch at ({x},{y}): o1={o1_de:.6}, direct={direct_de:.6}, diff={diff:.2e}"
        );
    }
}

#[test]
fn screened_poisson_keeps_targets_in_hull_and_reduces_filtered_residual() {
    let palettes = [
        (
            "spectra6",
            DisplayPalette::builtin_by_name("spectra_7_3_6color_v2").unwrap(),
            8usize,
        ),
        (
            "bwry",
            DisplayPalette::builtin(ColorScheme::Bwry2Bpp).unwrap(),
            4usize,
        ),
        (
            "mono",
            DisplayPalette::builtin(ColorScheme::Mono1Bpp).unwrap(),
            0usize,
        ),
    ];

    let w = 32usize;
    let h = 24usize;
    let rgba = make_rich_test_image(w as u16, h as u16);
    let targets = rgba_to_superdither_targets(&rgba);
    let kernels = A4Kernels::build(1.0, A4_LAMBDA_G, A4_LAMBDA_L);

    for (name, disp, expected_faces) in &palettes {
        let pal = SuperditherPalette::from_palette(disp);
        let hull = PanelGamutHull::from_palette(&pal);
        assert_eq!(
            hull.face_count(),
            *expected_faces,
            "{name} hull face count mismatch"
        );

        let ws = run_warm_start(w, h, &targets.opp, &targets.lab, &pal, 0.5);
        let (xyz_prime, opp_prime) = run_screened_poisson_update(
            w,
            h,
            &ws.halftone,
            &targets.xyz_norm,
            &pal,
            &kernels,
            &hull,
        );

        // Every updated target X_t' must lie inside G_panel.
        for (i, &p) in xyz_prime.iter().enumerate() {
            assert!(
                hull.contains(p, 1e-4),
                "{name}: updated target pixel {i} escaped G_panel: {p:?}"
            );
        }

        // Filtered residual against X_t' must be <= filtered residual against original X_pref.
        let rendered_opp = evaluate_forward_model_5site(w, h, &ws.halftone, &pal);
        let filt_h = kernels.filter_opp_psf(w, h, &rendered_opp);
        let filt_orig = kernels.filter_opp_psf(w, h, &targets.opp);
        let filt_new = kernels.filter_opp_psf(w, h, &opp_prime);

        let mse = |a: &[[f32; 3]], b: &[[f32; 3]]| -> f64 {
            a.iter()
                .zip(b.iter())
                .map(|(u, v)| {
                    let d0 = f64::from(u[0] - v[0]);
                    let d1 = f64::from(u[1] - v[1]);
                    let d2 = f64::from(u[2] - v[2]);
                    d0 * d0 + d1 * d1 + d2 * d2
                })
                .sum::<f64>()
                / a.len() as f64
        };
        let res_before = mse(&filt_h, &filt_orig);
        let res_after = mse(&filt_h, &filt_new);
        assert!(
            res_after <= res_before + 1e-6,
            "{name}: screened-Poisson increased filtered residual: before={res_before:.6}, after={res_after:.6}"
        );
    }
}

#[test]
fn superdither_final_is_deterministic_with_valid_indices_across_palettes() {
    let palettes = [
        DisplayPalette::builtin_by_name("spectra_7_3_6color_v2").unwrap(),
        DisplayPalette::builtin(ColorScheme::Bwry2Bpp).unwrap(),
        DisplayPalette::builtin(ColorScheme::Mono1Bpp).unwrap(),
    ];
    let w = 64u16;
    let h = 64u16;
    let rgba = make_rich_test_image(w, h);
    let params = LabTuneParams {
        edge_weight: 0.6,
        dbs_passes: 2,
        ..LabTuneParams::default()
    };

    for pal in &palettes {
        let max_idx = pal.provenance().scheme.palette_len();
        let a = run_experiment(w, h, &rgba, pal, LabMethod::SuperditherFinal, &params).unwrap();
        let b = run_experiment(w, h, &rgba, pal, LabMethod::SuperditherFinal, &params).unwrap();
        assert_eq!(a.result.canonical_pixels, b.result.canonical_pixels);
        assert_eq!(a.result.fingerprint, b.result.fingerprint);
        assert!(a.result.canonical_pixels.iter().all(|&c| c < max_idx));
    }
}

#[test]
#[ignore]
fn bench_superdither_final_800x480() {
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

    let _ = run_experiment(
        8,
        8,
        &rgba[..256],
        &palettes[0].1,
        LabMethod::SuperditherFinal,
        &LabTuneParams::default(),
    );

    for (label, pal) in &palettes {
        for (method, passes) in [
            (LabMethod::BaselineAtkinsonDbs, 2u8),
            (LabMethod::SuperditherV1, 2u8),
            (LabMethod::SuperditherFinal, 2u8),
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
