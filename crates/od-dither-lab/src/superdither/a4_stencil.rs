//! A4 — Exact O(1) 5-site and coupled 2-site energy evaluators for the full
//! 3×3 symmetric CAM16-UCS metric tensor quadratic form `r^T G r` + full
//! Sobolev (`lambda_g + lambda_l`), plus fused 9-channel 5-site scatter.

use crate::superdither::a4_kernels::{A4Kernels, A4_K_R, A4_PAD_R};
use crate::superdither::cam16::SymMat3;
use crate::superdither::kernels::StencilConstants;
use crate::superdither::palette::{SuperditherPalette, DOT_GAIN_ALPHA};
use crate::superdither::stencil::{compute_stencil5, Stencil5};

/// Exact O(1) 5-site energy delta for the full 3×3 symmetric tensor quadratic
/// form `r^T G r` + full Sobolev (`lambda_g + lambda_l`).
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_stencil5_tensor_de(
    w: usize,
    h: usize,
    x: usize,
    y: usize,
    st: &Stencil5,
    c_pe9: &[[f32; 9]],
    g: SymMat3,
    stencil: &[StencilConstants; 6],
    is_gray: bool,
) -> f32 {
    let row = y * w;
    let c0 = c_pe9[row + x];
    let cl = if x > 0 { c_pe9[row + x - 1] } else { [0.0; 9] };
    let cr = if x + 1 < w {
        c_pe9[row + x + 1]
    } else {
        [0.0; 9]
    };
    let cu = if y > 0 { c_pe9[row - w + x] } else { [0.0; 9] };
    let cd = if y + 1 < h {
        c_pe9[row + w + x]
    } else {
        [0.0; 9]
    };
    eval_5site_tensor_quad(st, &[c0, cl, cr, cu, cd], g, stencil, is_gray)
}

#[inline]
fn eval_5site_tensor_quad(
    st: &Stencil5,
    cpe5: &[[f32; 9]; 5],
    g: SymMat3,
    stencil: &[StencilConstants; 6],
    is_gray: bool,
) -> f32 {
    if is_gray {
        let u = [st.u[0][0], st.u[1][0], st.u[2][0], st.u[3][0], st.u[4][0]];
        let lin = 2.0
            * (u[0] * cpe5[0][0]
                + u[1] * cpe5[1][0]
                + u[2] * cpe5[2][0]
                + u[3] * cpe5[3][0]
                + u[4] * cpe5[4][0]);
        let sc = stencil[0];
        let quad = sc.c00 * (u[0] * u[0] + u[1] * u[1] + u[2] * u[2] + u[3] * u[3] + u[4] * u[4])
            + 2.0 * sc.c10 * u[0] * (u[1] + u[2] + u[3] + u[4])
            + 2.0 * sc.c11 * (u[1] + u[2]) * (u[3] + u[4])
            + 2.0 * sc.c20 * (u[1] * u[2] + u[3] * u[4]);
        return g[0] * (lin + quad);
    }

    let mut de = 0.0f32;
    // Diagonal terms: (0,0)->g[0], (1,1)->g[1], (2,2)->g[2].
    for ch in 0..3 {
        let slot = ch * 3 + ch;
        let u = [
            st.u[0][ch],
            st.u[1][ch],
            st.u[2][ch],
            st.u[3][ch],
            st.u[4][ch],
        ];
        let lin = 2.0
            * (u[0] * cpe5[0][slot]
                + u[1] * cpe5[1][slot]
                + u[2] * cpe5[2][slot]
                + u[3] * cpe5[3][slot]
                + u[4] * cpe5[4][slot]);
        let sc = stencil[ch];
        let quad = sc.c00 * (u[0] * u[0] + u[1] * u[1] + u[2] * u[2] + u[3] * u[3] + u[4] * u[4])
            + 2.0 * sc.c10 * u[0] * (u[1] + u[2] + u[3] + u[4])
            + 2.0 * sc.c11 * (u[1] + u[2]) * (u[3] + u[4])
            + 2.0 * sc.c20 * (u[1] * u[2] + u[3] * u[4]);
        de += g[ch] * (lin + quad);
    }

    // Off-diagonal symmetric terms: (0,1)->g[3], (0,2)->g[4], (1,2)->g[5].
    for (pair_idx, (ci, cj)) in [(3usize, (0usize, 1usize)), (4, (0, 2)), (5, (1, 2))] {
        let gij = g[pair_idx];
        let slot_ij = ci * 3 + cj;
        let slot_ji = cj * 3 + ci;
        let u = [
            st.u[0][ci],
            st.u[1][ci],
            st.u[2][ci],
            st.u[3][ci],
            st.u[4][ci],
        ];
        let v = [
            st.u[0][cj],
            st.u[1][cj],
            st.u[2][cj],
            st.u[3][cj],
            st.u[4][cj],
        ];
        let lin = u[0] * cpe5[0][slot_ij]
            + u[1] * cpe5[1][slot_ij]
            + u[2] * cpe5[2][slot_ij]
            + u[3] * cpe5[3][slot_ij]
            + u[4] * cpe5[4][slot_ij]
            + v[0] * cpe5[0][slot_ji]
            + v[1] * cpe5[1][slot_ji]
            + v[2] * cpe5[2][slot_ji]
            + v[3] * cpe5[3][slot_ji]
            + v[4] * cpe5[4][slot_ji];
        let sc = stencil[pair_idx];
        let quad = sc.c00 * (u[0] * v[0] + u[1] * v[1] + u[2] * v[2] + u[3] * v[3] + u[4] * v[4])
            + sc.c10 * (u[0] * (v[1] + v[2] + v[3] + v[4]) + v[0] * (u[1] + u[2] + u[3] + u[4]))
            + sc.c11 * ((u[1] + u[2]) * (v[3] + v[4]) + (u[3] + u[4]) * (v[1] + v[2]))
            + sc.c20 * (u[1] * v[2] + u[2] * v[1] + u[3] * v[4] + u[4] * v[3]);
        de += 2.0 * gij * (lin + quad);
    }
    de
}

