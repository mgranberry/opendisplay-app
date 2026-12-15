#![no_std]
#![no_main]

use defmt_rtt as _;
use embassy_embedded_hal::shared_bus::asynch::spi::SpiDevice;
use embassy_executor::Spawner;
use embassy_nrf::gpio::{Input, Output, Pull};
use embassy_nrf::nvmc::Nvmc;
use embassy_nrf::peripherals::{RNG, SPI3};
use embassy_nrf::saadc::{
    ChannelConfig, Config as SaadcConfig, Gain, Reference, Resolution, Saadc,
};
use embassy_nrf::spim::{self, Frequency, Spim};
use embassy_nrf::{bind_interrupts, rng, saadc};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_time::{Duration, Timer};
use nrf_sdc::{self as sdc, mpsl};
use od_device::epd::WRITE_STAGE_LEN;
use od_device::power::IdleSleepTracker;
use od_nrf::ble::SDC_MEM_SIZE;
use od_nrf::storage::NrfFlashRegion;
use panic_probe as _;
use static_cell::StaticCell;

mod app;

/// Application base address matching `memory.x` (Seeed XIAO nRF52840 Adafruit UF2 layout).
const APP_FLASH_ORIGIN: u32 = 0x0002_7000;
/// 3-sector `PersistentConfigStore` (12 KiB) + 4 KiB bond sector below Adafruit bootloader (`0x000F_4000`).
const CONFIG_FLASH_OFFSET: u32 = 0x000E_8000;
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

#[embassy_executor::task]
async fn board_monitor_task(
    mpsl: &'static mpsl::MultiprotocolServiceLayer<'static>,
    mut saadc: Saadc<'static, 1>,
    mut batt_en: Output<'static>,
) {
    let mut idle_sleep = IdleSleepTracker::new();
    let sample_ms = TELEMETRY_SAMPLE_INTERVAL.as_millis() as u32;

    loop {
        let usb_vbus = od_nrf::power::usb_vbus_present();
        let pin_mv = od_nrf::adc::read_pin_mv_with_enable(&mut saadc, &mut batt_en, false).await;
        let prev_msd = od_device_ble::build_msd_payload_from(app::current_msd_telemetry(false));
        app::TELEMETRY.update_power_from_adc_mv(pin_mv, usb_vbus);
        app::TELEMETRY.update_temperature_half_c(od_nrf::temp::read_half_c(mpsl));
        if od_device_ble::build_msd_payload_from(app::current_msd_telemetry(false)) != prev_msd {
            od_device_ble::notify_msd_telemetry_changed();
        }

        if app::TELEMETRY.take_power_off_requested() {
            defmt::info!("CMD_POWER_OFF -> System OFF");
            od_nrf::power::enter_system_off();
        }

        let stay_awake = usb_vbus || app::TELEMETRY.is_ble_connected();
        if idle_sleep.tick(
            sample_ms,
            stay_awake,
            app::TELEMETRY.sleep_timeout_ms(),
            app::TELEMETRY.deep_sleep_time_seconds(),
            app::TELEMETRY.min_wake_time_seconds(),
        ) {
            defmt::info!("idle timeout -> System OFF");
            od_nrf::power::enter_system_off();
        }

        Timer::after(TELEMETRY_SAMPLE_INTERVAL).await;
    }
}

