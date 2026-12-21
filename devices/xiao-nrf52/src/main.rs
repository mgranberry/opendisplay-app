#![no_std]
#![no_main]

use defmt_rtt as _;
use embassy_embedded_hal::shared_bus::asynch::spi::SpiDevice;
use embassy_executor::Spawner;
use embassy_nrf::gpio::{AnyPin, Input, Level, Output, OutputDrive, Pull};
use embassy_nrf::interrupt::{self, InterruptExt, Priority};
use embassy_nrf::peripherals::{QSPI, RNG, SPI2, USBD};
use embassy_nrf::qspi::{
    AddressMode, Config as QspiConfig, DeepPowerDownConfig, Frequency as QspiFrequency, Qspi,
    ReadOpcode, SpiMode, WriteOpcode, WritePageSize,
};
use embassy_nrf::saadc::{
    AnyInput, ChannelConfig, Config as SaadcConfig, Gain, Input as SaadcInput, Reference,
    Resolution, Saadc, VddInput,
};
use embassy_nrf::spim::{self, Frequency, Spim};
use embassy_nrf::usb::{self, vbus_detect::SoftwareVbusDetect, Driver as UsbDriver};
use embassy_nrf::wdt::{Config as WdtConfig, HaltConfig, SleepConfig, Watchdog, WatchdogHandle};
use embassy_nrf::{bind_interrupts, qspi, rng, saadc, Peri};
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
    if od_nrf::power::usb_vbus_present() {
        od_nrf::power::drive_pin_level(6, true);
        od_nrf::power::drive_pin_level(30, true);
        od_nrf::power::drive_pin_level(26, false);
        cortex_m::asm::delay(16_000_000);
        od_nrf::power::drive_pin_level(26, true);
    }
    cortex_m::peripheral::SCB::sys_reset()
}

#[cortex_m_rt::exception]
unsafe fn HardFault(ef: &cortex_m_rt::ExceptionFrame) -> ! {
    reset_log::hard_fault(ef.pc());
    if od_nrf::power::usb_vbus_present() {
        od_nrf::power::drive_pin_level(30, true);
        od_nrf::power::drive_pin_level(26, false);
        od_nrf::power::drive_pin_level(6, false);
        cortex_m::asm::delay(16_000_000);
        od_nrf::power::drive_pin_level(26, true);
        od_nrf::power::drive_pin_level(6, true);
    }
    cortex_m::peripheral::SCB::sys_reset()
}

#[path = "../../nrf52/src/app.rs"]
mod app;
#[path = "../../nrf52/src/en04.rs"]
mod en04;
#[cfg_attr(not(feature = "ble"), allow(dead_code))]
mod ota;
#[cfg_attr(not(feature = "ble"), allow(dead_code))]
#[path = "../../nrf52/src/reset_log.rs"]
mod reset_log;
#[cfg(feature = "thread")]
#[path = "../../nrf52/src/thread.rs"]
mod thread;
#[path = "../../nrf52/src/usb_serial.rs"]
mod usb_serial;

extern "C" {
    static _od_storage_start: u8;
    static _od_storage_end: u8;
}
const DEFAULT_SPI_SPEED_HZ: u32 = 8_000_000;

static VBUS_PRESENT: Watch<CriticalSectionRawMutex, bool, 2> = Watch::new();
static USB_READY: Signal<CriticalSectionRawMutex, ()> = Signal::new();
pub(crate) static POWER_OFF_WAKE: Signal<CriticalSectionRawMutex, ()> = Signal::new();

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

#[cfg(not(feature = "thread"))]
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

#[cfg(feature = "thread")]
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

const WDT_TIMEOUT_SECS: u32 = 120;
const WDT_PET_INTERVAL_SECS: u64 = 30;

