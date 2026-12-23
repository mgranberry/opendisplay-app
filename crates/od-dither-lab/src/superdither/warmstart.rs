//! A1 — Dynamic 4-tetrahedron R–G MBVT decomposition (with general simplex
//! fallback), soft harmonic candidate subsetting (`u8` / `u16` candidate
//! bitmask), and edge-modulated deterministic blue-noise warm-start.

use crate::blue_noise::blue_noise_rank;
use crate::superdither::palette::{dist_sq3, invert_3x3, SuperditherPalette};

#[derive(Clone, Copy, Debug)]
struct Tet {
    /// Active ink indices sorted by ascending measured `L*`.
    verts: [usize; 4],
    origin: [f32; 3],
    inv_mat: [[f32; 3]; 3],
    score: f32,
}

/// MBVT / general simplex decomposition in S-CIELAB linear opponent space.
pub(crate) struct MbvtDecomposition {
    tets: Vec<Tet>,
}

impl MbvtDecomposition {
    pub(crate) fn build(palette: &SuperditherPalette) -> Self {
        let k = palette.len();
        if palette.is_grayscale || k < 4 {
            return Self { tets: Vec::new() };
        }
        // Dynamic 4-tetrahedron R-G MBVT decomposition for 6-ink Spectra 6.
        if k == 6 {
            if let Some(tets) = build_spectra6_rg_mbvt(palette) {
                return Self { tets };
            }
        }
        // General minimum-brightness-variance simplex fallback (BWRY, ACeP, etc.).
        let mut tets = Vec::new();
        for a in 0..k {
            for b in (a + 1)..k {
                for c in (b + 1)..k {
                    for d in (c + 1)..k {
                        if let Some(tet) = make_tet(palette, [a, b, c, d]) {
                            tets.push(tet);
                        }
                    }
                }
            }
        }
        tets.sort_by(|x, y| x.score.total_cmp(&y.score));
        Self { tets }
    }

