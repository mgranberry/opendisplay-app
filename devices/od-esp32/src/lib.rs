#![no_std]

//! Shared ESP32 platform layer for OpenDisplay devices (`od-esp32`).

pub mod power {
    use esp_hal::gpio::{Level, Output, OutputConfig, OutputPin};

    /// Drive and hold a MOSFET power-latch pin HIGH immediately at boot
    /// (`OD_DEVICE_FLAG_PWR_LATCH` on `pwr_pin_2`).
    pub fn hold_power_latch<'d>(pin: impl OutputPin + 'd) -> Output<'d> {
        Output::new(pin, Level::High, OutputConfig::default())
    }

    /// Configure a `SystemConfig.sleep_hold_pins` output HIGH while awake.
    pub fn park_pin_high<'d>(pin: impl OutputPin + 'd) -> Output<'d> {
        Output::new(pin, Level::High, OutputConfig::default())
    }

    /// Configure a `SystemConfig.sleep_hold_pins` output LOW while awake.
    pub fn park_pin_low<'d>(pin: impl OutputPin + 'd) -> Output<'d> {
        Output::new(pin, Level::Low, OutputConfig::default())
    }

    /// Trigger an immediate SoC software reset (used after `CMD_CONFIG_WRITE` / `CMD_REBOOT`).
    pub fn reboot() -> ! {
        esp_hal::system::software_reset();
    }
}

pub mod ble {
    use esp_hal::peripherals::BT;
    use esp_radio::ble::controller::{BleConnector, BleInitError};
    use od_device_ble::ExternalController;

    /// Initialize the shared `trouble-host` BLE controller for ESP32.
    pub fn init_ble_controller<'d>(
        bt: BT<'d>,
    ) -> Result<ExternalController<BleConnector<'d>, 20>, BleInitError> {
        let connector = BleConnector::new(bt, Default::default())?;
        Ok(ExternalController::new(connector))
    }
}

pub mod storage {
    use esp_hal::flash::{Config as FlashConfig, Error as FlashError, Flash};
    use esp_hal::peripherals::FLASH;
    use esp_hal::Blocking;
    use od_device::storage::{NorFlashRegion, SECTOR_SIZE, STORE_SECTORS};