#[embassy_executor::task]
async fn watchdog_task(mut handle: WatchdogHandle) -> ! {
    loop {
        handle.pet();
        Timer::after_secs(WDT_PET_INTERVAL_SECS).await;
    }
}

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
        edges.try_get();
        if !od_nrf::power::usb_vbus_present() {
            edges.changed().await;
            continue;
        }
        let _lease = match select(edges.changed(), clock.acquire()).await {
            Either::First(_) => continue,
            Either::Second(Ok(lease)) => lease,
            Either::Second(Err(_)) => {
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
            #[cfg(feature = "ble")]
            od_device_ble::notify_msd_telemetry_changed();
        }
    }
}

#[embassy_executor::task]
async fn board_monitor_task(
    mpsl: &'static mpsl::MultiprotocolServiceLayer<'static>,
    mut saadc: Saadc<'static, 1>,
    mut batt_en: Option<Output<'static>>,
    batt_inverted: bool,
    internal_vdd: bool,
    charger_cfg: ChargerConfig,
    sleep_plan: SleepPinPlan,
) {
    let mut vbus_rx = VBUS_PRESENT.receiver().unwrap();
    let mut last_temperature = Instant::now();
    loop {
        let interval_ms = telemetry_sample_interval_ms(od_nrf::power::usb_vbus_present());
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
        let measured_mv = od_nrf::adc::read_pin_mv_with_optional_enable(
            &mut saadc,
            batt_en.as_mut(),
            batt_inverted,
        )
        .await;
        #[cfg(feature = "ble")]
        let prev_msd = od_device_ble::build_msd_payload_from(app::current_msd_telemetry(false));
        if internal_vdd {
            app::TELEMETRY.update_power_direct_mv(measured_mv, usb_vbus);
        } else {
            app::TELEMETRY.update_power_from_nordic_adc_mv(measured_mv, usb_vbus);
        }
        if last_temperature.elapsed().as_secs() >= od_device::power::TEMPERATURE_INTERVAL_SECS {
            app::TELEMETRY.update_temperature_half_c(od_nrf::temp::read_half_c(mpsl));
            last_temperature = Instant::now();
        }
        #[cfg(feature = "ble")]
        if od_device_ble::build_msd_payload_from(app::current_msd_telemetry(false)) != prev_msd {
            od_device_ble::notify_msd_telemetry_changed();
        }

        if app::TELEMETRY.take_power_off_requested() {
            od_nrf::power::enter_system_off_with_plan(&sleep_plan, &[25]);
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
    nrf_cfg.lfclk_source = embassy_nrf::config::LfclkSource::ExternalXtal;
    nrf_cfg.hfclk_source = embassy_nrf::config::HfclkSource::ExternalXtal;
    let boot_usb = od_nrf::power::usb_vbus_present();
    let p = embassy_nrf::init(nrf_cfg);
    reset_log::report_and_arm();

    let mut wdt_cfg = WdtConfig::default();
    wdt_cfg.timeout_ticks = WDT_TIMEOUT_SECS * 32_768;
    wdt_cfg.action_during_sleep = SleepConfig::Run;
    wdt_cfg.action_during_debug_halt = HaltConfig::Pause;
    let watchdog = Watchdog::try_new(p.WDT, wdt_cfg);
    for irq in [
        interrupt::QSPI,
        interrupt::RNG,
        interrupt::SAADC,
        interrupt::SPI2,
        interrupt::USBD,
    ] {
        irq.set_priority(Priority::P3);
    }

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
        exit_time: 2,
    });
    let mut ext_qspi = Qspi::new(
        p.QSPI, Irqs, p.P0_21, p.P0_25, p.P0_20, p.P0_24, p.P0_22, p.P0_23, qspi_cfg,
    );
    // Release P25Q16H from Deep Power-Down (0xAB) left by stage-2 bootloader drop.
    let _ = ext_qspi.blocking_custom_instruction(0xAB, &[], &mut []);
    cortex_m::asm::delay(3200); // >30 us tRES1 at 64 MHz
    let mut jedec = [0u8; 3];
    let _ = ext_qspi.blocking_custom_instruction(0x9F, &[], &mut jedec);
    let qspi_dfu = ota::init_qspi_dfu(ext_qspi);

    if boot_usb {
        od_nrf::power::drive_pin_level(26, true);
        od_nrf::power::drive_pin_level(30, true);
        od_nrf::power::drive_pin_level(6, false);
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
        pwr.intenclr().write(|w| w.0 = u32::MAX);
        pwr.events_usbdetected().write_value(0);
        pwr.events_usbremoved().write_value(0);
        pwr.events_usbpwrrdy().write_value(0);
        clk.intenclr().write(|w| w.0 = u32::MAX);
    }
    Timer::after_millis(100).await;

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
        Timer::after_millis(2500).await;
    }
    usb_println!(
        "stage 3: flash (QSPI DFU 896K jedec={:02x}{:02x}{:02x})",
        jedec[0],
        jedec[1],
        jedec[2]
    );
    Timer::after_millis(20).await;

    static SHARED_FLASH: StaticCell<SharedFlash> = StaticCell::new();
    let shared_flash = SHARED_FLASH.init(SharedFlash::new(
        od_nrf::timeslot_flash::TimeslotFlash::take(mpsl, p.NVMC),
    ));
    spawner.spawn(ota::erase_worker(qspi_dfu, shared_flash).unwrap());
    let flash_region = NrfFlashRegion::new(
        shared_flash,
        core::ptr::addr_of!(_od_storage_start) as u32..core::ptr::addr_of!(_od_storage_end) as u32,
    )
    .ok();
    let mut boot_cfg = app::boot_config_async(flash_region).await;
    usb_println!("stage 4: gpio+rail");
    Timer::after_millis(20).await;
    let spi_speed_hz = boot_cfg.spi_speed_hz(DEFAULT_SPI_SPEED_HZ);
    let power_cfg = DevicePowerConfig::from_blob(boot_cfg.current_config());
    app::TELEMETRY.apply_config(&power_cfg);

    // Fixed EN04 EPD/SPI pins, non-GPIO pins, and XIAO QSPI pins (P0.20..P0.25).
    let mut reserved_pins = [
        0u8, 1, 9, 10, 18, 20, 21, 22, 23, 24, 25, 44, 31, 15, 29, 45, 47, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xFF, 0xFF,
    ];
    let mut reserved_len = 17usize;
    let push_reserved = |buf: &mut [u8], len: &mut usize, pin: u8| {
        if *len < buf.len() {
            buf[*len] = pin;
            *len += 1;
        }
    };
    let rail_cfg = power_cfg.power_rail(NRF52840_MAX_PIN);
    if let Some(rail) = rail_cfg {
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
            od_nrf::power::drive_pin_level(enable_pin, true);
            push_reserved(&mut reserved_pins, &mut reserved_len, enable_pin);
            if let Some(btn) = button_pin {
                push_reserved(&mut reserved_pins, &mut reserved_len, btn);
            }
        }
        PowerLatchMode::Dff {
            data_pin,
            clock_pin,
        } => {
            od_nrf::power::drive_pin_level(data_pin, true);
            od_nrf::power::drive_pin_level(clock_pin, false);
            push_reserved(&mut reserved_pins, &mut reserved_len, data_pin);
            push_reserved(&mut reserved_pins, &mut reserved_len, clock_pin);
        }
    }

    let batt_source =
        power_cfg.battery_sense_source(&reserved_pins[..reserved_len], NRF52840_MAX_PIN);
    let mut p0_02 = Some(p.P0_02);
    let mut p0_03 = Some(p.P0_03);
    let mut p0_04 = Some(p.P0_04);
    let mut p0_05 = Some(p.P0_05);
    let mut p0_28 = Some(p.P0_28);
    let mut p0_30 = Some(p.P0_30);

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
                30 => p0_30.take().map(SaadcInput::degrade_saadc),
                _ => None,
            };
            if let Some(input) = ext {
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

    // Dynamic AnyPin pool (P0.20..P0.25 are owned by QSPI).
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
    pin_pool[14] = Some(p.P0_14.into());
    pin_pool[16] = Some(p.P0_16.into());
    pin_pool[17] = Some(p.P0_17.into());
    pin_pool[19] = Some(p.P0_19.into());
    pin_pool[26] = Some(p.P0_26.into());
    pin_pool[27] = Some(p.P0_27.into());
    pin_pool[28] = p0_28.map(Peri::into);
    pin_pool[30] = p0_30.map(Peri::into);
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
    pin_pool[46] = Some(p.P1_14.into());

    let (resolved_inputs, input_count) =
        power_cfg.resolve_digital_inputs(&reserved_pins[..reserved_len], NRF52840_MAX_PIN);
    for input in resolved_inputs[..input_count].iter().flatten() {
        if let Some(pin) = pin_pool[input.pin as usize].take() {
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

    let sleep_plan = SleepPinPlan::from_config(
        &power_cfg,
        &reserved_pins[..reserved_len],
        NRF52840_MAX_PIN,
        false,
    );
    boot_cfg.set_has_wake_source(sleep_plan.can_enter_deep_sleep());

    let power_gate =
        od_nrf::power::NrfPanelPowerGate::new(rail_cfg, 44, 45, 47, 29, false).with_hfclk(clock);
    let epd_cs = od_nrf::power::park_pin_low(p.P1_12);
    let epd_dc = od_nrf::power::park_pin_low(p.P0_31);
    let epd_rst = od_nrf::power::park_pin_low(p.P0_15);
    let epd_busy = Input::new(p.P0_29, Pull::None);

    let mut spim_cfg = spim::Config::default();
    spim_cfg.frequency = select_spim_frequency(spi_speed_hz);
    let spim = Spim::new_txonly(p.SPI2, Irqs, p.P1_13, p.P1_15, spim_cfg);
    let spi_bus = Mutex::<NoopRawMutex, _>::new(spim);
    let epd_spi = SpiDevice::new(&spi_bus, epd_cs);

    static EPD_STAGE: StaticCell<[u8; WRITE_STAGE_LEN]> = StaticCell::new();
    let epd_stage = EPD_STAGE.init([0u8; WRITE_STAGE_LEN]);

    let mut saadc_cfg = SaadcConfig::default();
    saadc_cfg.resolution = Resolution::_12bit;
    let mut ch_cfg = ChannelConfig::single_ended(saadc_input);
    ch_cfg.gain = Gain::Gain1_6;
    ch_cfg.reference = Reference::Internal;
    let mut saadc = Saadc::new(p.SAADC, Irqs, saadc_cfg, [ch_cfg]);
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
        "stage 6: radio batt_mv={}",
        app::TELEMETRY.snapshot().battery_mv
    );
    Timer::after_millis(20).await;

    static RNG_CELL: StaticCell<rng::Rng<'static, embassy_nrf::mode::Async>> = StaticCell::new();
    let rng = RNG_CELL.init(rng::Rng::new(p.RNG, Irqs));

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
                    od_nrf::power::drive_pin_level(26, false);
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
        od_nrf::power::drive_pin_level(6, true);
        od_nrf::power::drive_pin_level(30, false);
        Timer::after_millis(100).await;
        od_nrf::power::drive_pin_level(30, true);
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
        )
        .unwrap(),
    );

    let snap = app::TELEMETRY.snapshot();
    defmt::info!("OD-XIAO-nRF52 boot ok spi_hz={}", spi_speed_hz);
    usb_println!(
        "OD-XIAO-nRF52 boot ok spi_hz={} batt={}mV temp_half_c={} usb={} chg={} rail={:?} inputs={} tx_dbm={}",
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
