#![no_std]

//! Shared ESP32 platform layer for OpenDisplay devices (`od-esp32`).

pub mod crypto;

pub use hypnos_esp::{hypnos, miser};

pub mod power {
    use embassy_time::Timer as EmbassyTimer;
    use esp_hal::clock::ClockConfig;
    use esp_hal::peripherals::{GPIO, IO_MUX};
    use hypnos_esp::retention::EspRtcFastWords;
    use od_device::config::PowerRailConfig;
    use od_device::flex_epd::{PanelPowerGate, PANEL_RAIL_WAKE_SETTLE_MS};
    use od_device::power::{
        resolve_boot_clocks, validate_boot_retention, BleSleepClockChoice, BoardClocks,
        BootRetentionStatus, LowFreqClockDiscovery, RestoredClockState, RtcAllocator,
        RtcClockRetention, RtcSlotHandle, SleepClockPlan, SleepClockState, XtalProbeOutcome,
        RTC_CLOCK_RETENTION_WORDS, RTC_RETENTION_MAGIC,
    };
    use od_device::rtc_margin::{Estimator, Policy as RtcMarginPolicy, RTC_MARGIN_RETENTION_WORDS};

    pub use hypnos_esp::clocks::{init_low_power, low_power_clock_config};
    pub use hypnos_esp::miser::handoff::{
        Boot, Clock, PreparedShutdown, PreparedSleep, Ready, StatelessReady,
    };
    pub use hypnos_esp::miser::sleep_lock::{
        DeepSleepWakeContext, LatchedSleepLock, SleepLevel, SleepLock,
    };
    pub use hypnos_esp::sleep::{
        apply_charger_enable, apply_sleep_hold_pins, detach_pin_to_gpio_output, drive_pin_level,
        enter_timed_deep_sleep, hold_power_latch, park_pin_high, park_pin_low, power_off_latch,
        pulse_dff_latch, read_charge_state, reboot, release_sleep_hold_pins, set_pin_input_enable,
        set_pin_pad_hold, set_power_pin, start_rtos_with_auto_light_sleep, to_esp_pull,
        EspDeepSleepError, UsbWakeLock, ESP32C3_MAX_PIN, ESP_MAX_PIN, ESP_MAX_RTC_GPIO_PIN,
    };

    const RTC_BANK_WORDS: usize = RTC_CLOCK_RETENTION_WORDS + RTC_MARGIN_RETENTION_WORDS;

    /// Single shared `RTC_FAST` persistent retention word bank (`4 + 21 = 25` words / 100 B),
    /// partitioned via [`RtcAllocator`] into non-overlapping [`RtcSlotHandle`]s (`OD-195` / `HYP-05`).
    #[esp_hal::ram(unstable(rtc_fast, persistent))]
    static mut RTC_RETENTION_BANK: [u32; RTC_BANK_WORDS] = [0; RTC_BANK_WORDS];

    #[inline]
    fn rtc_bank() -> EspRtcFastWords<RTC_BANK_WORDS> {
        // SAFETY: `RTC_RETENTION_BANK` is a valid `[u32; 25]` static in `RTC_FAST`,
        // accessed strictly via volatile reads/writes with no Rust references formed.
        unsafe {
            EspRtcFastWords::from_raw_ptr(core::ptr::addr_of_mut!(RTC_RETENTION_BANK).cast::<u32>())
        }
    }

    #[inline]
    fn carve_rtc_slots() -> (
        RtcSlotHandle<RtcClockRetention, RTC_RETENTION_MAGIC>,
        RtcSlotHandle<Estimator, RTC_RETENTION_MAGIC>,
    ) {
        let mut alloc = RtcAllocator::<RTC_RETENTION_MAGIC>::new_with_magic(RTC_BANK_WORDS);
        let clock_slot = alloc
            .carve::<RtcClockRetention>()
            .expect("RTC_BANK_WORDS fits RtcClockRetention");
        let margin_slot = alloc
            .carve::<Estimator>()
            .expect("RTC_BANK_WORDS fits Estimator");
        (clock_slot, margin_slot)
    }

    /// Read and validate the retained sleep-clock snapshot from RTC fast persistent RAM.
    pub fn load_retained_clock_state() -> Option<RestoredClockState> {
        let (clock_slot, _) = carve_rtc_slots();
        clock_slot.restore(&rtc_bank()).ok()
    }

    /// Persist the active sleep-clock plan and optional calibrated Q19 RC period.
    pub fn save_retained_clock_state(plan: SleepClockPlan, last_rc_period_q19: Option<u32>) {
        let (clock_slot, _) = carve_rtc_slots();
        let snapshot = RtcClockRetention::new(plan, last_rc_period_q19);
        let _ = clock_slot.stash(&mut rtc_bank(), &snapshot);
    }

