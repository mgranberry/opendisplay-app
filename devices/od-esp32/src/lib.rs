#![no_std]

//! Shared ESP32 platform layer for OpenDisplay devices (`od-esp32`).

pub mod crypto;

pub mod power {
    use embassy_time::Timer as EmbassyTimer;
    use esp_hal::clock::{
        ll::{rtc_slow_clk_config, BleLpClkConfig, ClockTree, RtcSlowClkConfig},
        ClockConfig, CpuClock,
    };
    use esp_hal::gpio::{Event, Input, Level, Output, OutputConfig, OutputPin, Pull, WakeupConfig};
    use esp_hal::peripherals::{GPIO, LPWR};
    use esp_hal::rtc_cntl::{
        sleep::{LowPower, RtcSleepConfig},
        CpuRetentionStorage,
    };
    use esp_hal::time::{Duration, Instant};
    use esp_hal::timer::timg::Timer;
    use esp_rtos::sleep::DeepSleep;
    use od_device::config::{
        ChargerConfig, InputPull, PowerLatchMode, PowerRailConfig, SleepHoldPin,
    };
    use od_device::flex_epd::{PanelPowerGate, PANEL_RAIL_WAKE_SETTLE_MS};
    use od_device::power::{
        plan_sleep_clocks, resolve_boot_clocks, validate_boot_retention, BleSleepClockChoice,
        BoardClocks, BootRetentionStatus, LowFreqClockDiscovery, RestoredClockState,
        RtcClockRetention, RtcWordStorage, SleepClockPlan, SleepClockState, SleepPinPlan,
        XtalProbeOutcome, RTC_CLOCK_RETENTION_WORDS,
    };
    use od_device::rtc_margin::{
        Estimator, Policy as RtcMarginPolicy, RtcMarginRetention, RTC_MARGIN_RETENTION_WORDS,
    };

    /// Highest valid ESP32-C3 GPIO number (`GPIO0..=GPIO21`).
    pub const ESP32C3_MAX_PIN: u8 = 21;

    /// Convert hardware-agnostic [`InputPull`] to `esp_hal::gpio::Pull`.
    pub const fn to_esp_pull(pull: InputPull) -> Pull {
        match pull {
            InputPull::None => Pull::None,
            InputPull::Up => Pull::Up,
            InputPull::Down => Pull::Down,
        }
    }

    #[esp_hal::ram(reclaimed, unstable(zeroed))]
    static CPU_RETENTION: CpuRetentionStorage = CpuRetentionStorage::new();

    /// 16-byte (`[u32; 4]`) RTC fast persistent clock snapshot (`OD-195`) surviving
    /// deep-sleep cycles and soft resets via `RtcRetentionSlot` (shared magic + independent
    /// checksum + torn-write commit protocol).
    #[esp_hal::ram(unstable(rtc_fast, persistent))]
    static mut RTC_CLOCK_RETENTION: [u32; RTC_CLOCK_RETENTION_WORDS] =
        [0; RTC_CLOCK_RETENTION_WORDS];

    /// 84-byte (`[u32; 21]`) RTC fast persistent RC-margin histogram snapshot (`OD-195`) so the
    /// calibration estimator wakes in a warm state across timed deep-sleep cycles.
    #[esp_hal::ram(unstable(rtc_fast, persistent))]
    static mut RTC_MARGIN_RETENTION: [u32; RTC_MARGIN_RETENTION_WORDS] =
        [0; RTC_MARGIN_RETENTION_WORDS];

    /// Thin ESP32 `RTC_FAST` volatile word-array adapter implementing
    /// [`od_device::power::RtcWordStorage`] (`OD-195`). All framing, magic/checksum
    /// validation, and torn-write commit sequencing live in `od-device`.
    struct EspRtcFastWords<const TOTAL: usize>(*mut u32);

    impl<const TOTAL: usize> RtcWordStorage<TOTAL> for EspRtcFastWords<TOTAL> {
        #[inline]
        fn read_words(&self) -> [u32; TOTAL] {
            let mut words = [0u32; TOTAL];
            let mut i = 0usize;
            while i < TOTAL {
                // SAFETY: `i < TOTAL`; single-core RISC-V volatile word read without
                // forming Rust references to the backing `static mut`.
                words[i] = unsafe { self.0.add(i).read_volatile() };
                i += 1;
            }
            words
        }

