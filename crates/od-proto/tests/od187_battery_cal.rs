//! Unit and real-world Xteink X4 Home Assistant trace regression tests for `OD-187`
//! (bounded 1-DOF battery voltage-divider auto-calibration).

use od_proto::battery_cal::{
    compute_bounded_scale, median3, resting_full_mv_for, scale_adc_mv, step, CalibrationConfidence,
    CalibrationConfig, CalibrationObservation, CalibrationOutcome, CalibrationPhase,
    CalibrationState, LI_ION_RESTING_FULL_MV, MAX_VOLTAGE_SCALING_FACTOR,
    MIN_VOLTAGE_SCALING_FACTOR,
};
use od_proto::generated::wire_constants::CapacityEstimator;

fn obs(
    now_secs: u32,
    adc_mv: u16,
    chemistry: CapacityEstimator,
    charging: bool,
    idle_ocv: bool,
) -> CalibrationObservation {
    CalibrationObservation {
        now_secs,
        adc_mv,
        chemistry,
        charging,
        idle_ocv,
    }
}

/// Real Xteink X4 Home Assistant charge -> resting plateau -> mid-curve -> bottom-knee trace.
///
/// The physical X4 hardware has a nominal 2:1 resistor divider (`k_true = 2000`), so raw
/// calibrated ADC pin voltage is `V_adc = V_ha / 2`.
///
/// Trace points:
/// - Active charge: `4200 mV` (`V_adc = 2100 mV`)
/// - Post-charge resting plateau: `4130 -> 4110 -> 4080 -> 4060 mV`
/// - Mid-discharge plateau: `4000 -> 3940 -> 3880 -> 3820 -> 3760 -> 3700 -> 3620 mV`
/// - Bottom knee: `3540 -> 3433 -> 3396 -> 3302 -> 3108 -> 2913 mV`
fn replay_x4_trace(initial_scale: u16) -> (CalibrationState, Vec<CalibrationOutcome>) {
    let mut state = CalibrationState::new(initial_scale);
    let mut outcomes = Vec::new();
    let mut t: u32 = 0;

    // 1. Active charge plateau at 4200 mV (V_adc = 2100 mV)
    for _ in 0..4 {
        t += 300;
        let out = step(
            &mut state,
            obs(t, 4200 / 2, CapacityEstimator::LiIon, true, false),
        );
        outcomes.push(out);
    }

    // 2. Unplug cliff + post-charge resting plateau: 4130 -> 4110 -> 4080 -> 4060 mV
    // First sample at unplug (t + 60) arms PostChargeSettling; subsequent samples after
    // the 300 s settling delay populate the 3-sample median.
    let resting_ha_mv: [u16; 4] = [4130, 4110, 4080, 4060];
    for (idx, &v_ha) in resting_ha_mv.iter().enumerate() {
        t += if idx == 0 { 60 } else { 360 };
        let out = step(
            &mut state,
            obs(t, v_ha / 2, CapacityEstimator::LiIon, false, true),
        );
        outcomes.push(out);
    }

    // 3. Steady mid-curve discharge (~60 mV / hour -> ~30 mV ADC / hour)
    let mid_ha_mv: [u16; 7] = [4000, 3940, 3880, 3820, 3760, 3700, 3620];
    for &v_ha in &mid_ha_mv {
        t += 3600;
        let out = step(
            &mut state,
            obs(t, v_ha / 2, CapacityEstimator::LiIon, false, true),
        );
        outcomes.push(out);
    }

    // 4. Bottom knee acceleration: 3540 -> 3433 -> 3396 -> 3302 -> 3108 -> 2913 mV
    let knee_ha_mv: [u16; 6] = [3540, 3433, 3396, 3302, 3108, 2913];
    for &v_ha in &knee_ha_mv {
        t += 3600;
        let out = step(
            &mut state,
            obs(t, v_ha / 2, CapacityEstimator::LiIon, false, true),
        );
        outcomes.push(out);
    }

    (state, outcomes)
}

