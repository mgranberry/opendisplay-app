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
    self, AddressMode, Config as QspiConfig, DeepPowerDownConfig, Frequency as QspiFrequency,
    ReadOpcode, SpiMode, WriteOpcode, WritePageSize,
};
use embassy_nrf::saadc::{
    AnyInput, ChannelConfig, Config as SaadcConfig, Gain, Input as SaadcInput, Reference,
    Resolution, VddInput,
};
use embassy_nrf::spim::{self, Spim};
use embassy_nrf::usb::{self, vbus_detect::SoftwareVbusDetect, Driver as UsbDriver};
use embassy_nrf::wdt::{Config as WdtConfig, HaltConfig, SleepConfig, Watchdog};
use embassy_nrf::{bind_interrupts, rng, saadc, Peri};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_time::Timer;
#[cfg(feature = "ble")]
use nrf_sdc as sdc;
use nrf_sdc::mpsl;
use od_device::config::{
    BatterySenseSource, DevicePowerConfig, PinReservationSet, ResolvedDisplayBus,
};
use od_device::epd::WRITE_STAGE_LEN;
use od_device::power::{SleepPinPlan, SleepPinPlanConfigExt};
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

pub(crate) use app::monitor::POWER_OFF_WAKE;
use app::monitor::{
    board_monitor_task, button_task, enable_vbus_interrupts, mpsl_task, report_startup_failure,
    usb_console_task, watchdog_task, VbusInterruptHandler, WDT_TIMEOUT_SECS,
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
    let mut wdt_cfg = WdtConfig::default();
    wdt_cfg.timeout_ticks = WDT_TIMEOUT_SECS * 32_768;
    wdt_cfg.action_during_sleep = SleepConfig::Run;
    wdt_cfg.action_during_debug_halt = HaltConfig::Pause;
    let watchdog = Watchdog::try_new(p.WDT, wdt_cfg);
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
    #[cfg(feature = "thread")]
    interrupt::RTC2.set_priority(Priority::P4);

    #[cfg(od_board_qspi_dfu)]
    let (jedec, qspi_present, qspi_dfu) = {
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
        let (dormant_qspi, jedec, qspi_present) = od_nrf::qspi::DormantQspi::new_with_jedec_probe(
            p.QSPI, Irqs, p.P0_21, p.P0_25, p.P0_20, p.P0_24, p.P0_22, p.P0_23, qspi_cfg,
        );
        (jedec, qspi_present, ota::init_qspi_dfu(dormant_qspi))
    };

    if boot_usb {
        od_nrf::power::drive_pin_level(26, true);
        od_nrf::power::drive_pin_level(30, true);
        od_nrf::power::drive_pin_level(6, false);
    }
    app::board_hw::clear_bootloader_power_irqs();
    Timer::after_millis(100).await;

    let mpsl_p =
        mpsl::Peripherals::new(p.RTC0, p.TIMER0, p.TEMP, p.PPI_CH19, p.PPI_CH30, p.PPI_CH31);
    let clock = od_nrf::power::mpsl_lfclk_config(active_clock_plan, true);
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
    let (crypto, rng) = od_nrf::crypto::init(mpsl, p.RNG, Irqs);
    #[cfg(not(feature = "ble"))]
    let _ = rng;
    let flash_region = NrfFlashRegion::new(
        shared_flash,
        core::ptr::addr_of!(_od_storage_start) as u32..core::ptr::addr_of!(_od_storage_end) as u32,
    )
    .ok();
    let mut boot_cfg = app::boot_config_async(flash_region, epd_stage, crypto).await;
    usb_println!("stage 4: gpio+rail");
    Timer::after_millis(20).await;
    let power_cfg = DevicePowerConfig::from_blob(boot_cfg.current_config());
    app::TELEMETRY.apply_config(&power_cfg);

    let display_bus = ResolvedDisplayBus::from_blob_or_default(
        boot_cfg.current_config(),
        app::board_hw::HW_RESERVED_PINS,
        NRF52840_MAX_PIN,
        en04::DEFAULT_DISPLAY_BUS,
    );
    let spi_speed_hz = display_bus.speed_hz;

    let mut reserved_pins = PinReservationSet::<32>::new();
    reserved_pins.reserve_all(app::board_hw::HW_RESERVED_PINS);
    let (bus_pins, bus_pin_len) = display_bus.used_pins();
    reserved_pins.reserve_all(&bus_pins[..bus_pin_len]);

    #[cfg(not(od_board_qspi_dfu))]
    let preserve_xiao_qspi_csn = {
        const XIAO_QSPI_PINS: [u8; 6] = [20, 21, 22, 23, 24, 25];
        if power_cfg.has_xiao_init() && !reserved_pins.any_reserved(&XIAO_QSPI_PINS) {
            od_nrf::power::qspi_flash_deep_power_down(21, 25, 20, 24, 22, 23);
            reserved_pins.reserve_all(&XIAO_QSPI_PINS);
            true
        } else {
            false
        }
    };
    #[cfg(od_board_qspi_dfu)]
    let preserve_xiao_qspi_csn = qspi_present;

    let (rail_cfg, charger_cfg) =
        app::board_hw::resolve_power_and_latch(&power_cfg, &mut reserved_pins);

    let batt_source = power_cfg.battery_sense_source(reserved_pins.as_slice(), NRF52840_MAX_PIN);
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
                od_nrf::power::disconnect_pin_input(pin);
                reserved_pins.reserve(pin);
                if let Some(en) = enable_pin {
                    reserved_pins.reserve(en);
                }
                (input, enable_pin, enable_inverted, false)
            } else {
                (VddInput.degrade_saadc(), None, false, true)
            }
        }
        BatterySenseSource::InternalVdd => (VddInput.degrade_saadc(), None, false, true),
    };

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

    let sleep_plan = SleepPinPlan::from_config(
        &power_cfg,
        reserved_pins.as_slice(),
        NRF52840_MAX_PIN,
        false,
    );
    boot_cfg.set_has_wake_source(sleep_plan.can_enter_deep_sleep());

    let (resolved_inputs, input_count) =
        power_cfg.resolve_digital_inputs(reserved_pins.as_slice(), NRF52840_MAX_PIN);
    for input in resolved_inputs[..input_count].iter().flatten() {
        if let Some(pin) = pin_pool[input.pin as usize].take() {
            reserved_pins.reserve(input.pin);
            spawner.spawn(
                button_task(
                    Input::new(pin, app::board_hw::to_embassy_pull(input.pull)),
                    input.id,
                    input.inverted,
                )
                .unwrap(),
            );
        }
    }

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

    let has_rail = rail_cfg.is_some();
    let epd_cs = app::board_hw::park_epd_cs_or_rst(
        pin_pool[display_bus.cs as usize].take().unwrap(),
        has_rail,
    );
    let epd_cs2 = display_bus
        .cs2
        .and_then(|pin| pin_pool[pin as usize].take())
        .map(|pin| app::board_hw::park_epd_cs_or_rst(pin, has_rail));
    let epd_dc = od_nrf::power::park_pin_low(pin_pool[display_bus.dc as usize].take().unwrap());
    let epd_rst = app::board_hw::park_epd_cs_or_rst(
        pin_pool[display_bus.rst as usize].take().unwrap(),
        has_rail,
    );
    let epd_busy = Input::new(
        pin_pool[display_bus.busy as usize].take().unwrap(),
        Pull::None,
    );
    let spi_sck = pin_pool[display_bus.sck as usize].take().unwrap();
    let spi_mosi = pin_pool[display_bus.mosi as usize].take().unwrap();
    let spi_miso = display_bus
        .miso
        .and_then(|pin| pin_pool[pin as usize].take());

    let mut spim_cfg = spim::Config::default();
    spim_cfg.frequency = app::board_hw::select_spim_frequency(spi_speed_hz);
    let spim = if let Some(miso) = spi_miso {
        Spim::new(p.SPI2, Irqs, spi_sck, miso, spi_mosi, spim_cfg)
    } else {
        Spim::new_txonly(p.SPI2, Irqs, spi_sck, spi_mosi, spim_cfg)
    };
    let spi_bus = Mutex::<NoopRawMutex, _>::new(spim);
    let epd_spi = SpiDevice::new(&spi_bus, epd_cs);
    let epd_spi2 = epd_cs2.map(|cs2| SpiDevice::new(&spi_bus, cs2));

    let mut saadc_cfg = SaadcConfig::default();
    saadc_cfg.resolution = Resolution::_12bit;
    let mut ch_cfg = ChannelConfig::single_ended(saadc_input);
    ch_cfg.gain = Gain::Gain1_6;
    ch_cfg.reference = Reference::Internal;
    let mut saadc = od_nrf::adc::init_dormant_saadc(p.SAADC, Irqs, saadc_cfg, [ch_cfg]);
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

    #[cfg(feature = "thread")]
    let thread_radio = {
        let radio_p = nrf_802154::RadioPeripherals::new(p.EGU0, p.TIMER2, p.RTC2);
        let radio = nrf_802154::Radio::new(p.RADIO, radio_p, Irqs, mpsl);
        (radio, crypto.domain_seed(0x3C))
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
        if power_cfg.has_xiao_init() && !reserved_pins.contains(30) {
            od_nrf::power::drive_pin_level(30, false);
            Timer::after_millis(100).await;
        }
        for led_pin in [6u8, 26, 30] {
            if !reserved_pins.contains(led_pin) {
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
