#![no_std]
#![no_main]

#[cfg(feature = "rtt")]
use defmt_rtt as _;

#[cfg(not(feature = "rtt"))]
mod noop_defmt {
    #[defmt::global_logger]
    struct NoopLogger;

    unsafe impl defmt::Logger for NoopLogger {
        fn acquire() {}
        unsafe fn flush() {}
        unsafe fn release() {}
        unsafe fn write(_bytes: &[u8]) {}
    }
}
use embassy_executor::Spawner;
#[cfg(od_board_qspi_dfu)]
use embassy_nrf::peripherals::QSPI;
use embassy_nrf::peripherals::{RNG, SPI2, USBD};
#[cfg(od_board_qspi_dfu)]
use embassy_nrf::qspi;
use embassy_nrf::spim;
use embassy_nrf::usb;
use embassy_nrf::{bind_interrupts, rng, saadc};
use embassy_time::Timer;
#[cfg(feature = "ble")]
use nrf_sdc as sdc;
use nrf_sdc::mpsl;
use od_device::config::DevicePowerConfig;
use od_nrf::storage::{NrfFlashRegion, SharedFlash};
use static_cell::StaticCell;

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    cortex_m::interrupt::disable();
    let lr: u32;
    let sp: u32;
    let ipsr: u32;
    unsafe {
        core::arch::asm!(
            "mov {lr}, lr",
            "mov {sp}, sp",
            "mrs {ipsr}, ipsr",
            lr = out(reg) lr,
            sp = out(reg) sp,
            ipsr = out(reg) ipsr,
            options(nomem, nostack, preserves_flags),
        );
    }
    let nvmc_cfg = embassy_nrf::pac::NVMC.config().read().0;
    reset_log::panic(lr, sp, ipsr, nvmc_cfg);
    // Brief Red LED flash if USB-powered (P0.26 active-low), then clean system reset
    // so battery units never sit draining the cell and boot-loop recovery can run.
    if od_nrf::power::usb_vbus_present() {
        od_nrf::power::drive_pin_level(6, true);
        od_nrf::power::drive_pin_level(30, true);
        od_nrf::power::drive_pin_level(26, false);
        cortex_m::asm::delay(16_000_000); // ~250 ms at 64 MHz
        od_nrf::power::drive_pin_level(26, true);
    }
    cortex_m::peripheral::SCB::sys_reset()
}

#[cortex_m_rt::exception]
unsafe fn HardFault(ef: &cortex_m_rt::ExceptionFrame) -> ! {
    reset_log::hard_fault(ef.pc());
    // Brief Magenta flash if USB-powered, then clean system reset.
    if od_nrf::power::usb_vbus_present() {
        od_nrf::power::drive_pin_level(30, true);
        od_nrf::power::drive_pin_level(26, false);
        od_nrf::power::drive_pin_level(6, false);
        cortex_m::asm::delay(16_000_000); // ~250 ms at 64 MHz
        od_nrf::power::drive_pin_level(26, true);
        od_nrf::power::drive_pin_level(6, true);
    }
    cortex_m::peripheral::SCB::sys_reset()
}

mod app;
mod en04;
#[cfg(not(od_board_qspi_dfu))]
#[cfg_attr(not(feature = "ble"), allow(dead_code))]
mod ota;
#[cfg(od_board_qspi_dfu)]
#[path = "../../xiao-nrf52/src/ota.rs"]
#[cfg_attr(not(feature = "ble"), allow(dead_code))]
mod ota;
#[cfg_attr(not(feature = "ble"), allow(dead_code))]
mod reset_log;
#[cfg(feature = "thread")]
mod thread;
mod usb_serial;

pub(crate) use app::monitor::POWER_OFF_WAKE;
use app::monitor::{
    led_pattern_task, run_board_monitor, usb_console_task, watchdog_task, BoardMonitorHw,
    VbusInterruptHandler,
};

// Linker symbols are addresses, never dereferenced.
extern "C" {
    static _od_storage_start: u8;
    static _od_storage_end: u8;
}

#[cfg(all(not(feature = "thread"), not(od_board_qspi_dfu)))]
bind_interrupts!(pub(crate) struct Irqs {
    RNG => rng::InterruptHandler<RNG>;
    SAADC => saadc::InterruptHandler;
    SPI2 => spim::InterruptHandler<SPI2>;
    USBD => usb::InterruptHandler<USBD>;
    EGU0_SWI0 => mpsl::LowPrioInterruptHandler;
    CLOCK_POWER => mpsl::ClockInterruptHandler, VbusInterruptHandler;
    RADIO => mpsl::HighPrioInterruptHandler;
    TIMER0 => mpsl::HighPrioInterruptHandler;
    RTC0 => mpsl::HighPrioInterruptHandler;
});

