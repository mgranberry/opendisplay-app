#![no_std]

//! Shared ESP32 platform layer for OpenDisplay devices (`od-esp32`).

pub mod power {
    use esp_hal::clock::{ll::BleLpClkConfig, ClockConfig, CpuClock};
    use esp_hal::gpio::{Event, Input, Level, Output, OutputConfig, OutputPin, WakeupConfig};
    use esp_hal::peripherals::LPWR;
    use esp_hal::rtc_cntl::{sleep::LowPower, CpuRetentionStorage};
    use esp_hal::time::{Duration, Instant};
    use esp_hal::timer::timg::Timer;
    use esp_rtos::sleep::DeepSleep;

    #[esp_hal::ram(reclaimed, unstable(zeroed))]
    static CPU_RETENTION: CpuRetentionStorage = CpuRetentionStorage::new();

    /// Build a low-power ESP32-C3 clock configuration using `CpuClock::max()` when active and
    /// `BleLpClkConfig::Xtal` for accurate BLE modem-sleep timing on boards without a 32.768 kHz crystal.
    pub fn low_power_clock_config() -> ClockConfig {
        let mut cfg = ClockConfig::from(CpuClock::max());
        cfg.ble_lp_clk = Some(BleLpClkConfig::Xtal);
        cfg
    }

    /// Initialize `esp-hal` with [`low_power_clock_config`].
    pub fn init_low_power() -> esp_hal::peripherals::Peripherals {
        esp_hal::init(esp_hal::Config::default().with_cpu_clock(low_power_clock_config()))
    }

    /// RAII light-sleep inhibitor held while USB power is active so USB-Serial/JTAG stays live.
    /// Releasing it on battery lets `esp-rtos` enter automatic light sleep + CPU power-down.
    pub struct UsbWakeLock {
        lock: Option<esp_hal::rtc_cntl::WakeLock>,
    }

    impl Default for UsbWakeLock {
        fn default() -> Self {
            Self::new()
        }
    }

    impl UsbWakeLock {
        /// Create an unlocked `UsbWakeLock`.
        pub const fn new() -> Self {
            Self { lock: None }
        }

        /// Acquire the wake lock while `usb_connected` is `true`, and release it when `false`.
        pub fn sync(&mut self, usb_connected: bool) {
            match (usb_connected, self.lock.is_some()) {
                (true, false) => self.lock = Some(esp_hal::rtc_cntl::WakeLock::new()),
                (false, true) => self.lock = None,
                _ => {}
            }
        }
    }

    /// Start `esp-rtos` with automatic light sleep and CPU domain power-down retention.
    ///
    /// Returns `(deep_sleep, cpu_powerdown_enabled)`.
    pub fn start_rtos_with_auto_light_sleep(
        timer0: Timer<'static>,
        lpwr: LPWR<'static>,
    ) -> (DeepSleep, bool) {
        let mut sleep = esp_rtos::sleep::configure(lpwr);
        let cpu_pd = sleep.enable_cpu_powerdown(CPU_RETENTION.take()).is_ok();
        esp_rtos::start_with_idle_hook(timer0, sleep.light_sleep_hook);
        (sleep.deep_sleep, cpu_pd)
    }

    /// Enable or release hardware pad-hold for any ESP32-C3 GPIO (`0..=21`) across deep sleep.
    pub fn set_pin_pad_hold(pin: u8, enable: bool) {
        let lpwr = LPWR::regs();
        match pin {
            0 => {
                lpwr.pad_hold()
                    .modify(|_, w| w.gpio_pin0_hold().bit(enable));
            }
            1 => {
                lpwr.pad_hold()
                    .modify(|_, w| w.gpio_pin1_hold().bit(enable));
            }
            2 => {
                lpwr.pad_hold()
                    .modify(|_, w| w.gpio_pin2_hold().bit(enable));
            }
            3 => {
                lpwr.pad_hold()
                    .modify(|_, w| w.gpio_pin3_hold().bit(enable));
            }
            4 => {
                lpwr.pad_hold()
                    .modify(|_, w| w.gpio_pin4_hold().bit(enable));
            }
            5 => {
                lpwr.pad_hold()
                    .modify(|_, w| w.gpio_pin5_hold().bit(enable));
            }
            6..=21 => {
                let mask = 1u32 << pin;
                lpwr.dig_pad_hold().modify(|r, w| unsafe {
                    let bits = r.dig_pad_hold().bits();
                    w.dig_pad_hold()
                        .bits(if enable { bits | mask } else { bits & !mask })
                });
            }
            _ => {}
        }
    }

