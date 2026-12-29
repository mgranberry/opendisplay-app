//! Dynamic FlexTLV pin resolution, QSPI/SPIM/SAADC/MPSL/SDC wiring, and board hardware helpers
//! for nRF52840 / Seeed XIAO nRF52840 Plus.

use embassy_embedded_hal::shared_bus::asynch::spi::SpiDevice;
use embassy_executor::Spawner;
use embassy_nrf::gpio::{AnyPin, Input, Level, Output, OutputDrive, Pull};
use embassy_nrf::interrupt::{self, InterruptExt, Priority};
use embassy_nrf::peripherals::{
    P0_02, P0_03, P0_04, P0_05, P0_06, P0_07, P0_08, P0_11, P0_12, P0_13, P0_14, P0_15, P0_16,
    P0_17, P0_19, P0_26, P0_27, P0_28, P0_29, P0_30, P0_31, P1_00, P1_01, P1_02, P1_03, P1_04,
    P1_05, P1_06, P1_07, P1_08, P1_09, P1_10, P1_11, P1_12, P1_13, P1_14, P1_15, SAADC, SPI2, USBD,
    WDT,
};
#[cfg(not(od_board_qspi_dfu))]
use embassy_nrf::peripherals::{P0_20, P0_21, P0_22, P0_23, P0_24, P0_25};
#[cfg(od_board_qspi_dfu)]
use embassy_nrf::peripherals::{P0_20, P0_21, P0_22, P0_23, P0_24, P0_25, QSPI};
#[cfg(od_board_qspi_dfu)]
use embassy_nrf::qspi::{
    AddressMode, Config as QspiConfig, DeepPowerDownConfig, Frequency as QspiFrequency, ReadOpcode,
    SpiMode, WriteOpcode, WritePageSize,
};
use embassy_nrf::saadc::{
    AnyInput, ChannelConfig, Config as SaadcConfig, Gain, Input as SaadcInput, Reference,
    Resolution, VddInput,
};
use embassy_nrf::spim::{self, Frequency, Spim};
use embassy_nrf::usb::{vbus_detect::SoftwareVbusDetect, Driver as UsbDriver};
use embassy_nrf::wdt::{Config as WdtConfig, HaltConfig, SleepConfig, Watchdog, WatchdogHandle};
use embassy_nrf::Peri;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_time::Timer;
#[cfg(feature = "ble")]
use nrf_sdc as sdc;
use nrf_sdc::mpsl;
use od_device::config::{
    BatterySenseSource, ChargerConfig, DevicePowerConfig, InputPull, PinReservationSet,
    PowerRailConfig, ResolvedDisplayBus,
};
use od_device::epd::WRITE_STAGE_LEN;
use od_device::power::{SleepClockPlan, SleepPinPlan, SleepPinPlanConfigExt};
#[cfg(feature = "ble")]
use od_nrf::ble::SDC_MEM_SIZE;
use od_nrf::hfclk::SharedHfclk;
use od_nrf::power::NRF52840_MAX_PIN;
use static_cell::StaticCell;

use super::monitor::{
    button_task, enable_vbus_interrupts, mpsl_task, report_startup_failure, WDT_TIMEOUT_SECS,
};
use crate::{app, en04, usb_println, usb_serial, Irqs};

/// Non-GPIO hardware pins (XL1=0, XL2=1, NFC=9/10, nRESET=18) that cannot be assigned
/// to EPD/SPI, battery sense, charger, sleep-hold, or user inputs.
/// Under `od_board_qspi_dfu`, XIAO QSPI NOR pins (P0.20..P0.25) are also hardware-fixed.
#[cfg(not(od_board_qspi_dfu))]
pub(crate) const HW_RESERVED_PINS: &[u8] = &[0, 1, 9, 10, 18];
#[cfg(od_board_qspi_dfu)]
pub(crate) const HW_RESERVED_PINS: &[u8] = &[0, 1, 9, 10, 18, 20, 21, 22, 23, 24, 25];

pub(crate) type NrfSpiDevice = SpiDevice<'static, NoopRawMutex, Spim<'static>, Output<'static>>;

pub(crate) type NrfPanelIo = app::PanelIo<
    'static,
    NrfSpiDevice,
    Output<'static>,
    Output<'static>,
    Input<'static>,
    od_nrf::power::NrfPanelPowerGate,
