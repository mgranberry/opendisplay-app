//! A4 — Wider reflective CSF kernels (`r_p = 4` / 9×9 luminance, `r_p = 5` /
//! 11×11 chrominance), full Sobolev gradient + Laplacian autocorrelation
//! collapse (`c_tilde_pp,1 = c_pp,1 - lambda_g * (Delta * c_pp,1) + lambda_l * (Delta * Delta * c_pp,1)`),
//! and exact cross-channel correlations `c_{ij} = p_i * p_j` for the 3×3
//! CAM16-UCS metric tensor quadratic form.

use crate::superdither::kernels::StencilConstants;

/// Luminance CSF radius (`r_p = 4`, 9-tap).
pub(crate) const A4_LUMA_P_R: usize = 4;
pub(crate) const A4_LUMA_P_LEN: usize = 2 * A4_LUMA_P_R + 1;

/// Chrominance CSF radius (`r_p = 5`, 11-tap).
pub(crate) const A4_CHROMA_P_R: usize = 5;
pub(crate) const A4_CHROMA_P_LEN: usize = 2 * A4_CHROMA_P_R + 1;

/// Full Sobolev radius (`2 * A4_LUMA_P_R + 2 = 10`, 21×21) and chrominance
/// autocorrelation radius (`2 * A4_CHROMA_P_R = 10`, 21×21).
pub(crate) const A4_K_R: usize = 10;
pub(crate) const A4_K_LEN: usize = 2 * A4_K_R + 1;

/// Padded 2-D kernel radius (`A4_K_R + 2 = 12`, 25×25) so fused 5-site scatter
/// is branchless over `[-A4_K_R - 1, A4_K_R + 1]`.
pub(crate) const A4_PAD_R: usize = A4_K_R + 2;
pub(crate) const A4_PAD_LEN: usize = 2 * A4_PAD_R + 1;

/// Default full Sobolev gradient weight `lambda_g = 0.20`.
pub(crate) const A4_LAMBDA_G: f32 = 0.20;
/// Default full Sobolev Laplacian weight `lambda_l = 0.02`.
pub(crate) const A4_LAMBDA_L: f32 = 0.02;

/// Index mapping for the 6 unique symmetric channel pairs `(i, j)`:
/// `0:(0,0), 1:(1,1), 2:(2,2), 3:(0,1), 4:(0,2), 5:(1,2)`.
pub(crate) const PAIR_00: usize = 0;
pub(crate) const PAIR_11: usize = 1;
pub(crate) const PAIR_22: usize = 2;
pub(crate) const PAIR_01: usize = 3;
pub(crate) const PAIR_02: usize = 4;
pub(crate) const PAIR_12: usize = 5;

/// Precomputed wider reflective CSFs, full Sobolev-collapsed luminance kernel,
/// cross-channel correlations `c_{ij} = p_i * p_j`, and padded 25×25 tables.
#[derive(Clone, Debug)]
pub(crate) struct A4Kernels {
    pub(crate) p1: [f32; A4_LUMA_P_LEN],
    pub(crate) p2: [f32; A4_CHROMA_P_LEN],
    pub(crate) p3: [f32; A4_CHROMA_P_LEN],
    /// 1-D kernels for the 6 symmetric pairs (all padded to `A4_K_LEN` = 21).
    c1d: [[f32; A4_K_LEN]; 6],
    /// Rank-3 separable 1-D factors for full Sobolev `c_tilde_pp,1`:
    /// `sob_a(x)*c0(y) + c0(x)*sob_e(y) + 2*lambda_l*sob_b(x)*sob_b(y)`.
    sob_a: [f32; A4_K_LEN],
    sob_b: [f32; A4_K_LEN],
    sob_e: [f32; A4_K_LEN],
    #[cfg(test)]
    pub(crate) lambda_g: f32,
    pub(crate) lambda_l: f32,
    /// Padded 25×25 2-D kernels for the 6 unique pairs `[pair][dy + PAD_R][dx + PAD_R]`.
    pub(crate) k2d: [[[f32; A4_PAD_LEN]; A4_PAD_LEN]; 6],
    /// 4 symmetric scalar constants `(c00, c10, c11, c20)` per unique pair.
    pub(crate) stencil: [StencilConstants; 6],
}

