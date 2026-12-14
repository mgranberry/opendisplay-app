#![no_std]

//! Shared ESP32 platform layer for OpenDisplay devices (`od-esp32`).

pub mod power {
    use esp_hal::gpio::{Event, Input, Level, Output, OutputConfig, OutputPin, WakeupConfig};
    use esp_hal::peripherals::LPWR;
    use esp_hal::rtc_cntl::sleep::{LowPower, RtcSleepConfig};

    /// Drive and hold a MOSFET power-latch pin HIGH immediately at boot
    /// (`OD_DEVICE_FLAG_PWR_LATCH` on `pwr_pin_2`), releasing any prior sleep pad-hold.
    pub fn hold_power_latch<'d>(pin: impl OutputPin + 'd) -> Output<'d> {
        let mut out = Output::new(pin, Level::High, OutputConfig::default());
        out.set_pad_hold(false);
        out
    }

    /// Configure a `SystemConfig.sleep_hold_pins` output HIGH while awake.
    pub fn park_pin_high<'d>(pin: impl OutputPin + 'd) -> Output<'d> {
        let mut out = Output::new(pin, Level::High, OutputConfig::default());
        out.set_pad_hold(false);
        out
    }

    /// Configure a `SystemConfig.sleep_hold_pins` output LOW while awake.
    pub fn park_pin_low<'d>(pin: impl OutputPin + 'd) -> Output<'d> {
        let mut out = Output::new(pin, Level::Low, OutputConfig::default());
        out.set_pad_hold(false);
        out
    }

    /// Release `OD_DEVICE_FLAG_PWR_LATCH` (`pwr_pin_2`) LOW with pad-hold and enter deep sleep
    /// armed for active-LOW wake on `wake_btn` (`pwr_pin_3`, USB-powered fallback).
    pub fn power_off_latch<'d>(
        mut latch: Output<'d>,
        mut wake_btn: Input<'d>,
        lpwr: LPWR<'d>,
    ) -> ! {
        latch.set_pad_hold(false);
        latch.set_low();
        latch.set_pad_hold(true);

        wake_btn.listen(Event::LowLevel);
        let _ = wake_btn.apply_wakeup_config(&WakeupConfig::default().with_low_power_path(true));

        let mut lp = LowPower::new(lpwr);
        lp.sleep_deep(RtcSleepConfig::deep());
    }

    /// Hold `latch` (`pwr_pin_2`) and `sd_cs` HIGH across deep sleep, arm `wake_btn`
    /// (`pwr_pin_3`) active-LOW wakeup (plus optional RTC timer wakeup when `sleep_secs > 0`),
    /// and enter ESP32 deep sleep.
    pub fn enter_timed_deep_sleep<'d>(
        mut latch: Output<'d>,
        mut sd_cs: Output<'d>,
        mut wake_btn: Input<'d>,
        lpwr: LPWR<'d>,
        sleep_secs: u16,
    ) -> ! {
        latch.set_high();
        latch.set_pad_hold(true);
        sd_cs.set_high();
        sd_cs.set_pad_hold(true);

        wake_btn.listen(Event::LowLevel);
        let _ = wake_btn.apply_wakeup_config(&WakeupConfig::default().with_low_power_path(true));

        let mut lp = LowPower::new(lpwr);
        if sleep_secs > 0 {
            let deadline =
                esp_hal::time::Instant::now() + esp_hal::time::Duration::from_secs(u64::from(sleep_secs));
            lp.set_wakeup_deadline(deadline);
        }
        lp.sleep_deep(RtcSleepConfig::deep());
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

pub use od_device::epd;

pub mod adc {
    use esp_hal::analog::adc::{Adc, AdcCalScheme, AdcChannel, AdcPin};
    use esp_hal::Blocking;

    /// Number of oneshot ADC samples averaged per reading.
    pub const ADC_AVG_SAMPLES: usize = 8;

    /// Read [`ADC_AVG_SAMPLES`] oneshot samples from `pin` and return their integer average.
    /// When `pin` was configured with `enable_pin_with_cal`, the returned value is in mV.
    pub fn read_averaged<'a, ADCX, PIN, CS>(
        adc: &mut Adc<'a, ADCX, Blocking>,
        pin: &mut AdcPin<PIN, ADCX, CS>,
    ) -> Option<u16>
    where
        ADCX: esp_hal::analog::adc::RegisterAccess + 'a,
        PIN: AdcChannel,
        CS: AdcCalScheme<ADCX>,
    {
        let mut sum = 0u32;
        for _ in 0..ADC_AVG_SAMPLES {
            let sample = loop {
                match adc.read_oneshot(pin) {
                    Ok(v) => break v,
                    Err(nb::Error::WouldBlock) => core::hint::spin_loop(),
                    Err(_) => return None,
                }
            };
            sum += u32::from(sample);
        }
        Some((sum / ADC_AVG_SAMPLES as u32) as u16)
    }
}

pub mod tsens {
    use esp_hal::tsens::TemperatureSensor;

    /// Sample the ESP32 internal temperature sensor and return rounded 0.5 °C units
    /// (`i16`) for OpenDisplay MSD (`temperature_half_c`).
    pub fn read_half_c(sensor: &mut TemperatureSensor<'_>) -> i16 {
        let t = sensor.get_temperature();
        let celsius = t
            .to_celsius()
            .unwrap_or_else(|| t.to_uncalibrated_celsius());
        let scaled = celsius * 2.0;
        if scaled >= 0.0 {
            (scaled + 0.5) as i16
        } else {
            (scaled - 0.5) as i16
        }
    }
}
