#![no_std]
#![no_main]

use defmt_rtt as _;
use embassy_embedded_hal::shared_bus::asynch::spi::SpiDevice;
use embassy_executor::Spawner;
use embassy_nrf::gpio::{Input, Output, Pull};
use embassy_nrf::interrupt::{self, InterruptExt, Priority};
use embassy_nrf::peripherals::{RNG, SPI3};
use embassy_nrf::saadc::{
    ChannelConfig, Config as SaadcConfig, Gain, Reference, Resolution, Saadc,
};
use embassy_nrf::spim::{self, Frequency, Spim};
use embassy_nrf::{bind_interrupts, rng, saadc};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_time::{Duration, Instant, Timer};
use nrf_sdc::{self as sdc, mpsl};
use od_device::config::DevicePowerConfig;
use od_device::epd::WRITE_STAGE_LEN;
use od_device::power::IdleSleepTracker;
use od_nrf::ble::SDC_MEM_SIZE;
use od_nrf::storage::NrfFlashRegion;
use panic_probe as _;
use static_cell::StaticCell;

mod app;
mod en04;

// Linker symbols are addresses, never dereferenced.
extern "C" {
    static _od_storage_start: u8;
    static _od_storage_end: u8;
}
const TELEMETRY_SAMPLE_INTERVAL: Duration = Duration::from_secs(5);
const DEFAULT_SPI_SPEED_HZ: u32 = 8_000_000;

bind_interrupts!(struct Irqs {
    RNG => rng::InterruptHandler<RNG>;
    SAADC => saadc::InterruptHandler;
    SPIM3 => spim::InterruptHandler<SPI3>;
    EGU0_SWI0 => mpsl::LowPrioInterruptHandler;
    CLOCK_POWER => mpsl::ClockInterruptHandler;
    RADIO => mpsl::HighPrioInterruptHandler;
    TIMER0 => mpsl::HighPrioInterruptHandler;
    RTC0 => mpsl::HighPrioInterruptHandler;
});

#[embassy_executor::task]
async fn mpsl_task(mpsl: &'static mpsl::MultiprotocolServiceLayer<'static>) -> ! {
    mpsl.run().await
}

#[embassy_executor::task(pool_size = 3)]
async fn button_task(mut pin: Input<'static>, id: u8, inverted: bool) {
    use od_device::power::{encode_msd_button_byte, MSD_BUTTON_PRESS_COUNT_MASK};
    let mut pressed = false;
    let mut count = 0u8;
    loop {
        if pressed == inverted {
            pin.wait_for_high().await;
        } else {
            pin.wait_for_low().await;
        }
        Timer::after_millis(20).await;
        let active = pin.is_high() ^ inverted;
        if active != pressed {
            pressed = active;
            if pressed {
                count = count.wrapping_add(1u8) & MSD_BUTTON_PRESS_COUNT_MASK;
            }
            app::TELEMETRY.update_buttons(encode_msd_button_byte(id, count, pressed), pressed);
            od_device_ble::notify_msd_telemetry_changed();
        }
    }
}

fn sleep_with_button_wake(rail: &mut Output<'_>, active_low: bool, wake: &[Option<bool>; 3]) {
    use embassy_nrf::pac::{gpio::vals::Sense, P0};
    // Prevent the GPIOTE handler from clearing SENSE between arming and System OFF.
    cortex_m::interrupt::free(|_| {
        if od_nrf::power::usb_vbus_present() || wake.iter().all(Option::is_none) {
            return;
        }
        rail.set_level(active_low.into());
        for (pin, inverted) in en04::BUTTON_PINS.into_iter().zip(wake) {
            if let Some(inverted) = inverted {
                let sense = if *inverted { Sense::Low } else { Sense::High };
                P0.pin_cnf(pin as usize).modify(|w| w.set_sense(sense));
            }
        }
        od_nrf::power::enter_system_off();
    });
}

