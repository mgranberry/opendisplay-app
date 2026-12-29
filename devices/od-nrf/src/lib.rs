//! Shared Nordic nRF52 platform primitives (power, NVMC storage,
//! SAADC battery, MPSL temperature, and SoftDevice Controller BLE setup).

#![no_std]

pub mod crypto;
pub mod hfclk;
#[cfg(feature = "ota")]
pub mod ota;
pub mod qspi;
pub mod radio_silent_adc;
pub mod timeslot_flash;

pub use hypnos_nrf::{hypnos, miser};

pub mod power {
    use embassy_nrf::config::{Config, HfclkSource, LfclkSource};
    use embassy_nrf::pac;
    use embassy_time::Timer;
    use od_device::config::PowerRailConfig;
    use od_device::flex_epd::{PanelPowerGate, PANEL_RAIL_WAKE_SETTLE_MS};
    use od_device::power::{
        plan_sleep_clocks, BleSleepClockChoice, BoardClocks, LowFreqClockDiscovery,
        RtcSlowClockChoice, SleepClockPlan, XtalProbeOutcome,
    };

    pub use hypnos_nrf::clocks::{
        detect_active_lfclk, init_low_power_config, init_low_power_config_with_reg0,
        is_high_voltage_vddh, probe_lfclk_xtal,
    };
    pub use hypnos_nrf::gpio::{
        apply_charger_enable, apply_sleep_hold_pins, arm_gpio_sense_wake, connect_pin_input,
        disable_system_off_ram_retention, disconnect_pin_input, disconnect_unused_gpio_buffers,
        drive_pin_level, enter_system_off_with_plan, enter_uf2_bootloader,
        nrf52840_system_off_context, park_pin_high, park_pin_low, qspi_flash_deep_power_down,
        read_charge_state, reboot, usb_vbus_present, NRF52840_MAX_PIN,
    };
    pub use hypnos_nrf::miser::handoff::{
        Boot, PreparedShutdown, Ready, StatelessReady, WakeAccess,
    };

    /// Map an authoritative [`SleepClockPlan`] to `embassy_nrf::config::LfclkSource`.
    #[inline]
    pub const fn embassy_lfclk_source(plan: SleepClockPlan) -> LfclkSource {
        hypnos_nrf::clocks::embassy_lfclk_source_raw(matches!(
            plan.rtc_slow_clock,
            RtcSlowClockChoice::ExternalXtal32k
        ))
    }

    /// Probe [`BoardClocks`] with a bounded timeout and build a low-power
    /// `embassy_nrf::Config` + authoritative [`SleepClockPlan`], keeping `HFCLK` on
    /// `Internal` so MPSL remains the sole owner of HFXO (`OD-195`).
    pub fn init_low_power_config_with_clocks(hw: BoardClocks) -> (Config, SleepClockPlan) {
        let probe = match hw.lfclk {
            LowFreqClockDiscovery::InternalRcOnly { .. } => XtalProbeOutcome::Skipped,
            LowFreqClockDiscovery::ProbeExternalXtal32k {
                probe_timeout_ms, ..
            } => probe_lfclk_xtal(probe_timeout_ms),
        };
        let plan = plan_sleep_clocks(hw, probe);
        let mut cfg = init_low_power_config();
        cfg.lfclk_source = embassy_lfclk_source(plan);
        cfg.hfclk_source = HfclkSource::Internal;
        (cfg, plan)
    }

    /// Translate an authoritative [`SleepClockPlan`] into `nrf_mpsl`'s LFCLK configuration.
    pub const fn mpsl_lfclk_config(
        plan: SleepClockPlan,
        skip_wait_lfclk_started: bool,
    ) -> nrf_mpsl::raw::mpsl_clock_lfclk_cfg_t {
        match plan.ble_sleep_clock {
            BleSleepClockChoice::ExternalXtal32k { accuracy_ppm } => {
                hypnos_nrf::clocks::mpsl_lfclk_config_raw(
                    true,
                    accuracy_ppm,
                    skip_wait_lfclk_started,
                )
            }
            BleSleepClockChoice::InternalRc { accuracy_ppm } => {
                hypnos_nrf::clocks::mpsl_lfclk_config_raw(
                    false,
                    accuracy_ppm,
                    skip_wait_lfclk_started,
                )
            }
            BleSleepClockChoice::MainXtalDivided => hypnos_nrf::clocks::mpsl_lfclk_config_raw(
                false,
                plan.ble_sca_ppm,
                skip_wait_lfclk_started,
            ),
        }
    }