    /// Read and validate the retained [`Estimator`] RC-margin histogram from RTC fast RAM.
    pub fn load_retained_margin_estimator(policy: RtcMarginPolicy) -> Option<Estimator> {
        let (_, margin_slot) = carve_rtc_slots();
        margin_slot
            .restore(&rtc_bank())
            .ok()
            .filter(|est| est.policy() == policy)
    }

    /// Persist `estimator`'s RC-margin histogram into RTC fast persistent RAM.
    pub fn save_retained_margin_estimator(estimator: &Estimator) {
        let (_, margin_slot) = carve_rtc_slots();
        let _ = margin_slot.stash(&mut rtc_bank(), estimator);
    }

    /// Validate all registered RTC_FAST retention slots on boot through `od-device`.
    pub fn validate_rtc_retention_on_boot(policy: RtcMarginPolicy) -> BootRetentionStatus {
        let (clock_slot, margin_slot) = carve_rtc_slots();
        validate_boot_retention(&rtc_bank(), &clock_slot, &margin_slot, policy)
    }

    /// Build a low-power ESP32-C3 [`ClockConfig`] for an authoritative [`SleepClockPlan`].
    pub fn low_power_clock_config_for_plan(plan: SleepClockPlan) -> ClockConfig {
        let ble_uses_main_xtal =
            matches!(plan.ble_sleep_clock, BleSleepClockChoice::MainXtalDivided);
        hypnos_esp::clocks::low_power_clock_config_raw(plan.is_external_xtal(), ble_uses_main_xtal)
    }

    /// Detect whether `esp-hal`'s active clock tree is running `RTC_SLOW_CLK` from an
    /// oscillating external 32.768 kHz crystal (`XTAL32K`).
    pub fn detect_clock_tree_xtal32k(hw: BoardClocks) -> XtalProbeOutcome {
        let probe_timeout_ms = match hw.lfclk {
            LowFreqClockDiscovery::InternalRcOnly { .. } => return XtalProbeOutcome::Skipped,
            LowFreqClockDiscovery::ProbeExternalXtal32k {
                probe_timeout_ms, ..
            } => probe_timeout_ms,
        };
        hypnos_esp::clocks::detect_clock_tree_xtal32k_raw(
            probe_timeout_ms,
            hw.hf_xtal_ble_lp_fallback,
        )
    }

    /// Switch the CPU divider (`80 MHz` vs `160 MHz`) while keeping the 480 MHz PLL running.
    pub fn set_awake_cpu_speed(fast: bool) {
        hypnos_esp::clocks::set_awake_cpu_fast(fast);
    }

    /// Initialize `esp-hal` using [`BoardClocks`] and `od-device`'s [`resolve_boot_clocks`].
    pub fn init_low_power_with_clocks(
        hw: BoardClocks,
    ) -> (
        esp_hal::peripherals::Peripherals,
        SleepClockState,
        Option<u32>,
    ) {
        let (clock_slot, _) = carve_rtc_slots();
        resolve_boot_clocks(
            hw,
            &mut rtc_bank(),
            &clock_slot,
            cfg!(feature = "xtal32k"),
            |pre_init_plan| {
                let peripherals = esp_hal::init(
                    esp_hal::Config::default()
                        .with_cpu_clock(low_power_clock_config_for_plan(pre_init_plan)),
                );
                let probe = detect_clock_tree_xtal32k(hw);
                (peripherals, probe)
            },
        )
    }

    /// One-shot register probe checking ESP32-C3 idle leakage indicators (`OD-192`).
    pub fn audit_idle_peripherals(
        epd_sck: u8,
        epd_mosi: u8,
        epd_busy: u8,
        switched_rail: bool,
    ) -> od_device::power::IdleAuditReport {
        use od_device::power::{IdleAuditReport, IdleLeakFlags};

        let raw =
            hypnos_esp::sleep::audit_idle_peripherals(epd_sck, epd_mosi, epd_busy, switched_rail);
        let detail = raw.raw_detail;
        let mut leaks = IdleLeakFlags::empty();
        if (detail & 0x03) != 0 {
            leaks |= IdleLeakFlags::EPD_SPI;
        }
        if (detail & (1 << 2)) != 0 {
            leaks |= IdleLeakFlags::GPIO_HIGH_ACC;
        }
        if (detail & (1 << 3)) != 0 {
            leaks |= IdleLeakFlags::TEMP_SENSOR;
        }
        IdleAuditReport {
            leaks,
            raw_detail: detail,
        }
    }

    /// Saved `IO_MUX` and `GPIO.FUNC_OUT_SEL_CFG` words for SPI2 pins across
    /// switched EPD rail power-off/on transitions.
    #[derive(Clone, Copy)]
    struct SavedSpiPinMux {
        sck_out_sel: u32,
        sck_iomux: u32,
        mosi_out_sel: u32,
        mosi_iomux: u32,
        miso_iomux: Option<u32>,
    }

