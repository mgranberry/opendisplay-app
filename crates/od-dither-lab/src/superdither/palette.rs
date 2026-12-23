//! Measured linear XYZ, S-CIELAB opponent color space, analytical Yule-Nielsen
//! pairwise optical dot-gain LUT (A3), and dynamic near-isoluminant metameric
//! pair derivation (A5) for Superdither v1.

use od_photo::DisplayPalette;

use crate::color::{active_ink_count, srgb_u8_to_linear_lut};

/// Maximum inks supported in fixed-size L1-resident LUTs (covers Mono, BWR,
/// BWRY, Gray4, Spectra 6, SevenColor, Gray16).
pub(crate) const MAX_INKS: usize = 16;

/// Pairwise ink-pair opponent lookup table (`MAX_INKS × MAX_INKS × 3`).
pub(crate) type InkPairTable = [[[f32; 3]; MAX_INKS]; MAX_INKS];

/// Target image colors in paper-white-normalized XYZ, S-CIELAB opponent, and CIE L*a*b*.
pub(crate) struct TargetColorFields {
    pub(crate) xyz_norm: Vec<[f32; 3]>,
    pub(crate) opp: Vec<[f32; 3]>,
    pub(crate) lab: Vec<[f32; 3]>,
}
pub(crate) const D65_WHITE: [f32; 3] = [0.950_47, 1.000_00, 1.088_83];

/// White-balanced linear CIE opponent transform `o = M_opp * X_norm`:
/// - `O1 = Y_n` (pure achromatic luminance; white `[1, 1, 1]` maps to `[1, 0, 0]`)
/// - `O2 = X_n - Y_n` (pure Red–Green opponent, zero on the neutral axis)
/// - `O3 = Z_n - Y_n` (pure Blue–Yellow opponent, zero on the neutral axis)
///
/// Keeping `O2 = O3 = 0` on the neutral axis decouples the narrow Sobolev
/// luminance CSF (`p_1`) from the wider Mullen chrominance CSFs (`p_2, p_3`),
/// avoiding high-frequency cross-channel leakage into luminance energy.
pub(crate) const M_OPP: [[f32; 3]; 3] = [[0.0, 1.0, 0.0], [1.0, -1.0, 0.0], [0.0, -1.0, 1.0]];

/// Sharpened CAT16 cone-reflectance matrix (Li et al. 2017).
const M_CAT16: [[f32; 3]; 3] = [
    [0.401_288, 0.650_173, -0.051_461],
    [-0.250_268, 1.204_414, 0.045_854],
    [-0.002_079, 0.048_952, 0.953_127],
];

/// Analytical Yule-Nielsen optical dot-gain exponent `n = 1.25`.
pub(crate) const YULE_NIELSEN_N: f32 = 1.25;

/// 4-connected neighbor dot-gain coupling weight (`alpha_h = alpha_v = 0.25`).
pub(crate) const DOT_GAIN_ALPHA: f32 = 0.25;

/// Measured palette model in paper-white-normalized XYZ, S-CIELAB opponent,
/// CIE L*a*b*, with precomputed Yule-Nielsen dot-gain and metameric pair LUTs.
#[derive(Clone, Debug)]
pub(crate) struct SuperditherPalette {
    pub(crate) canonical: Vec<u8>,
    pub(crate) xyz_norm: Vec<[f32; 3]>,
    pub(crate) paper_white: [f32; 3],
    pub(crate) opp: Vec<[f32; 3]>,
    pub(crate) lab: Vec<[f32; 3]>,
    pub(crate) luma_order: Vec<usize>,
    pub(crate) white_idx: usize,
    pub(crate) black_idx: usize,
    pub(crate) is_grayscale: bool,
    /// Symmetric Yule-Nielsen pairwise excess dot-gain in opponent space:
    /// `d_yn[i][j] = o_yn(i, j) - 0.5 * (o_i + o_j)`, with `d_yn[i][i] = [0; 3]`.
    pub(crate) d_yn: InkPairTable,
    /// Precomputed 50/50 Yule-Nielsen opponent reflectance `o_yn(i, j)` (verified in tests).
    #[cfg(test)]
    pub(crate) o_yn: InkPairTable,
    /// For each unordered pair `(min(i,j), max(i,j))`, near-isoluminant
    /// replacement pairs `(a, b)` for Pass 2+ metameric tunneling (A5).
    pub(crate) metameric_pairs: Vec<Vec<(usize, usize)>>,
}