    fn project(
        &self,
        target_opp: [f32; 3],
        palette: &SuperditherPalette,
    ) -> ([usize; 4], [f32; 4], usize) {
        let k = palette.len();
        if k <= 1 {
            return ([0, 0, 0, 0], [1.0, 0.0, 0.0, 0.0], 1);
        }
        if palette.is_grayscale || k == 2 {
            return project_grayscale(target_opp[0], palette);
        }

        for tet in &self.tets {
            let d = sub3(target_opp, tet.origin);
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

        project_boundary(target_opp, palette)
    }
}

/// Output of A1 warm-start: initial active ink indices + per-pixel candidate
/// ink bitmasks (`u16`, lower 8 bits for `K <= 8`).
pub(crate) struct WarmStartOutput {
    pub(crate) halftone: Vec<u8>,
    pub(crate) cand_mask: Vec<u16>,
}

/// Run A1: soft harmonic MBVT projection + edge-modulated blue-noise warm-start.
pub(crate) fn run_warm_start(
    width: usize,
    height: usize,
    target_opp: &[[f32; 3]],
    target_lab: &[[f32; 3]],
    palette: &SuperditherPalette,
    edge_weight: f32,
) -> WarmStartOutput {
    let n = width * height;
    let mbvt = MbvtDecomposition::build(palette);
    let l_hp = compute_luma_highpass(width, height, target_lab);
    let alpha_hp = 0.20 + 0.35 * edge_weight.clamp(0.0, 2.0);
    let k = palette.len();
    let w_idx = palette.white_idx;
    let k_idx = palette.black_idx;
    let y_k = palette.opp[k_idx][0];
    let y_w = palette.opp[w_idx][0];
    let wk_span = (y_w - y_k).max(1e-5);

    let mut halftone = vec![0u8; n];
    let mut cand_mask = vec![0u16; n];

    for y in 0..height {
        let row = y * width;
        for x in 0..width {
            let idx = row + x;
            let opp = target_opp[idx];
            let lab = target_lab[idx];
            let chroma = (lab[1] * lab[1] + lab[2] * lab[2]).sqrt();

            let (verts, weights, count) = mbvt.project(opp, palette);

            // Build candidate bitmask + blended ink weights (sorted by measured L*).
            let mut ink_w = [0.0f32; 16];
            let mut mask = 0u16;
            for i in 0..count {
                let ink = verts[i];
                ink_w[ink] += weights[i];
                mask |= 1u16 << ink;
            }

            // Soft harmonic candidate subsetting:
            // - Blend toward {W, K} for low-chroma pixels (C* < 8).
            // - Include {W, K} in the DBS candidate bitmask when C* < 25.
            if !palette.is_grayscale && k >= 4 {
                if chroma < 25.0 {
                    mask |= (1u16 << w_idx) | (1u16 << k_idx);
                }
                if chroma < 8.0 {
                    let blend = 1.0 - chroma / 8.0;
                    let t_w = ((opp[0] - y_k) / wk_span).clamp(0.0, 1.0);
                    for wi in ink_w.iter_mut().take(k) {
                        *wi *= 1.0 - blend;
                    }
                    ink_w[w_idx] += blend * t_w;
                    ink_w[k_idx] += blend * (1.0 - t_w);
                }
            } else if palette.is_grayscale && k > 2 {
                // Allow neighboring luminance levels in Gray4/Gray16.
                let mut expanded = mask;
                for pos in 0..k {
                    let ink = palette.luma_order[pos];
                    if (mask & (1u16 << ink)) != 0 {
                        if pos > 0 {
                            expanded |= 1u16 << palette.luma_order[pos - 1];
                        }
                        if pos + 1 < k {
                            expanded |= 1u16 << palette.luma_order[pos + 1];
                        }
                    }
                }
                mask = expanded;
            }

            // Edge-modulated deterministic blue-noise thresholding over L*-sorted inks.
            let bn = blue_noise_rank(x, y);
            let thresh = (bn - alpha_hp * l_hp[idx]).clamp(0.001, 0.999);
            let mut acc = 0.0f32;
            let mut chosen = palette.luma_order[k - 1];
            for &ink in &palette.luma_order {
                let w = ink_w[ink];
                if w > 0.0 {
                    acc += w;
                    chosen = ink;
                    if thresh < acc {
                        break;
                    }
                }
            }

            halftone[idx] = chosen as u8;
            cand_mask[idx] = mask | (1u16 << chosen);
        }
    }

    WarmStartOutput {
        halftone,
        cand_mask,
    }
}

/// Build the 4-tetrahedron R-G MBVT partition for a 6-ink Spectra 6 palette.
/// Partitioning the `{W, K, R, Y, G, B}` octahedron around the mid-luminance
/// opposite-hue diagonal (`R-G`) guarantees `W` and `K` never co-occur in the
/// same tetrahedron, minimizing brightness variance across the entire gamut.
fn build_spectra6_rg_mbvt(palette: &SuperditherPalette) -> Option<Vec<Tet>> {
    let w = palette.white_idx;
    let k = palette.black_idx;
    let mut chrom = Vec::with_capacity(4);
    for i in 0..6 {
        if i != w && i != k {
            chrom.push(i);
        }
    }
    if chrom.len() != 4 {
        return None;
    }

    // Sort the 4 chromatic inks cyclically by CIE hue angle atan2(b*, a*).
    chrom.sort_by(|&a, &b| {
        let ha = palette.lab[a][2].atan2(palette.lab[a][1]);
        let hb = palette.lab[b][2].atan2(palette.lab[b][1]);
        ha.total_cmp(&hb)
    });

    // Opposite chromatic pairs on the hue wheel: (c0, c2) and (c1, c3).
    // Choose the diagonal with smaller |L*_a - L*_b| (R-G on Spectra 6).
    let d02 = (palette.lab[chrom[0]][0] - palette.lab[chrom[2]][0]).abs();
    let d13 = (palette.lab[chrom[1]][0] - palette.lab[chrom[3]][0]).abs();
    let (diag_a, diag_b, side_1, side_2) = if d02 <= d13 {
        (chrom[0], chrom[2], chrom[1], chrom[3])
    } else {
        (chrom[1], chrom[3], chrom[0], chrom[2])
    };

    let quads = [
        [diag_a, diag_b, side_1, w],
        [diag_a, diag_b, side_2, w],
        [diag_a, diag_b, side_1, k],
        [diag_a, diag_b, side_2, k],
    ];
    let mut tets = Vec::with_capacity(4);
    for q in quads {
        tets.push(make_tet(palette, q)?);
    }
    tets.sort_by(|x, y| x.score.total_cmp(&y.score));
    Some(tets)
}

fn make_tet(palette: &SuperditherPalette, mut verts: [usize; 4]) -> Option<Tet> {
    verts.sort_by(|&a, &b| palette.lab[a][0].total_cmp(&palette.lab[b][0]));
    let p0 = palette.opp[verts[0]];
    let e1 = sub3(palette.opp[verts[1]], p0);
    let e2 = sub3(palette.opp[verts[2]], p0);
    let e3 = sub3(palette.opp[verts[3]], p0);
    // Matrix with columns [e1, e2, e3] -> rows are [e1[r], e2[r], e3[r]].
    let inv_mat = invert_3x3([
        [e1[0], e2[0], e3[0]],
        [e1[1], e2[1], e3[1]],
        [e1[2], e2[2], e3[2]],
    ])?;
    let ls = verts.map(|v| palette.lab[v][0]);
    let mean_l = 0.25 * (ls[0] + ls[1] + ls[2] + ls[3]);
    let var_l = 0.25 * ls.iter().map(|&l| (l - mean_l).powi(2)).sum::<f32>();
    Some(Tet {
        verts,
        origin: p0,
        inv_mat,
        score: var_l,
    })
}

fn project_grayscale(y: f32, palette: &SuperditherPalette) -> ([usize; 4], [f32; 4], usize) {
    let order = &palette.luma_order;
    if y <= palette.opp[order[0]][0] {
        return ([order[0], 0, 0, 0], [1.0, 0.0, 0.0, 0.0], 1);
    }
    for pair in order.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let (ya, yb) = (palette.opp[a][0], palette.opp[b][0]);
        if y <= yb && (yb - ya) > 1e-6 {
            let wb = ((y - ya) / (yb - ya)).clamp(0.0, 1.0);
            return ([a, b, 0, 0], [1.0 - wb, wb, 0.0, 0.0], 2);
        }
    }
    ([*order.last().unwrap(), 0, 0, 0], [1.0, 0.0, 0.0, 0.0], 1)
}

