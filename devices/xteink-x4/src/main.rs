#![no_std]
#![no_main]

use embassy_embedded_hal::shared_bus::asynch::spi::SpiDevice;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_time::{Duration, Timer};
use esp_alloc as _;
mod app;
use esp_backtrace as _;
use esp_hal::analog::adc::{Adc, AdcCalCurve, AdcConfig, AdcPin, Attenuation};
use esp_hal::clock::CpuClock;
use esp_hal::gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull};
use esp_hal::peripherals::{ADC1, GPIO0};
use esp_hal::spi::master::{Config as SpiConfig, Spi};
use esp_hal::spi::Mode as SpiMode;
use esp_hal::time::Rate;
use esp_hal::timer::timg::TimerGroup;
use esp_hal::{dma_rx_buffer, dma_tx_buffer, Blocking};
use od_device::epd::{Ssd1677Sink, WRITE_STAGE_LEN};
use od_esp32::storage::EspFlashRegion;
use static_cell::StaticCell;

const CONFIG_FLASH_OFFSET: u32 = 0x003F_0000;
const POWER_SAMPLE_INTERVAL: Duration = Duration::from_secs(5);

#[embassy_executor::task]
async fn power_monitor_task(
    mut adc1: Adc<'static, ADC1<'static>, Blocking>,
    mut batt_pin: AdcPin<GPIO0<'static>, ADC1<'static>, AdcCalCurve<ADC1<'static>>>,
    usb_sense: Input<'static>,
) {
    loop {
        Timer::after(POWER_SAMPLE_INTERVAL).await;
        let batt_mv = od_esp32::adc::read_averaged(&mut adc1, &mut batt_pin)
            .map(app::scale_battery_mv)
            .unwrap_or(0);
        let usb_powered = usb_sense.is_high();
        app::update_power_telemetry(batt_mv, usb_powered);
    }
}

esp_bootloader_esp_idf::esp_app_desc!();

#[esp_rtos::main]
async fn main(spawner: embassy_executor::Spawner) -> ! {
    let peripherals = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    // Hold battery power latch HIGH immediately on boot and park microSD CS HIGH.
    let _pwr_latch = od_esp32::power::hold_power_latch(peripherals.GPIO13);
    let _sd_cs = od_esp32::power::park_pin_high(peripherals.GPIO12);

    let timer = TimerGroup::new(peripherals.TIMG0);
    esp_rtos::start(timer.timer0);
    // BoundedZlibInflater is allocation-free (~1.9 KiB); 64 KiB heap covers esp-radio (~35 KiB) with generous stack headroom.
    esp_alloc::heap_allocator!(size: 64 * 1024);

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

    let spi = match Spi::new(
        peripherals.SPI2,
        SpiConfig::default()
            .with_frequency(Rate::from_mhz(20))
            .with_mode(SpiMode::_0),
    ) {
        Ok(spi) => spi
            .with_sck(peripherals.GPIO8)
            .with_mosi(peripherals.GPIO10)
            .with_miso(peripherals.GPIO7)
            .with_dma(peripherals.DMA_CH0)
            .with_buffers(dma_rx_buf, dma_tx_buf)
            .into_async(),
        Err(err) => {
            esp_println::println!("SPI2 init failed: {:?}", err);
            loop {
                core::hint::spin_loop();
            }
        }
    };
    let spi_bus = Mutex::<NoopRawMutex, _>::new(spi);
    let epd_cs = Output::new(peripherals.GPIO21, Level::High, OutputConfig::default());
    let epd_spi = SpiDevice::new(&spi_bus, epd_cs);
    let epd_dc = Output::new(peripherals.GPIO4, Level::High, OutputConfig::default());
    let epd_rst = Output::new(peripherals.GPIO5, Level::High, OutputConfig::default());
    let epd_busy = Input::new(
        peripherals.GPIO6,
        InputConfig::default().with_pull(Pull::None),
    );
    static EPD_STAGE: StaticCell<[u8; WRITE_STAGE_LEN]> = StaticCell::new();
    let epd_stage = EPD_STAGE.init([0u8; WRITE_STAGE_LEN]);
    let epd_sink = Ssd1677Sink::new(epd_spi, epd_dc, epd_rst, epd_busy, epd_stage);

    let flash_region = match EspFlashRegion::new(peripherals.FLASH, CONFIG_FLASH_OFFSET) {
        Ok(region) => Some(region),
        Err(err) => {
            esp_println::println!("Flash config region init failed: {:?}", err);
            None
        }
    };

    let usb_sense = Input::new(
        peripherals.GPIO20,
        InputConfig::default().with_pull(Pull::None),
    );
    let mut adc1_cfg = AdcConfig::new();
    let batt_pin = adc1_cfg
        .enable_pin_with_cal::<_, AdcCalCurve<ADC1<'static>>>(
            peripherals.GPIO0,
            Attenuation::_11dB,
        );
    let (mut adc1_opt, mut batt_pin, initial_batt_mv) =
        match (Adc::new(peripherals.ADC1, adc1_cfg), batt_pin) {
            (Ok(mut adc1), Ok(mut pin)) => {
                let mv = od_esp32::adc::read_averaged(&mut adc1, &mut pin)
                    .map(app::scale_battery_mv)
                    .unwrap_or(0);
                (Some(adc1), Some(pin), mv)
            }
            (Err(err), _) => {
                esp_println::println!("ADC1 init failed: {:?}", err);
                (None, None, 0)
            }
            (_, Err(err)) => {
                esp_println::println!("ADC1 calibration init failed: {:?}", err);
                (None, None, 0)
            }
        };
    let initial_usb = usb_sense.is_high();
    app::update_power_telemetry(initial_batt_mv, initial_usb);

    match od_esp32::ble::init_ble_controller(peripherals.BT) {
        Ok(controller) => {
            esp_println::println!(
                "OD-X4 boot ok heap_free={} batt={}mV usb={}",
                esp_alloc::HEAP.free(),
                initial_batt_mv,
                initial_usb
            );
            if let (Some(adc1), Some(pin)) = (adc1_opt.take(), batt_pin.take()) {
                match power_monitor_task(adc1, pin, usb_sense) {
                    Ok(token) => spawner.spawn(token),
                    Err(err) => {
                        esp_println::println!("power_monitor_task spawn failed: {:?}", err)
                    }
                }
            }
            app::run(controller, epd_sink, flash_region).await;
        }
        Err(err) => esp_println::println!("BLE controller init failed: {:?}", err),
    }
    loop {
        core::hint::spin_loop();
    }
}
