//! Fast `f32` Direct Binary Search (DBS) with separable initial `c_pe`
//! correlation, active-set dirty pixel tracking, and edge-preserving luminance
//! weighting.

use crate::color::PaletteModel;
use crate::edge_diffusion::dither_edge_aligned_active;

const CPP_R: isize = 4;
const CPP_LEN: usize = 9;
const DIRTY_R: isize = 2;

/// 9-tap autocorrelation of the 5-tap separable Gaussian HVS filter `[1, 4, 6, 4, 1]/16`.
const CPP_1D: [f32; CPP_LEN] = [
    1.0 / 256.0,
    8.0 / 256.0,
    28.0 / 256.0,
    56.0 / 256.0,
    70.0 / 256.0,
    56.0 / 256.0,
    28.0 / 256.0,
    8.0 / 256.0,
    1.0 / 256.0,
];

/// Initialize from edge-aligned diffusion and refine with active-set fast DBS.
pub(crate) fn dither_fast_edge_dbs(
    width: usize,
    height: usize,
    ycc_img: &[[f32; 3]],
    palette: &PaletteModel,
    edge_weight: f32,
    passes: u8,
) -> Vec<u8> {
    let (mut active, structure) =
        dither_edge_aligned_active(width, height, ycc_img, palette, edge_weight);
    let n = width * height;
    let k = palette.len();
    if passes == 0 || k <= 1 || n == 0 {
        return active.into_iter().map(|i| palette.canonical[i]).collect();
    }

    let mut cpp_2d = [[0.0f32; CPP_LEN]; CPP_LEN];
    for dy in 0..CPP_LEN {
        for dx in 0..CPP_LEN {
            cpp_2d[dy][dx] = CPP_1D[dy] * CPP_1D[dx];
        }
    }
    let cpp00 = cpp_2d[CPP_R as usize][CPP_R as usize];

    // Initial error e(x) = g(x) - f(x), then separable c_pe = c_pp * e.
    let mut err = Vec::with_capacity(n);
    for i in 0..n {
        let g = palette.ycc[active[i]];
        let f = ycc_img[i];
        err.push([g[0] - f[0], g[1] - f[1], g[2] - f[2]]);
    }
    let mut c_pe = separable_convolve_9(&err, width, height);

    let edge_w = edge_weight.clamp(0.0, 2.0);
    let mut dirty_curr = vec![true; n];
    let mut dirty_next = vec![false; n];
    const SWAP_OFFSETS: [(isize, isize); 4] = [(1, 0), (0, 1), (1, 1), (-1, 1)];

    for pass in 0..passes {
        dirty_next.fill(false);
        let mut changes = 0usize;
        let reverse_y = (pass & 1) == 1;

        for sy in 0..height {
            let y = if reverse_y { height - 1 - sy } else { sy };
            let left_to_right = ((y + usize::from(pass)) & 1) == 0;
            for sx in 0..width {
                let x = if left_to_right { sx } else { width - 1 - sx };
                let idx = y * width + x;
                if !dirty_curr[idx] {
                    continue;
                }

                let cur_ink = active[idx];
                let cur_ycc = palette.ycc[cur_ink];
                let wy = 1.0 + edge_w * 2.0 * structure[idx].coherence;
                let wc = 0.65f32;
                let cpe_p = c_pe[idx];

                // Track best move: Either Toggle(new_ink) or Swap(neighbor_idx, nx, ny).
                let mut best_de = -1e-6f32;
                let mut best_toggle: Option<usize> = None;
                let mut best_swap: Option<(usize, usize, usize)> = None;

                // 1. Evaluate all single-pixel ink toggles.
                for (cand, &cand_ycc) in palette.ycc.iter().enumerate() {
                    if cand == cur_ink {
                        continue;
                    }
                    let dy = cand_ycc[0] - cur_ycc[0];
                    let dx = cand_ycc[1] - cur_ycc[1];
                    let dz = cand_ycc[2] - cur_ycc[2];
                    let de = 2.0 * (wy * dy * cpe_p[0] + wc * (dx * cpe_p[1] + dz * cpe_p[2]))
                        + cpp00 * (wy * dy * dy + wc * (dx * dx + dz * dz));
                    if de < best_de {
                        best_de = de;
                        best_toggle = Some(cand);
                        best_swap = None;
                    }
                }

                // 2. Evaluate neighbor ink swaps.
                for &(ox, oy) in &SWAP_OFFSETS {
                    let nx = x as isize + ox;
                    let ny = y as isize + oy;
                    if nx < 0 || (nx as usize) >= width || ny < 0 || (ny as usize) >= height {
                        continue;
                    }
                    let qx = nx as usize;
                    let qy = ny as usize;
                    let qidx = qy * width + qx;
                    let q_ink = active[qidx];
                    if q_ink == cur_ink {
                        continue;
                    }
                    let q_ycc = palette.ycc[q_ink];
                    let dy = q_ycc[0] - cur_ycc[0];
                    let dx = q_ycc[1] - cur_ycc[1];
                    let dz = q_ycc[2] - cur_ycc[2];
                    let cpe_q = c_pe[qidx];
                    let cpp_pq = cpp_2d[(oy + CPP_R) as usize][(ox + CPP_R) as usize];
                    let de = 2.0
                        * (wy * dy * (cpe_p[0] - cpe_q[0])
                            + wc * (dx * (cpe_p[1] - cpe_q[1]) + dz * (cpe_p[2] - cpe_q[2])))
                        + 2.0 * (cpp00 - cpp_pq) * (wy * dy * dy + wc * (dx * dx + dz * dz));
                    if de < best_de {
                        best_de = de;
                        best_toggle = None;
                        best_swap = Some((qidx, qx, qy));
                    }
                }

                if let Some(new_ink) = best_toggle {
                    let d = [
                        palette.ycc[new_ink][0] - cur_ycc[0],
                        palette.ycc[new_ink][1] - cur_ycc[1],
                        palette.ycc[new_ink][2] - cur_ycc[2],
                    ];
                    active[idx] = new_ink;
                    update_cpe(&mut c_pe, width, height, x, y, d, &cpp_2d);
                    mark_dirty(&mut dirty_next, width, height, x, y);
                    changes += 1;
                } else if let Some((qidx, qx, qy)) = best_swap {
                    let q_ink = active[qidx];
                    let d = [
                        palette.ycc[q_ink][0] - cur_ycc[0],
                        palette.ycc[q_ink][1] - cur_ycc[1],
                        palette.ycc[q_ink][2] - cur_ycc[2],
                    ];
                    active[idx] = q_ink;
                    active[qidx] = cur_ink;
                    update_cpe(&mut c_pe, width, height, x, y, d, &cpp_2d);
                    update_cpe(
                        &mut c_pe,
                        width,
                        height,
                        qx,
                        qy,
                        [-d[0], -d[1], -d[2]],
                        &cpp_2d,
                    );
                    mark_dirty(&mut dirty_next, width, height, x, y);
                    mark_dirty(&mut dirty_next, width, height, qx, qy);
                    changes += 1;
                }
            }
        }

        if changes == 0 {
            break;
        }
        std::mem::swap(&mut dirty_curr, &mut dirty_next);
    }

    active.into_iter().map(|i| palette.canonical[i]).collect()
}