    /// `raw_detail` bit positions for extended nRF52840 idle-leak register checks
    /// (extending `hypnos_nrf::gpio::audit_idle_peripherals` bits `0..=20`):
    /// - `bit 21`: `SPIM0..=3` `PSEL.{SCK,MOSI,MISO}` left connected (`!= 0xFFFF_FFFF`)
    /// - `bit 22`: `SAADC.CH[0..=7].PSELP != Nc`
    /// - `bit 23`: `QSPI.IFCONFIG0.DPMENABLE && !QSPI.IFCONFIG1.DPMEN`
    /// - `bit 24`: `UARTE0..=1` or `TWIM0..=1` `PSEL` left connected (`!= 0xFFFF_FFFF`)
    /// - `bit 25`: `COMP.ENABLE != 0`
    /// - `bit 26`: `PWM0..=3.ENABLE != 0`, `PDM.ENABLE != 0`, or `I2S.ENABLE != 0`
    /// - `bit 27`: Cortex-M4F `FPSCR` sticky exception bits (`0x9F`, Errata 87 WFE wake loop)
    const AUDIT_BIT_SPIM_PSEL: u32 = 1 << 21;
    const AUDIT_BIT_SAADC_PSELP: u32 = 1 << 22;
    const AUDIT_BIT_QSPI_NO_DPMEN: u32 = 1 << 23;
    const AUDIT_BIT_AUX_PSEL: u32 = 1 << 24;
    const AUDIT_BIT_COMP_EN: u32 = 1 << 25;
    const AUDIT_BIT_MEDIA_EN: u32 = 1 << 26;
    const AUDIT_BIT_FPU_EXC: u32 = 1 << 27;

    #[inline]
    fn psel_connected(val: u32) -> bool {
        val != 0xFFFF_FFFF
    }

    #[inline]
    fn fpu_sticky_exceptions_pending() -> bool {
        #[cfg(all(target_arch = "arm", target_feature = "vfp2"))]
        {
            let fpscr: u32;
            // SAFETY: Reading the Cortex-M4F `FPSCR` status register has no side effects.
            unsafe {
                core::arch::asm!("vmrs {}, fpscr", out(reg) fpscr, options(nomem, nostack, preserves_flags));
            }
            // IDC(7) | IXC(4) | UFC(3) | OFC(2) | DZC(1) | IOC(0) — nRF52840 Errata 87.
            (fpscr & 0x9F) != 0
        }
        #[cfg(not(all(target_arch = "arm", target_feature = "vfp2")))]
        {
            false
        }
    }