    /// 3-sector (`12 KiB`) config + 1-sector (`4 KiB`) bond NOR flash region backed by `esp_hal::flash::Flash`.
    pub struct EspFlashRegion<'d> {
        flash: Flash<'d, Blocking>,
        base_offset: u32,
    }

    const BOND_SECTOR_INDEX: u32 = STORE_SECTORS;
    const TOTAL_RESERVED_SECTORS: u32 = STORE_SECTORS + 1;

    impl<'d> EspFlashRegion<'d> {
        /// Create a region at `base_offset` (must be 4 KiB sector-aligned and outside `.text`/`.rodata`).
        pub fn new(flash: FLASH<'d>, base_offset: u32) -> Result<Self, FlashError> {
            let flash = Flash::new(flash, FlashConfig::default())
                .map_err(|_| FlashError::NotAligned)?;
            let region_bytes = TOTAL_RESERVED_SECTORS * (SECTOR_SIZE as u32);
            if !base_offset.is_multiple_of(SECTOR_SIZE as u32)
                || base_offset
                    .checked_add(region_bytes)
                    .is_none_or(|end| (end as usize) > flash.capacity())
            {
                return Err(FlashError::OutOfBounds);
            }
            Ok(Self { flash, base_offset })
        }

        /// Read `out.len()` bytes from the dedicated bond sector (`STORE_SECTORS`).
        pub fn read_bond(&mut self, out: &mut [u8]) -> Result<(), FlashError> {
            if out.len() > SECTOR_SIZE {
                return Err(FlashError::OutOfBounds);
            }
            let bond_base = self.base_offset + BOND_SECTOR_INDEX * (SECTOR_SIZE as u32);
            let mut pos = 0usize;
            while pos < out.len() {
                let addr = bond_base + pos as u32;
                let mut word = [0u32; 1];
                self.flash.read(addr, &mut word)?;
                let word_bytes = word[0].to_le_bytes();
                let take = 4.min(out.len() - pos);
                out[pos..pos + take].copy_from_slice(&word_bytes[..take]);
                pos += take;
            }
            Ok(())
        }

        /// Erase and write `data` (4-byte padded) into the dedicated bond sector (`STORE_SECTORS`).
        pub fn write_bond(&mut self, data: &[u8]) -> Result<(), FlashError> {
            if data.len() > SECTOR_SIZE {
                return Err(FlashError::OutOfBounds);
            }
            let bond_base = self.base_offset + BOND_SECTOR_INDEX * (SECTOR_SIZE as u32);
            // SAFETY: `bond_base..bond_base + SECTOR_SIZE` is reserved outside `.text`/`.rodata`.
            unsafe { self.flash.erase(bond_base, bond_base + (SECTOR_SIZE as u32))? };
            let mut pos = 0usize;
            while pos < data.len() {
                let mut word_bytes = [0xFFu8; 4];
                let take = 4.min(data.len() - pos);
                word_bytes[..take].copy_from_slice(&data[pos..pos + take]);
                let word = [u32::from_le_bytes(word_bytes)];
                // SAFETY: `bond_base + pos` is 4-byte aligned inside the erased bond sector.
                unsafe { self.flash.write(bond_base + pos as u32, &word)? };
                pos += 4;
            }
            Ok(())
        }
    }

    impl NorFlashRegion for EspFlashRegion<'_> {
        type Error = FlashError;

        fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
            let region_bytes = STORE_SECTORS * (SECTOR_SIZE as u32);
            let len_u32 = u32::try_from(buf.len()).map_err(|_| FlashError::OutOfBounds)?;
            if offset
                .checked_add(len_u32)
                .is_none_or(|end| end > region_bytes)
            {
                return Err(FlashError::OutOfBounds);
            }
            let mut pos = 0usize;
            let mut addr = self.base_offset + offset;
            while pos < buf.len() {
                let aligned = addr & !3;
                let skip = (addr - aligned) as usize;
                let mut word = [0u32; 1];
                self.flash.read(aligned, &mut word)?;
                let word_bytes = word[0].to_le_bytes();
                let take = (4 - skip).min(buf.len() - pos);
                buf[pos..pos + take].copy_from_slice(&word_bytes[skip..skip + take]);
                pos += take;
                addr += take as u32;
            }
            Ok(())
        }

        fn write(&mut self, offset: u32, data: &[u8]) -> Result<(), Self::Error> {
            let region_bytes = STORE_SECTORS * (SECTOR_SIZE as u32);
            let len_u32 = u32::try_from(data.len()).map_err(|_| FlashError::OutOfBounds)?;
            if offset
                .checked_add(len_u32)
                .is_none_or(|end| end > region_bytes)
            {
                return Err(FlashError::OutOfBounds);
            }
            let mut pos = 0usize;
            let mut addr = self.base_offset + offset;
            while pos < data.len() {
                let aligned = addr & !3;
                let skip = (addr - aligned) as usize;
                let take = (4 - skip).min(data.len() - pos);
                let mut word_bytes = [0xFFu8; 4];
                word_bytes[skip..skip + take].copy_from_slice(&data[pos..pos + take]);
                let word = [u32::from_le_bytes(word_bytes)];
                // SAFETY: `aligned` is 4-byte aligned in the reserved config region, and
                // leaving untouched bytes as `0xFF` preserves existing NOR flash bits.
                unsafe { self.flash.write(aligned, &word)? };
                pos += take;
                addr += take as u32;
            }
            Ok(())
        }

        fn erase_sector(&mut self, sector_index: u32) -> Result<(), Self::Error> {
            if sector_index >= STORE_SECTORS {
                return Err(FlashError::OutOfBounds);
            }
            let from = self.base_offset + sector_index * (SECTOR_SIZE as u32);
            let to = from + (SECTOR_SIZE as u32);
            // SAFETY: callers reserve `base_offset..base_offset + 3*4096` outside mapped code/rodata.
            unsafe { self.flash.erase(from, to) }
        }
    }
}

pub mod epd {
    use embassy_time::{with_timeout, Duration, Timer};
    use embedded_hal::digital::{InputPin, OutputPin};
    use embedded_hal::spi::SpiDevice;
    use embedded_hal_async::digital::Wait;
    use od_device::{DisplayConfiguration, DisplaySink};

    const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum EpdError<S, P> {
        Spi(S),
        Pin(P),
        BusyTimeout,
    }

    /// Streaming zero-framebuffer `SSD1677` (`0x0027` `EP426_800x480`) display sink
    /// over a shared `embedded_hal::spi::SpiDevice`.
    pub struct Ssd1677Sink<SPI, DC, RST, BUSY> {
        spi: SPI,
        dc: DC,
        rst: RST,
        busy: BUSY,
    }

