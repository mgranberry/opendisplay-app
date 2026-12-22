//! Chemistry-aware battery state-of-charge (SoC) estimation and write-safety thresholds.
//!
//! Single source of truth (`no_std`, integer-only, zero floats) shared by device firmware,
//! host tools, and OpenDisplay Studio.
//!
//! Lookup tables match upstream `py-opendisplay` (`opendisplay/battery.py`) and
//! `Firmware_Unified` (`shared/core/od_batt_low.c`) so devices, Home Assistant, and
//! Studio agree on battery percentages and low-battery cutoffs across all 5 wire
//! [`CapacityEstimator`] chemistries.

use crate::generated::wire_constants::{CapacityEstimator, PowerMode};

/// Maximum battery state-of-charge percentage.
pub const MAX_SOC_PERCENT: u8 = 100;

/// Minimum safe write voltage (mV) for `CapacityEstimator::LiIon` (5 % SoC).
pub const MIN_SAFE_WRITE_MV_LI_ION: u16 = 3350;
/// Minimum safe write voltage (mV) for `CapacityEstimator::Lifepo4` (5 % SoC).
pub const MIN_SAFE_WRITE_MV_LIFEPO4: u16 = 2750;
/// Minimum safe write voltage (mV) for `CapacityEstimator::Supercap` (5 % SoC).
pub const MIN_SAFE_WRITE_MV_SUPERCAP: u16 = 3075;
/// Minimum safe write voltage (mV) for `CapacityEstimator::LithiumPrimary` (5 % SoC).
pub const MIN_SAFE_WRITE_MV_LITHIUM_PRIMARY: u16 = 2620;
/// Minimum safe write voltage (mV) for `CapacityEstimator::SeeedLiIon` (5 % SoC).
pub const MIN_SAFE_WRITE_MV_SEEED_LI_ION: u16 = 3300;

/// 1S Li-Ion / LiPo OCV -> SoC breakpoints `(voltage_mv, soc_percent)`, sorted high -> low.
const SOC_LI_ION: &[(u16, u8); 21] = &[
    (4200, 100),
    (4150, 95),
    (4110, 90),
    (4080, 85),
    (4020, 80),
    (3980, 75),
    (3950, 70),
    (3910, 65),
    (3870, 60),
    (3830, 55),
    (3790, 50),
    (3750, 45),
    (3710, 40),
    (3670, 35),
    (3630, 30),
    (3590, 25),
    (3550, 20),
    (3490, 15),
    (3430, 10),
    (3350, 5),
    (3000, 0),
];

/// 1S LiFePO4 (3.2 V nominal) OCV -> SoC breakpoints `(voltage_mv, soc_percent)`, sorted high -> low.
const SOC_LIFEPO4: &[(u16, u8); 11] = &[
    (3650, 100),
    (3400, 90),
    (3350, 80),
    (3320, 70),
    (3290, 60),
    (3270, 50),
    (3250, 40),
    (3220, 30),
    (3200, 20),
    (3000, 10),
    (2500, 0),
];

/// 2S Supercapacitor pack with PMIC OCV -> SoC breakpoints `(voltage_mv, soc_percent)`, sorted high -> low.
const SOC_SUPERCAP: &[(u16, u8); 2] = &[(4500, 100), (3000, 0)];

/// 3.0 V Lithium Primary coin/cylindrical cell (e.g. CR2450) OCV -> SoC breakpoints, sorted high -> low.
const SOC_LITHIUM_PRIMARY: &[(u16, u8); 2] = &[(3000, 100), (2600, 0)];

/// 1S Li-Ion, Seeed reTerminal E-series (E1001/E1002/E1003/E1004) discharge curve, sorted high -> low.
const SOC_SEEED_LI_ION: &[(u16, u8); 21] = &[
    (4150, 100),
    (4055, 95),
    (3960, 90),
    (3935, 85),
    (3910, 80),
    (3880, 75),
    (3850, 70),
    (3825, 65),
    (3800, 60),
    (3775, 55),
    (3750, 50),
    (3715, 45),
    (3680, 40),
    (3630, 35),
    (3580, 30),
    (3535, 25),
    (3490, 20),
    (3450, 15),
    (3410, 10),
    (3300, 5),
    (3270, 0),
];

