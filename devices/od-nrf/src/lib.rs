//! Shared Nordic nRF52 platform primitives (power, UF2/MBR boot, NVMC storage,
//! SAADC battery, MPSL temperature, and SoftDevice Controller BLE setup).

#![no_std]

pub mod boot {
    /// Nordic MBR `SD_MBR_COMMAND_IRQ_FORWARD_ADDRESS_SET` command ID.
    const SD_MBR_COMMAND_IRQ_FORWARD_ADDRESS_SET: u32 = 5;

    #[repr(C)]
    struct SdMbrCommandIrqForward {
        command: u32,
        base_addr: u32,
    }

    /// Forward Nordic MBR interrupts to `app_base` and update `SCB->VTOR`.
    ///
    /// When booting behind the Seeed/Adafruit nRF52840 UF2 bootloader with SoftDevice
    /// S140 present (`app_base = 0x0002_7000`), the MBR at `0x0000_0000` intercepts
    /// interrupts until told to forward them to the application vector table. Must be
    /// called before enabling `nrf-mpsl` or `embassy-nrf` interrupts.
    ///
    /// No-op when `app_base == 0`.
    pub fn init_adafruit_mbr_vtor(app_base: u32) {
        if app_base == 0 {
            return;
        }
        let mut cmd = SdMbrCommandIrqForward {
            command: SD_MBR_COMMAND_IRQ_FORWARD_ADDRESS_SET,
            base_addr: app_base,
        };
        // SAFETY: `cmd` is a valid `sd_mbr_command_t` layout for SVC #0x18 (SD_MBR_COMMAND)
        // when running under the Nordic MBR on Cortex-M4F, and we set `SCB->VTOR` to the
        // linked application vector table base before any peripheral interrupts are unmasked.
        unsafe {
            core::arch::asm!(
                "svc #0x18",
                inout("r0") (&mut cmd as *mut SdMbrCommandIrqForward) => _,
                options(nostack),
            );
            let scb = &*cortex_m::peripheral::SCB::PTR;
            scb.vtor.write(app_base);
        }
    }
}

pub mod power {
    use embassy_nrf::config::{Config, DcdcConfig};
    use embassy_nrf::gpio::{Level, Output, OutputDrive, Pin};
    use embassy_nrf::interrupt::Priority;
    use embassy_nrf::Peri;

    /// Build a low-power `embassy_nrf::Config` with DC/DC buck regulators enabled
    /// and interrupt priorities placed below `nrf-mpsl` high-priority radio IRQs.
    pub fn init_low_power_config() -> Config {
        let mut cfg = Config::default();
        cfg.dcdc = DcdcConfig {
            reg0: true,
            reg0_voltage: None,
            reg1: true,
        };
        cfg.time_interrupt_priority = Priority::P3;
        cfg.gpiote_interrupt_priority = Priority::P3;
        cfg
    }

    /// Park an output pin driven HIGH (e.g., EPD `CS` / `RST`).
    pub fn park_pin_high<'d, P: Pin>(pin: Peri<'d, P>) -> Output<'d> {
        Output::new(pin, Level::High, OutputDrive::Standard)
    }

    /// Park an output pin driven LOW (e.g., EPD `DC` or active-high power enable).
    pub fn park_pin_low<'d, P: Pin>(pin: Peri<'d, P>) -> Output<'d> {
        Output::new(pin, Level::Low, OutputDrive::Standard)
    }

    /// Returns `true` when USB VBUS is detected on nRF52840 (`POWER.USBREGSTATUS`).
    pub fn usb_vbus_present() -> bool {
        embassy_nrf::pac::POWER.usbregstatus().read().vbusdetect()
    }

    /// Enter nRF52840 System OFF deep sleep (~0.3–1 µA). Does not return.
    pub fn enter_system_off() -> ! {
        embassy_nrf::power::set_system_off();
        loop {
            cortex_m::asm::wfe();
        }
    }

    /// Trigger a clean Cortex-M software system reset (`SCB->AIRCR.SYSRESETREQ`).
    pub fn reboot() -> ! {
        cortex_m::peripheral::SCB::sys_reset()
    }
}

pub mod storage {
    use embassy_nrf::nvmc::Nvmc;
    use embedded_storage::nor_flash::{NorFlash, ReadNorFlash};
    use od_device::storage::{NorFlashRegion, SECTOR_SIZE, STORE_SECTORS};

