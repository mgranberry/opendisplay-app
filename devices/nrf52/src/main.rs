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
use embassy_embedded_hal::shared_bus::asynch::spi::SpiDevice;
use embassy_executor::Spawner;
use embassy_nrf::gpio::{AnyPin, Input, Level, Output, OutputDrive, Pull};
use embassy_nrf::interrupt::{self, InterruptExt, Priority};
#[cfg(od_board_qspi_dfu)]
use embassy_nrf::peripherals::QSPI;
use embassy_nrf::peripherals::{RNG, SPI2, USBD};
#[cfg(od_board_qspi_dfu)]
use embassy_nrf::qspi::{
    self, AddressMode, Config as QspiConfig, DeepPowerDownConfig, Frequency as QspiFrequency, Qspi,
    ReadOpcode, SpiMode, WriteOpcode, WritePageSize,
};
use embassy_nrf::saadc::{
    AnyInput, ChannelConfig, Config as SaadcConfig, Gain, Input as SaadcInput, Reference,
    Resolution, Saadc, VddInput,
};
use embassy_nrf::spim::{self, Frequency, Spim};
use embassy_nrf::usb::{self, vbus_detect::SoftwareVbusDetect, Driver as UsbDriver};
use embassy_nrf::wdt::{Config as WdtConfig, HaltConfig, SleepConfig, Watchdog, WatchdogHandle};
use embassy_nrf::{bind_interrupts, rng, saadc, Peri};
use embassy_sync::blocking_mutex::raw::{CriticalSectionRawMutex, NoopRawMutex};
use embassy_sync::mutex::Mutex;
use embassy_sync::signal::Signal;
use embassy_sync::watch::Watch;
use embassy_time::{Instant, Timer};
#[cfg(feature = "ble")]
use nrf_sdc as sdc;
use nrf_sdc::mpsl;
use od_device::config::{
    BatterySenseSource, ChargerConfig, DevicePowerConfig, InputPull, PowerLatchMode,
    ResolvedDisplayBus,
};
use od_device::epd::WRITE_STAGE_LEN;
use od_device::power::{telemetry_sample_interval_ms, SleepPinPlan};
#[cfg(feature = "ble")]
use od_nrf::ble::SDC_MEM_SIZE;
use od_nrf::hfclk::SharedHfclk;
use od_nrf::power::NRF52840_MAX_PIN;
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

// Linker symbols are addresses, never dereferenced.
extern "C" {
    static _od_storage_start: u8;
    static _od_storage_end: u8;
}

/// Latest USB VBUS state, published from the shared `CLOCK_POWER` IRQ on `USBDETECTED`/`USBREMOVED`
/// so the board monitor and USB console never poll VBUS.
static VBUS_PRESENT: Watch<CriticalSectionRawMutex, bool, 2> = Watch::new();

static USB_READY: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Wakes the board monitor for an accepted `CMD_POWER_OFF` instead of waiting out the slow
/// battery sampling interval.
pub(crate) static POWER_OFF_WAKE: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Runs alongside MPSL's clock handler; only consumes USB power events.
struct VbusInterruptHandler;

impl interrupt::typelevel::Handler<interrupt::typelevel::CLOCK_POWER> for VbusInterruptHandler {
    unsafe fn on_interrupt() {
        let pwr = embassy_nrf::pac::POWER;
        let detected = pwr.events_usbdetected().read() != 0;
        let removed = pwr.events_usbremoved().read() != 0;
        if detected {
            pwr.events_usbdetected().write_value(0);
        }
        if removed {
            pwr.events_usbremoved().write_value(0);
        }
        if pwr.events_usbpwrrdy().read() != 0 {
            pwr.events_usbpwrrdy().write_value(0);
            USB_READY.signal(());
        }
        if detected || removed {
            VBUS_PRESENT
                .sender()
                .send(od_nrf::power::usb_vbus_present());
        }
    }
}

/// Enable USB VBUS and regulator-ready interrupts (call after MPSL owns `CLOCK_POWER`).
fn enable_vbus_interrupts() {
    let pwr = embassy_nrf::pac::POWER;
    pwr.events_usbdetected().write_value(0);
    pwr.events_usbremoved().write_value(0);
    pwr.events_usbpwrrdy().write_value(0);
    pwr.intenset().write(|w| {
        w.set_usbdetected(true);
        w.set_usbremoved(true);
        w.set_usbpwrrdy(true);
    });
}