    fn audit_extended_nrf52840_detail() -> u32 {
        let mut ext: u32 = 0;

        let spim_psel_live = [
            pac::SPIM0.psel(),
            pac::SPIM1.psel(),
            pac::SPIM2.psel(),
            pac::SPIM3.psel(),
        ]
        .into_iter()
        .any(|p| {
            psel_connected(p.sck().read().0)
                || psel_connected(p.mosi().read().0)
                || psel_connected(p.miso().read().0)
        });
        if spim_psel_live {
            ext |= AUDIT_BIT_SPIM_PSEL;
        }

        let mut ch = 0usize;
        while ch < 8 {
            if pac::SAADC.ch(ch).pselp().read().pselp() != pac::saadc::vals::Psel::Nc {
                ext |= AUDIT_BIT_SAADC_PSELP;
                break;
            }
            ch += 1;
        }

        if pac::QSPI.ifconfig0().read().dpmenable() && !pac::QSPI.ifconfig1().read().dpmen() {
            ext |= AUDIT_BIT_QSPI_NO_DPMEN;
        }

        let aux_psel_live = [pac::UARTE0.psel(), pac::UARTE1.psel()]
            .into_iter()
            .any(|p| {
                psel_connected(p.txd().read().0)
                    || psel_connected(p.rxd().read().0)
                    || psel_connected(p.rts().read().0)
                    || psel_connected(p.cts().read().0)
            })
            || [pac::TWIM0.psel(), pac::TWIM1.psel()]
                .into_iter()
                .any(|p| psel_connected(p.scl().read().0) || psel_connected(p.sda().read().0));
        if aux_psel_live {
            ext |= AUDIT_BIT_AUX_PSEL;
        }

        if pac::COMP.enable().read().0 != 0 {
            ext |= AUDIT_BIT_COMP_EN;
        }

        if pac::PWM0.enable().read().0 != 0
            || pac::PWM1.enable().read().0 != 0
            || pac::PWM2.enable().read().0 != 0
            || pac::PWM3.enable().read().0 != 0
            || pac::PDM.enable().read().0 != 0
            || pac::I2S.enable().read().0 != 0
        {
            ext |= AUDIT_BIT_MEDIA_EN;
        }

        if fpu_sticky_exceptions_pending() {
            ext |= AUDIT_BIT_FPU_EXC;
        }

        ext
    }

    /// One-shot hardware register audit of nRF52840 peripherals that can leak
    /// steady-state current in System ON idle (extends [`hypnos_nrf::gpio::audit_idle_peripherals`]
    /// with `PSEL == 0xFFFF_FFFF`, `SAADC.CH[0..=7].PSELP == Nc`, `QSPI.IFCONFIG1.DPMEN`,
    /// `COMP`/`PWM0..3`/`PDM`/`I2S`, and Errata 87 `FPSCR` checks).
    pub fn audit_idle_peripherals() -> od_device::power::IdleAuditReport {
        use od_device::power::{IdleAuditReport, IdleLeakFlags};

        let raw = hypnos_nrf::gpio::audit_idle_peripherals();
        let detail = raw.raw_detail | audit_extended_nrf52840_detail();
        let mut leaks = IdleLeakFlags::empty();
        if (detail & ((1 << 0) | AUDIT_BIT_QSPI_NO_DPMEN)) != 0 {
            leaks |= IdleLeakFlags::EXT_FLASH;
        }
        if (detail & (0x001E | AUDIT_BIT_SPIM_PSEL)) != 0 {
            leaks |= IdleLeakFlags::EPD_SPI;
        }
        if (detail & ((1 << 5) | AUDIT_BIT_SAADC_PSELP | AUDIT_BIT_COMP_EN)) != 0 {
            leaks |= IdleLeakFlags::ADC;
        }
        if (detail & (0x03C0 | AUDIT_BIT_AUX_PSEL | AUDIT_BIT_MEDIA_EN)) != 0 {
            leaks |= IdleLeakFlags::AUX_BUS;
        }
        if (detail & 0x0003_FC00) != 0 {
            leaks |= IdleLeakFlags::GPIO_HIGH_ACC;
        }
        if (detail & (1 << 18)) != 0 {
            leaks |= IdleLeakFlags::USB_OFF_VBUS;
        }
        if (detail & (1 << 19)) != 0 {
            leaks |= IdleLeakFlags::DCDC_OFF;
        }
        if (detail & ((1 << 20) | AUDIT_BIT_FPU_EXC)) != 0 {
            leaks |= IdleLeakFlags::HF_CLOCK;
        }
        IdleAuditReport {
            leaks,
            raw_detail: detail,
        }
    }