    /// `od_device::storage::NorFlashRegion` backed by nRF52840 internal `Nvmc`.
    ///
    /// Handles 4-byte alignment required by nRF52840 NVMC via read-modify-write
    /// for unaligned/sub-word writes (such as 1-byte `BootLog` entries).
    pub struct NrfFlashRegion<'d> {
        nvmc: Nvmc<'d>,
        base_offset: u32,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum NrfFlashError {
        OutOfBounds,
        Nvmc,
    }

    impl<'d> NrfFlashRegion<'d> {
        const REGION_LEN: u32 = (SECTOR_SIZE as u32) * STORE_SECTORS;

        /// Create a 3-sector (`12 KiB`) flash region starting at `base_offset`.
        /// An adjacent 4 KiB bond sector is reserved at `base_offset + 12 KiB`.
        /// `base_offset` must be 4 KiB sector-aligned and leave `16 KiB` below the bootloader.
        pub fn new(nvmc: Nvmc<'d>, base_offset: u32) -> Result<Self, NrfFlashError> {
            if base_offset % (SECTOR_SIZE as u32) != 0 {
                return Err(NrfFlashError::OutOfBounds);
            }
            Ok(Self { nvmc, base_offset })
        }

        fn bond_addr(&self) -> Result<u32, NrfFlashError> {
            self.base_offset
                .checked_add(Self::REGION_LEN)
                .ok_or(NrfFlashError::OutOfBounds)
        }

        /// Read the persisted BLE bond record from the reserved 4 KiB bond sector.
        pub fn read_bond(&mut self, buf: &mut [u8]) -> Result<(), NrfFlashError> {
            if buf.len() > SECTOR_SIZE {
                return Err(NrfFlashError::OutOfBounds);
            }
            let addr = self.bond_addr()?;
            self.nvmc.read(addr, buf).map_err(|_| NrfFlashError::Nvmc)
        }

        /// Erase and write the BLE bond record in the reserved 4 KiB bond sector.
        pub fn write_bond(&mut self, data: &[u8]) -> Result<(), NrfFlashError> {
            if data.len() > SECTOR_SIZE || data.len() % 4 != 0 {
                return Err(NrfFlashError::OutOfBounds);
            }
            let addr = self.bond_addr()?;
            let end = addr
                .checked_add(SECTOR_SIZE as u32)
                .ok_or(NrfFlashError::OutOfBounds)?;
            self.nvmc
                .erase(addr, end)
                .map_err(|_| NrfFlashError::Nvmc)?;
            self.nvmc.write(addr, data).map_err(|_| NrfFlashError::Nvmc)
        }

        fn checked_addr(&self, offset: u32, len: usize) -> Result<u32, NrfFlashError> {
            let len_u32 = u32::try_from(len).map_err(|_| NrfFlashError::OutOfBounds)?;
            let end = offset
                .checked_add(len_u32)
                .ok_or(NrfFlashError::OutOfBounds)?;
            if end > Self::REGION_LEN {
                return Err(NrfFlashError::OutOfBounds);
            }
            self.base_offset
                .checked_add(offset)
                .ok_or(NrfFlashError::OutOfBounds)
        }
    }

    impl NorFlashRegion for NrfFlashRegion<'_> {
        type Error = NrfFlashError;

        fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
            if buf.is_empty() {
                return Ok(());
            }
            let addr = self.checked_addr(offset, buf.len())?;
            self.nvmc.read(addr, buf).map_err(|_| NrfFlashError::Nvmc)
        }

        fn write(&mut self, offset: u32, data: &[u8]) -> Result<(), Self::Error> {
            if data.is_empty() {
                return Ok(());
            }
            let addr = self.checked_addr(offset, data.len())?;
            let aligned_start = addr & !3;
            let aligned_end = (addr + data.len() as u32 + 3) & !3;
            let mut pos = aligned_start;
            while pos < aligned_end {
                let mut word = [0xFFu8; 4];
                self.nvmc
                    .read(pos, &mut word)
                    .map_err(|_| NrfFlashError::Nvmc)?;
                for i in 0..4u32 {
                    let byte_addr = pos + i;
                    if byte_addr >= addr && byte_addr < addr + data.len() as u32 {
                        word[i as usize] = data[(byte_addr - addr) as usize];
                    }
                }
                self.nvmc
                    .write(pos, &word)
                    .map_err(|_| NrfFlashError::Nvmc)?;
                pos += 4;
            }
            Ok(())
        }

        fn erase_sector(&mut self, sector_index: u32) -> Result<(), Self::Error> {
            if sector_index >= STORE_SECTORS {
                return Err(NrfFlashError::OutOfBounds);
            }
            let start = self
                .base_offset
                .checked_add(sector_index * (SECTOR_SIZE as u32))
                .ok_or(NrfFlashError::OutOfBounds)?;
            let end = start
                .checked_add(SECTOR_SIZE as u32)
                .ok_or(NrfFlashError::OutOfBounds)?;
            self.nvmc.erase(start, end).map_err(|_| NrfFlashError::Nvmc)
        }
    }
}

