//! A4 + A6 — Strip-parallel `f32` DBS sweep with exact 3×3 symmetric CAM16-UCS
//! metric tensor quadratic form `r^T G[m] r`, full Sobolev (`lambda_g + lambda_l`),
//! 5-site Yule-Nielsen optical dot gain (A3), 8-connected swaps, Pass 2+ coupled
//! metameric pair substitutions (A5), and energy-delta-gated active-set passes.

use crate::superdither::a4_kernels::{A4Kernels, A4_K_R};
use crate::superdither::a4_stencil::{
    eval_pair_tensor_de, eval_stencil5_tensor_de, fused_scatter_9ch,
};
use crate::superdither::cam16::SymMat3;
use crate::superdither::palette::SuperditherPalette;
use crate::superdither::stencil::{compute_stencil5, Stencil5};

/// Shared read-only context for A4 strip workers.
struct A4SweepCtx<'a> {
    width: usize,
    height: usize,
    palette: &'a SuperditherPalette,
    kernels: &'a A4Kernels,
    metric: &'a [SymMat3],
    cand_mask: &'a [u16],
    dirty_curr: &'a [bool],
    pass: u8,
    allow_metameric: bool,
}

/// Run a single 2-phase odd/even strip-parallel DBS pass, returning the number
/// of accepted moves and populating `dirty_next`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_a4_dbs_pass(
    width: usize,
    height: usize,
    halftone: &mut [u8],
    c_pe9: &mut [[f32; 9]],
    palette: &SuperditherPalette,
    kernels: &A4Kernels,
    metric: &[SymMat3],
    cand_mask: &[u16],
    dirty_curr: &[bool],
    dirty_next: &mut [bool],
    pass: u8,
    allow_metameric: bool,
) -> usize {
    dirty_next.fill(false);
    let min_strip_h = 2 * (A4_K_R + 2);
    let max_strips = (height / min_strip_h).min(8);
    let num_strips = if max_strips >= 2 { max_strips & !1 } else { 1 };

    let ctx = A4SweepCtx {
        width,
        height,
        palette,
        kernels,
        metric,
        cand_mask,
        dirty_curr,
        pass,
        allow_metameric: allow_metameric && !palette.is_grayscale && palette.len() >= 4,
    };

    if num_strips == 1 {
        sweep_strip_a4(&ctx, 0, height, 0, halftone, c_pe9, dirty_next)
    } else {
        let mut total = 0usize;
        for phase in 0..2usize {
            total += run_parity_phase_a4(&ctx, num_strips, phase, halftone, c_pe9, dirty_next);
        }
        total
    }
}

fn run_parity_phase_a4(
    ctx: &A4SweepCtx<'_>,
    num_strips: usize,
    phase: usize,
    halftone: &mut [u8],
    c_pe9: &mut [[f32; 9]],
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
    let mut rem_cpe = c_pe9;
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
                s.spawn(move || sweep_strip_a4(ctx, y0, y1, slice_y0, h_part, c_part, d_part))
            })
            .collect();
        handles.into_iter().map(|jh| jh.join().unwrap()).sum()
    })
}

fn sweep_strip_a4(
    ctx: &A4SweepCtx<'_>,
    y0: usize,
    y1: usize,
    slice_y0: usize,
    halftone: &mut [u8],
    c_pe9: &mut [[f32; 9]],
    dirty_next: &mut [bool],
) -> usize {
    let w = ctx.width;
    let slice_h = halftone.len() / w;
    let k_len = ctx.palette.len();
    let is_gray = ctx.palette.is_grayscale;
    let reverse_y = (ctx.pass & 1) == 1;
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

            // 1. Single-pixel candidate toggles.
            for cand in 0..k_len {
                if cand == cur_ink || (mask & (1u16 << cand)) == 0 {
                    continue;
                }
                let st = compute_stencil5(w, slice_h, x, ly, halftone, cur_ink, cand, ctx.palette);
                let de = eval_stencil5_tensor_de(
                    w,
                    slice_h,
                    x,
                    ly,
                    &st,
                    c_pe9,
                    g,
                    &ctx.kernels.stencil,
                    is_gray,
                );
                if de < best_de {
                    best_de = de;
                    best_toggle = Some((cand, st));
                }
            }

            // 2. 8-connected swaps {E, S, SE, SW} + 4-connected Pass 2+ metameric pairs.
            let mut eval_adj = |nx: usize, nly: usize, ng_y: usize, is_4conn: bool| {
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
                    0.5 * (g[4] + ng[4]),
                    0.5 * (g[5] + ng[5]),
                ];

                let de = eval_pair_tensor_de(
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
                    c_pe9,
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

                if is_4conn && ctx.allow_metameric {
                    let n_mask = ctx.cand_mask[ng_y * w + nx];
                    for &(new_a, new_b) in ctx.palette.metameric_candidates(cur_ink, n_ink) {
                        if (mask & (1u16 << new_a)) == 0 || (n_mask & (1u16 << new_b)) == 0 {
                            continue;
                        }
                        let de = eval_pair_tensor_de(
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
                            c_pe9,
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
                eval_adj(x + 1, ly, gy, true);
            }
            if gy + 1 < y1 {
                eval_adj(x, ly + 1, gy + 1, true);
                if x + 1 < w {
                    eval_adj(x + 1, ly + 1, gy + 1, false);
                }
                if x > 0 {
                    eval_adj(x - 1, ly + 1, gy + 1, false);
                }
            }

            if let Some((new_ink, st)) = best_toggle {
                halftone[lidx] = new_ink as u8;
                fused_scatter_9ch(w, slice_h, x, ly, &st, c_pe9, ctx.kernels, is_gray);
                mark_dirty_gated(dirty_next, w, slice_h, x, ly, -best_de, g[0]);
                changes += 1;
            } else if let Some((nx, nly, new_a, new_b)) = best_pair {
                let old_b = usize::from(halftone[nly * w + nx]);
                let st1 =
                    compute_stencil5(w, slice_h, x, ly, halftone, cur_ink, new_a, ctx.palette);
                halftone[lidx] = new_a as u8;
                fused_scatter_9ch(w, slice_h, x, ly, &st1, c_pe9, ctx.kernels, is_gray);

                let st2 =
                    compute_stencil5(w, slice_h, nx, nly, halftone, old_b, new_b, ctx.palette);
                halftone[nly * w + nx] = new_b as u8;
                fused_scatter_9ch(w, slice_h, nx, nly, &st2, c_pe9, ctx.kernels, is_gray);

                let abs_de = -best_de;
                mark_dirty_gated(dirty_next, w, slice_h, x, ly, abs_de, g[0]);
                mark_dirty_gated(dirty_next, w, slice_h, nx, nly, abs_de, g[0]);
                changes += 1;
            }
        }
    }
    changes
}

#[inline]
fn mark_dirty_gated(
    dirty: &mut [bool],
    w: usize,
    h: usize,
    cx: usize,
    cy: usize,
    abs_de: f32,
    g00: f32,
) {
    let r = if abs_de > 2.5e-3 * g00 {
        3usize
    } else {
        1usize
    };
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
