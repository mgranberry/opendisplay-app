//! A4 — Dependency-free CIE CAM16-UCS forward mapping (Li et al. 2017)
//! calibrated for dim reflective indoor viewing (`L_A = 20 cd/m^2`, average
//! surround `c = 0.69, N_c = 1.0, F = 1.0`, `Y_b = 20`, normalized to measured
//! panel white `X_0`), and per-pixel symmetric 3×3 perceptual metric tensor
//! `G[m] = (J_Phi(X_t[m]) * M_opp^{-1})^T * (J_Phi(X_t[m]) * M_opp^{-1})`
//! modulated by CSSIM edge salience `w_s[m]`.

use crate::superdither::palette::{invert_3x3, mat3_mul_mat3, mat3_mul_vec, M_OPP};

/// CAT16 chromatic adaptation / cone matrix `M_16` (Li et al. 2017).
const M16: [[f32; 3]; 3] = [
    [0.401_288, 0.650_173, -0.051_461],
    [-0.250_268, 1.204_414, 0.045_854],
    [-0.002_079, 0.048_952, 0.953_127],
];

/// Precomputed viewing-condition constants for dim reflective indoor viewing
/// (`L_A = 20 cd/m^2`, `c = 0.69`, `N_c = 1.0`, `F = 1.0`, `Y_b = 20`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Cam16ViewingConditions {
    /// Reference panel white scaled to `Y_w = 100`.
    white_100: [f32; 3],
    c: f32,
    nc: f32,
    z: f32,
    fl: f32,
    fl_root4: f32,
    n_bb: f32,
    n_cb: f32,
    d_rgb: [f32; 3],
    a_w: f32,
    bg_pow: f32,
}

impl Cam16ViewingConditions {
    /// Calibrate CAM16-UCS for dim reflective indoor viewing normalized to
    /// the measured panel white `paper_white_xyz`.
    pub(crate) fn dim_reflective(paper_white_xyz: [f32; 3]) -> Self {
        let l_a = 20.0f32;
        let y_b = 20.0f32;
        let y_w = 100.0f32;
        let c = 0.69f32;
        let nc = 1.0f32;
        let f_sur = 1.0f32;

        let scale = y_w / paper_white_xyz[1].max(1e-4);
        let white_100 = [
            paper_white_xyz[0] * scale,
            paper_white_xyz[1] * scale,
            paper_white_xyz[2] * scale,
        ];

        let k = 1.0 / (5.0 * l_a + 1.0);
        let k4 = k * k * k * k;
        let fl = 0.2 * k4 * (5.0 * l_a) + 0.1 * (1.0 - k4) * (1.0 - k4) * (5.0 * l_a).cbrt();
        let fl_root4 = fl.sqrt().sqrt();

        let n = y_b / y_w;
        let z = 1.48 + n.sqrt();
        let n_bb = 0.725 * n.powf(-0.2);
        let n_cb = n_bb;
        let bg_pow = (1.64 - 0.29f32.powf(n)).powf(0.73);

        let d = (f_sur * (1.0 - (1.0 / 3.6) * ((-l_a - 42.0) / 92.0).exp())).clamp(0.0, 1.0);
        let rgb_w = mat3_mul_vec(M16, white_100);
        let d_rgb = [
            d * (y_w / rgb_w[0].max(1e-5)) + 1.0 - d,
            d * (y_w / rgb_w[1].max(1e-5)) + 1.0 - d,
            d * (y_w / rgb_w[2].max(1e-5)) + 1.0 - d,
        ];

        let r_aw = cone_compress(d_rgb[0] * rgb_w[0], fl);
        let g_aw = cone_compress(d_rgb[1] * rgb_w[1], fl);
        let b_aw = cone_compress(d_rgb[2] * rgb_w[2], fl);
        let a_w = (2.0 * r_aw + g_aw + 0.05 * b_aw - 0.305) * n_bb;

        Self {
            white_100,
            c,
            nc,
            z,
            fl,
            fl_root4,
            n_bb,
            n_cb,
            d_rgb,
            a_w: a_w.max(1e-5),
            bg_pow,
        }
    }

