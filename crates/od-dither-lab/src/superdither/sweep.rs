//! 2-phase odd/even strip-parallel `f32` DBS sweep with:
//! - A2 energy-delta-gated active-set tracking (7×7 for large |ΔE|, 3×3 for small)
//! - A3 exact 5-site 4-connected Yule-Nielsen dot-gain stencil & fused scatter
//! - A5 coupled 2-site near-isoluminant metameric pair substitutions (Pass 2+)

use crate::superdither::kernels::{SuperditherKernels, K_R};
use crate::superdither::palette::SuperditherPalette;
use crate::superdither::stencil::{
    compute_stencil5, eval_pair_de, eval_stencil5_de, fused_scatter_5site, Stencil5,
};

/// Shared read-only context for strip workers.
struct SweepCtx<'a> {
    width: usize,
    height: usize,
    palette: &'a SuperditherPalette,
    kernels: &'a SuperditherKernels,
    metric: &'a [[f32; 4]],
    cand_mask: &'a [u16],
    dirty_curr: &'a [bool],
    pass: u8,
}

/// Run `passes` iterations of 2-phase odd/even strip-parallel DBS refinement.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_strip_parallel_dbs(
    width: usize,
    height: usize,
    halftone: &mut [u8],
    c_pe: &mut [[f32; 3]],
    palette: &SuperditherPalette,
    kernels: &SuperditherKernels,
    metric: &[[f32; 4]],
    cand_mask: &[u16],
    passes: u8,
) {
    let n = width * height;
    if passes == 0 || palette.len() <= 1 || n == 0 {
        return;
    }

    let mut dirty_curr = vec![true; n];
    let mut dirty_next = vec![false; n];

    // Minimum strip height >= 2 * (K_R + 2) = 20 rows guarantees even/odd halos
    // never overlap when split at the midpoints of the opposite parity strips.
    let min_strip_h = 2 * (K_R + 2);
    let max_strips = (height / min_strip_h).min(8);
    let num_strips = if max_strips >= 2 {
        max_strips & !1 // even number of strips (2, 4, 6, or 8)
    } else {
        1
    };

    for pass in 0..passes {
        dirty_next.fill(false);
        let ctx = SweepCtx {
            width,
            height,
            palette,
            kernels,
            metric,
            cand_mask,
            dirty_curr: &dirty_curr,
            pass,
        };

        let changes = if num_strips == 1 {
            sweep_strip(&ctx, 0, height, 0, halftone, c_pe, &mut dirty_next)
        } else {
            let mut total = 0usize;
            for phase in 0..2usize {
                total += run_parity_phase(&ctx, num_strips, phase, halftone, c_pe, &mut dirty_next);
            }
            total
        };

        if changes == 0 {
            break;
        }
        std::mem::swap(&mut dirty_curr, &mut dirty_next);
    }
}

/// Execute one parity phase (`phase = 0` for even strips, `1` for odd strips)
/// in parallel using `std::thread::scope` over disjoint `&mut` row slices
/// (zero locks, zero atomics, zero `unsafe`).
fn run_parity_phase(
    ctx: &SweepCtx<'_>,
    num_strips: usize,
    phase: usize,
    halftone: &mut [u8],
    c_pe: &mut [[f32; 3]],
    dirty_next: &mut [bool],
) -> usize {
    let h = ctx.height;
    let w = ctx.width;
    let bounds: Vec<usize> = (0..=num_strips).map(|i| (i * h) / num_strips).collect();

    let active_strips: Vec<usize> = (phase..num_strips).step_by(2).collect();
    let mut slice_cuts = Vec::with_capacity(active_strips.len() + 1);
    slice_cuts.push(0usize);
    for pair in active_strips.windows(2) {
        let between = pair[0] + 1;
        slice_cuts.push((bounds[between] + bounds[between + 1]) / 2);
    }
    slice_cuts.push(h);

    let mut rem_h = halftone;
    let mut rem_cpe = c_pe;
    let mut rem_dn = dirty_next;
    let mut tasks = Vec::with_capacity(active_strips.len());

    for (idx, &strip) in active_strips.iter().enumerate() {
        let slice_y0 = slice_cuts[idx];
        let slice_y1 = slice_cuts[idx + 1];
        let len = (slice_y1 - slice_y0) * w;
        let (h_part, h_rest) = rem_h.split_at_mut(len);
        let (c_part, c_rest) = rem_cpe.split_at_mut(len);
        let (d_part, d_rest) = rem_dn.split_at_mut(len);
        rem_h = h_rest;
        rem_cpe = c_rest;
        rem_dn = d_rest;
        tasks.push((
            bounds[strip],
            bounds[strip + 1],
            slice_y0,
            h_part,
            c_part,
            d_part,
        ));
    }

    std::thread::scope(|s| {
        let handles: Vec<_> = tasks
            .into_iter()
            .map(|(y0, y1, slice_y0, h_part, c_part, d_part)| {
                s.spawn(move || sweep_strip(ctx, y0, y1, slice_y0, h_part, c_part, d_part))
            })
            .collect();
        handles.into_iter().map(|jh| jh.join().unwrap()).sum()
    })
}

