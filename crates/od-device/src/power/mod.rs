//! Hardware-agnostic board power, telemetry, dormancy, sleep-lock, and button policies
//! (`OD-194`: unpacked into single-responsibility submodules with stable re-exports).

pub mod auto_cal;
pub mod battery;
pub mod buttons;
pub mod clocks;
pub mod dormant;
pub mod retention;
pub mod sleep_lock;
pub mod sleep_plan;
pub mod telemetry;

pub use auto_cal::{
    nordic_factor_to_standard_scale, standard_scale_to_nordic_factor, BatteryAutoCalibrator,
    ScalingUnit,
};
pub use battery::{
    is_battery_safe_for_write, is_battery_safe_for_write_for, telemetry_sample_interval_ms,
    BatterySamplerPolicy, DEFAULT_BATTERY_SETTLE_HOLDOFF_MS, LOW_BATTERY_GUARD_MV,
    TELEMETRY_ACTIVE_INTERVAL_MS, TELEMETRY_IDLE_BATTERY_INTERVAL_MS, TEMPERATURE_INTERVAL_SECS,
};
pub use buttons::{
    encode_msd_button_byte, AdcLadderBand, AdcLadderDebouncer, BoardInputPoller, BoardPollOutcome,
    PowerButtonAction, PowerLatchButton, BUTTON_NONE, BUTTON_PRESS_LATCH_MS, MSD_BUTTON_ID_MASK,
    MSD_BUTTON_PRESS_COUNT_MASK, MSD_BUTTON_PRESS_COUNT_SHIFT, MSD_BUTTON_STATE_SHIFT,
    PWR_LATCH_DEBOUNCE_MS, PWR_LATCH_SHUTDOWN_MS,
};
pub use clocks::{
    clamp_ble_sca_ppm, plan_sleep_clocks, reserve_active_clock_pins, resolve_boot_clocks,
    should_probe_xtal32k, validate_boot_retention, BleCompanionController, BleIdleAction,
    BleIdlePolicy, BleSleepClockChoice, BoardClocks, InternalRcClock, LowFreqClockDiscovery,
    RestoredClockState, RtcClockRetention, RtcSlowClockChoice, SleepClockPlan, SleepClockPolicy,
    SleepClockState, Xtal32kClock, XtalProbeOutcome, DEFAULT_RC_ACCURACY_PPM, MAX_BLE_SCA_PPM,
    MIN_BLE_SCA_PPM, RTC_CLOCK_PAYLOAD_WORDS, RTC_CLOCK_RETENTION_WORDS,
};
pub use dormant::{
    ActivePeripheral, DormantPeripheral, IdleAuditReport, IdleLeakFlags, PeripheralDormancy,
    RailPowerGuard,
};
pub use retention::{
    checksum_init, checksum_slot, checksum_step, encode_header, BootRetentionStatus,
    RetentionError, RtcAllocator, RtcBlockTag, RtcRetentionSlot, RtcSlotHandle, RtcStorable,
    RtcWordBank, RtcWordStorage, RTC_RETENTION_MAGIC,
};
pub use sleep_lock::{
    DeepSleepDenyReason, DeepSleepPermit, DeepSleepWakeContext, LatchedSleepLock, LeakageArm,
    LeakageSchedule, PreparedShutdown, PreparedSleep, Ready, ScavengeConfig, ScavengeSession,
    SleepGuard, SleepHold, SleepLevel, SleepLock, SleepLockCapacityError, SleepLockToken,
    StatelessReady, VolatileState, WakeAccess,
};
pub use sleep_plan::{
    AdaptivePollCadence, AnalogWakeTrigger, IdleSleepTracker, SleepPinPlan, SleepPinPlanConfigExt,
    WakePinKind,
};
pub use telemetry::{BoardTelemetry, BoardTelemetrySnapshot, PowerOffReason};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DevicePowerConfig;
    use od_proto::generated::wire_constants::{CapacityEstimator, PowerMode};

    #[test]
    fn en04_battery_calibration_controls_write_guard() {
        let board = BoardTelemetry::new();
        board.apply_config(&DevicePowerConfig {
            voltage_scaling_factor: 706,
            ..Default::default()
        });
        assert_eq!(board.update_power_from_nordic_adc_mv(1800, false), 3614);
        assert!(board.is_safe_for_write());
        assert_eq!(board.update_power_from_nordic_adc_mv(1600, false), 3212);
        assert!(!board.is_safe_for_write());
        board.update_power_from_nordic_adc_mv(1600, true);
        assert!(board.is_safe_for_write());
    }

    #[test]
    fn idle_audit_report_and_flags_format_clean_and_leaks() {
        extern crate std;

        let clean = IdleAuditReport::default();
        assert!(clean.is_clean());
        assert_eq!(std::format!("{}", clean.leaks), "clean");
        assert_eq!(std::format!("{clean}"), "idle_audit: clean (raw=0x0)");

        let mut flags = IdleLeakFlags::empty();
        flags.set(IdleLeakFlags::EXT_FLASH, true);
        flags.set(IdleLeakFlags::ADC, false);
        flags |= IdleLeakFlags::EPD_SPI | IdleLeakFlags::DCDC_OFF;
        assert!(!flags.is_clean());
        assert!(flags.contains(IdleLeakFlags::EXT_FLASH));
        assert!(flags.contains(IdleLeakFlags::EPD_SPI));
        assert!(!flags.contains(IdleLeakFlags::ADC));

        let report = IdleAuditReport {
            leaks: flags,
            raw_detail: 0x0104,
        };
        assert!(!report.is_clean());
        assert_eq!(
            std::format!("{report}"),
            "idle_audit: LEAKS=[EXT_FLASH,EPD_SPI,DCDC_OFF] (bits=0x0103 raw=0x104)"
        );
    }

    #[test]
    fn nested_guards_control_light_and_deep_sleep() {
        let lock = SleepLock::new();
        assert!(lock.can_light_sleep());
        assert!(lock.can_deep_sleep());

        let g_deep = lock.acquire_no_deep_sleep().unwrap();
        assert!(lock.can_light_sleep());
        assert!(!lock.can_deep_sleep());

        {
            let _g_light = lock.acquire_no_light_sleep().unwrap();
            assert!(!lock.can_light_sleep());
            assert!(!lock.can_deep_sleep());
        }

        // Light lock dropped; deep lock still held.
        assert!(lock.can_light_sleep());
        assert!(!lock.can_deep_sleep());

        drop(g_deep);
        assert!(lock.can_light_sleep());
        assert!(lock.can_deep_sleep());
    }

    #[test]
    fn battery_write_guard_checks_usb_and_chemistry_thresholds() {
        assert!(is_battery_safe_for_write(0, false));
        assert!(is_battery_safe_for_write(2900, true));
        assert!(!is_battery_safe_for_write(3200, false));
        assert!(!is_battery_safe_for_write(3349, false));
        assert!(is_battery_safe_for_write(3350, false));
        assert!(is_battery_safe_for_write(4150, false));

        // Per-chemistry thresholds: healthy LithiumPrimary (2900 mV) and Lifepo4 (3150 mV)
        // are allowed, low LiIon (3200 mV) is blocked, and PowerMode::Usb is always allowed.
        assert!(is_battery_safe_for_write_for(
            2900,
            false,
            CapacityEstimator::LithiumPrimary,
            PowerMode::Battery
        ));
        assert!(!is_battery_safe_for_write_for(
            2619,
            false,
            CapacityEstimator::LithiumPrimary,
            PowerMode::Battery
        ));
        assert!(is_battery_safe_for_write_for(
            3150,
            false,
            CapacityEstimator::Lifepo4,
            PowerMode::Battery
        ));
        assert!(!is_battery_safe_for_write_for(
            2749,
            false,
            CapacityEstimator::Lifepo4,
            PowerMode::Battery
        ));
        assert!(!is_battery_safe_for_write_for(
            3200,
            false,
            CapacityEstimator::LiIon,
            PowerMode::Battery
        ));
        assert!(is_battery_safe_for_write_for(
            2400,
            false,
            CapacityEstimator::LiIon,
            PowerMode::Usb
        ));

        // BoardTelemetry honors PowerOption chemistry & power_mode from apply_config.
        let tel = BoardTelemetry::new();
        let cfg = DevicePowerConfig {
            capacity_estimator: CapacityEstimator::LithiumPrimary as u8,
            power_mode: PowerMode::Battery as u8,
            ..Default::default()
        };
        tel.apply_config(&cfg);
        tel.update_power_direct_mv(2900, false);
        assert!(tel.is_safe_for_write());
        tel.update_power_direct_mv(2600, false);
        assert!(!tel.is_safe_for_write());
        // Active USB VBUS overrides battery cutoff.
        tel.update_power_direct_mv(2600, true);
        assert!(tel.is_safe_for_write());
    }

    #[test]
    fn battery_sampler_policy_suppresses_load_sag_and_smooths_noise() {
        let mut policy = BatterySamplerPolicy::new(5_000, 0, 2);
        assert_eq!(policy.seed_idle_sample(3800, 0), 3800);

        // During an active EPD refresh / TX burst, sagged reading (3100 mV) is rejected.
        assert!(!policy.can_sample_now(1_000, true, 0));
        assert_eq!(policy.record_sample(1_000, 3100), None);
        assert_eq!(policy.ema_mv(), Some(3800));

        // Immediately after load ends at t=2_000 ms, holdoff lasts until t=7_000 ms.
        assert!(!policy.can_sample_now(2_000, false, 1));
        assert_eq!(policy.record_sample(2_500, 3200), None);
        assert_eq!(policy.record_sample(6_999, 3250), None);
        assert_eq!(policy.ema_mv(), Some(3800));

        // At t=7_000 ms holdoff expires; fresh idle-OCV sample is accepted.
        assert!(policy.can_sample_now(7_000, false, 1));
        assert_eq!(policy.record_sample(7_000, 3796), Some(3800));

        // Single-sample ADC spike (3000 mV) is rejected by the 3-point median filter
        // (window [3800, 3796, 3000] -> median 3796, EMA moves 1 mV to 3799 instead of plunging).
        assert_eq!(policy.record_sample(12_000, 3000), Some(3799));

        // Steady gradual discharge (3760 mV) converges smoothly via 1/4 EMA without jitter.
        let s1 = policy.record_sample(17_000, 3760).unwrap();
        let s2 = policy.record_sample(22_000, 3760).unwrap();
        let s3 = policy.record_sample(27_000, 3760).unwrap();
        assert!((3760..3800).contains(&s1));
        assert!(s2 <= s1 && s2 >= 3760);
        assert!(s3 <= s2 && s3 >= 3760);

        // A load that begins and ends between two ticks (load_seq 1 -> 2) still arms holdoff.
        assert!(!policy.can_sample_now(30_000, false, 2));
        assert_eq!(policy.record_sample(34_999, 3150), None);
        assert_eq!(policy.ema_mv(), Some(s3));
        assert!(policy.can_sample_now(35_000, false, 2));
    }

    #[test]
    fn power_latch_button_gates_boot_hold_and_fires_short_and_long() {
        let mut btn = PowerLatchButton::default();
        // Held across boot: must not arm or fire until released.
        for _ in 0..80 {
            assert_eq!(btn.poll(true, 50), PowerButtonAction::None);
            assert!(!btn.is_pressed());
        }
        assert_eq!(btn.poll(false, 50), PowerButtonAction::None);

        // Bounce < 50 ms ignored.
        assert_eq!(btn.poll(true, 25), PowerButtonAction::None);
        assert_eq!(btn.poll(false, 25), PowerButtonAction::None);

        // Short press (100 ms) -> ShortPress on release.
        assert_eq!(btn.poll(true, 50), PowerButtonAction::None);
        assert!(btn.is_pressed());
        assert_eq!(btn.poll(true, 50), PowerButtonAction::None);
        assert_eq!(btn.poll(false, 50), PowerButtonAction::ShortPress);
        assert!(!btn.is_pressed());

        // Long press (>= 3000 ms) -> LongPressShutdown once, no ShortPress on release.
        for _ in 0..59 {
            assert_eq!(btn.poll(true, 50), PowerButtonAction::None);
        }
        assert_eq!(btn.poll(true, 50), PowerButtonAction::LongPressShutdown);
        assert_eq!(btn.poll(true, 50), PowerButtonAction::None);
        assert_eq!(btn.poll(false, 50), PowerButtonAction::None);
    }

    #[test]
    fn adc_ladder_debouncer_filters_glitches_and_applies_hysteresis() {
        static BANDS: [AdcLadderBand; 2] = [
            AdcLadderBand {
                min_raw: 0,
                max_raw: 400,
                button_id: 1,
            },
            AdcLadderBand {
                min_raw: 1000,
                max_raw: 1900,
                button_id: 2,
            },
        ];
        let mut deb = AdcLadderDebouncer::new(&BANDS, 100, 2);

        // Single-sample glitch ignored.
        assert_eq!(deb.update(1450), None);
        assert_eq!(deb.active(), BUTTON_NONE);
        assert_eq!(deb.update(4095), None);

        // Two consecutive samples trigger rising edge.
        assert_eq!(deb.update(1450), None);
        assert_eq!(deb.update(1480), Some(2));
        assert_eq!(deb.active(), 2);

        // Hysteresis keeps button 2 active at 950 (below min_raw 1000, within 100).
        assert_eq!(deb.update(950), None);
        assert_eq!(deb.update(950), None);
        assert_eq!(deb.active(), 2);

        // Two idle samples release.
        assert_eq!(deb.update(4095), None);
        assert_eq!(deb.update(4095), None);
        assert_eq!(deb.active(), BUTTON_NONE);
    }

    #[test]
    fn board_telemetry_and_poller_work_for_digital_and_ladder_boards() {
        let tel = BoardTelemetry::new();
        let cfg = DevicePowerConfig {
            voltage_scaling_factor: 2000,
            device_flags: od_proto::generated::wire_constants::OD_DEVICE_FLAG_PWR_LATCH as u8,
            input_invert: 0x01,
            ..Default::default()
        };
        tel.apply_config(&cfg);
        assert!(tel.has_pwr_latch());
        assert!(tel.input_inverted(0));
        assert!(!tel.input_inverted(1));
        assert_eq!(tel.update_power_from_adc_mv(2100, true), 4200);
        tel.update_temperature_half_c(53);

        static B1: [AdcLadderBand; 1] = [AdcLadderBand {
            min_raw: 0,
            max_raw: 400,
            button_id: 1,
        }];
        static B2: [AdcLadderBand; 1] = [AdcLadderBand {
            min_raw: 1700,
            max_raw: 2650,
            button_id: 6,
        }];
        let mut poller = BoardInputPoller::new(
            PowerLatchButton::default(),
            [
                AdcLadderDebouncer::new(&B1, 100, 2),
                AdcLadderDebouncer::new(&B2, 100, 2),
            ],
            2,
        );

        // Tick 1: release power button (high when inverted), ladder 1 in band (1st sample).
        // Steady USB aux_mask=0x80 at boot must not emit a spurious button_8 press edge.
        let o1 = poller.poll(true, true, [100, 4095], 0x80, 50);
        assert!(!o1.sample_power_now);
        assert!(!o1.pressed_edge);
        assert_eq!(o1.active_mask, 0x80);
        assert_eq!(o1.msd_button_byte, 0x00);
        assert_eq!(o1.ladder_edges, [None, None]);

        // Tick 2: ladder 1 confirms (2nd sample), sample_power_now fires.
        // Expected OpenDisplay MSD byte: button_id=1, press_count=1, pressed=true -> 0x89.
        let o2 = poller.poll(true, true, [100, 4095], 0x80, 50);
        assert!(o2.sample_power_now);
        assert_eq!(o2.ladder_edges, [Some(1), None]);
        assert!(o2.pressed_edge);
        assert_eq!(o2.active_mask, 0x80 | (1 << 1));
        assert_eq!(o2.msd_button_byte, encode_msd_button_byte(1, 1, true));
        tel.update_buttons(o2.msd_button_byte, o2.pressed_edge);

        let snap = tel.snapshot();
        assert_eq!(snap.battery_mv, 4200);
        assert_eq!(snap.temperature_half_c, 53);
        assert!(snap.usb_powered);
        assert_eq!(snap.button_data, encode_msd_button_byte(1, 1, true));
        assert_eq!(snap.loop_counter, 1);

        // Release ladder 1 -> pressed=false, press_count stays 1 -> 0x09.
        let _ = poller.poll(true, true, [4095, 4095], 0x80, 50);
        let rel = poller.poll(true, true, [4095, 4095], 0x80, 50);
        assert!(!rel.pressed_edge);
        assert_eq!(rel.msd_button_byte, encode_msd_button_byte(1, 1, false));

        // Ladder 2 button 6 -> button_id=6, press_count=1, pressed=true -> 0x8E.
        let _ = poller.poll(true, true, [4095, 2200], 0x80, 50);
        let o6 = poller.poll(true, true, [4095, 2200], 0x80, 50);
        assert_eq!(o6.ladder_edges, [None, Some(6)]);
        assert_eq!(o6.msd_button_byte, encode_msd_button_byte(6, 1, true));

        // Digital-only board (N = 0) compiles and polls cleanly.
        let mut digital_only: BoardInputPoller<0> =
            BoardInputPoller::new(PowerLatchButton::default(), [], 1);
        let od = digital_only.poll(true, true, [], 0, 50);
        assert!(od.sample_power_now);
        assert_eq!(od.msd_button_byte, 0x00);

        // Power button press & release emits button_id=0 press_start then press_end.
        let press = digital_only.poll(false, true, [], 0, 50);
        assert!(press.pressed_edge);
        assert_eq!(press.msd_button_byte, encode_msd_button_byte(0, 1, true));
        let tap = digital_only.poll(true, true, [], 0, 50);
        assert_eq!(tap.power_action, PowerButtonAction::ShortPress);
        assert_eq!(tap.msd_button_byte, encode_msd_button_byte(0, 1, false));

        // Aux/USB plug/unplug emits button_id=7 (button_8) press and release.
        let usb_in = digital_only.poll(true, true, [], 0x80, 50);
        assert_eq!(usb_in.msd_button_byte, encode_msd_button_byte(7, 1, true));
        let usb_out = digital_only.poll(true, true, [], 0x00, 50);
        assert_eq!(usb_out.msd_button_byte, encode_msd_button_byte(7, 1, false));
    }

    #[test]
    fn idle_sleep_tracker_enforces_timeout_min_wake_and_stay_awake() {
        let mut tracker = IdleSleepTracker::new();
        // Disabled when sleep_timeout_ms == 0 or deep_sleep_time_seconds == 0.
        assert!(!tracker.tick(10_000, false, 0, 60, 0));
        assert!(!tracker.tick(10_000, false, 4_000, 0, 0));

        let mut tracker = IdleSleepTracker::new();
        // Gated by min_wake_time_seconds even after idle timeout is met.
        assert!(!tracker.tick(5_000, false, 4_000, 60, 10));
        // Activity resets idle_ms, so uptime >= min_wake_ms still waits for a fresh idle window.
        assert!(!tracker.tick(6_000, true, 4_000, 60, 10));
        assert!(!tracker.tick(3_000, false, 4_000, 60, 10));
        assert!(tracker.tick(1_000, false, 4_000, 60, 10));
    }

    #[test]
    fn adaptive_poll_cadence_and_telemetry_write_guard() {
        let mut cadence = AdaptivePollCadence::new(50, 250, 200);
        assert_eq!(cadence.next_interval_ms(false, 100), 50);
        assert_eq!(cadence.next_interval_ms(false, 100), 250);
        assert_eq!(cadence.next_interval_ms(true, 250), 50);
        assert_eq!(cadence.next_interval_ms(false, 50), 50);

        let tel = BoardTelemetry::new();
        assert!(tel.is_safe_for_write()); // unmeasured (0 mV)
        tel.apply_config(&DevicePowerConfig {
            voltage_scaling_factor: 1000,
            ..Default::default()
        });
        tel.update_power_from_adc_mv(3100, false);
        assert!(!tel.is_safe_for_write());
        tel.update_power_from_adc_mv(3100, true);
        assert!(tel.is_safe_for_write());
    }

    #[test]
    fn boot_armed_power_button_and_pending_debounce_boost_catch_first_press() {
        static BANDS: [AdcLadderBand; 1] = [AdcLadderBand {
            min_raw: 0,
            max_raw: 400,
            button_id: 1,
        }];

        // Power button already released at boot fires ShortPress on its very first press
        // without requiring a dummy idle poll first.
        let mut armed = PowerLatchButton::with_initial_pressed(50, 3000, false);
        assert_eq!(armed.poll(true, 25), PowerButtonAction::None);
        assert!(armed.has_pending_activity());
        assert_eq!(armed.poll(true, 25), PowerButtonAction::None);
        assert!(armed.is_pressed());
        assert_eq!(armed.poll(false, 25), PowerButtonAction::ShortPress);

        // Power button held at boot is still gated until released once.
        let mut held_at_boot = PowerLatchButton::with_initial_pressed(50, 3000, true);
        assert_eq!(held_at_boot.poll(true, 3500), PowerButtonAction::None);
        assert!(!held_at_boot.is_pressed());
        assert_eq!(held_at_boot.poll(false, 25), PowerButtonAction::None);
        assert_eq!(held_at_boot.poll(true, 50), PowerButtonAction::None);
        assert_eq!(held_at_boot.poll(false, 25), PowerButtonAction::ShortPress);

        // First candidate sample on a ladder button sets pending_activity immediately so
        // AdaptivePollCadence drops from slow poll (100 ms) back to fast poll (25 ms)
        // before debounce completes.
        let mut poller = BoardInputPoller::new(
            PowerLatchButton::with_initial_pressed(50, 3000, false),
            [AdcLadderDebouncer::new(&BANDS, 100, 2)],
            20,
        );
        let mut cadence = AdaptivePollCadence::new(25, 100, 100);
        // Relax to slow poll.
        assert_eq!(cadence.next_interval_ms(false, 100), 100);

        // Sample 1 of ladder press: not debounced yet, but pending_activity must be true.
        let o1 = poller.poll(true, true, [100], 0, 100);
        assert_eq!(o1.ladder_edges, [None]);
        assert_eq!(o1.active_mask & 0x7F, 0);
        assert!(o1.pending_activity);
        assert_eq!(cadence.next_interval_ms(o1.pending_activity, 100), 25);

        // Sample 2 arrives 25 ms later and confirms the press.
        let o2 = poller.poll(true, true, [100], 0, 25);
        assert_eq!(o2.ladder_edges, [Some(1)]);
        assert!(o2.pressed_edge);
        assert!(o2.pending_activity);
    }

    #[test]
    fn sleep_pin_plan_computes_wake_and_retained_mask() {
        use od_proto::generated::wire_constants as wire;

        let cfg = DevicePowerConfig {
            device_flags: (wire::OD_DEVICE_FLAG_PWR_PIN | wire::OD_DEVICE_FLAG_PWR_LATCH) as u8,
            pwr_pin: 43,
            pwr_pin_2: 13,
            pwr_pin_3: 3,
            sleep_hold_pins: [5, 12, 0, 0, 0, 0, 0, 0],
            sleep_hold_high: 0b01,
            input_pins: [4, 28, 255, 255, 255, 255, 255, 255],
            input_is_used: 0b11,
            input_invert: 0b11,
            input_pullups: 0b11,
            ..Default::default()
        };
        let plan = SleepPinPlan::from_config(&cfg, &[28], 47, false);
        assert!(plan.can_enter_deep_sleep());
        assert_eq!(plan.wake_input_count, 1); // pin 28 reserved -> skipped
        assert_eq!(plan.sleep_hold_count, 2);

        let mask = plan.retained_pin_mask(&[25]);
        for expected in [43u8, 13, 3, 5, 12, 4, 25] {
            assert_ne!(
                mask & (1u64 << expected),
                0,
                "pin {expected} must be retained"
            );
        }
        assert_eq!(
            mask & (1u64 << 28),
            0,
            "reserved unused wake pin 28 should not be retained"
        );

        // No wake inputs, no analog wake, no power latch -> cannot enter deep sleep.
        let no_wake = SleepPinPlan::from_config(&DevicePowerConfig::default(), &[], 47, false);
        assert!(!no_wake.can_enter_deep_sleep());

        // Analog wake alone allows deep sleep.
        let analog_wake = SleepPinPlan::from_config(&DevicePowerConfig::default(), &[], 47, true);
        assert!(analog_wake.can_enter_deep_sleep());

        // Direct VDD battery update sets mV without divider scaling.
        let board = BoardTelemetry::new();
        board.apply_config(&DevicePowerConfig {
            voltage_scaling_factor: 706,
            ..Default::default()
        });
        assert_eq!(board.update_power_direct_mv(3360, false), 3360);
        assert!(board.is_safe_for_write());
        assert_eq!(board.update_power_direct_mv(3150, false), 3150);
        assert!(!board.is_safe_for_write());
    }

    #[test]
    fn leakage_schedule_rotates_arms_only_when_idle() {
        let mut sched = LeakageSchedule::new(LeakageSchedule::DEFAULT_STEP_SECS);
        // Never transitions while busy.
        assert_eq!(sched.maybe_advance(0, false), None);
        // First idle tick applies step 0 (Control) at t = 10 s.
        assert_eq!(
            sched.maybe_advance(10, true),
            Some((0, LeakageArm::Control))
        );
        assert_eq!(sched.transition_uptime_s(), 10);
        // Same step does not re-fire before full step_secs elapses from t = 10 s.
        let step = LeakageSchedule::DEFAULT_STEP_SECS;
        assert_eq!(sched.maybe_advance(10 + step - 1, true), None);

        // Crossing into step 1 while busy defers transition until idle, and the
        // following arm gets a full step_secs from the delayed transition time.
        assert_eq!(sched.maybe_advance(10 + step, false), None);
        assert_eq!(sched.current_step(), 0);
        let delayed_t1 = 10 + step + 45;
        assert_eq!(
            sched.maybe_advance(delayed_t1, true),
            Some((1, LeakageArm::Control))
        );
        assert_eq!(sched.transition_uptime_s(), delayed_t1);
        assert_eq!(sched.maybe_advance(delayed_t1 + step - 1, true), None);

        // Step through remaining arms and verify monotonic step index across cycle wrap.
        let expected = [
            (2u8, LeakageArm::MisoPullUp, true, false),
            (3, LeakageArm::Control, false, false),
            (4, LeakageArm::BusyPullDown, false, true),
            (5, LeakageArm::Control, false, false),
            (6, LeakageArm::Both, true, true),
            (7, LeakageArm::Control, false, false),
            (8, LeakageArm::Control, false, false),
        ];
        let mut cur_t = delayed_t1;
        for (exp_step, exp_arm, miso_pu, busy_pd) in expected {
            cur_t += step;
            assert_eq!(sched.maybe_advance(cur_t, true), Some((exp_step, exp_arm)));
            assert_eq!(sched.current_step(), exp_step);
            assert_eq!(sched.current_arm(), exp_arm);
            assert_eq!(exp_arm.miso_pull_up(), miso_pu);
            assert_eq!(exp_arm.busy_pull_down(), busy_pd);
        }
    }

    #[test]
    fn od185_board_telemetry_battery_policy_helpers_holdoff_during_epd_and_ip_load() {
        let tel = BoardTelemetry::new();
        tel.update_power_direct_mv(4000, false);

        let mut policy = BatterySamplerPolicy::new(5_000, 0, 2);
        tel.seed_battery_policy(&mut policy);

        // Idle initially -> sampling allowed.
        assert!(tel.can_sample_battery_now(&mut policy, 1_000));

        // EPD refresh active -> sampling blocked; sagged reading is ignored and last settled mV
        // is preserved while `usb_powered` still updates.
        tel.set_epd_refresh_active(true);
        assert!(!tel.can_sample_battery_now(&mut policy, 2_000));
        assert_eq!(
            tel.record_battery_sample(&mut policy, 3500, 2_000, true),
            Some(4000)
        );
        assert_eq!(tel.snapshot().battery_mv, 4000);
        assert!(tel.snapshot().usb_powered);

        // EPD refresh ends -> post-load settling holdoff blocks sampling for 5_000 ms.
        tel.set_epd_refresh_active(false);
        assert!(!tel.can_sample_battery_now(&mut policy, 2_500));
        assert!(!tel.can_sample_battery_now(&mut policy, 7_499));
        assert!(tel.can_sample_battery_now(&mut policy, 7_500));

        // IP transfer active -> also blocks sampling and triggers holdoff on end.
        tel.set_ip_transfer_active(true);
        assert!(!tel.can_sample_battery_now(&mut policy, 8_000));
        tel.set_ip_transfer_active(false);
        assert!(!tel.can_sample_battery_now(&mut policy, 10_000));
        assert!(tel.can_sample_battery_now(&mut policy, 15_000));

        let settled = tel.record_battery_sample(&mut policy, 3960, 15_000, false);
        assert!(settled.is_some());
        assert_eq!(tel.snapshot().battery_mv, settled.unwrap());
        assert!(!tel.snapshot().usb_powered);
    }

    #[test]
    fn dormant_peripheral_enforces_initial_sleep_raii_wake_and_wake_on_drop() {
        use core::sync::atomic::{AtomicUsize, Ordering};

        struct FakeHw {
            awake: bool,
            wakes: usize,
            sleeps: usize,
        }

        struct StandardHooks;
        impl PeripheralDormancy<FakeHw> for StandardHooks {
            fn enter_dormant(hw: &mut FakeHw) {
                hw.awake = false;
                hw.sleeps += 1;
            }
            fn wake(hw: &mut FakeHw) {
                hw.awake = true;
                hw.wakes += 1;
            }
        }

        let mut p = DormantPeripheral::<FakeHw, StandardHooks>::new(FakeHw {
            awake: true,
            wakes: 0,
            sleeps: 0,
        });
        assert!(p.is_dormant());
        assert!(!p.inner_ref().awake);
        assert_eq!(p.inner_ref().sleeps, 1);
        assert_eq!(p.inner_ref().wakes, 0);

        {
            let mut active = p.acquire();
            assert!(active.awake);
            assert_eq!(active.wakes, 1);
            active.awake = true;
        }
        assert!(p.is_dormant());
        assert!(!p.inner_ref().awake);
        assert_eq!(p.inner_ref().sleeps, 2);

        // Verify WAKE_ON_DROP wakes dormant peripheral before inner Drop runs.
        static DROPPED_AWAKE: AtomicUsize = AtomicUsize::new(0);
        struct DropCheckedHw {
            awake: bool,
        }
        impl Drop for DropCheckedHw {
            fn drop(&mut self) {
                if self.awake {
                    DROPPED_AWAKE.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
        struct WakeOnDropHooks;
        impl PeripheralDormancy<DropCheckedHw> for WakeOnDropHooks {
            const WAKE_ON_DROP: bool = true;
            fn enter_dormant(hw: &mut DropCheckedHw) {
                hw.awake = false;
            }
            fn wake(hw: &mut DropCheckedHw) {
                hw.awake = true;
            }
        }
        {
            let p2 = DormantPeripheral::<DropCheckedHw, WakeOnDropHooks>::new(DropCheckedHw {
                awake: true,
            });
            assert!(p2.is_dormant());
            assert!(!p2.inner_ref().awake);
        }
        assert_eq!(DROPPED_AWAKE.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn resolve_power_off_preserves_pending_command_across_simultaneous_short_press() {
        let with_latch = crate::config::DevicePowerConfig {
            device_flags: od_proto::generated::wire_constants::OD_DEVICE_FLAG_PWR_LATCH as u8,
            ..Default::default()
        };
        let without_latch = crate::config::DevicePowerConfig::default();

        let telemetry = BoardTelemetry::new();
        telemetry.apply_config(&with_latch);
        telemetry.request_power_off();

        // Simultaneous ShortPress must NOT consume or discard pending CMD_POWER_OFF.
        assert_eq!(
            telemetry.resolve_power_off(PowerButtonAction::ShortPress),
            None
        );
        assert!(telemetry.is_power_off_requested());

        // Active BLE connection or heavy load must likewise preserve pending CMD_POWER_OFF.
        telemetry.set_ble_connected(true);
        assert_eq!(telemetry.resolve_power_off(PowerButtonAction::None), None);
        assert!(telemetry.is_power_off_requested());
        telemetry.set_ble_connected(false);

        telemetry.set_ble_transfer_active(true);
        assert_eq!(telemetry.resolve_power_off(PowerButtonAction::None), None);
        assert!(telemetry.is_power_off_requested());
        telemetry.set_ble_transfer_active(false);

        // Missing power latch must not consume pending CMD_POWER_OFF either.
        telemetry.apply_config(&without_latch);
        assert_eq!(telemetry.resolve_power_off(PowerButtonAction::None), None);
        assert!(telemetry.is_power_off_requested());
        telemetry.apply_config(&with_latch);

        // Once idle on a subsequent tick, CMD_POWER_OFF is consumed and fires exactly once.
        assert_eq!(
            telemetry.resolve_power_off(PowerButtonAction::None),
            Some(PowerOffReason::Command)
        );
        assert!(!telemetry.is_power_off_requested());
        assert_eq!(telemetry.resolve_power_off(PowerButtonAction::None), None);

        // LongPressShutdown takes precedence when power latch is present.
        assert_eq!(
            telemetry.resolve_power_off(PowerButtonAction::LongPressShutdown),
            Some(PowerOffReason::LongPress)
        );
    }

    #[test]
    fn deep_sleep_request_roundtrips_indefinite_and_timed_override() {
        let telemetry = BoardTelemetry::new();
        assert!(!telemetry.is_deep_sleep_requested());
        assert_eq!(telemetry.take_deep_sleep_requested(), None);

        telemetry.request_deep_sleep(None);
        assert!(telemetry.is_deep_sleep_requested());
        assert_eq!(telemetry.take_deep_sleep_requested(), Some(None));
        assert!(!telemetry.is_deep_sleep_requested());

        let wake = core::num::NonZeroU32::new(86_400);
        telemetry.request_deep_sleep(wake);
        assert!(telemetry.is_deep_sleep_requested());
        assert_eq!(telemetry.take_deep_sleep_requested(), Some(wake));
        assert_eq!(telemetry.take_deep_sleep_requested(), None);

        telemetry.request_deep_sleep(wake);
        telemetry.clear_deep_sleep_requested();
        assert!(!telemetry.is_deep_sleep_requested());
    }

    #[test]
    fn evaluate_deep_sleep_enforces_disabled_power_mode_short_floor_and_rtc_cycle_retention() {
        use crate::control::{
            DeepSleepAck, DeepSleepCycleStatus, DeepSleepError, DeepSleepRequest,
        };
        use core::num::{NonZeroU16, NonZeroU32};
        use od_proto::generated::wire_constants::PowerMode;

        let telemetry = BoardTelemetry::new();
        let mut cfg = DevicePowerConfig {
            power_mode: PowerMode::Battery as u8,
            deep_sleep_time_seconds: 0,
            ..DevicePowerConfig::default()
        };
        telemetry.apply_config(&cfg);
        telemetry.update_usb_powered(false);

        // P1-3: deep_sleep_time_seconds == 0 must reject BOTH short (even with override)
        // and extended forms with Disabled.
        assert_eq!(
            telemetry.evaluate_deep_sleep(DeepSleepRequest::Short {
                wake_seconds: NonZeroU16::new(1),
            }),
            Err(DeepSleepError::Disabled)
        );
        assert_eq!(
            telemetry.evaluate_deep_sleep(DeepSleepRequest::Short { wake_seconds: None }),
            Err(DeepSleepError::Disabled)
        );
        assert_eq!(
            telemetry.evaluate_deep_sleep(DeepSleepRequest::Extended {
                first_seconds: NonZeroU32::new(600),
                cycle_seconds: NonZeroU32::new(3600),
                persist: false,
            }),
            Err(DeepSleepError::Disabled)
        );
        assert!(!telemetry.is_deep_sleep_requested());

        // P1-3: non-Battery power_mode (including unset 0 and unknown wire values)
        // must reject with NotBattery even when USB is absent.
        cfg.deep_sleep_time_seconds = 300;
        for raw_mode in [0u8, PowerMode::Usb as u8, PowerMode::Solar as u8, 99u8] {
            cfg.power_mode = raw_mode;
            telemetry.apply_config(&cfg);
            assert_eq!(
                telemetry.evaluate_deep_sleep(DeepSleepRequest::Short {
                    wake_seconds: NonZeroU16::new(120),
                }),
                Err(DeepSleepError::NotBattery)
            );
            assert_eq!(
                telemetry.evaluate_deep_sleep(DeepSleepRequest::Short { wake_seconds: None }),
                Err(DeepSleepError::NotBattery)
            );
        }

        // P1-3: Battery mode with USB present rejects with NotBattery.
        cfg.power_mode = PowerMode::Battery as u8;
        telemetry.apply_config(&cfg);
        telemetry.update_usb_powered(true);
        assert_eq!(
            telemetry.evaluate_deep_sleep(DeepSleepRequest::Short {
                wake_seconds: NonZeroU16::new(120),
            }),
            Err(DeepSleepError::NotBattery)
        );
        telemetry.update_usb_powered(false);

        // P1-2 (R2): Configured deep_sleep_time_seconds < 60 is also clamped to the 60 s floor
        // for short-form default sleep (`00 53` / `00 53 00 00`), extended default sleep, and
        // idle deep-sleep fallback (`effective_deep_sleep_cycle_seconds`).
        cfg.deep_sleep_time_seconds = 1;
        telemetry.apply_config(&cfg);
        assert_eq!(telemetry.effective_deep_sleep_cycle_seconds(), 60);
        assert_eq!(
            telemetry.evaluate_deep_sleep(DeepSleepRequest::Short { wake_seconds: None }),
            Ok((DeepSleepAck::Short, None))
        );
        assert_eq!(
            telemetry.take_deep_sleep_requested(),
            Some(NonZeroU32::new(60))
        );
        assert_eq!(
            telemetry.evaluate_deep_sleep(DeepSleepRequest::Extended {
                first_seconds: None,
                cycle_seconds: None,
                persist: false,
            }),
            Ok((
                DeepSleepAck::Extended {
                    status: DeepSleepCycleStatus::Rtc,
                    cycle_seconds: 60,
                },
                None,
            ))
        );
        assert_eq!(
            telemetry.take_deep_sleep_requested(),
            Some(NonZeroU32::new(60))
        );

        // Restore 300 s configured cycle for remaining tests.
        cfg.deep_sleep_time_seconds = 300;
        telemetry.apply_config(&cfg);

        // P1-3: Short-form wake_seconds < 60 is clamped to the 60 s floor.
        assert_eq!(
            telemetry.evaluate_deep_sleep(DeepSleepRequest::Short {
                wake_seconds: NonZeroU16::new(1),
            }),
            Ok((DeepSleepAck::Short, None))
        );
        assert_eq!(
            telemetry.take_deep_sleep_requested(),
            Some(NonZeroU32::new(60))
        );
        assert_eq!(
            telemetry.evaluate_deep_sleep(DeepSleepRequest::Short {
                wake_seconds: NonZeroU16::new(59),
            }),
            Ok((DeepSleepAck::Short, None))
        );
        assert_eq!(
            telemetry.take_deep_sleep_requested(),
            Some(NonZeroU32::new(60))
        );

        // P1-2: Extended non-persist retains recurring cycle (3600) while sleeping first (600).
        assert_eq!(
            telemetry.evaluate_deep_sleep(DeepSleepRequest::Extended {
                first_seconds: NonZeroU32::new(600),
                cycle_seconds: NonZeroU32::new(3600),
                persist: false,
            }),
            Ok((
                DeepSleepAck::Extended {
                    status: DeepSleepCycleStatus::Rtc,
                    cycle_seconds: 3600,
                },
                Some(NonZeroU32::new(3600)),
            ))
        );
        assert_eq!(
            telemetry.take_deep_sleep_requested(),
            Some(NonZeroU32::new(600))
        );
        assert_eq!(telemetry.effective_deep_sleep_cycle_seconds(), 3600);

        // P1-2: Extended non-persist with cycle == 0 keeps current RTC cycle (3600) and
        // returns `Rtc` (NOT `Unchanged`, which upstream reserves for equal-value PERSIST).
        assert_eq!(
            telemetry.evaluate_deep_sleep(DeepSleepRequest::Extended {
                first_seconds: NonZeroU32::new(120),
                cycle_seconds: None,
                persist: false,
            }),
            Ok((
                DeepSleepAck::Extended {
                    status: DeepSleepCycleStatus::Rtc,
                    cycle_seconds: 3600,
                },
                None,
            ))
        );
        assert_eq!(
            telemetry.take_deep_sleep_requested(),
            Some(NonZeroU32::new(120))
        );

        // P1-2: PERSIST with a different cycle returns PersistFailed and leaves state untouched.
        assert_eq!(
            telemetry.evaluate_deep_sleep(DeepSleepRequest::Extended {
                first_seconds: NonZeroU32::new(600),
                cycle_seconds: NonZeroU32::new(900),
                persist: true,
            }),
            Err(DeepSleepError::PersistFailed)
        );
        assert!(!telemetry.is_deep_sleep_requested());
        assert_eq!(telemetry.effective_deep_sleep_cycle_seconds(), 3600);

        // P1-2: PERSIST with an equal cycle (300 == configured) returns Unchanged without
        // writing flash and clears the prior RTC override.
        assert_eq!(
            telemetry.evaluate_deep_sleep(DeepSleepRequest::Extended {
                first_seconds: None,
                cycle_seconds: NonZeroU32::new(300),
                persist: true,
            }),
            Ok((
                DeepSleepAck::Extended {
                    status: DeepSleepCycleStatus::Unchanged,
                    cycle_seconds: 300,
                },
                Some(None),
            ))
        );
        assert_eq!(
            telemetry.take_deep_sleep_requested(),
            Some(NonZeroU32::new(300))
        );
        assert_eq!(telemetry.effective_deep_sleep_cycle_seconds(), 300);
    }
}
