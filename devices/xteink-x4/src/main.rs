#![no_std]
#![no_main]

use embassy_embedded_hal::shared_bus::asynch::spi::SpiDevice;
use embassy_futures::select::{select3, Either3};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_time::{Duration, Instant, Timer};
use esp_alloc as _;
mod app;
mod ota;
mod reset_log;
#[cfg(feature = "sleep-diagnostics")]
mod sleep_diagnostics;
#[cfg(feature = "wifi")]
mod wifi;
use esp_backtrace as _;
use esp_hal::analog::adc::{Adc, AdcCalCurve, AdcConfig, AdcPin, Attenuation};
use esp_hal::gpio::{AnyPin, Input, InputConfig, Level, Output, OutputConfig, Pin, Pull};
use esp_hal::peripherals::{ADC1, GPIO0, GPIO1, GPIO2, GPIO3, GPIO4, TIMG0, TSENS};
use esp_hal::spi::master::{Config as SpiConfig, Spi};
use esp_hal::spi::Mode as SpiMode;
use esp_hal::time::{Duration as HalDuration, Rate};
use esp_hal::timer::timg::{MwdtStage, TimerGroup, Wdt};
use esp_hal::tsens::{Config as TsensConfig, TemperatureSensor};
use esp_hal::{dma_rx_buffer, dma_tx_buffer};
use esp_rtos::sleep::DeepSleep;
use od_device::config::{
    BatterySenseSource, DevicePowerConfig, InputPull, PowerLatchMode, ResolvedDisplayBus,
    MAX_DIGITAL_INPUTS,
};
use od_device::epd::WRITE_STAGE_LEN;
use od_device::power::{
    encode_msd_button_byte, AdaptivePollCadence, AdcLadderBand, AdcLadderDebouncer,
    BatterySamplerPolicy, BoardInputPoller, IdleSleepTracker, PowerButtonAction, PowerLatchButton,
    SleepPinPlan, MSD_BUTTON_PRESS_COUNT_MASK,
};
use od_device::wake_hooks::{HookOutcome, HookSpec, WakePhase, WakeQueue, WakeScheduler};
use od_esp32::power::ESP32C3_MAX_PIN;
use od_esp32::storage::EspFlashRegion;
use static_cell::StaticCell;

const CONFIG_FLASH_OFFSET: u32 = 0x003F_0000;
/// Hardware WDT timeout (120 s covers long full/Spectra refreshes without false resets).
const WDT_TIMEOUT_SECS: u64 = 120;
const WDT_FEED_INTERVAL_SECS: u64 = 30;

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    let bt = esp_backtrace::Backtrace::capture();
    let mut pcs = [0usize; reset_log::BT_SLOTS];
    for (dst, frame) in pcs.iter_mut().zip(bt.frames().iter()) {
        *dst = frame.program_counter();
    }
    reset_log::panic(&pcs);
    esp_println::println!("\n====================== PANIC ======================");
    esp_println::println!("{}", info);
    for frame in bt.frames() {
        esp_println::println!("  0x{:08x}", frame.program_counter());
    }
    esp_println::println!("Rebooting after panic...");
    esp_hal::system::software_reset()
}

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
const BUTTON_SLOW_POLL_MS: u32 = 250;
const BUTTON_BOOST_MS: u32 = 5_000;
const POWER_SAMPLE_INTERVAL_MS: u32 = 30_000;
const LADDER_HYSTERESIS: u16 = 100;
const LADDER_DEBOUNCE_SAMPLES: u8 = 2;
/// Above highest button band (`3750`) + hysteresis (`100`) so idle polls take 1 ADC sample.
const LADDER_IDLE_FAST_THRESHOLD: u16 = 3900;
/// Non-assignable ESP32-C3 hardware pins (USB-Serial/JTAG D-/D+).
const ESP32C3_HW_RESERVED_PINS: &[u8] = &[18, 19];

fn to_esp_pull(pull: InputPull) -> Pull {
    match pull {
        InputPull::None => Pull::None,
        InputPull::Up => Pull::Up,
        InputPull::Down => Pull::Down,
    }
}

