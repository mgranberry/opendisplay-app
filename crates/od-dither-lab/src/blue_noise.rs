//! Deterministic 64×64 void-and-cluster blue-noise rank matrix (zero runtime RNG).

use std::sync::OnceLock;

const BN_SIZE: usize = 64;
const BN_LEN: usize = BN_SIZE * BN_SIZE;
const KERNEL_R: isize = 4;

/// Deterministic 64×64 void-and-cluster blue-noise rank value in `(0.0, 1.0)`.
#[inline]
pub(crate) fn blue_noise_rank(x: usize, y: usize) -> f32 {
    let table = blue_noise_table();
    table[(y & (BN_SIZE - 1)) * BN_SIZE + (x & (BN_SIZE - 1))]
}

fn blue_noise_table() -> &'static [f32; BN_LEN] {
    static TABLE: OnceLock<[f32; BN_LEN]> = OnceLock::new();
    TABLE.get_or_init(generate_void_and_cluster_64)
}

fn generate_void_and_cluster_64() -> [f32; BN_LEN] {
    let mut kernel = [[0.0f32; 9]; 9];
    let inv_2s2 = 1.0 / (2.0 * 1.5 * 1.5);
    for dy in -KERNEL_R..=KERNEL_R {
        for dx in -KERNEL_R..=KERNEL_R {
            let d2 = (dx * dx + dy * dy) as f32;
            kernel[(dy + KERNEL_R) as usize][(dx + KERNEL_R) as usize] = (-d2 * inv_2s2).exp();
        }
    }

    let seed_count = BN_LEN / 10; // 409 initial ones
    let mut binary = [false; BN_LEN];
    let mut energy = [0.0f32; BN_LEN];

    // Deterministic R2 quasirandom initial placement (zero RNG).
    let g1 = 0.754_877_7f32;
    let g2 = 0.569_840_3f32;
    let mut placed = 0usize;
    let mut step = 1usize;
    while placed < seed_count {
        let fx = (0.5 + step as f32 * g1).fract();
        let fy = (0.5 + step as f32 * g2).fract();
        let idx = ((fy * BN_SIZE as f32) as usize % BN_SIZE) * BN_SIZE
            + ((fx * BN_SIZE as f32) as usize % BN_SIZE);
        step += 1;
        if !binary[idx] {
            binary[idx] = true;
            stamp_energy(&mut energy, idx, 1.0, &kernel);
            placed += 1;
        }
    }

    // Relax initial binary pattern by swapping tightest cluster with largest void.
    for _ in 0..64 {
        let tightest = extremum_index(&binary, &energy, true, true);
        binary[tightest] = false;
        stamp_energy(&mut energy, tightest, -1.0, &kernel);
        let voidest = extremum_index(&binary, &energy, false, false);
        binary[voidest] = true;
        stamp_energy(&mut energy, voidest, 1.0, &kernel);
        if tightest == voidest {
            break;
        }
    }

    let mut ranks = [0u16; BN_LEN];
    // Phase 1: peel clusters down to 0.
    let mut bin1 = binary;
    let mut eng1 = energy;
    for rank in (0..seed_count).rev() {
        let idx = extremum_index(&bin1, &eng1, true, true);
        bin1[idx] = false;
        stamp_energy(&mut eng1, idx, -1.0, &kernel);
        ranks[idx] = rank as u16;
    }

    // Phase 2: fill voids from seed_count up to BN_LEN - 1.
    let mut bin2 = binary;
    let mut eng2 = energy;
    for rank in seed_count..BN_LEN {
        let idx = extremum_index(&bin2, &eng2, false, false);
        bin2[idx] = true;
        stamp_energy(&mut eng2, idx, 1.0, &kernel);
        ranks[idx] = rank as u16;
    }

    let mut out = [0.0f32; BN_LEN];
    for i in 0..BN_LEN {
        out[i] = (f32::from(ranks[i]) + 0.5) / BN_LEN as f32;
    }
    out
}

#[inline]
fn stamp_energy(energy: &mut [f32; BN_LEN], idx: usize, sign: f32, kernel: &[[f32; 9]; 9]) {
    let cx = (idx % BN_SIZE) as isize;
    let cy = (idx / BN_SIZE) as isize;
    let mask = (BN_SIZE - 1) as isize;
    for dy in -KERNEL_R..=KERNEL_R {
        let ny = ((cy + dy) & mask) as usize * BN_SIZE;
        let krow = &kernel[(dy + KERNEL_R) as usize];
        for dx in -KERNEL_R..=KERNEL_R {
            let nx = ((cx + dx) & mask) as usize;
            energy[ny + nx] += sign * krow[(dx + KERNEL_R) as usize];
        }
    }
}

fn extremum_index(
    binary: &[bool; BN_LEN],
    energy: &[f32; BN_LEN],
    want_set: bool,
    want_max: bool,
) -> usize {
    let mut best_idx = 0usize;
    let mut best_val = if want_max {
        f32::NEG_INFINITY
    } else {
        f32::INFINITY
    };
    for i in 0..BN_LEN {
        if binary[i] != want_set {
            continue;
        }
        let e = energy[i];
        let better = if want_max { e > best_val } else { e < best_val };
        if better {
            best_val = e;
            best_idx = i;
        }
    }
    best_idx
}