impl SuperditherPalette {
    pub(crate) fn from_palette(palette: &DisplayPalette) -> Self {
        let lut = srgb_u8_to_linear_lut();
        let scheme = palette.provenance().scheme;
        let preview = palette.canonical_preview_srgb();
        let count = active_ink_count(scheme).min(preview.len()).min(MAX_INKS);

        let mut raw_xyz = Vec::with_capacity(count);
        let mut canonical = Vec::with_capacity(count);
        for (idx, &[r8, g8, b8]) in preview.iter().take(count).enumerate() {
            let r = lut[usize::from(r8)];
            let g = lut[usize::from(g8)];
            let b = lut[usize::from(b8)];
            raw_xyz.push(linear_srgb_to_xyz(r, g, b));
            canonical.push(idx as u8);
        }

        // Paper-white normalization using the brightest measured ink.
        let mut white_idx = 0usize;
        let mut black_idx = 0usize;
        for i in 1..count {
            if raw_xyz[i][1] > raw_xyz[white_idx][1] {
                white_idx = i;
            }
            if raw_xyz[i][1] < raw_xyz[black_idx][1] {
                black_idx = i;
            }
        }
        let paper_w = [
            raw_xyz[white_idx][0].max(1e-4),
            raw_xyz[white_idx][1].max(1e-4),
            raw_xyz[white_idx][2].max(1e-4),
        ];

        let mut xyz_norm = Vec::with_capacity(count);
        let mut opp = Vec::with_capacity(count);
        let mut lab = Vec::with_capacity(count);
        let mut max_chroma = 0.0f32;

        for &xyz in &raw_xyz {
            let xn = [
                xyz[0] / paper_w[0],
                xyz[1] / paper_w[1],
                xyz[2] / paper_w[2],
            ];
            let o = mat3_mul_vec(M_OPP, xn);
            let l = xyz_norm_to_lab(xn);
            let c_star = (l[1] * l[1] + l[2] * l[2]).sqrt();
            max_chroma = max_chroma.max(c_star);
            xyz_norm.push(xn);
            opp.push(o);
            lab.push(l);
        }

        let mut luma_order: Vec<usize> = (0..count).collect();
        luma_order.sort_by(|&a, &b| lab[a][0].total_cmp(&lab[b][0]));
        let is_grayscale = max_chroma < 4.0;

        let (o_yn, d_yn) = build_yule_nielsen_lut(&xyz_norm, &opp);
        let metameric_pairs = if is_grayscale || count < 4 {
            vec![Vec::new(); count * count]
        } else {
            build_metameric_pairs(count, &lab, &o_yn)
        };

        Self {
            canonical,
            xyz_norm,
            paper_white: paper_w,
            opp,
            lab,
            luma_order,
            white_idx,
            black_idx,
            is_grayscale,
            d_yn,
            #[cfg(test)]
            o_yn,
            metameric_pairs,
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.canonical.len()
    }

    #[inline]
    pub(crate) fn nearest_ink_opp(&self, target_opp: [f32; 3]) -> usize {
        let mut best_i = 0usize;
        let mut best_d = f32::INFINITY;
        for (i, &o) in self.opp.iter().enumerate() {
            let d = dist_sq3(target_opp, o);
            if d < best_d {
                best_d = d;
                best_i = i;
            }
        }
        best_i
    }

    #[inline]
    pub(crate) fn metameric_candidates(&self, i: usize, j: usize) -> &[(usize, usize)] {
        let (lo, hi) = if i <= j { (i, j) } else { (j, i) };
        &self.metameric_pairs[lo * self.len() + hi]
    }
}

/// Convert linear sRGB `[0, 1]` to D65 CIE XYZ.
#[inline]
pub(crate) fn linear_srgb_to_xyz(r: f32, g: f32, b: f32) -> [f32; 3] {
    [
        0.412_456_4 * r + 0.357_576_1 * g + 0.180_437_5 * b,
        0.212_672_9 * r + 0.715_152_2 * g + 0.072_205_0 * b,
        0.019_333_9 * r + 0.119_192 * g + 0.950_304_1 * b,
    ]
}

/// Convert RGBA8888 to paper-white-normalized (media-relative D65) XYZ,
/// S-CIELAB opponent, and CIE L*a*b*.
pub(crate) fn rgba_to_superdither_targets(rgba: &[u8]) -> TargetColorFields {
    let lut = srgb_u8_to_linear_lut();
    let n = rgba.len() / 4;
    let mut xyz_norm = Vec::with_capacity(n);
    let mut opp = Vec::with_capacity(n);
    let mut lab = Vec::with_capacity(n);
    let inv_w = [1.0 / D65_WHITE[0], 1.0 / D65_WHITE[1], 1.0 / D65_WHITE[2]];

    for px in rgba.as_chunks::<4>().0 {
        let r = lut[usize::from(px[0])];
        let g = lut[usize::from(px[1])];
        let b = lut[usize::from(px[2])];
        let xyz = linear_srgb_to_xyz(r, g, b);
        let xn = [xyz[0] * inv_w[0], xyz[1] * inv_w[1], xyz[2] * inv_w[2]];
        xyz_norm.push(xn);
        opp.push(mat3_mul_vec(M_OPP, xn));
        lab.push(xyz_norm_to_lab(xn));
    }
    TargetColorFields { xyz_norm, opp, lab }
}

/// Convert paper-white-normalized XYZ (`white = [1, 1, 1]`) to CIE `L*a*b*`.
#[inline]
pub(crate) fn xyz_norm_to_lab(xn: [f32; 3]) -> [f32; 3] {
    let fx = lab_f(xn[0].max(0.0));
    let fy = lab_f(xn[1].max(0.0));
    let fz = lab_f(xn[2].max(0.0));
    [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
}

#[inline]
fn lab_f(t: f32) -> f32 {
    const DELTA: f32 = 6.0 / 29.0;
    const DELTA3: f32 = DELTA * DELTA * DELTA;
    const INV_3D2: f32 = 1.0 / (3.0 * DELTA * DELTA);
    if t > DELTA3 {
        t.cbrt()
    } else {
        t * INV_3D2 + 4.0 / 29.0
    }
}

/// Build symmetric Yule-Nielsen (`n = 1.25`) pairwise dot-gain tables in
/// sharpened CAT16 cone-reflectance space, pre-multiplied by `M_OPP`.
fn build_yule_nielsen_lut(xyz_norm: &[[f32; 3]], opp: &[[f32; 3]]) -> (InkPairTable, InkPairTable) {
    let k = xyz_norm.len();
    let inv_cat16 = invert_3x3(M_CAT16).expect("CAT16 matrix is invertible");
    let opp_from_cat16 = mat3_mul_mat3(M_OPP, inv_cat16);

    let inv_n = 1.0 / YULE_NIELSEN_N;
    let mut cones = [[0.0f32; 3]; MAX_INKS];
    let mut cones_pow = [[0.0f32; 3]; MAX_INKS];
    for i in 0..k {
        let c = mat3_mul_vec(M_CAT16, xyz_norm[i]);
        for ch in 0..3 {
            let clamped = c[ch].max(1e-5);
            cones[i][ch] = clamped;
            cones_pow[i][ch] = clamped.powf(inv_n);
        }
    }

    let mut o_yn = [[[0.0f32; 3]; MAX_INKS]; MAX_INKS];
    let mut d_yn = [[[0.0f32; 3]; MAX_INKS]; MAX_INKS];
    for i in 0..k {
        o_yn[i][i] = opp[i];
        d_yn[i][i] = [0.0; 3];
        for j in (i + 1)..k {
            let mut r_ij = [0.0f32; 3];
            for ch in 0..3 {
                let avg = 0.5 * (cones_pow[i][ch] + cones_pow[j][ch]);
                r_ij[ch] = avg.powf(YULE_NIELSEN_N);
            }
            let o_ij = mat3_mul_vec(opp_from_cat16, r_ij);
            let d_ij = [
                o_ij[0] - 0.5 * (opp[i][0] + opp[j][0]),
                o_ij[1] - 0.5 * (opp[i][1] + opp[j][1]),
                o_ij[2] - 0.5 * (opp[i][2] + opp[j][2]),
            ];
            o_yn[i][j] = o_ij;
            o_yn[j][i] = o_ij;
            d_yn[i][j] = d_ij;
            d_yn[j][i] = d_ij;
        }
    }
    (o_yn, d_yn)
}

/// Evaluate the exact 5-site 4-connected pairwise dot-gain forward model for a
/// full halftone buffer (used both for initialization and unit verification).
pub(crate) fn evaluate_forward_model_5site(
    width: usize,
    height: usize,
    halftone: &[u8],
    palette: &SuperditherPalette,
) -> Vec<[f32; 3]> {
    let n = width * height;
    let mut out = Vec::with_capacity(n);
    for y in 0..height {
        let row = y * width;
        for x in 0..width {
            let c = usize::from(halftone[row + x]);
            let mut o = palette.opp[c];
            for (cond, nb_idx) in [
                (x > 0, row + x.saturating_sub(1)),
                (x + 1 < width, row + (x + 1).min(width - 1)),
                (y > 0, row.saturating_sub(width) + x),
                (y + 1 < height, (y + 1).min(height - 1) * width + x),
            ] {
                if cond {
                    let d = palette.d_yn[c][usize::from(halftone[nb_idx])];
                    o[0] += DOT_GAIN_ALPHA * d[0];
                    o[1] += DOT_GAIN_ALPHA * d[1];
                    o[2] += DOT_GAIN_ALPHA * d[2];
                }
            }
            out.push(o);
        }
    }
    out
}

/// Dynamically derive near-isoluminant metameric replacement pairs for Pass 2+.
fn build_metameric_pairs(
    k: usize,
    lab: &[[f32; 3]],
    o_yn: &[[[f32; 3]; MAX_INKS]; MAX_INKS],
) -> Vec<Vec<(usize, usize)>> {
    let mut pairs = Vec::new();
    for i in 0..k {
        for j in (i + 1)..k {
            pairs.push((i, j));
        }
    }
    let mut table = vec![Vec::new(); k * k];
    for &(i, j) in &pairs {
        let l_ij = 0.5 * (lab[i][0] + lab[j][0]);
        let o_ij = o_yn[i][j];
        let mut cands: Vec<(f32, usize, usize)> = Vec::new();
        for &(a, b) in &pairs {
            if a == i || a == j || b == i || b == j {
                continue;
            }
            let l_ab = 0.5 * (lab[a][0] + lab[b][0]);
            if (l_ij - l_ab).abs() > 22.0 {
                continue;
            }
            let o_ab = o_yn[a][b];
            let dl = (o_ij[0] - o_ab[0]).abs();
            let dc = ((o_ij[1] - o_ab[1]).powi(2) + (o_ij[2] - o_ab[2]).powi(2)).sqrt();
            if dl < 0.22 && dc < 0.32 {
                let score = dl * dl * 2.0 + dc * dc;
                cands.push((score, a, b));
            }
        }
        cands.sort_by(|x, y| x.0.total_cmp(&y.0));
        cands.truncate(3);
        let slot = &mut table[i * k + j];
        for &(_, a, b) in &cands {
            slot.push((a, b));
            slot.push((b, a));
        }
    }
    table
}

#[inline]
pub(crate) fn mat3_mul_vec(m: [[f32; 3]; 3], v: [f32; 3]) -> [f32; 3] {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ]
}

pub(crate) fn mat3_mul_mat3(a: [[f32; 3]; 3], b: [[f32; 3]; 3]) -> [[f32; 3]; 3] {
    let mut out = [[0.0f32; 3]; 3];
    for r in 0..3 {
        for c in 0..3 {
            out[r][c] = a[r][0] * b[0][c] + a[r][1] * b[1][c] + a[r][2] * b[2][c];
        }
    }
    out
}

pub(crate) fn invert_3x3(m: [[f32; 3]; 3]) -> Option<[[f32; 3]; 3]> {
    let c00 = m[1][1] * m[2][2] - m[1][2] * m[2][1];
    let c01 = -(m[1][0] * m[2][2] - m[1][2] * m[2][0]);
    let c02 = m[1][0] * m[2][1] - m[1][1] * m[2][0];
    let det = m[0][0] * c00 + m[0][1] * c01 + m[0][2] * c02;
    if det.abs() < 1e-7 {
        return None;
    }
    let inv = 1.0 / det;
    let c10 = -(m[0][1] * m[2][2] - m[0][2] * m[2][1]);
    let c11 = m[0][0] * m[2][2] - m[0][2] * m[2][0];
    let c12 = -(m[0][0] * m[2][1] - m[0][1] * m[2][0]);
    let c20 = m[0][1] * m[1][2] - m[0][2] * m[1][1];
    let c21 = -(m[0][0] * m[1][2] - m[0][2] * m[1][0]);
    let c22 = m[0][0] * m[1][1] - m[0][1] * m[1][0];
    Some([
        [c00 * inv, c10 * inv, c20 * inv],
        [c01 * inv, c11 * inv, c21 * inv],
        [c02 * inv, c12 * inv, c22 * inv],
    ])
}

#[inline]
pub(crate) fn dist_sq3(a: [f32; 3], b: [f32; 3]) -> f32 {
    let d0 = a[0] - b[0];
    let d1 = a[1] - b[1];
    let d2 = a[2] - b[2];
    d0 * d0 + d1 * d1 + d2 * d2
}