>;

pub(crate) fn to_embassy_pull(pull: InputPull) -> Pull {
    match pull {
        InputPull::None => Pull::None,
        InputPull::Up => Pull::Up,
        InputPull::Down => Pull::Down,
    }
}

pub(crate) fn select_spim_frequency(hz: u32) -> Frequency {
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

/// Set application IRQ priorities strictly below MPSL (`P0`/`P4`) and `RTC2` (`P4`).
pub(crate) fn configure_nvic_priorities() {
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
}

/// Arm the 120 s hardware watchdog (not petted until MPSL + radio startup succeed).
pub(crate) fn init_watchdog(
    wdt: Peri<'static, WDT>,
) -> Result<(Watchdog, [WatchdogHandle; 1]), ()> {
    let mut wdt_cfg = WdtConfig::default();
    wdt_cfg.timeout_ticks = WDT_TIMEOUT_SECS * 32_768;
    wdt_cfg.action_during_sleep = SleepConfig::Run;
    wdt_cfg.action_during_debug_halt = HaltConfig::Pause;
    Watchdog::try_new(wdt, wdt_cfg).map_err(|_| ())
}

/// Log early boot clock/power state and clear any stale POWER/CLOCK interrupts left enabled
/// by the UF2 bootloader before MPSL enables the shared CLOCK_POWER IRQ.
pub(crate) fn clear_bootloader_power_irqs(boot_usb: bool) {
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

/// Initialize MPSL, enable USB VBUS interrupts, initialize `SharedHfclk`, and spawn
/// `mpsl_task`. Returns `Err(err)` on MPSL init failure so the caller can report over USB.
pub(crate) fn init_mpsl(
    spawner: Spawner,
    mpsl_p: mpsl::Peripherals<'static>,
    active_clock_plan: SleepClockPlan,
) -> Result<
    (
        &'static mpsl::MultiprotocolServiceLayer<'static>,
        &'static SharedHfclk,
    ),
    mpsl::Error,
> {
    let lfclk = od_nrf::power::mpsl_lfclk_config(active_clock_plan, true);
    // 2 MPSL timeslot sessions: 1 for `TimeslotFlash`, 1 for radio-silent SAADC (`OD-187`).
    static MPSL_SESSION_MEM: StaticCell<mpsl::SessionMem<2>> = StaticCell::new();
    let session_mem = MPSL_SESSION_MEM.init(mpsl::SessionMem::new());
    static MPSL: StaticCell<mpsl::MultiprotocolServiceLayer> = StaticCell::new();
    let mpsl = MPSL.init(mpsl::MultiprotocolServiceLayer::with_timeslots(
        mpsl_p,
        Irqs,
        lfclk,
        session_mem,
    )?);
    spawner.spawn(mpsl_task(mpsl).unwrap());
    enable_vbus_interrupts();
    static HFXO: StaticCell<SharedHfclk> = StaticCell::new();
    let clock = HFXO.init(SharedHfclk::new(mpsl));
    Ok((mpsl, clock))
}

/// Build the SoftDevice Controller for BLE peripheral mode using a static `SDC_MEM` buffer.
#[cfg(feature = "ble")]
pub(crate) fn init_ble_sdc(
    sdc_p: sdc::Peripherals<'static>,
    rng: &'static mut embassy_nrf::rng::Rng<'static, embassy_nrf::mode::Async>,
    mpsl: &'static mpsl::MultiprotocolServiceLayer<'static>,
    tx_power_dbm: i8,
) -> Result<sdc::SoftdeviceController<'static>, sdc::Error> {
    static SDC_MEM: StaticCell<sdc::Mem<SDC_MEM_SIZE>> = StaticCell::new();
    let sdc_mem = SDC_MEM.init(sdc::Mem::<SDC_MEM_SIZE>::new());
    od_nrf::ble::build_peripheral_controller_with_tx_power(sdc_p, rng, mpsl, sdc_mem, tx_power_dbm)
}

/// Cold error path for MPSL initialization failure: logs over USB if powered, then reboots.
#[inline(always)]
pub(crate) async fn report_mpsl_failure_and_reboot(
    usbd: Peri<'static, USBD>,
    boot_usb: bool,
    err: &mpsl::Error,
) -> ! {
    if boot_usb {
        od_nrf::power::drive_pin_level(6, true);
        od_nrf::power::drive_pin_level(26, false);
        let vbus = SoftwareVbusDetect::new(true, true);
        let driver = UsbDriver::new(usbd, Irqs, &vbus);
        usb_serial::run_usb_serial(driver, report_startup_failure("MPSL init", err)).await;
    }
    od_nrf::power::reboot();
}

/// Cold error path for SoftDevice Controller build failure: logs over USB if powered, then reboots.
#[cfg(feature = "ble")]
#[inline(always)]
pub(crate) async fn report_sdc_failure_and_reboot(boot_usb: bool, err: &sdc::Error) -> ! {
    if boot_usb {
        od_nrf::power::drive_pin_level(6, true);
        od_nrf::power::drive_pin_level(26, false);
    }
    report_startup_failure("SDC build", err).await;
    od_nrf::power::reboot();
}

/// Initialize the 4 KiB EPD staging buffer in static memory (zeroed in place so
/// the buffer never lives on `embassy_main_task`'s stack).
pub(crate) fn init_epd_stage() -> &'static mut [u8; WRITE_STAGE_LEN] {
    static EPD_STAGE: StaticCell<[u8; WRITE_STAGE_LEN]> = StaticCell::new();
    let slot = EPD_STAGE.uninit();
    // SAFETY: `[u8; N]` is valid for all-zero bit patterns; zeroing in place keeps
    // the 4 KiB staging buffer off `embassy_main_task`'s stack.
    unsafe {
        slot.as_mut_ptr().write_bytes(0, 1);
        slot.assume_init_mut()
    }
}