pub mod adc {
    use embassy_nrf::gpio::{Level, Output};
    use embassy_nrf::saadc::Saadc;
    use embassy_time::{Duration, Timer};

    /// Number of SAADC samples averaged per battery reading.
    pub const SAADC_AVG_SAMPLES: usize = 8;

    /// Convert a 12-bit SAADC sample (0..=4095) with `GAIN1_6` + internal `0.6 V`
    /// reference (`3.6 V` full-scale) into millivolts at the ADC pin.
    pub const fn raw_12bit_gain1_6_to_mv(raw: i16) -> u16 {
        if raw <= 0 {
            return 0;
        }
        ((raw as u32) * 3600 / 4096) as u16
    }

    /// Sample a 1-channel SAADC `SAADC_AVG_SAMPLES` times and return averaged pin mV.
    pub async fn read_pin_mv(saadc: &mut Saadc<'_, 1>) -> u16 {
        let mut sum: i32 = 0;
        let mut buf = [0i16; 1];
        for _ in 0..SAADC_AVG_SAMPLES {
            saadc.sample(&mut buf).await;
            sum = sum.saturating_add(i32::from(buf[0].max(0)));
        }
        raw_12bit_gain1_6_to_mv((sum / SAADC_AVG_SAMPLES as i32) as i16)
    }

    /// Enable a switched battery divider (`battery_sense_enable_pin`), wait 2 ms for
    /// settling, sample SAADC, and disable the divider again to avoid quiescent bleed.
    pub async fn read_pin_mv_with_enable(
        saadc: &mut Saadc<'_, 1>,
        enable_pin: &mut Output<'_>,
        enable_inverted: bool,
    ) -> u16 {
        let (on, off) = if enable_inverted {
            (Level::Low, Level::High)
        } else {
            (Level::High, Level::Low)
        };
        enable_pin.set_level(on);
        Timer::after(Duration::from_millis(2)).await;
        let mv = read_pin_mv(saadc).await;
        enable_pin.set_level(off);
        mv
    }
}

pub mod temp {
    use nrf_mpsl::MultiprotocolServiceLayer;

    /// Read die temperature via MPSL (`0.25 °C` raw units) and return `0.5 °C` units
    /// (`temperature_half_c` for OpenDisplay MSD).
    pub fn read_half_c(mpsl: &MultiprotocolServiceLayer<'_>) -> i16 {
        let quarter_c = mpsl.get_temperature().raw();
        (quarter_c / 2).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
    }
}

pub mod ble {
    use embassy_nrf::mode::Async;
    use embassy_nrf::rng::Rng;
    use nrf_mpsl::MultiprotocolServiceLayer;
    use nrf_sdc::{self as sdc, SoftdeviceController};
    use od_device_ble::{DefaultPacketPool, PacketPool};

    /// Recommended static SDC memory pool size for 1 peripheral connection with
    /// DLE 251 B + 2M PHY + 3 TX/RX buffers.
    pub const SDC_MEM_SIZE: usize = 8192;

    /// Build a peripheral `SoftdeviceController` with 2M PHY, DLE, and PHY update support.
    pub fn build_peripheral_controller<'d, const N: usize>(
        sdc_p: sdc::Peripherals<'d>,
        rng: &'d mut Rng<'d, Async>,
        mpsl: &'d MultiprotocolServiceLayer<'d>,
        mem: &'d mut sdc::Mem<N>,
    ) -> Result<SoftdeviceController<'d>, sdc::Error> {
        sdc::Builder::new()?
            .support_adv()
            .support_peripheral()
            .support_dle_peripheral()
            .support_le_2m_phy()
            .support_phy_update_peripheral()
            .peripheral_count(1)?
            .buffer_cfg(
                DefaultPacketPool::MTU as u16,
                DefaultPacketPool::MTU as u16,
                3,
                3,
            )?
            .build(sdc_p, rng, mpsl, mem)
    }
}
