//! Shared Nordic nRF52 platform primitives (power, NVMC storage,
//! SAADC battery, MPSL temperature, and SoftDevice Controller BLE setup).

#![no_std]

pub mod crypto;
pub mod hfclk;
#[cfg(feature = "ota")]
pub mod ota;
pub mod qspi;
pub mod timeslot_flash;

pub mod power {
    use embassy_nrf::config::{Config, DcdcConfig, HfclkSource, LfclkSource};
    use embassy_nrf::gpio::{Level, Output, OutputDrive, Pin};
    use embassy_nrf::interrupt::Priority;
    use embassy_nrf::pac;
    use embassy_nrf::pac::gpio::vals::{Dir, Drive, Input as InputBuf, Pull as PacPull, Sense};
    use embassy_nrf::pac::power::vals::Mainregstatus;
    use embassy_nrf::Peri;
    use embassy_time::Timer;
    use od_device::config::{ChargerConfig, PowerLatchMode, PowerRailConfig, SleepHoldPin};
    use od_device::flex_epd::{PanelPowerGate, PANEL_RAIL_WAKE_SETTLE_MS};
    use od_device::power::{
        plan_sleep_clocks, BleSleepClockChoice, BoardClocks, LowFreqClockDiscovery,
        RtcSlowClockChoice, SleepClockPlan, SleepPinPlan, XtalProbeOutcome,
    };

    /// Highest valid nRF52840 GPIO number (`P0.00..=P0.31` = `0..=31`, `P1.00..=P1.15` = `32..=47`).
    pub const NRF52840_MAX_PIN: u8 = 47;

    /// JEDEC Deep Power-Down opcode for external QSPI/SPI NOR flash (e.g., XIAO Sense `P25Q16H`).
    const JEDEC_CMD_DEEP_POWER_DOWN: u8 = 0xB9;

    /// Returns `true` when the nRF52840 is powered in high-voltage mode (`VDDH`,
    /// `POWER.MAINREGSTATUS == High`), indicating REG0 (`DCDCEN0`) is active.
    pub fn is_high_voltage_vddh() -> bool {
        pac::POWER.mainregstatus().read().mainregstatus() == Mainregstatus::High
    }

    /// Build a low-power `embassy_nrf::Config` with `DCDCEN` (`reg1`) enabled,
    /// caller-selected `DCDCEN0` (`reg0`), and interrupt priorities placed below
    /// `nrf-mpsl` / `nrf-802154` low-priority IRQs (`Priority::P4`).
    pub fn init_low_power_config_with_reg0(enable_reg0: bool) -> Config {
        let mut cfg = Config::default();
        cfg.dcdc = DcdcConfig {
            reg0: enable_reg0,
            reg0_voltage: None,
            reg1: true,
        };
        cfg.time_interrupt_priority = Priority::P5;
        cfg.gpiote_interrupt_priority = Priority::P5;
        cfg
    }

    /// Build a low-power `embassy_nrf::Config`, enabling `DCDCEN0` (`reg0`) only
    /// when `POWER.MAINREGSTATUS` reports high-voltage `VDDH` mode.
    pub fn init_low_power_config() -> Config {
        init_low_power_config_with_reg0(is_high_voltage_vddh())
    }

    /// Map an authoritative [`SleepClockPlan`] to `embassy_nrf::config::LfclkSource`.
    #[inline]
    pub const fn embassy_lfclk_source(plan: SleepClockPlan) -> LfclkSource {
        match plan.rtc_slow_clock {
            RtcSlowClockChoice::ExternalXtal32k => LfclkSource::ExternalXtal,
            RtcSlowClockChoice::InternalRc => LfclkSource::InternalRC,
        }
    }