#[cfg(all(not(feature = "thread"), od_board_qspi_dfu))]
bind_interrupts!(pub(crate) struct Irqs {
    QSPI => qspi::InterruptHandler<QSPI>;
    RNG => rng::InterruptHandler<RNG>;
    SAADC => saadc::InterruptHandler;
    SPI2 => spim::InterruptHandler<SPI2>;
    USBD => usb::InterruptHandler<USBD>;
    EGU0_SWI0 => mpsl::LowPrioInterruptHandler;
    CLOCK_POWER => mpsl::ClockInterruptHandler, VbusInterruptHandler;
    RADIO => mpsl::HighPrioInterruptHandler;
    TIMER0 => mpsl::HighPrioInterruptHandler;
    RTC0 => mpsl::HighPrioInterruptHandler;
});

#[cfg(all(feature = "thread", not(od_board_qspi_dfu)))]
bind_interrupts!(pub(crate) struct Irqs {
    RNG => rng::InterruptHandler<RNG>;
    SAADC => saadc::InterruptHandler;
    SPI2 => spim::InterruptHandler<SPI2>;
    USBD => usb::InterruptHandler<USBD>;
    EGU0_SWI0 => mpsl::LowPrioInterruptHandler, nrf_802154::EguInterruptHandler;
    CLOCK_POWER => mpsl::ClockInterruptHandler, VbusInterruptHandler;
    RADIO => mpsl::HighPrioInterruptHandler;
    TIMER0 => mpsl::HighPrioInterruptHandler;
    RTC0 => mpsl::HighPrioInterruptHandler;
    RTC2 => nrf_802154::LpTimerInterruptHandler;
});

#[cfg(all(feature = "thread", od_board_qspi_dfu))]
bind_interrupts!(pub(crate) struct Irqs {
    QSPI => qspi::InterruptHandler<QSPI>;
    RNG => rng::InterruptHandler<RNG>;
    SAADC => saadc::InterruptHandler;
    SPI2 => spim::InterruptHandler<SPI2>;
    USBD => usb::InterruptHandler<USBD>;
    EGU0_SWI0 => mpsl::LowPrioInterruptHandler, nrf_802154::EguInterruptHandler;
    CLOCK_POWER => mpsl::ClockInterruptHandler, VbusInterruptHandler;
    RADIO => mpsl::HighPrioInterruptHandler;
    TIMER0 => mpsl::HighPrioInterruptHandler;
    RTC0 => mpsl::HighPrioInterruptHandler;
    RTC2 => nrf_802154::LpTimerInterruptHandler;
});

