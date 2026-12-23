//! A6 — Screened-Poisson outer joint tone/gamut update and analytical convex
//! hull projection onto the measured linear-XYZ panel gamut `G_panel`.

use crate::superdither::a4_kernels::A4Kernels;
use crate::superdither::palette::{
    dist_sq3, evaluate_forward_model_5site, invert_3x3, mat3_mul_vec, SuperditherPalette, M_OPP,
};

/// Outward-oriented triangular face of the linear-XYZ convex hull `G_panel`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HullFace {
    a: [f32; 3],
    b: [f32; 3],
    c: [f32; 3],
    normal: [f32; 3],
    d: f32,
}

/// Measured linear-XYZ convex hull `G_panel` of a display palette.
#[derive(Clone, Debug)]
pub(crate) enum PanelGamutHull {
    /// Single ink fallback.
    Point([f32; 3]),
    /// 1-D neutral segment `[X_K, X_W]` for Mono / Gray4 / Gray16.
    Segment { a: [f32; 3], b: [f32; 3] },
    /// 2-D triangle for 3-ink palettes (e.g. BWR).
    Triangle {
        a: [f32; 3],
        b: [f32; 3],
        c: [f32; 3],
    },
    /// 3-D convex polyhedron (8 triangular faces on 6-ink Spectra 6, 4 on BWRY).
    Polyhedron(Vec<HullFace>),
}

impl PanelGamutHull {
    /// Construct the exact measured linear-XYZ convex hull from `palette.xyz_norm`.
    pub(crate) fn from_palette(palette: &SuperditherPalette) -> Self {
        let verts = &palette.xyz_norm;
        let k = verts.len();
        if k <= 1 {
            return Self::Point(verts.first().copied().unwrap_or([0.0; 3]));
        }
        if palette.is_grayscale || k == 2 {
            return Self::Segment {
                a: verts[palette.black_idx],
                b: verts[palette.white_idx],
            };
        }
        if k == 3 {
            return Self::Triangle {
                a: verts[0],
                b: verts[1],
                c: verts[2],
            };
        }

        // General exact 3-D convex hull face extraction for small K (4..=16).
        let inv_k = 1.0 / k as f32;
        let mut centroid = [0.0f32; 3];
        for &v in verts {
            centroid[0] += v[0] * inv_k;
            centroid[1] += v[1] * inv_k;
            centroid[2] += v[2] * inv_k;
        }

        let mut faces = Vec::new();
        for i in 0..k {
            for j in (i + 1)..k {
                for l in (j + 1)..k {
                    let va = verts[i];
                    let vb = verts[j];
                    let vc = verts[l];
                    let mut n = cross3(sub3(vb, va), sub3(vc, va));
                    let len = dot3(n, n).sqrt();
                    if len < 1e-7 {
                        continue;
                    }
                    n = [n[0] / len, n[1] / len, n[2] / len];
                    if dot3(sub3(va, centroid), n) < 0.0 {
                        n = [-n[0], -n[1], -n[2]];
                    }
                    let d = dot3(n, va);
                    let mut all_inside = true;
                    for (m, &vm) in verts.iter().enumerate() {
                        if m != i && m != j && m != l && dot3(n, vm) > d + 1e-5 {
                            all_inside = false;
                            break;
                        }
                    }
                    if all_inside {
                        faces.push(HullFace {
                            a: va,
                            b: vb,
                            c: vc,
                            normal: n,
                            d,
                        });
                    }
                }
            }
        }

        if faces.is_empty() {
            Self::Segment {
                a: verts[palette.black_idx],
                b: verts[palette.white_idx],
            }
        } else {
            Self::Polyhedron(faces)
        }
    }

    /// Number of triangular hull faces (8 for Spectra 6, 4 for BWRY).
    #[cfg(test)]
    pub(crate) fn face_count(&self) -> usize {
        match self {
            Self::Polyhedron(faces) => faces.len(),
            Self::Triangle { .. } => 1,
            _ => 0,
        }
    }

