//! Minimum-brightness-variance gamut simplex projection + O(1) 64×64 blue-noise
//! rank thresholding.

use crate::blue_noise::blue_noise_rank;
use crate::color::{ycc_dist_sq, PaletteModel};

#[derive(Clone, Copy, Debug)]
struct Tetrahedron {
    /// Active ink indices sorted by ascending luminance.
    verts: [usize; 4],
    origin: [f32; 3],
    inv_mat: [[f32; 3]; 3],
    /// Lower is better (brightness variance + complementary-ink penalty).
    score: f32,
}

/// Precomputed gamut simplex decomposition for a [`PaletteModel`].
pub(crate) struct GamutSimplices {
    tets: Vec<Tetrahedron>,
}

impl GamutSimplices {
    pub(crate) fn build(palette: &PaletteModel) -> Self {
        let k = palette.len();
        if palette.is_grayscale || k < 4 {
            return Self { tets: Vec::new() };
        }
        let mut tets = Vec::new();
        for a in 0..k {
            for b in (a + 1)..k {
                for c in (b + 1)..k {
                    for d in (c + 1)..k {
                        let mut verts = [a, b, c, d];
                        verts.sort_by(|&i, &j| palette.ycc[i][0].total_cmp(&palette.ycc[j][0]));
                        let p0 = palette.ycc[verts[0]];
                        let e1 = sub3(palette.ycc[verts[1]], p0);
                        let e2 = sub3(palette.ycc[verts[2]], p0);
                        let e3 = sub3(palette.ycc[verts[3]], p0);
                        if let Some(inv_mat) = invert_3x3_cols(e1, e2, e3) {
                            let score = tet_score(palette, verts);
                            tets.push(Tetrahedron {
                                verts,
                                origin: p0,
                                inv_mat,
                                score,
                            });
                        }
                    }
                }
            }
        }
        tets.sort_by(|x, y| x.score.total_cmp(&y.score));
        Self { tets }
    }

    /// Project `target` onto the best minimum-brightness-variance simplex.
    /// Returns `(ink_indices_sorted_by_luma, weights_summing_to_1, count)`.
    pub(crate) fn project(
        &self,
        target: [f32; 3],
        palette: &PaletteModel,
    ) -> ([usize; 4], [f32; 4], usize) {
        let k = palette.len();
        if k <= 1 {
            return ([0, 0, 0, 0], [1.0, 0.0, 0.0, 0.0], 1);
        }
        if palette.is_grayscale || k == 2 {
            return project_grayscale(target[0], palette);
        }

        // 1. Check pre-sorted tetrahedra (lowest brightness variance first).
        for tet in &self.tets {
            let d = sub3(target, tet.origin);
            let w1 = dot3(tet.inv_mat[0], d);
            let w2 = dot3(tet.inv_mat[1], d);
            let w3 = dot3(tet.inv_mat[2], d);
            let w0 = 1.0 - w1 - w2 - w3;
            if w0 >= -1e-4 && w1 >= -1e-4 && w2 >= -1e-4 && w3 >= -1e-4 {
                let mut w = [w0.max(0.0), w1.max(0.0), w2.max(0.0), w3.max(0.0)];
                let sum = w[0] + w[1] + w[2] + w[3];
                if sum > 1e-6 {
                    let inv = 1.0 / sum;
                    for wi in &mut w {
                        *wi *= inv;
                    }
                    return (tet.verts, w, 4);
                }
            }
        }

        // 2. Out-of-gamut or 3-ink palette: project onto nearest 1-simplex (edge)
        //    or 2-simplex (triangle) of the palette.
        project_boundary(target, palette)
    }
}