    /// Hardware register audit for `Ready::prepare_shutdown` before nRF52840 System OFF.
    ///
    /// Checks all steady-state peripheral, `PSEL`, `DPMEN`, `GPIOTE`, `USBD`, `DCDC`, and
    /// Errata 87 FPU registers while excluding transient `CLOCK.HFCLKSTAT` (bit 20), which
    /// MPSL may briefly hold for a radio slot right before `SYSTEMOFF = 1` powers down HFXO.
    pub fn audit_idle_peripherals_for_shutdown() -> crate::miser::dormant::IdleAuditReport {
        use crate::miser::dormant::{IdleAuditReport, IdleLeakFlags};

        let raw = hypnos_nrf::gpio::audit_idle_peripherals();
        let detail = (raw.raw_detail & !(1 << 20)) | audit_extended_nrf52840_detail();
        let mut leaks = IdleLeakFlags::NONE;
        if (detail & ((1 << 0) | AUDIT_BIT_QSPI_NO_DPMEN)) != 0 {
            leaks.set(IdleLeakFlags::QSPI | IdleLeakFlags::EXT_FLASH);
        }
        if (detail & (0x001E | AUDIT_BIT_SPIM_PSEL)) != 0 {
            leaks.set(IdleLeakFlags::SPIM);
        }
        if (detail & ((1 << 5) | AUDIT_BIT_SAADC_PSELP | AUDIT_BIT_COMP_EN)) != 0 {
            leaks.set(IdleLeakFlags::SAADC);
        }
        if (detail & (0x03C0 | AUDIT_BIT_AUX_PSEL | AUDIT_BIT_MEDIA_EN)) != 0 {
            leaks.set(IdleLeakFlags::UARTE | IdleLeakFlags::TWIM);
        }
        if (detail & 0x0003_FC00) != 0 {
            leaks.set(IdleLeakFlags::GPIO_HIGH_ACC);
        }
        if (detail & ((1 << 18) | (1 << 19) | AUDIT_BIT_FPU_EXC)) != 0 {
            leaks.set(IdleLeakFlags::POWER_OR_CLOCK);
        }
        IdleAuditReport::with_raw_detail(leaks, detail)
    }

    /// Config-driven [`PanelPowerGate`] for nRF52840 boards (`SystemConfig.pwr_pin`).
    ///
    /// When `rail` is `None`, all operations are no-ops. When `Some(rail)`,
    /// [`power_off`] parks `CS`/`SCK`/`MOSI` LOW and disconnects `BUSY`'s input
    /// buffer before cutting the rail so the panel cannot be phantom-powered or
    /// leak mid-rail CMOS shoot-through current, and [`power_on`] re-enables the
    /// rail, waits [`PANEL_RAIL_WAKE_SETTLE_MS`], restores `CS` HIGH, and
    /// reconnects `BUSY`.
    pub struct NrfPanelPowerGate {
        rail: Option<PowerRailConfig>,
        cs_pin: u8,
        cs2_pin: Option<u8>,
        sck_pin: u8,
        mosi_pin: u8,
        miso_pin: Option<u8>,
        busy_pin: u8,
        powered: bool,
        clock: Option<&'static crate::hfclk::SharedHfclk>,
        hfclk: Option<crate::hfclk::HfclkLease<'static>>,
    }

