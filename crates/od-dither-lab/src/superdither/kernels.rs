//! A2 — Local CIE L*a*b* perceptual Jacobian metric tensor, reflective
//! Näsänen-Sullivan (`L = 20 cd/m^2`) & Mullen separable CSFs, exact O(1)
//! Sobolev gradient kernel collapse, and fast rank-2 separable initialization.

use crate::superdither::palette::{invert_3x3, mat3_mul_mat3, M_OPP};

/// Radius of 7-tap luminance CSF `p_1`.
pub(crate) const LUMA_P_R: usize = 3;
pub(crate) const LUMA_P_LEN: usize = 2 * LUMA_P_R + 1;

/// Radius of 9-tap chrominance CSFs `p_2, p_3`.
pub(crate) const CHROMA_P_R: usize = 4;
pub(crate) const CHROMA_P_LEN: usize = 2 * CHROMA_P_R + 1;

/// Autocorrelation radius of `c_pp,1` (`2 * LUMA_P_R = 6`, 13-tap).
pub(crate) const LUMA_C_R: usize = 2 * LUMA_P_R;
pub(crate) const LUMA_C_LEN: usize = 2 * LUMA_C_R + 1;

/// Sobolev-collapsed luminance kernel radius (`LUMA_C_R + 1 = 7`, 15×15).
pub(crate) const SOB_R: usize = LUMA_C_R + 1;
pub(crate) const SOB_LEN: usize = 2 * SOB_R + 1;

/// Autocorrelation radius of `c_pp,2, c_pp,3` (`2 * CHROMA_P_R = 8`, 17-tap).
pub(crate) const CHROMA_C_R: usize = 2 * CHROMA_P_R;
pub(crate) const CHROMA_C_LEN: usize = 2 * CHROMA_C_R + 1;

/// Unified 2-D padded kernel radius (`CHROMA_C_R = 8`, 17×17) with 2-px zero
/// border (`PAD_R = 10`, 21×21) so fused 5-site scatter is completely
/// branchless over `[-K_R-1, K_R+1]`!
pub(crate) const K_R: usize = CHROMA_C_R;
pub(crate) const K_PAD_R: usize = K_R + 2;
pub(crate) const K_PAD_LEN: usize = 2 * K_PAD_R + 1;

/// The 4 symmetric scalar kernel constants needed for exact O(1) 5-site
/// perturbation evaluation: `c[0,0], c[1,0], c[1,1], c[2,0]`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StencilConstants {
    pub(crate) c00: f32,
    pub(crate) c10: f32,
    pub(crate) c11: f32,
    pub(crate) c20: f32,
}

/// Precomputed separable CSFs, Sobolev-collapsed luminance kernel, and padded
/// 2-D scatter tables for all 3 S-CIELAB opponent channels.
#[derive(Clone, Debug)]
pub(crate) struct SuperditherKernels {
    #[cfg(test)]
    pub(crate) p1: [f32; LUMA_P_LEN],
    pub(crate) c1: [f32; LUMA_C_LEN],
    pub(crate) c2: [f32; CHROMA_C_LEN],
    pub(crate) c3: [f32; CHROMA_C_LEN],
    /// Rank-2 separable 1-D factors for `c_tilde_pp,1 = a(x)*c1(y) - lambda_g*c1(x)*b(y)`.
    pub(crate) sob_a: [f32; SOB_LEN],
    pub(crate) sob_b: [f32; SOB_LEN],
    pub(crate) lambda_g: f32,
    /// Padded 19×19 2-D kernels `[ch][dy + K_PAD_R][dx + K_PAD_R]` (zero outside support).
    pub(crate) k2d: [[[f32; K_PAD_LEN]; K_PAD_LEN]; 3],
    /// 4 symmetric scalar constants per channel for O(1) 5-site energy evaluation.
    pub(crate) stencil: [StencilConstants; 3],
}

impl SuperditherKernels {
    pub(crate) fn build(edge_weight: f32) -> Self {
        let ew = edge_weight.clamp(0.0, 2.0);
        Self::build_with_lambda(0.25 * (0.5 + ew))
    }

