//! Dynamic FlexTLV pin resolution and board hardware bring-up helpers for Xteink X4.

use embassy_embedded_hal::shared_bus::asynch::spi::SpiDevice;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::mutex::Mutex;
use esp_hal::analog::adc::{Adc, AdcCalCurve, AdcConfig, AdcPin, Attenuation};
use esp_hal::dma::{DmaRxBuf, DmaTxBuf};
use esp_hal::gpio::{AnyPin, Input, InputConfig, Level, Output, OutputConfig, Pin, Pull};
use esp_hal::peripherals::{
    ADC1, DMA_CH0, GPIO0, GPIO1, GPIO10, GPIO11, GPIO12, GPIO13, GPIO14, GPIO15, GPIO16, GPIO17,
    GPIO2, GPIO20, GPIO21, GPIO3, GPIO4, GPIO5, GPIO6, GPIO7, GPIO8, GPIO9, SPI2, TSENS,
};
use esp_hal::spi::master::{Config as SpiConfig, Spi, SpiDma};
use esp_hal::spi::Mode as SpiMode;
use esp_hal::time::Rate;
use esp_hal::{dma_rx_buffer, dma_tx_buffer};
use od_device::config::{
    BatterySenseSource, ChargerConfig, DevicePowerConfig, PinReservationSet, PowerLatchMode,
    PowerRailConfig, ResolvedDisplayBus, MAX_DIGITAL_INPUTS,
};
use od_device::epd::WRITE_STAGE_LEN;
use od_device::power::{SleepPinPlan, SleepPinPlanConfigExt};
use od_esp32::power::{to_esp_pull, EspPanelPowerGate, UsbWakeLock, ESP32C3_MAX_PIN};
use static_cell::StaticCell;

use super::monitor::{sample_temperature, Esp32c3BattAdcPin, ExtraDigitalButton};
use super::X4SpiDevice;
use crate::app;

/// Non-assignable ESP32-C3 hardware pins (USB-Serial/JTAG D-/D+).
pub(crate) const ESP32C3_HW_RESERVED_PINS: &[u8] = &[18, 19];