// nRF52840 / Seeed XIAO nRF52840 Plus has an external 32.768 kHz crystal (20 ppm) on P0.00/P0.01;
// falls back to LFRC (500 ppm) if the crystal absent or fails to start.
const BOARD_CLOCKS: od_device::power::BoardClocks = od_device::power::BoardClocks {
    lfclk: od_device::power::LowFreqClockDiscovery::ProbeExternalXtal32k {
        xtal_accuracy_ppm: 20,
        rc_accuracy_ppm: od_device::power::DEFAULT_RC_ACCURACY_PPM,
        reserved_pins: Some((0, 1)),
        probe_timeout_ms: 500,
    },
    hf_xtal_ble_lp_fallback: false,
};

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    let (nrf_cfg, active_clock_plan) =
        od_nrf::power::init_low_power_config_with_clocks(BOARD_CLOCKS);
    let boot_usb = od_nrf::power::usb_vbus_present();
    let p = embassy_nrf::init(nrf_cfg);
    reset_log::report_and_arm();
    let watchdog = app::board_hw::init_watchdog(p.WDT);
    app::board_hw::configure_nvic_priorities();

    #[cfg(od_board_qspi_dfu)]
    let (jedec, qspi_present, qspi_dfu) =
        app::board_hw::init_qspi_dfu(p.QSPI, p.P0_21, p.P0_25, p.P0_20, p.P0_24, p.P0_22, p.P0_23);

    if boot_usb {
        od_nrf::power::drive_pin_level(26, true);
        od_nrf::power::drive_pin_level(30, true);
        od_nrf::power::drive_pin_level(6, false);
    }
    app::board_hw::clear_bootloader_power_irqs(boot_usb);
    Timer::after_millis(100).await;

    let mpsl_p =
        mpsl::Peripherals::new(p.RTC0, p.TIMER0, p.TEMP, p.PPI_CH19, p.PPI_CH30, p.PPI_CH31);
    let (mpsl, clock) = match app::board_hw::init_mpsl(spawner, mpsl_p, active_clock_plan) {
        Ok(pair) => pair,
        Err(err) => app::board_hw::report_mpsl_failure_and_reboot(p.USBD, boot_usb, &err).await,
    };
    spawner.spawn(usb_console_task(p.USBD, clock).unwrap());
    if boot_usb {
        Timer::after_millis(2500).await;
    }
    #[cfg(not(od_board_qspi_dfu))]
    usb_println!("stage 3: flash");
    #[cfg(od_board_qspi_dfu)]
    usb_println!(
        "stage 3: flash (QSPI DFU 896K present={} jedec={:02x}{:02x}{:02x})",
        qspi_present,
        jedec[0],
        jedec[1],
        jedec[2]
    );
    Timer::after_millis(20).await;

    static SHARED_FLASH: StaticCell<SharedFlash> = StaticCell::new();
    let shared_flash = SHARED_FLASH.init(SharedFlash::new(
        od_nrf::timeslot_flash::TimeslotFlash::take(mpsl, p.NVMC),
    ));
    #[cfg(not(od_board_qspi_dfu))]
    spawner.spawn(ota::erase_worker(shared_flash).unwrap());
    #[cfg(od_board_qspi_dfu)]
    spawner.spawn(ota::erase_worker(qspi_dfu, shared_flash).unwrap());

    let epd_stage = app::board_hw::init_epd_stage();
    let (crypto, rng) = od_nrf::crypto::init(mpsl, p.RNG, Irqs);
    #[cfg(not(feature = "ble"))]
    let _ = rng;
    let flash_region = NrfFlashRegion::new(
        shared_flash,
        core::ptr::addr_of!(_od_storage_start) as u32..core::ptr::addr_of!(_od_storage_end) as u32,
    )
    .ok();
    let mut sleep_lock = od_device::power::SleepLock::new();
    let mut ready = od_nrf::power::Ready::boot_stateless(&mut sleep_lock);

    let (sleep_plan, preserve_xiao_qspi_csn) = {
        let access = ready.awake();
        let lock = access.lock();
        let mut boot_cfg = app::boot_config_async(flash_region, epd_stage, crypto, lock).await;
        usb_println!("stage 4: gpio+rail");
        Timer::after_millis(20).await;
        #[cfg(feature = "ble")]
        let controller;
        #[cfg(feature = "thread")]
        let thread_radio;
        let (sleep_plan, preserve_xiao_qspi_csn, monitor_hw, panel) = {
            let power_cfg = DevicePowerConfig::from_blob(boot_cfg.current_config());
            app::TELEMETRY.apply_config(&power_cfg);

            let mut board = app::board_hw::wire_board_hardware(
                spawner,
                boot_cfg.current_config(),
                &power_cfg,
                app::board_hw::nrf_gpio_bank!(p),
                p.SPI2,
                p.SAADC,
                clock,
                epd_stage,
                boot_usb,
                #[cfg(od_board_qspi_dfu)]
                qspi_present,
            );
            boot_cfg.set_has_wake_source(board.sleep_plan.can_enter_deep_sleep());
            boot_cfg.set_validated_leds(board.validated_leds);
            app::board_hw::sample_initial_telemetry(&mut board, mpsl).await;

            usb_println!(
                "stage 6: sdc batt_mv={}",
                app::TELEMETRY.snapshot().battery_mv
            );
            Timer::after_millis(20).await;

            #[cfg(feature = "thread")]
            {
                let radio_p = nrf_802154::RadioPeripherals::new(p.EGU0, p.TIMER2, p.RTC2);
                let radio = nrf_802154::Radio::new(p.RADIO, radio_p, Irqs, mpsl);
                thread_radio = (radio, crypto.domain_seed(0x3C));
            }

            #[cfg(feature = "ble")]
            {
                let sdc_p = sdc::Peripherals::new(
                    p.PPI_CH17, p.PPI_CH18, p.PPI_CH20, p.PPI_CH21, p.PPI_CH22, p.PPI_CH23,
                    p.PPI_CH24, p.PPI_CH25, p.PPI_CH26, p.PPI_CH27, p.PPI_CH28, p.PPI_CH29,
                );
                controller =
                    match app::board_hw::init_ble_sdc(sdc_p, rng, mpsl, power_cfg.tx_power_dbm()) {
                        Ok(c) => c,
                        Err(err) => {
                            app::board_hw::report_sdc_failure_and_reboot(boot_usb, &err).await
                        }
                    };
            }
            if let Ok((_wdt, [wdt_handle])) = watchdog {
                spawner.spawn(watchdog_task(wdt_handle).unwrap());
            }
            spawner.spawn(led_pattern_task().unwrap());
            app::board_hw::finish_boot_usb_leds(
                boot_usb,
                power_cfg.has_xiao_init(),
                &board.reserved_pins,
            )
            .await;

            log_boot_banner(
                board.display_bus,
                board.rail_cfg.map(|r| (r.pin, r.active_low)),
                board.input_count,
                power_cfg.tx_power_dbm(),
            );

            let sleep_plan = board.sleep_plan;
            let preserve_xiao_qspi_csn = board.preserve_xiao_qspi_csn;
            let monitor_hw = BoardMonitorHw {
                mpsl,
                saadc: board.saadc,
                batt_en: board.batt_en,
                batt_inverted: board.batt_inverted,
                internal_vdd: board.internal_vdd,
                charger_cfg: board.charger_cfg,
                sleep_plan,
            };
            (sleep_plan, preserve_xiao_qspi_csn, monitor_hw, board.panel)
        };
        let monitor_fut = run_board_monitor(monitor_hw, &access);
        #[cfg(all(feature = "ble", not(feature = "thread")))]
        let app_fut = app::run(controller, panel, boot_cfg, shared_flash);
        #[cfg(all(feature = "ble", feature = "thread"))]
        let app_fut = app::run(
            controller,
            Some(thread_radio),
            panel,
            boot_cfg,
            shared_flash,
        );
        #[cfg(all(feature = "thread", not(feature = "ble")))]
        let app_fut = app::run_thread_only(thread_radio, panel, boot_cfg, shared_flash);
        #[cfg(not(any(feature = "ble", feature = "thread")))]
        compile_error!("Enable at least one transport feature: `ble` and/or `thread`.");

        embassy_futures::select::select(app_fut, monitor_fut).await;
        (sleep_plan, preserve_xiao_qspi_csn)
    };

    // Awake borrows (`app_fut`, `monitor_fut`, `awake`) have dropped with zero active
    // `SleepLock` guards; audit hardware registers and enter System OFF through
    // `Ready::prepare_shutdown`.
    let ctx = od_nrf::power::nrf52840_system_off_context(false, true);
    let extra: &[u8] = if preserve_xiao_qspi_csn { &[25] } else { &[] };
    let audit = od_nrf::power::audit_idle_peripherals_for_shutdown();
    match ready.prepare_shutdown(&sleep_plan, ctx, audit) {
        Ok(prepared) => {
            od_nrf::power::enter_system_off_with_plan(prepared, extra);
            // Returns only if USB VBUS appeared before the System OFF critical section.
            od_nrf::power::reboot();
        }
        Err(_) => od_nrf::power::reboot(),
    }
}

#[inline(never)]
fn log_boot_banner(
    display_bus: od_device::config::ResolvedDisplayBus,
    rail_cfg: Option<(u8, bool)>,
    input_count: usize,
    tx_power_dbm: i8,
) {
    let snap = app::TELEMETRY.snapshot();
    defmt::info!("OD-nRF52 boot ok spi_hz={}", display_bus.speed_hz);
    usb_println!(
        "OD-nRF52 boot ok cfg_pins={} sck={} mosi={} miso={:?} cs={} cs2={:?} dc={} rst={} busy={} spi_hz={} batt={}mV temp_half_c={} usb={} chg={} rail={:?} inputs={} tx_dbm={}",
        display_bus.from_config,
        display_bus.sck,
        display_bus.mosi,
        display_bus.miso,
        display_bus.cs,
        display_bus.cs2,
        display_bus.dc,
        display_bus.rst,
        display_bus.busy,
        display_bus.speed_hz,
        snap.battery_mv,
        snap.temperature_half_c,
        snap.usb_powered,
        snap.charging,
        rail_cfg,
        input_count,
        tx_power_dbm
    );
}