impl A4Kernels {
    /// Build wider reflective CSF + full Sobolev kernels.
    /// `sigma_scale = 1.0` for main passes; `1.3` for Pass 1 annealing.
    pub(crate) fn build(sigma_scale: f32, lambda_g: f32, lambda_l: f32) -> Self {
        let gamma_ns = 1.0 / (0.525 * 20.0f32.ln() + 3.91);
        let s1 = 5.75 * gamma_ns * sigma_scale;
        let p1 = build_nasanen_1d::<A4_LUMA_P_LEN>(A4_LUMA_P_R, s1);
        // Reflective arm's-length chrominance CSFs (~136 DPI Spectra 6):
        // wider than luminance p1, but tight enough that isolated Blue/Green
        // dots in warm skin tones remain perceptually visible to DBS.
        let p2 = build_gaussian_1d::<A4_CHROMA_P_LEN>(A4_CHROMA_P_R, 1.25 * sigma_scale);
        let p3 = build_gaussian_1d::<A4_CHROMA_P_LEN>(A4_CHROMA_P_R, 1.45 * sigma_scale);

        let c00 = cross_correlate_1d(&p1, A4_LUMA_P_R, &p1, A4_LUMA_P_R);
        let c11 = cross_correlate_1d(&p2, A4_CHROMA_P_R, &p2, A4_CHROMA_P_R);
        let c22 = cross_correlate_1d(&p3, A4_CHROMA_P_R, &p3, A4_CHROMA_P_R);
        let c01 = cross_correlate_1d(&p1, A4_LUMA_P_R, &p2, A4_CHROMA_P_R);
        let c02 = cross_correlate_1d(&p1, A4_LUMA_P_R, &p3, A4_CHROMA_P_R);
        let c12 = cross_correlate_1d(&p2, A4_CHROMA_P_R, &p3, A4_CHROMA_P_R);
        let c1d = [c00, c11, c22, c01, c02, c12];

        // 1-D discrete Laplacian `b = D_xx * c00` and biharmonic `d = D_xx * b`.
        let mut sob_b = [0.0f32; A4_K_LEN];
        for (i, slot) in sob_b.iter_mut().enumerate() {
            let d = i as isize - A4_K_R as isize;
            *slot = sample_k(&c00, d - 1) - 2.0 * sample_k(&c00, d) + sample_k(&c00, d + 1);
        }
        let mut sob_a = [0.0f32; A4_K_LEN];
        let mut sob_e = [0.0f32; A4_K_LEN];
        for i in 0..A4_K_LEN {
            let d = i as isize - A4_K_R as isize;
            let bih = sample_k(&sob_b, d - 1) - 2.0 * sample_k(&sob_b, d) + sample_k(&sob_b, d + 1);
            let e_val = -lambda_g * sob_b[i] + lambda_l * bih;
            sob_e[i] = e_val;
            sob_a[i] = c00[i] + e_val;
        }

        // Fill padded 25×25 2-D kernels for all 6 unique pairs.
        let mut k2d = [[[0.0f32; A4_PAD_LEN]; A4_PAD_LEN]; 6];
        for dy in -(A4_K_R as isize)..=(A4_K_R as isize) {
            let iy = (dy + A4_PAD_R as isize) as usize;
            let ky = (dy + A4_K_R as isize) as usize;
            let c0_y = c00[ky];
            let b_y = sob_b[ky];
            let e_y = sob_e[ky];
            for dx in -(A4_K_R as isize)..=(A4_K_R as isize) {
                let ix = (dx + A4_PAD_R as isize) as usize;
                let kx = (dx + A4_K_R as isize) as usize;
                k2d[PAIR_00][iy][ix] =
                    sob_a[kx] * c0_y + c00[kx] * e_y + 2.0 * lambda_l * sob_b[kx] * b_y;
                for pair in 1..6 {
                    k2d[pair][iy][ix] = c1d[pair][kx] * c1d[pair][ky];
                }
            }
        }

        let mut stencil = [StencilConstants {
            c00: 0.0,
            c10: 0.0,
            c11: 0.0,
            c20: 0.0,
        }; 6];
        for pair in 0..6 {
            stencil[pair] = StencilConstants {
                c00: k2d[pair][A4_PAD_R][A4_PAD_R],
                c10: k2d[pair][A4_PAD_R][A4_PAD_R + 1],
                c11: k2d[pair][A4_PAD_R + 1][A4_PAD_R + 1],
                c20: k2d[pair][A4_PAD_R][A4_PAD_R + 2],
            };
        }

        Self {
            p1,
            p2,
            p3,
            c1d,
            sob_a,
            sob_b,
            sob_e,
            #[cfg(test)]
            lambda_g,
            lambda_l,
            k2d,
            stencil,
        }
    }

