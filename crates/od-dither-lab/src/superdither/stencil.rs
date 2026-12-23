//! A3 — Exact 5-site 4-connected Yule-Nielsen dot-gain perturbation stencil,
//! O(1) single-site & coupled 2-site energy evaluators, and fused single-pass
//! scatter.

use crate::superdither::kernels::{StencilConstants, SuperditherKernels, K_PAD_R, K_R};
use crate::superdither::palette::{SuperditherPalette, DOT_GAIN_ALPHA};

/// 5-site perturbation around `(x, y)`: `[center, left, right, up, down]`.
#[derive(Clone, Copy)]
pub(crate) struct Stencil5 {
    pub(crate) u: [[f32; 3]; 5],
}

/// Compute exact 5-site perturbation when changing pixel `(x, y)` from `old_ink`
/// to `new_ink` under the 4-connected Yule-Nielsen pairwise dot-gain model.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_stencil5(
    w: usize,
    h: usize,
    x: usize,
    y: usize,
    halftone: &[u8],
    old_ink: usize,
    new_ink: usize,
    palette: &SuperditherPalette,
) -> Stencil5 {
    let mut u = [[0.0f32; 3]; 5];
    let row = y * w;
    let d_new = &palette.d_yn[new_ink];
    let d_old = &palette.d_yn[old_ink];

    if x > 0 {
        let nb = usize::from(halftone[row + x - 1]);
        u[1] = [
            DOT_GAIN_ALPHA * (d_new[nb][0] - d_old[nb][0]),
            DOT_GAIN_ALPHA * (d_new[nb][1] - d_old[nb][1]),
            DOT_GAIN_ALPHA * (d_new[nb][2] - d_old[nb][2]),
        ];
    }
    if x + 1 < w {
        let nb = usize::from(halftone[row + x + 1]);
        u[2] = [
            DOT_GAIN_ALPHA * (d_new[nb][0] - d_old[nb][0]),
            DOT_GAIN_ALPHA * (d_new[nb][1] - d_old[nb][1]),
            DOT_GAIN_ALPHA * (d_new[nb][2] - d_old[nb][2]),
        ];
    }
    if y > 0 {
        let nb = usize::from(halftone[row - w + x]);
        u[3] = [
            DOT_GAIN_ALPHA * (d_new[nb][0] - d_old[nb][0]),
            DOT_GAIN_ALPHA * (d_new[nb][1] - d_old[nb][1]),
            DOT_GAIN_ALPHA * (d_new[nb][2] - d_old[nb][2]),
        ];
    }
    if y + 1 < h {
        let nb = usize::from(halftone[row + w + x]);
        u[4] = [
            DOT_GAIN_ALPHA * (d_new[nb][0] - d_old[nb][0]),
            DOT_GAIN_ALPHA * (d_new[nb][1] - d_old[nb][1]),
            DOT_GAIN_ALPHA * (d_new[nb][2] - d_old[nb][2]),
        ];
    }
    let o_new = palette.opp[new_ink];
    let o_old = palette.opp[old_ink];
    for ch in 0..3 {
        u[0][ch] = (o_new[ch] - o_old[ch]) + u[1][ch] + u[2][ch] + u[3][ch] + u[4][ch];
    }
    Stencil5 { u }
}

/// Evaluate exact O(1) energy delta for a 5-site perturbation using the 4
/// symmetric scalar kernel constants `(c00, c10, c11, c20)`.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_stencil5_de(
    w: usize,
    h: usize,
    x: usize,
    y: usize,
    st: &Stencil5,
    c_pe: &[[f32; 3]],
    g: [f32; 4],
    stencil: &[StencilConstants; 3],
    is_gray: bool,
) -> f32 {
    let row = y * w;
    let c0 = c_pe[row + x];
    let cl = if x > 0 { c_pe[row + x - 1] } else { [0.0; 3] };
    let cr = if x + 1 < w {
        c_pe[row + x + 1]
    } else {
        [0.0; 3]
    };
    let cu = if y > 0 { c_pe[row - w + x] } else { [0.0; 3] };
    let cd = if y + 1 < h {
        c_pe[row + w + x]
    } else {
        [0.0; 3]
    };

    eval_5site_quad(st, &[c0, cl, cr, cu, cd], g, stencil, is_gray)
}

