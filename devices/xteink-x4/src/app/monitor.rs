//! Board monitor task, input/ladder polling, wake hooks, and deep-sleep entry for Xteink X4.

use core::cell::RefCell;
use core::num::NonZeroU64;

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
    BatteryAutoCalibrator, BoardInputPoller, IdleSleepTracker, PowerButtonAction, PowerLatchButton,
    PowerOffReason, ScalingUnit, SleepPinPlan, MSD_BUTTON_PRESS_COUNT_MASK,
};
use od_esp32::hypnos::runner::{
    run_adc_guarded, run_battery_ocv_guarded, wait_for_wake_or_opportunity, WakeTrigger,
};
use od_esp32::miser::battery::{BatterySamplerPolicy, DEFAULT_POST_LOAD_HOLDOFF_MS};
use od_esp32::miser::dormant::IdleAuditReport as HandoffIdleAudit;
use od_esp32::miser::handoff::{Ready, StatelessReady, WakeAccess};
use od_esp32::miser::sleep_lock::{DeepSleepWakeContext, SleepLock};
use od_esp32::miser::wake_hooks::{HookSpec, WakePhase, WakePlan, WakeQueue, WakeScheduler};

use crate::app;
use crate::reset_log;
#[cfg(feature = "sleep-diagnostics")]
use crate::sleep_diagnostics;

pub(crate) const WDT_TIMEOUT_SECS: u64 = 120;
const WDT_FEED_INTERVAL_MS: u32 = 30_000;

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
    RefCell<WakeQueue>,