    /// Probe the external 32.768 kHz LFCLK crystal (`LFXO` on `P0.00`/`P0.01`) with a
    /// bounded timeout *before* `embassy_nrf::init` runs (`OD-195`).
    ///
    /// `embassy_nrf::init` spins forever without a timeout when `LfclkSource::ExternalXtal`
    /// is requested on a board with an absent or faulty crystal. Probing here guarantees
    /// crystal-less boards fall back deterministically to `LFRC` (`InternalRC`).
    pub fn probe_lfclk_xtal(timeout_ms: u16) -> XtalProbeOutcome {
        let clk = pac::CLOCK;
        let stat = clk.lfclkstat().read();
        if stat.state() && stat.src() == pac::clock::vals::Lfclksrc::Xtal {
            return XtalProbeOutcome::Oscillating;
        }
        if stat.state() {
            clk.tasks_lfclkstop().write_value(1);
            // LFCLK stop completes within a few 64 MHz cycles.
            for _ in 0..1_000 {
                if !clk.lfclkstat().read().state() {
                    break;
                }
                cortex_m::asm::nop();
            }
        }
        clk.lfclksrc()
            .write(|w| w.set_src(pac::clock::vals::Lfclksrc::Xtal));
        clk.events_lfclkstarted().write_value(0);
        clk.tasks_lfclkstart().write_value(1);

        let wait_ms = timeout_ms.max(1);
        for _ in 0..wait_ms {
            if clk.events_lfclkstarted().read() != 0 {
                break;
            }
            // nRF52840 boots on 64 MHz HFINT: ~64,000 cycles per millisecond.
            cortex_m::asm::delay(64_000);
        }

        if clk.events_lfclkstarted().read() != 0
            && clk.lfclkstat().read().src() == pac::clock::vals::Lfclksrc::Xtal
        {
            XtalProbeOutcome::Oscillating
        } else {
            clk.tasks_lfclkstop().write_value(1);
            clk.events_lfclkstarted().write_value(0);
            clk.lfclksrc()
                .write(|w| w.set_src(pac::clock::vals::Lfclksrc::Rc));
            XtalProbeOutcome::TimedOut
        }
    }