    /// Forward mapping `Phi: R^3_{XYZ_norm} -> R^3_{CAM16-UCS}` returning
    /// `[J', a', b']` (with `J' in [0, 100]` for `xyz_norm in [0, 1]^3`).
    #[inline]
    pub(crate) fn xyz_norm_to_ucs(&self, xyz_norm: [f32; 3]) -> [f32; 3] {
        let xyz = [
            xyz_norm[0] * self.white_100[0],
            xyz_norm[1] * self.white_100[1],
            xyz_norm[2] * self.white_100[2],
        ];
        let rgb = mat3_mul_vec(M16, xyz);
        let r_a = cone_compress(self.d_rgb[0] * rgb[0], self.fl);
        let g_a = cone_compress(self.d_rgb[1] * rgb[1], self.fl);
        let b_a = cone_compress(self.d_rgb[2] * rgb[2], self.fl);

        let a = r_a - (12.0 / 11.0) * g_a + (1.0 / 11.0) * b_a;
        let b = (r_a + g_a - 2.0 * b_a) / 9.0;
        let a_ach = ((2.0 * r_a + g_a + 0.05 * b_a - 0.305) * self.n_bb).max(0.0);

        if a_ach <= 1e-9 {
            return [0.0, 0.0, 0.0];
        }
        let j = 100.0 * (a_ach / self.a_w).powf(self.c * self.z);
        let j_prime = (1.7 * j) / (1.0 + 0.007 * j);

        let ab_hypot = a.hypot(b);
        if ab_hypot <= 1e-9 {
            return [j_prime, 0.0, 0.0];
        }
        let cos_h = a / ab_hypot;
        let sin_h = b / ab_hypot;
        let h_rad = b.atan2(a);
        let e_t = 0.25 * ((h_rad + 2.0).cos() + 3.8);

        let denom = (r_a + g_a + 1.05 * b_a).max(1e-6);
        let t = (50_000.0 / 13.0) * self.nc * self.n_cb * e_t * ab_hypot / denom;
        let alpha = t.max(0.0).powf(0.9) * self.bg_pow;
        let chroma = alpha * (j * 0.01).sqrt();
        let m_color = chroma * self.fl_root4;
        let m_prime = (1.0 + 0.0228 * m_color).ln() / 0.0228;

        [j_prime, m_prime * cos_h, m_prime * sin_h]
    }
}

#[inline]
fn cone_compress(v: f32, fl: f32) -> f32 {
    let abs_v = v.abs();
    let p = (fl * abs_v * 0.01).powf(0.42);
    let mag = (400.0 * p) / (p + 27.13);
    if v >= 0.0 {
        mag + 0.1
    } else {
        -mag + 0.1
    }
}

/// Packed symmetric 3×3 perceptual metric tensor `[g00, g11, g22, g01, g02, g12]`
/// in S-CIELAB opponent coordinates.
pub(crate) type SymMat3 = [f32; 6];