    /// Drive and hold a MOSFET power-latch pin HIGH immediately at boot
    /// (`OD_DEVICE_FLAG_PWR_LATCH` on `pwr_pin_2`), releasing any prior sleep pad-hold.
    pub fn hold_power_latch<'d>(pin: impl OutputPin + 'd) -> Output<'d> {
        let mut out = Output::new(pin, Level::High, OutputConfig::default());
        out.set_pad_hold(false);
        out
    }

    /// Configure a `SystemConfig.sleep_hold_pins` output HIGH while awake, releasing any prior hold.
    pub fn park_pin_high<'d>(pin: impl OutputPin + 'd) -> Output<'d> {
        let mut out = Output::new(pin, Level::High, OutputConfig::default());
        out.set_pad_hold(false);
        out
    }

    /// Configure a `SystemConfig.sleep_hold_pins` output LOW while awake, releasing any prior hold.
    pub fn park_pin_low<'d>(pin: impl OutputPin + 'd) -> Output<'d> {
        let mut out = Output::new(pin, Level::Low, OutputConfig::default());
        out.set_pad_hold(false);
        out
    }

    /// Release `OD_DEVICE_FLAG_PWR_LATCH` (`pwr_pin_2`) LOW with pad-hold, hold `hold_pins`,
    /// and enter deep sleep armed for active-LOW wake on `wake_btn` (`pwr_pin_3`, USB fallback).
    pub fn power_off_latch<'d>(
        mut latch: Output<'d>,
        mut wake_btn: Input<'d>,
        hold_pins: &[u8],
        mut deep_sleep: DeepSleep,
    ) -> ! {
        latch.set_pad_hold(false);
        latch.set_low();
        latch.set_pad_hold(true);
        for &pin in hold_pins {
            set_pin_pad_hold(pin, true);
        }

        wake_btn.listen(Event::LowLevel);
        let _ = wake_btn.apply_wakeup_config(&WakeupConfig::default().with_low_power_path(true));

        deep_sleep.deep_sleep();
    }

    /// Hold `latch` (`pwr_pin_2`), `sd_cs`, and `hold_pins` across deep sleep, arm `wake_btn`
    /// (`pwr_pin_3`) active-LOW wakeup (plus optional RTC timer wakeup when `sleep_secs > 0`),
    /// and enter ESP32 deep sleep.
    pub fn enter_timed_deep_sleep<'d>(
        mut latch: Output<'d>,
        mut sd_cs: Output<'d>,
        mut wake_btn: Input<'d>,
        hold_pins: &[u8],
        mut deep_sleep: DeepSleep,
        sleep_secs: u16,
    ) -> ! {
        latch.set_high();
        latch.set_pad_hold(true);
        sd_cs.set_high();
        sd_cs.set_pad_hold(true);
        for &pin in hold_pins {
            set_pin_pad_hold(pin, true);
        }

        wake_btn.listen(Event::LowLevel);
        let _ = wake_btn.apply_wakeup_config(&WakeupConfig::default().with_low_power_path(true));

        if sleep_secs > 0 {
            let deadline = Instant::now() + Duration::from_secs(u64::from(sleep_secs));
            // SAFETY: `DeepSleep` owns `LPWR<'static>`; arming the wakeup timer immediately before
            // `deep_sleep.deep_sleep()` does not alias any concurrent `LowPower` user.
            LowPower::new(unsafe { LPWR::steal() }).set_wakeup_deadline(deadline);
        }
        deep_sleep.deep_sleep();
    }

    /// Trigger an immediate SoC software reset (used after `CMD_CONFIG_WRITE` / `CMD_REBOOT`).
    pub fn reboot() -> ! {
        esp_hal::system::software_reset();
    }

    /// Drive an external peripheral/display power switch (`OD_DEVICE_FLAG_PWR_PIN`)
    /// respecting `OD_DEVICE_FLAG_PWR_PIN_ACTIVE_LOW`.
    pub fn set_power_pin(pin: &mut Output<'_>, on: bool, active_low: bool) {
        let level = if on ^ active_low {
            Level::High
        } else {
            Level::Low
        };
        pin.set_level(level);
    }

    /// Clock a 74AHC1G79 D-flip-flop power latch (`OD_DEVICE_FLAG_PWR_LATCH_DFF`: `pwr_pin_2=D`, `pwr_pin_3=CP`)
    /// with a 50 µs rising-edge pulse.
    pub fn pulse_dff_latch(d_pin: &mut Output<'_>, cp_pin: &mut Output<'_>, high: bool) {
        d_pin.set_level(if high { Level::High } else { Level::Low });
        cp_pin.set_high();
        esp_hal::delay::Delay::new().delay_micros(50);
        cp_pin.set_low();
    }
}