    /// Map ordered channel pair `(i, j)` to its symmetric kernel index in `0..6`.
    #[inline]
    pub(crate) const fn pair_index(i: usize, j: usize) -> usize {
        match (i, j) {
            (0, 0) => PAIR_00,
            (1, 1) => PAIR_11,
            (2, 2) => PAIR_22,
            (0, 1) | (1, 0) => PAIR_01,
            (0, 2) | (2, 0) => PAIR_02,
            _ => PAIR_12,
        }
    }

    /// Initialize the 9-component correlation field `C[m][i * 3 + j] = (c_{ij} * e_j)[m]`
    /// via fast separable 1-D convolutions (zero-padded boundaries).
    /// On grayscale palettes, only `C[m][0] = (c_tilde_00 * e_0)[m]` is populated.
    pub(crate) fn init_cpe9(
        &self,
        width: usize,
        height: usize,
        err: &[[f32; 3]],
        is_grayscale: bool,
    ) -> Vec<[f32; 9]> {
        let n = width * height;
        let mut out = vec![[0.0f32; 9]; n];
        let mut tmp_a = vec![0.0f32; n];
        let mut tmp_b = vec![0.0f32; n];
        let mut tmp_c = vec![0.0f32; n];

        // (0, 0): exact rank-3 separable full Sobolev correlation on e_0.
        convolve_horiz_ch(width, height, err, 0, &self.sob_a, &mut tmp_a);
        convolve_horiz_ch(width, height, err, 0, &self.c1d[PAIR_00], &mut tmp_b);
        convolve_horiz_ch(width, height, err, 0, &self.sob_b, &mut tmp_c);
        accum_vert_slot(width, height, &tmp_a, &self.c1d[PAIR_00], 1.0, &mut out, 0);
        accum_vert_slot(width, height, &tmp_b, &self.sob_e, 1.0, &mut out, 0);
        if self.lambda_l != 0.0 {
            accum_vert_slot(
                width,
                height,
                &tmp_c,
                &self.sob_b,
                2.0 * self.lambda_l,
                &mut out,
                0,
            );
        }

        if is_grayscale {
            return out;
        }

        // Remaining 8 entries (i, j) != (0, 0): separable c_{ij} * e_j.
        for i in 0..3 {
            for j in 0..3 {
                if i == 0 && j == 0 {
                    continue;
                }
                let pair = Self::pair_index(i, j);
                let k1d = &self.c1d[pair];
                convolve_horiz_ch(width, height, err, j, k1d, &mut tmp_a);
                accum_vert_slot(width, height, &tmp_a, k1d, 1.0, &mut out, i * 3 + j);
            }
        }
        out
    }