    impl NrfPanelPowerGate {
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
                clock: None,
                hfclk: None,
            }
        }

        /// Also park/restore a secondary chip-select pin (`DisplayConfig.cs_pin_2`)
        /// across switched rail power-off/on transitions to prevent phantom powering.
        pub const fn with_cs2(mut self, cs2_pin: Option<u8>) -> Self {
            self.cs2_pin = cs2_pin;
            self
        }

        /// Track an optional `DataBus` MISO pin so `SPIM2.PSEL.MISO` is disconnected
        /// and reconnected cleanly across `power_off()` / `power_on()`.
        pub const fn with_miso(mut self, miso_pin: Option<u8>) -> Self {
            self.miso_pin = miso_pin;
            self
        }

        /// Request `HFXO` via MPSL while the panel is awake and release it on `power_off()`.
        pub const fn with_hfclk(mut self, clock: &'static crate::hfclk::SharedHfclk) -> Self {
            self.clock = Some(clock);
            self
        }

        fn enable_spim2(&self) {
            const PSEL_DISCONNECTED: pac::shared::regs::Psel = pac::shared::regs::Psel(0xFFFF_FFFF);
            let spim = pac::SPIM2;
            if spim.enable().read().enable() == pac::spim::vals::Enable::Enabled {
                return;
            }
            if let Some(miso) = self.miso_pin {
                connect_pin_input(miso);
                spim.psel()
                    .miso()
                    .write_value(pac::shared::regs::Psel(u32::from(miso)));
            } else {
                spim.psel().miso().write_value(PSEL_DISCONNECTED);
            }
            spim.psel()
                .sck()
                .write_value(pac::shared::regs::Psel(u32::from(self.sck_pin)));
            spim.psel()
                .mosi()
                .write_value(pac::shared::regs::Psel(u32::from(self.mosi_pin)));
            spim.enable()
                .write(|w| w.set_enable(pac::spim::vals::Enable::Enabled));
        }

        fn disable_spim2(&self) {
            const PSEL_DISCONNECTED: pac::shared::regs::Psel = pac::shared::regs::Psel(0xFFFF_FFFF);
            let spim = pac::SPIM2;
            spim.enable()
                .write(|w| w.set_enable(pac::spim::vals::Enable::Disabled));
            spim.psel().sck().write_value(PSEL_DISCONNECTED);
            spim.psel().mosi().write_value(PSEL_DISCONNECTED);
            spim.psel().miso().write_value(PSEL_DISCONNECTED);
        }

        fn park_switched_rail_pins(&self) {
            disconnect_pin_input(self.busy_pin);
            drive_pin_level(self.cs_pin, false);
            if let Some(cs2) = self.cs2_pin {
                drive_pin_level(cs2, false);
            }
            drive_pin_level(self.sck_pin, false);
            drive_pin_level(self.mosi_pin, false);
            if let Some(miso) = self.miso_pin {
                disconnect_pin_input(miso);
            }
        }

        /// Synchronously park `SPIM2` (`ENABLE=0`, `PSEL=0xFFFF_FFFF`) and, when a switched
        /// panel rail is configured, disconnect `BUSY`/`MISO` and drive `CS`/`CS2`/`SCK`/`MOSI`
        /// LOW right after `Spim::new` so the bus is dormant even if boot screen is skipped.
        pub fn park_idle_sync(&mut self) {
            self.disable_spim2();
            if let Some(rail) = self.rail {
                self.park_switched_rail_pins();
                drive_pin_level(rail.pin, rail.active_low);
                self.powered = false;
            }
            self.hfclk = None;
        }
    }

    impl PanelPowerGate for NrfPanelPowerGate {
        fn switches_power_rail(&self) -> bool {
            self.rail.is_some()
        }

        async fn power_on(&mut self) {
            if self.hfclk.is_none() {
                if let Some(clock) = self.clock {
                    self.hfclk = clock.acquire().await.ok();
                }
            }
            if let Some(rail) = self.rail {
                if !self.powered {
                    drive_pin_level(rail.pin, !rail.active_low);
                    Timer::after_millis(PANEL_RAIL_WAKE_SETTLE_MS).await;
                    connect_pin_input(self.busy_pin);
                    drive_pin_level(self.cs_pin, true);
                    if let Some(cs2) = self.cs2_pin {
                        drive_pin_level(cs2, true);
                    }
                    drive_pin_level(self.sck_pin, false);
                    drive_pin_level(self.mosi_pin, false);
                    self.powered = true;
                }
            }
            self.enable_spim2();
        }

        async fn power_off(&mut self) {
            // Disable SPIM2 and disconnect PSEL before parking SCK/MOSI LOW so
            // SPIM2 cannot override GPIO levels or hold idle clock/EasyDMA active.
            self.disable_spim2();
            if let Some(rail) = self.rail {
                self.park_switched_rail_pins();
                Timer::after_millis(1).await;
                drive_pin_level(rail.pin, rail.active_low);
                self.powered = false;
            }
            self.hfclk = None;
        }
    }
}