    pub(crate) fn build_with_lambda(lambda_g: f32) -> Self {
        // Reflective Näsänen-Sullivan luminance CSF at L = 20 cd/m^2:
        // Gamma = 1 / (0.525 * ln(20) + 3.91) ≈ 0.1824 -> spatial scale s1 ≈ 1.05 px.
        let gamma_ns = 1.0 / (0.525 * 20.0f32.ln() + 3.91);
        let s1 = 5.75 * gamma_ns;
        let p1 = build_nasanen_1d::<LUMA_P_LEN>(LUMA_P_R, s1);

        // Mullen chrominance CSFs (9-tap): wider low-pass than luminance.
        let p2 = build_gaussian_1d::<CHROMA_P_LEN>(CHROMA_P_R, 1.65);
        let p3 = build_gaussian_1d::<CHROMA_P_LEN>(CHROMA_P_R, 2.15);

        let c1 = autocorrelate_1d::<LUMA_P_LEN, LUMA_C_LEN>(&p1);
        let c2 = autocorrelate_1d::<CHROMA_P_LEN, CHROMA_C_LEN>(&p2);
        let c3 = autocorrelate_1d::<CHROMA_P_LEN, CHROMA_C_LEN>(&p3);

        // Rank-2 Sobolev 1-D factors:
        // sob_b[d] = c1(d-1) - 2*c1(d) + c1(d+1)  (1-D discrete Laplacian of c1)
        // sob_a[d] = c1(d) - lambda_g * sob_b[d]
        let mut sob_a = [0.0f32; SOB_LEN];
        let mut sob_b = [0.0f32; SOB_LEN];
        for i in 0..SOB_LEN {
            let d = i as isize - SOB_R as isize;
            let c_mid = sample_1d(&c1, LUMA_C_R, d);
            let c_l = sample_1d(&c1, LUMA_C_R, d - 1);
            let c_r = sample_1d(&c1, LUMA_C_R, d + 1);
            let lap = c_l - 2.0 * c_mid + c_r;
            sob_b[i] = lap;
            sob_a[i] = c_mid - lambda_g * lap;
        }

        // Fill padded 19×19 2-D kernels for all 3 channels.
        let mut k2d = [[[0.0f32; K_PAD_LEN]; K_PAD_LEN]; 3];
        for dy in -(K_R as isize)..=(K_R as isize) {
            let iy = (dy + K_PAD_R as isize) as usize;
            let cy1 = sample_1d(&c1, LUMA_C_R, dy);
            let by1 = sample_1d(&sob_b, SOB_R, dy);
            let cy2 = sample_1d(&c2, CHROMA_C_R, dy);
            let cy3 = sample_1d(&c3, CHROMA_C_R, dy);
            for dx in -(K_R as isize)..=(K_R as isize) {
                let ix = (dx + K_PAD_R as isize) as usize;
                let cx1 = sample_1d(&c1, LUMA_C_R, dx);
                let ax1 = sample_1d(&sob_a, SOB_R, dx);
                k2d[0][iy][ix] = ax1 * cy1 - lambda_g * cx1 * by1;
                k2d[1][iy][ix] = sample_1d(&c2, CHROMA_C_R, dx) * cy2;
                k2d[2][iy][ix] = sample_1d(&c3, CHROMA_C_R, dx) * cy3;
            }
        }

        let mut stencil = [StencilConstants {
            c00: 0.0,
            c10: 0.0,
            c11: 0.0,
            c20: 0.0,
        }; 3];
        for ch in 0..3 {
            stencil[ch] = StencilConstants {
                c00: k2d[ch][K_PAD_R][K_PAD_R],
                c10: k2d[ch][K_PAD_R][K_PAD_R + 1],
                c11: k2d[ch][K_PAD_R + 1][K_PAD_R + 1],
                c20: k2d[ch][K_PAD_R][K_PAD_R + 2],
            };
        }

        Self {
            #[cfg(test)]
            p1,
            c1,
            c2,
            c3,
            sob_a,
            sob_b,
            lambda_g,
            k2d,
            stencil,
        }
    }