        #[inline]
        fn write_word(&mut self, index: usize, value: u32) {
            debug_assert!(index < TOTAL);
            // SAFETY: `index < TOTAL`; single-core RISC-V volatile word write.
            unsafe { self.0.add(index).write_volatile(value) };
        }
    }

    #[inline]
    fn clock_rtc_slot() -> EspRtcFastWords<RTC_CLOCK_RETENTION_WORDS> {
        EspRtcFastWords(core::ptr::addr_of_mut!(RTC_CLOCK_RETENTION).cast::<u32>())
    }

    #[inline]
    fn margin_rtc_slot() -> EspRtcFastWords<RTC_MARGIN_RETENTION_WORDS> {
        EspRtcFastWords(core::ptr::addr_of_mut!(RTC_MARGIN_RETENTION).cast::<u32>())
    }

    /// Read and validate the retained sleep-clock snapshot from RTC fast persistent RAM.
    pub fn load_retained_clock_state() -> Option<RestoredClockState> {
        RtcClockRetention::load_from(&clock_rtc_slot())
    }

    /// Persist the active sleep-clock plan and optional calibrated Q19 RC period in RTC
    /// fast persistent RAM via `od-device`'s torn-write-safe commit state machine.
    pub fn save_retained_clock_state(plan: SleepClockPlan, last_rc_period_q19: Option<u32>) {
        RtcClockRetention::save_to(&mut clock_rtc_slot(), plan, last_rc_period_q19);
    }

    /// Read and validate the retained [`Estimator`] RC-margin histogram from RTC fast RAM.
    pub fn load_retained_margin_estimator(policy: RtcMarginPolicy) -> Option<Estimator> {
        RtcMarginRetention::load_from(&margin_rtc_slot(), policy)
    }

    /// Persist `estimator`'s RC-margin histogram into RTC fast persistent RAM via
    /// `od-device`'s torn-write-safe commit state machine.
    pub fn save_retained_margin_estimator(estimator: &Estimator) {
        RtcMarginRetention::save_to(&mut margin_rtc_slot(), estimator);
    }

    /// Validate all registered RTC_FAST retention slots on boot through `od-device`.
    pub fn validate_rtc_retention_on_boot(policy: RtcMarginPolicy) -> BootRetentionStatus {
        validate_boot_retention(&clock_rtc_slot(), &margin_rtc_slot(), policy)
    }

    /// Build a low-power ESP32-C3 [`ClockConfig`] for an authoritative [`SleepClockPlan`].
    pub fn low_power_clock_config_for_plan(plan: SleepClockPlan) -> ClockConfig {
        let mut cfg = ClockConfig::from(CpuClock::max());
        #[cfg(feature = "xtal32k")]
        if plan.is_external_xtal() {
            cfg.rtc_slow_clk = Some(RtcSlowClkConfig::Xtal32k);
            cfg.ble_lp_clk = Some(BleLpClkConfig::RtcSlow);
            return cfg;
        }
        cfg.rtc_slow_clk = Some(RtcSlowClkConfig::RcSlow);
        cfg.ble_lp_clk = Some(match plan.ble_sleep_clock {
            BleSleepClockChoice::MainXtalDivided => BleLpClkConfig::Xtal,
            BleSleepClockChoice::ExternalXtal32k { .. }
            | BleSleepClockChoice::InternalRc { .. } => BleLpClkConfig::RtcSlow,
        });
        cfg
    }

    /// Build a low-power ESP32-C3 clock configuration using `CpuClock::max()` when active and
    /// `BleLpClkConfig::Xtal` for accurate BLE modem-sleep timing on boards without a 32.768 kHz crystal.
    pub fn low_power_clock_config() -> ClockConfig {
        let plan = plan_sleep_clocks(
            BoardClocks {
                lfclk: LowFreqClockDiscovery::InternalRcOnly { accuracy_ppm: 500 },
                hf_xtal_ble_lp_fallback: true,
            },
            XtalProbeOutcome::Skipped,
        );
        low_power_clock_config_for_plan(plan)
    }

