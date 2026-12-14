#![no_std]
#![no_main]

use core::cell::RefCell;
use embassy_embedded_hal::shared_bus::blocking::spi::SpiDevice;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::blocking_mutex::Mutex;
use esp_alloc as _;
mod app;
use esp_backtrace as _;
use esp_hal::clock::CpuClock;
use esp_hal::gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull};
use esp_hal::spi::master::{Config as SpiConfig, Spi};
use esp_hal::spi::Mode as SpiMode;
use esp_hal::time::Rate;
use esp_hal::timer::timg::TimerGroup;
use od_esp32::epd::Ssd1677Sink;
use od_esp32::storage::EspFlashRegion;

const CONFIG_FLASH_OFFSET: u32 = 0x003F_0000;

esp_bootloader_esp_idf::esp_app_desc!();

#[esp_rtos::main]
async fn main(_spawner: embassy_executor::Spawner) -> ! {
    let peripherals = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    // Hold battery power latch HIGH immediately on boot and park microSD CS HIGH.
    let _pwr_latch = od_esp32::power::hold_power_latch(peripherals.GPIO13);
    let _sd_cs = od_esp32::power::park_pin_high(peripherals.GPIO12);

    let timer = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timer.timer0);
    esp_alloc::heap_allocator!(size: 128 * 1024);

    let spi = match Spi::new(
        peripherals.SPI2,
        SpiConfig::default()
            .with_frequency(Rate::from_mhz(20))
            .with_mode(SpiMode::_0),
    ) {
        Ok(spi) => spi
            .with_sck(peripherals.GPIO8)
            .with_mosi(peripherals.GPIO10)
            .with_miso(peripherals.GPIO7),
        Err(err) => {
            esp_println::println!("SPI2 init failed: {:?}", err);
            loop {
                core::hint::spin_loop();
            }
        }
    };
    let spi_bus = Mutex::<NoopRawMutex, _>::new(RefCell::new(spi));
    let epd_cs = Output::new(peripherals.GPIO21, Level::High, OutputConfig::default());
    let epd_spi = SpiDevice::new(&spi_bus, epd_cs);
    let epd_dc = Output::new(peripherals.GPIO4, Level::High, OutputConfig::default());
    let epd_rst = Output::new(peripherals.GPIO5, Level::High, OutputConfig::default());
    let epd_busy = Input::new(
        peripherals.GPIO6,
        InputConfig::default().with_pull(Pull::None),
    );
    let epd_sink = Ssd1677Sink::new(epd_spi, epd_dc, epd_rst, epd_busy);

    let flash_region = match EspFlashRegion::new(peripherals.FLASH, CONFIG_FLASH_OFFSET) {
        Ok(region) => Some(region),
        Err(err) => {
            esp_println::println!("Flash config region init failed: {:?}", err);
            None
        }
    };

    match od_esp32::ble::init_ble_controller(peripherals.BT) {
        Ok(controller) => app::run(controller, epd_sink, flash_region).await,
        Err(err) => esp_println::println!("BLE controller init failed: {:?}", err),
    }
    loop {
        core::hint::spin_loop();
    }
}
