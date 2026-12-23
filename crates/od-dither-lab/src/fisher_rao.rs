//! Smooth entropic mirror-descent (Fisher-Rao natural gradient) on the ink
//! probability simplex $\Delta^K$ with fast `f32` separable HVS Gaussian blurs,
//! followed by deterministic 64×64 blue-noise rounding.

use crate::blue_noise::blue_noise_rank;
use crate::color::PaletteModel;
use crate::simplex::simplex_weight_field;

const MIRROR_STEPS: usize = 4;
const STEP_SIZE: f32 = 1.8;
const ENTROPY_TAU: f32 = 0.008;
const WEIGHT_FLOOR: f32 = 1e-3;

/// Halftone a YyCxCz image via Fisher-Rao natural gradient descent on $\Delta^K$
/// and deterministic blue-noise rounding.
pub(crate) fn dither_fisher_rao(
    width: usize,
    height: usize,
    ycc_img: &[[f32; 3]],
    palette: &PaletteModel,
    edge_weight: f32,
) -> Vec<u8> {
    let n = width * height;
    let k = palette.len();
    if k <= 1 {
        return vec![palette.canonical[0]; n];
    }

    // Initialize probability distribution w(x) in Delta^K from gamut simplex weights.
    let mut weights = simplex_weight_field(ycc_img, palette);
    for i in 0..n {
        let slice = &mut weights[i * k..(i + 1) * k];
        let mut sum = 0.0f32;
        for w in slice.iter_mut() {
            *w = w.max(WEIGHT_FLOOR);
            sum += *w;
        }
        let inv = 1.0 / sum;
        for w in slice.iter_mut() {
            *w *= inv;
        }
    }

    let luma_w = 1.0 + 0.5 * edge_weight.clamp(0.0, 2.0);
    let chroma_w = 0.75f32;

    let mut residual = vec![[0.0f32; 3]; n];
    let mut scratch = vec![[0.0f32; 3]; n];

    for _step in 0..MIRROR_STEPS {
        // 1. Expected color residual e(x) = C w(x) - t(x).
        for i in 0..n {
            let base = i * k;
            let mut ey = 0.0f32;
            let mut ex = 0.0f32;
            let mut ez = 0.0f32;
            for j in 0..k {
                let wj = weights[base + j];
                let cj = palette.ycc[j];
                ey += wj * cj[0];
                ex += wj * cj[1];
                ez += wj * cj[2];
            }
            let t = ycc_img[i];
            residual[i] = [ey - t[0], ex - t[1], ez - t[2]];
        }

        // 2. Forward HVS blur r = g * e, then symmetric adjoint blur adj = g^T * r.
        hvs_blur_inplace(&mut residual, &mut scratch, width, height);
        hvs_blur_inplace(&mut residual, &mut scratch, width, height);

        // 3. Fisher-Rao multiplicative (entropic mirror-descent) step on Delta^K.
        for (i, &adj) in residual.iter().enumerate() {
            let base = i * k;
            let mut log_next = [0.0f32; 16];
            let mut max_log = f32::NEG_INFINITY;
            for j in 0..k {
                let wj = weights[base + j].max(1e-6);
                let ln_w = wj.ln();
                let cj = palette.ycc[j];
                let data_grad =
                    luma_w * adj[0] * cj[0] + chroma_w * (adj[1] * cj[1] + adj[2] * cj[2]);
                let grad = data_grad + ENTROPY_TAU * (ln_w + 1.0);
                let lw = ln_w - STEP_SIZE * grad;
                log_next[j] = lw;
                if lw > max_log {
                    max_log = lw;
                }
            }
            let mut sum = 0.0f32;
            for j in 0..k {
                let v = (log_next[j] - max_log).exp().max(1e-6);
                weights[base + j] = v;
                sum += v;
            }
            let inv = 1.0 / sum;
            for j in 0..k {
                weights[base + j] *= inv;
            }
        }
    }

    // 4. Deterministic 64x64 blue-noise CDF rounding ordered by ink luminance.
    let mut out = Vec::with_capacity(n);
    for y in 0..height {
        let row = y * width;
        for x in 0..width {
            let base = (row + x) * k;
            let t = blue_noise_rank(x, y);
            let mut acc = 0.0f32;
            let mut chosen = *palette.luma_order.last().unwrap();
            for &ink_idx in &palette.luma_order {
                acc += weights[base + ink_idx];
                if t < acc {
                    chosen = ink_idx;
                    break;
                }
            }
            out.push(palette.canonical[chosen]);
        }
    }
    out
}

