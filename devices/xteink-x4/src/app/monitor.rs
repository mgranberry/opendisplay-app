//! Board monitor task, input/ladder polling, wake hooks, and deep-sleep entry for Xteink X4.

use embassy_futures::select::{select3, Either3};
use embassy_time::{Duration, Instant, Timer};
use esp_hal::analog::adc::{Adc, AdcCalCurve, AdcPin};
use esp_hal::gpio::{Input, Output};
use esp_hal::peripherals::{ADC1, GPIO0, GPIO1, GPIO2, GPIO3, GPIO4, TIMG0, TSENS};
use esp_hal::timer::timg::Wdt;
use esp_hal::tsens::{Config as TsensConfig, TemperatureSensor};
use esp_rtos::sleep::DeepSleep;
use od_device::config::MAX_DIGITAL_INPUTS;
use od_device::power::{
    encode_msd_button_byte, AdaptivePollCadence, AdcLadderBand, AdcLadderDebouncer,
    BatterySamplerPolicy, BoardInputPoller, IdleSleepTracker, PowerButtonAction, PowerLatchButton,
    SleepPinPlan, MSD_BUTTON_PRESS_COUNT_MASK,
};
use od_device::wake_hooks::{HookOutcome, HookSpec, WakePhase, WakeQueue, WakeScheduler};

use crate::app;
use crate::reset_log;
#[cfg(feature = "sleep-diagnostics")]
use crate::sleep_diagnostics;

pub(crate) const WDT_TIMEOUT_SECS: u64 = 120;
const WDT_FEED_INTERVAL_SECS: u64 = 30;

const HOOK_WDT: u8 = 0;
const HOOK_BATTERY: u8 = 1;
const HOOK_TEMP: u8 = 2;
#[cfg(feature = "calibrated-guard")]
const HOOK_RC_CAL: u8 = 3;

const WAKE_BUDGET_US: u32 = 2_500;
const BLE_SAFETY_MARGIN_US: u32 = 3_000;
const HOOK_HEADROOM_US: u32 = 3_500;
#[cfg(feature = "calibrated-guard")]
const RC_CAL_HEADROOM_US: u32 = 5_000;
const OPPORTUNISTIC_EARLY_WINDOW_MS: u32 = 5_000;

static WAKE_QUEUE: embassy_sync::blocking_mutex::Mutex<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    core::cell::RefCell<WakeQueue>,
> = embassy_sync::blocking_mutex::Mutex::new(core::cell::RefCell::new(WakeQueue::new()));

static WAKE_OPPORTUNITY: embassy_sync::signal::Signal<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    (),
> = embassy_sync::signal::Signal::new();

/// Signal `board_monitor_task` that the CPU is already awake (e.g., at the tail
/// of a BLE disconnect or EPD refresh) so due/queued hooks can piggyback before
/// returning to light sleep.
pub fn notify_wake_opportunity() {
    WAKE_OPPORTUNITY.signal(());
}

/// Queue a registered hook ID to run on the next quiet wake (callable from any task).
#[allow(dead_code)]
pub fn enqueue_wake_hook(id: u8) -> bool {
    WAKE_QUEUE.lock(|q| q.borrow_mut().enqueue(id))
}

const BUTTON_POLL_INTERVAL: Duration = Duration::from_millis(25);
const BUTTON_FAST_POLL_MS: u32 = 25;
#[cfg_attr(not(feature = "sleep-diagnostics"), allow(dead_code))]
pub(crate) const BUTTON_SLOW_POLL_MS: u32 = 250;
const BUTTON_BOOST_MS: u32 = 5_000;
const POWER_SAMPLE_INTERVAL_MS: u32 = 30_000;
const LADDER_HYSTERESIS: u16 = 100;
const LADDER_DEBOUNCE_SAMPLES: u8 = 2;
/// Above highest button band (`3750`) + hysteresis (`100`) so idle polls take 1 ADC sample.
const LADDER_IDLE_FAST_THRESHOLD: u16 = 3900;