    /// Verify via `TIMG0`'s RTC calibration counter whether `XTAL32K` is oscillating
    /// in-band (~32.768 kHz against the 40 MHz main crystal) within `timeout_ms`.
    #[cfg(feature = "xtal32k")]
    fn verify_xtal32k_oscillating(timeout_ms: u16) -> bool {
        use esp_hal::peripherals::TIMG0;
        // 8 slow-clock cycles at 32.768 kHz = ~244 us = ~9,765 ticks of 40 MHz XTAL_CLK.
        // Accept +/- ~20% (7,800..=11,800) to reject dead/floating or 136 kHz RC clocks.
        const CAL_CYCLES: u16 = 8;
        const MIN_XTAL_TICKS: u32 = 7_800;
        const MAX_XTAL_TICKS: u32 = 11_800;

        let timg0 = TIMG0::regs();
        timg0.rtccalicfg2().reset();
        timg0.rtccalicfg().modify(|_, w| unsafe {
            w.rtc_cali_start_cycling().clear_bit();
            w.rtc_cali_clk_sel().bits(2); // 2 = XTAL32K_CLK
            w.rtc_cali_max().bits(CAL_CYCLES);
            w.rtc_cali_start().clear_bit()
        });
        timg0
            .rtccalicfg()
            .modify(|_, w| w.rtc_cali_start().set_bit());

        let wait_us = u32::from(timeout_ms.max(1)).saturating_mul(1_000);
        let mut elapsed_us = 0u32;
        while !timg0.rtccalicfg().read().rtc_cali_rdy().bit_is_set() {
            if elapsed_us >= wait_us {
                timg0
                    .rtccalicfg()
                    .modify(|_, w| w.rtc_cali_start().clear_bit());
                return false;
            }
            esp_rom_sys::rom::ets_delay_us(50);
            elapsed_us = elapsed_us.saturating_add(50);
        }
        let ticks = timg0.rtccalicfg1().read().rtc_cali_value().bits();
        (MIN_XTAL_TICKS..=MAX_XTAL_TICKS).contains(&ticks)
    }

    /// Detect whether `esp-hal`'s active clock tree is running `RTC_SLOW_CLK` from an
    /// oscillating external 32.768 kHz crystal (`XTAL32K`, `LPWR.CLK_CONF.ANA_CLK_RTC_SEL == 1`).
    pub fn detect_clock_tree_xtal32k(hw: BoardClocks) -> XtalProbeOutcome {
        let probe_timeout_ms = match hw.lfclk {
            LowFreqClockDiscovery::InternalRcOnly { .. } => return XtalProbeOutcome::Skipped,
            LowFreqClockDiscovery::ProbeExternalXtal32k {
                probe_timeout_ms, ..
            } => probe_timeout_ms,
        };
        let _ = probe_timeout_ms;
        let tree_is_rc = ClockTree::with(|clocks| {
            matches!(
                rtc_slow_clk_config(clocks),
                Some(RtcSlowClkConfig::RcSlow | RtcSlowClkConfig::RcFast)
            )
        });
        let hw_xtal32k_selected = LPWR::regs().clk_conf().read().ana_clk_rtc_sel().bits() == 1;
        if !tree_is_rc && hw_xtal32k_selected {
            #[cfg(feature = "xtal32k")]
            if !verify_xtal32k_oscillating(probe_timeout_ms) {
                // Reconfigure through `ClockTree` so `rtc_slow_clk_frequency()` stays accurate.
                ClockTree::with(|clocks| {
                    esp_hal::clock::ll::configure_rtc_slow_clk(clocks, RtcSlowClkConfig::RcSlow);
                    if hw.hf_xtal_ble_lp_fallback {
                        esp_hal::clock::ll::configure_ble_lp_clk(clocks, BleLpClkConfig::Xtal);
                    }
                });
                return XtalProbeOutcome::TimedOut;
            }
            XtalProbeOutcome::Oscillating
        } else {
            XtalProbeOutcome::TimedOut
        }
    }