fn separable_convolve_9(src: &[[f32; 3]], w: usize, h: usize) -> Vec<[f32; 3]> {
    let n = w * h;
    let mut tmp = vec![[0.0f32; 3]; n];
    let mut out = vec![[0.0f32; 3]; n];

    // Horizontal pass (zero-padded outside image bounds to match update_cpe).
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let mut acc = [0.0f32; 3];
            for (k, &wk) in CPP_1D.iter().enumerate() {
                let nx = x as isize + (k as isize - CPP_R);
                if nx >= 0 && (nx as usize) < w {
                    let p = src[row + nx as usize];
                    acc[0] += wk * p[0];
                    acc[1] += wk * p[1];
                    acc[2] += wk * p[2];
                }
            }
            tmp[row + x] = acc;
        }
    }

    // Vertical pass
    for y in 0..h {
        let row = y * w;
        for (k, &wk) in CPP_1D.iter().enumerate() {
            let ny = y as isize + (k as isize - CPP_R);
            if ny >= 0 && (ny as usize) < h {
                let srow = ny as usize * w;
                for x in 0..w {
                    let p = tmp[srow + x];
                    out[row + x][0] += wk * p[0];
                    out[row + x][1] += wk * p[1];
                    out[row + x][2] += wk * p[2];
                }
            }
        }
    }
    out
}

#[inline]
fn update_cpe(
    c_pe: &mut [[f32; 3]],
    w: usize,
    h: usize,
    cx: usize,
    cy: usize,
    delta: [f32; 3],
    cpp_2d: &[[f32; CPP_LEN]; CPP_LEN],
) {
    let y_start = cy.saturating_sub(CPP_R as usize);
    let y_end = (cy + CPP_R as usize).min(h - 1);
    let x_start = cx.saturating_sub(CPP_R as usize);
    let x_end = (cx + CPP_R as usize).min(w - 1);

    for ny in y_start..=y_end {
        let krow = &cpp_2d[(ny as isize - cy as isize + CPP_R) as usize];
        let row = ny * w;
        for nx in x_start..=x_end {
            let kw = krow[(nx as isize - cx as isize + CPP_R) as usize];
            let slot = &mut c_pe[row + nx];
            slot[0] += kw * delta[0];
            slot[1] += kw * delta[1];
            slot[2] += kw * delta[2];
        }
    }
}

#[inline]
fn mark_dirty(dirty: &mut [bool], w: usize, h: usize, cx: usize, cy: usize) {
    let y_start = cy.saturating_sub(DIRTY_R as usize);
    let y_end = (cy + DIRTY_R as usize).min(h - 1);
    let x_start = cx.saturating_sub(DIRTY_R as usize);
    let x_end = (cx + DIRTY_R as usize).min(w - 1);
    for ny in y_start..=y_end {
        let row = ny * w;
        for nx in x_start..=x_end {
            dirty[row + nx] = true;
        }
    }
}