    /// Config-driven [`PanelPowerGate`] for ESP32-C3 boards (`SystemConfig.pwr_pin`).
    pub struct EspPanelPowerGate {
        rail: Option<PowerRailConfig>,
        cs_pin: u8,
        cs2_pin: Option<u8>,
        sck_pin: u8,
        mosi_pin: u8,
        miso_pin: Option<u8>,
        busy_pin: u8,
        powered: bool,
        saved_mux: Option<SavedSpiPinMux>,
    }

    impl EspPanelPowerGate {
        pub const fn idle_audit_pins(&self) -> (u8, u8, u8, bool) {
            (
                self.sck_pin,
                self.mosi_pin,
                self.busy_pin,
                self.rail.is_some(),
            )
        }

        pub const fn new(
            rail: Option<PowerRailConfig>,
            cs_pin: u8,
            sck_pin: u8,
            mosi_pin: u8,
            busy_pin: u8,
            initially_powered: bool,
        ) -> Self {
            Self {
                rail,
                cs_pin,
                cs2_pin: None,
                sck_pin,
                mosi_pin,
                miso_pin: None,
                busy_pin,
                powered: initially_powered,
                saved_mux: None,
            }
        }

        pub const fn with_cs2(mut self, cs2_pin: Option<u8>) -> Self {
            self.cs2_pin = cs2_pin;
            self
        }

        pub const fn with_miso(mut self, miso_pin: Option<u8>) -> Self {
            self.miso_pin = miso_pin;
            self
        }

        fn snapshot_spi_mux(&mut self) {
            if self.saved_mux.is_some()
                || self.sck_pin > ESP32C3_MAX_PIN
                || self.mosi_pin > ESP32C3_MAX_PIN
            {
                return;
            }
            let gpio = GPIO::regs();
            let iomux = IO_MUX::regs();
            let miso_iomux = self
                .miso_pin
                .filter(|&p| p <= ESP32C3_MAX_PIN)
                .map(|p| iomux.gpio(p as usize).read().bits());
            self.saved_mux = Some(SavedSpiPinMux {
                sck_out_sel: gpio.func_out_sel_cfg(self.sck_pin as usize).read().bits(),
                sck_iomux: iomux.gpio(self.sck_pin as usize).read().bits(),
                mosi_out_sel: gpio.func_out_sel_cfg(self.mosi_pin as usize).read().bits(),
                mosi_iomux: iomux.gpio(self.mosi_pin as usize).read().bits(),
                miso_iomux,
            });
        }

        fn restore_spi_mux(&self) {
            let Some(saved) = self.saved_mux else {
                return;
            };
            let gpio = GPIO::regs();
            let iomux = IO_MUX::regs();
            iomux
                .gpio(self.sck_pin as usize)
                .write(|w| unsafe { w.bits(saved.sck_iomux) });
            gpio.func_out_sel_cfg(self.sck_pin as usize)
                .write(|w| unsafe { w.bits(saved.sck_out_sel) });
            iomux
                .gpio(self.mosi_pin as usize)
                .write(|w| unsafe { w.bits(saved.mosi_iomux) });
            gpio.func_out_sel_cfg(self.mosi_pin as usize)
                .write(|w| unsafe { w.bits(saved.mosi_out_sel) });
            if let (Some(miso), Some(bits)) = (self.miso_pin, saved.miso_iomux) {
                iomux.gpio(miso as usize).write(|w| unsafe { w.bits(bits) });
            }
        }
    }

    impl PanelPowerGate for EspPanelPowerGate {
        fn switches_power_rail(&self) -> bool {
            self.rail.is_some()
        }

        async fn power_on(&mut self) {
            let Some(rail) = self.rail else {
                return;
            };
            if self.powered {
                return;
            }
            drive_pin_level(rail.pin, !rail.active_low);
            EmbassyTimer::after_millis(PANEL_RAIL_WAKE_SETTLE_MS).await;
            set_pin_input_enable(self.busy_pin, true);
            drive_pin_level(self.cs_pin, true);
            if let Some(cs2) = self.cs2_pin {
                drive_pin_level(cs2, true);
            }
            drive_pin_level(self.sck_pin, false);
            drive_pin_level(self.mosi_pin, false);
            self.restore_spi_mux();
            self.powered = true;
        }

        async fn power_off(&mut self) {
            let Some(rail) = self.rail else {
                return;
            };
            self.snapshot_spi_mux();
            set_pin_input_enable(self.busy_pin, false);
            if let Some(miso) = self.miso_pin {
                set_pin_input_enable(miso, false);
            }
            detach_pin_to_gpio_output(self.sck_pin);
            detach_pin_to_gpio_output(self.mosi_pin);
            drive_pin_level(self.cs_pin, false);
            if let Some(cs2) = self.cs2_pin {
                drive_pin_level(cs2, false);
            }
            drive_pin_level(self.sck_pin, false);
            drive_pin_level(self.mosi_pin, false);
            EmbassyTimer::after_millis(1).await;
            drive_pin_level(rail.pin, rail.active_low);
            self.powered = false;
        }
    }
}