#[embassy_executor::task]
async fn board_monitor_task(
    mpsl: &'static mpsl::MultiprotocolServiceLayer<'static>,
    mut saadc: Saadc<'static, 1>,
    mut batt_en: Output<'static>,
    batt_inverted: bool,
    mut rail: Output<'static>,
    active_low: bool,
    wake: [Option<bool>; 3],
) {
    let mut idle_sleep = IdleSleepTracker::new();
    let mut previous = Instant::now();
    let mut button_count = app::TELEMETRY.snapshot().loop_counter;

    loop {
        Timer::after(TELEMETRY_SAMPLE_INTERVAL).await;

        let usb_vbus = od_nrf::power::usb_vbus_present();
        let pin_mv =
            od_nrf::adc::read_pin_mv_with_enable(&mut saadc, &mut batt_en, batt_inverted).await;
        let prev_msd = od_device_ble::build_msd_payload_from(app::current_msd_telemetry(false));
        app::TELEMETRY.update_power_from_nordic_adc_mv(pin_mv, usb_vbus);
        app::TELEMETRY.update_temperature_half_c(od_nrf::temp::read_half_c(mpsl));
        if od_device_ble::build_msd_payload_from(app::current_msd_telemetry(false)) != prev_msd {
            od_device_ble::notify_msd_telemetry_changed();
        }

        let now = Instant::now();
        let elapsed = (now - previous).as_millis();
        previous = now;
        let current_count = app::TELEMETRY.snapshot().loop_counter;
        let button_activity = current_count != button_count;
        button_count = current_count;
        let timed_out = idle_sleep.tick(
            u32::try_from(elapsed).unwrap_or(u32::MAX),
            usb_vbus || button_activity || app::TELEMETRY.is_ble_connected(),
            app::TELEMETRY.sleep_timeout_ms(),
            app::TELEMETRY.deep_sleep_time_seconds(),
            app::TELEMETRY.min_wake_time_seconds(),
        );
        if app::TELEMETRY.take_power_off_requested() || timed_out {
            sleep_with_button_wake(&mut rail, active_low, &wake);
        }
    }
}