    /// Detect the active nRF52840 LFCLK source from `CLOCK.LFCLKSTAT` (`OD-195`).
    pub fn detect_active_lfclk() -> XtalProbeOutcome {
        let stat = pac::CLOCK.lfclkstat().read();
        if stat.state() && stat.src() == pac::clock::vals::Lfclksrc::Xtal {
            XtalProbeOutcome::Oscillating
        } else {
            XtalProbeOutcome::TimedOut
        }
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

    /// Translate an authoritative [`SleepClockPlan`] into `nrf_mpsl`'s LFCLK configuration
    /// (`MPSL_CLOCK_LF_SRC_XTAL` vs `MPSL_CLOCK_LF_SRC_RC` with periodic calibration).
    pub const fn mpsl_lfclk_config(
        plan: SleepClockPlan,
        skip_wait_lfclk_started: bool,
    ) -> nrf_mpsl::raw::mpsl_clock_lfclk_cfg_t {
        match plan.ble_sleep_clock {
            BleSleepClockChoice::ExternalXtal32k { accuracy_ppm } => {
                nrf_mpsl::raw::mpsl_clock_lfclk_cfg_t {
                    source: nrf_mpsl::raw::MPSL_CLOCK_LF_SRC_XTAL as u8,
                    rc_ctiv: 0,
                    rc_temp_ctiv: 0,
                    accuracy_ppm,
                    skip_wait_lfclk_started,
                }
            }
            BleSleepClockChoice::InternalRc { .. } | BleSleepClockChoice::MainXtalDivided => {
                let accuracy_ppm = match plan.ble_sleep_clock {
                    BleSleepClockChoice::InternalRc { accuracy_ppm } => accuracy_ppm,
                    _ => plan.ble_sca_ppm,
                };
                // Nordic recommended LFRC calibration cadence: 16 * 0.25 s = 4 s interval,
                // calibrate every 2 intervals if temperature changed >= 0.5 C.
                nrf_mpsl::raw::mpsl_clock_lfclk_cfg_t {
                    source: nrf_mpsl::raw::MPSL_CLOCK_LF_SRC_RC as u8,
                    rc_ctiv: 16,
                    rc_temp_ctiv: 2,
                    accuracy_ppm,
                    skip_wait_lfclk_started,
                }
            }
        }
    }

    fn gpio_port_and_index(pin: u8) -> Option<(pac::gpio::Gpio, usize)> {
        if pin < 32 {
            Some((pac::P0, pin as usize))
        } else if pin <= NRF52840_MAX_PIN {
            Some((pac::P1, (pin - 32) as usize))
        } else {
            None
        }
    }

    /// Disconnect a GPIO input buffer and disable pull/sense (zero floating-pin leakage).
    pub fn disconnect_pin_input(pin: u8) {
        let Some((port, idx)) = gpio_port_and_index(pin) else {
            return;
        };
        port.pin_cnf(idx).write(|w| {
            w.set_dir(Dir::Input);
            w.set_input(InputBuf::Disconnect);
            w.set_pull(PacPull::Disabled);
            w.set_sense(Sense::Disabled);
        });
    }

    /// Connect a GPIO as a high-impedance input (used when restoring EPD `BUSY` after rail wake).
    pub fn connect_pin_input(pin: u8) {
        let Some((port, idx)) = gpio_port_and_index(pin) else {
            return;
        };
        port.pin_cnf(idx).write(|w| {
            w.set_dir(Dir::Input);
            w.set_input(InputBuf::Connect);
            w.set_pull(PacPull::Disabled);
            w.set_sense(Sense::Disabled);
        });
    }

    /// Drive an nRF52840 GPIO (`0..=47`) as a standard push-pull output at `high`.
    pub fn drive_pin_level(pin: u8, high: bool) {
        let Some((port, idx)) = gpio_port_and_index(pin) else {
            return;
        };
        let bit = 1u32 << idx;
        if high {
            port.outset().write(|w| w.0 = bit);
        } else {
            port.outclr().write(|w| w.0 = bit);
        }
        port.pin_cnf(idx).write(|w| {
            w.set_dir(Dir::Output);
            w.set_input(InputBuf::Disconnect);
            w.set_pull(PacPull::Disabled);
            w.set_drive(Drive::S0s1);
            w.set_sense(Sense::Disabled);
        });
    }

    /// Arm GPIO `DETECT`/`SENSE` wakeup on either `P0` (`0..32`) or `P1` (`32..48`)
    /// before entering System OFF.
    pub fn arm_gpio_sense_wake(pin: u8, active_low: bool) {
        let Some((port, idx)) = gpio_port_and_index(pin) else {
            return;
        };
        let sense = if active_low { Sense::Low } else { Sense::High };
        port.pin_cnf(idx).modify(|w| {
            w.set_dir(Dir::Input);
            w.set_input(InputBuf::Connect);
            w.set_sense(sense);
        });
    }

    /// Drive every configured `SystemConfig.sleep_hold_pins` entry to its target
    /// level before entering System OFF.
    pub fn apply_sleep_hold_pins(holds: &[Option<SleepHoldPin>]) {
        for hold in holds.iter().flatten() {
            drive_pin_level(hold.pin, hold.high);
        }
    }

    /// Release an external power-latch circuit (`HoldPin` or `Dff`) before System OFF.
    pub fn release_power_latch(mode: PowerLatchMode) {
        match mode {
            PowerLatchMode::None => {}
            PowerLatchMode::HoldPin { enable_pin, .. } => {
                drive_pin_level(enable_pin, false);
            }
            PowerLatchMode::Dff {
                data_pin,
                clock_pin,
            } => {
                // Clock D=0 into a rising-edge D-flip-flop (e.g., 74AHC1G79).
                drive_pin_level(data_pin, false);
                drive_pin_level(clock_pin, false);
                cortex_m::asm::delay(640); // ~10 µs at 64 MHz
                drive_pin_level(clock_pin, true);
                cortex_m::asm::delay(640);
                drive_pin_level(clock_pin, false);
            }
        }
    }

    /// Disconnect input buffers and disable pulls/sense on every nRF52840 GPIO not
    /// present in `retained_mask` to eliminate floating-pin leakage in System OFF.
    pub fn disconnect_unused_gpio_buffers(retained_mask: u64) {
        for pin in 0..=NRF52840_MAX_PIN {
            if (retained_mask & (1u64 << pin)) != 0 {
                continue;
            }
            if let Some((port, idx)) = gpio_port_and_index(pin) {
                port.pin_cnf(idx).write(|w| {
                    w.set_dir(Dir::Input);
                    w.set_input(InputBuf::Disconnect);
                    w.set_pull(PacPull::Disabled);
                    w.set_sense(Sense::Disabled);
                });
            }
        }
    }

    /// Issue JEDEC Deep Power-Down (`0xB9`) to an external SPI/QSPI NOR flash
    /// (such as the `P25Q16H` on Seeed XIAO nRF52840 Sense) and park `CSN` HIGH.
    ///
    /// Pass `csn` in `extra_preserved_pins` when calling `enter_system_off_with_plan`
    /// so `CSN` stays driven HIGH through System OFF.
    pub fn qspi_flash_deep_power_down(
        sck: u8,
        csn: u8,
        io0_mosi: u8,
        io1_miso: u8,
        io2_wp: u8,
        io3_hold: u8,
    ) {
        drive_pin_level(csn, true);
        drive_pin_level(sck, false);
        drive_pin_level(io0_mosi, false);
        drive_pin_level(io2_wp, true);
        drive_pin_level(io3_hold, true);
        if let Some((port, idx)) = gpio_port_and_index(io1_miso) {
            port.pin_cnf(idx).write(|w| {
                w.set_dir(Dir::Input);
                w.set_input(InputBuf::Disconnect);
                w.set_pull(PacPull::Disabled);
                w.set_sense(Sense::Disabled);
            });
        }
        cortex_m::asm::delay(64);
        drive_pin_level(csn, false);
        for bit in (0..8).rev() {
            let high = ((JEDEC_CMD_DEEP_POWER_DOWN >> bit) & 1) != 0;
            drive_pin_level(io0_mosi, high);
            cortex_m::asm::delay(16);
            drive_pin_level(sck, true);
            cortex_m::asm::delay(16);
            drive_pin_level(sck, false);
        }
        cortex_m::asm::delay(16);
        drive_pin_level(csn, true);
        // tDP <= 3 µs on P25Q16H.
        cortex_m::asm::delay(320);
    }

    /// Execute a hardware-agnostic [`SleepPinPlan`] and enter nRF52840 System OFF
    /// inside an interrupt-free critical section.
    ///
    /// Returns immediately without sleeping if USB VBUS is present or if `plan` has
    /// no wake source / power latch configured.
    pub fn enter_system_off_with_plan(plan: &SleepPinPlan, extra_preserved_pins: &[u8]) {
        cortex_m::interrupt::free(|_| {
            if usb_vbus_present() || !plan.can_enter_deep_sleep() {
                return;
            }
            if let Some(rail) = plan.power_rail {
                drive_pin_level(rail.pin, rail.active_low);
            }
            apply_sleep_hold_pins(&plan.sleep_holds[..plan.sleep_hold_count]);
            for input in plan.wake_inputs[..plan.wake_input_count].iter().flatten() {
                arm_gpio_sense_wake(input.pin, input.inverted);
            }
            release_power_latch(plan.power_latch);
            disconnect_unused_gpio_buffers(plan.retained_pin_mask(extra_preserved_pins));
            enter_system_off();
        });
    }

    /// Drive the config-resolved charger enable / `HICHG` pin (`PowerOption.charge_enable_pin`)
    /// to its active level when configured.
    pub fn apply_charger_enable(cfg: ChargerConfig) {
        if let Some(en) = cfg.enable {
            drive_pin_level(en.pin, !en.active_low);
        }
    }

    /// Sample the config-resolved charger status pin (`PowerOption.charge_state_pin`) on demand.
    ///
    /// Connects the input buffer + matching pull resistor only during the brief read when
    /// `usb_powered` is `true`, then disconnects the buffer/pull so there is zero steady-state
    /// leakage on battery or while charging.
    pub fn read_charge_state(cfg: ChargerConfig, usb_powered: bool) -> Option<bool> {
        let st = cfg.state?;
        let (port, idx) = gpio_port_and_index(st.pin)?;
        if !usb_powered {
            port.pin_cnf(idx).write(|w| {
                w.set_dir(Dir::Input);
                w.set_input(InputBuf::Disconnect);
                w.set_pull(PacPull::Disabled);
                w.set_sense(Sense::Disabled);
            });
            return Some(false);
        }
        let pull = if st.active_low {
            PacPull::Pullup
        } else {
            PacPull::Pulldown
        };
        port.pin_cnf(idx).write(|w| {
            w.set_dir(Dir::Input);
            w.set_input(InputBuf::Connect);
            w.set_pull(pull);
            w.set_sense(Sense::Disabled);
        });
        cortex_m::asm::delay(640); // ~10 µs pull settle at 64 MHz
        let high = (port.in_().read().0 & (1u32 << idx)) != 0;
        port.pin_cnf(idx).write(|w| {
            w.set_dir(Dir::Input);
            w.set_input(InputBuf::Disconnect);
            w.set_pull(PacPull::Disabled);
            w.set_sense(Sense::Disabled);
        });
        Some(if st.active_low { !high } else { high })
    }

    /// One-shot hardware register audit of nRF52840 peripherals that can leak
    /// steady-state current in System ON idle.
    ///
    /// Reads `QSPI`, `SPIM0..3`, `SAADC`, `UARTE0..1`, `TWIM0..1`,
    /// `GPIOTE.CONFIG[0..7]` (`Event` mode), `USBD` (when off-VBUS),
    /// `POWER.DCDCEN`, and `CLOCK.HFCLKSTAT` (Xtal running off-VBUS).
    /// Zero ongoing power cost (no timers, tasks, or peripheral wakes).
    pub fn audit_idle_peripherals() -> od_device::power::IdleAuditReport {
        use od_device::power::{IdleAuditReport, IdleLeakFlags};

        let mut leaks = IdleLeakFlags::default();
        let mut detail: u32 = 0;

        if pac::QSPI.enable().read().0 != 0 {
            leaks |= IdleLeakFlags::EXT_FLASH;
            detail |= 1 << 0;
        }
        let spims = [
            pac::SPIM0.enable().read().0,
            pac::SPIM1.enable().read().0,
            pac::SPIM2.enable().read().0,
            pac::SPIM3.enable().read().0,
        ];
        for (i, en) in spims.into_iter().enumerate() {
            if en != 0 {
                leaks |= IdleLeakFlags::EPD_SPI;
                detail |= 1 << (1 + i);
            }
        }
        if pac::SAADC.enable().read().0 != 0 {
            leaks |= IdleLeakFlags::ADC;
            detail |= 1 << 5;
        }
        if pac::UARTE0.enable().read().0 != 0 {
            leaks |= IdleLeakFlags::AUX_BUS;
            detail |= 1 << 6;
        }
        if pac::UARTE1.enable().read().0 != 0 {
            leaks |= IdleLeakFlags::AUX_BUS;
            detail |= 1 << 7;
        }
        if pac::TWIM0.enable().read().0 != 0 {
            leaks |= IdleLeakFlags::AUX_BUS;
            detail |= 1 << 8;
        }
        if pac::TWIM1.enable().read().0 != 0 {
            leaks |= IdleLeakFlags::AUX_BUS;
            detail |= 1 << 9;
        }
        let mut ch = 0usize;
        while ch < 8 {
            // GPIOTE.CONFIG[n].MODE bits 1:0 == 1 => Event (high-accuracy IN[n]).
            if (pac::GPIOTE.config(ch).read().0 & 0x3) == 1 {
                leaks |= IdleLeakFlags::GPIO_HIGH_ACC;
                detail |= 1 << (10 + ch);
            }
            ch += 1;
        }
        let vbus = usb_vbus_present();
        if !vbus && pac::USBD.enable().read().0 != 0 {
            leaks |= IdleLeakFlags::USB_OFF_VBUS;
            detail |= 1 << 18;
        }
        if (pac::POWER.dcdcen().read().0 & 1) == 0 {
            leaks |= IdleLeakFlags::DCDC_OFF;
            detail |= 1 << 19;
        }
        let hf = pac::CLOCK.hfclkstat().read().0;
        // Bit 16 = STATE (Running), Bit 0 = SRC (1 = Xtal).
        if !vbus && (hf & (1 << 16)) != 0 && (hf & 1) != 0 {
            leaks |= IdleLeakFlags::HF_CLOCK;
            detail |= 1 << 20;
        }

        IdleAuditReport {
            leaks,
            raw_detail: detail,
        }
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
                Timer::after_millis(1).await;
                drive_pin_level(rail.pin, rail.active_low);
                self.powered = false;
            }
            self.hfclk = None;
        }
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
        pac::POWER.usbregstatus().read().vbusdetect()
    }

    /// Disable RAM retention across all 9 nRF52840 RAM blocks before System OFF.
    /// System OFF always wakes via a full chip reset, so retaining RAM wastes ~1.5–2 µA.
    pub fn disable_system_off_ram_retention() {
        // Bits 16..22 are S0RETENTION..S5RETENTION in POWER.RAM[n].POWERCLR.
        const RAM_RETENTION_MASK: u32 = 0x003F_0000;
        for block in 0..9 {
            pac::POWER
                .ram(block)
                .powerclr()
                .write(|w| w.0 = RAM_RETENTION_MASK);
        }
    }

    /// Enter nRF52840 System OFF deep sleep (~0.4 µA with RAM retention disabled). Does not return.
    pub fn enter_system_off() -> ! {
        disable_system_off_ram_retention();
        embassy_nrf::power::set_system_off();
        loop {
            cortex_m::asm::wfe();
        }
    }

    /// Trigger a clean Cortex-M software system reset (`SCB->AIRCR.SYSRESETREQ`).
    pub fn reboot() -> ! {
        cortex_m::peripheral::SCB::sys_reset()
    }

    /// Adafruit/Seeed nRF52 UF2 bootloader magic value (`DFU_MAGIC_UF2_RESET`).
    const DFU_MAGIC_UF2_RESET: u8 = 0x57;

    /// Write `DFU_MAGIC_UF2_RESET` (`0x57`) to `POWER.GPREGRET` and reset into the
    /// UF2 mass-storage bootloader (`XIAO-BOOT`) without touching the physical reset button.
    pub fn enter_uf2_bootloader() -> ! {
        pac::POWER
            .gpregret()
            .write(|w| w.set_gpregret(DFU_MAGIC_UF2_RESET));
        reboot()
    }
}