#[test]
fn x4_trace_nominal_2000_stays_sane_and_confirms_knee_without_false_clip() {
    let (state, outcomes) = replay_x4_trace(2000);

    // Must never emit a false CeilingClipWarning on a healthy 2:1 divider.
    assert!(
        !outcomes.contains(&CalibrationOutcome::CeilingClipWarning),
        "healthy X4 trace must not trigger CeilingClipWarning: {outcomes:?}"
    );

    // Charge-end anchor should commit a sane scale near 2000 (~2034 from median(2055, 2040, 2030)=2040).
    let anchor = outcomes.iter().find_map(|o| match *o {
        CalibrationOutcome::CommitScale {
            voltage_scaling_factor,
            confidence: CalibrationConfidence::ChargeEndAnchor,
        } => Some(voltage_scaling_factor),
        _ => None,
    });
    let anchor_k = anchor.expect("expected ChargeEndAnchor commit on X4 trace");
    assert!(
        (1980..=2050).contains(&anchor_k),
        "expected anchor near 2000, got {anchor_k}"
    );

    // Bottom knee should corroborate the charge-end anchor with ChargeEndAndKneeConfirmed.
    let knee_confirmed = outcomes.iter().find_map(|o| match *o {
        CalibrationOutcome::CommitScale {
            voltage_scaling_factor,
            confidence: CalibrationConfidence::ChargeEndAndKneeConfirmed,
        } => Some(voltage_scaling_factor),
        _ => None,
    });
    assert_eq!(knee_confirmed, Some(anchor_k));
    assert_eq!(state.active_scale(), anchor_k);
    assert!(!state.is_ceiling_clipped());
}

#[test]
fn x4_trace_mis_scaled_1800_and_2300_converge_cleanly_toward_2000() {
    for initial in [1800u16, 2300u16] {
        let (state, outcomes) = replay_x4_trace(initial);

        assert!(
            !outcomes.contains(&CalibrationOutcome::CeilingClipWarning),
            "mis-scaled initial={initial} should converge cleanly without clip warning"
        );

        let commits: Vec<(u16, CalibrationConfidence)> = outcomes
            .iter()
            .filter_map(|o| match *o {
                CalibrationOutcome::CommitScale {
                    voltage_scaling_factor,
                    confidence,
                } => Some((voltage_scaling_factor, confidence)),
                _ => None,
            })
            .collect();

        assert_eq!(
            commits.len(),
            2,
            "expected ChargeEndAnchor + ChargeEndAndKneeConfirmed for initial={initial}, got {commits:?}"
        );
        assert_eq!(commits[0].1, CalibrationConfidence::ChargeEndAnchor);
        assert_eq!(
            commits[1].1,
            CalibrationConfidence::ChargeEndAndKneeConfirmed
        );
        assert_eq!(commits[0].0, commits[1].0);
        assert!(
            (1980..=2050).contains(&commits[0].0),
            "expected convergence toward ~2000 from {initial}, got {}",
            commits[0].0
        );
        assert_eq!(state.active_scale(), commits[0].0);
    }
}

#[test]
fn x4_railed_adc_ceiling_3100_triggers_warning_and_never_commits() {
    let mut state = CalibrationState::new(2000);
    let mut saw_warning = false;

    // Flat-top railed ADC at 3100 mV during charging.
    for i in 1..=5u32 {
        let out = step(
            &mut state,
            obs(i * 300, 3100, CapacityEstimator::LiIon, true, false),
        );
        match out {
            CalibrationOutcome::CeilingClipWarning => saw_warning = true,
            CalibrationOutcome::None => {}
            CalibrationOutcome::CommitScale { .. } => {
                panic!("railed charge must never emit CommitScale")
            }
        }
    }
    assert!(
        saw_warning,
        "expected CeilingClipWarning on 3100 mV flat top"
    );
    assert!(state.is_ceiling_clipped());

    // Unplug and feed resting samples (both still-railed and decaying): must never commit.
    for (idx, &v_adc) in [3100u16, 3095, 2900, 2850, 2800].iter().enumerate() {
        let out = step(
            &mut state,
            obs(
                2000 + (idx as u32) * 400,
                v_adc,
                CapacityEstimator::LiIon,
                false,
                true,
            ),
        );
        assert!(
            !matches!(out, CalibrationOutcome::CommitScale { .. }),
            "clipped cycle must not commit scale after unplug, got {out:?}"
        );
    }
    assert_eq!(state.active_scale(), 2000);
    assert_eq!(state.anchored_scale(), None);
}