fn select_spim_frequency(hz: u32) -> Frequency {
    if hz >= 16_000_000 {
        Frequency::M16
    } else if hz >= 8_000_000 {
        Frequency::M8
    } else if hz >= 4_000_000 {
        Frequency::M4
    } else if hz >= 2_000_000 {
        Frequency::M2
    } else {
        Frequency::M1
    }
}

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    let p = embassy_nrf::init(od_nrf::power::init_low_power_config());
    for irq in [interrupt::RNG, interrupt::SAADC, interrupt::SPIM3] {
        irq.set_priority(Priority::P3);
    }

    // Start MPSL with 1 timeslot session before flash boot so nrf_mpsl::Flash
    // can safely schedule erases and writes without stalling BLE radio events.
    let mpsl_p =
        mpsl::Peripherals::new(p.RTC0, p.TIMER0, p.TEMP, p.PPI_CH19, p.PPI_CH30, p.PPI_CH31);
    let clock = mpsl::raw::mpsl_clock_lfclk_cfg_t {
        source: mpsl::raw::MPSL_CLOCK_LF_SRC_RC as u8,
        rc_ctiv: mpsl::raw::MPSL_RECOMMENDED_RC_CTIV as u8,
        rc_temp_ctiv: mpsl::raw::MPSL_RECOMMENDED_RC_TEMP_CTIV as u8,
        accuracy_ppm: mpsl::raw::MPSL_DEFAULT_CLOCK_ACCURACY_PPM as u16,
        skip_wait_lfclk_started: mpsl::raw::MPSL_DEFAULT_SKIP_WAIT_LFCLK_STARTED != 0,
    };
    static MPSL_SESSION_MEM: StaticCell<mpsl::SessionMem<1>> = StaticCell::new();
    let session_mem = MPSL_SESSION_MEM.init(mpsl::SessionMem::new());
    static MPSL: StaticCell<mpsl::MultiprotocolServiceLayer> = StaticCell::new();
    let mpsl = MPSL.init(
        mpsl::MultiprotocolServiceLayer::with_timeslots(mpsl_p, Irqs, clock, session_mem).unwrap(),
    );
    spawner.spawn(mpsl_task(mpsl).unwrap());

    let mpsl_flash = mpsl::Flash::take(mpsl, p.NVMC);
    let flash_region = NrfFlashRegion::new(
        mpsl_flash,
        core::ptr::addr_of!(_od_storage_start) as u32..core::ptr::addr_of!(_od_storage_end) as u32,
    )
    .ok();
    let mut boot_cfg = app::boot_config_async(flash_region).await;
    let spi_speed_hz = boot_cfg.spi_speed_hz(DEFAULT_SPI_SPEED_HZ);
    let power_cfg = DevicePowerConfig::from_blob(boot_cfg.current_config());
    app::TELEMETRY.apply_config(&power_cfg);

    let mut wake = [None; 3];
    for (index, pin) in [
        p.P0_03.into::<embassy_nrf::gpio::AnyPin>(),
        p.P0_28.into::<embassy_nrf::gpio::AnyPin>(),
        p.P0_04.into::<embassy_nrf::gpio::AnyPin>(),
    ]
    .into_iter()
    .enumerate()
    {
        let Some(id) = power_cfg
            .input_pins
            .iter()
            .position(|&n| n == en04::BUTTON_PINS[index])
        else {
            continue;
        };
        let bit = 1 << id;
        if power_cfg.input_is_used & bit == 0 {
            continue;
        }
        let inverted = power_cfg.input_invert & bit != 0;
        wake[index] = Some(inverted);
        let pull = if power_cfg.input_pullups & bit != 0 {
            Pull::Up
        } else {
            Pull::None
        };
        spawner.spawn(button_task(Input::new(pin, pull), id as u8, inverted).unwrap());
    }
    boot_cfg.set_has_wake_source(wake.iter().any(Option::is_some));

    // Firmware_Unified od_display_pin_init: select boost, cold-cycle once, settle.
    let _boost_select = od_nrf::power::park_pin_low(p.P0_13);
    let active_low = power_cfg.pwr_pin_active_low();
    let mut rail = if active_low {
        od_nrf::power::park_pin_low(p.P1_11)
    } else {
        od_nrf::power::park_pin_high(p.P1_11)
    };
    Timer::after_millis(50).await;
    rail.set_level(active_low.into());
    Timer::after_millis(50).await;
    rail.set_level((!active_low).into());
    Timer::after_millis(800).await;
    let epd_cs = od_nrf::power::park_pin_high(p.P1_12);
    let epd_dc = od_nrf::power::park_pin_low(p.P0_31);
    let epd_rst = od_nrf::power::park_pin_high(p.P0_15);
    let epd_busy = Input::new(p.P0_29, Pull::None);

    // EasyDMA TX-only SPIM3 for EN04 EPD (SCK=P1.13, MOSI=P1.15).
    let mut spim_cfg = spim::Config::default();
    spim_cfg.frequency = select_spim_frequency(spi_speed_hz);
    let spim = Spim::new_txonly(p.SPI3, Irqs, p.P1_13, p.P1_15, spim_cfg);
    let spi_bus = Mutex::<NoopRawMutex, _>::new(spim);
    let epd_spi = SpiDevice::new(&spi_bus, epd_cs);

    static EPD_STAGE: StaticCell<[u8; WRITE_STAGE_LEN]> = StaticCell::new();
    let epd_stage = EPD_STAGE.init([0u8; WRITE_STAGE_LEN]);

    // SAADC battery divider sense (P0.02 / AIN0, enable = P0.05).
    // Take the first battery and temperature reading before starting BLE so
    // TELEMETRY.is_safe_for_write() guards any flash/display write from the very first connection.
    let mut saadc_cfg = SaadcConfig::default();
    saadc_cfg.resolution = Resolution::_12bit;
    let mut ch_cfg = ChannelConfig::single_ended(p.P0_02);
    ch_cfg.gain = Gain::Gain1_6;
    ch_cfg.reference = Reference::Internal;
    let mut saadc = Saadc::new(p.SAADC, Irqs, saadc_cfg, [ch_cfg]);
    let batt_inverted = power_cfg.battery_sense_enable_inverted();
    let mut batt_en = if batt_inverted {
        od_nrf::power::park_pin_high(p.P0_05)
    } else {
        od_nrf::power::park_pin_low(p.P0_05)
    };
    let initial_usb = od_nrf::power::usb_vbus_present();
    let initial_pin_mv =
        od_nrf::adc::read_pin_mv_with_enable(&mut saadc, &mut batt_en, batt_inverted).await;
    app::TELEMETRY.update_power_from_nordic_adc_mv(initial_pin_mv, initial_usb);
    app::TELEMETRY.update_temperature_half_c(od_nrf::temp::read_half_c(mpsl));

    let sdc_p = sdc::Peripherals::new(
        p.PPI_CH17, p.PPI_CH18, p.PPI_CH20, p.PPI_CH21, p.PPI_CH22, p.PPI_CH23, p.PPI_CH24,
        p.PPI_CH25, p.PPI_CH26, p.PPI_CH27, p.PPI_CH28, p.PPI_CH29,
    );
    static RNG_CELL: StaticCell<rng::Rng<'static, embassy_nrf::mode::Async>> = StaticCell::new();
    let rng = RNG_CELL.init(rng::Rng::new(p.RNG, Irqs));
    static SDC_MEM: StaticCell<sdc::Mem<SDC_MEM_SIZE>> = StaticCell::new();
    let sdc_mem = SDC_MEM.init(sdc::Mem::<SDC_MEM_SIZE>::new());
    let controller = od_nrf::ble::build_peripheral_controller_with_tx_power(
        sdc_p,
        rng,
        mpsl,
        sdc_mem,
        power_cfg.tx_power_dbm(),
    )
    .unwrap();

    spawner.spawn(
        board_monitor_task(mpsl, saadc, batt_en, batt_inverted, rail, active_low, wake).unwrap(),
    );

    defmt::info!("OD-nRF52 EN04 boot ok spi_hz={}", spi_speed_hz);
    app::run(
        controller, epd_spi, epd_dc, epd_rst, epd_busy, epd_stage, boot_cfg,
    )
    .await;
}