/// Exact O(1) coupled 2-site energy delta under the 3×3 CAM16-UCS metric tensor.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_pair_tensor_de(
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
    c_pe9: &[[f32; 9]],
    g: SymMat3,
    palette: &SuperditherPalette,
    kernels: &A4Kernels,
    is_gray: bool,
) -> f32 {
    let st1 = compute_stencil5(w, h, x1, y1, halftone, old_a, new_a, palette);
    let de1 = eval_stencil5_tensor_de(w, h, x1, y1, &st1, c_pe9, g, &kernels.stencil, is_gray);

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
            let old_c = st2.u[slot_of_1_in_2][ch];
            let new_c = DOT_GAIN_ALPHA * (d_new_b[new_a][ch] - d_old_b[new_a][ch]);
            st2.u[slot_of_1_in_2][ch] = new_c;
            st2.u[0][ch] += new_c - old_c;
        }
    }

    const OFFSETS: [(isize, isize); 5] = [(0, 0), (-1, 0), (1, 0), (0, -1), (0, 1)];
    let row2 = y2 * w;
    let mut c2_adj = [[0.0f32; 9]; 5];
    c2_adj[0] = c_pe9[row2 + x2];
    if x2 > 0 {
        c2_adj[1] = c_pe9[row2 + x2 - 1];
    }
    if x2 + 1 < w {
        c2_adj[2] = c_pe9[row2 + x2 + 1];
    }
    if y2 > 0 {
        c2_adj[3] = c_pe9[row2 - w + x2];
    }
    if y2 + 1 < h {
        c2_adj[4] = c_pe9[row2 + w + x2];
    }

    for (p_idx, &(ox2, oy2)) in OFFSETS.iter().enumerate() {
        let px = x2 as isize + ox2;
        let py = y2 as isize + oy2;
        if px < 0 || (px as usize) >= w || py < 0 || (py as usize) >= h {
            continue;
        }
        for (q_idx, &(ox1, oy1)) in OFFSETS.iter().enumerate() {
            let ix = (px - (x1 as isize + ox1) + A4_PAD_R as isize) as usize;
            let iy = (py - (y1 as isize + oy1) + A4_PAD_R as isize) as usize;
            if is_gray {
                c2_adj[p_idx][0] += st1.u[q_idx][0] * kernels.k2d[0][iy][ix];
            } else {
                let uq = st1.u[q_idx];
                let k00 = kernels.k2d[0][iy][ix];
                let k11 = kernels.k2d[1][iy][ix];
                let k22 = kernels.k2d[2][iy][ix];
                let k01 = kernels.k2d[3][iy][ix];
                let k02 = kernels.k2d[4][iy][ix];
                let k12 = kernels.k2d[5][iy][ix];
                c2_adj[p_idx][0] += uq[0] * k00;
                c2_adj[p_idx][1] += uq[1] * k01;
                c2_adj[p_idx][2] += uq[2] * k02;
                c2_adj[p_idx][3] += uq[0] * k01;
                c2_adj[p_idx][4] += uq[1] * k11;
                c2_adj[p_idx][5] += uq[2] * k12;
                c2_adj[p_idx][6] += uq[0] * k02;
                c2_adj[p_idx][7] += uq[1] * k12;
                c2_adj[p_idx][8] += uq[2] * k22;
            }
        }
    }

    de1 + eval_5site_tensor_quad(&st2, &c2_adj, g, &kernels.stencil, is_gray)
}