#[test]
fn single_sample_spikes_during_resting_plateau_are_ignored() {
    for spike in [500u16, 2950u16] {
        let mut state = CalibrationState::new(1500);
        // Sustained charge
        assert_eq!(
            step(
                &mut state,
                obs(100, 2100, CapacityEstimator::LiIon, true, false)
            ),
            CalibrationOutcome::None
        );
        assert_eq!(
            step(
                &mut state,
                obs(200, 2100, CapacityEstimator::LiIon, true, false)
            ),
            CalibrationOutcome::None
        );
        // Unplug
        assert_eq!(
            step(
                &mut state,
                obs(300, 2080, CapacityEstimator::LiIon, false, true)
            ),
            CalibrationOutcome::None
        );
        assert_eq!(state.phase(), CalibrationPhase::PostChargeSettling);

        // Resting window: two clean 2075 mV samples + one wild spike
        assert_eq!(
            step(
                &mut state,
                obs(700, 2075, CapacityEstimator::LiIon, false, true)
            ),
            CalibrationOutcome::None
        );
        assert_eq!(
            step(
                &mut state,
                obs(800, spike, CapacityEstimator::LiIon, false, true)
            ),
            CalibrationOutcome::None
        );
        let out = step(
            &mut state,
            obs(900, 2075, CapacityEstimator::LiIon, false, true),
        );
        assert_eq!(
            out,
            CalibrationOutcome::CommitScale {
                voltage_scaling_factor: 2000,
                confidence: CalibrationConfidence::ChargeEndAnchor,
            },
            "median3 must ignore resting spike={spike}"
        );
    }
}

#[test]
fn non_rechargeable_and_unsupported_chemistries_never_auto_recalibrate() {
    let blocked = [
        CapacityEstimator::LithiumPrimary,
        CapacityEstimator::Supercap,
        CapacityEstimator::Lifepo4,
    ];
    for chem in blocked {
        assert_eq!(resting_full_mv_for(chem), None);
        let mut state = CalibrationState::new(2000);

        for (t, v, charging) in [
            (100, 2100, true),
            (200, 2100, true),
            (300, 2075, false),
            (700, 2075, false),
            (800, 2075, false),
            (900, 2075, false),
            (1000, 3100, true),
            (1100, 3100, true),
            (1200, 3100, true),
        ] {
            let out = step(&mut state, obs(t, v, chem, charging, !charging));
            assert_eq!(
                out,
                CalibrationOutcome::None,
                "chemistry {chem:?} must never auto-recalibrate or warn"
            );
        }
        assert_eq!(state.anchored_scale(), None);
        assert_eq!(state.active_scale(), 2000);
    }

    assert_eq!(
        resting_full_mv_for(CapacityEstimator::LiIon),
        Some(LI_ION_RESTING_FULL_MV)
    );
    assert_eq!(
        resting_full_mv_for(CapacityEstimator::SeeedLiIon),
        Some(LI_ION_RESTING_FULL_MV)
    );
}