/// Calibrated ESP32-C3 `ADC1` battery-sense pin resolved dynamically from `PowerOption.battery_sense_pin`
/// (any of `GPIO0..=GPIO4`), falling back to X4's `GPIO0` when unconfigured.
pub(crate) enum Esp32c3BattAdcPin {
    Gpio0(AdcPin<GPIO0<'static>, ADC1<'static>, AdcCalCurve<ADC1<'static>>>),
    Gpio1(AdcPin<GPIO1<'static>, ADC1<'static>, AdcCalCurve<ADC1<'static>>>),
    Gpio2(AdcPin<GPIO2<'static>, ADC1<'static>, AdcCalCurve<ADC1<'static>>>),
    Gpio3(AdcPin<GPIO3<'static>, ADC1<'static>, AdcCalCurve<ADC1<'static>>>),
    Gpio4(AdcPin<GPIO4<'static>, ADC1<'static>, AdcCalCurve<ADC1<'static>>>),
}

impl Esp32c3BattAdcPin {
    pub(crate) async fn read_mv(
        &mut self,
        adc: &mut Adc<'static, ADC1<'static>, esp_hal::Async>,
        enable: Option<&mut Output<'static>>,
        enable_inverted: bool,
    ) -> Option<u16> {
        match self {
            Self::Gpio0(pin) => {
                od_esp32::adc::read_averaged_with_optional_enable_async(
                    adc,
                    pin,
                    enable,
                    enable_inverted,
                )
                .await
            }
            Self::Gpio1(pin) => {
                od_esp32::adc::read_averaged_with_optional_enable_async(
                    adc,
                    pin,
                    enable,
                    enable_inverted,
                )
                .await
            }
            Self::Gpio2(pin) => {
                od_esp32::adc::read_averaged_with_optional_enable_async(
                    adc,
                    pin,
                    enable,
                    enable_inverted,
                )
                .await
            }
            Self::Gpio3(pin) => {
                od_esp32::adc::read_averaged_with_optional_enable_async(
                    adc,
                    pin,
                    enable,
                    enable_inverted,
                )
                .await
            }
            Self::Gpio4(pin) => {
                od_esp32::adc::read_averaged_with_optional_enable_async(
                    adc,
                    pin,
                    enable,
                    enable_inverted,
                )
                .await
            }
        }
    }
}

pub(crate) struct ExtraDigitalButton {
    pub(crate) id: u8,
    pub(crate) pin: Input<'static>,
    pub(crate) inverted: bool,
    pub(crate) pressed: bool,
    pub(crate) count: u8,
}

const BTN_RIGHT: u8 = 1;
const BTN_LEFT: u8 = 2;
const BTN_CONFIRM: u8 = 3;
const BTN_BACK: u8 = 4;
const BTN_DOWN: u8 = 5;
const BTN_UP: u8 = 6;

/// Measured Xteink X4 GPIO 1 ladder raw ADC counts: Right=3-4, Left=1476-1479, Confirm=2666, Back=3496-3497, Idle=4095.
static LADDER1_BANDS: [AdcLadderBand; 4] = [
    AdcLadderBand {
        min_raw: 0,
        max_raw: 400,
        button_id: BTN_RIGHT,
    },
    AdcLadderBand {
        min_raw: 1000,
        max_raw: 1900,
        button_id: BTN_LEFT,
    },
    AdcLadderBand {
        min_raw: 2200,
        max_raw: 3050,
        button_id: BTN_CONFIRM,
    },
    AdcLadderBand {
        min_raw: 3100,
        max_raw: 3750,
        button_id: BTN_BACK,
    },
];

/// Measured Xteink X4 GPIO 2 ladder raw ADC counts: Down=3-5, Up=2206-2211, Idle=4095.
static LADDER2_BANDS: [AdcLadderBand; 2] = [
    AdcLadderBand {
        min_raw: 0,
        max_raw: 400,
        button_id: BTN_DOWN,
    },
    AdcLadderBand {
        min_raw: 1700,
        max_raw: 2650,
        button_id: BTN_UP,
    },
];

fn ladder_btn_name(id: u8) -> &'static str {
    match id {
        BTN_RIGHT => "Right",
        BTN_LEFT => "Left",
        BTN_CONFIRM => "Confirm",
        BTN_BACK => "Back",
        BTN_DOWN => "Down",
        BTN_UP => "Up",
        _ => "Unknown",
    }
}

// The HAL powers TSENS down when the driver drops. Keep only the peripheral
// handle between readings so the sensor does not stay enabled for a minute.
pub(crate) fn sample_temperature(tsens: TSENS<'_>) {
    match TemperatureSensor::new(tsens, TsensConfig::default()) {
        Ok(mut sensor) => {
            app::TELEMETRY.update_temperature_half_c(od_esp32::tsens::read_half_c(&mut sensor));
        }
        Err(err) => esp_println::println!("TSENS init failed: {:?}", err),
    }
}

pub(crate) struct BoardMonitorInputs {
    pub(crate) adc1: Option<Adc<'static, ADC1<'static>, esp_hal::Async>>,
    pub(crate) batt_pin: Option<Esp32c3BattAdcPin>,
    pub(crate) batt_en: Option<Output<'static>>,
    pub(crate) batt_inverted: bool,
    pub(crate) l1_pin: Option<AdcPin<GPIO1<'static>, ADC1<'static>>>,
    pub(crate) l2_pin: Option<AdcPin<GPIO2<'static>, ADC1<'static>>>,
    pub(crate) usb_sense: Option<Input<'static>>,
    pub(crate) usb_wake_lock: od_esp32::power::UsbWakeLock,
    pub(crate) pwr_btn: Option<Input<'static>>,
    pub(crate) pwr_latch: Option<Output<'static>>,
    pub(crate) sd_cs: Option<Output<'static>>,
    pub(crate) epd_sleep_hold_pins: [u8; 4],
    pub(crate) epd_sleep_hold_len: usize,
    pub(crate) extra_buttons: [Option<ExtraDigitalButton>; MAX_DIGITAL_INPUTS],
    pub(crate) extra_button_count: usize,
    pub(crate) sleep_plan: SleepPinPlan,
    #[cfg(feature = "calibrated-guard")]
    pub(crate) sleep_clock: od_device::power::SleepClockState,
    pub(crate) deep_sleep: DeepSleep,
    pub(crate) tsens: TSENS<'static>,
    pub(crate) wdt: Wdt<TIMG0<'static>>,
}

fn register_hooks(
    #[cfg(feature = "calibrated-guard")] sleep_clock: &od_device::power::SleepClockState,
) -> WakeScheduler<8> {
    // Pack as many due/queued hooks as fit within WAKE_BUDGET_US while
    // keeping at least BLE_SAFETY_MARGIN_US before the next BLE guard.
    let mut hooks: WakeScheduler<8> = WakeScheduler::new(WAKE_BUDGET_US, BLE_SAFETY_MARGIN_US);
    let _ = hooks.register(HookSpec {
        id: HOOK_WDT,
        priority: 255,
        phase: WakePhase::PostWake,
        interval_ms: (WDT_FEED_INTERVAL_SECS as u32) * 1_000,
        budget_us: 100,
        min_ble_headroom_us: 0,
        max_overruns: 0,
    });
    #[cfg(feature = "calibrated-guard")]
    let _ = od_device::power::SleepClockPolicy::register_rc_cal_hook(
        sleep_clock,
        &mut hooks,
        HOOK_RC_CAL,
        200,
        200,
        RC_CAL_HEADROOM_US,
    );
    let _ = hooks.register(HookSpec {
        id: HOOK_BATTERY,
        priority: 128,
        phase: WakePhase::PostWake,
        interval_ms: POWER_SAMPLE_INTERVAL_MS,
        budget_us: 500,
        min_ble_headroom_us: HOOK_HEADROOM_US,
        max_overruns: 0,
    });
    let _ = hooks.register(HookSpec {
        id: HOOK_TEMP,
        priority: 96,
        phase: WakePhase::PostWake,
        interval_ms: (od_device::power::TEMPERATURE_INTERVAL_SECS as u32) * 1_000,
        budget_us: 500,
        min_ble_headroom_us: HOOK_HEADROOM_US,
        max_overruns: 0,
    });
    hooks
}

#[embassy_executor::task]
pub(crate) async fn board_monitor_task(inputs: BoardMonitorInputs) {
    let BoardMonitorInputs {
        mut adc1,
        mut batt_pin,
        mut batt_en,
        batt_inverted,
        mut l1_pin,
        mut l2_pin,
        usb_sense,
        mut usb_wake_lock,
        mut pwr_btn,
        pwr_latch,
        sd_cs,
        epd_sleep_hold_pins,
        epd_sleep_hold_len,
        mut extra_buttons,
        extra_button_count,
        sleep_plan,
        #[cfg(feature = "calibrated-guard")]
        sleep_clock,
        deep_sleep,
        mut tsens,
        mut wdt,
    } = inputs;
    let epd_hold_slice = &epd_sleep_hold_pins[..epd_sleep_hold_len];
    let pwr_inverted_boot = app::TELEMETRY.input_inverted(0);
    let pwr_pressed_at_boot = pwr_btn.as_ref().is_some_and(|btn| {
        if pwr_inverted_boot {
            btn.is_low()
        } else {
            btn.is_high()
        }
    });
    let mut poller = BoardInputPoller::new(
        PowerLatchButton::with_initial_pressed(
            od_device::power::PWR_LATCH_DEBOUNCE_MS,
            od_device::power::PWR_LATCH_SHUTDOWN_MS,
            pwr_pressed_at_boot,
        ),
        [
            AdcLadderDebouncer::new(&LADDER1_BANDS, LADDER_HYSTERESIS, LADDER_DEBOUNCE_SAMPLES),
            AdcLadderDebouncer::new(&LADDER2_BANDS, LADDER_HYSTERESIS, LADDER_DEBOUNCE_SAMPLES),
        ],
        POWER_SAMPLE_INTERVAL_MS,
    );
    let mut idle_sleep = IdleSleepTracker::new();
    let mut battery_policy = BatterySamplerPolicy::default();
    app::TELEMETRY.seed_battery_policy(&mut battery_policy);
    let mut prev_usb = usb_sense.as_ref().is_some_and(Input::is_high);
    let mut cadence =
        AdaptivePollCadence::new(BUTTON_FAST_POLL_MS, BUTTON_SLOW_POLL_MS, BUTTON_BOOST_MS);
    #[cfg_attr(not(feature = "sleep-diagnostics"), allow(unused_assignments))]
    let mut poll_ms = BUTTON_FAST_POLL_MS;
    let mut hooks = register_hooks(
        #[cfg(feature = "calibrated-guard")]
        &sleep_clock,
    );
    #[cfg(feature = "sleep-diagnostics")]
    let mut sleep_reporter = sleep_diagnostics::Reporter::new(
        #[cfg(feature = "calibrated-guard")]
        sleep_clock,
    );
    #[cfg(feature = "margin-shadow")]
    let mut previous_usb = usb_sense.as_ref().is_some_and(Input::is_high);
    let mut first_poll = true;
    let mut last_tick = Instant::now();
    let mut next_poll_at = last_tick;
    let mut usb_crash_flush_at_ms =
        prev_usb.then_some((last_tick.as_millis() as u32).wrapping_add(1_500));

    loop {
        let opportunistic = if first_poll {
            first_poll = false;
            last_tick = Instant::now();
            false
        } else {
            let btn_edge = async {
                if let Some(btn) = pwr_btn.as_mut() {
                    btn.wait_for_any_edge().await;
                } else {
                    core::future::pending::<()>().await;
                }
            };
            matches!(
                select3(Timer::at(next_poll_at), btn_edge, WAKE_OPPORTUNITY.wait()).await,
                Either3::Third(())
            )
        };
        let prev_msd = od_device::control::build_msd_payload_from(app::current_msd_telemetry());
        let now_ms = Instant::now().as_millis() as u32;
        #[cfg(feature = "calibrated-guard")]
        {
            let cal_busy = usb_sense.as_ref().is_some_and(Input::is_high)
                || app::TELEMETRY.is_any_transfer_active();
            let _ = od_device::power::SleepClockPolicy::sync_rc_cal_hook(
                sleep_reporter.clock(),
                &mut hooks,
                HOOK_RC_CAL,
                Instant::now().as_micros(),
                opportunistic,
                cal_busy,
                esp_hal::clock::cpu_clock().as_mhz() == 80,
            );
        }
        WAKE_QUEUE.lock(|q| hooks.drain_queue(&mut q.borrow_mut()));
        #[cfg(feature = "sleep-diagnostics")]
        let ble_headroom_us =
            esp_radio::ble::od_until_guard_us().map(|us| u32::try_from(us).unwrap_or(u32::MAX));
        #[cfg(not(feature = "sleep-diagnostics"))]
        let ble_headroom_us = None;
        let plan = if opportunistic {
            hooks.plan_opportunistic(now_ms, ble_headroom_us, OPPORTUNISTIC_EARLY_WINDOW_MS)
        } else {
            hooks.plan_wake(now_ms, ble_headroom_us)
        };

        let (usb_high, button_stay_awake, button_pending, dt_ms) = if opportunistic {
            (
                usb_sense.as_ref().is_some_and(Input::is_high),
                false,
                false,
                0,
            )
        } else {
            let dt_ms = {
                let now = Instant::now();
                let elapsed = u32::try_from(now.saturating_duration_since(last_tick).as_millis())
                    .unwrap_or(u32::MAX);
                last_tick = now;
                elapsed
            };

            #[cfg(feature = "sleep-diagnostics")]
            let probe_start = Instant::now();
            #[cfg(feature = "calibrated-guard")]
            let rc_cal = if plan.overlap.contains(HOOK_RC_CAL)
                && !(usb_sense.as_ref().is_some_and(Input::is_high)
                    || app::TELEMETRY.is_any_transfer_active())
            {
                let start = Instant::now();
                sleep_reporter.begin_measurement().map(|conv| (conv, start))
            } else {
                None
            };
            let l1_raw = match (adc1.as_mut(), l1_pin.as_mut()) {
                (Some(adc), Some(pin)) => {
                    od_esp32::adc::read_ladder_async(adc, pin, LADDER_IDLE_FAST_THRESHOLD)
                        .await
                        .unwrap_or(4095)
                }
                _ => 4095,
            };
            let l2_raw = match (adc1.as_mut(), l2_pin.as_mut()) {
                (Some(adc), Some(pin)) => {
                    od_esp32::adc::read_ladder_async(adc, pin, LADDER_IDLE_FAST_THRESHOLD)
                        .await
                        .unwrap_or(4095)
                }
                _ => 4095,
            };
            #[cfg(feature = "calibrated-guard")]
            {
                let completed_us = if let Some((conversion, start)) = rc_cal {
                    sleep_reporter.finish_measurement(conversion);
                    Some(u32::try_from(start.elapsed().as_micros()).unwrap_or(u32::MAX))
                } else {
                    None
                };
                od_device::power::SleepClockPolicy::finish_rc_cal_hook(
                    sleep_reporter.clock(),
                    &mut hooks,
                    &plan.overlap,
                    HOOK_RC_CAL,
                    now_ms,
                    completed_us,
                );
            }
            let pwr_inverted = app::TELEMETRY.input_inverted(0);
            let usb_high = usb_sense.as_ref().is_some_and(Input::is_high);
            usb_wake_lock.sync(usb_high);
            #[cfg(feature = "margin-shadow")]
            {
                if usb_high && !previous_usb {
                    sleep_reporter.dump_shadow();
                }
                previous_usb = usb_high;
            }
            let usb_aux = if usb_high { 0x80 } else { 0 };
            let pwr_level_high = pwr_btn.as_ref().map_or(pwr_inverted, |btn| btn.is_high());
            let outcome = poller.poll(
                pwr_level_high,
                pwr_inverted,
                [l1_raw, l2_raw],
                usb_aux,
                dt_ms,
            );

            #[cfg(feature = "sleep-diagnostics")]
            sleep_reporter.record(sleep_diagnostics::Probe::Button, probe_start);
            let shutdown_req = app::TELEMETRY.take_power_off_requested();
            match outcome.power_action {
                PowerButtonAction::ShortPress => esp_println::println!("btn=Power(short)"),
                PowerButtonAction::LongPressShutdown if app::TELEMETRY.has_pwr_latch() => {
                    esp_println::println!("btn=Power(3s shutdown)");
                    if let Some(btn) = pwr_btn.as_ref() {
                        while if app::TELEMETRY.input_inverted(0) {
                            btn.is_low()
                        } else {
                            btn.is_high()
                        } {
                            wdt.feed();
                            Timer::after(BUTTON_POLL_INTERVAL).await;
                        }
                    }
                    od_esp32::power::power_off_latch(
                        pwr_latch,
                        pwr_btn,
                        &sleep_plan,
                        epd_hold_slice,
                        deep_sleep,
                    );
                }
                _ if shutdown_req && app::TELEMETRY.has_pwr_latch() => {
                    esp_println::println!("cmd=CMD_POWER_OFF");
                    od_esp32::power::power_off_latch(
                        pwr_latch,
                        pwr_btn,
                        &sleep_plan,
                        epd_hold_slice,
                        deep_sleep,
                    );
                }
                _ => {}
            }

            if let Some(id) = outcome.ladder_edges[0] {
                esp_println::println!("btn={} raw={}", ladder_btn_name(id), l1_raw);
                if id == BTN_CONFIRM {
                    app::CLAIM_WINDOW.open();
                    esp_println::println!(
                        "sec2: claim mode opened ({}s) via Confirm button",
                        app::CLAIM_WINDOW.remaining_s()
                    );
                }
            }
            if let Some(id) = outcome.ladder_edges[1] {
                esp_println::println!("btn={} raw={}", ladder_btn_name(id), l2_raw);
            }

            let mut msd_btn_byte = outcome.msd_button_byte;
            let mut extra_pressed = false;
            for btn in extra_buttons[..extra_button_count].iter_mut().flatten() {
                let active = btn.pin.is_high() ^ btn.inverted;
                if active != btn.pressed {
                    btn.pressed = active;
                    if active {
                        btn.count = btn.count.wrapping_add(1u8) & MSD_BUTTON_PRESS_COUNT_MASK;
                        if btn.id == 0 {
                            app::CLAIM_WINDOW.open();
                        }
                    }
                    msd_btn_byte = encode_msd_button_byte(btn.id, btn.count, active) | usb_aux;
                }
                extra_pressed |= btn.pressed;
            }

            app::TELEMETRY.update_buttons(msd_btn_byte, outcome.pressed_edge || extra_pressed);
            #[cfg(feature = "sleep-diagnostics")]
            sleep_reporter.update(poll_ms == BUTTON_FAST_POLL_MS);
            (
                usb_high,
                outcome.pressed_edge || extra_pressed,
                outcome.pending_activity || extra_pressed,
                dt_ms,
            )
        };

        let after_buttons_msd =
            od_device::control::build_msd_payload_from(app::current_msd_telemetry());

        for &hook_id in plan.post_wake.as_slice() {
            #[cfg(feature = "sleep-diagnostics")]
            if !hooks.is_exempt(hook_id) {
                let required = u64::from(hooks.required_headroom_us(hook_id));
                if esp_radio::ble::od_until_guard_us().is_some_and(|us| us < required) {
                    hooks.record_headroom_skip(hook_id, now_ms);
                    continue;
                }
            }
            let hook_start = Instant::now();
            let outcome = match hook_id {
                HOOK_WDT => {
                    wdt.feed();
                    HookOutcome::Completed
                }
                HOOK_BATTERY => {
                    let sample_now_ms = Instant::now().as_millis();
                    if !app::TELEMETRY.can_sample_battery_now(&mut battery_policy, sample_now_ms) {
                        app::TELEMETRY.update_usb_powered(usb_high);
                        HookOutcome::Completed
                    } else if let (Some(adc), Some(pin)) = (adc1.as_mut(), batt_pin.as_mut()) {
                        let res = pin.read_mv(adc, batt_en.as_mut(), batt_inverted).await;
                        if let Some(adc_mv) = res {
                            let scaled_mv = app::TELEMETRY.scale_adc_mv(adc_mv);
                            let settled_mv = app::TELEMETRY.record_battery_sample(
                                &mut battery_policy,
                                scaled_mv,
                                sample_now_ms,
                                usb_high,
                            );
                            #[cfg(feature = "sleep-diagnostics")]
                            if let Some(mv) = settled_mv {
                                esp_hal::rtc_cntl::sleep::od_trace::battery(mv);
                            }
                            #[cfg(not(feature = "sleep-diagnostics"))]
                            let _ = settled_mv;
                            #[cfg(feature = "sleep-diagnostics")]
                            sleep_reporter.record(sleep_diagnostics::Probe::Battery, hook_start);
                            HookOutcome::Completed
                        } else {
                            HookOutcome::Error
                        }
                    } else {
                        app::TELEMETRY.update_usb_powered(usb_high);
                        HookOutcome::Completed
                    }
                }
                HOOK_TEMP => {
                    sample_temperature(tsens.reborrow());
                    #[cfg(feature = "sleep-diagnostics")]
                    sleep_reporter.record(sleep_diagnostics::Probe::Temperature, hook_start);
                    HookOutcome::Completed
                }
                _ => hooks.callback(hook_id).map_or(HookOutcome::None, |cb| cb()),
            };
            let elapsed_us = u32::try_from(hook_start.elapsed().as_micros()).unwrap_or(u32::MAX);
            hooks.record_completion(hook_id, now_ms, elapsed_us, outcome);
        }
        if usb_high != prev_usb {
            prev_usb = usb_high;
            usb_crash_flush_at_ms = usb_high.then_some(now_ms.wrapping_add(1_500));
            #[cfg(feature = "wifi")]
            app::notify_wifi_power_changed();
        }
        if usb_high {
            if let Some(due_ms) = usb_crash_flush_at_ms {
                if now_ms.wrapping_sub(due_ms) < 0x8000_0000 {
                    usb_crash_flush_at_ms = None;
                    reset_log::flush_latched_panic_to_usb();
                }
            }
        }
        let final_msd = od_device::control::build_msd_payload_from(app::current_msd_telemetry());
        if after_buttons_msd != prev_msd {
            app::notify_msd_changed();
        } else if final_msd != prev_msd {
            app::notify_ble_msd_changed();
        }
        if opportunistic {
            continue;
        }

        let stay_awake = usb_high
            || button_stay_awake
            || app::TELEMETRY.is_ble_connected()
            || app::TELEMETRY.is_any_transfer_active();
        let cpu_boost = usb_high
            || button_stay_awake
            || button_pending
            || app::TELEMETRY.is_any_transfer_active();
        #[cfg(feature = "dynamic-cpu-clock")]
        od_esp32::power::set_awake_cpu_speed(cpu_boost);

        if idle_sleep.tick(
            dt_ms,
            stay_awake,
            app::TELEMETRY.sleep_timeout_ms(),
            app::TELEMETRY.deep_sleep_time_seconds(),
            app::TELEMETRY.min_wake_time_seconds(),
        ) {
            esp_println::println!("entering deep sleep");
            od_esp32::power::enter_timed_deep_sleep(
                pwr_latch,
                sd_cs,
                pwr_btn,
                &sleep_plan,
                epd_hold_slice,
                deep_sleep,
                app::TELEMETRY.deep_sleep_time_seconds(),
            );
        }
        poll_ms = cadence.next_interval_ms(cpu_boost, dt_ms);
        #[cfg(feature = "calibrated-guard")]
        let delay_ms = sleep_reporter.idle_delay(
            poll_ms,
            usb_sense.as_ref().is_some_and(Input::is_high)
                || app::TELEMETRY.is_any_transfer_active(),
        );
        #[cfg(not(feature = "calibrated-guard"))]
        let delay_ms = poll_ms;
        next_poll_at = Instant::now() + Duration::from_millis(u64::from(delay_ms));
    }
}