    /// Initialize `c_tilde_pe` via fast separable 1-D convolutions:
    /// - Channel 0 (luminance): exact rank-2 separable Sobolev convolution
    ///   `a(x) * c1(y) * e_0 - lambda_g * c1(x) * b(y) * e_0`.
    /// - Channels 1, 2 (chrominance): separable 1-D `c2`, `c3` convolutions.
    pub(crate) fn init_cpe(
        &self,
        width: usize,
        height: usize,
        err: &[[f32; 3]],
        is_grayscale: bool,
    ) -> Vec<[f32; 3]> {
        let n = width * height;
        let mut out = vec![[0.0f32; 3]; n];
        let mut tmp_a = vec![0.0f32; n];
        let mut tmp_b = vec![0.0f32; n];

        // Channel 0: rank-2 separable Sobolev correlation (zero-padded boundaries).
        // Term 1: horiz `sob_a`, vert `c1`. Term 2: horiz `c1`, vert `-lambda_g * sob_b`.
        for y in 0..height {
            let row = y * width;
            for x in 0..width {
                let mut acc_a = 0.0f32;
                for (k, &wk) in self.sob_a.iter().enumerate() {
                    let nx = x as isize + (k as isize - SOB_R as isize);
                    if nx >= 0 && (nx as usize) < width {
                        acc_a += wk * err[row + nx as usize][0];
                    }
                }
                tmp_a[row + x] = acc_a;

                let mut acc_b = 0.0f32;
                for (k, &wk) in self.c1.iter().enumerate() {
                    let nx = x as isize + (k as isize - LUMA_C_R as isize);
                    if nx >= 0 && (nx as usize) < width {
                        acc_b += wk * err[row + nx as usize][0];
                    }
                }
                tmp_b[row + x] = acc_b;
            }
        }
        for y in 0..height {
            let row = y * width;
            for (k, &wk) in self.c1.iter().enumerate() {
                let ny = y as isize + (k as isize - LUMA_C_R as isize);
                if ny >= 0 && (ny as usize) < height {
                    let srow = ny as usize * width;
                    for x in 0..width {
                        out[row + x][0] += wk * tmp_a[srow + x];
                    }
                }
            }
            for (k, &wk) in self.sob_b.iter().enumerate() {
                let ny = y as isize + (k as isize - SOB_R as isize);
                if ny >= 0 && (ny as usize) < height {
                    let w_scaled = -self.lambda_g * wk;
                    let srow = ny as usize * width;
                    for x in 0..width {
                        out[row + x][0] += w_scaled * tmp_b[srow + x];
                    }
                }
            }
        }

        if is_grayscale {
            return out;
        }

        // Channels 1 and 2: separable Mullen chrominance correlations.
        for (ch, kernel) in [(1usize, &self.c2), (2usize, &self.c3)] {
            for y in 0..height {
                let row = y * width;
                for x in 0..width {
                    let mut acc = 0.0f32;
                    for (k, &wk) in kernel.iter().enumerate() {
                        let nx = x as isize + (k as isize - CHROMA_C_R as isize);
                        if nx >= 0 && (nx as usize) < width {
                            acc += wk * err[row + nx as usize][ch];
                        }
                    }
                    tmp_a[row + x] = acc;
                }
            }
            for y in 0..height {
                let row = y * width;
                for (k, &wk) in kernel.iter().enumerate() {
                    let ny = y as isize + (k as isize - CHROMA_C_R as isize);
                    if ny >= 0 && (ny as usize) < height {
                        let srow = ny as usize * width;
                        for x in 0..width {
                            out[row + x][ch] += wk * tmp_a[srow + x];
                        }
                    }
                }
            }
        }

        out
    }
}