pub mod storage {
    use crate::timeslot_flash::TimeslotFlash;
    use embassy_nrf::nvmc::FLASH_SIZE;
    use embassy_sync::blocking_mutex::raw::NoopRawMutex;
    use embassy_sync::mutex::Mutex;
    use od_device::storage::{AsyncNorFlashRegion, SECTOR_SIZE, STORE_SECTORS};

    /// `od_device::storage::AsyncNorFlashRegion` backed by [`TimeslotFlash`].
    pub struct NrfFlashRegion<'d> {
        flash: &'d SharedFlash,
        base_offset: u32,
    }

    /// The one [`TimeslotFlash`] shared by config storage and the OTA staging writer.
    pub type SharedFlash = Mutex<NoopRawMutex, TimeslotFlash<'static>>;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum NrfFlashError {
        OutOfBounds,
        Busy,
        Flash,
    }

    impl<'d> NrfFlashRegion<'d> {
        const REGION_LEN: u32 = (SECTOR_SIZE as u32) * STORE_SECTORS;
        const BOND_SECTORS: u32 = 2;

        pub fn new(
            flash: &'d SharedFlash,
            reserved: core::ops::Range<u32>,
        ) -> Result<Self, NrfFlashError> {
            let base_offset = reserved.start;
            let required_end = base_offset
                .checked_add(Self::REGION_LEN)
                .and_then(|end| end.checked_add(Self::BOND_SECTORS * (SECTOR_SIZE as u32)))
                .ok_or(NrfFlashError::OutOfBounds)?;
            if !base_offset.is_multiple_of(SECTOR_SIZE as u32)
                || required_end > reserved.end
                || reserved.end as usize > FLASH_SIZE
            {
                return Err(NrfFlashError::OutOfBounds);
            }
            Ok(Self { flash, base_offset })
        }

        fn bond_sector_addr(&self, sector: u8) -> Result<u32, NrfFlashError> {
            if u32::from(sector) >= Self::BOND_SECTORS {
                return Err(NrfFlashError::OutOfBounds);
            }
            self.base_offset
                .checked_add(Self::REGION_LEN + u32::from(sector) * (SECTOR_SIZE as u32))
                .ok_or(NrfFlashError::OutOfBounds)
        }

        pub async fn read_bond_at(
            &mut self,
            sector: u8,
            offset: usize,
            buf: &mut [u8],
        ) -> Result<(), NrfFlashError> {
            if offset
                .checked_add(buf.len())
                .is_none_or(|end| end > SECTOR_SIZE)
            {
                return Err(NrfFlashError::OutOfBounds);
            }
            let addr = self
                .bond_sector_addr(sector)?
                .checked_add(offset as u32)
                .ok_or(NrfFlashError::OutOfBounds)?;
            let mut flash = self.flash.lock().await;
            flash.read(addr, buf).map_err(|_| NrfFlashError::Flash)
        }

        fn read_flash(&mut self, addr: u32, buf: &mut [u8]) -> Result<(), NrfFlashError> {
            let mut flash = self.flash.try_lock().map_err(|_| NrfFlashError::Flash)?;
            flash.read(addr, buf).map_err(|_| NrfFlashError::Flash)
        }

        pub async fn program_bond_at(
            &mut self,
            sector: u8,
            offset: usize,
            data: &[u8],
            allow_write: impl Fn() -> bool,
        ) -> Result<(), NrfFlashError> {
            if !offset.is_multiple_of(4)
                || !data.len().is_multiple_of(4)
                || offset
                    .checked_add(data.len())
                    .is_none_or(|end| end > SECTOR_SIZE)
            {
                return Err(NrfFlashError::OutOfBounds);
            }
            let addr = self
                .bond_sector_addr(sector)?
                .checked_add(offset as u32)
                .ok_or(NrfFlashError::OutOfBounds)?;
            let mut flash = self.flash.lock().await;
            if !allow_write() {
                return Err(NrfFlashError::Busy);
            }
            flash
                .write(addr, data)
                .await
                .map_err(|_| NrfFlashError::Flash)
        }

        pub async fn erase_bond_sector(
            &mut self,
            sector: u8,
            allow_write: impl Fn() -> bool,
        ) -> Result<(), NrfFlashError> {
            let addr = self.bond_sector_addr(sector)?;
            let end = addr
                .checked_add(SECTOR_SIZE as u32)
                .ok_or(NrfFlashError::OutOfBounds)?;
            let mut flash = self.flash.lock().await;
            if !allow_write() {
                return Err(NrfFlashError::Busy);
            }
            flash
                .erase(addr, end)
                .await
                .map_err(|_| NrfFlashError::Flash)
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

    impl od_device_ble::AsyncBondSector for NrfFlashRegion<'_> {
        type Error = NrfFlashError;

        fn sector_count(&self) -> u8 {
            Self::BOND_SECTORS as u8
        }

        async fn read_bond_at(
            &mut self,
            sector: u8,
            offset: usize,
            buf: &mut [u8],
        ) -> Result<(), Self::Error> {
            NrfFlashRegion::read_bond_at(self, sector, offset, buf).await
        }

        async fn program_bond_at(
            &mut self,
            sector: u8,
            offset: usize,
            data: &[u8],
            allow_write: impl Fn() -> bool,
        ) -> Result<(), od_device_ble::ConfigCommitError> {
            NrfFlashRegion::program_bond_at(self, sector, offset, data, allow_write)
                .await
                .map_err(|err| match err {
                    NrfFlashError::Busy => od_device_ble::ConfigCommitError::Busy,
                    NrfFlashError::OutOfBounds | NrfFlashError::Flash => {
                        od_device_ble::ConfigCommitError::Failed
                    }
                })
        }

        async fn erase_bond_sector(
            &mut self,
            sector: u8,
            allow_write: impl Fn() -> bool,
        ) -> Result<(), od_device_ble::ConfigCommitError> {
            NrfFlashRegion::erase_bond_sector(self, sector, allow_write)
                .await
                .map_err(|err| match err {
                    NrfFlashError::Busy => od_device_ble::ConfigCommitError::Busy,
                    NrfFlashError::OutOfBounds | NrfFlashError::Flash => {
                        od_device_ble::ConfigCommitError::Failed
                    }
                })
        }
    }

    impl AsyncNorFlashRegion for NrfFlashRegion<'_> {
        type Error = NrfFlashError;

        fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
            if buf.is_empty() {
                return Ok(());
            }
            let addr = self.checked_addr(offset, buf.len())?;
            self.read_flash(addr, buf)
        }

        async fn write(&mut self, offset: u32, data: &[u8]) -> Result<(), Self::Error> {
            if data.is_empty() {
                return Ok(());
            }
            let mut addr = self.checked_addr(offset, data.len())?;
            let mut remaining = data;
            let mut scratch = [0; 4];
            let mut flash = self.flash.lock().await;
            while let Some(chunk) =
                od_device::storage::WordProgram::first(addr, remaining, &mut scratch)
            {
                flash
                    .write(chunk.address, chunk.bytes)
                    .await
                    .map_err(|_| NrfFlashError::Flash)?;
                addr += chunk.consumed as u32;
                remaining = &remaining[chunk.consumed..];
            }
            Ok(())
        }

        async fn erase_sector(&mut self, sector_index: u32) -> Result<(), Self::Error> {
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
            self.flash
                .lock()
                .await
                .erase(start, end)
                .await
                .map_err(|_| NrfFlashError::Flash)
        }
    }
}