fn project_boundary(
    target: [f32; 3],
    palette: &SuperditherPalette,
) -> ([usize; 4], [f32; 4], usize) {
    let k = palette.len();
    let nearest = palette.nearest_ink_opp(target);
    let mut best_dist = dist_sq3(target, palette.opp[nearest]);
    let mut best_verts = [nearest, 0, 0, 0];
    let mut best_w = [1.0f32, 0.0, 0.0, 0.0];
    let mut best_count = 1usize;

    for a in 0..k {
        for b in (a + 1)..k {
            let pa = palette.opp[a];
            let pb = palette.opp[b];
            let ab = sub3(pb, pa);
            let denom = dot3(ab, ab);
            if denom < 1e-7 {
                continue;
            }
            let t = (dot3(sub3(target, pa), ab) / denom).clamp(0.0, 1.0);
            let proj = [pa[0] + t * ab[0], pa[1] + t * ab[1], pa[2] + t * ab[2]];
            let d = dist_sq3(target, proj);
            if d + 1e-6 < best_dist {
                best_dist = d;
                if palette.lab[a][0] <= palette.lab[b][0] {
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

    if k == 3 {
        if let Some((w, proj)) =
            project_triangle(target, palette.opp[0], palette.opp[1], palette.opp[2])
        {
            let d = dist_sq3(target, proj);
            if d + 1e-6 < best_dist {
                let mut pairs = [(0, w[0]), (1, w[1]), (2, w[2])];
                pairs.sort_by(|a, b| palette.lab[a.0][0].total_cmp(&palette.lab[b.0][0]));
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
    let (ab, ac, ap) = (sub3(b, a), sub3(c, a), sub3(p, a));
    let (d00, d01, d11) = (dot3(ab, ab), dot3(ab, ac), dot3(ac, ac));
    let (d20, d21) = (dot3(ap, ab), dot3(ap, ac));
    let denom = d00 * d11 - d01 * d01;
    if denom.abs() < 1e-7 {
        return None;
    }
    let v = (d11 * d20 - d01 * d21) / denom;
    let w = (d00 * d21 - d01 * d20) / denom;
    let u = 1.0 - v - w;
    (u >= 0.0 && v >= 0.0 && w >= 0.0).then_some((
        [u, v, w],
        [
            u * a[0] + v * b[0] + w * c[0],
            u * a[1] + v * b[1] + w * c[1],
            u * a[2] + v * b[2] + w * c[2],
        ],
    ))
}

/// Fast separable `[1, 2, 1]/4` high-pass of normalized `L* / 100`.
fn compute_luma_highpass(width: usize, height: usize, lab: &[[f32; 3]]) -> Vec<f32> {
    let n = width * height;
    let mut tmp = vec![0.0f32; n];
    for y in 0..height {
        let row = y * width;
        for x in 0..width {
            let xl = x.saturating_sub(1);
            let xr = (x + 1).min(width - 1);
            tmp[row + x] = (lab[row + xl][0] + 2.0 * lab[row + x][0] + lab[row + xr][0]) * 0.0025;
        }
    }
    let mut hp = vec![0.0f32; n];
    for y in 0..height {
        let row = y * width;
        let yu = y.saturating_sub(1) * width;
        let yd = (y + 1).min(height - 1) * width;
        for x in 0..width {
            let blurred = 0.25 * (tmp[yu + x] + 2.0 * tmp[row + x] + tmp[yd + x]);
            hp[row + x] = lab[row + x][0] * 0.01 - blurred;
        }
    }
    hp
}

#[inline]
fn sub3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