fn select_spim_frequency(hz: u32) -> Frequency {
    if hz >= 16_000_000 {
        Frequency::M16
    } else if hz >= 8_000_000 {
        Frequency::M8
    } else if hz >= 4_000_000 {
        Frequency::M4
    } else {
        Frequency::M2
    }
}

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    // Forward Nordic MBR IRQs to our UF2 application vector table before enabling interrupts.
    od_nrf::boot::init_adafruit_mbr_vtor(APP_FLASH_ORIGIN);

    let p = embassy_nrf::init(od_nrf::power::init_low_power_config());

    // Power EN04 EPD rail (P1.11) and park EPD control pins safely.
    let _epd_pwr = od_nrf::power::park_pin_high(p.P1_11);
    let epd_cs = od_nrf::power::park_pin_high(p.P1_12);
    let epd_dc = od_nrf::power::park_pin_low(p.P0_31);
    let epd_rst = od_nrf::power::park_pin_high(p.P0_15);
    let epd_busy = Input::new(p.P0_29, Pull::None);

    // Boot persisted FlexTLV config from NVMC before initializing SPIM/BLE.
    let nvmc = Nvmc::new(p.NVMC);
    let flash_region = NrfFlashRegion::new(nvmc, CONFIG_FLASH_OFFSET).ok();
    let boot_cfg = app::boot_config(flash_region);
    let spi_speed_hz = boot_cfg.spi_speed_hz(DEFAULT_SPI_SPEED_HZ);
    let power_cfg = app::build_default_power_config();
    app::TELEMETRY.apply_config(&power_cfg);

    // EasyDMA TX-only SPIM3 for EN04 EPD (SCK=P1.13, MOSI=P1.15).
    let mut spim_cfg = spim::Config::default();
    spim_cfg.frequency = select_spim_frequency(spi_speed_hz);
    let spim = Spim::new_txonly(p.SPI3, Irqs, p.P1_13, p.P1_15, spim_cfg);
    let spi_bus = Mutex::<NoopRawMutex, _>::new(spim);
    let epd_spi = SpiDevice::new(&spi_bus, epd_cs);

    static EPD_STAGE: StaticCell<[u8; WRITE_STAGE_LEN]> = StaticCell::new();
    let epd_stage = EPD_STAGE.init([0u8; WRITE_STAGE_LEN]);

    // SAADC battery divider sense (P0.02 / AIN0, enable = P0.05).
    let mut saadc_cfg = SaadcConfig::default();
    saadc_cfg.resolution = Resolution::_12bit;
    let mut ch_cfg = ChannelConfig::single_ended(p.P0_02);
    ch_cfg.gain = Gain::Gain1_6;
    ch_cfg.reference = Reference::Internal;
    let saadc = Saadc::new(p.SAADC, Irqs, saadc_cfg, [ch_cfg]);
    let batt_en = od_nrf::power::park_pin_low(p.P0_05);

    // Start MPSL (using internal RC LFCLK for boards without a 32.768 kHz crystal).
    let mpsl_p =
        mpsl::Peripherals::new(p.RTC0, p.TIMER0, p.TEMP, p.PPI_CH19, p.PPI_CH30, p.PPI_CH31);
    let clock = mpsl::raw::mpsl_clock_lfclk_cfg_t {
        source: mpsl::raw::MPSL_CLOCK_LF_SRC_RC as u8,
        rc_ctiv: mpsl::raw::MPSL_RECOMMENDED_RC_CTIV as u8,
        rc_temp_ctiv: mpsl::raw::MPSL_RECOMMENDED_RC_TEMP_CTIV as u8,
        accuracy_ppm: mpsl::raw::MPSL_DEFAULT_CLOCK_ACCURACY_PPM as u16,
        skip_wait_lfclk_started: mpsl::raw::MPSL_DEFAULT_SKIP_WAIT_LFCLK_STARTED != 0,
    };
    static MPSL: StaticCell<mpsl::MultiprotocolServiceLayer> = StaticCell::new();
    let mpsl = MPSL.init(mpsl::MultiprotocolServiceLayer::new(mpsl_p, Irqs, clock).unwrap());
    spawner.spawn(mpsl_task(mpsl).unwrap());

    let sdc_p = sdc::Peripherals::new(
        p.PPI_CH17, p.PPI_CH18, p.PPI_CH20, p.PPI_CH21, p.PPI_CH22, p.PPI_CH23, p.PPI_CH24,
        p.PPI_CH25, p.PPI_CH26, p.PPI_CH27, p.PPI_CH28, p.PPI_CH29,
    );
    static RNG_CELL: StaticCell<rng::Rng<'static, embassy_nrf::mode::Async>> = StaticCell::new();
    let rng = RNG_CELL.init(rng::Rng::new(p.RNG, Irqs));
    static SDC_MEM: StaticCell<sdc::Mem<SDC_MEM_SIZE>> = StaticCell::new();
    let sdc_mem = SDC_MEM.init(sdc::Mem::<SDC_MEM_SIZE>::new());
    let controller = od_nrf::ble::build_peripheral_controller(sdc_p, rng, mpsl, sdc_mem).unwrap();

    spawner.spawn(board_monitor_task(mpsl, saadc, batt_en).unwrap());

    defmt::info!("OD-nRF52 EN04 boot ok spi_hz={}", spi_speed_hz);
    app::run(
        controller, epd_spi, epd_dc, epd_rst, epd_busy, epd_stage, boot_cfg,
    )
    .await;
}