/// Dither a YyCxCz image via minimum-brightness-variance simplex projection +
/// O(1) deterministic 64×64 blue-noise rank thresholding.
pub(crate) fn dither_simplex_blue_noise(
    width: usize,
    height: usize,
    ycc_img: &[[f32; 3]],
    palette: &PaletteModel,
) -> Vec<u8> {
    let simplices = GamutSimplices::build(palette);
    let mut out = Vec::with_capacity(width * height);
    for y in 0..height {
        let row = y * width;
        for x in 0..width {
            let (verts, weights, count) = simplices.project(ycc_img[row + x], palette);
            let t = blue_noise_rank(x, y);
            let mut acc = 0.0f32;
            let mut chosen = verts[count - 1];
            for i in 0..count {
                acc += weights[i];
                if t < acc {
                    chosen = verts[i];
                    break;
                }
            }
            out.push(palette.canonical[chosen]);
        }
    }
    out
}

/// Build an initial per-pixel probability distribution `N * K` on the ink simplex
/// (used to initialize `fisher_rao.rs`).
pub(crate) fn simplex_weight_field(ycc_img: &[[f32; 3]], palette: &PaletteModel) -> Vec<f32> {
    let simplices = GamutSimplices::build(palette);
    let k = palette.len();
    let mut field = vec![0.0f32; ycc_img.len() * k];
    for (i, &c) in ycc_img.iter().enumerate() {
        let (verts, weights, count) = simplices.project(c, palette);
        let base = i * k;
        for j in 0..count {
            field[base + verts[j]] += weights[j];
        }
    }
    field
}

fn project_grayscale(y: f32, palette: &PaletteModel) -> ([usize; 4], [f32; 4], usize) {
    let order = &palette.luma_order;
    let first = order[0];
    if y <= palette.ycc[first][0] {
        return ([first, 0, 0, 0], [1.0, 0.0, 0.0, 0.0], 1);
    }
    for pair in order.windows(2) {
        let a = pair[0];
        let b = pair[1];
        let ya = palette.ycc[a][0];
        let yb = palette.ycc[b][0];
        if y <= yb && (yb - ya) > 1e-6 {
            let wb = ((y - ya) / (yb - ya)).clamp(0.0, 1.0);
            return ([a, b, 0, 0], [1.0 - wb, wb, 0.0, 0.0], 2);
        }
    }
    let last = *order.last().unwrap();
    ([last, 0, 0, 0], [1.0, 0.0, 0.0, 0.0], 1)
}

fn project_boundary(target: [f32; 3], palette: &PaletteModel) -> ([usize; 4], [f32; 4], usize) {
    let k = palette.len();
    let nearest = palette.nearest_ink(target);
    let mut best_dist = ycc_dist_sq(target, palette.ycc[nearest]);
    let mut best_verts = [nearest, 0, 0, 0];
    let mut best_w = [1.0f32, 0.0, 0.0, 0.0];
    let mut best_count = 1usize;

    // Project onto all edges (2-ink mixtures).
    for a in 0..k {
        for b in (a + 1)..k {
            let pa = palette.ycc[a];
            let pb = palette.ycc[b];
            let ab = sub3(pb, pa);
            let denom = dot3(ab, ab);
            if denom < 1e-7 {
                continue;
            }
            let t = (dot3(sub3(target, pa), ab) / denom).clamp(0.0, 1.0);
            let proj = [pa[0] + t * ab[0], pa[1] + t * ab[1], pa[2] + t * ab[2]];
            let d = ycc_dist_sq(target, proj);
            if d + 1e-6 < best_dist {
                best_dist = d;
                if palette.ycc[a][0] <= palette.ycc[b][0] {
                    best_verts = [a, b, 0, 0];
                    best_w = [1.0 - t, t, 0.0, 0.0];
                } else {
                    best_verts = [b, a, 0, 0];
                    best_w = [t, 1.0 - t, 0.0, 0.0];
                }
                best_count = 2;
            }
        }
    }

    // For 3-ink palettes (BWR/BWY), also test the single triangle face.
    if k == 3 {
        if let Some((w, proj)) =
            project_triangle(target, palette.ycc[0], palette.ycc[1], palette.ycc[2])
        {
            let d = ycc_dist_sq(target, proj);
            if d + 1e-6 < best_dist {
                let mut pairs = [(0, w[0]), (1, w[1]), (2, w[2])];
                pairs.sort_by(|a, b| palette.ycc[a.0][0].total_cmp(&palette.ycc[b.0][0]));
                best_verts = [pairs[0].0, pairs[1].0, pairs[2].0, 0];
                best_w = [pairs[0].1, pairs[1].1, pairs[2].1, 0.0];
                best_count = 3;
            }
        }
    }

    (best_verts, best_w, best_count)
}

