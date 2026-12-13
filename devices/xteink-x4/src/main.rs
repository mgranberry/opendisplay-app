#![no_std]
#![no_main]

use esp_alloc as _;
use esp_radio::ble::controller::BleConnector;
use trouble_host::prelude::ExternalController;
mod receiver;
use esp_backtrace as _;
use esp_hal::timer::timg::TimerGroup;

esp_bootloader_esp_idf::esp_app_desc!();

#[esp_rtos::main]
async fn main(_spawner: embassy_executor::Spawner) -> ! {
    let peripherals = esp_hal::init(esp_hal::Config::default());
    let timer = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timer.timer0);
    esp_alloc::heap_allocator!(size: 72 * 1024);
    let connector = BleConnector::new(peripherals.BT, Default::default()).unwrap();
    let controller: ExternalController<_, 20> = ExternalController::new(connector);
    receiver::run(controller).await;
    loop {
        core::hint::spin_loop();
    }
}
