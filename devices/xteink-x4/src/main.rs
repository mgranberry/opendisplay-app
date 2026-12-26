#![no_std]
#![no_main]

use embassy_embedded_hal::shared_bus::asynch::spi::SpiDevice;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::mutex::Mutex;
use esp_alloc as _;
mod app;
mod ota;
mod reset_log;
#[cfg(feature = "sleep-diagnostics")]
mod sleep_diagnostics;
#[cfg(feature = "wifi")]
mod wifi;
use esp_backtrace as _;
use esp_hal::analog::adc::{Adc, AdcConfig};
use esp_hal::gpio::{AnyPin, Input, InputConfig, Level, Output, OutputConfig, Pin, Pull};
use esp_hal::spi::master::{Config as SpiConfig, Spi};
use esp_hal::spi::Mode as SpiMode;
use esp_hal::time::{Duration as HalDuration, Rate};
use esp_hal::timer::timg::{MwdtStage, TimerGroup};
use esp_hal::{dma_rx_buffer, dma_tx_buffer};
use od_device::config::{
    DevicePowerConfig, PinReservationSet, ResolvedDisplayBus, MAX_DIGITAL_INPUTS,
};
use od_device::epd::WRITE_STAGE_LEN;
use od_device::power::{SleepPinPlan, SleepPinPlanConfigExt};
use od_esp32::power::{to_esp_pull, ESP32C3_MAX_PIN};
use od_esp32::storage::EspFlashRegion;
use static_cell::StaticCell;

#[allow(unused_imports)]
pub(crate) use app::monitor::BUTTON_SLOW_POLL_MS;
use app::monitor::{
    board_monitor_task, sample_temperature, BoardMonitorInputs, ExtraDigitalButton,
};
#[allow(unused_imports)]
pub use app::monitor::{enqueue_wake_hook, notify_wake_opportunity};

const CONFIG_FLASH_OFFSET: u32 = 0x003F_0000;

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    let bt = esp_backtrace::Backtrace::capture();
    let mut pcs = [0usize; reset_log::BT_SLOTS];
    for (dst, frame) in pcs.iter_mut().zip(bt.frames().iter()) {
        *dst = frame.program_counter();
    }
    reset_log::panic(&pcs);
    esp_println::println!("\n====================== PANIC ======================");
    esp_println::println!("{}", info);
    for frame in bt.frames() {
        esp_println::println!("  0x{:08x}", frame.program_counter());
    }
    esp_println::println!("Rebooting after panic...");
    esp_hal::system::software_reset()
}

esp_bootloader_esp_idf::esp_app_desc!();

// Xteink X4 has no external 32.768 kHz crystal (GPIO1 is wired to the L1 button
// resistor ladder), so skip XTAL32K probing and use 40 MHz main XTAL for BLE LP clock.
const BOARD_CLOCKS: od_device::power::BoardClocks = od_device::power::BoardClocks {
    lfclk: od_device::power::LowFreqClockDiscovery::InternalRcOnly {
        accuracy_ppm: od_device::power::DEFAULT_RC_ACCURACY_PPM,
    },
    hf_xtal_ble_lp_fallback: true,
};