    /// Switch the CPU divider while keeping the 480 MHz PLL and 80 MHz APB clock.
    pub fn set_awake_cpu_speed(fast: bool) {
        use esp_hal::clock::ll::{
            configure_cpu_pll_div_out, cpu_pll_div_out_config, ClockTree, CpuPllDivOutConfig,
        };
        let divider = if fast {
            CpuPllDivOutConfig::_160
        } else {
            CpuPllDivOutConfig::_80
        };
        ClockTree::with(|clocks| {
            if cpu_pll_div_out_config(clocks) != Some(divider) {
                // Keep the CPU on the running PLL. Re-selecting PLL through the
                // clock tree releases the previous PLL request on this HAL.
                esp_hal::peripherals::SYSTEM::regs()
                    .cpu_per_conf()
                    .modify(|_, w| unsafe { w.cpuperiod_sel().bits(u8::from(fast)) });
                configure_cpu_pll_div_out(clocks, divider);
                esp_rom_sys::rom::ets_update_cpu_frequency_rom(if fast { 160 } else { 80 });
            }
        });
    }

    /// Initialize `esp-hal` using [`BoardClocks`] and `od-device`'s [`resolve_boot_clocks`]
    /// state machine (`OD-195`).
    pub fn init_low_power_with_clocks(
        hw: BoardClocks,
    ) -> (
        esp_hal::peripherals::Peripherals,
        SleepClockState,
        Option<u32>,
    ) {
        resolve_boot_clocks(
            hw,
            &mut clock_rtc_slot(),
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

    /// Drive an ESP32-C3 GPIO (`0..=21`) as a simple push-pull GPIO output at `high`,
    /// releasing any prior pad-hold and routing non-GPIO reset pins (such as JTAG
    /// `GPIO4..=7`) to `AlternateFunction::GPIO` (`FUNC_OUT_SEL = 0x80`).
    pub fn drive_pin_level(pin: u8, high: bool) {
        if pin > ESP32C3_MAX_PIN {
            return;
        }
        set_pin_pad_hold(pin, false);
        let mask = 1u32 << pin;
        let gpio = GPIO::regs();
        if high {
            gpio.out_w1ts().write(|w| unsafe { w.bits(mask) });
        } else {
            gpio.out_w1tc().write(|w| unsafe { w.bits(mask) });
        }
        detach_pin_to_gpio_output(pin);
        gpio.enable_w1ts().write(|w| unsafe { w.bits(mask) });
    }

    /// Release deep-sleep pad-hold at boot for every resolved `SystemConfig.sleep_hold_pins` entry
    /// so normal peripheral drivers can drive those pins while awake.
    pub fn release_sleep_hold_pins(holds: &[Option<SleepHoldPin>]) {
        for hold in holds.iter().flatten() {
            set_pin_pad_hold(hold.pin, false);
        }
    }

    /// Drive and pad-hold every resolved `SystemConfig.sleep_hold_pins` entry before deep sleep.
    pub fn apply_sleep_hold_pins(holds: &[Option<SleepHoldPin>]) {
        for hold in holds.iter().flatten() {
            drive_pin_level(hold.pin, hold.high);
            set_pin_pad_hold(hold.pin, true);
        }
    }

    /// Release an external power-latch circuit (`HoldPin` or `Dff`) before deep sleep.
    pub fn release_power_latch(mode: PowerLatchMode) {
        match mode {
            PowerLatchMode::None => {}
            PowerLatchMode::HoldPin { enable_pin, .. } => {
                drive_pin_level(enable_pin, false);
                set_pin_pad_hold(enable_pin, true);
            }
            PowerLatchMode::Dff {
                data_pin,
                clock_pin,
            } => {
                drive_pin_level(data_pin, false);
                drive_pin_level(clock_pin, true);
                esp_hal::delay::Delay::new().delay_micros(50);
                drive_pin_level(clock_pin, false);
                set_pin_pad_hold(data_pin, true);
                set_pin_pad_hold(clock_pin, true);
            }
        }
    }

    /// Drive the config-resolved charger enable / `HICHG` pin (`PowerOption.charge_enable_pin`)
    /// to its active level when configured.
    pub fn apply_charger_enable(cfg: ChargerConfig) {
        if let Some(en) = cfg.enable {
            drive_pin_level(en.pin, !en.active_low);
        }
    }

    /// Sample the config-resolved charger status pin (`PowerOption.charge_state_pin`) on demand.
    pub fn read_charge_state(cfg: ChargerConfig, usb_powered: bool) -> Option<bool> {
        let st = cfg.state?;
        if st.pin > ESP32C3_MAX_PIN {
            return None;
        }
        if !usb_powered {
            return Some(false);
        }
        let high = (GPIO::regs().in_().read().bits() & (1u32 << st.pin)) != 0;
        Some(if st.active_low { !high } else { high })
    }

    /// One-shot, zero-ongoing-power register probe checking ESP32-C3 idle leakage
    /// indicators after `power_off_idle()` (`OD-192`).
    ///
    /// `raw_detail` bit layout:
    /// - `bit 0`: `epd_sck` still routed to peripheral mux (not GPIO `0x80`) with switched rail off
    /// - `bit 1`: `epd_mosi` still routed to peripheral mux (not GPIO `0x80`) with switched rail off
    /// - `bit 2`: `epd_busy` `IO_MUX.fun_ie` left enabled with switched rail off
    /// - `bit 3`: `APB_SARADC.apb_tsens_ctrl.tsens_pu` left powered on continuously
    pub fn audit_idle_peripherals(
        epd_sck: u8,
        epd_mosi: u8,
        epd_busy: u8,
        switched_rail: bool,
    ) -> od_device::power::IdleAuditReport {
        use od_device::power::{IdleAuditReport, IdleLeakFlags};

        let mut leaks = IdleLeakFlags::empty();
        let mut raw_detail = 0u32;

        if switched_rail {
            let gpio = GPIO::regs();
            if epd_sck <= ESP32C3_MAX_PIN
                && gpio.func_out_sel_cfg(usize::from(epd_sck)).read().out_sel().bits() != 0x80
            {
                raw_detail |= 1 << 0;
                leaks |= IdleLeakFlags::EPD_SPI;
            }
            if epd_mosi <= ESP32C3_MAX_PIN
                && gpio.func_out_sel_cfg(usize::from(epd_mosi)).read().out_sel().bits() != 0x80
            {
                raw_detail |= 1 << 1;
                leaks |= IdleLeakFlags::EPD_SPI;
            }
            if epd_busy <= ESP32C3_MAX_PIN
                && esp_hal::peripherals::IO_MUX::regs()
                    .gpio(usize::from(epd_busy))
                    .read()
                    .fun_ie()
                    .bit_is_set()
            {
                raw_detail |= 1 << 2;
                leaks |= IdleLeakFlags::GPIO_HIGH_ACC;
            }
        }

        if esp_hal::peripherals::APB_SARADC::regs()
            .tsens_ctrl()
            .read()
            .pu()
            .bit_is_set()
        {
            raw_detail |= 1 << 3;
            leaks |= IdleLeakFlags::TEMP_SENSOR;
        }

        IdleAuditReport { leaks, raw_detail }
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

    fn set_pin_input_enable(pin: u8, enable: bool) {
        if pin > ESP32C3_MAX_PIN {
            return;
        }
        esp_hal::peripherals::IO_MUX::regs()
            .gpio(pin as usize)
            .modify(|_, w| w.fun_ie().bit(enable));
    }

    fn detach_pin_to_gpio_output(pin: u8) {
        // ESP32-C3 `OutputSignal::GPIO = 128 (0x80)`, `AlternateFunction::GPIO = 1`.
        const GPIO_SIMPLE_OUT_SEL: u8 = 0x80;
        const IOMUX_MCU_SEL_GPIO: u8 = 1;
        if pin > ESP32C3_MAX_PIN {
            return;
        }
        GPIO::regs()
            .func_out_sel_cfg(pin as usize)
            .write(|w| unsafe { w.out_sel().bits(GPIO_SIMPLE_OUT_SEL) });
        esp_hal::peripherals::IO_MUX::regs()
            .gpio(pin as usize)
            .modify(|_, w| unsafe {
                w.mcu_sel().bits(IOMUX_MCU_SEL_GPIO);
                w.fun_ie().clear_bit();
                w
            });
    }

    /// Config-driven [`PanelPowerGate`] for ESP32-C3 boards (`SystemConfig.pwr_pin`).
    ///
    /// When `rail` is `None`, all operations are no-ops. When `Some(rail)`,
    /// [`power_off`] detaches `SPI2` GPIO-matrix / `IO_MUX` routing on `SCK`/`MOSI`,
    /// disconnects `BUSY` (and optional `MISO`) input buffers, and parks `CS`/`SCK`/`MOSI`
    /// LOW before cutting the rail so the panel cannot be phantom-powered or leak
    /// mid-rail CMOS shoot-through current. [`power_on`] re-enables the rail, waits
    /// [`PANEL_RAIL_WAKE_SETTLE_MS`], restores `CS` HIGH, reconnects `BUSY`, and
    /// restores `SPI2` pin mux routing.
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
        /// Return `(sck_pin, mosi_pin, busy_pin, switches_power_rail)` for
        /// [`audit_idle_peripherals`] after `FlexDisplaySink::power_off_idle`.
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

        /// Also park/restore a secondary chip-select pin (`DisplayConfig.cs_pin_2`)
        /// across switched rail power-off/on transitions to prevent phantom powering.
        pub const fn with_cs2(mut self, cs2_pin: Option<u8>) -> Self {
            self.cs2_pin = cs2_pin;
            self
        }

        /// Track an optional `DataBus` MISO pin so its input buffer is disconnected
        /// and restored across switched-rail `power_off()` / `power_on()`.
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
            let iomux = esp_hal::peripherals::IO_MUX::regs();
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
            let iomux = esp_hal::peripherals::IO_MUX::regs();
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
                iomux
                    .gpio(miso as usize)
                    .write(|w| unsafe { w.bits(bits) });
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

    /// Release `OD_DEVICE_FLAG_PWR_LATCH` (`pwr_pin_2`) LOW with pad-hold, apply the
    /// hardware-agnostic [`SleepPinPlan`] (`power_rail`, `sleep_holds`, `power_latch`) plus
    /// any board `extra_hold_pins`, and enter deep sleep armed for active-LOW wake on
    /// `wake_btn` (`pwr_pin_3`, USB fallback).
    pub fn power_off_latch<'d>(
        mut latch: Option<Output<'d>>,
        mut wake_btn: Option<Input<'d>>,
        plan: &SleepPinPlan,
        extra_hold_pins: &[u8],
        mut deep_sleep: DeepSleep,
    ) -> ! {
        if let Some(rail) = plan.power_rail {
            drive_pin_level(rail.pin, rail.active_low);
            set_pin_pad_hold(rail.pin, true);
        }
        apply_sleep_hold_pins(&plan.sleep_holds[..plan.sleep_hold_count]);
        for &pin in extra_hold_pins {
            set_pin_pad_hold(pin, true);
        }

        if let Some(latch) = latch.as_mut() {
            latch.set_pad_hold(false);
            latch.set_low();
            latch.set_pad_hold(true);
        }
        if matches!(plan.power_latch, PowerLatchMode::Dff { .. }) {
            release_power_latch(plan.power_latch);
        }

        if let Some(wake_btn) = wake_btn.as_mut() {
            wake_btn.listen(Event::LowLevel);
            let _ =
                wake_btn.apply_wakeup_config(&WakeupConfig::default().with_low_power_path(true));
        }

        deep_sleep.deep_sleep();
    }

    /// Hold `latch` (`pwr_pin_2`), `sd_cs`, `plan.sleep_holds`, and `extra_hold_pins` across
    /// deep sleep, arm `wake_btn` (`pwr_pin_3`) active-LOW wakeup (plus optional RTC timer
    /// wakeup when `sleep_secs > 0`), and enter ESP32 deep sleep.
    pub fn enter_timed_deep_sleep<'d>(
        mut latch: Option<Output<'d>>,
        mut sd_cs: Option<Output<'d>>,
        mut wake_btn: Option<Input<'d>>,
        plan: &SleepPinPlan,
        extra_hold_pins: &[u8],
        deep_sleep: DeepSleep,
        sleep_secs: u16,
    ) -> ! {
        if let Some(rail) = plan.power_rail {
            drive_pin_level(rail.pin, rail.active_low);
            set_pin_pad_hold(rail.pin, true);
        }
        apply_sleep_hold_pins(&plan.sleep_holds[..plan.sleep_hold_count]);
        if let Some(latch) = latch.as_mut() {
            latch.set_high();
            latch.set_pad_hold(true);
        }
        if let Some(sd_cs) = sd_cs.as_mut() {
            sd_cs.set_high();
            sd_cs.set_pad_hold(true);
        }
        for &pin in extra_hold_pins {
            set_pin_pad_hold(pin, true);
        }

        if let Some(wake_btn) = wake_btn.as_mut() {
            wake_btn.listen(Event::LowLevel);
            let _ =
                wake_btn.apply_wakeup_config(&WakeupConfig::default().with_low_power_path(true));
        }

        // SAFETY: `DeepSleep` owns `LPWR<'static>`; consuming it here immediately before
        // `lpwr.sleep_deep(...)` (`-> !`) does not alias any concurrent `LowPower` user.
        // Keep `RTC_FAST` powered across timed deep sleep (`OD-195`) so `RTC_CLOCK_RETENTION`,
        // `RTC_MARGIN_RETENTION` (warm RC histogram), and `reset_log` survive the sleep cycle.
        let _ = deep_sleep;
        let mut lpwr = LowPower::new(unsafe { LPWR::steal() });
        if sleep_secs > 0 {
            let deadline = Instant::now() + Duration::from_secs(u64::from(sleep_secs));
            lpwr.set_wakeup_deadline(deadline);
        }
        let mut sleep_cfg = RtcSleepConfig::deep();
        sleep_cfg.set_rtc_fastmem_pd_en(false);
        lpwr.sleep_deep(sleep_cfg)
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

    /// Average interrupt-driven ADC samples. The SAR must remain powered until conversion ends.
    pub async fn read_averaged_async<'d, PIN, CS>(
        adc: &mut Adc<'d, esp_hal::peripherals::ADC1<'d>, esp_hal::Async>,
        pin: &mut AdcPin<PIN, esp_hal::peripherals::ADC1<'d>, CS>,
    ) -> Option<u16>
    where
        PIN: AdcChannel,
        CS: AdcCalScheme<esp_hal::peripherals::ADC1<'d>>,
    {
        sample_async(adc, pin, None).await
    }

    /// Enable an optional switched battery divider (`battery_sense_enable_pin`),
    /// wait 2 ms for settling, take an averaged async ADC reading, and disable the divider.
    pub async fn read_averaged_with_optional_enable_async<'d, PIN, CS>(
        adc: &mut Adc<'d, esp_hal::peripherals::ADC1<'d>, esp_hal::Async>,
        pin: &mut AdcPin<PIN, esp_hal::peripherals::ADC1<'d>, CS>,
        enable: Option<&mut esp_hal::gpio::Output<'d>>,
        enable_inverted: bool,
    ) -> Option<u16>
    where
        PIN: AdcChannel,
        CS: AdcCalScheme<esp_hal::peripherals::ADC1<'d>>,
    {
        if let Some(en) = enable {
            if enable_inverted {
                en.set_low();
            } else {
                en.set_high();
            }
            embassy_time::Timer::after_millis(2).await;
            let mv = read_averaged_async(adc, pin).await;
            if enable_inverted {
                en.set_high();
            } else {
                en.set_low();
            }
            mv
        } else {
            read_averaged_async(adc, pin).await
        }
    }