/// Probe and initialize the external XIAO QSPI NOR flash behind `DormantQspi`.
#[cfg(od_board_qspi_dfu)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn init_qspi_dfu(
    qspi: Peri<'static, QSPI>,
    sck: Peri<'static, P0_21>,
    csn: Peri<'static, P0_25>,
    io0: Peri<'static, P0_20>,
    io1: Peri<'static, P0_24>,
    io2: Peri<'static, P0_22>,
    io3: Peri<'static, P0_23>,
) -> ([u8; 3], bool, &'static crate::ota::SharedQspiDfu) {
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
        qspi, Irqs, sck, csn, io0, io1, io2, io3, qspi_cfg,
    );
    (jedec, qspi_present, crate::ota::init_qspi_dfu(dormant_qspi))
}

#[cfg(not(od_board_qspi_dfu))]
pub(crate) fn park_optional_xiao_qspi(
    power_cfg: &DevicePowerConfig,
    reserved_pins: &mut PinReservationSet<32>,
) -> bool {
    const XIAO_QSPI_PINS: [u8; 6] = [20, 21, 22, 23, 24, 25];
    if power_cfg.has_xiao_init() && !reserved_pins.any_reserved(&XIAO_QSPI_PINS) {
        od_nrf::power::qspi_flash_deep_power_down(21, 25, 20, 24, 22, 23);
        reserved_pins.reserve_all(&XIAO_QSPI_PINS);
        true
    } else {
        false
    }
}

/// Reserve configured power rail, charger, and power latch pins before resolving battery/inputs,
/// and drive switched `pwr_pin` rails immediately to their inactive level.
pub(crate) fn resolve_power_and_latch(
    power_cfg: &DevicePowerConfig,
    reserved_pins: &mut PinReservationSet<32>,
) -> (Option<PowerRailConfig>, ChargerConfig) {
    let resolved = power_cfg.resolve_power_pins(
        reserved_pins,
        NRF52840_MAX_PIN,
        od_nrf::power::drive_pin_level,
    );
    od_nrf::power::apply_charger_enable(resolved.charger_cfg);
    if let Some(enable_pin) = resolved.hold_latch_pin {
        od_nrf::power::drive_pin_level(enable_pin, true);
    }
    (resolved.rail_cfg, resolved.charger_cfg)
}