    /// Test whether `p` lies inside (or within `tol` of) `G_panel`.
    #[cfg(test)]
    pub(crate) fn contains(&self, p: [f32; 3], tol: f32) -> bool {
        match self {
            Self::Point(a) => dist_sq3(p, *a) <= tol * tol,
            Self::Segment { a, b } => {
                let proj = closest_point_on_segment(p, *a, *b);
                dist_sq3(p, proj) <= tol * tol
            }
            Self::Triangle { a, b, c } => {
                let proj = closest_point_on_triangle(p, *a, *b, *c);
                dist_sq3(p, proj) <= tol * tol
            }
            Self::Polyhedron(faces) => faces.iter().all(|f| dot3(f.normal, p) <= f.d + tol),
        }
    }

    /// Analytically project `p` onto the linear-XYZ convex hull `G_panel` using
    /// perceptually weighted opponent distance (`[Y, 4.3*(X-Y), 1.7*(Z-Y)]`) so
    /// out-of-gamut warm skin tones preserve Red–Green hue/chroma instead of
    /// collapsing along unweighted XYZ into desaturated cyan/green targets.
    #[inline]
    pub(crate) fn project(&self, p: [f32; 3]) -> [f32; 3] {
        match self {
            Self::Point(a) => *a,
            Self::Segment { a, b } => closest_point_on_segment(p, *a, *b),
            Self::Triangle { a, b, c } => closest_point_on_triangle_perceptual(p, *a, *b, *c).0,
            Self::Polyhedron(faces) => {
                if faces.iter().all(|f| dot3(f.normal, p) <= f.d + 1e-6) {
                    return p;
                }
                let mut best = p;
                let mut best_d2 = f32::INFINITY;
                for f in faces {
                    let (q, d2) = closest_point_on_triangle_perceptual(p, f.a, f.b, f.c);
                    if d2 < best_d2 {
                        best_d2 = d2;
                        best = q;
                    }
                }
                best
            }
        }
    }
}