pub mod storage {
    use crate::timeslot_flash::TimeslotFlash;
    use embassy_nrf::nvmc::FLASH_SIZE;
    use embassy_sync::blocking_mutex::raw::NoopRawMutex;
    use embassy_sync::mutex::Mutex;
    use od_device::storage::{AsyncNorFlashRegion, SECTOR_SIZE, STORE_SECTORS};

    /// `od_device::storage::AsyncNorFlashRegion` backed by [`TimeslotFlash`].
    ///
    /// Executes erases and writes inside MPSL radio timeslots so active BLE connections
    /// remain serviced, and handles 4-byte NVMC alignment with erased-bit padding for
    /// unaligned/sub-word writes (such as 1-byte `BootLog` entries).
    pub struct NrfFlashRegion<'d> {
        flash: &'d SharedFlash,
        base_offset: u32,
    }

    /// The one [`TimeslotFlash`] (it can only be taken once) shared by config storage and the
    /// OTA staging writer. Everything runs on one executor thread, so no critical section needed.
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

        /// Create a 3-sector (`12 KiB`) config flash region starting at `reserved.start`.
        /// Two adjacent 4 KiB bond sectors (`8 KiB`, A/B copy-forward) are reserved at
        /// `reserved.start + 12 KiB .. reserved.start + 20 KiB`.
        /// Validates the entire reserved range before permitting an erase.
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

        /// Read bytes from bond sector `sector` (`0` or `1`) at `offset`.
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

        /// Reads do not need a radio timeslot; fail instead of waiting if a write holds the flash.
        fn read_flash(&mut self, addr: u32, buf: &mut [u8]) -> Result<(), NrfFlashError> {
            let mut flash = self.flash.try_lock().map_err(|_| NrfFlashError::Flash)?;
            flash.read(addr, buf).map_err(|_| NrfFlashError::Flash)
        }

        /// Program 4-byte-aligned `data` into bond sector `sector` at `offset` WITHOUT erasing.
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

        /// Erase bond sector `sector` (`0` or `1`) completely to `0xFF` inside MPSL radio timeslots.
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
            // Each Flash::write opens a session. Let MPSL split a contiguous
            // payload across timeslots instead of opening one session per word.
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
    use embassy_nrf::gpio::{Level, Output};
    use embassy_nrf::pac;
    use embassy_nrf::pac::saadc::vals::Psel;
    use embassy_nrf::saadc::Saadc;
    use embassy_time::{Duration, Timer};
    use od_device::power::{DormantPeripheral, PeripheralDormancy};

    /// Number of SAADC samples averaged per battery reading.
    pub const SAADC_AVG_SAMPLES: usize = 8;

    /// Single-channel `Saadc` paired with its configured `CH[0].PSELP` input so
    /// [`SaadcDormancy`] can disconnect `PSELP = Nc` alongside `ENABLE = 0`
    /// while dormant and restore it on wake.
    pub struct ConfiguredSaadc<'d> {
        inner: Saadc<'d, 1>,
        pselp: Psel,
    }

    impl<'d> ConfiguredSaadc<'d> {
        pub fn new(inner: Saadc<'d, 1>) -> Self {
            let pselp = pac::SAADC.ch(0).pselp().read().pselp();
            Self { inner, pselp }
        }
    }

    /// nRF52840 SAADC dormancy hooks for [`DormantPeripheral`].
    pub struct SaadcDormancy;

    impl<'d> PeripheralDormancy<ConfiguredSaadc<'d>> for SaadcDormancy {
        fn enter_dormant(saadc: &mut ConfiguredSaadc<'d>) {
            let r = pac::SAADC;
            let cur = r.ch(0).pselp().read().pselp();
            if cur != Psel::Nc {
                saadc.pselp = cur;
            }
            r.ch(0).pselp().write(|w| w.set_pselp(Psel::Nc));
            r.enable().write(|w| w.set_enable(false));
        }

        fn wake(saadc: &mut ConfiguredSaadc<'d>) {
            let r = pac::SAADC;
            r.ch(0).pselp().write(|w| w.set_pselp(saadc.pselp));
            r.enable().write(|w| w.set_enable(true));
        }
    }

    /// Single-channel `Saadc` kept disabled (`SAADC.ENABLE = 0`, `CH[0].PSELP = Nc`)
    /// between readings.
    pub type DormantSaadc<'d> = DormantPeripheral<ConfiguredSaadc<'d>, SaadcDormancy>;

    /// Wrap an initialized 1-channel [`Saadc`] in a [`DormantSaadc`] that
    /// immediately disables `SAADC` and disconnects `CH[0].PSELP`.
    pub fn new_dormant_saadc(saadc: Saadc<'_, 1>) -> DormantSaadc<'_> {
        DormantSaadc::new(ConfiguredSaadc::new(saadc))
    }

    /// Initialize a 1-channel [`Saadc`] and immediately wrap it in a
    /// [`DormantSaadc`] so board crates never hold a raw active `Saadc`.
    pub fn init_dormant_saadc<'d, I>(
        saadc: embassy_nrf::Peri<'d, embassy_nrf::peripherals::SAADC>,
        irq: I,
        config: embassy_nrf::saadc::Config,
        channel_configs: [embassy_nrf::saadc::ChannelConfig<'d>; 1],
    ) -> DormantSaadc<'d>
    where
        I: embassy_nrf::interrupt::typelevel::Binding<
                embassy_nrf::interrupt::typelevel::SAADC,
                embassy_nrf::saadc::InterruptHandler,
            > + 'd,
    {
        new_dormant_saadc(Saadc::new(saadc, irq, config, channel_configs))
    }

    /// Map an nRF52840 GPIO pin number (`0..=47`) to its SAADC/LPCOMP analog
    /// channel index (`AIN0..=AIN7`), or `None` if the pin is not an analog input.
    pub const fn pin_to_ain(pin: u8) -> Option<u8> {
        match pin {
            2 => Some(0),  // P0.02 = AIN0
            3 => Some(1),  // P0.03 = AIN1
            4 => Some(2),  // P0.04 = AIN2
            5 => Some(3),  // P0.05 = AIN3
            28 => Some(4), // P0.28 = AIN4
            29 => Some(5), // P0.29 = AIN5
            30 => Some(6), // P0.30 = AIN6
            31 => Some(7), // P0.31 = AIN7
            _ => None,
        }
    }

    /// Convert a 12-bit SAADC sample (0..=4095) with `GAIN1_6` + internal `0.6 V`
    /// reference (`3.6 V` full-scale) into millivolts (works for both external pins
    /// and internal `VddInput`).
    pub const fn raw_12bit_gain1_6_to_mv(raw: i16) -> u16 {
        if raw <= 0 {
            return 0;
        }
        ((raw as u32) * 3600 / 4096) as u16
    }

    /// Sample a 1-channel [`DormantSaadc`] `SAADC_AVG_SAMPLES` times and return averaged mV.
    pub async fn read_pin_mv(saadc: &mut DormantSaadc<'_>) -> u16 {
        let mut active = saadc.acquire();
        let mut sum: i32 = 0;
        let mut buf = [0i16; 1];
        for _ in 0..SAADC_AVG_SAMPLES {
            active.inner.sample(&mut buf).await;
            sum = sum.saturating_add(i32::from(buf[0].max(0)));
        }
        raw_12bit_gain1_6_to_mv((sum / SAADC_AVG_SAMPLES as i32) as i16)
    }

    /// Enable a switched battery divider (`battery_sense_enable_pin`), wait 10 ms for
    /// settling, sample SAADC, and disable the divider again to avoid quiescent bleed.
    pub async fn read_pin_mv_with_enable(
        saadc: &mut DormantSaadc<'_>,
        enable_pin: &mut Output<'_>,
        enable_inverted: bool,
    ) -> u16 {
        let (on, off) = if enable_inverted {
            (Level::Low, Level::High)
        } else {
            (Level::High, Level::Low)
        };
        enable_pin.set_level(on);
        Timer::after(Duration::from_millis(10)).await;
        let mv = read_pin_mv(saadc).await;
        enable_pin.set_level(off);
        mv
    }

    /// Sample a 1-channel [`DormantSaadc`] with an optional switched divider enable pin.
    pub async fn read_pin_mv_with_optional_enable(
        saadc: &mut DormantSaadc<'_>,
        enable_pin: Option<&mut Output<'_>>,
        enable_inverted: bool,
    ) -> u16 {
        match enable_pin {
            Some(en) => read_pin_mv_with_enable(saadc, en, enable_inverted).await,
            None => read_pin_mv(saadc).await,
        }
    }
}

