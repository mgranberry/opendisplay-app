//! Structure-tensor edge-aligned error diffusion constrained to the local gamut
//! simplex.

use std::f32::consts::FRAC_1_SQRT_2;

use crate::color::{ycc_dist_sq, PaletteModel};
use crate::simplex::GamutSimplices;

/// Local edge tangent and coherence derived from the smoothed 2-D structure tensor.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct StructurePixel {
    pub(crate) tx: f32,
    pub(crate) ty: f32,
    pub(crate) coherence: f32,
}

/// Compute 2-D Sobel gradients and a 3-tap smoothed structure tensor `(Jxx, Jxy, Jyy)`
/// on the luminance channel `ycc_img[i][0]`.
pub(crate) fn compute_structure_field(
    width: usize,
    height: usize,
    ycc_img: &[[f32; 3]],
) -> Vec<StructurePixel> {
    let n = width * height;
    if width < 2 || height < 2 {
        return vec![StructurePixel::default(); n];
    }

    let mut jxx = vec![0.0f32; n];
    let mut jxy = vec![0.0f32; n];
    let mut jyy = vec![0.0f32; n];

    for y in 0..height {
        let ym = y.saturating_sub(1) * width;
        let y0 = y * width;
        let yp = (y + 1).min(height - 1) * width;
        for x in 0..width {
            let xm = x.saturating_sub(1);
            let xp = (x + 1).min(width - 1);
            let tl = ycc_img[ym + xm][0];
            let tc = ycc_img[ym + x][0];
            let tr = ycc_img[ym + xp][0];
            let ml = ycc_img[y0 + xm][0];
            let mr = ycc_img[y0 + xp][0];
            let bl = ycc_img[yp + xm][0];
            let bc = ycc_img[yp + x][0];
            let br = ycc_img[yp + xp][0];

            let gx = (tr + 2.0 * mr + br) - (tl + 2.0 * ml + bl);
            let gy = (bl + 2.0 * bc + br) - (tl + 2.0 * tc + tr);
            let idx = y0 + x;
            jxx[idx] = gx * gx;
            jxy[idx] = gx * gy;
            jyy[idx] = gy * gy;
        }
    }

    let mut tmp = vec![0.0f32; n];
    smooth_3tap_separable(&mut jxx, &mut tmp, width, height);
    smooth_3tap_separable(&mut jxy, &mut tmp, width, height);
    smooth_3tap_separable(&mut jyy, &mut tmp, width, height);

    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let xx = jxx[i];
        let xy = jxy[i];
        let yy = jyy[i];
        let trace = xx + yy;
        if trace < 1e-6 {
            out.push(StructurePixel {
                tx: 1.0,
                ty: 0.0,
                coherence: 0.0,
            });
            continue;
        }
        let diff = xx - yy;
        let disc = (diff * diff + 4.0 * xy * xy).sqrt();
        let coherence = (disc / trace).clamp(0.0, 1.0);
        // Principal gradient angle; edge tangent is rotated +90 degrees.
        let theta = 0.5 * (2.0 * xy).atan2(diff);
        let (sin_t, cos_t) = theta.sin_cos();
        out.push(StructurePixel {
            tx: -sin_t,
            ty: cos_t,
            coherence,
        });
    }
    out
}

fn smooth_3tap_separable(data: &mut [f32], tmp: &mut [f32], w: usize, h: usize) {
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let xm = x.saturating_sub(1);
            let xp = (x + 1).min(w - 1);
            tmp[row + x] = 0.25 * data[row + xm] + 0.5 * data[row + x] + 0.25 * data[row + xp];
        }
    }
    for y in 0..h {
        let ym = y.saturating_sub(1) * w;
        let y0 = y * w;
        let yp = (y + 1).min(h - 1) * w;
        for x in 0..w {
            data[y0 + x] = 0.25 * tmp[ym + x] + 0.5 * tmp[y0 + x] + 0.25 * tmp[yp + x];
        }
    }
}