/// Piecewise-linear integer interpolation over a descending `(voltage_mv, soc_percent)` table.
///
/// Rounds to the nearest integer percent (half-up) using `u32` arithmetic with zero floats.
#[inline(always)]
const fn interpolate_soc<const N: usize>(table: &[(u16, u8); N], mv: u16) -> u8 {
    if N == 0 {
        return 0;
    }
    if mv >= table[0].0 {
        return table[0].1;
    }
    if mv <= table[N - 1].0 {
        return table[N - 1].1;
    }

    let mut i = 0;
    while i + 1 < N {
        let (v_high, soc_high) = table[i];
        let (v_low, soc_low) = table[i + 1];
        if mv >= v_low && mv <= v_high {
            let dv = (v_high - v_low) as u32;
            let dsoc = (soc_high - soc_low) as u32;
            let num = ((mv - v_low) as u32) * dsoc;
            let delta = (num + (dv / 2)) / dv;
            return soc_low + (delta as u8);
        }
        i += 1;
    }

    0
}

/// Estimate battery state of charge (`0..=100`) from an idle open-circuit voltage (`mv`)
/// using the piecewise-linear curve for `estimator`.
pub const fn battery_soc_percent(estimator: CapacityEstimator, mv: u16) -> u8 {
    match estimator {
        CapacityEstimator::LiIon => interpolate_soc(SOC_LI_ION, mv),
        CapacityEstimator::Lifepo4 => interpolate_soc(SOC_LIFEPO4, mv),
        CapacityEstimator::Supercap => interpolate_soc(SOC_SUPERCAP, mv),
        CapacityEstimator::LithiumPrimary => interpolate_soc(SOC_LITHIUM_PRIMARY, mv),
        CapacityEstimator::SeeedLiIon => interpolate_soc(SOC_SEEED_LI_ION, mv),
    }
}

/// Resolve a wire `PowerOption.capacity_estimator` byte, defaulting `0` or unknown values
/// to [`CapacityEstimator::LiIon`] (matching Home Assistant's fallback rule).
pub const fn capacity_estimator_or_default(wire_value: u8) -> CapacityEstimator {
    match CapacityEstimator::from_wire(wire_value as u32) {
        Some(est) => est,
        None => CapacityEstimator::LiIon,
    }
}

/// Resolve a wire `PowerOption.power_mode` byte, defaulting `0` or unknown values
/// to [`PowerMode::Battery`].
pub const fn power_mode_or_default(wire_value: u8) -> PowerMode {
    match PowerMode::from_wire(wire_value as u32) {
        Some(mode) => mode,
        None => PowerMode::Battery,
    }
}

/// Convenience wrapper for wire `PowerOption.capacity_estimator` bytes (`0` / unknown -> `LiIon`).
pub const fn battery_soc_percent_or_default(estimator_wire: u8, mv: u16) -> u8 {
    battery_soc_percent(capacity_estimator_or_default(estimator_wire), mv)
}

