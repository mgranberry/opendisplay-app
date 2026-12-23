//! Superdither v1 (A1 + A2 + A3 + A5):
//! - A1: Measured linear XYZ + S-CIELAB opponent + dynamic 4-tet R–G MBVT +
//!   soft harmonic candidate subsetting + edge-modulated blue-noise warm-start
//! - A2: Local Weber-Fechner metric tensor + reflective Näsänen-Sullivan &
//!   Mullen CSFs + exact O(1) Sobolev gradient kernel collapse + 2-phase
//!   odd/even strip-parallel `f32` DBS with energy-delta-gated active set
//! - A3: 5-site 4-connected pairwise optical dot gain (analytical Yule-Nielsen
//!   `n = 1.25` in sharpened CAT16 cone-reflectance space)
//! - A5: Coupled 2-site near-isoluminant metameric pair substitutions (Pass 2+)

pub(crate) mod a4_kernels;
pub(crate) mod a4_stencil;
pub(crate) mod a4_sweep;
pub(crate) mod cam16;
pub(crate) mod kernels;
pub(crate) mod palette;
pub(crate) mod poisson;
pub(crate) mod stencil;
pub(crate) mod sweep;
pub(crate) mod warmstart;

#[cfg(test)]
mod final_tests;
#[cfg(test)]
mod tests;

use od_photo::DisplayPalette;

use self::a4_kernels::{A4Kernels, A4_LAMBDA_G, A4_LAMBDA_L};
use self::a4_sweep::run_a4_dbs_pass;
use self::cam16::{compute_cam16_metric_tensors, Cam16ViewingConditions};
use self::kernels::{compute_metric_tensor, SuperditherKernels};
use self::palette::{
    evaluate_forward_model_5site, rgba_to_superdither_targets, SuperditherPalette,
};
use self::poisson::{run_screened_poisson_update, PanelGamutHull};
use self::sweep::run_strip_parallel_dbs;
use self::warmstart::run_warm_start;

/// Run Superdither v1 on preprocessed RGBA8888 pixels and a measured
/// [`DisplayPalette`], returning canonical logical ink indices.
pub(crate) fn dither_superdither_v1(
    width: usize,
    height: usize,
    rgba: &[u8],
    display_palette: &DisplayPalette,
    edge_weight: f32,
    passes: u8,
) -> Vec<u8> {
    let n = width * height;
    if n == 0 {
        return Vec::new();
    }

    let palette = SuperditherPalette::from_palette(display_palette);
    if palette.len() <= 1 {
        return vec![palette.canonical.first().copied().unwrap_or(0); n];
    }

    let targets = rgba_to_superdither_targets(rgba);

    // A1: MBVT + soft harmonic candidate bitmask + edge-modulated blue-noise warm-start.
    let mut ws = run_warm_start(
        width,
        height,
        &targets.opp,
        &targets.lab,
        &palette,
        edge_weight,
    );
    if passes == 0 {
        return ws
            .halftone
            .into_iter()
            .map(|i| palette.canonical[usize::from(i)])
            .collect();
    }

    // A2 + A3: Forward model error, Weber-Fechner metric tensor, and rank-2 Sobolev c_pe init.
    let rendered_opp = evaluate_forward_model_5site(width, height, &ws.halftone, &palette);
    let mut err = Vec::with_capacity(n);
    for i in 0..n {
        err.push([
            rendered_opp[i][0] - targets.opp[i][0],
            rendered_opp[i][1] - targets.opp[i][1],
            rendered_opp[i][2] - targets.opp[i][2],
        ]);
    }

    let kernels = SuperditherKernels::build(edge_weight);
    let mut c_pe = kernels.init_cpe(width, height, &err, palette.is_grayscale);
    let metric = compute_metric_tensor(width, height, &targets.xyz_norm, &targets.lab, edge_weight);

    // A2 + A3 + A5: 2-phase odd/even strip-parallel DBS sweep.
    run_strip_parallel_dbs(
        width,
        height,
        &mut ws.halftone,
        &mut c_pe,
        &palette,
        &kernels,
        &metric,
        &ws.cand_mask,
        passes,
    );

    ws.halftone
        .into_iter()
        .map(|i| palette.canonical[usize::from(i)])
        .collect()
}