#[inline]
fn eval_5site_quad(
    st: &Stencil5,
    cpe5: &[[f32; 3]; 5],
    g: [f32; 4],
    stencil: &[StencilConstants; 3],
    is_gray: bool,
) -> f32 {
    let ch_count = if is_gray { 1 } else { 3 };
    let mut de = 0.0f32;
    for ch in 0..ch_count {
        let u0 = st.u[0][ch];
        let ul = st.u[1][ch];
        let ur = st.u[2][ch];
        let uu = st.u[3][ch];
        let ud = st.u[4][ch];
        let lin = 2.0
            * (u0 * cpe5[0][ch]
                + ul * cpe5[1][ch]
                + ur * cpe5[2][ch]
                + uu * cpe5[3][ch]
                + ud * cpe5[4][ch]);
        let sc = stencil[ch];
        let quad = sc.c00 * (u0 * u0 + ul * ul + ur * ur + uu * uu + ud * ud)
            + 2.0 * sc.c10 * u0 * (ul + ur + uu + ud)
            + 2.0 * sc.c11 * (ul + ur) * (uu + ud)
            + 2.0 * sc.c20 * (ul * ur + uu * ud);
        de += g[ch] * (lin + quad);
    }
    de
}

/// Evaluate exact O(1) energy delta for a coupled 2-site transition
/// `(x1,y1): old_a -> new_a` and `(x2,y2): old_b -> new_b` by composing two
/// exact 5-site transitions with analytical cross-correlation adjustment.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_pair_de(
    w: usize,
    h: usize,
    x1: usize,
    y1: usize,
    x2: usize,
    y2: usize,
    old_a: usize,
    old_b: usize,
    new_a: usize,
    new_b: usize,
    halftone: &[u8],
    c_pe: &[[f32; 3]],
    g: [f32; 4],
    palette: &SuperditherPalette,
    kernels: &SuperditherKernels,
    is_gray: bool,
) -> f32 {
    let st1 = compute_stencil5(w, h, x1, y1, halftone, old_a, new_a, palette);
    let de1 = eval_stencil5_de(w, h, x1, y1, &st1, c_pe, g, &kernels.stencil, is_gray);

    // Compute st2 as if site 1 already holds `new_a`.
    let mut st2 = compute_stencil5(w, h, x2, y2, halftone, old_b, new_b, palette);
    let slot_of_1_in_2 = match (x1 as isize - x2 as isize, y1 as isize - y2 as isize) {
        (-1, 0) => 1usize,
        (1, 0) => 2usize,
        (0, -1) => 3usize,
        (0, 1) => 4usize,
        _ => 0usize,
    };
    if slot_of_1_in_2 != 0 {
        let d_new_b = &palette.d_yn[new_b];
        let d_old_b = &palette.d_yn[old_b];
        for ch in 0..3 {
            let old_contrib = st2.u[slot_of_1_in_2][ch];
            let new_contrib = DOT_GAIN_ALPHA * (d_new_b[new_a][ch] - d_old_b[new_a][ch]);
            st2.u[slot_of_1_in_2][ch] = new_contrib;
            st2.u[0][ch] += new_contrib - old_contrib;
        }
    }

    // Shift c_pe at site 2's 5 positions by st1's exact 5-site correlation.
    const OFFSETS: [(isize, isize); 5] = [(0, 0), (-1, 0), (1, 0), (0, -1), (0, 1)];
    let row2 = y2 * w;
    let mut c2_adj = [[0.0f32; 3]; 5];
    c2_adj[0] = c_pe[row2 + x2];
    if x2 > 0 {
        c2_adj[1] = c_pe[row2 + x2 - 1];
    }
    if x2 + 1 < w {
        c2_adj[2] = c_pe[row2 + x2 + 1];
    }
    if y2 > 0 {
        c2_adj[3] = c_pe[row2 - w + x2];
    }
    if y2 + 1 < h {
        c2_adj[4] = c_pe[row2 + w + x2];
    }

    let ch_count = if is_gray { 1 } else { 3 };
    for (p_idx, &(ox2, oy2)) in OFFSETS.iter().enumerate() {
        let px = x2 as isize + ox2;
        let py = y2 as isize + oy2;
        if px < 0 || (px as usize) >= w || py < 0 || (py as usize) >= h {
            continue;
        }
        for (q_idx, &(ox1, oy1)) in OFFSETS.iter().enumerate() {
            let rx = px - (x1 as isize + ox1);
            let ry = py - (y1 as isize + oy1);
            let ix = (rx + K_PAD_R as isize) as usize;
            let iy = (ry + K_PAD_R as isize) as usize;
            for ch in 0..ch_count {
                c2_adj[p_idx][ch] += st1.u[q_idx][ch] * kernels.k2d[ch][iy][ix];
            }
        }
    }

    de1 + eval_5site_quad(&st2, &c2_adj, g, &kernels.stencil, is_gray)
}