    /// Separable PSF forward filter `p * signal` in S-CIELAB opponent space
    /// (clamped boundaries, used by A6 to compute perceived halftone `X_h_bar`).
    pub(crate) fn filter_opp_psf(
        &self,
        width: usize,
        height: usize,
        opp: &[[f32; 3]],
    ) -> Vec<[f32; 3]> {
        let n = width * height;
        let mut tmp = vec![[0.0f32; 3]; n];
        let mut out = vec![[0.0f32; 3]; n];
        let ps: [&[f32]; 3] = [&self.p1, &self.p2, &self.p3];
        let rs = [
            A4_LUMA_P_R as isize,
            A4_CHROMA_P_R as isize,
            A4_CHROMA_P_R as isize,
        ];

        for y in 0..height {
            let row = y * width;
            for x in 0..width {
                let mut acc = [0.0f32; 3];
                for ch in 0..3 {
                    let r = rs[ch];
                    let mut sum = 0.0f32;
                    for (k, &wk) in ps[ch].iter().enumerate() {
                        let sx =
                            (x as isize + k as isize - r).clamp(0, width as isize - 1) as usize;
                        sum += wk * opp[row + sx][ch];
                    }
                    acc[ch] = sum;
                }
                tmp[row + x] = acc;
            }
        }
        for y in 0..height {
            let row = y * width;
            for x in 0..width {
                let mut acc = [0.0f32; 3];
                for ch in 0..3 {
                    let r = rs[ch];
                    let mut sum = 0.0f32;
                    for (k, &wk) in ps[ch].iter().enumerate() {
                        let sy =
                            (y as isize + k as isize - r).clamp(0, height as isize - 1) as usize;
                        sum += wk * tmp[sy * width + x][ch];
                    }
                    acc[ch] = sum;
                }
                out[row + x] = acc;
            }
        }
        out
    }
}

fn convolve_horiz_ch(
    width: usize,
    height: usize,
    err: &[[f32; 3]],
    ch: usize,
    k1d: &[f32; A4_K_LEN],
    dst: &mut [f32],
) {
    let r = A4_K_R as isize;
    for y in 0..height {
        let row = y * width;
        for x in 0..width {
            let mut acc = 0.0f32;
            for (k, &wk) in k1d.iter().enumerate() {
                let nx = x as isize + k as isize - r;
                if nx >= 0 && (nx as usize) < width {
                    acc += wk * err[row + nx as usize][ch];
                }
            }
            dst[row + x] = acc;
        }
    }
}

fn accum_vert_slot(
    width: usize,
    height: usize,
    src: &[f32],
    k1d: &[f32; A4_K_LEN],
    scale: f32,
    out: &mut [[f32; 9]],
    slot: usize,
) {
    let r = A4_K_R as isize;
    for y in 0..height {
        let row = y * width;
        for (k, &wk) in k1d.iter().enumerate() {
            let ny = y as isize + k as isize - r;
            if ny >= 0 && (ny as usize) < height {
                let w = wk * scale;
                let srow = ny as usize * width;
                for x in 0..width {
                    out[row + x][slot] += w * src[srow + x];
                }
            }
        }
    }
}

#[inline]
fn sample_k(arr: &[f32; A4_K_LEN], offset: isize) -> f32 {
    let idx = offset + A4_K_R as isize;
    if idx >= 0 && (idx as usize) < A4_K_LEN {
        arr[idx as usize]
    } else {
        0.0
    }
}

fn cross_correlate_1d(p: &[f32], rp: usize, q: &[f32], rq: usize) -> [f32; A4_K_LEN] {
    let mut out = [0.0f32; A4_K_LEN];
    let rc = A4_K_R as isize;
    for (idx, slot) in out.iter_mut().enumerate() {
        let lag = idx as isize - rc;
        let mut acc = 0.0f32;
        for (i, &pi) in p.iter().enumerate() {
            let x = i as isize - rp as isize;
            let j = x + lag + rq as isize;
            if j >= 0 && (j as usize) < q.len() {
                acc += pi * q[j as usize];
            }
        }
        *slot = acc;
    }
    out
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