/// Fused single-pass 5-site scatter into `c_pe9` over `[-A4_K_R - 1, A4_K_R + 1]`.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn fused_scatter_9ch(
    w: usize,
    h: usize,
    cx: usize,
    cy: usize,
    st: &Stencil5,
    c_pe9: &mut [[f32; 9]],
    kernels: &A4Kernels,
    is_gray: bool,
) {
    let r = A4_K_R + 1;
    let y_start = cy.saturating_sub(r);
    let y_end = (cy + r).min(h - 1);
    let x_start = cx.saturating_sub(r);
    let x_end = (cx + r).min(w - 1);
    let pad = A4_PAD_R as isize;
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
                let ix = (nx as isize - cx as isize + pad) as usize;
                c_pe9[row + nx][0] += u0[0] * k0[ix]
                    + ul[0] * k0[ix + 1]
                    + ur[0] * k0[ix - 1]
                    + uu[0] * ku[ix]
                    + ud[0] * kd[ix];
            }
            continue;
        }

        let (k00, k00u, k00d) = (
            &kernels.k2d[0][iy0],
            &kernels.k2d[0][iyu],
            &kernels.k2d[0][iyd],
        );
        let (k11, k11u, k11d) = (
            &kernels.k2d[1][iy0],
            &kernels.k2d[1][iyu],
            &kernels.k2d[1][iyd],
        );
        let (k22, k22u, k22d) = (
            &kernels.k2d[2][iy0],
            &kernels.k2d[2][iyu],
            &kernels.k2d[2][iyd],
        );
        let (k01, k01u, k01d) = (
            &kernels.k2d[3][iy0],
            &kernels.k2d[3][iyu],
            &kernels.k2d[3][iyd],
        );
        let (k02, k02u, k02d) = (
            &kernels.k2d[4][iy0],
            &kernels.k2d[4][iyu],
            &kernels.k2d[4][iyd],
        );
        let (k12, k12u, k12d) = (
            &kernels.k2d[5][iy0],
            &kernels.k2d[5][iyu],
            &kernels.k2d[5][iyd],
        );
        for nx in x_start..=x_end {
            let ix = (nx as isize - cx as isize + pad) as usize;
            let slot = &mut c_pe9[row + nx];
            slot[0] += dot5(
                u0[0],
                ul[0],
                ur[0],
                uu[0],
                ud[0],
                k00[ix],
                k00[ix + 1],
                k00[ix - 1],
                k00u[ix],
                k00d[ix],
            );
            slot[4] += dot5(
                u0[1],
                ul[1],
                ur[1],
                uu[1],
                ud[1],
                k11[ix],
                k11[ix + 1],
                k11[ix - 1],
                k11u[ix],
                k11d[ix],
            );
            slot[8] += dot5(
                u0[2],
                ul[2],
                ur[2],
                uu[2],
                ud[2],
                k22[ix],
                k22[ix + 1],
                k22[ix - 1],
                k22u[ix],
                k22d[ix],
            );
            let (p01, l01, r01, u01, d01) = (k01[ix], k01[ix + 1], k01[ix - 1], k01u[ix], k01d[ix]);
            slot[1] += dot5(u0[1], ul[1], ur[1], uu[1], ud[1], p01, l01, r01, u01, d01);
            slot[3] += dot5(u0[0], ul[0], ur[0], uu[0], ud[0], p01, l01, r01, u01, d01);
            let (p02, l02, r02, u02, d02) = (k02[ix], k02[ix + 1], k02[ix - 1], k02u[ix], k02d[ix]);
            slot[2] += dot5(u0[2], ul[2], ur[2], uu[2], ud[2], p02, l02, r02, u02, d02);
            slot[6] += dot5(u0[0], ul[0], ur[0], uu[0], ud[0], p02, l02, r02, u02, d02);
            let (p12, l12, r12, u12, d12) = (k12[ix], k12[ix + 1], k12[ix - 1], k12u[ix], k12d[ix]);
            slot[5] += dot5(u0[2], ul[2], ur[2], uu[2], ud[2], p12, l12, r12, u12, d12);
            slot[7] += dot5(u0[1], ul[1], ur[1], uu[1], ud[1], p12, l12, r12, u12, d12);
        }
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn dot5(
    u0: f32,
    ul: f32,
    ur: f32,
    uu: f32,
    ud: f32,
    k0: f32,
    kl: f32,
    kr: f32,
    ku: f32,
    kd: f32,
) -> f32 {
    u0 * k0 + ul * kl + ur * kr + uu * ku + ud * kd
}
