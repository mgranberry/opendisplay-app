#![no_std]
#![no_main]

use esp_alloc as _;
mod app;
use esp_backtrace as _;
use esp_hal::timer::timg::TimerGroup;

esp_bootloader_esp_idf::esp_app_desc!();

#[esp_rtos::main]
async fn main(_spawner: embassy_executor::Spawner) -> ! {
    let peripherals = esp_hal::init(esp_hal::Config::default());
    // Hold battery power latch HIGH immediately on boot and park idle SPI/RST pins.
    let _pwr_latch = od_esp32::power::hold_power_latch(peripherals.GPIO13);
    let _sd_cs = od_esp32::power::park_pin_high(peripherals.GPIO12);
    let _epd_rst = od_esp32::power::park_pin_high(peripherals.GPIO5);

    let timer = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timer.timer0);
    esp_alloc::heap_allocator!(size: 128 * 1024);
    match od_esp32::ble::init_ble_controller(peripherals.BT) {
        Ok(controller) => app::run(controller).await,
        Err(err) => esp_println::println!("BLE controller init failed: {:?}", err),
    }
    loop {
        core::hint::spin_loop();
    }
}