#[test]
fn non_idle_load_sag_samples_are_ignored_for_anchoring() {
    let mut state = CalibrationState::new(1500);
    assert_eq!(
        step(
            &mut state,
            obs(100, 2100, CapacityEstimator::SeeedLiIon, true, false)
        ),
        CalibrationOutcome::None
    );
    assert_eq!(
        step(
            &mut state,
            obs(200, 2100, CapacityEstimator::SeeedLiIon, true, false)
        ),
        CalibrationOutcome::None
    );
    assert_eq!(
        step(
            &mut state,
            obs(300, 2080, CapacityEstimator::SeeedLiIon, false, false)
        ),
        CalibrationOutcome::None
    );

    // Feed heavy load-sag samples with idle_ocv = false: must be ignored.
    for t in [700, 800, 900] {
        assert_eq!(
            step(
                &mut state,
                obs(t, 1600, CapacityEstimator::SeeedLiIon, false, false)
            ),
            CalibrationOutcome::None
        );
    }
    assert_eq!(state.phase(), CalibrationPhase::PostChargeSettling);

    // Now feed 3 settled idle-OCV samples at 2075 mV -> commits 2000.
    assert_eq!(
        step(
            &mut state,
            obs(1000, 2075, CapacityEstimator::SeeedLiIon, false, true)
        ),
        CalibrationOutcome::None
    );
    assert_eq!(
        step(
            &mut state,
            obs(1100, 2075, CapacityEstimator::SeeedLiIon, false, true)
        ),
        CalibrationOutcome::None
    );
    assert_eq!(
        step(
            &mut state,
            obs(1200, 2075, CapacityEstimator::SeeedLiIon, false, true)
        ),
        CalibrationOutcome::CommitScale {
            voltage_scaling_factor: 2000,
            confidence: CalibrationConfidence::ChargeEndAnchor,
        }
    );
}

#[test]
fn unconfigured_lower_adc_ceiling_caught_by_bottom_knee_mismatch() {
    // Suppose a board has an unconfigured 2450 mV ADC ceiling (below default 3050 mV) on a
    // 1.3:1 divider. Charge-end anchor computes k = round(4150 * 1000 / 2450) = 1694.
    // Later, at the true 3.45 V bottom knee, V_adc = 2650? Wait: on a 1.45:1 divider with
    // 2450 mV ceiling, V_adc at 3.45 V is 2380 mV -> predicted_knee = 2380 * 1694 / 1000 = 4031 mV >= 3800 mV!
    let mut state = CalibrationState::new(1450);

    // Charge clipped silently at 2450 mV (below default 3050 mV threshold).
    assert_eq!(
        step(
            &mut state,
            obs(100, 2450, CapacityEstimator::LiIon, true, false)
        ),
        CalibrationOutcome::None
    );
    assert_eq!(
        step(
            &mut state,
            obs(200, 2450, CapacityEstimator::LiIon, true, false)
        ),
        CalibrationOutcome::None
    );
    // Unplug + resting plateau still at 2450 mV.
    assert_eq!(
        step(
            &mut state,
            obs(300, 2450, CapacityEstimator::LiIon, false, true)
        ),
        CalibrationOutcome::None
    );
    assert_eq!(
        step(
            &mut state,
            obs(700, 2450, CapacityEstimator::LiIon, false, true)
        ),
        CalibrationOutcome::None
    );
    assert_eq!(
        step(
            &mut state,
            obs(800, 2450, CapacityEstimator::LiIon, false, true)
        ),
        CalibrationOutcome::None
    );
    let anchor_out = step(
        &mut state,
        obs(900, 2450, CapacityEstimator::LiIon, false, true),
    );
    assert_eq!(
        anchor_out,
        CalibrationOutcome::CommitScale {
            voltage_scaling_factor: 1694,
            confidence: CalibrationConfidence::ChargeEndAnchor,
        }
    );

    // Gentle discharge down to 2360 mV (15 mV/hour), then sharp knee drop (80 mV/hour twice).
    let mut t = 900u32;
    for v_adc in [2435u16, 2420, 2405, 2390, 2375] {
        t += 3600;
        assert_eq!(
            step(
                &mut state,
                obs(t, v_adc, CapacityEstimator::LiIon, false, true)
            ),
            CalibrationOutcome::None
        );
    }
    // Steep drop 1 (2375 -> 2295, -80 mV): knee_start = 2375 mV -> predicted = 4023 mV >= 3800 mV
    t += 3600;
    assert_eq!(
        step(
            &mut state,
            obs(t, 2295, CapacityEstimator::LiIon, false, true)
        ),
        CalibrationOutcome::None
    );
    // Steep drop 2 (2295 -> 2210, -85 mV): triggers CeilingClipWarning!
    t += 3600;
    assert_eq!(
        step(
            &mut state,
            obs(t, 2210, CapacityEstimator::LiIon, false, true)
        ),
        CalibrationOutcome::CeilingClipWarning
    );
}

