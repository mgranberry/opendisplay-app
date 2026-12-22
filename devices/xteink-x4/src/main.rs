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
#[cfg(feature = "sleep-diagnostics")]
mod sleep_diagnostics;
#[cfg(feature = "wifi")]
mod wifi;
use esp_backtrace as _;
use esp_hal::analog::adc::{Adc, AdcCalCurve, AdcConfig, AdcPin, Attenuation};
use esp_hal::gpio::{Input, InputConfig, Output, Pull};
use esp_hal::peripherals::{ADC1, GPIO0, GPIO1, GPIO2, TIMG0, TSENS};
use esp_hal::spi::master::{Config as SpiConfig, Spi};
use esp_hal::spi::Mode as SpiMode;
use esp_hal::time::{Duration as HalDuration, Rate};
use esp_hal::timer::timg::{MwdtStage, TimerGroup, Wdt};
use esp_hal::tsens::{Config as TsensConfig, TemperatureSensor};
use esp_hal::{dma_rx_buffer, dma_tx_buffer};
use esp_rtos::sleep::DeepSleep;
use od_device::epd::WRITE_STAGE_LEN;
use od_device::power::{
    AdaptivePollCadence, AdcLadderBand, AdcLadderDebouncer, BatterySamplerPolicy, BoardInputPoller,
    IdleSleepTracker, PowerButtonAction, PowerLatchButton, SleepPinPlan,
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
    esp_println::println!("\n====================== PANIC ======================");
    esp_println::println!("{}", info);
    let bt = esp_backtrace::Backtrace::capture();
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
/// EPD DC (LOW), EPD RST (HIGH), and EPD CS (HIGH) held across deep sleep (`GPIO 12` SD CS and `GPIO 13` latch held via handles).
const SLEEP_HOLD_PINS: &[u8] = &[4, 5, 21];
/// Fixed X4 ADC, power-button, SPI bus, USB-Serial/JTAG, and USB-sense pins that
/// `SystemConfig.sleep_hold_pins` must never drive as arbitrary outputs.
const X4_SLEEP_HOLD_RESERVED_PINS: &[u8] = &[0, 1, 2, 3, 6, 7, 8, 10, 18, 19, 20];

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
    adc1: Adc<'static, ADC1<'static>, esp_hal::Async>,
    batt_pin: AdcPin<GPIO0<'static>, ADC1<'static>, AdcCalCurve<ADC1<'static>>>,
    l1_pin: AdcPin<GPIO1<'static>, ADC1<'static>>,
    l2_pin: AdcPin<GPIO2<'static>, ADC1<'static>>,
    usb_sense: Input<'static>,
    usb_wake_lock: od_esp32::power::UsbWakeLock,
    pwr_btn: Input<'static>,
    pwr_latch: Output<'static>,
    sd_cs: Output<'static>,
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
        mut l1_pin,
        mut l2_pin,
        usb_sense,
        mut usb_wake_lock,
        mut pwr_btn,
        pwr_latch,
        sd_cs,
        sleep_plan,
        deep_sleep,
        mut tsens,
        mut wdt,
    } = inputs;
    let pwr_inverted_boot = app::TELEMETRY.input_inverted(0);
    let pwr_pressed_at_boot = if pwr_inverted_boot {
        pwr_btn.is_low()
    } else {
        pwr_btn.is_high()
    };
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
    let initial_batt_mv = app::TELEMETRY.snapshot().battery_mv;
    if initial_batt_mv > 0 {
        battery_policy.seed_idle_sample(initial_batt_mv, app::TELEMETRY.heavy_load_seq());
    }
    let mut prev_usb = usb_sense.is_high();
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
    let mut previous_usb = usb_sense.is_high();
    let mut first_poll = true;
    let mut last_tick = Instant::now();
    let mut next_poll_at = last_tick;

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
            matches!(
                select3(
                    Timer::at(next_poll_at),
                    pwr_btn.wait_for_any_edge(),
                    WAKE_OPPORTUNITY.wait(),
                )
                .await,
                Either3::Third(())
            )
        };
        let prev_msd = od_device::control::build_msd_payload_from(app::current_msd_telemetry());
        let now_ms = Instant::now().as_millis() as u32;
        #[cfg(feature = "calibrated-guard")]
        {
            let cal_busy = usb_sense.is_high() || app::TELEMETRY.is_any_transfer_active();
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
            (usb_sense.is_high(), false, false, 0)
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
                && !(usb_sense.is_high() || app::TELEMETRY.is_any_transfer_active())
            {
                let start = Instant::now();
                sleep_reporter
                    .begin_measurement()
                    .map(|conv| (conv, start))
            } else {
                None
            };
            let l1_raw = od_esp32::adc::read_ladder_async(
                &mut adc1,
                &mut l1_pin,
                LADDER_IDLE_FAST_THRESHOLD,
            )
            .await
            .unwrap_or(4095);
            let l2_raw = od_esp32::adc::read_ladder_async(
                &mut adc1,
                &mut l2_pin,
                LADDER_IDLE_FAST_THRESHOLD,
            )
            .await
            .unwrap_or(4095);
            #[cfg(feature = "calibrated-guard")]
            if let Some((conversion, start)) = rc_cal {
                sleep_reporter.finish_measurement(conversion);
                let elapsed_us = u32::try_from(start.elapsed().as_micros()).unwrap_or(u32::MAX);
                hooks.record_completion(HOOK_RC_CAL, now_ms, elapsed_us, HookOutcome::Completed);
            } else if plan.overlap.contains(HOOK_RC_CAL) {
                hooks.record_completion(HOOK_RC_CAL, now_ms, 0, HookOutcome::Deferred);
            }
            let pwr_inverted = app::TELEMETRY.input_inverted(0);
            let usb_high = usb_sense.is_high();
            usb_wake_lock.sync(usb_high);
            #[cfg(feature = "margin-shadow")]
            {
                if usb_high && !previous_usb {
                    sleep_reporter.dump_shadow();
                }
                previous_usb = usb_high;
            }
            let usb_aux = if usb_high { 0x80 } else { 0 };
            let outcome = poller.poll(
                pwr_btn.is_high(),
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
                    while if app::TELEMETRY.input_inverted(0) {
                        pwr_btn.is_low()
                    } else {
                        pwr_btn.is_high()
                    } {
                        wdt.feed();
                        Timer::after(BUTTON_POLL_INTERVAL).await;
                    }
                    od_esp32::power::power_off_latch(
                        pwr_latch,
                        pwr_btn,
                        &sleep_plan,
                        SLEEP_HOLD_PINS,
                        deep_sleep,
                    );
                }
                _ if shutdown_req && app::TELEMETRY.has_pwr_latch() => {
                    esp_println::println!("cmd=CMD_POWER_OFF");
                    od_esp32::power::power_off_latch(
                        pwr_latch,
                        pwr_btn,
                        &sleep_plan,
                        SLEEP_HOLD_PINS,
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

            app::TELEMETRY.update_buttons(outcome.msd_button_byte, outcome.pressed_edge);
            #[cfg(feature = "sleep-diagnostics")]
            sleep_reporter.update(poll_ms == BUTTON_FAST_POLL_MS);
            (usb_high, outcome.pressed_edge, outcome.pending_activity, dt_ms)
        };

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
                    let load_active = app::TELEMETRY.is_heavy_load_active();
                    let load_seq = app::TELEMETRY.heavy_load_seq();
                    if !battery_policy.can_sample_now(sample_now_ms, load_active, load_seq) {
                        app::TELEMETRY.update_usb_powered(usb_high);
                        HookOutcome::Completed
                    } else {
                        let res =
                            od_esp32::adc::read_averaged_async(&mut adc1, &mut batt_pin).await;
                        if let Some(adc_mv) = res {
                            let scaled_mv = app::TELEMETRY.scale_adc_mv(adc_mv);
                            let settled_mv = battery_policy.observe(
                                scaled_mv,
                                sample_now_ms,
                                app::TELEMETRY.is_heavy_load_active(),
                                app::TELEMETRY.heavy_load_seq(),
                            );
                            if let Some(_mv) = settled_mv {
                                app::TELEMETRY.update_power_direct_mv(_mv, usb_high);
                                #[cfg(feature = "sleep-diagnostics")]
                                esp_hal::rtc_cntl::sleep::od_trace::battery(_mv);
                            } else {
                                app::TELEMETRY.update_usb_powered(usb_high);
                            }
                            #[cfg(feature = "sleep-diagnostics")]
                            sleep_reporter.record(sleep_diagnostics::Probe::Battery, hook_start);
                            HookOutcome::Completed
                        } else {
                            HookOutcome::Error
                        }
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
            #[cfg(feature = "wifi")]
            app::notify_wifi_power_changed();
        }
        if od_device::control::build_msd_payload_from(app::current_msd_telemetry()) != prev_msd {
            app::notify_msd_changed();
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
                SLEEP_HOLD_PINS,
                deep_sleep,
                app::TELEMETRY.deep_sleep_time_seconds(),
            );
        }
        poll_ms = cadence.next_interval_ms(cpu_boost, dt_ms);
        #[cfg(feature = "calibrated-guard")]
        let delay_ms = sleep_reporter.idle_delay(
            poll_ms,
            usb_sense.is_high() || app::TELEMETRY.is_any_transfer_active(),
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
    // Hold battery power latch HIGH immediately on boot and park microSD CS HIGH.
    let pwr_latch = od_esp32::power::hold_power_latch(peripherals.GPIO13);
    let sd_cs = od_esp32::power::park_pin_high(peripherals.GPIO12);
    let usb_sense = Input::new(
        peripherals.GPIO20,
        InputConfig::default().with_pull(Pull::None),
    );
    let mut usb_wake_lock = od_esp32::power::UsbWakeLock::new();
    usb_wake_lock.sync(usb_sense.is_high());

    let mut timer = TimerGroup::new(peripherals.TIMG0);
    timer
        .wdt
        .set_timeout(MwdtStage::Stage0, HalDuration::from_secs(WDT_TIMEOUT_SECS));
    timer.wdt.enable();
    let hw_aes: &'static od_esp32::crypto::EspHwAes<'static> = {
        static HW_AES: StaticCell<od_esp32::crypto::EspHwAes<'static>> = StaticCell::new();
        let hw = HW_AES.init(od_esp32::crypto::EspHwAes::new(peripherals.AES));
        let ok = od_esp32::crypto::verify_hw_aes_engine_matches_software(hw);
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
    let spi_speed_hz = boot_cfg.spi_speed_hz(DEFAULT_SPI_SPEED_HZ);

    // with_miso applies the default input config. A frozen signal preserves
    // the test pull without disconnecting SPI or driving the card's output.
    #[cfg(feature = "leak-miso")]
    let miso = Input::new(
        peripherals.GPIO7,
        InputConfig::default().with_pull(Pull::Up),
    )
    .peripheral_input();
    #[cfg(not(feature = "leak-miso"))]
    let miso = peripherals.GPIO7;

    let spi = match Spi::new(
        peripherals.SPI2,
        SpiConfig::default()
            .with_frequency(Rate::from_hz(spi_speed_hz))
            .with_mode(SpiMode::_0),
    ) {
        Ok(spi) => spi
            .with_sck(peripherals.GPIO8)
            .with_mosi(peripherals.GPIO10)
            .with_miso(miso)
            .with_dma(peripherals.DMA_CH0)
            .with_buffers(dma_rx_buf, dma_tx_buf)
            .into_async(),
        Err(err) => {
            esp_println::println!("SPI2 init failed: {:?}", err);
            loop {
                core::hint::spin_loop();
            }
        }
    };
    static SPI_BUS: StaticCell<
        Mutex<NoopRawMutex, esp_hal::spi::master::SpiDma<'static, esp_hal::Async>>,
    > = StaticCell::new();
    let spi_bus = SPI_BUS.init(Mutex::<NoopRawMutex, _>::new(spi));
    let epd_cs = od_esp32::power::park_pin_high(peripherals.GPIO21);
    let epd_spi = SpiDevice::new(spi_bus, epd_cs);
    let epd_dc = od_esp32::power::park_pin_low(peripherals.GPIO4);
    let epd_rst = od_esp32::power::park_pin_high(peripherals.GPIO5);
    // OD-139 tests only the X4 EP426 preset, whose BUSY idle level is low.
    let busy_pull = if cfg!(feature = "leak-busy") {
        Pull::Down
    } else {
        Pull::None
    };
    let epd_busy = Input::new(
        peripherals.GPIO6,
        InputConfig::default().with_pull(busy_pull),
    );

    let pwr_btn = Input::new(
        peripherals.GPIO3,
        InputConfig::default().with_pull(Pull::Up),
    );
    let mut adc1_cfg = AdcConfig::new();
    let batt_pin = adc1_cfg.enable_pin_with_cal::<_, AdcCalCurve<ADC1<'static>>>(
        peripherals.GPIO0,
        Attenuation::_11dB,
    );
    let mut l1_pin = adc1_cfg.enable_pin(peripherals.GPIO1, Attenuation::_11dB);
    let mut l2_pin = adc1_cfg.enable_pin(peripherals.GPIO2, Attenuation::_11dB);
    let power_cfg = od_device::config::DevicePowerConfig::from_blob(boot_cfg.current_config());
    app::TELEMETRY.apply_config(&power_cfg);
    let charger_cfg = power_cfg.charger_config(X4_SLEEP_HOLD_RESERVED_PINS, ESP32C3_MAX_PIN);
    od_esp32::power::apply_charger_enable(charger_cfg);
    let sleep_plan = SleepPinPlan::from_config(
        &power_cfg,
        X4_SLEEP_HOLD_RESERVED_PINS,
        ESP32C3_MAX_PIN,
        false,
    );
    od_esp32::power::release_sleep_hold_pins(
        &sleep_plan.sleep_holds[..sleep_plan.sleep_hold_count],
    );
    let (mut adc1_opt, mut batt_pin, initial_batt_mv, l1_idle, l2_idle) =
        match (Adc::new(peripherals.ADC1, adc1_cfg), batt_pin) {
            (Ok(adc1), Ok(mut pin)) => {
                let mut adc1 = adc1.into_async();
                let adc_mv = od_esp32::adc::read_averaged_async(&mut adc1, &mut pin)
                    .await
                    .unwrap_or(0);
                let mv = app::TELEMETRY.update_power_from_adc_mv(adc_mv, usb_sense.is_high());
                let l1 = od_esp32::adc::read_averaged_async(&mut adc1, &mut l1_pin)
                    .await
                    .unwrap_or(4095);
                let l2 = od_esp32::adc::read_averaged_async(&mut adc1, &mut l2_pin)
                    .await
                    .unwrap_or(4095);
                (Some(adc1), Some(pin), mv, l1, l2)
            }
            (Err(err), _) => {
                esp_println::println!("ADC1 init failed: {:?}", err);
                (None, None, 0, 4095, 4095)
            }
            (_, Err(err)) => {
                esp_println::println!("ADC1 calibration init failed: {:?}", err);
                (None, None, 0, 4095, 4095)
            }
        };
    let initial_usb = usb_sense.is_high();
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
                "OD-X4 boot ok cpu_pd={} modem_sleep=true spi_hz={} heap_free={} batt={}mV temp_half_c={} usb={} l1={} l2={}",
                cpu_pd,
                spi_speed_hz,
                esp_alloc::HEAP.free(),
                initial_batt_mv,
                initial_temp_half_c,
                initial_usb,
                l1_idle,
                l2_idle
            );
            if let (Some(adc1), Some(pin)) = (adc1_opt.take(), batt_pin.take()) {
                match board_monitor_task(BoardMonitorInputs {
                    adc1,
                    batt_pin: pin,
                    l1_pin,
                    l2_pin,
                    usb_sense,
                    usb_wake_lock,
                    pwr_btn,
                    pwr_latch,
                    sd_cs,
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
            } else {
                // ADC1 failed to initialize so board_monitor_task did not spawn;
                // disarm the WDT rather than looping on 120 s watchdog resets.
                wdt.disable();
            }
            app::run(
                spawner,
                controller,
                #[cfg(feature = "wifi")]
                peripherals.WIFI,
                hw_aes,
                hw_sha,
                epd_spi,
                epd_dc,
                epd_rst,
                epd_busy,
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