/// Compute per-pixel diagonal perceptual metric tensor `g[m] = [g1, g2, g3, ws]`
/// in S-CIELAB opponent coordinates (`M_OPP`) from the analytical CIE L*a*b*
/// Jacobian `A = W * (0.01 * J_Lab(X_t)) * M_opp^{-1}`, taking the diagonal of
/// `A^T A`: `g_c = sum_r A[r][c]^2`.
///
/// - Automatically incorporates `X^{-2/3}` Weber-Fechner shadow sensitivity and
///   true CIE `L*a*b*` Red–Green (`O2`) and Blue–Yellow (`O3`) perceptual weights
///   relative to `M_OPP`'s channel scaling (`g2 / g1 ≈ 9–12×` in energy).
/// - Modulates the `L*` row by CSSIM edge salience
///   `ws = 1 + beta_edge * ||grad L||^2 / (||grad L||^2 + tau^2)`.
pub(crate) fn compute_metric_tensor(
    width: usize,
    height: usize,
    target_xyz: &[[f32; 3]],
    target_lab: &[[f32; 3]],
    edge_weight: f32,
) -> Vec<[f32; 4]> {
    let n = width * height;
    let inv_m_opp = invert_3x3(M_OPP).expect("M_OPP is invertible");
    let beta_edge = 2.0 * edge_weight.clamp(0.0, 2.0);
    let tau_sq = 0.08f32 * 0.08f32;

    let mut out = Vec::with_capacity(n);
    for y in 0..height {
        let yu = y.saturating_sub(1) * width;
        let yc = y * width;
        let yd = (y + 1).min(height - 1) * width;
        for x in 0..width {
            let xl = x.saturating_sub(1);
            let xr = (x + 1).min(width - 1);

            let l_ul = target_lab[yu + xl][0] * 0.01;
            let l_uc = target_lab[yu + x][0] * 0.01;
            let l_ur = target_lab[yu + xr][0] * 0.01;
            let l_cl = target_lab[yc + xl][0] * 0.01;
            let l_cr = target_lab[yc + xr][0] * 0.01;
            let l_dl = target_lab[yd + xl][0] * 0.01;
            let l_dc = target_lab[yd + x][0] * 0.01;
            let l_dr = target_lab[yd + xr][0] * 0.01;

            let gx = (l_ur + 2.0 * l_cr + l_dr - l_ul - 2.0 * l_cl - l_dl) * 0.25;
            let gy = (l_dl + 2.0 * l_dc + l_dr - l_ul - 2.0 * l_uc - l_ur) * 0.25;
            let grad_sq = gx * gx + gy * gy;

            let ws = 1.0 + beta_edge * grad_sq / (grad_sq + tau_sq);
            let ws_sqrt = ws.sqrt();

            // Floor slightly above zero to avoid the 0^{-2/3} derivative singularity
            // while preserving strong Weber-Fechner shadow sensitivity.
            let xn = [
                target_xyz[yc + x][0].clamp(0.015, 1.2),
                target_xyz[yc + x][1].clamp(0.015, 1.2),
                target_xyz[yc + x][2].clamp(0.015, 1.2),
            ];
            let fx_p = lab_f_deriv(xn[0]);
            let fy_p = lab_f_deriv(xn[1]);
            let fz_p = lab_f_deriv(xn[2]);

            let j_lab = [
                [0.0, 1.16 * fy_p * ws_sqrt, 0.0],
                [5.00 * fx_p, -5.00 * fy_p, 0.0],
                [0.0, 2.00 * fy_p, -2.00 * fz_p],
            ];
            let a = mat3_mul_mat3(j_lab, inv_m_opp);
            let g1 = a[0][0] * a[0][0] + a[1][0] * a[1][0] + a[2][0] * a[2][0];
            let g2 = a[0][1] * a[0][1] + a[1][1] * a[1][1] + a[2][1] * a[2][1];
            let g3 = a[0][2] * a[0][2] + a[1][2] * a[1][2] + a[2][2] * a[2][2];

            out.push([g1, g2, g3, ws]);
        }
    }
    out
}

#[inline]
fn lab_f_deriv(t: f32) -> f32 {
    const DELTA: f32 = 6.0 / 29.0;
    const DELTA3: f32 = DELTA * DELTA * DELTA;
    const INV_3D2: f32 = 1.0 / (3.0 * DELTA * DELTA);
    if t > DELTA3 {
        (1.0 / 3.0) * t.powf(-2.0 / 3.0)
    } else {
        INV_3D2
    }
}

#[inline]
fn sample_1d(arr: &[f32], radius: usize, offset: isize) -> f32 {
    let idx = offset + radius as isize;
    if idx >= 0 && (idx as usize) < arr.len() {
        arr[idx as usize]
    } else {
        0.0
    }
}

fn build_nasanen_1d<const N: usize>(r: usize, scale: f32) -> [f32; N] {
    let mut k = [0.0f32; N];
    let mut sum = 0.0f32;
    for (i, slot) in k.iter_mut().enumerate() {
        let d = (i as isize - r as isize) as f32 / scale;
        let v = (1.0 + d * d).powf(-1.5);
        *slot = v;
        sum += v;
    }
    let inv = 1.0 / sum;
    for slot in &mut k {
        *slot *= inv;
    }
    k
}

fn build_gaussian_1d<const N: usize>(r: usize, sigma: f32) -> [f32; N] {
    let mut k = [0.0f32; N];
    let mut sum = 0.0f32;
    let inv_2s2 = 1.0 / (2.0 * sigma * sigma);
    for (i, slot) in k.iter_mut().enumerate() {
        let d = (i as isize - r as isize) as f32;
        let v = (-d * d * inv_2s2).exp();
        *slot = v;
        sum += v;
    }
    let inv = 1.0 / sum;
    for slot in &mut k {
        *slot *= inv;
    }
    k
}

fn autocorrelate_1d<const P: usize, const C: usize>(p: &[f32; P]) -> [f32; C] {
    let rp = (P / 2) as isize;
    let rc = (C / 2) as isize;
    let mut c = [0.0f32; C];
    for (idx, slot) in c.iter_mut().enumerate() {
        let lag = idx as isize - rc;
        let mut acc = 0.0f32;
        for (i, &pi) in p.iter().enumerate() {
            let j = i as isize + lag;
            if j >= 0 && j < P as isize {
                acc += pi * p[j as usize];
            }
        }
        *slot = acc;
    }
    let _ = rp;
    c
}