#[test]
fn settling_window_expiry_and_brief_charge_bounce_do_not_commit() {
    // 1. Brief 1-sample charge bounce (< min_charge_samples = 2) must not arm settling.
    let mut state = CalibrationState::new(2000);
    assert_eq!(
        step(
            &mut state,
            obs(100, 2100, CapacityEstimator::LiIon, true, false)
        ),
        CalibrationOutcome::None
    );
    assert_eq!(
        step(
            &mut state,
            obs(200, 2000, CapacityEstimator::LiIon, false, true)
        ),
        CalibrationOutcome::None
    );
    assert_eq!(state.phase(), CalibrationPhase::Monitoring);

    // 2. Settling window expires if sample arrives after max_settling_window_secs.
    let cfg = CalibrationConfig {
        max_settling_window_secs: 1000,
        ..CalibrationConfig::default()
    };
    let mut state2 = CalibrationState::with_config(2000, cfg);
    assert_eq!(
        step(
            &mut state2,
            obs(100, 2100, CapacityEstimator::LiIon, true, false)
        ),
        CalibrationOutcome::None
    );
    assert_eq!(
        step(
            &mut state2,
            obs(200, 2100, CapacityEstimator::LiIon, true, false)
        ),
        CalibrationOutcome::None
    );
    assert_eq!(
        step(
            &mut state2,
            obs(300, 2080, CapacityEstimator::LiIon, false, true)
        ),
        CalibrationOutcome::None
    );
    assert_eq!(state2.phase(), CalibrationPhase::PostChargeSettling);
    // Sample at t = 1400 (elapsed = 1100 > 1000) expires settling cleanly.
    assert_eq!(
        step(
            &mut state2,
            obs(1400, 1800, CapacityEstimator::LiIon, false, true)
        ),
        CalibrationOutcome::None
    );
    assert_eq!(state2.phase(), CalibrationPhase::Monitoring);
    assert_eq!(state2.anchored_scale(), None);
}

#[test]
fn scale_bounds_and_helper_edge_cases() {
    assert_eq!(compute_bounded_scale(4150, 0), None);
    assert_eq!(compute_bounded_scale(0, 2000), None);
    assert_eq!(compute_bounded_scale(4150, 50), None); // 83000 -> rejected
    assert_eq!(compute_bounded_scale(4150, 5000), None); // 830 -> rejected

    // Slight overshoot on 1:1 divider (raw ~998) clamps to 1000.
    assert_eq!(
        compute_bounded_scale(4150, 4160),
        Some(MIN_VOLTAGE_SCALING_FACTOR)
    );
    // Slight undershoot on 6:1 divider (raw ~6014) clamps to 6000.
    assert_eq!(
        compute_bounded_scale(4150, 690),
        Some(MAX_VOLTAGE_SCALING_FACTOR)
    );
    // Nominal 2:1 divider.
    assert_eq!(compute_bounded_scale(4150, 2075), Some(2000));

    assert_eq!(median3(100, 5000, 102), 102);
    assert_eq!(median3(5000, 100, 102), 102);
    assert_eq!(median3(102, 100, 5000), 102);
    assert_eq!(scale_adc_mv(2075, 2000), 4150);
    assert_eq!(scale_adc_mv(u16::MAX, 6000), u16::MAX);
}