/// Fused single-pass 5-site scatter into `c_pe` over the exact support box.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn fused_scatter_5site(
    w: usize,
    h: usize,
    cx: usize,
    cy: usize,
    st: &Stencil5,
    c_pe: &mut [[f32; 3]],
    kernels: &SuperditherKernels,
    is_gray: bool,
) {
    let r = if is_gray { 8usize } else { K_R + 1 };
    let y_start = cy.saturating_sub(r);
    let y_end = (cy + r).min(h - 1);
    let x_start = cx.saturating_sub(r);
    let x_end = (cx + r).min(w - 1);
    let pad = K_PAD_R as isize;
    let u0 = st.u[0];
    let ul = st.u[1];
    let ur = st.u[2];
    let uu = st.u[3];
    let ud = st.u[4];

    for ny in y_start..=y_end {
        let dy = ny as isize - cy as isize;
        let iy0 = (dy + pad) as usize;
        let iyu = (dy + 1 + pad) as usize;
        let iyd = (dy - 1 + pad) as usize;
        let row = ny * w;

        if is_gray {
            let k0 = &kernels.k2d[0][iy0];
            let ku = &kernels.k2d[0][iyu];
            let kd = &kernels.k2d[0][iyd];
            for nx in x_start..=x_end {
                let ix0 = (nx as isize - cx as isize + pad) as usize;
                c_pe[row + nx][0] += u0[0] * k0[ix0]
                    + ul[0] * k0[ix0 + 1]
                    + ur[0] * k0[ix0 - 1]
                    + uu[0] * ku[ix0]
                    + ud[0] * kd[ix0];
            }
        } else {
            let k0_0 = &kernels.k2d[0][iy0];
            let ku_0 = &kernels.k2d[0][iyu];
            let kd_0 = &kernels.k2d[0][iyd];
            let k0_1 = &kernels.k2d[1][iy0];
            let ku_1 = &kernels.k2d[1][iyu];
            let kd_1 = &kernels.k2d[1][iyd];
            let k0_2 = &kernels.k2d[2][iy0];
            let ku_2 = &kernels.k2d[2][iyu];
            let kd_2 = &kernels.k2d[2][iyd];
            for nx in x_start..=x_end {
                let ix0 = (nx as isize - cx as isize + pad) as usize;
                let slot = &mut c_pe[row + nx];
                slot[0] += u0[0] * k0_0[ix0]
                    + ul[0] * k0_0[ix0 + 1]
                    + ur[0] * k0_0[ix0 - 1]
                    + uu[0] * ku_0[ix0]
                    + ud[0] * kd_0[ix0];
                slot[1] += u0[1] * k0_1[ix0]
                    + ul[1] * k0_1[ix0 + 1]
                    + ur[1] * k0_1[ix0 - 1]
                    + uu[1] * ku_1[ix0]
                    + ud[1] * kd_1[ix0];
                slot[2] += u0[2] * k0_2[ix0]
                    + ul[2] * k0_2[ix0 + 1]
                    + ur[2] * k0_2[ix0 - 1]
                    + uu[2] * ku_2[ix0]
                    + ud[2] * kd_2[ix0];
            }
        }
    }
}