    /// Sample an idle ladder once. Average additional readings when it may be pressed.
    pub async fn read_ladder_async<'d, PIN, CS>(
        adc: &mut Adc<'d, esp_hal::peripherals::ADC1<'d>, esp_hal::Async>,
        pin: &mut AdcPin<PIN, esp_hal::peripherals::ADC1<'d>, CS>,
        idle_threshold: u16,
    ) -> Option<u16>
    where
        PIN: AdcChannel,
        CS: AdcCalScheme<esp_hal::peripherals::ADC1<'d>>,
    {
        sample_async(adc, pin, Some(idle_threshold)).await
    }

    async fn sample_async<'d, PIN, CS>(
        adc: &mut Adc<'d, esp_hal::peripherals::ADC1<'d>, esp_hal::Async>,
        pin: &mut AdcPin<PIN, esp_hal::peripherals::ADC1<'d>, CS>,
        idle_threshold: Option<u16>,
    ) -> Option<u16>
    where
        PIN: AdcChannel,
        CS: AdcCalScheme<esp_hal::peripherals::ADC1<'d>>,
    {
        let _wake = esp_hal::rtc_cntl::WakeLock::new();
        let first = adc.read_oneshot(pin).await.ok()?;
        if idle_threshold.is_some_and(|threshold| first >= threshold) {
            return Some(first);
        }
        let mut sum = u32::from(first);
        for _ in 1..ADC_AVG_SAMPLES {
            sum += u32::from(adc.read_oneshot(pin).await.ok()?);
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
