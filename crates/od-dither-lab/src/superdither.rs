//! Superdither v1 (A1 + A2 + A3 + A5):
//! - A1: Measured linear XYZ + S-CIELAB opponent + dynamic 4-tet R–G MBVT +
//!   soft harmonic candidate subsetting + edge-modulated blue-noise warm-start
//! - A2: Local Weber-Fechner metric tensor + reflective Näsänen-Sullivan &
//!   Mullen CSFs + exact O(1) Sobolev gradient kernel collapse + 2-phase
//!   odd/even strip-parallel `f32` DBS with energy-delta-gated active set
//! - A3: 5-site 4-connected pairwise optical dot gain (analytical Yule-Nielsen
//!   `n = 1.25` in sharpened CAT16 cone-reflectance space)
//! - A5: Coupled 2-site near-isoluminant metameric pair substitutions (Pass 2+)

pub(crate) mod kernels;
pub(crate) mod palette;
pub(crate) mod stencil;
pub(crate) mod sweep;
pub(crate) mod warmstart;

#[cfg(test)]
mod tests;

use od_photo::DisplayPalette;

use self::kernels::{compute_metric_tensor, SuperditherKernels};
use self::palette::{
    evaluate_forward_model_5site, rgba_to_superdither_targets, SuperditherPalette,
};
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