pub mod lpcomp {
    use core::future::poll_fn;
    use core::task::Poll;

    use embassy_nrf::interrupt::typelevel::{Binding, Handler, Interrupt, COMP_LPCOMP};
    use embassy_nrf::pac;
    use embassy_nrf::pac::lpcomp::vals::{Anadetect, Enable, PselPsel, Refsel};
    use embassy_sync::waitqueue::AtomicWaker;
    use od_device::power::AnalogWakeTrigger;

    use crate::adc::pin_to_ain;

    static LPCOMP_WAKER: AtomicWaker = AtomicWaker::new();

    /// Interrupt handler for nRF52840 `COMP_LPCOMP` downward-crossing wake events.
    pub struct InterruptHandler {
        _private: (),
    }

    impl Handler<COMP_LPCOMP> for InterruptHandler {
        unsafe fn on_interrupt() {
            let lp = pac::LPCOMP;
            if lp.events_down().read() != 0 {
                lp.intenclr().write(|w| w.set_down(true));
                LPCOMP_WAKER.wake();
            }
        }
    }

    /// Low-power analog comparator (`~0.5 µA`) wake trigger for resistor-ladder
    /// button inputs in both System ON and System OFF sleep.
    pub struct LpcompWake {
        ain: u8,
        refsel: Refsel,
    }