> = embassy_sync::blocking_mutex::Mutex::new(RefCell::new(WakeQueue::new()));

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
    pub(crate) async fn read_raw_mv(
        &mut self,
        adc: &mut Adc<'static, ADC1<'static>, esp_hal::Async>,
    ) -> Option<u16> {
        match self {
            Self::Gpio0(pin) => od_esp32::adc::read_averaged_async(adc, pin).await,
            Self::Gpio1(pin) => od_esp32::adc::read_averaged_async(adc, pin).await,
            Self::Gpio2(pin) => od_esp32::adc::read_averaged_async(adc, pin).await,
            Self::Gpio3(pin) => od_esp32::adc::read_averaged_async(adc, pin).await,
            Self::Gpio4(pin) => od_esp32::adc::read_averaged_async(adc, pin).await,
        }
    }

    pub(crate) async fn read_mv(
        &mut self,
        adc: &mut Adc<'static, ADC1<'static>, esp_hal::Async>,
        enable: Option<&mut Output<'static>>,
        enable_inverted: bool,
    ) -> Option<u16> {
        macro_rules! sample {
            ($pin:expr) => {
                od_esp32::adc::read_averaged_with_optional_enable_async(
                    adc,
                    $pin,
                    enable,
                    enable_inverted,
                )
                .await
            };
        }
        match self {
            Self::Gpio0(pin) => sample!(pin),
            Self::Gpio1(pin) => sample!(pin),
            Self::Gpio2(pin) => sample!(pin),
            Self::Gpio3(pin) => sample!(pin),
            Self::Gpio4(pin) => sample!(pin),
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

#[inline]
fn live_ble_headroom_us() -> Option<u32> {
    #[cfg(feature = "sleep-diagnostics")]
    {
        esp_radio::ble::od_until_guard_us().map(|us| u32::try_from(us).unwrap_or(u32::MAX))
    }
    #[cfg(not(feature = "sleep-diagnostics"))]
    {
        None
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
    pub(crate) charger_cfg: od_device::config::ChargerConfig,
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

struct MonitorSensors {
    adc1: Option<Adc<'static, ADC1<'static>, esp_hal::Async>>,
    charger_cfg: od_device::config::ChargerConfig,
    batt_pin: Option<Esp32c3BattAdcPin>,
    batt_en: Option<Output<'static>>,
    batt_inverted: bool,
    l1_pin: Option<AdcPin<GPIO1<'static>, ADC1<'static>>>,
    l2_pin: Option<AdcPin<GPIO2<'static>, ADC1<'static>>>,
    usb_sense: Option<Input<'static>>,
    usb_wake_lock: od_esp32::power::UsbWakeLock,
    extra_buttons: [Option<ExtraDigitalButton>; MAX_DIGITAL_INPUTS],
    extra_button_count: usize,
    tsens: TSENS<'static>,
    wdt: Wdt<TIMG0<'static>>,
}

impl MonitorSensors {
    fn usb_high(&self) -> bool {
        self.usb_sense.as_ref().is_some_and(Input::is_high)
    }
}

struct MonitorState {
    poller: BoardInputPoller<2>,
    idle_sleep: IdleSleepTracker,
    battery_policy: BatterySamplerPolicy,
    auto_cal: BatteryAutoCalibrator,
    cadence: AdaptivePollCadence,
    hooks: WakeScheduler<8>,
    poll_ms: u32,
    prev_usb: bool,
    first_poll: bool,
    last_tick: Instant,
    next_poll_at: Instant,
    usb_crash_flush_at_ms: Option<u32>,
    #[cfg(feature = "sleep-diagnostics")]
    sleep_reporter: sleep_diagnostics::Reporter,
    #[cfg(feature = "margin-shadow")]
    previous_usb: bool,
}

struct PollSnapshot {
    usb_high: bool,
    stay_awake: bool,
    pending: bool,
    dt_ms: u32,
}

enum PollOutcome {
    Continue(PollSnapshot),
    PowerOff(PowerOffReason),
}

enum SleepDecision {
    DeepSleep(Option<core::num::NonZeroU32>),
    NextPoll(Instant),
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
        interval_ms: WDT_FEED_INTERVAL_MS,
        budget_us: 100,
        min_radio_headroom_us: 0,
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
        min_radio_headroom_us: HOOK_HEADROOM_US,
        max_overruns: 0,
    });
    let _ = hooks.register(HookSpec {
        id: HOOK_TEMP,
        priority: 96,
        phase: WakePhase::PostWake,
        interval_ms: (od_device::power::TEMPERATURE_INTERVAL_SECS as u32) * 1_000,
        budget_us: 500,
        min_radio_headroom_us: HOOK_HEADROOM_US,
        max_overruns: 0,
    });
    hooks
}

fn build_monitor_state(
    pwr_btn: Option<&Input<'static>>,
    prev_usb: bool,
    #[cfg(feature = "calibrated-guard")] sleep_clock: od_device::power::SleepClockState,
) -> MonitorState {
    let pwr_inverted_boot = app::TELEMETRY.input_inverted(0);
    let pwr_pressed_at_boot = pwr_btn.is_some_and(|btn| btn.is_high() ^ pwr_inverted_boot);
    // WakeScheduler owns the 30 s cadence (+ 5 s opportunistic early window), so
    // `min_interval_ms = 0` lets opportunistic wakes sample without being blocked.
    let mut battery_policy = BatterySamplerPolicy::new(DEFAULT_POST_LOAD_HOLDOFF_MS, 0, 2);
    app::TELEMETRY.seed_battery_policy(&mut battery_policy);
    // ESP32-C3 ADC1 has no internal silicon VDD channel; `resolve_batt_adc` binds only
    // external GPIO0..=GPIO4 (falling back to X4's external 2:1 divider on GPIO0).
    let auto_cal = BatteryAutoCalibrator::new(&app::TELEMETRY, ScalingUnit::StandardMilli, false);
    let hooks = register_hooks(
        #[cfg(feature = "calibrated-guard")]
        &sleep_clock,
    );
    let now = Instant::now();
    MonitorState {
        poller: BoardInputPoller::new(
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
        ),
        idle_sleep: IdleSleepTracker::new(),
        battery_policy,
        auto_cal,
        cadence: AdaptivePollCadence::new(
            BUTTON_FAST_POLL_MS,
            BUTTON_SLOW_POLL_MS,
            BUTTON_BOOST_MS,
        ),
        hooks,
        poll_ms: BUTTON_FAST_POLL_MS,
        prev_usb,
        first_poll: true,
        last_tick: now,
        next_poll_at: now,
        usb_crash_flush_at_ms: prev_usb.then_some((now.as_millis() as u32).wrapping_add(1_500)),
        #[cfg(feature = "sleep-diagnostics")]
        sleep_reporter: sleep_diagnostics::Reporter::new(
            #[cfg(feature = "calibrated-guard")]
            sleep_clock,
        ),
        #[cfg(feature = "margin-shadow")]
        previous_usb: prev_usb,
    }
}

async fn wait_for_wake(state: &mut MonitorState, pwr_btn: &mut Option<Input<'static>>) -> bool {
    if state.first_poll {
        state.first_poll = false;
        state.last_tick = Instant::now();
        return false;
    }
    let btn_edge = async {
        if let Some(btn) = pwr_btn.as_mut() {
            btn.wait_for_any_edge().await;
        } else {
            core::future::pending::<()>().await;
        }
    };
    matches!(
        wait_for_wake_or_opportunity(state.next_poll_at, btn_edge, WAKE_OPPORTUNITY.wait()).await,
        WakeTrigger::RadioOpportunity
    )
}

fn sync_and_plan_hooks(
    state: &mut MonitorState,
    now_ms: u64,
    opportunistic: bool,
    #[cfg(feature = "calibrated-guard")] usb_high: bool,
) -> WakePlan<8> {
    #[cfg(feature = "calibrated-guard")]
    let rc_mask = {
        let cal_busy = usb_high || app::TELEMETRY.is_heavy_load_active();
        od_device::power::SleepClockPolicy::rc_cal_wake_mask(
            state.sleep_reporter.clock(),
            HOOK_RC_CAL,
            Instant::now().as_micros(),
            opportunistic,
            cal_busy,
            esp_hal::clock::cpu_clock().as_mhz() == 80,
        )
    };
    #[cfg(not(feature = "calibrated-guard"))]
    let rc_mask = 0u32;
    WAKE_QUEUE.lock(|q| state.hooks.drain_queue(&mut q.borrow_mut()));
    let ble_headroom_us = live_ble_headroom_us();
    if opportunistic {
        state.hooks.plan_opportunistic(
            now_ms,
            rc_mask,
            ble_headroom_us,
            OPPORTUNISTIC_EARLY_WINDOW_MS,
        )
    } else {
        state.hooks.plan_wake(now_ms, rc_mask, ble_headroom_us)
    }
}

async fn read_ladder_or_idle<PIN: esp_hal::analog::adc::AdcChannel>(
    adc: Option<&mut Adc<'static, ADC1<'static>, esp_hal::Async>>,
    pin: Option<&mut AdcPin<PIN, ADC1<'static>>>,
) -> u16 {
    let (Some(adc), Some(pin)) = (adc, pin) else {
        return 4095;
    };
    od_esp32::adc::read_ladder_async(adc, pin, LADDER_IDLE_FAST_THRESHOLD)
        .await
        .unwrap_or(4095)
}

async fn read_ladders_with_rc_cal(
    access: &WakeAccess<'_>,
    sensors: &mut MonitorSensors,
    #[cfg(feature = "calibrated-guard")] state: &mut MonitorState,
    #[cfg(feature = "calibrated-guard")] plan: &WakePlan<8>,
    #[cfg(feature = "calibrated-guard")] now_ms: u64,
) -> (u16, u16) {
    #[cfg(feature = "calibrated-guard")]
    let rc_cal = if plan.overlap.contains(HOOK_RC_CAL)
        && !(sensors.usb_high() || app::TELEMETRY.is_heavy_load_active())
    {
        let start = Instant::now();
        state
            .sleep_reporter
            .begin_measurement()
            .map(|conv| (conv, start))
    } else {
        None
    };
    // Hold `NoLightSleep` strictly around the SAR ADC conversions so auto light-sleep
    // stays enabled between polls and during EPD init/refresh in sibling tasks.
    let (l1_raw, l2_raw) = run_adc_guarded(access, async {
        let l1 = read_ladder_or_idle(sensors.adc1.as_mut(), sensors.l1_pin.as_mut()).await;
        let l2 = read_ladder_or_idle(sensors.adc1.as_mut(), sensors.l2_pin.as_mut()).await;
        (l1, l2)
    })
    .await
    .unwrap_or((4095, 4095));
    #[cfg(feature = "calibrated-guard")]
    {
        let completed_us = rc_cal.map(|(conversion, start)| {
            state.sleep_reporter.finish_measurement(conversion);
            u32::try_from(start.elapsed().as_micros()).unwrap_or(u32::MAX)
        });
        od_device::power::SleepClockPolicy::finish_rc_cal_hook(
            state.sleep_reporter.clock(),
            &mut state.hooks,
            &plan.overlap,
            HOOK_RC_CAL,
            now_ms,
            completed_us,
        );
    }
    (l1_raw, l2_raw)
}

fn handle_ladder_edges(ladder_edges: [Option<u8>; 2], l1_raw: u16, l2_raw: u16) {
    if let Some(id) = ladder_edges[0] {
        esp_println::println!("btn={} raw={}", ladder_btn_name(id), l1_raw);
        if id == BTN_CONFIRM {
            app::CLAIM_WINDOW.open();
            esp_println::println!(
                "sec2: claim mode opened ({}s) via Confirm button",
                app::CLAIM_WINDOW.remaining_s()
            );
        }
    }
    if let Some(id) = ladder_edges[1] {
        esp_println::println!("btn={} raw={}", ladder_btn_name(id), l2_raw);
    }
}

fn poll_extra_buttons(
    extra_buttons: &mut [Option<ExtraDigitalButton>],
    mut msd_btn_byte: u8,
    usb_aux: u8,
) -> (u8, bool) {
    let mut extra_pressed = false;
    for btn in extra_buttons.iter_mut().flatten() {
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
    (msd_btn_byte, extra_pressed)
}

async fn poll_buttons_and_ladders(
    access: &WakeAccess<'_>,
    sensors: &mut MonitorSensors,
    pwr_btn: Option<&Input<'static>>,
    state: &mut MonitorState,
    #[cfg(feature = "calibrated-guard")] plan: &WakePlan<8>,
    #[cfg(feature = "calibrated-guard")] now_ms: u64,
) -> PollOutcome {
    let now = Instant::now();
    let dt_ms = u32::try_from(now.saturating_duration_since(state.last_tick).as_millis())
        .unwrap_or(u32::MAX);
    state.last_tick = now;

    #[cfg(feature = "sleep-diagnostics")]
    let probe_start = Instant::now();
    let (l1_raw, l2_raw) = read_ladders_with_rc_cal(
        access,
        sensors,
        #[cfg(feature = "calibrated-guard")]
        state,
        #[cfg(feature = "calibrated-guard")]
        plan,
        #[cfg(feature = "calibrated-guard")]
        now_ms,
    )
    .await;

    let pwr_inverted = app::TELEMETRY.input_inverted(0);
    let usb_high = sensors.usb_high();
    sensors.usb_wake_lock.sync(usb_high);
    #[cfg(feature = "margin-shadow")]
    {
        if usb_high && !state.previous_usb {
            state.sleep_reporter.dump_shadow();
        }
        state.previous_usb = usb_high;
    }
    let usb_aux = if usb_high { 0x80 } else { 0 };
    let pwr_level_high = pwr_btn.map_or(pwr_inverted, Input::is_high);
    let outcome = state.poller.poll(
        pwr_level_high,
        pwr_inverted,
        [l1_raw, l2_raw],
        usb_aux,
        dt_ms,
    );

    #[cfg(feature = "sleep-diagnostics")]
    state
        .sleep_reporter
        .record(sleep_diagnostics::Probe::Button, probe_start);
    if outcome.power_action == PowerButtonAction::ShortPress {
        esp_println::println!("btn=Power(short)");
    }
    if let Some(reason) = app::TELEMETRY.resolve_power_off(outcome.power_action) {
        return PollOutcome::PowerOff(reason);
    }

    handle_ladder_edges(outcome.ladder_edges, l1_raw, l2_raw);
    let (msd_btn_byte, extra_pressed) = poll_extra_buttons(
        &mut sensors.extra_buttons[..sensors.extra_button_count],
        outcome.msd_button_byte,
        usb_aux,
    );
    app::TELEMETRY.update_buttons(msd_btn_byte, outcome.pressed_edge || extra_pressed);
    #[cfg(feature = "sleep-diagnostics")]
    state
        .sleep_reporter
        .update(state.poll_ms == BUTTON_FAST_POLL_MS);

    PollOutcome::Continue(PollSnapshot {
        usb_high,
        stay_awake: outcome.pressed_edge || extra_pressed,
        pending: outcome.pending_activity || extra_pressed,
        dt_ms,
    })
}

#[allow(clippy::too_many_arguments)]
async fn enter_power_off(
    reason: PowerOffReason,
    ready: &mut StatelessReady<'_>,
    pwr_latch: Option<Output<'static>>,
    pwr_btn: Option<Input<'static>>,
    wdt: &mut Wdt<TIMG0<'static>>,
    sleep_plan: &SleepPinPlan,
    epd_hold_slice: &[u8],
    deep_sleep: DeepSleep,
) -> ! {
    match reason {
        PowerOffReason::LongPress => {
            esp_println::println!("btn=Power(3s shutdown)");
            if let Some(btn) = pwr_btn.as_ref() {
                let inverted = app::TELEMETRY.input_inverted(0);
                while btn.is_high() ^ inverted {
                    wdt.feed();
                    Timer::after(BUTTON_POLL_INTERVAL).await;
                }
            }
        }
        PowerOffReason::Command => esp_println::println!("cmd=CMD_POWER_OFF"),
    }
    let ctx = DeepSleepWakeContext {
        max_wake_pin: od_esp32::power::ESP_MAX_RTC_GPIO_PIN,
        timer_wake_capable: true,
        timer_armed: false,
        autonomous_subsys_awake: false,
        allow_power_latch_shutdown: true,
    };
    let prepared = match ready.prepare_shutdown(sleep_plan, ctx, HandoffIdleAudit::default()) {
        Ok(prepared) => prepared,
        Err(err) => {
            esp_println::println!("power off refused ({:?}); rebooting", err);
            od_esp32::power::reboot();
        }
    };
    app::control::store_rtc_deep_sleep_cycle(None);
    match od_esp32::power::power_off_latch(pwr_latch, pwr_btn, prepared, epd_hold_slice, deep_sleep)
    {
        Ok(never) => match never {},
        Err(err) => {
            esp_println::println!("power off latch failed ({:?}); rebooting", err);
            od_esp32::power::reboot();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn enter_deep_sleep(
    override_wake_seconds: Option<core::num::NonZeroU32>,
    ready: &mut StatelessReady<'_>,
    pwr_latch: Option<Output<'static>>,
    sd_cs: Option<Output<'static>>,
    pwr_btn: Option<Input<'static>>,
    sleep_plan: &SleepPinPlan,
    epd_hold_slice: &[u8],
    deep_sleep: DeepSleep,
) -> ! {
    esp_println::println!("entering deep sleep");
    let sleep_secs = override_wake_seconds
        .map(core::num::NonZeroU32::get)
        .unwrap_or_else(|| app::TELEMETRY.effective_deep_sleep_cycle_seconds());
    let wake_after_ms = NonZeroU64::new(u64::from(sleep_secs) * 1_000);
    let ctx = DeepSleepWakeContext::wakeable(
        od_esp32::power::ESP_MAX_RTC_GPIO_PIN,
        true,
        wake_after_ms.is_some(),
        false,
    );
    let prepared = match ready.prepare(sleep_plan, ctx, HandoffIdleAudit::default(), wake_after_ms)
    {
        Ok(prepared) => prepared,
        Err(err) => {
            esp_println::println!("deep sleep prepare refused ({:?}); rebooting", err);
            od_esp32::power::reboot();
        }
    };
    match od_esp32::power::enter_timed_deep_sleep(
        pwr_latch,
        sd_cs,
        pwr_btn,
        prepared,
        epd_hold_slice,
        deep_sleep,
    ) {
        Ok(never) => match never {},
        Err(err) => {
            esp_println::println!("deep sleep refused ({:?}); rebooting", err);
            od_esp32::power::reboot();
        }
    }
}

#[inline]
fn is_ble_silent_across_sample(pre_headroom: Option<u32>, post_headroom: Option<u32>) -> bool {
    #[cfg(feature = "sleep-diagnostics")]
    {
        // `od_until_guard_us()` returns `None` while the BLE modem is awake (`CHIP_WAKE_AT_US == 0`)
        // and `Some(us)` while asleep in modem-sleep. Requiring `post <= pre` proves the modem
        // remained continuously asleep in the same sleep window across the entire ADC burst.
        matches!(
            (pre_headroom, post_headroom),
            (Some(pre), Some(post)) if pre >= HOOK_HEADROOM_US && post > 0 && post <= pre
        )
    }
    #[cfg(not(feature = "sleep-diagnostics"))]
    {
        let _ = (pre_headroom, post_headroom);
        !app::TELEMETRY.is_ble_connected()
    }
}

async fn sample_battery_hook(
    access: &WakeAccess<'_>,
    sensors: &mut MonitorSensors,
    state: &mut MonitorState,
    usb_high: bool,
    #[cfg(feature = "sleep-diagnostics")] hook_start: Instant,
) -> bool {
    let (Some(adc), Some(pin)) = (sensors.adc1.as_mut(), sensors.batt_pin.as_mut()) else {
        app::TELEMETRY.update_usb_powered(usb_high);
        return true;
    };
    let batt_en = &mut sensors.batt_en;
    let batt_inverted = sensors.batt_inverted;
    let settle = if batt_en.is_some() {
        Duration::from_millis(2)
    } else {
        Duration::from_ticks(0)
    };
    // Revalidates live `(load_active, load_seq)` before enabling the divider, after
    // settling, and after ADC read, while holding `NoLightSleep` strictly across the sample.
    let mut raw_adc_mv: Option<u16> = None;
    let mut radio_silent = false;
    let sampled = run_battery_ocv_guarded(
        access,
        &mut state.battery_policy,
        || {
            (
                app::TELEMETRY.is_heavy_load_active(),
                app::TELEMETRY.heavy_load_seq(),
            )
        },
        settle,
        |on| {
            if let Some(en) = batt_en.as_mut() {
                od_esp32::power::set_power_pin(en, on, batt_inverted);
            }
        },
        async {
            let pre_headroom = live_ble_headroom_us();
            let pre_quiet =
                !app::TELEMETRY.is_ble_connected() && !app::TELEMETRY.is_heavy_load_active();
            pin.read_raw_mv(adc).await.map(|mv| {
                let post_headroom = live_ble_headroom_us();
                let post_quiet =
                    !app::TELEMETRY.is_ble_connected() && !app::TELEMETRY.is_heavy_load_active();
                raw_adc_mv = Some(mv);
                radio_silent = pre_quiet
                    && post_quiet
                    && is_ble_silent_across_sample(pre_headroom, post_headroom);
                state.auto_cal.scale_pin_mv(&app::TELEMETRY, mv)
            })
        },
    )
    .await;
    let charge_state = od_esp32::power::read_charge_state(sensors.charger_cfg, usb_high);
    let now_secs = u32::try_from(Instant::now().as_secs()).unwrap_or(u32::MAX);
    let Some(final_mv) = state.auto_cal.commit_ocv_sample(
        &app::TELEMETRY,
        &mut state.battery_policy,
        now_secs,
        raw_adc_mv,
        sampled.map_err(|_| ()),
        usb_high,
        charge_state,
        radio_silent,
    ) else {
        return true;
    };
    #[cfg(feature = "sleep-diagnostics")]
    {
        esp_hal::rtc_cntl::sleep::od_trace::battery(final_mv);
        state
            .sleep_reporter
            .record(sleep_diagnostics::Probe::Battery, hook_start);
    }
    #[cfg(not(feature = "sleep-diagnostics"))]
    let _ = final_mv;
    true
}

async fn run_due_hooks(
    access: &WakeAccess<'_>,
    sensors: &mut MonitorSensors,
    state: &mut MonitorState,
    post_wake: &[u8],
    now_ms: u64,
    usb_high: bool,
) {
    for &hook_id in post_wake {
        #[cfg(feature = "sleep-diagnostics")]
        {
            let required = state.hooks.required_headroom_us(hook_id);
            if required > 0 && live_ble_headroom_us().is_some_and(|us| us < required) {
                let _ = state.hooks.record_headroom_skip(hook_id, now_ms);
                continue;
            }
        }
        let hook_start = Instant::now();
        let completed = match hook_id {
            HOOK_WDT => {
                sensors.wdt.feed();
                true
            }
            HOOK_BATTERY => {
                sample_battery_hook(
                    access,
                    sensors,
                    state,
                    usb_high,
                    #[cfg(feature = "sleep-diagnostics")]
                    hook_start,
                )
                .await
            }
            HOOK_TEMP => {
                sample_temperature(sensors.tsens.reborrow());
                #[cfg(feature = "sleep-diagnostics")]
                state
                    .sleep_reporter
                    .record(sleep_diagnostics::Probe::Temperature, hook_start);
                true
            }
            _ => false,
        };
        let elapsed_us = u32::try_from(hook_start.elapsed().as_micros()).unwrap_or(u32::MAX);
        let _ = state
            .hooks
            .record_completion_with_status(hook_id, now_ms, elapsed_us, completed);
    }
}

fn update_usb_crash_flush(usb_high: bool, state: &mut MonitorState, now_ms: u32) {
    if usb_high != state.prev_usb {
        state.prev_usb = usb_high;
        state.usb_crash_flush_at_ms = usb_high.then_some(now_ms.wrapping_add(1_500));
        #[cfg(feature = "wifi")]
        app::notify_wifi_power_changed();
    }
    let Some(due_ms) = state.usb_crash_flush_at_ms else {
        return;
    };
    if usb_high && now_ms.wrapping_sub(due_ms) < 0x8000_0000 {
        state.usb_crash_flush_at_ms = None;
        reset_log::flush_latched_panic_to_usb();
    }
}

fn maybe_enter_deep_sleep(
    snap: &PollSnapshot,
    state: &mut MonitorState,
    #[cfg(feature = "calibrated-guard")] usb_high: bool,
) -> SleepDecision {
    let stay_awake = snap.usb_high
        || snap.stay_awake
        || app::TELEMETRY.is_ble_connected()
        || app::TELEMETRY.is_heavy_load_active();
    let cpu_boost =
        snap.usb_high || snap.stay_awake || snap.pending || app::TELEMETRY.is_heavy_load_active();
    #[cfg(feature = "dynamic-cpu-clock")]
    od_esp32::power::set_awake_cpu_speed(cpu_boost);

    if !stay_awake {
        if let Some(override_secs) = app::TELEMETRY.take_deep_sleep_requested() {
            return SleepDecision::DeepSleep(override_secs);
        }
    } else if snap.usb_high {
        app::TELEMETRY.clear_deep_sleep_requested();
    }

    if state.idle_sleep.tick(
        snap.dt_ms,
        stay_awake,
        app::TELEMETRY.sleep_timeout_ms(),
        app::TELEMETRY.deep_sleep_time_seconds(),
        app::TELEMETRY.min_wake_time_seconds(),
    ) {
        return SleepDecision::DeepSleep(None);
    }

    state.poll_ms = state.cadence.next_interval_ms(cpu_boost, snap.dt_ms);
    #[cfg(feature = "calibrated-guard")]
    let delay_ms = state.sleep_reporter.idle_delay(
        state.poll_ms,
        usb_high || app::TELEMETRY.is_heavy_load_active(),
    );
    #[cfg(not(feature = "calibrated-guard"))]
    let delay_ms = state.poll_ms;
    SleepDecision::NextPoll(Instant::now() + Duration::from_millis(u64::from(delay_ms)))
}

#[embassy_executor::task]
pub(crate) async fn board_monitor_task(inputs: BoardMonitorInputs) {
    let BoardMonitorInputs {
        adc1,
        charger_cfg,
        batt_pin,
        batt_en,
        batt_inverted,
        l1_pin,
        l2_pin,
        usb_sense,
        usb_wake_lock,
        mut pwr_btn,
        pwr_latch,
        sd_cs,
        epd_sleep_hold_pins,
        epd_sleep_hold_len,
        extra_buttons,
        extra_button_count,
        sleep_plan,
        #[cfg(feature = "calibrated-guard")]
        sleep_clock,
        deep_sleep,
        tsens,
        wdt,
    } = inputs;
    let epd_hold_slice = &epd_sleep_hold_pins[..epd_sleep_hold_len];
    let mut sensors = MonitorSensors {
        adc1,
        charger_cfg,
        batt_pin,
        batt_en,
        batt_inverted,
        l1_pin,
        l2_pin,
        usb_sense,
        usb_wake_lock,
        extra_buttons,
        extra_button_count,
        tsens,
        wdt,
    };
    let mut state = build_monitor_state(
        pwr_btn.as_ref(),
        sensors.usb_high(),
        #[cfg(feature = "calibrated-guard")]
        sleep_clock,
    );
    let mut sleep_lock = SleepLock::new();
    let mut ready = Ready::boot_stateless(&mut sleep_lock);

    loop {
        let opportunistic = wait_for_wake(&mut state, &mut pwr_btn).await;
        let prev_msd = od_device::control::build_msd_payload_from(app::current_msd_telemetry());
        let now_ms = Instant::now().as_millis();
        let plan = sync_and_plan_hooks(
            &mut state,
            now_ms,
            opportunistic,
            #[cfg(feature = "calibrated-guard")]
            sensors.usb_high(),
        );

        let snap = if opportunistic {
            PollSnapshot {
                usb_high: sensors.usb_high(),
                stay_awake: false,
                pending: false,
                dt_ms: 0,
            }
        } else {
            let poll_res = {
                let access = ready.awake();
                poll_buttons_and_ladders(
                    &access,
                    &mut sensors,
                    pwr_btn.as_ref(),
                    &mut state,
                    #[cfg(feature = "calibrated-guard")]
                    &plan,
                    #[cfg(feature = "calibrated-guard")]
                    now_ms,
                )
                .await
            };
            match poll_res {
                PollOutcome::Continue(snap) => snap,
                PollOutcome::PowerOff(reason) => {
                    enter_power_off(
                        reason,
                        &mut ready,
                        pwr_latch,
                        pwr_btn,
                        &mut sensors.wdt,
                        &sleep_plan,
                        epd_hold_slice,
                        deep_sleep,
                    )
                    .await
                }
            }
        };

        let after_buttons_msd =
            od_device::control::build_msd_payload_from(app::current_msd_telemetry());
        {
            let access = ready.awake();
            run_due_hooks(
                &access,
                &mut sensors,
                &mut state,
                plan.post_wake.as_slice(),
                now_ms,
                snap.usb_high,
            )
            .await;
        }
        update_usb_crash_flush(snap.usb_high, &mut state, now_ms as u32);
        let final_msd = od_device::control::build_msd_payload_from(app::current_msd_telemetry());
        if after_buttons_msd != prev_msd {
            app::notify_msd_changed();
        } else if final_msd != prev_msd {
            app::notify_ble_msd_changed();
        }
        if opportunistic {
            continue;
        }

        match maybe_enter_deep_sleep(
            &snap,
            &mut state,
            #[cfg(feature = "calibrated-guard")]
            sensors.usb_high(),
        ) {
            SleepDecision::DeepSleep(override_secs) => enter_deep_sleep(
                override_secs,
                &mut ready,
                pwr_latch,
                sd_cs,
                pwr_btn,
                &sleep_plan,
                epd_hold_slice,
                deep_sleep,
            ),
            SleepDecision::NextPoll(next) => state.next_poll_at = next,
        }
    }
}