/// Minimum safe battery voltage (mV) required to permit flash/config/image writes and
/// EPD refreshes for the given chemistry and power mode.
///
/// Returns `0` (bypassed) for [`PowerMode::Usb`]. For [`PowerMode::Battery`] and
/// [`PowerMode::Solar`], returns the chemistry's 5 % SoC trip voltage matching upstream
/// `Firmware_Unified` (`od_batt_low.c`).
pub const fn min_safe_write_mv(estimator: CapacityEstimator, mode: PowerMode) -> u16 {
    match mode {
        PowerMode::Usb => 0,
        PowerMode::Battery | PowerMode::Solar => match estimator {
            CapacityEstimator::LiIon => MIN_SAFE_WRITE_MV_LI_ION,
            CapacityEstimator::Lifepo4 => MIN_SAFE_WRITE_MV_LIFEPO4,
            CapacityEstimator::Supercap => MIN_SAFE_WRITE_MV_SUPERCAP,
            CapacityEstimator::LithiumPrimary => MIN_SAFE_WRITE_MV_LITHIUM_PRIMARY,
            CapacityEstimator::SeeedLiIon => MIN_SAFE_WRITE_MV_SEEED_LI_ION,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_breakpoints_and_clamping_match_py_opendisplay() {
        // LiIon
        assert_eq!(battery_soc_percent(CapacityEstimator::LiIon, 4500), 100);
        assert_eq!(battery_soc_percent(CapacityEstimator::LiIon, 4200), 100);
        assert_eq!(battery_soc_percent(CapacityEstimator::LiIon, 3790), 50);
        assert_eq!(battery_soc_percent(CapacityEstimator::LiIon, 3550), 20);
        assert_eq!(battery_soc_percent(CapacityEstimator::LiIon, 3350), 5);
        assert_eq!(battery_soc_percent(CapacityEstimator::LiIon, 3000), 0);
        assert_eq!(battery_soc_percent(CapacityEstimator::LiIon, 2000), 0);
        assert_eq!(battery_soc_percent(CapacityEstimator::LiIon, 0), 0);
        assert_eq!(battery_soc_percent(CapacityEstimator::LiIon, u16::MAX), 100);

        // Lifepo4
        assert_eq!(battery_soc_percent(CapacityEstimator::Lifepo4, 4000), 100);
        assert_eq!(battery_soc_percent(CapacityEstimator::Lifepo4, 3650), 100);
        assert_eq!(battery_soc_percent(CapacityEstimator::Lifepo4, 3320), 70);
        assert_eq!(battery_soc_percent(CapacityEstimator::Lifepo4, 3290), 60);
        assert_eq!(battery_soc_percent(CapacityEstimator::Lifepo4, 3270), 50);
        assert_eq!(battery_soc_percent(CapacityEstimator::Lifepo4, 2750), 5);
        assert_eq!(battery_soc_percent(CapacityEstimator::Lifepo4, 2500), 0);
        assert_eq!(battery_soc_percent(CapacityEstimator::Lifepo4, 2000), 0);

        // Supercap
        assert_eq!(battery_soc_percent(CapacityEstimator::Supercap, 6000), 100);
        assert_eq!(battery_soc_percent(CapacityEstimator::Supercap, 4500), 100);
        assert_eq!(battery_soc_percent(CapacityEstimator::Supercap, 3750), 50);
        assert_eq!(battery_soc_percent(CapacityEstimator::Supercap, 3075), 5);
        assert_eq!(battery_soc_percent(CapacityEstimator::Supercap, 3000), 0);
        assert_eq!(battery_soc_percent(CapacityEstimator::Supercap, 1000), 0);

        // LithiumPrimary
        assert_eq!(
            battery_soc_percent(CapacityEstimator::LithiumPrimary, 3700),
            100
        );
        assert_eq!(
            battery_soc_percent(CapacityEstimator::LithiumPrimary, 3000),
            100
        );
        assert_eq!(
            battery_soc_percent(CapacityEstimator::LithiumPrimary, 2800),
            50
        );
        assert_eq!(
            battery_soc_percent(CapacityEstimator::LithiumPrimary, 2620),
            5
        );
        assert_eq!(
            battery_soc_percent(CapacityEstimator::LithiumPrimary, 2600),
            0
        );
        assert_eq!(
            battery_soc_percent(CapacityEstimator::LithiumPrimary, 2000),
            0
        );

        // SeeedLiIon
        assert_eq!(
            battery_soc_percent(CapacityEstimator::SeeedLiIon, 4500),
            100
        );
        assert_eq!(
            battery_soc_percent(CapacityEstimator::SeeedLiIon, 4150),
            100
        );
        assert_eq!(battery_soc_percent(CapacityEstimator::SeeedLiIon, 3750), 50);
        assert_eq!(battery_soc_percent(CapacityEstimator::SeeedLiIon, 3300), 5);
        assert_eq!(battery_soc_percent(CapacityEstimator::SeeedLiIon, 3270), 0);
        assert_eq!(battery_soc_percent(CapacityEstimator::SeeedLiIon, 3000), 0);
    }

    #[test]
    fn midpoint_interpolation_matches_expected_ranges() {
        // LiIon: midpoint between 3790 mV (50%) and 3750 mV (45%) -> 47.5 -> 48 (half-up)
        let li_mid = battery_soc_percent(CapacityEstimator::LiIon, 3770);
        assert!((46..=48).contains(&li_mid));
        // Lifepo4: midpoint between 3400 mV (90%) and 3350 mV (80%) -> 85%
        assert_eq!(battery_soc_percent(CapacityEstimator::Lifepo4, 3375), 85);
        // SeeedLiIon: midpoint between 3960 mV (90%) and 3910 mV (80%) -> 85%
        assert_eq!(battery_soc_percent(CapacityEstimator::SeeedLiIon, 3935), 85);
    }

    #[test]
    fn wire_defaults_and_min_safe_write_thresholds() {
        assert_eq!(capacity_estimator_or_default(0), CapacityEstimator::LiIon);
        assert_eq!(capacity_estimator_or_default(99), CapacityEstimator::LiIon);
        assert_eq!(
            battery_soc_percent_or_default(0, 3790),
            battery_soc_percent(CapacityEstimator::LiIon, 3790)
        );
        assert_eq!(power_mode_or_default(0), PowerMode::Battery);
        assert_eq!(power_mode_or_default(99), PowerMode::Battery);

        let all_est = [
            CapacityEstimator::LiIon,
            CapacityEstimator::Lifepo4,
            CapacityEstimator::Supercap,
            CapacityEstimator::LithiumPrimary,
            CapacityEstimator::SeeedLiIon,
        ];
        for est in all_est {
            assert_eq!(min_safe_write_mv(est, PowerMode::Usb), 0);
            let batt_mv = min_safe_write_mv(est, PowerMode::Battery);
            let solar_mv = min_safe_write_mv(est, PowerMode::Solar);
            assert_eq!(batt_mv, solar_mv);
            assert_eq!(battery_soc_percent(est, batt_mv), 5);
        }

        // Healthy LithiumPrimary (2900 mV) and Lifepo4 (3150 mV) are well above their cutoffs;
        // low LiIon (3200 mV) is below its cutoff.
        assert!(2900 >= min_safe_write_mv(CapacityEstimator::LithiumPrimary, PowerMode::Battery));
        assert!(3150 >= min_safe_write_mv(CapacityEstimator::Lifepo4, PowerMode::Battery));
        assert!(3200 < min_safe_write_mv(CapacityEstimator::LiIon, PowerMode::Battery));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Proves that `battery_soc_percent` is monotonic (`mv1 <= mv2 => soc(mv1) <= soc(mv2)`
    /// by induction over adjacent millivolts `mv` and `mv + 1`), bounded (`0..=100`), and
    /// panic/overflow-free across all 5 `CapacityEstimator` variants and all `u16` millivolt inputs.
    #[kani::proof]
    fn proof_battery_soc_monotonic_bounded_and_safe() {
        let est_wire: u8 = kani::any();
        kani::assume((1..=5).contains(&est_wire));
        let Some(est) = CapacityEstimator::from_wire(u32::from(est_wire)) else {
            panic!("unreachable estimator");
        };

        let mv: u16 = kani::any();
        let s1 = battery_soc_percent(est, mv);
        assert!(s1 <= MAX_SOC_PERCENT);

        if mv < u16::MAX {
            let s2 = battery_soc_percent(est, mv + 1);
            assert!(s2 <= MAX_SOC_PERCENT);
            assert!(s1 <= s2);
        }

        kani::cover!(est == CapacityEstimator::LiIon);
        kani::cover!(est == CapacityEstimator::Lifepo4);
        kani::cover!(est == CapacityEstimator::Supercap);
        kani::cover!(est == CapacityEstimator::LithiumPrimary);
        kani::cover!(est == CapacityEstimator::SeeedLiIon);
        kani::cover!(s1 == 0);
        kani::cover!(s1 == MAX_SOC_PERCENT);
        kani::cover!(s1 > 0 && s1 < MAX_SOC_PERCENT);
    }

    /// Proves `min_safe_write_mv` returns `0` for `PowerMode::Usb` and the exact 5 % SoC
    /// voltage for `PowerMode::Battery` and `PowerMode::Solar` across all 5 chemistries.
    #[kani::proof]
    fn proof_min_safe_write_mv_matches_5pct_and_usb_bypass() {
        let est_wire: u8 = kani::any();
        let mode_wire: u8 = kani::any();
        kani::assume((1..=5).contains(&est_wire));
        kani::assume((1..=3).contains(&mode_wire));

        let Some(est) = CapacityEstimator::from_wire(u32::from(est_wire)) else {
            panic!("unreachable estimator");
        };
        let Some(mode) = PowerMode::from_wire(u32::from(mode_wire)) else {
            panic!("unreachable power mode");
        };

        let cutoff = min_safe_write_mv(est, mode);
        match mode {
            PowerMode::Usb => assert!(cutoff == 0),
            PowerMode::Battery | PowerMode::Solar => {
                assert!(cutoff > 0);
                assert!(battery_soc_percent(est, cutoff) == 5);
            }
        }

        kani::cover!(est == CapacityEstimator::LiIon);
        kani::cover!(est == CapacityEstimator::Lifepo4);
        kani::cover!(est == CapacityEstimator::Supercap);
        kani::cover!(est == CapacityEstimator::LithiumPrimary);
        kani::cover!(est == CapacityEstimator::SeeedLiIon);
        kani::cover!(mode == PowerMode::Battery);
        kani::cover!(mode == PowerMode::Usb);
        kani::cover!(mode == PowerMode::Solar);
    }
}