pub mod ble {
    use esp_hal::peripherals::BT;
    use esp_radio::ble::{
        controller::{BleConnector, BleInitError},
        Config as BleConfig, TxPower,
    };
    use od_device_ble::ExternalController;

    /// Map a signed dBm value to the nearest ESP32-C3 BLE `TxPower` preset.
    pub const fn tx_power_from_dbm(dbm: i8) -> TxPower {
        match dbm {
            ..=-14 => TxPower::N15,
            -13..=-11 => TxPower::N12,
            -10..=-8 => TxPower::N9,
            -7..=-5 => TxPower::N6,
            -4..=-2 => TxPower::N3,
            -1..=1 => TxPower::N0,
            2..=4 => TxPower::P3,
            5..=7 => TxPower::P6,
            8..=10 => TxPower::P9,
            11..=13 => TxPower::P12,
            14..=16 => TxPower::P15,
            17.. => TxPower::P18,
        }
    }

    /// Initialize the shared `trouble-host` BLE controller for ESP32 with modem sleep
    /// and a configured `default_tx_power`.
    pub fn init_ble_controller_with_tx_power<'d>(
        bt: BT<'d>,
        tx_power_dbm: i8,
    ) -> Result<ExternalController<BleConnector<'d>, 20>, BleInitError> {
        let cfg = BleConfig::default()
            .with_modem_sleep(true)
            .with_default_tx_power(tx_power_from_dbm(tx_power_dbm));
        let connector = BleConnector::new(bt, cfg)?;
        Ok(ExternalController::new(connector))
    }

    /// Initialize the shared `trouble-host` BLE controller for ESP32 with modem sleep enabled.
    pub fn init_ble_controller<'d>(
        bt: BT<'d>,
    ) -> Result<ExternalController<BleConnector<'d>, 20>, BleInitError> {
        init_ble_controller_with_tx_power(bt, 8)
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
            let flash =
                Flash::new(flash, FlashConfig::default()).map_err(|_| FlashError::NotAligned)?;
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
            unsafe {
                self.flash
                    .erase(bond_base, bond_base + (SECTOR_SIZE as u32))?
            };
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

    /// Low-power resistor-ladder read: takes a single oneshot sample first and
    /// returns immediately when `sample >= idle_threshold` (no button pressed),
    /// only averaging the remaining `ADC_AVG_SAMPLES - 1` samples when a button
    /// is actively pulling the ladder below `idle_threshold`.
    pub fn read_ladder_fast<'a, ADCX, PIN, CS>(
        adc: &mut Adc<'a, ADCX, Blocking>,
        pin: &mut AdcPin<PIN, ADCX, CS>,
        idle_threshold: u16,
    ) -> Option<u16>
    where
        ADCX: esp_hal::analog::adc::RegisterAccess + 'a,
        PIN: AdcChannel,
        CS: AdcCalScheme<ADCX>,
    {
        let first = loop {
            match adc.read_oneshot(pin) {
                Ok(v) => break v,
                Err(nb::Error::WouldBlock) => core::hint::spin_loop(),
                Err(_) => return None,
            }
        };
        if first >= idle_threshold {
            return Some(first);
        }
        let mut sum = u32::from(first);
        for _ in 1..ADC_AVG_SAMPLES {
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

    /// Enable a switched battery divider (`battery_sense_enable_pin`), wait 2 ms for settling,
    /// read [`read_averaged`], and disable the divider again to avoid quiescent bleed.
    pub fn read_averaged_with_enable<'a, ADCX, PIN, CS>(
        adc: &mut Adc<'a, ADCX, Blocking>,
        pin: &mut AdcPin<PIN, ADCX, CS>,
        enable_pin: &mut esp_hal::gpio::Output<'_>,
        enable_inverted: bool,
    ) -> Option<u16>
    where
        ADCX: esp_hal::analog::adc::RegisterAccess + 'a,
        PIN: AdcChannel,
        CS: AdcCalScheme<ADCX>,
    {
        let on = if enable_inverted {
            esp_hal::gpio::Level::Low
        } else {
            esp_hal::gpio::Level::High
        };
        let off = if enable_inverted {
            esp_hal::gpio::Level::High
        } else {
            esp_hal::gpio::Level::Low
        };
        enable_pin.set_level(on);
        esp_hal::delay::Delay::new().delay_millis(2);
        let reading = read_averaged(adc, pin);
        enable_pin.set_level(off);
        reading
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