/// Run Complete Superdither (A1–A6):
/// - A1: MBVT + soft harmonic candidate subsetting + edge-modulated blue-noise warm-start
/// - A3: 5-site 4-connected Yule-Nielsen (`n = 1.25`) optical dot-gain forward model
/// - A4: Full 3×3 symmetric CAM16-UCS perceptual metric tensor + wider reflective
///   CSFs (9×9 luma, 11×11 chroma) + full Sobolev (`lambda_g = 0.35, lambda_l = 0.08`)
/// - A5: Coupled 2-site near-isoluminant metameric pair substitutions (Pass 2+)
/// - A6: Pass 1 annealed (`1.3× sigma`) -> screened-Poisson outer joint tone/gamut
///   update + analytical convex-hull projection -> Passes 2–`max(passes, 6)` with
///   8-connected swaps and `< 0.05%` early-exit active-set convergence.
pub(crate) fn dither_superdither_final(
    width: usize,
    height: usize,
    rgba: &[u8],
    display_palette: &DisplayPalette,
    edge_weight: f32,
    passes: u8,
) -> Vec<u8> {
    let n = width * height;
    if n == 0 {
        return Vec::new();
    }

    let palette = SuperditherPalette::from_palette(display_palette);
    if palette.len() <= 1 {
        return vec![palette.canonical.first().copied().unwrap_or(0); n];
    }

    let targets = rgba_to_superdither_targets(rgba);

    // A1: Warm-start.
    let mut ws = run_warm_start(
        width,
        height,
        &targets.opp,
        &targets.lab,
        &palette,
        edge_weight,
    );
    if passes == 0 {
        return ws
            .halftone
            .into_iter()
            .map(|i| palette.canonical[usize::from(i)])
            .collect();
    }

    let vc = Cam16ViewingConditions::dim_reflective(palette.paper_white);
    let metric = compute_cam16_metric_tensors(
        width,
        height,
        &targets.xyz_norm,
        &targets.lab,
        &vc,
        edge_weight,
    );

    // Pass 1: annealed 1.3x sigma kernels, toggles + 8-connected swaps.
    let kernels_annealed = A4Kernels::build(1.3, A4_LAMBDA_G, A4_LAMBDA_L);
    let rendered_opp = evaluate_forward_model_5site(width, height, &ws.halftone, &palette);
    let mut err = Vec::with_capacity(n);
    for i in 0..n {
        err.push([
            rendered_opp[i][0] - targets.opp[i][0],
            rendered_opp[i][1] - targets.opp[i][1],
            rendered_opp[i][2] - targets.opp[i][2],
        ]);
    }
    let mut c_pe9 = kernels_annealed.init_cpe9(width, height, &err, palette.is_grayscale);
    let mut dirty_curr = vec![true; n];
    let mut dirty_next = vec![false; n];
    let _ = run_a4_dbs_pass(
        width,
        height,
        &mut ws.halftone,
        &mut c_pe9,
        &palette,
        &kernels_annealed,
        &metric,
        &ws.cand_mask,
        &dirty_curr,
        &mut dirty_next,
        0,
        false,
    );

    // A6: Screened-Poisson outer joint tone/gamut update + convex-hull projection.
    let kernels_main = A4Kernels::build(1.0, A4_LAMBDA_G, A4_LAMBDA_L);
    let hull = PanelGamutHull::from_palette(&palette);
    let (_xyz_t_prime, opp_t_prime) = run_screened_poisson_update(
        width,
        height,
        &ws.halftone,
        &targets.xyz_norm,
        &palette,
        &kernels_main,
        &hull,
    );

    // Recompute filtered residual against updated target X_t' with un-annealed A4 kernels.
    let rendered_after_p1 = evaluate_forward_model_5site(width, height, &ws.halftone, &palette);
    for i in 0..n {
        err[i] = [
            rendered_after_p1[i][0] - opp_t_prime[i][0],
            rendered_after_p1[i][1] - opp_t_prime[i][1],
            rendered_after_p1[i][2] - opp_t_prime[i][2],
        ];
    }
    let mut c_pe9 = kernels_main.init_cpe9(width, height, &err, palette.is_grayscale);
    dirty_curr.fill(true);

    // Passes 2..=max(passes, 6): toggles + 8-connected swaps + A5 metameric pairs,
    // with energy-gated active-set early exit once < 0.05% of pixels change on Pass 4+.
    let total_passes = passes.max(6);
    for pass in 1..total_passes {
        let changes = run_a4_dbs_pass(
            width,
            height,
            &mut ws.halftone,
            &mut c_pe9,
            &palette,
            &kernels_main,
            &metric,
            &ws.cand_mask,
            &dirty_curr,
            &mut dirty_next,
            pass,
            true,
        );
        if changes == 0 || (pass >= 3 && changes * 2000 < n) {
            break;
        }
        std::mem::swap(&mut dirty_curr, &mut dirty_next);
    }

    ws.halftone
        .into_iter()
        .map(|i| palette.canonical[usize::from(i)])
        .collect()
}