    impl LpcompWake {
        /// Create an `LPCOMP` wake trigger on `pin` (must be `AIN0..=AIN7`) with the
        /// requested reference threshold (e.g., `Refsel::Ref78vdd` ≈ 2.89 V at 3.3 V).
        pub fn new_for_pin(
            pin: u8,
            refsel: Refsel,
            _irq: impl Binding<COMP_LPCOMP, InterruptHandler>,
        ) -> Option<Self> {
            let ain = pin_to_ain(pin)?;
            COMP_LPCOMP::unpend();
            unsafe { COMP_LPCOMP::enable() };
            Some(Self { ain, refsel })
        }

        /// Create an `LPCOMP` wake trigger configured for resistor-ladder button
        /// wake (`REFSEL = 7/8 VDD`, `ANADETECT = Down`, 50 mV hysteresis).
        pub fn new_ladder_default(
            pin: u8,
            irq: impl Binding<COMP_LPCOMP, InterruptHandler>,
        ) -> Option<Self> {
            Self::new_for_pin(pin, Refsel::Ref78vdd, irq)
        }

        fn start_configured(&self) {
            let lp = pac::LPCOMP;
            lp.enable().write(|w| w.set_enable(Enable::Disabled));
            lp.psel()
                .write(|w| w.set_psel(PselPsel::from_bits(self.ain)));
            lp.refsel().write(|w| w.set_refsel(self.refsel));
            lp.anadetect().write(|w| w.set_anadetect(Anadetect::Down));
            lp.hyst().write(|w| w.set_hyst(true));
            lp.events_ready().write_value(0);
            lp.events_down().write_value(0);
            lp.enable().write(|w| w.set_enable(Enable::Enabled));
            lp.tasks_start().write_value(1);
            while lp.events_ready().read() == 0 {
                core::hint::spin_loop();
            }
            lp.events_down().write_value(0);
        }