/// Serpentine edge-aligned error diffusion returning active ink indices (`0..palette.len()`).
pub(crate) fn dither_edge_aligned_active(
    width: usize,
    height: usize,
    ycc_img: &[[f32; 3]],
    palette: &PaletteModel,
    edge_weight: f32,
) -> (Vec<usize>, Vec<StructurePixel>) {
    let structure = compute_structure_field(width, height, ycc_img);
    let simplices = GamutSimplices::build(palette);
    let mut buf = ycc_img.to_vec();
    let mut out = vec![0usize; width * height];
    let edge_w = edge_weight.clamp(0.0, 2.0);

    // Base Floyd-Steinberg weights for forward neighbors:
    // 0: (dir, 0), 1: (-dir, 1), 2: (0, 1), 3: (dir, 1)
    const BASE_W: [f32; 4] = [7.0 / 16.0, 3.0 / 16.0, 5.0 / 16.0, 1.0 / 16.0];

    for y in 0..height {
        let left_to_right = (y & 1) == 0;
        let dir: isize = if left_to_right { 1 } else { -1 };
        let df = dir as f32;
        let unit_dirs = [
            (df, 0.0f32),
            (-df * FRAC_1_SQRT_2, FRAC_1_SQRT_2),
            (0.0f32, 1.0f32),
            (df * FRAC_1_SQRT_2, FRAC_1_SQRT_2),
        ];

        for step in 0..width {
            let x = if left_to_right {
                step
            } else {
                width - 1 - step
            };
            let idx = y * width + x;
            let p = buf[idx];

            // Constrain quantization to the local gamut simplex vertices so
            // neutral tones never oscillate between complementary inks.
            let (verts, _weights, count) = simplices.project(p, palette);
            let mut chosen = verts[0];
            let mut best_d = ycc_dist_sq(p, palette.ycc[chosen]);
            for &v in verts.iter().take(count).skip(1) {
                let d = ycc_dist_sq(p, palette.ycc[v]);
                if d < best_d {
                    best_d = d;
                    chosen = v;
                }
            }
            out[idx] = chosen;

            let ink = palette.ycc[chosen];
            let err = [
                (p[0] - ink[0]).clamp(-0.85, 0.85),
                (p[1] - ink[1]).clamp(-0.85, 0.85),
                (p[2] - ink[2]).clamp(-0.85, 0.85),
            ];

            let st = structure[idx];
            let alpha = (edge_w * st.coherence).clamp(0.0, 1.0);
            let mut weights = BASE_W;
            if alpha > 1e-4 {
                let mut sum = 0.0f32;
                for k in 0..4 {
                    let (ux, uy) = unit_dirs[k];
                    let align = (ux * st.tx + uy * st.ty).abs();
                    let steer = 0.15 + 1.7 * align * align;
                    weights[k] = BASE_W[k] * (1.0 - alpha + alpha * steer);
                    sum += weights[k];
                }
                if sum > 1e-6 {
                    let inv = 1.0 / sum;
                    for w in &mut weights {
                        *w *= inv;
                    }
                }
            }

            let offsets = [
                (dir, 0isize),
                (-dir, 1isize),
                (0isize, 1isize),
                (dir, 1isize),
            ];
            for k in 0..4 {
                let nx = x as isize + offsets[k].0;
                let ny = y as isize + offsets[k].1;
                if nx >= 0 && (nx as usize) < width && ny >= 0 && (ny as usize) < height {
                    let nidx = ny as usize * width + nx as usize;
                    let wk = weights[k];
                    buf[nidx][0] += err[0] * wk;
                    buf[nidx][1] += err[1] * wk;
                    buf[nidx][2] += err[2] * wk;
                }
            }
        }
    }

    (out, structure)
}

/// Serpentine edge-aligned error diffusion returning canonical logical ink indices.
pub(crate) fn dither_edge_aligned(
    width: usize,
    height: usize,
    ycc_img: &[[f32; 3]],
    palette: &PaletteModel,
    edge_weight: f32,
) -> Vec<u8> {
    let (active, _structure) =
        dither_edge_aligned_active(width, height, ycc_img, palette, edge_weight);
    active.into_iter().map(|i| palette.canonical[i]).collect()
}