/// Compute per-pixel symmetric 3×3 CAM16-UCS metric tensor
/// `G[m] = (W * J_Phi(X_t[m]) * M_opp^{-1})^T * (W * J_Phi(X_t[m]) * M_opp^{-1})`
/// via central differences, modulated by CSSIM edge salience `w_s[m]` on the
/// lightness axis `J'` (preserving exact symmetry and positive semi-definiteness).
///
/// Normalized by `1e-4` (equivalently scaling `J', a', b'` by `0.01`) so the
/// energy scale matches `f32` DBS convergence tolerances.
pub(crate) fn compute_cam16_metric_tensors(
    width: usize,
    height: usize,
    target_xyz: &[[f32; 3]],
    target_lab: &[[f32; 3]],
    vc: &Cam16ViewingConditions,
    edge_weight: f32,
) -> Vec<SymMat3> {
    let n = width * height;
    let inv_m_opp = invert_3x3(M_OPP).expect("M_OPP is invertible");
    let beta_edge = 2.0 * edge_weight.clamp(0.0, 2.0);
    let tau_sq = 0.08f32 * 0.08f32;
    let eps = 2.0e-3f32;
    let inv_2eps_scaled = 0.01 / (2.0 * eps);

    let mut out = vec![[0.0f32; 6]; n];
    let chunks = if height >= 64 { 8usize } else { 1usize };
    if chunks == 1 {
        fill_metric_rows(
            0,
            height,
            width,
            height,
            target_xyz,
            target_lab,
            vc,
            inv_m_opp,
            beta_edge,
            tau_sq,
            eps,
            inv_2eps_scaled,
            &mut out,
        );
    } else {
        let mut rem = out.as_mut_slice();
        let mut tasks = Vec::with_capacity(chunks);
        for c in 0..chunks {
            let y0 = (c * height) / chunks;
            let y1 = ((c + 1) * height) / chunks;
            let (part, rest) = rem.split_at_mut((y1 - y0) * width);
            rem = rest;
            tasks.push((y0, y1, part));
        }
        std::thread::scope(|s| {
            for (y0, y1, part) in tasks {
                s.spawn(move || {
                    fill_metric_rows(
                        y0,
                        y1,
                        width,
                        height,
                        target_xyz,
                        target_lab,
                        vc,
                        inv_m_opp,
                        beta_edge,
                        tau_sq,
                        eps,
                        inv_2eps_scaled,
                        part,
                    );
                });
            }
        });
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn fill_metric_rows(
    y0: usize,
    y1: usize,
    width: usize,
    height: usize,
    target_xyz: &[[f32; 3]],
    target_lab: &[[f32; 3]],
    vc: &Cam16ViewingConditions,
    inv_m_opp: [[f32; 3]; 3],
    beta_edge: f32,
    tau_sq: f32,
    eps: f32,
    inv_2eps_scaled: f32,
    out: &mut [SymMat3],
) {
    for y in y0..y1 {
        let yu = y.saturating_sub(1) * width;
        let yc = y * width;
        let yd = (y + 1).min(height - 1) * width;
        let dst_row = (y - y0) * width;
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
            let ws_sqrt = (1.0 + beta_edge * grad_sq / (grad_sq + tau_sq)).sqrt();

            // Floor slightly above zero so central differences avoid the 0^{0.42}
            // derivative singularity while preserving dark-shadow sensitivity.
            let base = [
                target_xyz[yc + x][0].clamp(0.015, 1.2),
                target_xyz[yc + x][1].clamp(0.015, 1.2),
                target_xyz[yc + x][2].clamp(0.015, 1.2),
            ];

            // Compensate for dim-reflective Hunt chroma compression (fl_root4 < 1)
            // and CAM16-UCS's 1.7x J' lightness stretch so high-frequency chroma
            // errors (e.g., Blue/Green dots in warm skin tones) retain full
            // perceptual weight against the Sobolev-boosted luminance channel.
            const CHROMA_WEIGHT: f32 = 1.85;
            let mut j_phi = [[0.0f32; 3]; 3];
            for axis in 0..3 {
                let mut xp = base;
                let mut xm = base;
                xp[axis] += eps;
                xm[axis] -= eps;
                let fp = vc.xyz_norm_to_ucs(xp);
                let fm = vc.xyz_norm_to_ucs(xm);
                j_phi[0][axis] = (fp[0] - fm[0]) * inv_2eps_scaled * ws_sqrt;
                j_phi[1][axis] = (fp[1] - fm[1]) * inv_2eps_scaled * CHROMA_WEIGHT;
                j_phi[2][axis] = (fp[2] - fm[2]) * inv_2eps_scaled * CHROMA_WEIGHT;
            }

            // A = W * J_Phi * M_opp^{-1}; G = A^T * A (guaranteed symmetric PSD).
            let a = mat3_mul_mat3(j_phi, inv_m_opp);
            let g00 = a[0][0] * a[0][0] + a[1][0] * a[1][0] + a[2][0] * a[2][0];
            let g11 = a[0][1] * a[0][1] + a[1][1] * a[1][1] + a[2][1] * a[2][1];
            let g22 = a[0][2] * a[0][2] + a[1][2] * a[1][2] + a[2][2] * a[2][2];
            let g01 = a[0][0] * a[0][1] + a[1][0] * a[1][1] + a[2][0] * a[2][1];
            let g02 = a[0][0] * a[0][2] + a[1][0] * a[1][2] + a[2][0] * a[2][2];
            let g12 = a[0][1] * a[0][2] + a[1][1] * a[1][2] + a[2][1] * a[2][2];

            out[dst_row + x] = [g00, g11, g22, g01, g02, g12];
        }
    }
}

/// Evaluate exact 3×3 symmetric tensor quadratic form `r^T * G * r`.
#[inline]
#[cfg(test)]
pub(crate) fn sym3_quad_form(g: SymMat3, r: [f32; 3]) -> f32 {
    g[0] * r[0] * r[0]
        + g[1] * r[1] * r[1]
        + g[2] * r[2] * r[2]
        + 2.0 * (g[3] * r[0] * r[1] + g[4] * r[0] * r[2] + g[5] * r[1] * r[2])
}
