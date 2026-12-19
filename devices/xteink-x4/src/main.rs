#![no_std]
#![no_main]

use embassy_embedded_hal::shared_bus::asynch::spi::SpiDevice;
use embassy_futures::select::select;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_time::{Duration, Instant, Timer};
use esp_alloc as _;
mod app;
mod ota;
#[cfg(feature = "sleep-diagnostics")]
mod sleep_diagnostics;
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
    AdaptivePollCadence, AdcLadderBand, AdcLadderDebouncer, BoardInputPoller, IdleSleepTracker,
    PowerButtonAction, PowerLatchButton, SleepPinPlan,
};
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

#[embassy_executor::task]
async fn watchdog_task(mut wdt: Wdt<TIMG0<'static>>) -> ! {
    loop {
        wdt.feed();
        Timer::after_secs(WDT_FEED_INTERVAL_SECS).await;
    }
}
const BUTTON_POLL_INTERVAL: Duration = Duration::from_millis(25);
const BUTTON_FAST_POLL_MS: u32 = 25;
const BUTTON_SLOW_POLL_MS: u32 = 250;
const BUTTON_BOOST_MS: u32 = 5_000;
const POWER_SAMPLE_INTERVAL_MS: u32 = 5_000;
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
    let mut cadence =
        AdaptivePollCadence::new(BUTTON_FAST_POLL_MS, BUTTON_SLOW_POLL_MS, BUTTON_BOOST_MS);
    let mut poll_ms = BUTTON_FAST_POLL_MS;
    let mut power_sample_ms = 0u32;
    let mut last_temperature = Instant::now();
    #[cfg(feature = "sleep-diagnostics")]
    let mut sleep_reporter = sleep_diagnostics::Reporter::new();
    let mut first_poll = true;
    let mut last_tick = Instant::now();

    loop {
        let dt_ms = if first_poll {
            first_poll = false;
            last_tick = Instant::now();
            0
        } else {
            // Wake immediately on a power-button GPIO edge or at the adaptive poll interval.
            let _ = select(
                Timer::after(Duration::from_millis(u64::from(poll_ms))),
                pwr_btn.wait_for_any_edge(),
            )
            .await;
            let now = Instant::now();
            let elapsed = u32::try_from(now.saturating_duration_since(last_tick).as_millis())
                .unwrap_or(u32::MAX);
            last_tick = now;
            elapsed
        };

        #[cfg(feature = "sleep-diagnostics")]
        let probe_start = Instant::now();
        let l1_raw =
            od_esp32::adc::read_ladder_async(&mut adc1, &mut l1_pin, LADDER_IDLE_FAST_THRESHOLD)
                .await
                .unwrap_or(4095);
        let l2_raw =
            od_esp32::adc::read_ladder_async(&mut adc1, &mut l2_pin, LADDER_IDLE_FAST_THRESHOLD)
                .await
                .unwrap_or(4095);
        let pwr_inverted = app::TELEMETRY.input_inverted(0);
        let usb_high = usb_sense.is_high();
        usb_wake_lock.sync(usb_high);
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
        }
        if let Some(id) = outcome.ladder_edges[1] {
            esp_println::println!("btn={} raw={}", ladder_btn_name(id), l2_raw);
        }

        let prev_msd = od_device_ble::build_msd_payload_from(app::current_msd_telemetry(false));
        app::TELEMETRY.update_buttons(outcome.msd_button_byte, outcome.pressed_edge);
        #[cfg(feature = "sleep-diagnostics")]
        sleep_reporter.update(poll_ms == BUTTON_FAST_POLL_MS);

        power_sample_ms = power_sample_ms.saturating_add(dt_ms);
        if power_sample_ms >= POWER_SAMPLE_INTERVAL_MS {
            power_sample_ms = 0;
            #[cfg(feature = "sleep-diagnostics")]
            let probe_start = Instant::now();
            if let Some(adc_mv) = od_esp32::adc::read_averaged_async(&mut adc1, &mut batt_pin).await
            {
                app::TELEMETRY.update_power_from_adc_mv(adc_mv, usb_high);
            }
            #[cfg(feature = "sleep-diagnostics")]
            sleep_reporter.record(sleep_diagnostics::Probe::Battery, probe_start);
        }
        if last_temperature.elapsed().as_secs() >= od_device::power::TEMPERATURE_INTERVAL_SECS {
            #[cfg(feature = "sleep-diagnostics")]
            let probe_start = Instant::now();
            sample_temperature(tsens.reborrow());
            #[cfg(feature = "sleep-diagnostics")]
            sleep_reporter.record(sleep_diagnostics::Probe::Temperature, probe_start);
            last_temperature = Instant::now();
        }
        if od_device_ble::build_msd_payload_from(app::current_msd_telemetry(false)) != prev_msd {
            od_device_ble::notify_msd_telemetry_changed();
        }

        let stay_awake = usb_high || outcome.pressed_edge || app::TELEMETRY.is_ble_connected();
        let active = stay_awake || outcome.pending_activity;
        #[cfg(feature = "dynamic-cpu-clock")]
        od_esp32::power::set_awake_cpu_speed(active);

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
        poll_ms = cadence.next_interval_ms(active, dt_ms);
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
    let (deep_sleep, cpu_pd) =
        od_esp32::power::start_rtos_with_auto_light_sleep(timer.timer0, peripherals.LPWR);
    spawner.spawn(watchdog_task(timer.wdt).unwrap());
    // BoundedZlibInflater is allocation-free (~1.9 KiB); 64 KiB heap covers esp-radio (~35 KiB) with generous stack headroom.
    // Leave another 8 KiB for the main stack during BLE startup and OTA verification.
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

    let flash_region = match EspFlashRegion::new(peripherals.FLASH, CONFIG_FLASH_OFFSET) {
        Ok(region) => Some(region),
        Err(err) => {
            esp_println::println!("Flash config region init failed: {:?}", err);
            None
        }
    };
    let boot_cfg = app::boot_config(flash_region);
    let spi_speed_hz = boot_cfg.spi_speed_hz(DEFAULT_SPI_SPEED_HZ);

    let spi = match Spi::new(
        peripherals.SPI2,
        SpiConfig::default()
            .with_frequency(Rate::from_hz(spi_speed_hz))
            .with_mode(SpiMode::_0),
    ) {
        Ok(spi) => spi
            .with_sck(peripherals.GPIO8)
            .with_mosi(peripherals.GPIO10)
            .with_miso(peripherals.GPIO7)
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
    let spi_bus = Mutex::<NoopRawMutex, _>::new(spi);
    let epd_cs = od_esp32::power::park_pin_high(peripherals.GPIO21);
    let epd_spi = SpiDevice::new(&spi_bus, epd_cs);
    let epd_dc = od_esp32::power::park_pin_low(peripherals.GPIO4);
    let epd_rst = od_esp32::power::park_pin_high(peripherals.GPIO5);
    let epd_busy = Input::new(
        peripherals.GPIO6,
        InputConfig::default().with_pull(Pull::None),
    );
    static EPD_STAGE: StaticCell<[u8; WRITE_STAGE_LEN]> = StaticCell::new();
    let epd_stage = EPD_STAGE.init([0u8; WRITE_STAGE_LEN]);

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
                }) {
                    Ok(token) => spawner.spawn(token),
                    Err(err) => {
                        esp_println::println!("board_monitor_task spawn failed: {:?}", err)
                    }
                }
            }
            app::run(
                controller, epd_spi, epd_dc, epd_rst, epd_busy, epd_stage, boot_cfg,
            )
            .await;
        }
        Err(err) => esp_println::println!("BLE controller init failed: {:?}", err),
    }
    loop {
        core::hint::spin_loop();
    }
}