pub(crate) const fn parse_spi_mhz_env() -> u32 {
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

pub(crate) const DEFAULT_SPI_SPEED_HZ: u32 = parse_spi_mhz_env() * 1_000_000;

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

pub(crate) fn init_dma_buffers() -> (DmaRxBuf, DmaTxBuf) {
    #[allow(clippy::manual_div_ceil)]
    let rx = match dma_rx_buffer!(512) {
        Ok(buf) => buf,
        Err(err) => {
            esp_println::println!("DMA RX buf init failed: {:?}", err);
            loop {
                core::hint::spin_loop();
            }
        }
    };
    #[allow(clippy::manual_div_ceil)]
    let tx = match dma_tx_buffer!(4096) {
        Ok(buf) => buf,
        Err(err) => {
            esp_println::println!("DMA TX buf init failed: {:?}", err);
            loop {
                core::hint::spin_loop();
            }
        }
    };
    (rx, tx)
}

/// All assignable ESP32-C3 GPIOs (excluding silicon-reserved USB-Serial/JTAG GPIO18/19).
pub(crate) struct X4GpioBank {
    pub(crate) gpio0: GPIO0<'static>,
    pub(crate) gpio1: GPIO1<'static>,
    pub(crate) gpio2: GPIO2<'static>,
    pub(crate) gpio3: GPIO3<'static>,
    pub(crate) gpio4: GPIO4<'static>,
    pub(crate) gpio5: GPIO5<'static>,
    pub(crate) gpio6: GPIO6<'static>,
    pub(crate) gpio7: GPIO7<'static>,
    pub(crate) gpio8: GPIO8<'static>,
    pub(crate) gpio9: GPIO9<'static>,
    pub(crate) gpio10: GPIO10<'static>,
    pub(crate) gpio11: GPIO11<'static>,
    pub(crate) gpio12: GPIO12<'static>,
    pub(crate) gpio13: GPIO13<'static>,
    pub(crate) gpio14: GPIO14<'static>,
    pub(crate) gpio15: GPIO15<'static>,
    pub(crate) gpio16: GPIO16<'static>,
    pub(crate) gpio17: GPIO17<'static>,
    pub(crate) gpio20: GPIO20<'static>,
    pub(crate) gpio21: GPIO21<'static>,
}

macro_rules! x4_gpio_bank {
    ($p:expr) => {
        crate::app::board_hw::X4GpioBank {
            gpio0: $p.GPIO0,
            gpio1: $p.GPIO1,
            gpio2: $p.GPIO2,
            gpio3: $p.GPIO3,
            gpio4: $p.GPIO4,
            gpio5: $p.GPIO5,
            gpio6: $p.GPIO6,
            gpio7: $p.GPIO7,
            gpio8: $p.GPIO8,
            gpio9: $p.GPIO9,
            gpio10: $p.GPIO10,
            gpio11: $p.GPIO11,
            gpio12: $p.GPIO12,
            gpio13: $p.GPIO13,
            gpio14: $p.GPIO14,
            gpio15: $p.GPIO15,
            gpio16: $p.GPIO16,
            gpio17: $p.GPIO17,
            gpio20: $p.GPIO20,
            gpio21: $p.GPIO21,
        }
    };
}
pub(crate) use x4_gpio_bank;

pub(crate) struct WiredPanel {
    pub(crate) epd_spi: X4SpiDevice,
    pub(crate) epd_spi2: Option<X4SpiDevice>,
    pub(crate) epd_dc: Output<'static>,
    pub(crate) epd_rst: Output<'static>,
    pub(crate) epd_busy: Input<'static>,
    pub(crate) power_gate: EspPanelPowerGate,
}

pub(crate) struct WiredBoard {
    pub(crate) panel: WiredPanel,
    pub(crate) display_bus: ResolvedDisplayBus,
    pub(crate) charger_cfg: ChargerConfig,
    pub(crate) adc1_cfg: AdcConfig<ADC1<'static>>,
    pub(crate) batt_pin: Option<Esp32c3BattAdcPin>,
    pub(crate) batt_en: Option<Output<'static>>,
    pub(crate) batt_inverted: bool,
    pub(crate) l1_pin: Option<AdcPin<GPIO1<'static>, ADC1<'static>>>,
    pub(crate) l2_pin: Option<AdcPin<GPIO2<'static>, ADC1<'static>>>,
    pub(crate) usb_sense: Option<Input<'static>>,
    pub(crate) usb_wake_lock: UsbWakeLock,
    pub(crate) pwr_btn: Option<Input<'static>>,
    pub(crate) pwr_latch: Option<Output<'static>>,
    pub(crate) sd_cs: Option<Output<'static>>,
    pub(crate) epd_sleep_hold_pins: [u8; 4],
    pub(crate) epd_sleep_hold_len: usize,
    pub(crate) extra_buttons: [Option<ExtraDigitalButton>; MAX_DIGITAL_INPUTS],
    pub(crate) extra_button_count: usize,
    pub(crate) sleep_plan: SleepPinPlan,
}

pub(crate) struct InitialTelemetry {
    pub(crate) adc1: Option<Adc<'static, ADC1<'static>, esp_hal::Async>>,
    pub(crate) batt_mv: u16,
    pub(crate) temp_half_c: i16,
    pub(crate) usb: bool,
    pub(crate) l1_idle: u16,
    pub(crate) l2_idle: u16,
}

/// Resolve power rail, charger, and power latch pins from FlexTLV, driving switched
/// `pwr_pin` rails immediately to their inactive level.
pub(crate) fn resolve_power_and_latch(
    power_cfg: &DevicePowerConfig,
    reserved_pins: &mut PinReservationSet<22>,
) -> (
    Option<PowerRailConfig>,
    ChargerConfig,
    Option<miser::pins::PinNumber>,
    Option<miser::pins::PinNumber>,
) {
    let rail_cfg = power_cfg
        .power_rail(ESP32C3_MAX_PIN)
        .filter(|r| !reserved_pins.contains(r.pin));
    if let Some(rail) = rail_cfg {
        od_esp32::power::drive_pin_level(rail.pin, rail.active_low);
        reserved_pins.reserve(rail.pin);
    }
    let charger_cfg = power_cfg.charger_config(reserved_pins.as_slice(), ESP32C3_MAX_PIN);
    if let Some(en) = charger_cfg.enable {
        reserved_pins.reserve(en.pin);
    }
    if let Some(st) = charger_cfg.state {
        reserved_pins.reserve(st.pin);
    }
    od_esp32::power::apply_charger_enable(charger_cfg);

    let latch_mode = power_cfg.power_latch_mode(ESP32C3_MAX_PIN);
    let (pwr_latch_pin_num, pwr_btn_pin_num) = match latch_mode {
        PowerLatchMode::HoldPin {
            enable_pin,
            button_pin,
        } => {
            let latch = reserved_pins
                .try_claim(enable_pin)
                .then_some(enable_pin)
                .and_then(miser::pins::PinNumber::new);
            let btn = button_pin
                .filter(|&p| reserved_pins.try_claim(p))
                .and_then(miser::pins::PinNumber::new);
            (latch, btn)
        }
        PowerLatchMode::Dff {
            data_pin,
            clock_pin,
        } => {
            if reserved_pins.try_claim(data_pin) {
                od_esp32::power::drive_pin_level(data_pin, true);
            }
            if reserved_pins.try_claim(clock_pin) {
                od_esp32::power::drive_pin_level(clock_pin, false);
            }
            (None, None)
        }
        PowerLatchMode::None => (None, None),
    };
    (rail_cfg, charger_cfg, pwr_latch_pin_num, pwr_btn_pin_num)
}

pub(crate) struct ResolvedBattAdc {
    pub(crate) batt_pin: Option<Esp32c3BattAdcPin>,
    pub(crate) batt_en_pin_num: Option<miser::pins::PinNumber>,
    pub(crate) batt_inverted: bool,
    pub(crate) l1_pin: Option<AdcPin<GPIO1<'static>, ADC1<'static>>>,
    pub(crate) l2_pin: Option<AdcPin<GPIO2<'static>, ADC1<'static>>>,
}

static RESOLVED_POWER_META: embassy_sync::blocking_mutex::Mutex<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    core::cell::Cell<(ChargerConfig, bool)>,
> = embassy_sync::blocking_mutex::Mutex::new(core::cell::Cell::new((
    ChargerConfig {
        enable: None,
        state: None,
    },
    false,
)));

/// Return `(charger_cfg, internal_vdd)` resolved during `wire_board_hardware` (`OD-187`).
pub(crate) fn resolved_charger_and_vdd() -> (ChargerConfig, bool) {
    RESOLVED_POWER_META.lock(|cell| cell.get())
}

/// Resolve calibrated `ADC1` battery-sense pin (`GPIO0..=GPIO4`, falling back to X4 `GPIO0`)
/// and optional X4 analog resistor ladders (`GPIO1`/`GPIO2`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_batt_adc(
    power_cfg: &DevicePowerConfig,
    reserved_pins: &mut PinReservationSet<22>,
    adc1_cfg: &mut AdcConfig<ADC1<'static>>,
    gpio0: &mut Option<GPIO0<'static>>,
    gpio1: &mut Option<GPIO1<'static>>,
    gpio2: &mut Option<GPIO2<'static>>,
    gpio3: &mut Option<GPIO3<'static>>,
    gpio4: &mut Option<GPIO4<'static>>,
) -> ResolvedBattAdc {
    let batt_source = power_cfg.battery_sense_source(reserved_pins.as_slice(), ESP32C3_MAX_PIN);
    let (batt_pin_num, batt_en_pin_num, batt_inverted) = match batt_source {
        BatterySenseSource::ExternalPin {
            pin,
            enable_pin,
            enable_inverted,
        } => (Some(pin), enable_pin, enable_inverted),
        BatterySenseSource::InternalVdd => ((!reserved_pins.contains(0)).then_some(0), None, false),
    };

    let batt_pin: Option<Esp32c3BattAdcPin> = match batt_pin_num {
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
        reserved_pins.reserve(pin);
        if let Some(en) = batt_en_pin_num {
            reserved_pins.reserve(en);
        }
    }
    let l1_pin = if !reserved_pins.contains(1) {
        gpio1.take().map(|p| {
            reserved_pins.reserve(1);
            adc1_cfg.enable_pin(p, Attenuation::_11dB)
        })
    } else {
        None
    };
    let l2_pin = if !reserved_pins.contains(2) {
        gpio2.take().map(|p| {
            reserved_pins.reserve(2);
            adc1_cfg.enable_pin(p, Attenuation::_11dB)
        })
    } else {
        None
    };
    ResolvedBattAdc {
        batt_pin,
        batt_en_pin_num: batt_en_pin_num.and_then(miser::pins::PinNumber::new),
        batt_inverted,
        l1_pin,
        l2_pin,
    }
}