/// Sweep rows `y0..y1` (in global image coordinates) backed by local slices
/// starting at `slice_y0`.
fn sweep_strip(
    ctx: &SweepCtx<'_>,
    y0: usize,
    y1: usize,
    slice_y0: usize,
    halftone: &mut [u8],
    c_pe: &mut [[f32; 3]],
    dirty_next: &mut [bool],
) -> usize {
    let w = ctx.width;
    let slice_h = halftone.len() / w;
    let k_len = ctx.palette.len();
    let is_gray = ctx.palette.is_grayscale;
    let reverse_y = (ctx.pass & 1) == 1;
    let allow_metameric = ctx.pass >= 1 && !is_gray && k_len >= 4;
    let mut changes = 0usize;

    for sy in 0..(y1 - y0) {
        let gy = if reverse_y { y1 - 1 - sy } else { y0 + sy };
        let ly = gy - slice_y0;
        let left_to_right = ((gy + usize::from(ctx.pass)) & 1) == 0;

        for sx in 0..w {
            let x = if left_to_right { sx } else { w - 1 - sx };
            let gidx = gy * w + x;
            if !ctx.dirty_curr[gidx] {
                continue;
            }

            let lidx = ly * w + x;
            let cur_ink = usize::from(halftone[lidx]);
            let g = ctx.metric[gidx];
            let mask = ctx.cand_mask[gidx];

            let mut best_de = -1e-6f32;
            let mut best_toggle: Option<(usize, Stencil5)> = None;
            let mut best_pair: Option<(usize, usize, usize, usize)> = None;

            // 1. Single-pixel candidate toggles (A1 bitmask + A3 5-site stencil).
            for cand in 0..k_len {
                if cand == cur_ink || (mask & (1u16 << cand)) == 0 {
                    continue;
                }
                let st = compute_stencil5(w, slice_h, x, ly, halftone, cur_ink, cand, ctx.palette);
                let de = eval_stencil5_de(
                    w,
                    slice_h,
                    x,
                    ly,
                    &st,
                    c_pe,
                    g,
                    &ctx.kernels.stencil,
                    is_gray,
                );
                if de < best_de {
                    best_de = de;
                    best_toggle = Some((cand, st));
                }
            }

            // 2. Adjacent 4-connected swaps + Pass 2+ A5 metameric pair substitutions.
            let mut eval_adj = |nx: usize, nly: usize, ng_y: usize| {
                let n_ink = usize::from(halftone[nly * w + nx]);
                if n_ink == cur_ink {
                    return;
                }
                let ng = ctx.metric[ng_y * w + nx];
                let pair_g = [
                    0.5 * (g[0] + ng[0]),
                    0.5 * (g[1] + ng[1]),
                    0.5 * (g[2] + ng[2]),
                    0.5 * (g[3] + ng[3]),
                ];

                // 2a. Standard swap (cur_ink, n_ink) -> (n_ink, cur_ink).
                let de = eval_pair_de(
                    w,
                    slice_h,
                    x,
                    ly,
                    nx,
                    nly,
                    cur_ink,
                    n_ink,
                    n_ink,
                    cur_ink,
                    halftone,
                    c_pe,
                    pair_g,
                    ctx.palette,
                    ctx.kernels,
                    is_gray,
                );
                if de < best_de {
                    best_de = de;
                    best_toggle = None;
                    best_pair = Some((nx, nly, n_ink, cur_ink));
                }

                // 2b. A5 coupled 2-site metameric pair substitutions (Pass 2+),
                // gated by both sites' candidate masks so opposite-hue inks
                // cannot be injected into pure warm/cool gamut faces.
                if allow_metameric {
                    let n_mask = ctx.cand_mask[ng_y * w + nx];
                    for &(new_a, new_b) in ctx.palette.metameric_candidates(cur_ink, n_ink) {
                        if (mask & (1u16 << new_a)) == 0 || (n_mask & (1u16 << new_b)) == 0 {
                            continue;
                        }
                        let de = eval_pair_de(
                            w,
                            slice_h,
                            x,
                            ly,
                            nx,
                            nly,
                            cur_ink,
                            n_ink,
                            new_a,
                            new_b,
                            halftone,
                            c_pe,
                            pair_g,
                            ctx.palette,
                            ctx.kernels,
                            false,
                        );
                        if de < best_de {
                            best_de = de;
                            best_toggle = None;
                            best_pair = Some((nx, nly, new_a, new_b));
                        }
                    }
                }
            };

            if x + 1 < w {
                eval_adj(x + 1, ly, gy);
            }
            if gy + 1 < y1 {
                eval_adj(x, ly + 1, gy + 1);
            }

            if let Some((new_ink, st)) = best_toggle {
                halftone[lidx] = new_ink as u8;
                fused_scatter_5site(w, slice_h, x, ly, &st, c_pe, ctx.kernels, is_gray);
                mark_dirty_gated(dirty_next, w, slice_h, x, ly, -best_de, g[0]);
                changes += 1;
            } else if let Some((nx, nly, new_a, new_b)) = best_pair {
                let old_b = usize::from(halftone[nly * w + nx]);
                let st1 =
                    compute_stencil5(w, slice_h, x, ly, halftone, cur_ink, new_a, ctx.palette);
                halftone[lidx] = new_a as u8;
                fused_scatter_5site(w, slice_h, x, ly, &st1, c_pe, ctx.kernels, is_gray);

                let st2 =
                    compute_stencil5(w, slice_h, nx, nly, halftone, old_b, new_b, ctx.palette);
                halftone[nly * w + nx] = new_b as u8;
                fused_scatter_5site(w, slice_h, nx, nly, &st2, c_pe, ctx.kernels, is_gray);

                let abs_de = -best_de;
                mark_dirty_gated(dirty_next, w, slice_h, x, ly, abs_de, g[0]);
                mark_dirty_gated(dirty_next, w, slice_h, nx, nly, abs_de, g[0]);
                changes += 1;
            }
        }
    }

    changes
}

/// Energy-delta-gated active-set marking: 7×7 (`r = 3`) for large |ΔE|,
/// 3×3 (`r = 1`) for small moves.
#[inline]
fn mark_dirty_gated(
    dirty: &mut [bool],
    w: usize,
    h: usize,
    cx: usize,
    cy: usize,
    abs_de: f32,
    g1: f32,
) {
    let r = if abs_de > 2.5e-3 * g1 { 3usize } else { 1usize };
    let y_start = cy.saturating_sub(r);
    let y_end = (cy + r).min(h - 1);
    let x_start = cx.saturating_sub(r);
    let x_end = (cx + r).min(w - 1);
    for ny in y_start..=y_end {
        let row = ny * w;
        for nx in x_start..=x_end {
            dirty[row + nx] = true;
        }
    }
}
