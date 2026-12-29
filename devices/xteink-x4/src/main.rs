#![no_std]
#![no_main]

use esp_alloc as _;
mod app;
mod ota;
mod reset_log;
#[cfg(feature = "sleep-diagnostics")]
mod sleep_diagnostics;
#[cfg(feature = "wifi")]
mod wifi;
use esp_backtrace as _;
use esp_hal::time::Duration as HalDuration;
use esp_hal::timer::timg::{MwdtStage, TimerGroup};
use od_device::config::DevicePowerConfig;
use od_esp32::storage::EspFlashRegion;

#[allow(unused_imports)]
pub(crate) use app::monitor::BUTTON_SLOW_POLL_MS;
use app::monitor::{board_monitor_task, BoardMonitorInputs};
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

    let (dma_rx_buf, dma_tx_buf) = app::board_hw::init_dma_buffers();
    let epd_stage = app::board_hw::init_epd_stage();
    let flash_region = match EspFlashRegion::new(peripherals.FLASH, CONFIG_FLASH_OFFSET) {
        Ok(region) => Some(region),
        Err(err) => {
            esp_println::println!("Flash config region init failed: {:?}", err);
            None
        }
    };
    // Reuse `epd_stage` as boot-only scratch to encode the default X4 config before panel init.
    let boot_cfg = app::boot_config(flash_region, epd_stage, crypto);
    let panel = {
        let power_cfg = DevicePowerConfig::from_blob(boot_cfg.current_config());
        app::TELEMETRY.apply_config(&power_cfg);
        if let Some(cycle) = app::control::load_rtc_deep_sleep_cycle_on_boot() {
            if power_cfg.deep_sleep_time_seconds != 0 {
                app::TELEMETRY.set_rtc_deep_sleep_cycle_seconds(Some(cycle));
            } else {
                app::control::store_rtc_deep_sleep_cycle(None);
            }
        }

        let mut board = app::board_hw::wire_board_hardware(
            boot_cfg.current_config(),
            &power_cfg,
            app::board_hw::x4_gpio_bank!(peripherals),
            peripherals.SPI2,
            peripherals.DMA_CH0,
            dma_rx_buf,
            dma_tx_buf,
        );
        let mut tsens = peripherals.TSENS;
        let initial = app::board_hw::sample_initial_telemetry(
            peripherals.ADC1,
            board.adc1_cfg,
            &mut board.batt_pin,
            &mut board.batt_en,
            board.batt_inverted,
            &mut board.l1_pin,
            &mut board.l2_pin,
            board.usb_sense.as_ref(),
            board.charger_cfg,
            &mut tsens,
        )
        .await;

        log_boot_banner(
            board.display_bus,
            cpu_pd,
            initial.batt_mv,
            initial.temp_half_c,
            initial.usb,
            initial.l1_idle,
            initial.l2_idle,
            board.extra_button_count,
        );
        match board_monitor_task(BoardMonitorInputs {
            adc1: initial.adc1,
            charger_cfg: board.charger_cfg,
            batt_pin: board.batt_pin,
            batt_en: board.batt_en,
            batt_inverted: board.batt_inverted,
            l1_pin: board.l1_pin,
            l2_pin: board.l2_pin,
            usb_sense: board.usb_sense,
            usb_wake_lock: board.usb_wake_lock,
            pwr_btn: board.pwr_btn,
            pwr_latch: board.pwr_latch,
            sd_cs: board.sd_cs,
            epd_sleep_hold_pins: board.epd_sleep_hold_pins,
            epd_sleep_hold_len: board.epd_sleep_hold_len,
            extra_buttons: board.extra_buttons,
            extra_button_count: board.extra_button_count,
            sleep_plan: board.sleep_plan,
            #[cfg(feature = "calibrated-guard")]
            sleep_clock: _sleep_clock,
            deep_sleep,
            tsens,
            wdt,
        }) {
            Ok(token) => spawner.spawn(token),
            Err(err) => esp_println::println!("board_monitor_task spawn failed: {:?}", err),
        }
        (board.panel, power_cfg.tx_power_dbm())
    };
    let (panel, tx_power_dbm) = panel;
    let controller =
        match od_esp32::ble::init_ble_controller_with_tx_power(peripherals.BT, tx_power_dbm) {
            Ok(controller) => controller,
            Err(err) => {
                esp_println::println!("BLE controller init failed: {:?}, rebooting", err);
                od_esp32::power::reboot();
            }
        };
    app::run(
        spawner,
        controller,
        #[cfg(feature = "wifi")]
        peripherals.WIFI,
        panel.epd_spi,
        panel.epd_spi2,
        panel.epd_dc,
        panel.epd_rst,
        panel.epd_busy,
        panel.power_gate,
        epd_stage,
        boot_cfg,
    )
    .await;
    core::future::pending::<!>().await;
}

#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn log_boot_banner(
    display_bus: od_device::config::ResolvedDisplayBus,
    cpu_pd: bool,
    batt_mv: u16,
    temp_half_c: i16,
    usb: bool,
    l1_idle: u16,
    l2_idle: u16,
    extra_button_count: usize,
) {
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
        display_bus.speed_hz,
        esp_alloc::HEAP.free(),
        batt_mv,
        temp_half_c,
        usb,
        l1_idle,
        l2_idle,
        extra_button_count
    );
}