pub(crate) fn park_epd_cs_or_rst(pin: AnyPin<'static>, has_rail: bool) -> Output<'static> {
    if has_rail {
        od_esp32::power::park_pin_low(pin)
    } else {
        od_esp32::power::park_pin_high(pin)
    }
}

pub(crate) fn init_busy_input(pin: AnyPin<'static>) -> Input<'static> {
    // OD-139 tests only the X4 EP426 preset, whose BUSY idle level is low.
    let busy_pull = if cfg!(feature = "leak-busy") {
        Pull::Down
    } else {
        Pull::None
    };
    Input::new(pin, InputConfig::default().with_pull(busy_pull))
}

fn wire_spi_and_panel(
    spi2: SPI2<'static>,
    dma_ch0: DMA_CH0<'static>,
    dma_rx_buf: DmaRxBuf,
    dma_tx_buf: DmaTxBuf,
    display_bus: &ResolvedDisplayBus,
    rail_cfg: Option<PowerRailConfig>,
    pin_pool: &mut [Option<AnyPin<'static>>; (ESP32C3_MAX_PIN as usize) + 1],
) -> WiredPanel {
    let sck_pin = pin_pool[display_bus.sck as usize].take().unwrap();
    let mosi_pin = pin_pool[display_bus.mosi as usize].take().unwrap();
    let miso_pin = display_bus.miso.and_then(|p| pin_pool[p as usize].take());
    let spi_base = match Spi::new(
        spi2,
        SpiConfig::default()
            .with_frequency(Rate::from_hz(display_bus.speed_hz))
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
        #[cfg(feature = "leak-miso")]
        let miso = Input::new(miso, InputConfig::default().with_pull(Pull::Up)).peripheral_input();
        spi_base
            .with_miso(miso)
            .with_dma(dma_ch0)
            .with_buffers(dma_rx_buf, dma_tx_buf)
            .into_async()
    } else {
        spi_base
            .with_dma(dma_ch0)
            .with_buffers(dma_rx_buf, dma_tx_buf)
            .into_async()
    };
    static SPI_BUS: StaticCell<Mutex<NoopRawMutex, SpiDma<'static, esp_hal::Async>>> =
        StaticCell::new();
    let spi_bus = SPI_BUS.init(Mutex::<NoopRawMutex, _>::new(spi));

    let has_rail = rail_cfg.is_some();
    let epd_cs = park_epd_cs_or_rst(pin_pool[display_bus.cs as usize].take().unwrap(), has_rail);
    let epd_spi = SpiDevice::new(spi_bus, epd_cs);
    let epd_spi2 = display_bus
        .cs2
        .and_then(|p| pin_pool[p as usize].take())
        .map(|p| park_epd_cs_or_rst(p, has_rail))
        .map(|cs2| SpiDevice::new(spi_bus, cs2));
    let epd_dc = od_esp32::power::park_pin_low(pin_pool[display_bus.dc as usize].take().unwrap());
    let epd_rst = park_epd_cs_or_rst(pin_pool[display_bus.rst as usize].take().unwrap(), has_rail);
    let epd_busy = init_busy_input(pin_pool[display_bus.busy as usize].take().unwrap());
    let power_gate = EspPanelPowerGate::new(
        rail_cfg,
        display_bus.cs,
        display_bus.sck,
        display_bus.mosi,
        display_bus.busy,
        false,
    )
    .with_cs2(display_bus.cs2)
    .with_miso(display_bus.miso);
    WiredPanel {
        epd_spi,
        epd_spi2,
        epd_dc,
        epd_rst,
        epd_busy,
        power_gate,
    }
}

fn resolve_extra_buttons(
    power_cfg: &DevicePowerConfig,
    reserved_pins: &mut PinReservationSet<22>,
    pin_pool: &mut [Option<AnyPin<'static>>; (ESP32C3_MAX_PIN as usize) + 1],
) -> ([Option<ExtraDigitalButton>; MAX_DIGITAL_INPUTS], usize) {
    let (resolved_inputs, resolved_input_count) =
        power_cfg.resolve_digital_inputs(reserved_pins.as_slice(), ESP32C3_MAX_PIN);
    let mut extra_buttons: [Option<ExtraDigitalButton>; MAX_DIGITAL_INPUTS] =
        [const { None }; MAX_DIGITAL_INPUTS];
    let mut extra_button_count = 0usize;
    for input in resolved_inputs[..resolved_input_count].iter().flatten() {
        let Some(pin) = pin_pool[input.pin as usize].take() else {
            continue;
        };
        reserved_pins.reserve(input.pin);
        extra_buttons[extra_button_count] = Some(ExtraDigitalButton {
            id: input.id,
            pin: Input::new(
                pin,
                InputConfig::default().with_pull(to_esp_pull(input.pull)),
            ),
            inverted: input.inverted,
            pressed: false,
            count: 0,
        });
        extra_button_count += 1;
    }
    (extra_buttons, extra_button_count)
}

fn build_epd_sleep_hold_pins(display_bus: &ResolvedDisplayBus) -> ([u8; 4], usize) {
    let mut pins = [0xFFu8; 4];
    pins[0] = display_bus.dc;
    pins[1] = display_bus.rst;
    pins[2] = display_bus.cs;
    let mut len = 3usize;
    if let Some(cs2) = display_bus.cs2 {
        pins[len] = cs2;
        len += 1;
    }
    (pins, len)
}

/// Resolve FlexTLV display bus, power rail, battery ADC, SPI2 DMA bus, EPD control pins,
/// digital inputs, and sleep hold pins from the ESP32-C3 GPIO bank.
#[inline(never)]
pub(crate) fn wire_board_hardware(
    active_config: &[u8],
    power_cfg: &DevicePowerConfig,
    gpios: X4GpioBank,
    spi2: SPI2<'static>,
    dma_ch0: DMA_CH0<'static>,
    dma_rx_buf: DmaRxBuf,
    dma_tx_buf: DmaTxBuf,
) -> WiredBoard {
    let display_bus = ResolvedDisplayBus::from_blob_or_default(
        active_config,
        ESP32C3_HW_RESERVED_PINS,
        ESP32C3_MAX_PIN,
        app::default_display_bus(DEFAULT_SPI_SPEED_HZ),
    );
    let mut reserved_pins = PinReservationSet::<22>::new();
    reserved_pins.reserve_all(ESP32C3_HW_RESERVED_PINS);
    let (bus_pins, bus_pin_len) = display_bus.used_pins();
    reserved_pins.reserve_all(&bus_pins[..bus_pin_len]);

    let (rail_cfg, charger_cfg, pwr_latch_pin_num, pwr_btn_pin_num) =
        resolve_power_and_latch(power_cfg, &mut reserved_pins);

    let internal_vdd = matches!(
        power_cfg.battery_sense_source(reserved_pins.as_slice(), ESP32C3_MAX_PIN),
        BatterySenseSource::InternalVdd
    );
    RESOLVED_POWER_META.lock(|cell| cell.set((charger_cfg, internal_vdd)));

    let mut gpio0 = Some(gpios.gpio0);
    let mut gpio1 = Some(gpios.gpio1);
    let mut gpio2 = Some(gpios.gpio2);
    let mut gpio3 = Some(gpios.gpio3);
    let mut gpio4 = Some(gpios.gpio4);
    let mut adc1_cfg = AdcConfig::new();
    let ResolvedBattAdc {
        batt_pin,
        batt_en_pin_num,
        batt_inverted,
        l1_pin,
        l2_pin,
    } = resolve_batt_adc(
        power_cfg,
        &mut reserved_pins,
        &mut adc1_cfg,
        &mut gpio0,
        &mut gpio1,
        &mut gpio2,
        &mut gpio3,
        &mut gpio4,
    );

    let mut pin_pool: [Option<AnyPin<'static>>; (ESP32C3_MAX_PIN as usize) + 1] =
        [const { None }; (ESP32C3_MAX_PIN as usize) + 1];
    pin_pool[0] = gpio0.map(Pin::degrade);
    pin_pool[1] = gpio1.map(Pin::degrade);
    pin_pool[2] = gpio2.map(Pin::degrade);
    pin_pool[3] = gpio3.map(Pin::degrade);
    pin_pool[4] = gpio4.map(Pin::degrade);
    pin_pool[5] = Some(gpios.gpio5.degrade());
    pin_pool[6] = Some(gpios.gpio6.degrade());
    pin_pool[7] = Some(gpios.gpio7.degrade());
    pin_pool[8] = Some(gpios.gpio8.degrade());
    pin_pool[9] = Some(gpios.gpio9.degrade());
    pin_pool[10] = Some(gpios.gpio10.degrade());
    pin_pool[11] = Some(gpios.gpio11.degrade());
    pin_pool[12] = Some(gpios.gpio12.degrade());
    pin_pool[13] = Some(gpios.gpio13.degrade());
    pin_pool[14] = Some(gpios.gpio14.degrade());
    pin_pool[15] = Some(gpios.gpio15.degrade());
    pin_pool[16] = Some(gpios.gpio16.degrade());
    pin_pool[17] = Some(gpios.gpio17.degrade());
    pin_pool[20] = Some(gpios.gpio20.degrade());
    pin_pool[21] = Some(gpios.gpio21.degrade());

    let pwr_latch = pwr_latch_pin_num
        .and_then(|p| pin_pool[p.raw() as usize].take())
        .map(od_esp32::power::hold_power_latch);
    let sd_cs = (!reserved_pins.contains(12))
        .then(|| pin_pool[12].take())
        .flatten()
        .map(od_esp32::power::park_pin_high);
    let usb_sense = charger_cfg
        .state
        .map(|s| s.pin)
        .or_else(|| (!reserved_pins.contains(20)).then_some(20))
        .and_then(|p| pin_pool[p as usize].take())
        .map(|p| Input::new(p, InputConfig::default().with_pull(Pull::None)));
    let mut usb_wake_lock = UsbWakeLock::new();
    usb_wake_lock.sync(usb_sense.as_ref().is_some_and(Input::is_high));
    let pwr_btn = pwr_btn_pin_num
        .and_then(|p| pin_pool[p.raw() as usize].take())
        .map(|p| Input::new(p, InputConfig::default().with_pull(Pull::Up)));
    let batt_en = batt_en_pin_num
        .and_then(|p| pin_pool[p.raw() as usize].take())
        .map(|p| {
            let idle = if batt_inverted {
                Level::High
            } else {
                Level::Low
            };
            Output::new(p, idle, OutputConfig::default())
        });

    let panel = wire_spi_and_panel(
        spi2,
        dma_ch0,
        dma_rx_buf,
        dma_tx_buf,
        &display_bus,
        rail_cfg,
        &mut pin_pool,
    );
    let (extra_buttons, extra_button_count) =
        resolve_extra_buttons(power_cfg, &mut reserved_pins, &mut pin_pool);
    let (epd_sleep_hold_pins, epd_sleep_hold_len) = build_epd_sleep_hold_pins(&display_bus);
    let sleep_plan =
        SleepPinPlan::from_config(power_cfg, reserved_pins.as_slice(), ESP32C3_MAX_PIN, false);
    od_esp32::power::release_sleep_hold_pins(sleep_plan.sleep_holds());

    WiredBoard {
        panel,
        display_bus,
        charger_cfg,
        adc1_cfg,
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
    }
}

/// Initialize `ADC1`, take initial battery/ladder/charge/temperature readings,
/// and seed `app::TELEMETRY` before radio start.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn sample_initial_telemetry(
    adc1_periph: ADC1<'static>,
    adc1_cfg: AdcConfig<ADC1<'static>>,
    batt_pin: &mut Option<Esp32c3BattAdcPin>,
    batt_en: &mut Option<Output<'static>>,
    batt_inverted: bool,
    l1_pin: &mut Option<AdcPin<GPIO1<'static>, ADC1<'static>>>,
    l2_pin: &mut Option<AdcPin<GPIO2<'static>, ADC1<'static>>>,
    usb_sense: Option<&Input<'static>>,
    charger_cfg: ChargerConfig,
    tsens: &mut TSENS<'static>,
) -> InitialTelemetry {
    let usb = usb_sense.is_some_and(Input::is_high);
    let (adc1, batt_mv, l1_idle, l2_idle) = match Adc::new(adc1_periph, adc1_cfg) {
        Ok(adc1) => {
            let mut adc1 = adc1.into_async();
            let mv = if let Some(pin) = batt_pin.as_mut() {
                let adc_mv = pin
                    .read_mv(&mut adc1, batt_en.as_mut(), batt_inverted)
                    .await
                    .unwrap_or(0);
                app::TELEMETRY.update_power_from_adc_mv(adc_mv, usb)
            } else {
                app::TELEMETRY.update_usb_powered(usb);
                0
            };
            let l1 = match l1_pin.as_mut() {
                Some(pin) => od_esp32::adc::read_averaged_async(&mut adc1, pin)
                    .await
                    .unwrap_or(4095),
                None => 4095,
            };
            let l2 = match l2_pin.as_mut() {
                Some(pin) => od_esp32::adc::read_averaged_async(&mut adc1, pin)
                    .await
                    .unwrap_or(4095),
                None => 4095,
            };
            (Some(adc1), mv, l1, l2)
        }
        Err(err) => {
            esp_println::println!("ADC1 init failed: {:?}", err);
            (None, 0, 4095, 4095)
        }
    };
    if let Some(charging) = od_esp32::power::read_charge_state(charger_cfg, usb) {
        app::TELEMETRY.update_charging(charging);
    }
    app::TELEMETRY.update_buttons(0, false);
    sample_temperature(tsens.reborrow());
    let temp_half_c = app::TELEMETRY.snapshot().temperature_half_c;
    InitialTelemetry {
        adc1,
        batt_mv,
        temp_half_c,
        usb,
        l1_idle,
        l2_idle,
    }
}