#[cfg(all(not(feature = "thread"), not(od_board_qspi_dfu)))]
bind_interrupts!(struct Irqs {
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
bind_interrupts!(struct Irqs {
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
bind_interrupts!(struct Irqs {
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
bind_interrupts!(struct Irqs {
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

/// Hardware WDT timeout (120 s covers long Spectra 6 refreshes and UF2 bootloader handoff).
const WDT_TIMEOUT_SECS: u32 = 120;
/// Watchdog pet cadence (30 s wakes the CPU for ~5 us, <0.01 uA average).
const WDT_PET_INTERVAL_SECS: u64 = 30;

#[embassy_executor::task]
async fn watchdog_task(mut handle: WatchdogHandle) -> ! {
    loop {
        handle.pet();
        Timer::after_secs(WDT_PET_INTERVAL_SECS).await;
    }
}

/// Allow up to ten seconds for USB diagnostics before resetting a failed
/// trial image. On battery, reset without waiting for a host.
async fn report_startup_failure(stage: &str, err: &impl core::fmt::Debug) {
    for _ in 0..5 {
        if !od_nrf::power::usb_vbus_present() {
            break;
        }
        usb_println!("{} failed: {:?}, rebooting", stage, err);
        Timer::after_secs(2).await;
    }
}

#[embassy_executor::task]
async fn usb_console_task(mut usbd: Peri<'static, USBD>, clock: &'static SharedHfclk) -> ! {
    use embassy_futures::select::{select, Either};
    let mut edges = VBUS_PRESENT.receiver().unwrap();
    loop {
        // Consume any old edge before sampling the physical level. Even a fast
        // unplug/replug that coalesces to "present" starts a fresh session.
        edges.try_get();
        if !od_nrf::power::usb_vbus_present() {
            edges.changed().await;
            continue;
        }
        let _lease = match select(edges.changed(), clock.acquire()).await {
            Either::First(_) => continue,
            Either::Second(Ok(lease)) => lease,
            Either::Second(Err(_)) => {
                // Never enumerate on an unconfirmed crystal.
                select(edges.changed(), Timer::after_millis(100)).await;
                continue;
            }
        };
        let vbus = SoftwareVbusDetect::new(true, false);
        let driver = UsbDriver::new(usbd.reborrow(), Irqs, &vbus);
        let detached = async {
            while !embassy_nrf::pac::POWER.usbregstatus().read().outputrdy() {
                if matches!(
                    select(edges.changed(), USB_READY.wait()).await,
                    Either::First(_)
                ) {
                    vbus.detected(false);
                    return;
                }
            }
            vbus.ready();
            edges.changed().await;
            vbus.detected(false);
        };
        usb_serial::run_usb_serial(driver, detached).await;
    }
}

#[embassy_executor::task]
async fn mpsl_task(mpsl: &'static mpsl::MultiprotocolServiceLayer<'static>) -> ! {
    mpsl.run().await
}

#[embassy_executor::task(pool_size = 8)]
async fn button_task(mut pin: Input<'static>, id: u8, inverted: bool) {
    use embassy_futures::select::{select, Either};
    use od_device::power::{encode_msd_button_byte, MSD_BUTTON_PRESS_COUNT_MASK};
    let mut pressed = false;
    let mut count = 0u8;
    loop {
        if pressed && id == 0 {
            let wait_release = async {
                if inverted {
                    pin.wait_for_high().await;
                } else {
                    pin.wait_for_low().await;
                }
            };
            if matches!(
                select(wait_release, Timer::after_secs(3)).await,
                Either::Second(())
            ) {
                app::CLAIM_WINDOW.open();
                crate::usb_println!(
                    "sec2: claim mode opened ({}s) via button 0 hold",
                    app::CLAIM_WINDOW.remaining_s()
                );
                if inverted {
                    pin.wait_for_high().await;
                } else {
                    pin.wait_for_low().await;
                }
            }
        } else if pressed == inverted {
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
            app::notify_msd_changed();
            app::notify_telemetry_event(true);
        }
    }
}

#[embassy_executor::task]
async fn board_monitor_task(
    mpsl: &'static mpsl::MultiprotocolServiceLayer<'static>,
    mut saadc: od_nrf::adc::DormantSaadc<'static>,
    mut batt_en: Option<Output<'static>>,
    batt_inverted: bool,
    internal_vdd: bool,
    charger_cfg: ChargerConfig,
    sleep_plan: SleepPinPlan,
    preserve_xiao_qspi_csn: bool,
) {
    let mut vbus_rx = VBUS_PRESENT.receiver().unwrap();
    let mut last_temperature = Instant::now();
    let mut battery_policy = od_device::power::BatterySamplerPolicy::default();
    app::TELEMETRY.seed_battery_policy(&mut battery_policy);
    loop {
        let interval_ms = telemetry_sample_interval_ms(od_nrf::power::usb_vbus_present());
        // Sample on the slow battery cadence, but immediately on a VBUS plug/unplug or power-off.
        embassy_futures::select::select3(
            Timer::after_millis(u64::from(interval_ms)),
            vbus_rx.changed(),
            POWER_OFF_WAKE.wait(),
        )
        .await;

        let usb_vbus = od_nrf::power::usb_vbus_present();
        if let Some(charging) = od_nrf::power::read_charge_state(charger_cfg, usb_vbus) {
            app::TELEMETRY.update_charging(charging);
        }
        let prev_msd = od_device::control::build_msd_payload_from(app::current_msd_telemetry());
        let now_ms = Instant::now().as_millis();
        if app::TELEMETRY.can_sample_battery_now(&mut battery_policy, now_ms) {
            let measured_mv = od_nrf::adc::read_pin_mv_with_optional_enable(
                &mut saadc,
                batt_en.as_mut(),
                batt_inverted,
            )
            .await;
            let scaled_mv = if internal_vdd {
                measured_mv
            } else {
                app::TELEMETRY.scale_nordic_adc_mv(measured_mv)
            };
            let _ = app::TELEMETRY.record_battery_sample(
                &mut battery_policy,
                scaled_mv,
                now_ms,
                usb_vbus,
            );
        } else {
            app::TELEMETRY.update_usb_powered(usb_vbus);
        }
        if last_temperature.elapsed().as_secs() >= od_device::power::TEMPERATURE_INTERVAL_SECS {
            app::TELEMETRY.update_temperature_half_c(od_nrf::temp::read_half_c(mpsl));
            last_temperature = Instant::now();
        }
        if od_device::control::build_msd_payload_from(app::current_msd_telemetry()) != prev_msd {
            app::notify_ble_msd_changed();
            app::notify_telemetry_event(false);
        }

        // Idle System OFF is disabled (no RTC timer wake on nRF52840), but explicit
        // CMD_POWER_OFF is still honored when off USB and a button/analog wake exists.
        if app::TELEMETRY.take_power_off_requested() {
            let extra: &[u8] = if preserve_xiao_qspi_csn { &[25] } else { &[] };
            od_nrf::power::enter_system_off_with_plan(&sleep_plan, extra);
        }
    }
}

fn to_embassy_pull(pull: InputPull) -> Pull {
    match pull {
        InputPull::None => Pull::None,
        InputPull::Up => Pull::Up,
        InputPull::Down => Pull::Down,
    }
}

fn select_spim_frequency(hz: u32) -> Frequency {
    // SPIM2 supports up to 8 MHz EasyDMA cleanly (avoids nRF52840 SPIM3 Errata 195/198).
    if hz >= 8_000_000 {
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
    let mut nrf_cfg = od_nrf::power::init_low_power_config();
    // Seeed XIAO nRF52840 Plus has an external 32.768 kHz LFCLK crystal; keep
    // HFCLK on Internal so MPSL is the sole owner of HFXO (requested on demand
    // by radio events and `SharedHfclk` for USB/EPD).
    nrf_cfg.lfclk_source = embassy_nrf::config::LfclkSource::ExternalXtal;
    nrf_cfg.hfclk_source = embassy_nrf::config::HfclkSource::Internal;
    let boot_usb = od_nrf::power::usb_vbus_present();
    let p = embassy_nrf::init(nrf_cfg);
    reset_log::report_and_arm();
    // Arm the 32.768 kHz hardware WDT (120 s timeout, runs in System ON sleep, pauses under debugger).
    let mut wdt_cfg = WdtConfig::default();
    wdt_cfg.timeout_ticks = WDT_TIMEOUT_SECS * 32_768;
    wdt_cfg.action_during_sleep = SleepConfig::Run;
    wdt_cfg.action_during_debug_halt = HaltConfig::Pause;
    // Arm now, but start feeding only after both MPSL and SDC have initialized.
    // The watchdog remains armed if startup or the diagnostic console stalls.
    let watchdog = Watchdog::try_new(p.WDT, wdt_cfg);
    // Keep all application/peripheral IRQs strictly below MPSL & nrf-802154
    // low-priority IRQs (`EGU0_SWI0`, `CLOCK_POWER`, `NRF_802154_SWI_PRIORITY` = P4).
    for irq in [
        #[cfg(od_board_qspi_dfu)]
        interrupt::QSPI,
        interrupt::RNG,
        interrupt::SAADC,
        interrupt::SPI2,
        interrupt::USBD,
    ] {
        irq.set_priority(Priority::P5);
    }
    // `nrf-802154` unmasks `RTC2` without setting its NVIC priority, which would
    // leave it at reset-default P0 (same as MPSL RADIO/TIMER0/RTC0). Place it
    // at P4 alongside `EGU0_SWI0` (below MPSL P0, above P5 app peripherals).
    #[cfg(feature = "thread")]
    interrupt::RTC2.set_priority(Priority::P4);

    #[cfg(od_board_qspi_dfu)]
    let (jedec, qspi_present, qspi_dfu) = {
        // Initialize XIAO nRF52840 Plus onboard 2 MiB P25Q16H QSPI NOR flash for DFU staging
        // with hardware Deep Power-Down (<1 uA idle).
        let mut qspi_cfg = QspiConfig::default();
        qspi_cfg.read_opcode = ReadOpcode::Fastread;
        qspi_cfg.write_opcode = WriteOpcode::Pp;
        qspi_cfg.write_page_size = WritePageSize::_256bytes;
        qspi_cfg.frequency = QspiFrequency::M16;
        qspi_cfg.spi_mode = SpiMode::Mode0;
        qspi_cfg.address_mode = AddressMode::_24bit;
        qspi_cfg.capacity = 2 * 1024 * 1024;
        qspi_cfg.deep_power_down = Some(DeepPowerDownConfig {
            enter_time: 1,
            exit_time: 3,
        });
        let mut ext_qspi = Qspi::new(
            p.QSPI, Irqs, p.P0_21, p.P0_25, p.P0_20, p.P0_24, p.P0_22, p.P0_23, qspi_cfg,
        );
        // Release P25Q16H from Deep Power-Down (0xAB) left by stage-2 bootloader drop.
        let _ = ext_qspi.blocking_custom_instruction(0xAB, &[], &mut []);
        cortex_m::asm::delay(3200); // >30 us tRES1 at 64 MHz
        let mut jedec = [0u8; 3];
        let _ = ext_qspi.blocking_custom_instruction(0x9F, &[], &mut jedec);
        let qspi_present = jedec != [0x00, 0x00, 0x00] && jedec != [0xFF, 0xFF, 0xFF];
        (jedec, qspi_present, ota::init_qspi_dfu(ext_qspi))
    };

    // XIAO nRF52840 Plus RGB LEDs (active-low: Red=P0.26, Green=P0.30, Blue=P0.06).
    // Only drive status LEDs while USB-powered so battery current stays minimal.
    if boot_usb {
        od_nrf::power::drive_pin_level(26, true); // Red off
        od_nrf::power::drive_pin_level(30, true); // Green off
        od_nrf::power::drive_pin_level(6, false); // Blue on: entered main()
    }

    {
        let pwr = embassy_nrf::pac::POWER;
        let clk = embassy_nrf::pac::CLOCK;
        usb_println!(
            "stage 1: mpsl vddh={} usb={} pwr_int={:#x} clk_int={:#x} lf={:#x} hf={:#x}",
            od_nrf::power::is_high_voltage_vddh(),
            boot_usb,
            pwr.intenset().read().0,
            clk.intenset().read().0,
            clk.lfclkstat().read().0,
            clk.hfclkstat().read().0
        );
        // Clear any stale POWER/CLOCK interrupts left enabled by the UF2 bootloader
        // before MPSL enables the shared CLOCK_POWER IRQ.
        pwr.intenclr().write(|w| w.0 = u32::MAX);
        pwr.events_usbdetected().write_value(0);
        pwr.events_usbremoved().write_value(0);
        pwr.events_usbpwrrdy().write_value(0);
        clk.intenclr().write(|w| w.0 = u32::MAX);
    }
    Timer::after_millis(100).await;

    // Start MPSL with 1 timeslot session before flash boot so nrf_mpsl::Flash
    // can safely schedule erases and writes without stalling BLE radio events.
    // XIAO nRF52840 Plus has an external 32.768 kHz crystal (20 ppm), eliminating
    // periodic HFXO RC calibration and tightening BLE RX windows.
    // `embassy_nrf::init` already started LFCLK, so skip waiting for a fresh LFCLKSTARTED event.
    const LFCLK_XTAL_ACCURACY_PPM: u16 = 20;
    let mpsl_p =
        mpsl::Peripherals::new(p.RTC0, p.TIMER0, p.TEMP, p.PPI_CH19, p.PPI_CH30, p.PPI_CH31);
    let clock = mpsl::raw::mpsl_clock_lfclk_cfg_t {
        source: mpsl::raw::MPSL_CLOCK_LF_SRC_XTAL as u8,
        rc_ctiv: 0,
        rc_temp_ctiv: 0,
        accuracy_ppm: LFCLK_XTAL_ACCURACY_PPM,
        skip_wait_lfclk_started: true,
    };
    static MPSL_SESSION_MEM: StaticCell<mpsl::SessionMem<1>> = StaticCell::new();
    let session_mem = MPSL_SESSION_MEM.init(mpsl::SessionMem::new());
    static MPSL: StaticCell<mpsl::MultiprotocolServiceLayer> = StaticCell::new();
    let mpsl =
        match mpsl::MultiprotocolServiceLayer::with_timeslots(mpsl_p, Irqs, clock, session_mem) {
            Ok(m) => MPSL.init(m),
            Err(err) => {
                if boot_usb {
                    od_nrf::power::drive_pin_level(6, true);
                    od_nrf::power::drive_pin_level(26, false);

                    // Preserve diagnostics on the initial Embassy crystal if MPSL fails.
                    let vbus = SoftwareVbusDetect::new(true, true);
                    let driver = UsbDriver::new(p.USBD, Irqs, &vbus);
                    usb_serial::run_usb_serial(driver, report_startup_failure("MPSL init", &err))
                        .await;
                }
                od_nrf::power::reboot();
            }
        };
    spawner.spawn(mpsl_task(mpsl).unwrap());
    enable_vbus_interrupts();
    static HFXO: StaticCell<SharedHfclk> = StaticCell::new();
    let clock = HFXO.init(SharedHfclk::new(mpsl));
    spawner.spawn(usb_console_task(p.USBD, clock).unwrap());
    if boot_usb {
        // Let the host attach for the queued boot log before display startup.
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
    let flash_region = NrfFlashRegion::new(
        shared_flash,
        core::ptr::addr_of!(_od_storage_start) as u32..core::ptr::addr_of!(_od_storage_end) as u32,
    )
    .ok();
    // Reuse `epd_stage` as boot-only scratch to encode the default EN04 config before panel init.
    let mut boot_cfg = app::boot_config_async(flash_region, epd_stage).await;
    usb_println!("stage 4: gpio+rail");
    Timer::after_millis(20).await;
    let power_cfg = DevicePowerConfig::from_blob(boot_cfg.current_config());
    app::TELEMETRY.apply_config(&power_cfg);

    // Non-GPIO hardware pins (XL1=0, XL2=1, NFC=9/10, nRESET=18) that cannot be assigned
    // to EPD/SPI, battery sense, charger, sleep-hold, or user inputs.
    // Under `od_board_qspi_dfu`, XIAO QSPI NOR pins (P0.20..P0.25) are also hardware-fixed.
    #[cfg(not(od_board_qspi_dfu))]
    const HW_RESERVED_PINS: &[u8] = &[0, 1, 9, 10, 18];
    #[cfg(od_board_qspi_dfu)]
    const HW_RESERVED_PINS: &[u8] = &[0, 1, 9, 10, 18, 20, 21, 22, 23, 24, 25];

    // Resolve SPI (SCK/MOSI/MISO/speed) and EPD (CS/CS2/DC/RST/BUSY) dynamically from FlexTLV
    // (`DisplayConfig` 0x20 + `DataBus` 0x24), falling back to EN04 defaults when unconfigured.
    let display_bus = ResolvedDisplayBus::from_blob_or_default(
        boot_cfg.current_config(),
        HW_RESERVED_PINS,
        NRF52840_MAX_PIN,
        en04::DEFAULT_DISPLAY_BUS,
    );
    let spi_speed_hz = display_bus.speed_hz;

    let mut reserved_pins = [0xFFu8; 32];
    let mut reserved_len = 0usize;
    let push_reserved = |list: &mut [u8], len: &mut usize, pin: u8| {
        if *len < list.len() && !list[..*len].contains(&pin) {
            list[*len] = pin;
            *len += 1;
        }
    };
    for &pin in HW_RESERVED_PINS {
        push_reserved(&mut reserved_pins, &mut reserved_len, pin);
    }
    let (bus_pins, bus_pin_len) = display_bus.used_pins();
    for &pin in &bus_pins[..bus_pin_len] {
        push_reserved(&mut reserved_pins, &mut reserved_len, pin);
    }

    // On generic internal-NVMC builds, only put the XIAO onboard QSPI NOR flash (P0.20..P0.25)
    // into Deep Power-Down when `OD_DEVICE_FLAG_XIAO_INIT` is set and none of those pins are
    // claimed by the configured display/SPI bus.
    #[cfg(not(od_board_qspi_dfu))]
    let preserve_xiao_qspi_csn = {
        const XIAO_QSPI_PINS: [u8; 6] = [20, 21, 22, 23, 24, 25];
        if power_cfg.has_xiao_init()
            && !XIAO_QSPI_PINS
                .iter()
                .any(|p| reserved_pins[..reserved_len].contains(p))
        {
            od_nrf::power::qspi_flash_deep_power_down(21, 25, 20, 24, 22, 23);
            for pin in XIAO_QSPI_PINS {
                push_reserved(&mut reserved_pins, &mut reserved_len, pin);
            }
            true
        } else {
            false
        }
    };
    #[cfg(od_board_qspi_dfu)]
    let preserve_xiao_qspi_csn = qspi_present;

    // Reserve configured power rail, charger, and power latch pins before resolving battery/inputs,
    // and drive switched `pwr_pin` rails immediately to their inactive level so the rail never
    // floats before `FlexDisplaySink::power_off_idle()` runs.
    let rail_cfg = power_cfg
        .power_rail(NRF52840_MAX_PIN)
        .filter(|r| !reserved_pins[..reserved_len].contains(&r.pin));
    if let Some(rail) = rail_cfg {
        od_nrf::power::drive_pin_level(rail.pin, rail.active_low);
        push_reserved(&mut reserved_pins, &mut reserved_len, rail.pin);
    }
    let charger_cfg = power_cfg.charger_config(&reserved_pins[..reserved_len], NRF52840_MAX_PIN);
    if let Some(en) = charger_cfg.enable {
        push_reserved(&mut reserved_pins, &mut reserved_len, en.pin);
    }
    if let Some(st) = charger_cfg.state {
        push_reserved(&mut reserved_pins, &mut reserved_len, st.pin);
    }
    od_nrf::power::apply_charger_enable(charger_cfg);

    match power_cfg.power_latch_mode(NRF52840_MAX_PIN) {
        PowerLatchMode::None => {}
        PowerLatchMode::HoldPin {
            enable_pin,
            button_pin,
        } => {
            if !reserved_pins[..reserved_len].contains(&enable_pin) {
                od_nrf::power::drive_pin_level(enable_pin, true);
                push_reserved(&mut reserved_pins, &mut reserved_len, enable_pin);
            }
            if let Some(btn) = button_pin.filter(|p| !reserved_pins[..reserved_len].contains(p)) {
                push_reserved(&mut reserved_pins, &mut reserved_len, btn);
            }
        }
        PowerLatchMode::Dff {
            data_pin,
            clock_pin,
        } => {
            if !reserved_pins[..reserved_len].contains(&data_pin)
                && !reserved_pins[..reserved_len].contains(&clock_pin)
            {
                od_nrf::power::drive_pin_level(data_pin, true);
                od_nrf::power::drive_pin_level(clock_pin, false);
                push_reserved(&mut reserved_pins, &mut reserved_len, data_pin);
                push_reserved(&mut reserved_pins, &mut reserved_len, clock_pin);
            }
        }
    }

    // Resolve battery sense source: any unreserved nRF52840 AIN0..AIN7 pin (with optional enable)
    // or internal VDD fallback.
    let batt_source =
        power_cfg.battery_sense_source(&reserved_pins[..reserved_len], NRF52840_MAX_PIN);
    let mut p0_02 = Some(p.P0_02);
    let mut p0_03 = Some(p.P0_03);
    let mut p0_04 = Some(p.P0_04);
    let mut p0_05 = Some(p.P0_05);
    let mut p0_28 = Some(p.P0_28);
    let mut p0_29 = Some(p.P0_29);
    let mut p0_30 = Some(p.P0_30);
    let mut p0_31 = Some(p.P0_31);

    let (saadc_input, batt_en_pin_num, batt_inverted, internal_vdd): (
        AnyInput<'static>,
        Option<u8>,
        bool,
        bool,
    ) = match batt_source {
        BatterySenseSource::ExternalPin {
            pin,
            enable_pin,
            enable_inverted,
        } => {
            let ext: Option<AnyInput<'static>> = match pin {
                2 => p0_02.take().map(SaadcInput::degrade_saadc),
                3 => p0_03.take().map(SaadcInput::degrade_saadc),
                4 => p0_04.take().map(SaadcInput::degrade_saadc),
                5 => p0_05.take().map(SaadcInput::degrade_saadc),
                28 => p0_28.take().map(SaadcInput::degrade_saadc),
                29 => p0_29.take().map(SaadcInput::degrade_saadc),
                30 => p0_30.take().map(SaadcInput::degrade_saadc),
                31 => p0_31.take().map(SaadcInput::degrade_saadc),
                _ => None,
            };
            if let Some(input) = ext {
                // Ensure the analog pin is high-Z `Input/Disconnect` (clearing any
                // early-boot USB status LED output drive on `P0.30` / `AIN6`).
                od_nrf::power::disconnect_pin_input(pin);
                push_reserved(&mut reserved_pins, &mut reserved_len, pin);
                if let Some(en) = enable_pin {
                    push_reserved(&mut reserved_pins, &mut reserved_len, en);
                }
                (input, enable_pin, enable_inverted, false)
            } else {
                (VddInput.degrade_saadc(), None, false, true)
            }
        }
        BatterySenseSource::InternalVdd => (VddInput.degrade_saadc(), None, false, true),
    };

    // Build dynamic AnyPin pool from all remaining GPIOs for SPI/EPD, battery divider enable,
    // and configurable digital inputs.
    let mut pin_pool: [Option<Peri<'static, AnyPin>>; (NRF52840_MAX_PIN as usize) + 1] =
        [const { None }; (NRF52840_MAX_PIN as usize) + 1];
    pin_pool[2] = p0_02.map(Peri::into);
    pin_pool[3] = p0_03.map(Peri::into);
    pin_pool[4] = p0_04.map(Peri::into);
    pin_pool[5] = p0_05.map(Peri::into);
    pin_pool[6] = Some(p.P0_06.into());
    pin_pool[7] = Some(p.P0_07.into());
    pin_pool[8] = Some(p.P0_08.into());
    pin_pool[11] = Some(p.P0_11.into());
    pin_pool[12] = Some(p.P0_12.into());
    pin_pool[13] = Some(p.P0_13.into());
    pin_pool[14] = Some(p.P0_14.into());
    pin_pool[15] = Some(p.P0_15.into());
    pin_pool[16] = Some(p.P0_16.into());
    pin_pool[17] = Some(p.P0_17.into());
    pin_pool[19] = Some(p.P0_19.into());
    #[cfg(not(od_board_qspi_dfu))]
    {
        pin_pool[20] = Some(p.P0_20.into());
        pin_pool[21] = Some(p.P0_21.into());
        pin_pool[22] = Some(p.P0_22.into());
        pin_pool[23] = Some(p.P0_23.into());
        pin_pool[24] = Some(p.P0_24.into());
        pin_pool[25] = Some(p.P0_25.into());
    }
    pin_pool[26] = Some(p.P0_26.into());
    pin_pool[27] = Some(p.P0_27.into());
    pin_pool[28] = p0_28.map(Peri::into);
    pin_pool[29] = p0_29.map(Peri::into);
    pin_pool[30] = p0_30.map(Peri::into);
    pin_pool[31] = p0_31.map(Peri::into);
    pin_pool[32] = Some(p.P1_00.into());
    pin_pool[33] = Some(p.P1_01.into());
    pin_pool[34] = Some(p.P1_02.into());
    pin_pool[35] = Some(p.P1_03.into());
    pin_pool[36] = Some(p.P1_04.into());
    pin_pool[37] = Some(p.P1_05.into());
    pin_pool[38] = Some(p.P1_06.into());
    pin_pool[39] = Some(p.P1_07.into());
    pin_pool[40] = Some(p.P1_08.into());
    pin_pool[41] = Some(p.P1_09.into());
    pin_pool[42] = Some(p.P1_10.into());
    pin_pool[43] = Some(p.P1_11.into());
    pin_pool[44] = Some(p.P1_12.into());
    pin_pool[45] = Some(p.P1_13.into());
    pin_pool[46] = Some(p.P1_14.into());
    pin_pool[47] = Some(p.P1_15.into());

    // Compute `SleepPinPlan` from non-input `reserved_pins` before claiming digital inputs,
    // then mark each spawned button pin reserved so post-boot USB LED cleanup cannot touch it.
    let sleep_plan = SleepPinPlan::from_config(
        &power_cfg,
        &reserved_pins[..reserved_len],
        NRF52840_MAX_PIN,
        false,
    );
    boot_cfg.set_has_wake_source(sleep_plan.can_enter_deep_sleep());

    // Resolve all 8 logical digital inputs with conflict/duplicate avoidance.
    let (resolved_inputs, input_count) =
        power_cfg.resolve_digital_inputs(&reserved_pins[..reserved_len], NRF52840_MAX_PIN);
    for input in resolved_inputs[..input_count].iter().flatten() {
        if let Some(pin) = pin_pool[input.pin as usize].take() {
            push_reserved(&mut reserved_pins, &mut reserved_len, input.pin);
            spawner.spawn(
                button_task(
                    Input::new(pin, to_embassy_pull(input.pull)),
                    input.id,
                    input.inverted,
                )
                .unwrap(),
            );
        }
    }

    // Config-driven switched display power rail (starts OFF when configured; FlexDisplaySink
    // powers it ON for each refresh and parks CS/CS2/DC/RST/SCK/MOSI LOW + disconnects BUSY
    // before cutting the rail).
    let power_gate = od_nrf::power::NrfPanelPowerGate::new(
        rail_cfg,
        display_bus.cs,
        display_bus.sck,
        display_bus.mosi,
        display_bus.busy,
        false,
    )
    .with_cs2(display_bus.cs2)
    .with_miso(display_bus.miso)
    .with_hfclk(clock);

    // Park EPD control pins safely: LOW when a switched rail starts OFF (no phantom powering),
    // or standard idle levels (CS/CS2/RST HIGH, DC LOW) when the panel rail is always on.
    let park_epd_cs_or_rst = |pin: Peri<'static, AnyPin>| {
        if rail_cfg.is_some() {
            od_nrf::power::park_pin_low(pin)
        } else {
            od_nrf::power::park_pin_high(pin)
        }
    };
    let epd_cs = park_epd_cs_or_rst(pin_pool[display_bus.cs as usize].take().unwrap());
    let epd_cs2 = display_bus
        .cs2
        .and_then(|pin| pin_pool[pin as usize].take())
        .map(park_epd_cs_or_rst);
    let epd_dc = od_nrf::power::park_pin_low(pin_pool[display_bus.dc as usize].take().unwrap());
    let epd_rst = park_epd_cs_or_rst(pin_pool[display_bus.rst as usize].take().unwrap());
    let epd_busy = Input::new(
        pin_pool[display_bus.busy as usize].take().unwrap(),
        Pull::None,
    );
    let spi_sck = pin_pool[display_bus.sck as usize].take().unwrap();
    let spi_mosi = pin_pool[display_bus.mosi as usize].take().unwrap();
    let spi_miso = display_bus
        .miso
        .and_then(|pin| pin_pool[pin as usize].take());

    // EasyDMA SPIM2 for EPD (TX-only unless `DataBus` configures MISO).
    // Uses SPIM2 (8 MHz max) rather than SPIM3 to avoid nRF52840 Errata 195 (leakage) & 198 (TX corruption).
    let mut spim_cfg = spim::Config::default();
    spim_cfg.frequency = select_spim_frequency(spi_speed_hz);
    let spim = if let Some(miso) = spi_miso {
        Spim::new(p.SPI2, Irqs, spi_sck, miso, spi_mosi, spim_cfg)
    } else {
        Spim::new_txonly(p.SPI2, Irqs, spi_sck, spi_mosi, spim_cfg)
    };
    let spi_bus = Mutex::<NoopRawMutex, _>::new(spim);
    let epd_spi = SpiDevice::new(&spi_bus, epd_cs);
    let epd_spi2 = epd_cs2.map(|cs2| SpiDevice::new(&spi_bus, cs2));

    // SAADC battery measurement (external divider or internal VDD fallback).
    // Take the first battery and temperature reading before starting BLE so
    // TELEMETRY.is_safe_for_write() guards any flash/display write from the very first connection.
    let mut saadc_cfg = SaadcConfig::default();
    saadc_cfg.resolution = Resolution::_12bit;
    let mut ch_cfg = ChannelConfig::single_ended(saadc_input);
    ch_cfg.gain = Gain::Gain1_6;
    ch_cfg.reference = Reference::Internal;
    let mut saadc = od_nrf::adc::new_dormant_saadc(Saadc::new(p.SAADC, Irqs, saadc_cfg, [ch_cfg]));
    let mut batt_en = batt_en_pin_num
        .and_then(|pin| pin_pool[pin as usize].take())
        .map(|pin| {
            let idle_level = if batt_inverted {
                Level::High
            } else {
                Level::Low
            };
            Output::new(pin, idle_level, OutputDrive::Standard)
        });
    usb_println!("stage 5: saadc");
    Timer::after_millis(20).await;
    let initial_usb = od_nrf::power::usb_vbus_present();
    if let Some(charging) = od_nrf::power::read_charge_state(charger_cfg, initial_usb) {
        app::TELEMETRY.update_charging(charging);
    }
    let initial_mv =
        od_nrf::adc::read_pin_mv_with_optional_enable(&mut saadc, batt_en.as_mut(), batt_inverted)
            .await;
    if internal_vdd {
        app::TELEMETRY.update_power_direct_mv(initial_mv, initial_usb);
    } else {
        app::TELEMETRY.update_power_from_nordic_adc_mv(initial_mv, initial_usb);
    }
    app::TELEMETRY.update_temperature_half_c(od_nrf::temp::read_half_c(mpsl));

    usb_println!(
        "stage 6: sdc batt_mv={}",
        app::TELEMETRY.snapshot().battery_mv
    );
    Timer::after_millis(20).await;

    static RNG_CELL: StaticCell<rng::Rng<'static, embassy_nrf::mode::Async>> = StaticCell::new();
    let rng = RNG_CELL.init(rng::Rng::new(p.RNG, Irqs));

    // Harvest a hardware TRNG seed for auth challenges before `nrf-sdc` takes `rng`.
    {
        let mut auth_seed = [0u8; 32];
        rng.blocking_fill_bytes(&mut auth_seed);
        boot_cfg.set_auth_seed(auth_seed);
    }

    // Bring up MPSL-arbitrated nRF52840 hardware AES-128 ECB and verify parity vs SW AES (`OD-184`).
    {
        static HW_AES: StaticCell<od_nrf::crypto::NrfHwAes<'static>> = StaticCell::new();
        let hw_aes = HW_AES.init(od_nrf::crypto::NrfHwAes::new(mpsl));
        let ok = od_nrf::crypto::verify_block_cipher128_matches_software(hw_aes);
        defmt::info!(
            "crypto: nrf52840 hw-aes (mpsl ecb) vs sw-aes parity {}",
            if ok { "PASS" } else { "FAIL" }
        );
        usb_println!(
            "crypto: nrf52840 hw-aes (mpsl ecb) vs sw-aes parity {}",
            if ok { "PASS" } else { "FAIL" }
        );
        if ok {
            boot_cfg.set_hw_aes(hw_aes);
        }
    }

    #[cfg(feature = "thread")]
    let thread_radio = {
        let mut ot_seed = [0u8; 32];
        rng.blocking_fill_bytes(&mut ot_seed);
        let radio_p = nrf_802154::RadioPeripherals::new(p.EGU0, p.TIMER2, p.RTC2);
        let radio = nrf_802154::Radio::new(p.RADIO, radio_p, Irqs, mpsl);
        (radio, ot_seed)
    };

    #[cfg(feature = "ble")]
    let controller = {
        let sdc_p = sdc::Peripherals::new(
            p.PPI_CH17, p.PPI_CH18, p.PPI_CH20, p.PPI_CH21, p.PPI_CH22, p.PPI_CH23, p.PPI_CH24,
            p.PPI_CH25, p.PPI_CH26, p.PPI_CH27, p.PPI_CH28, p.PPI_CH29,
        );
        static SDC_MEM: StaticCell<sdc::Mem<SDC_MEM_SIZE>> = StaticCell::new();
        let sdc_mem = SDC_MEM.init(sdc::Mem::<SDC_MEM_SIZE>::new());
        match od_nrf::ble::build_peripheral_controller_with_tx_power(
            sdc_p,
            rng,
            mpsl,
            sdc_mem,
            power_cfg.tx_power_dbm(),
        ) {
            Ok(c) => c,
            Err(err) => {
                if boot_usb {
                    od_nrf::power::drive_pin_level(6, true);
                    od_nrf::power::drive_pin_level(26, false); // Red on
                }
                report_startup_failure("SDC build", &err).await;
                od_nrf::power::reboot();
            }
        }
    };
    if let Ok((_wdt, [wdt_handle])) = watchdog {
        spawner.spawn(watchdog_task(wdt_handle).unwrap());
    }

    if boot_usb {
        if power_cfg.has_xiao_init() && !reserved_pins[..reserved_len].contains(&30) {
            od_nrf::power::drive_pin_level(30, false); // Brief Green blink: BLE started
            Timer::after_millis(100).await;
        }
        // Unconditionally turn off and return all unreserved early-boot XIAO RGB LED pins
        // (`P0.06` Blue, `P0.26` Red, `P0.30` Green) to high-Z `Input/Disconnect` regardless
        // of `OD_DEVICE_FLAG_XIAO_INIT` so `P0.06` cannot stay lit if USB is unplugged.
        for led_pin in [6u8, 26, 30] {
            if !reserved_pins[..reserved_len].contains(&led_pin) {
                od_nrf::power::drive_pin_level(led_pin, true);
                od_nrf::power::disconnect_pin_input(led_pin);
            }
        }
    }

    spawner.spawn(
        board_monitor_task(
            mpsl,
            saadc,
            batt_en,
            batt_inverted,
            internal_vdd,
            charger_cfg,
            sleep_plan,
            preserve_xiao_qspi_csn,
        )
        .unwrap(),
    );

    let snap = app::TELEMETRY.snapshot();
    defmt::info!("OD-nRF52 boot ok spi_hz={}", spi_speed_hz);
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
        spi_speed_hz,
        snap.battery_mv,
        snap.temperature_half_c,
        snap.usb_powered,
        snap.charging,
        rail_cfg.map(|r| (r.pin, r.active_low)),
        input_count,
        power_cfg.tx_power_dbm()
    );
    let panel = app::PanelIo {
        spi: epd_spi,
        spi2: epd_spi2,
        dc: epd_dc,
        rst: epd_rst,
        busy: epd_busy,
        power_gate,
        stage: epd_stage,
    };
    #[cfg(all(feature = "ble", not(feature = "thread")))]
    app::run(controller, panel, boot_cfg, shared_flash).await;
    #[cfg(all(feature = "ble", feature = "thread"))]
    app::run(
        controller,
        Some(thread_radio),
        panel,
        boot_cfg,
        shared_flash,
    )
    .await;
    #[cfg(all(feature = "thread", not(feature = "ble")))]
    app::run_thread_only(thread_radio, panel, boot_cfg, shared_flash).await;
    #[cfg(not(any(feature = "ble", feature = "thread")))]
    compile_error!("Enable at least one transport feature: `ble` and/or `thread`.");
}