/// Calibrated ESP32-C3 `ADC1` battery-sense pin resolved dynamically from `PowerOption.battery_sense_pin`
/// (any of `GPIO0..=GPIO4`), falling back to X4's `GPIO0` when unconfigured.
enum Esp32c3BattAdcPin {
    Gpio0(AdcPin<GPIO0<'static>, ADC1<'static>, AdcCalCurve<ADC1<'static>>>),
    Gpio1(AdcPin<GPIO1<'static>, ADC1<'static>, AdcCalCurve<ADC1<'static>>>),
    Gpio2(AdcPin<GPIO2<'static>, ADC1<'static>, AdcCalCurve<ADC1<'static>>>),
    Gpio3(AdcPin<GPIO3<'static>, ADC1<'static>, AdcCalCurve<ADC1<'static>>>),
    Gpio4(AdcPin<GPIO4<'static>, ADC1<'static>, AdcCalCurve<ADC1<'static>>>),
}

impl Esp32c3BattAdcPin {
    async fn read_mv(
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

struct ExtraDigitalButton {
    id: u8,
    pin: Input<'static>,
    inverted: bool,
    pressed: bool,
    count: u8,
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
fn sample_temperature(tsens: TSENS<'_>) {
    match TemperatureSensor::new(tsens, TsensConfig::default()) {
        Ok(mut sensor) => {
            app::TELEMETRY.update_temperature_half_c(od_esp32::tsens::read_half_c(&mut sensor));
        }
        Err(err) => esp_println::println!("TSENS init failed: {:?}", err),
    }
}

struct BoardMonitorInputs {
    adc1: Option<Adc<'static, ADC1<'static>, esp_hal::Async>>,
    batt_pin: Option<Esp32c3BattAdcPin>,
    batt_en: Option<Output<'static>>,
    batt_inverted: bool,
    l1_pin: Option<AdcPin<GPIO1<'static>, ADC1<'static>>>,
    l2_pin: Option<AdcPin<GPIO2<'static>, ADC1<'static>>>,
    usb_sense: Option<Input<'static>>,
    usb_wake_lock: od_esp32::power::UsbWakeLock,
    pwr_btn: Option<Input<'static>>,
    pwr_latch: Option<Output<'static>>,
    sd_cs: Option<Output<'static>>,
    epd_sleep_hold_pins: [u8; 4],
    epd_sleep_hold_len: usize,
    extra_buttons: [Option<ExtraDigitalButton>; MAX_DIGITAL_INPUTS],
    extra_button_count: usize,
    sleep_plan: SleepPinPlan,
    deep_sleep: DeepSleep,
    tsens: TSENS<'static>,
    wdt: Wdt<TIMG0<'static>>,
}

#[embassy_executor::task]
async fn board_monitor_task(inputs: BoardMonitorInputs) {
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
    let _ = hooks.register(HookSpec {
        id: HOOK_RC_CAL,
        priority: 200,
        phase: WakePhase::Overlap,
        interval_ms: 0,
        budget_us: 200,
        min_ble_headroom_us: RC_CAL_HEADROOM_US,
        max_overruns: 0,
    });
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
    #[cfg(feature = "sleep-diagnostics")]
    let mut sleep_reporter = sleep_diagnostics::Reporter::new();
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
            // Wake immediately on a power-button GPIO edge, an opportunistic
            // already-awake signal (BLE disconnect / EPD refresh), or at the
            // absolute `next_poll_at` deadline (preserved across opportunistic
            // wakes so repeated signals cannot starve button sampling).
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
            if !opportunistic && !cal_busy && sleep_reporter.measurement_due() {
                let _ = hooks.enqueue(HOOK_RC_CAL);
            } else {
                let _ = hooks.cancel(HOOK_RC_CAL);
            }
        }
        WAKE_QUEUE.lock(|q| hooks.drain_queue(&mut q.borrow_mut()));
        #[cfg(feature = "sleep-diagnostics")]
        let ble_headroom_us = esp_radio::ble::od_until_guard_us()
            .map(|us| u32::try_from(us).unwrap_or(u32::MAX));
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
                sleep_reporter
                    .begin_measurement()
                    .map(|conv| (conv, start))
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
            if let Some((conversion, start)) = rc_cal {
                sleep_reporter.finish_measurement(conversion);
                let elapsed_us = u32::try_from(start.elapsed().as_micros()).unwrap_or(u32::MAX);
                hooks.record_completion(HOOK_RC_CAL, now_ms, elapsed_us, HookOutcome::Completed);
            } else if plan.overlap.contains(HOOK_RC_CAL) {
                hooks.record_completion(HOOK_RC_CAL, now_ms, 0, HookOutcome::Deferred);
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
            let pwr_level_high = pwr_btn
                .as_ref()
                .map_or(pwr_inverted, |btn| btn.is_high());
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
            // Re-check BLE guard headroom before each non-exempt hook so an
            // overrunning earlier hook cannot push a later one into the guard.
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
                        let res = pin
                            .read_mv(adc, batt_en.as_mut(), batt_inverted)
                            .await;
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
                _ => hooks
                    .callback(hook_id)
                    .map_or(HookOutcome::None, |cb| cb()),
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

        // Deep-sleep veto: never enter deep sleep while USB, buttons, BLE link,
        // or any active BLE/Wi-Fi transfer (upload, OTA, refresh) is running (`C1`).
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

esp_bootloader_esp_idf::esp_app_desc!();

#[esp_rtos::main]
async fn main(spawner: embassy_executor::Spawner) -> ! {
    let peripherals = od_esp32::power::init_low_power();
    // Hold X4 battery power latch (GPIO13) and SD CS (GPIO12) HIGH immediately via PAC
    // so battery-powered X4 units stay latched during flash boot without prematurely
    // consuming GPIO12/13 from the dynamic pin pool for non-X4 FlexTLV configs.
    od_esp32::power::set_pin_pad_hold(13, false);
    od_esp32::power::drive_pin_level(13, true);
    od_esp32::power::set_pin_pad_hold(12, false);
    od_esp32::power::drive_pin_level(12, true);
    reset_log::report_and_arm();

    let mut timer = TimerGroup::new(peripherals.TIMG0);
    timer
        .wdt
        .set_timeout(MwdtStage::Stage0, HalDuration::from_secs(WDT_TIMEOUT_SECS));
    timer.wdt.enable();
    let hw_aes: &'static od_esp32::crypto::EspHwAes<'static> = {
        static HW_AES: StaticCell<od_esp32::crypto::EspHwAes<'static>> = StaticCell::new();
        let hw = HW_AES.init(od_esp32::crypto::EspHwAes::new(peripherals.AES));
        let ok = od_esp32::crypto::verify_block_cipher128_matches_software(hw);
        esp_println::println!(
            "crypto: esp32c3 hw-aes vs sw-aes parity {}",
            if ok { "PASS" } else { "FAIL" }
        );
        hw
    };
    let hw_sha: &'static od_esp32::crypto::EspHwSha256<'static> = {
        static HW_SHA: StaticCell<od_esp32::crypto::EspHwSha256<'static>> = StaticCell::new();
        let hw = HW_SHA.init(od_esp32::crypto::EspHwSha256::new(peripherals.SHA));
        let ok = od_esp32::crypto::verify_hw_sha256_matches_software(hw);
        esp_println::println!(
            "crypto: esp32c3 hw-sha256 vs sw-sha256 parity {}",
            if ok { "PASS" } else { "FAIL" }
        );
        hw
    };
    let (deep_sleep, cpu_pd) =
        od_esp32::power::start_rtos_with_auto_light_sleep(timer.timer0, peripherals.LPWR);
    let mut wdt = timer.wdt;
    wdt.feed();
    // BoundedZlibInflater is allocation-free (~1.9 KiB). BLE-only needs ~35 KiB heap;
    // concurrent BLE + Wi-Fi STA (`coex`) needs ~90–95 KiB heap from `esp-alloc`.
    #[cfg(feature = "wifi")]
    esp_alloc::heap_allocator!(size: 104 * 1024);
    #[cfg(not(feature = "wifi"))]
    esp_alloc::heap_allocator!(size: 56 * 1024);

    #[allow(clippy::manual_div_ceil)]
    let dma_rx_buf = match dma_rx_buffer!(512) {
        Ok(buf) => buf,
        Err(err) => {
            esp_println::println!("DMA RX buf init failed: {:?}", err);
            loop {
                core::hint::spin_loop();
            }
        }
    };
    #[allow(clippy::manual_div_ceil)]
    let dma_tx_buf = match dma_tx_buffer!(4096) {
        Ok(buf) => buf,
        Err(err) => {
            esp_println::println!("DMA TX buf init failed: {:?}", err);
            loop {
                core::hint::spin_loop();
            }
        }
    };

    const fn parse_spi_mhz_env() -> u32 {
        let Some(s) = option_env!("X4_SPI_MHZ") else {
            return 20;
        };
        let bytes = s.as_bytes();
        if bytes.is_empty() {
            return 20;
        }
        let mut val = 0u32;
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if b < b'0' || b > b'9' {
                return 20;
            }
            val = val * 10 + (b - b'0') as u32;
            i += 1;
        }
        if val < 1 {
            1
        } else if val > 40 {
            40
        } else {
            val
        }
    }

    const DEFAULT_SPI_SPEED_HZ: u32 = parse_spi_mhz_env() * 1_000_000;

    static EPD_STAGE: StaticCell<[u8; WRITE_STAGE_LEN]> = StaticCell::new();
    let epd_stage = {
        let slot = EPD_STAGE.uninit();
        // SAFETY: `[u8; N]` is valid for all-zero bit patterns; zeroing in place keeps
        // the 4 KiB staging buffer off `embassy_main_task`'s stack.
        unsafe {
            slot.as_mut_ptr().write_bytes(0, 1);
            slot.assume_init_mut()
        }
    };
    let flash_region = match EspFlashRegion::new(peripherals.FLASH, CONFIG_FLASH_OFFSET) {
        Ok(region) => Some(region),
        Err(err) => {
            esp_println::println!("Flash config region init failed: {:?}", err);
            None
        }
    };
    // Reuse `epd_stage` as boot-only scratch to encode the default X4 config before panel init.
    let boot_cfg = app::boot_config(flash_region, epd_stage);
    let power_cfg = DevicePowerConfig::from_blob(boot_cfg.current_config());
    app::TELEMETRY.apply_config(&power_cfg);

    // Resolve SPI (SCK/MOSI/MISO/speed) and EPD (CS/CS2/DC/RST/BUSY) dynamically from FlexTLV
    // (`DisplayConfig` 0x20 + `DataBus` 0x24), falling back to X4 defaults on factory boot.
    let display_bus = ResolvedDisplayBus::from_blob_or_default(
        boot_cfg.current_config(),
        ESP32C3_HW_RESERVED_PINS,
        ESP32C3_MAX_PIN,
        app::default_display_bus(DEFAULT_SPI_SPEED_HZ),
    );
    let spi_speed_hz = display_bus.speed_hz;

    let mut reserved_pins = [0xFFu8; 22];
    let mut reserved_len = 0usize;
    let push_reserved = |list: &mut [u8], len: &mut usize, pin: u8| {
        if *len < list.len() && !list[..*len].contains(&pin) {
            list[*len] = pin;
            *len += 1;
        }
    };
    for &pin in ESP32C3_HW_RESERVED_PINS {
        push_reserved(&mut reserved_pins, &mut reserved_len, pin);
    }
    let (bus_pins, bus_pin_len) = display_bus.used_pins();
    for &pin in &bus_pins[..bus_pin_len] {
        push_reserved(&mut reserved_pins, &mut reserved_len, pin);
    }

    // Reserve configured power rail, charger, and power latch pins before resolving ADC/inputs,
    // and drive switched `pwr_pin` rails immediately to their inactive level.
    let rail_cfg = power_cfg
        .power_rail(ESP32C3_MAX_PIN)
        .filter(|r| !reserved_pins[..reserved_len].contains(&r.pin));
    if let Some(rail) = rail_cfg {
        od_esp32::power::drive_pin_level(rail.pin, rail.active_low);
        push_reserved(&mut reserved_pins, &mut reserved_len, rail.pin);
    }
    let charger_cfg = power_cfg.charger_config(&reserved_pins[..reserved_len], ESP32C3_MAX_PIN);
    if let Some(en) = charger_cfg.enable {
        push_reserved(&mut reserved_pins, &mut reserved_len, en.pin);
    }
    if let Some(st) = charger_cfg.state {
        push_reserved(&mut reserved_pins, &mut reserved_len, st.pin);
    }
    od_esp32::power::apply_charger_enable(charger_cfg);

    let latch_mode = power_cfg.power_latch_mode(ESP32C3_MAX_PIN);
    let (pwr_latch_pin_num, pwr_btn_pin_num) = match latch_mode {
        PowerLatchMode::HoldPin {
            enable_pin,
            button_pin,
        } => {
            let latch = (!reserved_pins[..reserved_len].contains(&enable_pin)).then_some(enable_pin);
            if let Some(p) = latch {
                push_reserved(&mut reserved_pins, &mut reserved_len, p);
            }
            let btn = button_pin.filter(|p| !reserved_pins[..reserved_len].contains(p));
            if let Some(p) = btn {
                push_reserved(&mut reserved_pins, &mut reserved_len, p);
            }
            (latch, btn)
        }
        PowerLatchMode::Dff {
            data_pin,
            clock_pin,
        } => {
            if !reserved_pins[..reserved_len].contains(&data_pin) {
                od_esp32::power::drive_pin_level(data_pin, true);
                push_reserved(&mut reserved_pins, &mut reserved_len, data_pin);
            }
            if !reserved_pins[..reserved_len].contains(&clock_pin) {
                od_esp32::power::drive_pin_level(clock_pin, false);
                push_reserved(&mut reserved_pins, &mut reserved_len, clock_pin);
            }
            (None, None)
        }
        PowerLatchMode::None => (None, None),
    };

    // Resolve ADC1 battery sense pin (`GPIO0..=GPIO4`, falling back to X4 `GPIO0`) and optional
    // X4 analog resistor ladders (`GPIO1`/`GPIO2` when not claimed by another peripheral).
    let mut gpio0 = Some(peripherals.GPIO0);
    let mut gpio1 = Some(peripherals.GPIO1);
    let mut gpio2 = Some(peripherals.GPIO2);
    let mut gpio3 = Some(peripherals.GPIO3);
    let mut gpio4 = Some(peripherals.GPIO4);

    let mut adc1_cfg = AdcConfig::new();
    let batt_source =
        power_cfg.battery_sense_source(&reserved_pins[..reserved_len], ESP32C3_MAX_PIN);
    let (batt_pin_num, batt_en_pin_num, batt_inverted) = match batt_source {
        BatterySenseSource::ExternalPin {
            pin,
            enable_pin,
            enable_inverted,
        } => (Some(pin), enable_pin, enable_inverted),
        BatterySenseSource::InternalVdd => (
            (!reserved_pins[..reserved_len].contains(&0)).then_some(0),
            None,
            false,
        ),
    };

    let mut batt_pin: Option<Esp32c3BattAdcPin> = match batt_pin_num {
        Some(0) => gpio0
            .take()
            .and_then(|p| {
                adc1_cfg
                    .enable_pin_with_cal::<_, AdcCalCurve<ADC1<'static>>>(p, Attenuation::_11dB)
                    .ok()
            })
            .map(Esp32c3BattAdcPin::Gpio0),
        Some(1) => gpio1
            .take()
            .and_then(|p| {
                adc1_cfg
                    .enable_pin_with_cal::<_, AdcCalCurve<ADC1<'static>>>(p, Attenuation::_11dB)
                    .ok()
            })
            .map(Esp32c3BattAdcPin::Gpio1),
        Some(2) => gpio2
            .take()
            .and_then(|p| {
                adc1_cfg
                    .enable_pin_with_cal::<_, AdcCalCurve<ADC1<'static>>>(p, Attenuation::_11dB)
                    .ok()
            })
            .map(Esp32c3BattAdcPin::Gpio2),
        Some(3) => gpio3
            .take()
            .and_then(|p| {
                adc1_cfg
                    .enable_pin_with_cal::<_, AdcCalCurve<ADC1<'static>>>(p, Attenuation::_11dB)
                    .ok()
            })
            .map(Esp32c3BattAdcPin::Gpio3),
        Some(4) => gpio4
            .take()
            .and_then(|p| {
                adc1_cfg
                    .enable_pin_with_cal::<_, AdcCalCurve<ADC1<'static>>>(p, Attenuation::_11dB)
                    .ok()
            })
            .map(Esp32c3BattAdcPin::Gpio4),
        _ => None,
    };
    if let (Some(_), Some(pin)) = (batt_pin.as_ref(), batt_pin_num) {
        push_reserved(&mut reserved_pins, &mut reserved_len, pin);
        if let Some(en) = batt_en_pin_num {
            push_reserved(&mut reserved_pins, &mut reserved_len, en);
        }
    }
    let mut l1_pin = if !reserved_pins[..reserved_len].contains(&1) {
        if let Some(p) = gpio1.take() {
            push_reserved(&mut reserved_pins, &mut reserved_len, 1);
            Some(adc1_cfg.enable_pin(p, Attenuation::_11dB))
        } else {
            None
        }
    } else {
        None
    };
    let mut l2_pin = if !reserved_pins[..reserved_len].contains(&2) {
        if let Some(p) = gpio2.take() {
            push_reserved(&mut reserved_pins, &mut reserved_len, 2);
            Some(adc1_cfg.enable_pin(p, Attenuation::_11dB))
        } else {
            None
        }
    } else {
        None
    };

    // Build dynamic AnyPin pool from all remaining ESP32-C3 GPIOs (`0..=21` minus USB 18/19).
    let mut pin_pool: [Option<AnyPin<'static>>; (ESP32C3_MAX_PIN as usize) + 1] =
        [const { None }; (ESP32C3_MAX_PIN as usize) + 1];
    pin_pool[0] = gpio0.map(Pin::degrade);
    pin_pool[1] = gpio1.map(Pin::degrade);
    pin_pool[2] = gpio2.map(Pin::degrade);
    pin_pool[3] = gpio3.map(Pin::degrade);
    pin_pool[4] = gpio4.map(Pin::degrade);
    pin_pool[5] = Some(peripherals.GPIO5.degrade());
    pin_pool[6] = Some(peripherals.GPIO6.degrade());
    pin_pool[7] = Some(peripherals.GPIO7.degrade());
    pin_pool[8] = Some(peripherals.GPIO8.degrade());
    pin_pool[9] = Some(peripherals.GPIO9.degrade());
    pin_pool[10] = Some(peripherals.GPIO10.degrade());
    pin_pool[11] = Some(peripherals.GPIO11.degrade());
    pin_pool[12] = Some(peripherals.GPIO12.degrade());
    pin_pool[13] = Some(peripherals.GPIO13.degrade());
    pin_pool[14] = Some(peripherals.GPIO14.degrade());
    pin_pool[15] = Some(peripherals.GPIO15.degrade());
    pin_pool[16] = Some(peripherals.GPIO16.degrade());
    pin_pool[17] = Some(peripherals.GPIO17.degrade());
    pin_pool[20] = Some(peripherals.GPIO20.degrade());
    pin_pool[21] = Some(peripherals.GPIO21.degrade());

    let pwr_latch = pwr_latch_pin_num
        .and_then(|p| pin_pool[p as usize].take())
        .map(od_esp32::power::hold_power_latch);
    let sd_cs = if !reserved_pins[..reserved_len].contains(&12) {
        pin_pool[12].take().map(od_esp32::power::park_pin_high)
    } else {
        None
    };
    let usb_sense_pin_num = charger_cfg
        .state
        .map(|s| s.pin)
        .or_else(|| (!reserved_pins[..reserved_len].contains(&20)).then_some(20));
    let usb_sense = usb_sense_pin_num
        .and_then(|p| pin_pool[p as usize].take())
        .map(|p| Input::new(p, InputConfig::default().with_pull(Pull::None)));
    let mut usb_wake_lock = od_esp32::power::UsbWakeLock::new();
    usb_wake_lock.sync(usb_sense.as_ref().is_some_and(Input::is_high));

    let pwr_btn = pwr_btn_pin_num
        .and_then(|p| pin_pool[p as usize].take())
        .map(|p| Input::new(p, InputConfig::default().with_pull(Pull::Up)));

    let mut batt_en = batt_en_pin_num
        .and_then(|p| pin_pool[p as usize].take())
        .map(|p| {
            let idle = if batt_inverted {
                Level::High
            } else {
                Level::Low
            };
            Output::new(p, idle, OutputConfig::default())
        });

    // Resolve SPI2 + EPD control pins dynamically from `pin_pool`.
    let sck_pin = pin_pool[display_bus.sck as usize].take().unwrap();
    let mosi_pin = pin_pool[display_bus.mosi as usize].take().unwrap();
    let miso_pin = display_bus
        .miso
        .and_then(|p| pin_pool[p as usize].take());

    let spi_base = match Spi::new(
        peripherals.SPI2,
        SpiConfig::default()
            .with_frequency(Rate::from_hz(spi_speed_hz))
            .with_mode(SpiMode::_0),
    ) {
        Ok(spi) => spi.with_sck(sck_pin).with_mosi(mosi_pin),
        Err(err) => {
            esp_println::println!("SPI2 init failed: {:?}", err);
            loop {
                core::hint::spin_loop();
            }
        }
    };
    let spi = if let Some(miso) = miso_pin {
        // with_miso applies the default input config. A frozen signal preserves
        // the test pull without disconnecting SPI or driving the card's output.
        #[cfg(feature = "leak-miso")]
        let miso = Input::new(miso, InputConfig::default().with_pull(Pull::Up)).peripheral_input();
        spi_base
            .with_miso(miso)
            .with_dma(peripherals.DMA_CH0)
            .with_buffers(dma_rx_buf, dma_tx_buf)
            .into_async()
    } else {
        spi_base
            .with_dma(peripherals.DMA_CH0)
            .with_buffers(dma_rx_buf, dma_tx_buf)
            .into_async()
    };
    static SPI_BUS: StaticCell<
        Mutex<NoopRawMutex, esp_hal::spi::master::SpiDma<'static, esp_hal::Async>>,
    > = StaticCell::new();
    let spi_bus = SPI_BUS.init(Mutex::<NoopRawMutex, _>::new(spi));

    let park_epd_cs_or_rst = |pin: AnyPin<'static>| {
        if rail_cfg.is_some() {
            od_esp32::power::park_pin_low(pin)
        } else {
            od_esp32::power::park_pin_high(pin)
        }
    };
    let epd_cs = park_epd_cs_or_rst(pin_pool[display_bus.cs as usize].take().unwrap());
    let epd_spi = SpiDevice::new(spi_bus, epd_cs);
    let epd_spi2 = display_bus
        .cs2
        .and_then(|p| pin_pool[p as usize].take())
        .map(park_epd_cs_or_rst)
        .map(|cs2| SpiDevice::new(spi_bus, cs2));
    let epd_dc = od_esp32::power::park_pin_low(pin_pool[display_bus.dc as usize].take().unwrap());
    let epd_rst = park_epd_cs_or_rst(pin_pool[display_bus.rst as usize].take().unwrap());
    // OD-139 tests only the X4 EP426 preset, whose BUSY idle level is low.
    let busy_pull = if cfg!(feature = "leak-busy") {
        Pull::Down
    } else {
        Pull::None
    };
    let epd_busy = Input::new(
        pin_pool[display_bus.busy as usize].take().unwrap(),
        InputConfig::default().with_pull(busy_pull),
    );
    let power_gate = od_esp32::power::EspPanelPowerGate::new(
        rail_cfg,
        display_bus.cs,
        display_bus.sck,
        display_bus.mosi,
        display_bus.busy,
        false,
    )
    .with_cs2(display_bus.cs2)
    .with_miso(display_bus.miso);

    // Resolve any additional FlexTLV `BinaryInputs` digital buttons from remaining free pins.
    let (resolved_inputs, resolved_input_count) =
        power_cfg.resolve_digital_inputs(&reserved_pins[..reserved_len], ESP32C3_MAX_PIN);
    let mut extra_buttons: [Option<ExtraDigitalButton>; MAX_DIGITAL_INPUTS] =
        [const { None }; MAX_DIGITAL_INPUTS];
    let mut extra_button_count = 0usize;
    for input in resolved_inputs[..resolved_input_count].iter().flatten() {
        if let Some(pin) = pin_pool[input.pin as usize].take() {
            push_reserved(&mut reserved_pins, &mut reserved_len, input.pin);
            extra_buttons[extra_button_count] = Some(ExtraDigitalButton {
                id: input.id,
                pin: Input::new(pin, InputConfig::default().with_pull(to_esp_pull(input.pull))),
                inverted: input.inverted,
                pressed: false,
                count: 0,
            });
            extra_button_count += 1;
        }
    }

    let mut epd_sleep_hold_pins = [0xFFu8; 4];
    epd_sleep_hold_pins[0] = display_bus.dc;
    epd_sleep_hold_pins[1] = display_bus.rst;
    epd_sleep_hold_pins[2] = display_bus.cs;
    let mut epd_sleep_hold_len = 3usize;
    if let Some(cs2) = display_bus.cs2 {
        epd_sleep_hold_pins[epd_sleep_hold_len] = cs2;
        epd_sleep_hold_len += 1;
    }

    let sleep_plan = SleepPinPlan::from_config(
        &power_cfg,
        &reserved_pins[..reserved_len],
        ESP32C3_MAX_PIN,
        false,
    );
    od_esp32::power::release_sleep_hold_pins(
        &sleep_plan.sleep_holds[..sleep_plan.sleep_hold_count],
    );
    let initial_usb = usb_sense.as_ref().is_some_and(Input::is_high);
    let (adc1_opt, initial_batt_mv, l1_idle, l2_idle) = match Adc::new(peripherals.ADC1, adc1_cfg) {
        Ok(adc1) => {
            let mut adc1 = adc1.into_async();
            let mv = if let Some(pin) = batt_pin.as_mut() {
                let adc_mv = pin
                    .read_mv(&mut adc1, batt_en.as_mut(), batt_inverted)
                    .await
                    .unwrap_or(0);
                app::TELEMETRY.update_power_from_adc_mv(adc_mv, initial_usb)
            } else {
                app::TELEMETRY.update_usb_powered(initial_usb);
                0
            };
            let l1 = if let Some(pin) = l1_pin.as_mut() {
                od_esp32::adc::read_averaged_async(&mut adc1, pin)
                    .await
                    .unwrap_or(4095)
            } else {
                4095
            };
            let l2 = if let Some(pin) = l2_pin.as_mut() {
                od_esp32::adc::read_averaged_async(&mut adc1, pin)
                    .await
                    .unwrap_or(4095)
            } else {
                4095
            };
            (Some(adc1), mv, l1, l2)
        }
        Err(err) => {
            esp_println::println!("ADC1 init failed: {:?}", err);
            (None, 0, 4095, 4095)
        }
    };
    if let Some(charging) = od_esp32::power::read_charge_state(charger_cfg, initial_usb) {
        app::TELEMETRY.update_charging(charging);
    }
    app::TELEMETRY.update_buttons(0, false);
    let mut tsens = peripherals.TSENS;
    sample_temperature(tsens.reborrow());
    let initial_temp_half_c = app::TELEMETRY.snapshot().temperature_half_c;

    match od_esp32::ble::init_ble_controller_with_tx_power(peripherals.BT, power_cfg.tx_power_dbm())
    {
        Ok(controller) => {
            esp_println::println!(
                "OD-X4 boot ok cfg_pins={} sck={} mosi={} miso={:?} cs={} cs2={:?} dc={} rst={} busy={} cpu_pd={} modem_sleep=true spi_hz={} heap_free={} batt={}mV temp_half_c={} usb={} l1={} l2={} extra_btns={}",
                display_bus.from_config,
                display_bus.sck,
                display_bus.mosi,
                display_bus.miso,
                display_bus.cs,
                display_bus.cs2,
                display_bus.dc,
                display_bus.rst,
                display_bus.busy,
                cpu_pd,
                spi_speed_hz,
                esp_alloc::HEAP.free(),
                initial_batt_mv,
                initial_temp_half_c,
                initial_usb,
                l1_idle,
                l2_idle,
                extra_button_count
            );
            match board_monitor_task(BoardMonitorInputs {
                adc1: adc1_opt,
                batt_pin,
                batt_en,
                batt_inverted,
                l1_pin,
                l2_pin,
                usb_sense,
                usb_wake_lock,
                pwr_btn,
                pwr_latch,
                sd_cs,
                epd_sleep_hold_pins,
                epd_sleep_hold_len,
                extra_buttons,
                extra_button_count,
                sleep_plan,
                deep_sleep,
                tsens,
                wdt,
            }) {
                Ok(token) => spawner.spawn(token),
                Err(err) => {
                    esp_println::println!("board_monitor_task spawn failed: {:?}", err)
                }
            }
            app::run(
                spawner,
                controller,
                #[cfg(feature = "wifi")]
                peripherals.WIFI,
                hw_aes,
                hw_sha,
                epd_spi,
                epd_spi2,
                epd_dc,
                epd_rst,
                epd_busy,
                power_gate,
                epd_stage,
                boot_cfg,
            )
            .await;
            core::future::pending::<!>().await;
        }
        Err(err) => {
            esp_println::println!("BLE controller init failed: {:?}, rebooting", err);
            od_esp32::power::reboot();
        }
    }
}