#[esp_rtos::main]
async fn main(spawner: embassy_executor::Spawner) -> ! {
    let (peripherals, _sleep_clock, _retained_rc_period) =
        od_esp32::power::init_low_power_with_clocks(BOARD_CLOCKS);
    // Hold X4 battery power latch (GPIO13) and SD CS (GPIO12) HIGH immediately via PAC
    // so battery-powered X4 units stay latched during flash boot without prematurely
    // consuming GPIO12/13 from the dynamic pin pool for non-X4 FlexTLV configs.
    od_esp32::power::set_pin_pad_hold(13, false);
    od_esp32::power::drive_pin_level(13, true);
    od_esp32::power::set_pin_pad_hold(12, false);
    od_esp32::power::drive_pin_level(12, true);
    reset_log::report_and_arm();

    let mut timer = TimerGroup::new(peripherals.TIMG0);
    timer.wdt.set_timeout(
        MwdtStage::Stage0,
        HalDuration::from_secs(app::monitor::WDT_TIMEOUT_SECS),
    );
    timer.wdt.enable();
    let crypto = od_esp32::crypto::init(peripherals.AES, peripherals.SHA);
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
    let boot_cfg = app::boot_config(flash_region, epd_stage, crypto);
    let power_cfg = DevicePowerConfig::from_blob(boot_cfg.current_config());
    app::TELEMETRY.apply_config(&power_cfg);

    let display_bus = ResolvedDisplayBus::from_blob_or_default(
        boot_cfg.current_config(),
        app::board_hw::ESP32C3_HW_RESERVED_PINS,
        ESP32C3_MAX_PIN,
        app::default_display_bus(app::board_hw::DEFAULT_SPI_SPEED_HZ),
    );
    let spi_speed_hz = display_bus.speed_hz;

    let mut reserved_pins = PinReservationSet::<22>::new();
    reserved_pins.reserve_all(app::board_hw::ESP32C3_HW_RESERVED_PINS);
    let (bus_pins, bus_pin_len) = display_bus.used_pins();
    reserved_pins.reserve_all(&bus_pins[..bus_pin_len]);

    let (rail_cfg, charger_cfg, pwr_latch_pin_num, pwr_btn_pin_num) =
        app::board_hw::resolve_power_and_latch(&power_cfg, &mut reserved_pins);

    let mut gpio0 = Some(peripherals.GPIO0);
    let mut gpio1 = Some(peripherals.GPIO1);
    let mut gpio2 = Some(peripherals.GPIO2);
    let mut gpio3 = Some(peripherals.GPIO3);
    let mut gpio4 = Some(peripherals.GPIO4);
    let mut adc1_cfg = AdcConfig::new();
    let app::board_hw::ResolvedBattAdc {
        mut batt_pin,
        batt_en_pin_num,
        batt_inverted,
        mut l1_pin,
        mut l2_pin,
    } = app::board_hw::resolve_batt_adc(
        &power_cfg,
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
    pin_pool[5] = Some(peripherals.GPIO5.degrade());
    pin_pool[6] = Some(peripherals.GPIO6.degrade());
    pin_pool[7] = Some(peripherals.GPIO7.degrade());
    pin_pool[8] = Some(peripherals.GPIO8.degrade());
    pin_pool[9] = Some(peripherals.GPIO9.degrade());
    pin_pool[10] = Some(peripherals.GPIO10.degrade());
    pin_pool[11] = Some(peripherals.GPIO11.degrade());
    pin_pool[12] = Some(peripherals.GPIO12.degrade());
    pin_pool[13] = Some(peripherals.GPIO13.degrade());
    pin_pool[14] = Some(peripherals.GPIO14.degrade());
    pin_pool[15] = Some(peripherals.GPIO15.degrade());
    pin_pool[16] = Some(peripherals.GPIO16.degrade());
    pin_pool[17] = Some(peripherals.GPIO17.degrade());
    pin_pool[20] = Some(peripherals.GPIO20.degrade());
    pin_pool[21] = Some(peripherals.GPIO21.degrade());

    let pwr_latch = pwr_latch_pin_num
        .and_then(|p| pin_pool[p as usize].take())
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
    let mut usb_wake_lock = od_esp32::power::UsbWakeLock::new();
    usb_wake_lock.sync(usb_sense.as_ref().is_some_and(Input::is_high));
    let pwr_btn = pwr_btn_pin_num
        .and_then(|p| pin_pool[p as usize].take())
        .map(|p| Input::new(p, InputConfig::default().with_pull(Pull::Up)));
    let mut batt_en = batt_en_pin_num
        .and_then(|p| pin_pool[p as usize].take())
        .map(|p| {
            let idle = if batt_inverted {
                Level::High
            } else {
                Level::Low
            };
            Output::new(p, idle, OutputConfig::default())
        });

    let sck_pin = pin_pool[display_bus.sck as usize].take().unwrap();
    let mosi_pin = pin_pool[display_bus.mosi as usize].take().unwrap();
    let miso_pin = display_bus.miso.and_then(|p| pin_pool[p as usize].take());
    let spi_base = match Spi::new(
        peripherals.SPI2,
        SpiConfig::default()
            .with_frequency(Rate::from_hz(spi_speed_hz))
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
            .with_dma(peripherals.DMA_CH0)
            .with_buffers(dma_rx_buf, dma_tx_buf)
            .into_async()
    } else {
        spi_base
            .with_dma(peripherals.DMA_CH0)
            .with_buffers(dma_rx_buf, dma_tx_buf)
            .into_async()
    };
    static SPI_BUS: StaticCell<
        Mutex<NoopRawMutex, esp_hal::spi::master::SpiDma<'static, esp_hal::Async>>,
    > = StaticCell::new();
    let spi_bus = SPI_BUS.init(Mutex::<NoopRawMutex, _>::new(spi));

    let has_rail = rail_cfg.is_some();
    let epd_cs = app::board_hw::park_epd_cs_or_rst(
        pin_pool[display_bus.cs as usize].take().unwrap(),
        has_rail,
    );
    let epd_spi = SpiDevice::new(spi_bus, epd_cs);
    let epd_spi2 = display_bus
        .cs2
        .and_then(|p| pin_pool[p as usize].take())
        .map(|p| app::board_hw::park_epd_cs_or_rst(p, has_rail))
        .map(|cs2| SpiDevice::new(spi_bus, cs2));
    let epd_dc = od_esp32::power::park_pin_low(pin_pool[display_bus.dc as usize].take().unwrap());
    let epd_rst = app::board_hw::park_epd_cs_or_rst(
        pin_pool[display_bus.rst as usize].take().unwrap(),
        has_rail,
    );
    let epd_busy =
        app::board_hw::init_busy_input(pin_pool[display_bus.busy as usize].take().unwrap());
    let power_gate = od_esp32::power::EspPanelPowerGate::new(
        rail_cfg,
        display_bus.cs,
        display_bus.sck,
        display_bus.mosi,
        display_bus.busy,
        false,
    )
    .with_cs2(display_bus.cs2)
    .with_miso(display_bus.miso);

    let (resolved_inputs, resolved_input_count) =
        power_cfg.resolve_digital_inputs(reserved_pins.as_slice(), ESP32C3_MAX_PIN);
    let mut extra_buttons: [Option<ExtraDigitalButton>; MAX_DIGITAL_INPUTS] =
        [const { None }; MAX_DIGITAL_INPUTS];
    let mut extra_button_count = 0usize;
    for input in resolved_inputs[..resolved_input_count].iter().flatten() {
        if let Some(pin) = pin_pool[input.pin as usize].take() {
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
    }

    let mut epd_sleep_hold_pins = [0xFFu8; 4];
    epd_sleep_hold_pins[0] = display_bus.dc;
    epd_sleep_hold_pins[1] = display_bus.rst;
    epd_sleep_hold_pins[2] = display_bus.cs;
    let mut epd_sleep_hold_len = 3usize;
    if let Some(cs2) = display_bus.cs2 {
        epd_sleep_hold_pins[epd_sleep_hold_len] = cs2;
        epd_sleep_hold_len += 1;
    }

    let sleep_plan =
        SleepPinPlan::from_config(&power_cfg, reserved_pins.as_slice(), ESP32C3_MAX_PIN, false);
    od_esp32::power::release_sleep_hold_pins(
        &sleep_plan.sleep_holds[..sleep_plan.sleep_hold_count],
    );
    let initial_usb = usb_sense.as_ref().is_some_and(Input::is_high);
    let (adc1_opt, initial_batt_mv, l1_idle, l2_idle) = match Adc::new(peripherals.ADC1, adc1_cfg) {
        Ok(adc1) => {
            let mut adc1 = adc1.into_async();
            let mv = if let Some(pin) = batt_pin.as_mut() {
                let adc_mv = pin
                    .read_mv(&mut adc1, batt_en.as_mut(), batt_inverted)
                    .await
                    .unwrap_or(0);
                app::TELEMETRY.update_power_from_adc_mv(adc_mv, initial_usb)
            } else {
                app::TELEMETRY.update_usb_powered(initial_usb);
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
    if let Some(charging) = od_esp32::power::read_charge_state(charger_cfg, initial_usb) {
        app::TELEMETRY.update_charging(charging);
    }
    app::TELEMETRY.update_buttons(0, false);
    let mut tsens = peripherals.TSENS;
    sample_temperature(tsens.reborrow());
    let initial_temp_half_c = app::TELEMETRY.snapshot().temperature_half_c;

    let controller = match od_esp32::ble::init_ble_controller_with_tx_power(
        peripherals.BT,
        power_cfg.tx_power_dbm(),
    ) {
        Ok(controller) => controller,
        Err(err) => {
            esp_println::println!("BLE controller init failed: {:?}, rebooting", err);
            od_esp32::power::reboot();
        }
    };
    esp_println::println!(
        "OD-X4 boot ok cfg_pins={} sck={} mosi={} miso={:?} cs={} cs2={:?} dc={} rst={} busy={} cpu_pd={} modem_sleep=true spi_hz={} heap_free={} batt={}mV temp_half_c={} usb={} l1={} l2={} extra_btns={}",
        display_bus.from_config,
        display_bus.sck,
        display_bus.mosi,
        display_bus.miso,
        display_bus.cs,
        display_bus.cs2,
        display_bus.dc,
        display_bus.rst,
        display_bus.busy,
        cpu_pd,
        spi_speed_hz,
        esp_alloc::HEAP.free(),
        initial_batt_mv,
        initial_temp_half_c,
        initial_usb,
        l1_idle,
        l2_idle,
        extra_button_count
    );
    match board_monitor_task(BoardMonitorInputs {
        adc1: adc1_opt,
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
        #[cfg(feature = "calibrated-guard")]
        sleep_clock: _sleep_clock,
        deep_sleep,
        tsens,
        wdt,
    }) {
        Ok(token) => spawner.spawn(token),
        Err(err) => esp_println::println!("board_monitor_task spawn failed: {:?}", err),
    }
    app::run(
        spawner,
        controller,
        #[cfg(feature = "wifi")]
        peripherals.WIFI,
        epd_spi,
        epd_spi2,
        epd_dc,
        epd_rst,
        epd_busy,
        power_gate,
        epd_stage,
        boot_cfg,
    )
    .await;
    core::future::pending::<!>().await;
}
