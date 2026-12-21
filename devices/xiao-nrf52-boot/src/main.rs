#![no_std]
#![no_main]

use core::cell::RefCell;
use core::panic::PanicInfo;

use cortex_m_rt::{entry, exception};
use embassy_boot_nrf::{BootLoader, BootLoaderConfig};
use embassy_nrf::nvmc::Nvmc;
use embassy_nrf::peripherals::QSPI;
use embassy_nrf::qspi::{
    AddressMode, Config as QspiConfig, DeepPowerDownConfig, Frequency, Qspi, ReadOpcode, SpiMode,
    WriteOpcode, WritePageSize,
};
use embassy_nrf::{bind_interrupts, qspi};
use embassy_sync::blocking_mutex::Mutex;

bind_interrupts!(struct Irqs {
    QSPI => qspi::InterruptHandler<QSPI>;
});

#[entry]
fn main() -> ! {
    let p = embassy_nrf::init(Default::default());
    let nvmc = Mutex::new(RefCell::new(Nvmc::new(p.NVMC)));

    let mut qspi_cfg = QspiConfig::default();
    qspi_cfg.read_opcode = ReadOpcode::Fastread;
    qspi_cfg.write_opcode = WriteOpcode::Pp;
    qspi_cfg.write_page_size = WritePageSize::_256bytes;
    qspi_cfg.frequency = Frequency::M16;
    qspi_cfg.spi_mode = SpiMode::Mode0;
    qspi_cfg.address_mode = AddressMode::_24bit;
    qspi_cfg.capacity = 2 * 1024 * 1024;
    qspi_cfg.deep_power_down = Some(DeepPowerDownConfig {
        enter_time: 1,
        exit_time: 2,
    });

    // Seeed XIAO nRF52840 Plus onboard P25Q16H QSPI NOR pins.
    let mut ext_flash = Qspi::new(
        p.QSPI, Irqs, p.P0_21, p.P0_25, p.P0_20, p.P0_24, p.P0_22, p.P0_23, qspi_cfg,
    );
    // Wake P25Q16H out of Deep Power-Down (0xAB) left by a previous boot or app drop.
    let _ = ext_flash.blocking_custom_instruction(0xAB, &[], &mut []);
    cortex_m::asm::delay(3200); // >30 us tRES1 at 64 MHz
    let dfu = Mutex::new(RefCell::new(ext_flash));

    let config = BootLoaderConfig::from_linkerfile_blocking(&nvmc, &dfu, &nvmc);
    let active_offset = config.active.offset();
    let bl = BootLoader::<4096>::prepare(config);

    // Explicitly drop QSPI before jumping to the application so the peripheral
    // is stopped and P25Q16H is left in Deep Power-Down.
    drop(dfu);

    unsafe { bl.load(active_offset) }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    cortex_m::peripheral::SCB::sys_reset()
}

#[exception]
unsafe fn HardFault(_ef: &cortex_m_rt::ExceptionFrame) -> ! {
    cortex_m::peripheral::SCB::sys_reset()
}