pub mod adc {
    pub use hypnos_nrf::adc::*;
}

pub mod lpcomp {
    pub use hypnos_nrf::lpcomp::*;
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
    /// DLE 251 B + 2M PHY + 12 TX / 32 RX buffers + extended connection event length.
    pub const SDC_MEM_SIZE: usize = 24576;

    /// Target BLE connection event length (µs) so SoftDevice Controller can exchange
    /// multiple 251-byte PDUs per connection interval instead of closing at the 2.5 ms default.
    const SDC_EVENT_LENGTH_US: u32 = 15_000;

    /// TX LL ACL buffer count (matches `Firmware_Unified` `CONFIG_BT_CTLR_SDC_TX_PACKET_COUNT`).
    const SDC_TX_PACKET_COUNT: u8 = 12;

    /// RX LL ACL buffer count — sized to match `trouble-host`'s 32-packet pool so up to
    /// 64 full-MTU PDUs (~15 KB) can buffer asynchronously across SDC + host while
    /// `FlexDisplaySink::begin_frame()` wakes the panel on 2M PHY.
    const SDC_RX_PACKET_COUNT: u8 = 32;

    /// Read the factory-unique nRF52840 static random BLE address from `FICR.DEVICEADDR`
    /// in little-endian byte order with the top two bits of the MSB set (`0b11`) per
    /// Bluetooth Core Spec Vol 6 Part B §1.3.2.1.
    pub fn ficr_static_random_address() -> [u8; 6] {
        let ficr = embassy_nrf::pac::FICR;
        let lo = ficr.deviceaddr(0).read();
        let hi = ficr.deviceaddr(1).read();
        let mut addr = [
            lo as u8,
            (lo >> 8) as u8,
            (lo >> 16) as u8,
            (lo >> 24) as u8,
            hi as u8,
            ((hi >> 8) as u8) | 0xC0,
        ];
        // Ensure the random part is neither all-0 nor all-1.
        if addr[..5].iter().all(|&b| b == 0) && (addr[5] & 0x3F) == 0 {
            addr[0] = 1;
        }
        addr
    }