        /// Stop and disable `LPCOMP` (e.g. before sampling the same pin with `SAADC`).
        pub fn stop(&mut self) {
            let lp = pac::LPCOMP;
            lp.intenclr().write(|w| w.set_down(true));
            lp.tasks_stop().write_value(1);
            lp.enable().write(|w| w.set_enable(Enable::Disabled));
        }
    }

    impl AnalogWakeTrigger for LpcompWake {
        async fn wait_for_trigger(&mut self) {
            self.start_configured();
            let lp = pac::LPCOMP;
            poll_fn(|cx| {
                LPCOMP_WAKER.register(cx.waker());
                if lp.events_down().read() != 0 {
                    lp.events_down().write_value(0);
                    lp.intenclr().write(|w| w.set_down(true));
                    return Poll::Ready(());
                }
                lp.intenset().write(|w| w.set_down(true));
                if lp.events_down().read() != 0 {
                    lp.events_down().write_value(0);
                    lp.intenclr().write(|w| w.set_down(true));
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
            .await;
        }

        fn arm_deep_sleep_wake(&mut self) {
            self.start_configured();
            // Leave LPCOMP enabled with ANADETECT=Down for ~0.5 µA System OFF wake.
            pac::LPCOMP.intenclr().write(|w| w.set_down(true));
        }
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