fn project_triangle(
    p: [f32; 3],
    a: [f32; 3],
    b: [f32; 3],
    c: [f32; 3],
) -> Option<([f32; 3], [f32; 3])> {
    let ab = sub3(b, a);
    let ac = sub3(c, a);
    let ap = sub3(p, a);
    let d00 = dot3(ab, ab);
    let d01 = dot3(ab, ac);
    let d11 = dot3(ac, ac);
    let d20 = dot3(ap, ab);
    let d21 = dot3(ap, ac);
    let denom = d00 * d11 - d01 * d01;
    if denom.abs() < 1e-7 {
        return None;
    }
    let v = (d11 * d20 - d01 * d21) / denom;
    let w = (d00 * d21 - d01 * d20) / denom;
    let u = 1.0 - v - w;
    if u >= 0.0 && v >= 0.0 && w >= 0.0 {
        let proj = [
            u * a[0] + v * b[0] + w * c[0],
            u * a[1] + v * b[1] + w * c[1],
            u * a[2] + v * b[2] + w * c[2],
        ];
        Some(([u, v, w], proj))
    } else {
        None
    }
}

fn tet_score(palette: &PaletteModel, verts: [usize; 4]) -> f32 {
    let ys = [
        palette.ycc[verts[0]][0],
        palette.ycc[verts[1]][0],
        palette.ycc[verts[2]][0],
        palette.ycc[verts[3]][0],
    ];
    let mean_y = 0.25 * (ys[0] + ys[1] + ys[2] + ys[3]);
    let var_y = 0.25 * ys.iter().map(|&y| (y - mean_y).powi(2)).sum::<f32>();

    // Penalize pairing opposite-hue chromatic inks (e.g., red + green) in one tet.
    let mut opp_penalty = 0.0f32;
    for i in 0..4 {
        let ci = palette.ycc[verts[i]];
        let mi = (ci[1] * ci[1] + ci[2] * ci[2]).sqrt();
        if mi < 0.08 {
            continue;
        }
        for j in (i + 1)..4 {
            let cj = palette.ycc[verts[j]];
            let mj = (cj[1] * cj[1] + cj[2] * cj[2]).sqrt();
            if mj < 0.08 {
                continue;
            }
            let cos_angle = (ci[1] * cj[1] + ci[2] * cj[2]) / (mi * mj);
            if cos_angle < -0.35 {
                opp_penalty += (-cos_angle) * 0.25;
            }
        }
    }
    var_y + opp_penalty
}

#[inline]
fn sub3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn invert_3x3_cols(c0: [f32; 3], c1: [f32; 3], c2: [f32; 3]) -> Option<[[f32; 3]; 3]> {
    let r0 = [
        c1[1] * c2[2] - c1[2] * c2[1],
        c1[2] * c2[0] - c1[0] * c2[2],
        c1[0] * c2[1] - c1[1] * c2[0],
    ];
    let det = dot3(c0, r0);
    if det.abs() < 1e-6 {
        return None;
    }
    let inv_det = 1.0 / det;
    let r1 = [
        c2[1] * c0[2] - c2[2] * c0[1],
        c2[2] * c0[0] - c2[0] * c0[2],
        c2[0] * c0[1] - c2[1] * c0[0],
    ];
    let r2 = [
        c0[1] * c1[2] - c0[2] * c1[1],
        c0[2] * c1[0] - c0[0] * c1[2],
        c0[0] * c1[1] - c0[1] * c1[0],
    ];
    Some([
        [r0[0] * inv_det, r0[1] * inv_det, r0[2] * inv_det],
        [r1[0] * inv_det, r1[1] * inv_det, r1[2] * inv_det],
        [r2[0] * inv_det, r2[1] * inv_det, r2[2] * inv_det],
    ])
}