    /// Build a peripheral `SoftdeviceController` with 2M PHY, DLE, PHY update, and
    /// configured default TX power (clamped to nRF52840 `-40..=8 dBm`).
    pub fn build_peripheral_controller_with_tx_power<'d, const N: usize>(
        sdc_p: sdc::Peripherals<'d>,
        rng: &'d mut Rng<'d, Async>,
        mpsl: &'d MultiprotocolServiceLayer<'d>,
        mem: &'d mut sdc::Mem<N>,
        tx_power_dbm: i8,
    ) -> Result<SoftdeviceController<'d>, sdc::Error> {
        let clamped_dbm = tx_power_dbm.clamp(-40, 8);
        let controller = sdc::Builder::new()?
            .support_adv()
            .support_peripheral()
            .support_dle_peripheral()
            .support_le_2m_phy()
            .support_phy_update_peripheral()
            .adv_count(1)?
            .peripheral_count(1)?
            .buffer_cfg(
                DefaultPacketPool::MTU as u16,
                DefaultPacketPool::MTU as u16,
                SDC_TX_PACKET_COUNT,
                SDC_RX_PACKET_COUNT,
            )?
            .default_tx_power(clamped_dbm)?
            .build(sdc_p, rng, mpsl, mem)?;
        // Extend connection event length from the 2.5 ms default to 15 ms so multiple
        // full-MTU PDUs fit in each connection interval (preventing 1-packet/CI throttling).
        let event_len = sdc::raw::sdc_hci_cmd_vs_event_length_set_t {
            event_length_us: SDC_EVENT_LENGTH_US,
        };
        let _ = unsafe { sdc::raw::sdc_hci_cmd_vs_event_length_set(&event_len) };
        Ok(controller)
    }

    /// Build a peripheral `SoftdeviceController` with default `+8 dBm` TX power.
    pub fn build_peripheral_controller<'d, const N: usize>(
        sdc_p: sdc::Peripherals<'d>,
        rng: &'d mut Rng<'d, Async>,
        mpsl: &'d MultiprotocolServiceLayer<'d>,
        mem: &'d mut sdc::Mem<N>,
    ) -> Result<SoftdeviceController<'d>, sdc::Error> {
        build_peripheral_controller_with_tx_power(sdc_p, rng, mpsl, mem, 8)
    }
}