/// Fast separable HVS eye-model blur: 5-tap Gaussian on luminance `Yy` and
/// wider 7-tap Gaussian on opponent chrominance `Cx, Cz`.
fn hvs_blur_inplace(data: &mut [[f32; 3]], tmp: &mut [[f32; 3]], w: usize, h: usize) {
    // Horizontal pass
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let xm3 = x.saturating_sub(3);
            let xm2 = x.saturating_sub(2);
            let xm1 = x.saturating_sub(1);
            let xp1 = (x + 1).min(w - 1);
            let xp2 = (x + 2).min(w - 1);
            let xp3 = (x + 3).min(w - 1);

            let yy = (data[row + xm2][0]
                + 4.0 * data[row + xm1][0]
                + 6.0 * data[row + x][0]
                + 4.0 * data[row + xp1][0]
                + data[row + xp2][0])
                * (1.0 / 16.0);

            let cx = (data[row + xm3][1]
                + 6.0 * data[row + xm2][1]
                + 15.0 * data[row + xm1][1]
                + 20.0 * data[row + x][1]
                + 15.0 * data[row + xp1][1]
                + 6.0 * data[row + xp2][1]
                + data[row + xp3][1])
                * (1.0 / 64.0);

            let cz = (data[row + xm3][2]
                + 6.0 * data[row + xm2][2]
                + 15.0 * data[row + xm1][2]
                + 20.0 * data[row + x][2]
                + 15.0 * data[row + xp1][2]
                + 6.0 * data[row + xp2][2]
                + data[row + xp3][2])
                * (1.0 / 64.0);

            tmp[row + x] = [yy, cx, cz];
        }
    }

    // Vertical pass
    for y in 0..h {
        let ym3 = y.saturating_sub(3) * w;
        let ym2 = y.saturating_sub(2) * w;
        let ym1 = y.saturating_sub(1) * w;
        let y0 = y * w;
        let yp1 = (y + 1).min(h - 1) * w;
        let yp2 = (y + 2).min(h - 1) * w;
        let yp3 = (y + 3).min(h - 1) * w;

        for x in 0..w {
            let yy = (tmp[ym2 + x][0]
                + 4.0 * tmp[ym1 + x][0]
                + 6.0 * tmp[y0 + x][0]
                + 4.0 * tmp[yp1 + x][0]
                + tmp[yp2 + x][0])
                * (1.0 / 16.0);

            let cx = (tmp[ym3 + x][1]
                + 6.0 * tmp[ym2 + x][1]
                + 15.0 * tmp[ym1 + x][1]
                + 20.0 * tmp[y0 + x][1]
                + 15.0 * tmp[yp1 + x][1]
                + 6.0 * tmp[yp2 + x][1]
                + tmp[yp3 + x][1])
                * (1.0 / 64.0);

            let cz = (tmp[ym3 + x][2]
                + 6.0 * tmp[ym2 + x][2]
                + 15.0 * tmp[ym1 + x][2]
                + 20.0 * tmp[y0 + x][2]
                + 15.0 * tmp[yp1 + x][2]
                + 6.0 * tmp[yp2 + x][2]
                + tmp[yp3 + x][2])
                * (1.0 / 64.0);

            data[y0 + x] = [yy, cx, cz];
        }
    }
}