pub mod ble {
    use esp_hal::peripherals::BT;
    use esp_radio::ble::{
        controller::{BleConnector, BleInitError},
        install_retention_memory, Config as BleConfig, RetentionStorage, TxPower,
    };
    use od_device_ble::ExternalController;

    #[esp_hal::ram(reclaimed, unstable(zeroed))]
    static BLE_RETENTION_MEMORY: RetentionStorage = RetentionStorage::new();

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
    pub type BleController<'d> = ExternalController<BleConnector<'d>, 20>;

    pub fn init_ble_controller_with_tx_power<'d>(
        bt: BT<'d>,
        tx_power_dbm: i8,
    ) -> Result<BleController<'d>, BleInitError> {
        install_retention_memory(BLE_RETENTION_MEMORY.take()).unwrap();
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
    use od_device::storage::{BondSector, NorFlashRegion, SECTOR_SIZE, STORE_SECTORS};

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

        fn read_at(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), FlashError> {
            let mut addr = offset;
            let mut remaining = buf;
            while !remaining.is_empty() {
                let mut words = [0u32; 16];
                let skip = addr as usize % 4;
                let take = remaining.len().min(core::mem::size_of_val(&words) - skip);
                let count = (skip + take).div_ceil(4);
                self.flash.read(addr - skip as u32, &mut words[..count])?;
                for (i, dest) in remaining[..take].iter_mut().enumerate() {
                    let pos = i + skip;
                    *dest = words[pos / 4].to_le_bytes()[pos % 4];
                }
                remaining = &mut remaining[take..];
                addr += take as u32;
            }
            Ok(())
        }

        // One aligned DRAM staging buffer per ROM program. Never span a
        // 64-byte boundary, even for a partial first or last word.
        fn program_at(&mut self, mut addr: u32, mut data: &[u8]) -> Result<(), FlashError> {
            let mut scratch = [0; 4];
            let mut words = [0u32; 16];
            let block = core::mem::size_of_val(&words);
            while !data.is_empty() {
                let take = data.len().min(block - addr as usize % block);
                let Some(chunk) =
                    od_device::storage::WordProgram::first(addr, &data[..take], &mut scratch)
                else {
                    break;
                };
                let (source, _) = chunk.bytes.as_chunks::<4>();
                for (word, bytes) in words.iter_mut().zip(source) {
                    *word = u32::from_le_bytes(*bytes);
                }
                // SAFETY: callers bound the range to reserved sectors. The
                // word-aligned staging buffer resides in internal DRAM.
                unsafe { self.flash.write(chunk.address, &words[..source.len()])? };
                addr += chunk.consumed as u32;
                data = &data[chunk.consumed..];
            }
            Ok(())
        }

        fn erase_reserved(&mut self, sector_index: u32) -> Result<(), FlashError> {
            let from = self.base_offset + sector_index * SECTOR_SIZE as u32;
            // SAFETY: private callers only pass one of the four reserved sectors.
            unsafe { self.flash.erase(from, from + SECTOR_SIZE as u32) }
        }

        fn bond_addr(&self, offset: usize, len: usize) -> Result<u32, FlashError> {
            if offset.checked_add(len).is_none_or(|end| end > SECTOR_SIZE) {
                return Err(FlashError::OutOfBounds);
            }
            Ok(self.base_offset + BOND_SECTOR_INDEX * SECTOR_SIZE as u32 + offset as u32)
        }
    }

    impl BondSector for EspFlashRegion<'_> {
        fn read_bond(&mut self, offset: usize, out: &mut [u8]) -> Result<(), FlashError> {
            self.read_at(self.bond_addr(offset, out.len())?, out)
        }

        fn program_bond(&mut self, offset: usize, data: &[u8]) -> Result<(), FlashError> {
            self.program_at(self.bond_addr(offset, data.len())?, data)
        }

        fn erase_bond(&mut self) -> Result<(), FlashError> {
            self.erase_reserved(BOND_SECTOR_INDEX)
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
            self.read_at(self.base_offset + offset, buf)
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
            self.program_at(self.base_offset + offset, data)
        }

        fn erase_sector(&mut self, sector_index: u32) -> Result<(), Self::Error> {
            if sector_index >= STORE_SECTORS {
                return Err(FlashError::OutOfBounds);
            }
            self.erase_reserved(sector_index)
        }
    }
}

pub use od_device::epd;

pub mod adc {
    pub use hypnos_esp::adc::*;
}

pub mod tsens {
    pub use hypnos_esp::tsens::read_half_c;
}