/// Park EPD control pins safely: LOW when a switched rail starts OFF (no phantom powering),
/// or standard idle levels (CS/CS2/RST HIGH, DC LOW) when the panel rail is always on.
pub(crate) fn park_epd_cs_or_rst(pin: Peri<'static, AnyPin>, has_rail: bool) -> Output<'static> {
    if has_rail {
        od_nrf::power::park_pin_low(pin)
    } else {
        od_nrf::power::park_pin_high(pin)
    }
}

/// All assignable nRF52840 GPIO pins (excluding silicon-reserved XL1/XL2/NFC/nRESET,
/// and excluding XIAO QSPI pins P0.20..P0.25 under `cfg(od_board_qspi_dfu)`).
pub(crate) struct NrfGpioBank {
    pub(crate) p0_02: Peri<'static, P0_02>,
    pub(crate) p0_03: Peri<'static, P0_03>,
    pub(crate) p0_04: Peri<'static, P0_04>,
    pub(crate) p0_05: Peri<'static, P0_05>,
    pub(crate) p0_06: Peri<'static, P0_06>,
    pub(crate) p0_07: Peri<'static, P0_07>,
    pub(crate) p0_08: Peri<'static, P0_08>,
    pub(crate) p0_11: Peri<'static, P0_11>,
    pub(crate) p0_12: Peri<'static, P0_12>,
    pub(crate) p0_13: Peri<'static, P0_13>,
    pub(crate) p0_14: Peri<'static, P0_14>,
    pub(crate) p0_15: Peri<'static, P0_15>,
    pub(crate) p0_16: Peri<'static, P0_16>,
    pub(crate) p0_17: Peri<'static, P0_17>,
    pub(crate) p0_19: Peri<'static, P0_19>,
    #[cfg(not(od_board_qspi_dfu))]
    pub(crate) p0_20: Peri<'static, P0_20>,
    #[cfg(not(od_board_qspi_dfu))]
    pub(crate) p0_21: Peri<'static, P0_21>,
    #[cfg(not(od_board_qspi_dfu))]
    pub(crate) p0_22: Peri<'static, P0_22>,
    #[cfg(not(od_board_qspi_dfu))]
    pub(crate) p0_23: Peri<'static, P0_23>,
    #[cfg(not(od_board_qspi_dfu))]
    pub(crate) p0_24: Peri<'static, P0_24>,
    #[cfg(not(od_board_qspi_dfu))]
    pub(crate) p0_25: Peri<'static, P0_25>,
    pub(crate) p0_26: Peri<'static, P0_26>,
    pub(crate) p0_27: Peri<'static, P0_27>,
    pub(crate) p0_28: Peri<'static, P0_28>,
    pub(crate) p0_29: Peri<'static, P0_29>,
    pub(crate) p0_30: Peri<'static, P0_30>,
    pub(crate) p0_31: Peri<'static, P0_31>,
    pub(crate) p1_00: Peri<'static, P1_00>,
    pub(crate) p1_01: Peri<'static, P1_01>,
    pub(crate) p1_02: Peri<'static, P1_02>,
    pub(crate) p1_03: Peri<'static, P1_03>,
    pub(crate) p1_04: Peri<'static, P1_04>,
    pub(crate) p1_05: Peri<'static, P1_05>,
    pub(crate) p1_06: Peri<'static, P1_06>,
    pub(crate) p1_07: Peri<'static, P1_07>,
    pub(crate) p1_08: Peri<'static, P1_08>,
    pub(crate) p1_09: Peri<'static, P1_09>,
    pub(crate) p1_10: Peri<'static, P1_10>,
    pub(crate) p1_11: Peri<'static, P1_11>,
    pub(crate) p1_12: Peri<'static, P1_12>,
    pub(crate) p1_13: Peri<'static, P1_13>,
    pub(crate) p1_14: Peri<'static, P1_14>,
    pub(crate) p1_15: Peri<'static, P1_15>,
}

#[cfg(not(od_board_qspi_dfu))]
macro_rules! nrf_gpio_bank {
    ($p:expr) => {
        crate::app::board_hw::NrfGpioBank {
            p0_02: $p.P0_02,
            p0_03: $p.P0_03,
            p0_04: $p.P0_04,
            p0_05: $p.P0_05,
            p0_06: $p.P0_06,
            p0_07: $p.P0_07,
            p0_08: $p.P0_08,
            p0_11: $p.P0_11,
            p0_12: $p.P0_12,
            p0_13: $p.P0_13,
            p0_14: $p.P0_14,
            p0_15: $p.P0_15,
            p0_16: $p.P0_16,
            p0_17: $p.P0_17,
            p0_19: $p.P0_19,
            p0_20: $p.P0_20,
            p0_21: $p.P0_21,
            p0_22: $p.P0_22,
            p0_23: $p.P0_23,
            p0_24: $p.P0_24,
            p0_25: $p.P0_25,
            p0_26: $p.P0_26,
            p0_27: $p.P0_27,
            p0_28: $p.P0_28,
            p0_29: $p.P0_29,
            p0_30: $p.P0_30,
            p0_31: $p.P0_31,
            p1_00: $p.P1_00,
            p1_01: $p.P1_01,
            p1_02: $p.P1_02,
            p1_03: $p.P1_03,
            p1_04: $p.P1_04,
            p1_05: $p.P1_05,
            p1_06: $p.P1_06,
            p1_07: $p.P1_07,
            p1_08: $p.P1_08,
            p1_09: $p.P1_09,
            p1_10: $p.P1_10,
            p1_11: $p.P1_11,
            p1_12: $p.P1_12,
            p1_13: $p.P1_13,
            p1_14: $p.P1_14,
            p1_15: $p.P1_15,
        }
    };
}

#[cfg(od_board_qspi_dfu)]
macro_rules! nrf_gpio_bank {
    ($p:expr) => {
        crate::app::board_hw::NrfGpioBank {
            p0_02: $p.P0_02,
            p0_03: $p.P0_03,
            p0_04: $p.P0_04,
            p0_05: $p.P0_05,
            p0_06: $p.P0_06,
            p0_07: $p.P0_07,
            p0_08: $p.P0_08,
            p0_11: $p.P0_11,
            p0_12: $p.P0_12,
            p0_13: $p.P0_13,
            p0_14: $p.P0_14,
            p0_15: $p.P0_15,
            p0_16: $p.P0_16,
            p0_17: $p.P0_17,
            p0_19: $p.P0_19,
            p0_26: $p.P0_26,
            p0_27: $p.P0_27,
            p0_28: $p.P0_28,
            p0_29: $p.P0_29,
            p0_30: $p.P0_30,
            p0_31: $p.P0_31,
            p1_00: $p.P1_00,
            p1_01: $p.P1_01,
            p1_02: $p.P1_02,
            p1_03: $p.P1_03,
            p1_04: $p.P1_04,
            p1_05: $p.P1_05,
            p1_06: $p.P1_06,
            p1_07: $p.P1_07,
            p1_08: $p.P1_08,
            p1_09: $p.P1_09,
            p1_10: $p.P1_10,
            p1_11: $p.P1_11,
            p1_12: $p.P1_12,
            p1_13: $p.P1_13,
            p1_14: $p.P1_14,
            p1_15: $p.P1_15,
        }
    };
}
pub(crate) use nrf_gpio_bank;

struct ResolvedSaadcAndPool {
    saadc_input: AnyInput<'static>,
    batt_en_pin_num: Option<miser::pins::PinNumber>,
    batt_inverted: bool,
    internal_vdd: bool,
    pin_pool: [Option<Peri<'static, AnyPin>>; (NRF52840_MAX_PIN as usize) + 1],
}

fn resolve_saadc_and_pin_pool(
    power_cfg: &DevicePowerConfig,
    reserved_pins: &mut PinReservationSet<32>,
    gpios: NrfGpioBank,
) -> ResolvedSaadcAndPool {
    let batt_source = power_cfg.battery_sense_source(reserved_pins.as_slice(), NRF52840_MAX_PIN);
    let mut p0_02 = Some(gpios.p0_02);
    let mut p0_03 = Some(gpios.p0_03);
    let mut p0_04 = Some(gpios.p0_04);
    let mut p0_05 = Some(gpios.p0_05);
    let mut p0_28 = Some(gpios.p0_28);
    let mut p0_29 = Some(gpios.p0_29);
    let mut p0_30 = Some(gpios.p0_30);
    let mut p0_31 = Some(gpios.p0_31);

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
    pin_pool[6] = Some(gpios.p0_06.into());
    pin_pool[7] = Some(gpios.p0_07.into());
    pin_pool[8] = Some(gpios.p0_08.into());
    pin_pool[11] = Some(gpios.p0_11.into());
    pin_pool[12] = Some(gpios.p0_12.into());
    pin_pool[13] = Some(gpios.p0_13.into());
    pin_pool[14] = Some(gpios.p0_14.into());
    pin_pool[15] = Some(gpios.p0_15.into());
    pin_pool[16] = Some(gpios.p0_16.into());
    pin_pool[17] = Some(gpios.p0_17.into());
    pin_pool[19] = Some(gpios.p0_19.into());
    #[cfg(not(od_board_qspi_dfu))]
    {
        pin_pool[20] = Some(gpios.p0_20.into());
        pin_pool[21] = Some(gpios.p0_21.into());
        pin_pool[22] = Some(gpios.p0_22.into());
        pin_pool[23] = Some(gpios.p0_23.into());
        pin_pool[24] = Some(gpios.p0_24.into());
        pin_pool[25] = Some(gpios.p0_25.into());
    }
    pin_pool[26] = Some(gpios.p0_26.into());
    pin_pool[27] = Some(gpios.p0_27.into());
    pin_pool[28] = p0_28.map(Peri::into);
    pin_pool[29] = p0_29.map(Peri::into);
    pin_pool[30] = p0_30.map(Peri::into);
    pin_pool[31] = p0_31.map(Peri::into);
    pin_pool[32] = Some(gpios.p1_00.into());
    pin_pool[33] = Some(gpios.p1_01.into());
    pin_pool[34] = Some(gpios.p1_02.into());
    pin_pool[35] = Some(gpios.p1_03.into());
    pin_pool[36] = Some(gpios.p1_04.into());
    pin_pool[37] = Some(gpios.p1_05.into());
    pin_pool[38] = Some(gpios.p1_06.into());
    pin_pool[39] = Some(gpios.p1_07.into());
    pin_pool[40] = Some(gpios.p1_08.into());
    pin_pool[41] = Some(gpios.p1_09.into());
    pin_pool[42] = Some(gpios.p1_10.into());
    pin_pool[43] = Some(gpios.p1_11.into());
    pin_pool[44] = Some(gpios.p1_12.into());
    pin_pool[45] = Some(gpios.p1_13.into());
    pin_pool[46] = Some(gpios.p1_14.into());
    pin_pool[47] = Some(gpios.p1_15.into());

    ResolvedSaadcAndPool {
        saadc_input,
        batt_en_pin_num: batt_en_pin_num.and_then(miser::pins::PinNumber::new),
        batt_inverted,
        internal_vdd,
        pin_pool,
    }
}

fn wire_panel_spim(
    spi2: Peri<'static, SPI2>,
    display_bus: &ResolvedDisplayBus,
    rail_cfg: Option<PowerRailConfig>,
    clock: &'static SharedHfclk,
    epd_stage: &'static mut [u8; WRITE_STAGE_LEN],
    pin_pool: &mut [Option<Peri<'static, AnyPin>>; (NRF52840_MAX_PIN as usize) + 1],
) -> NrfPanelIo {
    let mut power_gate = od_nrf::power::NrfPanelPowerGate::new(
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
    let epd_cs = park_epd_cs_or_rst(pin_pool[display_bus.cs as usize].take().unwrap(), has_rail);
    let epd_cs2 = display_bus
        .cs2
        .and_then(|pin| pin_pool[pin as usize].take())
        .map(|pin| park_epd_cs_or_rst(pin, has_rail));
    let epd_dc = od_nrf::power::park_pin_low(pin_pool[display_bus.dc as usize].take().unwrap());
    let epd_rst = park_epd_cs_or_rst(pin_pool[display_bus.rst as usize].take().unwrap(), has_rail);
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
    spim_cfg.frequency = select_spim_frequency(display_bus.speed_hz);
    let spim = if let Some(miso) = spi_miso {
        Spim::new(spi2, Irqs, spi_sck, miso, spi_mosi, spim_cfg)
    } else {
        Spim::new_txonly(spi2, Irqs, spi_sck, spi_mosi, spim_cfg)
    };
    // Immediately park SPIM2 (`ENABLE=0`, `PSEL=0xFFFF_FFFF`) and switched-rail pins
    // so `SPIM2` and `BUSY` do not leak before/without a boot-screen refresh.
    power_gate.park_idle_sync();
    static SPI_BUS: StaticCell<Mutex<NoopRawMutex, Spim<'static>>> = StaticCell::new();
    let spi_bus = SPI_BUS.init(Mutex::<NoopRawMutex, _>::new(spim));
    let epd_spi = SpiDevice::new(spi_bus, epd_cs);
    let epd_spi2 = epd_cs2.map(|cs2| SpiDevice::new(spi_bus, cs2));

    app::PanelIo {
        spi: epd_spi,
        spi2: epd_spi2,
        dc: epd_dc,
        rst: epd_rst,
        busy: epd_busy,
        power_gate,
        stage: epd_stage,
    }
}

pub(crate) struct WiredBoard {
    pub(crate) panel: NrfPanelIo,
    pub(crate) display_bus: ResolvedDisplayBus,
    pub(crate) rail_cfg: Option<PowerRailConfig>,
    pub(crate) charger_cfg: ChargerConfig,
    pub(crate) saadc: od_nrf::adc::DormantSaadc<'static>,
    pub(crate) batt_en: Option<Output<'static>>,
    pub(crate) batt_inverted: bool,
    pub(crate) internal_vdd: bool,
    pub(crate) sleep_plan: SleepPinPlan,
    pub(crate) reserved_pins: PinReservationSet<32>,
    pub(crate) validated_leds: [Option<od_device::config::ResolvedLedConfig>; 4],
    pub(crate) preserve_xiao_qspi_csn: bool,
    pub(crate) input_count: usize,
}

/// Synchronously resolve FlexTLV display bus, rail/charger/latch, pin pool, SPIM2,
/// `DormantSaadc`, and digital button tasks. Marked `#[inline(never)]` so boot-only
/// pin-pool stack slots stay out of `embassy_main_task`'s runtime poll frame.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn wire_board_hardware(
    spawner: Spawner,
    active_config: &[u8],
    power_cfg: &DevicePowerConfig,
    gpios: NrfGpioBank,
    spi2: Peri<'static, SPI2>,
    saadc_periph: Peri<'static, SAADC>,
    clock: &'static SharedHfclk,
    epd_stage: &'static mut [u8; WRITE_STAGE_LEN],
    boot_usb: bool,
    #[cfg(od_board_qspi_dfu)] qspi_present: bool,
) -> WiredBoard {
    let display_bus = ResolvedDisplayBus::from_blob_or_default(
        active_config,
        HW_RESERVED_PINS,
        NRF52840_MAX_PIN,
        en04::DEFAULT_DISPLAY_BUS,
    );
    let mut reserved_pins = PinReservationSet::<32>::new();
    reserved_pins.reserve_all(HW_RESERVED_PINS);
    let (bus_pins, bus_pin_len) = display_bus.used_pins();
    reserved_pins.reserve_all(&bus_pins[..bus_pin_len]);

    #[cfg(not(od_board_qspi_dfu))]
    let preserve_xiao_qspi_csn = park_optional_xiao_qspi(power_cfg, &mut reserved_pins);
    #[cfg(od_board_qspi_dfu)]
    let preserve_xiao_qspi_csn = qspi_present;

    let (rail_cfg, charger_cfg) = resolve_power_and_latch(power_cfg, &mut reserved_pins);
    let ResolvedSaadcAndPool {
        saadc_input,
        batt_en_pin_num,
        batt_inverted,
        internal_vdd,
        mut pin_pool,
    } = resolve_saadc_and_pin_pool(power_cfg, &mut reserved_pins, gpios);

    let sleep_plan =
        SleepPinPlan::from_config(power_cfg, reserved_pins.as_slice(), NRF52840_MAX_PIN, false);

    let (resolved_inputs, input_count) =
        power_cfg.resolve_digital_inputs(reserved_pins.as_slice(), NRF52840_MAX_PIN);
    for input in resolved_inputs[..input_count].iter().flatten() {
        if let Some(pin) = pin_pool[input.pin as usize].take() {
            reserved_pins.reserve(input.pin);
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

    let panel = wire_panel_spim(
        spi2,
        &display_bus,
        rail_cfg,
        clock,
        epd_stage,
        &mut pin_pool,
    );

    let mut saadc_cfg = SaadcConfig::default();
    saadc_cfg.resolution = Resolution::_12bit;
    let mut ch_cfg = ChannelConfig::single_ended(saadc_input);
    ch_cfg.gain = Gain::Gain1_6;
    ch_cfg.reference = Reference::Internal;
    let saadc = od_nrf::adc::init_dormant_saadc(saadc_periph, Irqs, saadc_cfg, [ch_cfg]);
    let batt_en = batt_en_pin_num
        .and_then(|pin| pin_pool[pin.raw() as usize].take())
        .map(|pin| {
            let idle_level = if batt_inverted {
                Level::High
            } else {
                Level::Low
            };
            Output::new(pin, idle_level, OutputDrive::Standard)
        });

    // Validate and reserve FlexTLV `LedConfig` (0x21) pins against silicon-reserved
    // pads (XL1/XL2 32 kHz LFCLK, NFC, nRESET, XIAO QSPI), `NRF52840_MAX_PIN`, and
    // already-claimed SPI/EPD/power/ADC/button pins so `CMD_LED_ACTIVATE`/`STOP`
    // can never clobber critical hardware.
    let mut validated_leds = [None; 4];
    for inst in 0u8..4 {
        if let Some(mut led) = od_device::config::find_led_config(active_config, inst) {
            let mut any_valid = false;
            for pin in &mut led.pins {
                let p = *pin;
                if p == od_device::config::PIN_UNUSED {
                    continue;
                }
                if p <= NRF52840_MAX_PIN
                    && pin_pool[p as usize].is_some()
                    && reserved_pins.try_claim(p)
                {
                    let _ = pin_pool[p as usize].take();
                    any_valid = true;
                } else {
                    *pin = od_device::config::PIN_UNUSED;
                }
            }
            if any_valid {
                validated_leds[usize::from(inst)] = Some(led);
            }
        }
    }

    // Disconnect input buffers and pulls on every unclaimed, unreserved GPIO left in
    // `pin_pool` so any pins configured by the UF2 bootloader cannot float or leak in
    // System ON. On USB boot, early-boot LED pins (P0.06/P0.26/P0.30) are disconnected
    // right after `finish_boot_usb_leds` finishes.
    for pin in 0..=NRF52840_MAX_PIN {
        if pin_pool[pin as usize].is_some()
            && !reserved_pins.contains(pin)
            && !(boot_usb && matches!(pin, 6 | 26 | 30))
        {
            od_nrf::power::disconnect_pin_input(pin);
        }
    }

    WiredBoard {
        panel,
        display_bus,
        rail_cfg,
        charger_cfg,
        saadc,
        batt_en,
        batt_inverted,
        internal_vdd,
        sleep_plan,
        reserved_pins,
        validated_leds,
        preserve_xiao_qspi_csn,
        input_count,
    }
}

/// Take the initial battery voltage, charger state, and die temperature sample
/// so `allow_write()` is live before radio startup.
#[inline(always)]
pub(crate) async fn sample_initial_telemetry(
    board: &mut WiredBoard,
    mpsl: &'static mpsl::MultiprotocolServiceLayer<'static>,
) {
    usb_println!("stage 5: saadc");
    Timer::after_millis(20).await;
    let initial_usb = od_nrf::power::usb_vbus_present();
    if let Some(charging) = od_nrf::power::read_charge_state(board.charger_cfg, initial_usb) {
        app::TELEMETRY.update_charging(charging);
    }
    let initial_mv = od_nrf::adc::read_pin_mv_with_optional_enable(
        &mut board.saadc,
        board.batt_en.as_mut(),
        board.batt_inverted,
    )
    .await;
    if board.internal_vdd {
        app::TELEMETRY.update_power_direct_mv(initial_mv, initial_usb);
    } else {
        app::TELEMETRY.update_power_from_nordic_adc_mv(initial_mv, initial_usb);
    }
    app::TELEMETRY.update_temperature_half_c(od_nrf::temp::read_half_c(mpsl));
}

/// Complete early-boot USB status LED feedback and unconditionally turn off and
/// disconnect unreserved XIAO RGB LED pins (`P0.06`/`P0.26`/`P0.30`).
#[inline(always)]
pub(crate) async fn finish_boot_usb_leds(
    boot_usb: bool,
    has_xiao_init: bool,
    reserved_pins: &PinReservationSet<32>,
) {
    if !boot_usb {
        return;
    }
    if has_xiao_init && !reserved_pins.contains(30) {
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