    impl<SPI, DC, RST, BUSY, P> Ssd1677Sink<SPI, DC, RST, BUSY>
    where
        SPI: SpiDevice,
        DC: OutputPin<Error = P>,
        RST: OutputPin<Error = P>,
        BUSY: InputPin<Error = P> + Wait,
    {
        pub fn new(spi: SPI, dc: DC, rst: RST, busy: BUSY) -> Self {
            Self { spi, dc, rst, busy }
        }

        fn send_command(&mut self, cmd: u8) -> Result<(), EpdError<SPI::Error, P>> {
            self.dc.set_low().map_err(EpdError::Pin)?;
            self.spi.write(&[cmd]).map_err(EpdError::Spi)
        }

        fn send_data(&mut self, data: &[u8]) -> Result<(), EpdError<SPI::Error, P>> {
            self.dc.set_high().map_err(EpdError::Pin)?;
            self.spi.write(data).map_err(EpdError::Spi)
        }

        fn send_cmd_data(&mut self, cmd: u8, data: &[u8]) -> Result<(), EpdError<SPI::Error, P>> {
            self.send_command(cmd)?;
            if !data.is_empty() {
                self.send_data(data)?;
            }
            Ok(())
        }

        async fn wait_busy_low(&mut self) -> Result<(), EpdError<SPI::Error, P>> {
            if self.busy.is_low().map_err(EpdError::Pin)? {
                return Ok(());
            }
            match with_timeout(BUSY_TIMEOUT, self.busy.wait_for_low()).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(_)) | Err(_) => Err(EpdError::BusyTimeout),
            }
        }

        fn enter_deep_sleep(&mut self) {
            let _ = self.send_cmd_data(0x10, &[0x03]);
            // Keep RST HIGH so SSD1677 does not wake in deep sleep.
            let _ = self.rst.set_high();
        }
    }

    impl<SPI, DC, RST, BUSY, P> DisplaySink for Ssd1677Sink<SPI, DC, RST, BUSY>
    where
        SPI: SpiDevice,
        DC: OutputPin<Error = P>,
        RST: OutputPin<Error = P>,
        BUSY: InputPin<Error = P> + Wait,
    {
        type Error = EpdError<SPI::Error, P>;

        async fn begin_frame(&mut self, _display: DisplayConfiguration) -> Result<(), Self::Error> {
            self.rst.set_low().map_err(EpdError::Pin)?;
            Timer::after(Duration::from_millis(10)).await;
            self.rst.set_high().map_err(EpdError::Pin)?;
            Timer::after(Duration::from_millis(10)).await;
            self.wait_busy_low().await?;

            // Exact glass-verified 0x0027 (EP426_800x480) init sequence.
            self.send_command(0x12)?;
            self.wait_busy_low().await?;
            self.send_cmd_data(0x18, &[0x80])?;
            self.send_cmd_data(0x0C, &[0xAE, 0xC7, 0xC3, 0xC0, 0x80])?;
            self.send_cmd_data(0x01, &[0xDF, 0x01, 0x02])?;
            self.send_cmd_data(0x3C, &[0x01])?;
            self.send_cmd_data(0x11, &[0x02])?;
            self.send_cmd_data(0x44, &[0x1F, 0x03, 0x00, 0x00])?;
            self.send_cmd_data(0x4E, &[0x1F, 0x03])?;
            self.send_cmd_data(0x45, &[0x00, 0x00, 0xDF, 0x01])?;
            self.send_cmd_data(0x4F, &[0x00, 0x00])?;
            self.wait_busy_low().await?;

            // Enter BW RAM write mode (0x24) and leave DC HIGH for chunk streaming.
            self.send_command(0x24)?;
            self.dc.set_high().map_err(EpdError::Pin)?;
            Ok(())
        }

        fn write_chunk(&mut self, _offset: usize, packed: &[u8]) -> Result<(), Self::Error> {
            self.dc.set_high().map_err(EpdError::Pin)?;
            self.spi.write(packed).map_err(EpdError::Spi)
        }

        async fn refresh(&mut self) -> Result<(), Self::Error> {
            self.send_cmd_data(0x22, &[0xF7])?;
            self.send_command(0x20)?;
            let res = self.wait_busy_low().await;
            self.enter_deep_sleep();
            res
        }

        async fn abort(&mut self) {
            self.enter_deep_sleep();
        }
    }
}