/// Run the A6 Outer Joint Tone/Gamut Update after Pass 1:
/// 1. Compute perceived halftone `X_h_bar = M_opp^{-1} * (p * f(h))`.
/// 2. Solve 3 damped Jacobi iterations of the strictly diagonally dominant
///    5-point screened-Poisson system coupling `X_h_bar`, `X_pref`, and local
///    micro-contrast target Laplacian `div(kappa * grad(X_pref))` with
///    `kappa in [1.0, 1.3]` tapering to `1.0` in smooth low-gradient regions.
/// 3. Analytically project `X_t'` onto `G_panel` and return updated
///    `(xyz_t_prime, opp_t_prime)`.
pub(crate) fn run_screened_poisson_update(
    width: usize,
    height: usize,
    halftone: &[u8],
    x_pref: &[[f32; 3]],
    palette: &SuperditherPalette,
    kernels: &A4Kernels,
    hull: &PanelGamutHull,
) -> (Vec<[f32; 3]>, Vec<[f32; 3]>) {
    let n = width * height;
    let inv_m_opp = invert_3x3(M_OPP).expect("M_OPP is invertible");

    // 1. Perceived halftone X_h_bar = M_opp^{-1} * (p * f(h)).
    let rendered_opp = evaluate_forward_model_5site(width, height, halftone, palette);
    let filtered_opp = kernels.filter_opp_psf(width, height, &rendered_opp);
    let mut x_h_bar = Vec::with_capacity(n);
    for &o in &filtered_opp {
        x_h_bar.push(mat3_mul_vec(inv_m_opp, o));
    }

    // 2. Local micro-contrast boost kappa in [1.0, 1.3], tapering to 1.0 in smooth
    //    regions AND smoothly rolled off near highlights (Y -> 1) and deep shadows
    //    (Y -> 0) so bright highlights never overshoot and clip flat.
    let mut kappa = vec![1.0f32; n];
    let tau_sq = 0.06f32 * 0.06f32;
    for y in 0..height {
        let yu = y.saturating_sub(1) * width;
        let yc = y * width;
        let yd = (y + 1).min(height - 1) * width;
        for x in 0..width {
            let xl = x.saturating_sub(1);
            let xr = (x + 1).min(width - 1);
            let gx = 0.5 * (x_pref[yc + xr][1] - x_pref[yc + xl][1]);
            let gy = 0.5 * (x_pref[yd + x][1] - x_pref[yu + x][1]);
            let g2 = gx * gx + gy * gy;
            let lum = x_pref[yc + x][1].clamp(0.0, 1.0);
            let hl_damp = (4.0 * lum * (1.0 - lum)).clamp(0.0, 1.0);
            kappa[yc + x] = 1.0 + 0.30 * hl_damp * (g2 / (g2 + tau_sq));
        }
    }

    // 3. Assemble RHS and run 3 damped Jacobi iterations of the 5-point screened-Poisson system.
    let alpha_h = 0.12f32;
    let alpha_p = 0.88f32;
    let alpha_s = 0.08f32;
    let omega = 0.75f32;

    let mut rhs = vec![[0.0f32; 3]; n];
    for y in 0..height {
        let row = y * width;
        for x in 0..width {
            let idx = row + x;
            let xp = x_pref[idx];
            let xh = x_h_bar[idx];
            let km = kappa[idx];
            let mut div_k_grad = [0.0f32; 3];
            for (cond, nb) in [
                (x > 0, idx.saturating_sub(1)),
                (x + 1 < width, (idx + 1).min(n - 1)),
                (y > 0, idx.saturating_sub(width)),
                (y + 1 < height, (idx + width).min(n - 1)),
            ] {
                if cond {
                    let k_avg = 0.5 * (km + kappa[nb]);
                    let xn = x_pref[nb];
                    div_k_grad[0] += k_avg * (xp[0] - xn[0]);
                    div_k_grad[1] += k_avg * (xp[1] - xn[1]);
                    div_k_grad[2] += k_avg * (xp[2] - xn[2]);
                }
            }
            rhs[idx] = [
                alpha_h * xh[0] + alpha_p * xp[0] + alpha_s * div_k_grad[0],
                alpha_h * xh[1] + alpha_p * xp[1] + alpha_s * div_k_grad[1],
                alpha_h * xh[2] + alpha_p * xp[2] + alpha_s * div_k_grad[2],
            ];
        }
    }

    let mut curr = x_pref.to_vec();
    let mut next = vec![[0.0f32; 3]; n];
    for _iter in 0..3 {
        for y in 0..height {
            let row = y * width;
            for x in 0..width {
                let idx = row + x;
                let mut deg = 0.0f32;
                let mut nb_sum = [0.0f32; 3];
                for (cond, nb) in [
                    (x > 0, idx.saturating_sub(1)),
                    (x + 1 < width, (idx + 1).min(n - 1)),
                    (y > 0, idx.saturating_sub(width)),
                    (y + 1 < height, (idx + width).min(n - 1)),
                ] {
                    if cond {
                        deg += 1.0;
                        let c = curr[nb];
                        nb_sum[0] += c[0];
                        nb_sum[1] += c[1];
                        nb_sum[2] += c[2];
                    }
                }
                let inv_diag = 1.0 / (alpha_h + alpha_p + alpha_s * deg);
                let cur = curr[idx];
                let r = rhs[idx];
                next[idx] = [
                    (1.0 - omega) * cur[0] + omega * (r[0] + alpha_s * nb_sum[0]) * inv_diag,
                    (1.0 - omega) * cur[1] + omega * (r[1] + alpha_s * nb_sum[1]) * inv_diag,
                    (1.0 - omega) * cur[2] + omega * (r[2] + alpha_s * nb_sum[2]) * inv_diag,
                ];
            }
        }
        std::mem::swap(&mut curr, &mut next);
    }

    // 4. Damp per-pixel displacement from the gamut-projected target so highlights
    //    never blow out, then analytically project X_t' onto G_panel and convert to
    //    opponent coordinates.
    const MAX_POISSON_STEP: f32 = 0.06;
    let mut opp_out = Vec::with_capacity(n);
    for (idx, slot) in curr.iter_mut().enumerate() {
        let base = hull.project(x_pref[idx]);
        let clamped = [
            base[0] + (slot[0] - base[0]).clamp(-MAX_POISSON_STEP, MAX_POISSON_STEP),
            base[1] + (slot[1] - base[1]).clamp(-MAX_POISSON_STEP, MAX_POISSON_STEP),
            base[2] + (slot[2] - base[2]).clamp(-MAX_POISSON_STEP, MAX_POISSON_STEP),
        ];
        let proj = hull.project(clamped);
        *slot = proj;
        opp_out.push(mat3_mul_vec(M_OPP, proj));
    }
    (curr, opp_out)
}

#[inline]
fn closest_point_on_segment(p: [f32; 3], a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    let dy = b[1] - a[1];
    if dy.abs() > 1e-6 {
        let t = ((p[1] - a[1]) / dy).clamp(0.0, 1.0);
        return [
            a[0] + t * (b[0] - a[0]),
            a[1] + t * dy,
            a[2] + t * (b[2] - a[2]),
        ];
    }
    let ab = sub3(b, a);
    let denom = dot3(ab, ab);
    if denom < 1e-10 {
        return a;
    }
    let t = (dot3(sub3(p, a), ab) / denom).clamp(0.0, 1.0);
    [a[0] + t * ab[0], a[1] + t * ab[1], a[2] + t * ab[2]]
}

/// Map normalized XYZ to perceptually weighted opponent coordinates
/// `[Y, 4.3*(X-Y), 1.7*(Z-Y)]` and its exact inverse, so Voronoi closest-point
/// projection onto `G_panel` preserves Red–Green and Blue–Yellow chroma.
#[inline]
fn xyz_to_perceptual_opp(p: [f32; 3]) -> [f32; 3] {
    [p[1], 4.3 * (p[0] - p[1]), 1.7 * (p[2] - p[1])]
}

#[inline]
fn perceptual_opp_to_xyz(s: [f32; 3]) -> [f32; 3] {
    let y = s[0];
    let x = y + s[1] / 4.3;
    let z = y + s[2] / 1.7;
    [x, y, z]
}

/// Closest point on triangle `(a, b, c)` in perceptually weighted opponent space,
/// returning `(closest_xyz_on_triangle, squared_perceptual_distance)`.
#[inline]
fn closest_point_on_triangle_perceptual(
    p: [f32; 3],
    a: [f32; 3],
    b: [f32; 3],
    c: [f32; 3],
) -> ([f32; 3], f32) {
    let ps = xyz_to_perceptual_opp(p);
    let as_ = xyz_to_perceptual_opp(a);
    let bs = xyz_to_perceptual_opp(b);
    let cs = xyz_to_perceptual_opp(c);
    let qs = closest_point_on_triangle(ps, as_, bs, cs);
    (perceptual_opp_to_xyz(qs), dist_sq3(ps, qs))
}

/// Exact analytical Voronoi-region closest point on triangle `(a, b, c)`
/// (Ericson, *Real-Time Collision Detection*, §5.1.5).
#[inline]
fn closest_point_on_triangle(p: [f32; 3], a: [f32; 3], b: [f32; 3], c: [f32; 3]) -> [f32; 3] {
    let ab = sub3(b, a);
    let ac = sub3(c, a);
    let ap = sub3(p, a);
    let d1 = dot3(ab, ap);
    let d2 = dot3(ac, ap);
    if d1 <= 0.0 && d2 <= 0.0 {
        return a;
    }

    let bp = sub3(p, b);
    let d3 = dot3(ab, bp);
    let d4 = dot3(ac, bp);
    if d3 >= 0.0 && d4 <= d3 {
        return b;
    }

    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        let v = d1 / (d1 - d3).max(1e-12);
        return [a[0] + v * ab[0], a[1] + v * ab[1], a[2] + v * ab[2]];
    }

    let cp = sub3(p, c);
    let d5 = dot3(ab, cp);
    let d6 = dot3(ac, cp);
    if d6 >= 0.0 && d5 <= d6 {
        return c;
    }

    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        let w = d2 / (d2 - d6).max(1e-12);
        return [a[0] + w * ac[0], a[1] + w * ac[1], a[2] + w * ac[2]];
    }

    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
        let w = (d4 - d3) / ((d4 - d3) + (d5 - d6)).max(1e-12);
        return [
            b[0] + w * (c[0] - b[0]),
            b[1] + w * (c[1] - b[1]),
            b[2] + w * (c[2] - b[2]),
        ];
    }

    let denom = 1.0 / (va + vb + vc).max(1e-12);
    let v = vb * denom;
    let w = vc * denom;
    [
        a[0] + ab[0] * v + ac[0] * w,
        a[1] + ab[1] * v + ac[1] * w,
        a[2] + ab[2] * v + ac[2] * w,
    ]
}

#[inline]
fn sub3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
fn cross3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
