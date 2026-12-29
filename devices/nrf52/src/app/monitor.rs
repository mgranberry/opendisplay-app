//! Background tasks, USB VBUS IRQ bridge, watchdog, buttons, and board monitor for nRF52840.

use embassy_nrf::gpio::{Input, Level, Output};
use embassy_nrf::interrupt;
use embassy_nrf::peripherals::USBD;
use embassy_nrf::usb::{vbus_detect::SoftwareVbusDetect, Driver as UsbDriver};
use embassy_nrf::wdt::WatchdogHandle;
use embassy_nrf::Peri;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_sync::watch::Watch;
use embassy_time::{Duration, Instant, Timer};
use nrf_sdc::mpsl;
use od_device::config::ChargerConfig;
use od_device::power::{
    telemetry_sample_interval_ms, BatteryAutoCalibrator, ScalingUnit, SleepPinPlan,
};
use od_nrf::hfclk::SharedHfclk;
use od_nrf::power::{WakeAccess, NRF52840_MAX_PIN};

use crate::{app, usb_println, usb_serial, Irqs};

/// Hardware WDT timeout (120 s covers long Spectra 6 refreshes and UF2 bootloader handoff).
pub(crate) const WDT_TIMEOUT_SECS: u32 = 120;
/// Watchdog pet cadence (30 s wakes the CPU for ~5 us, <0.01 uA average).
const WDT_PET_INTERVAL_SECS: u64 = 30;

/// Latest USB VBUS state, published from the shared `CLOCK_POWER` IRQ on `USBDETECTED`/`USBREMOVED`
/// so the board monitor and USB console never poll VBUS.
static VBUS_PRESENT: Watch<CriticalSectionRawMutex, bool, 2> = Watch::new();

static USB_READY: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Wakes the board monitor for an accepted `CMD_POWER_OFF` instead of waiting out the slow
/// battery sampling interval.
pub(crate) static POWER_OFF_WAKE: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Runs alongside MPSL's clock handler; only consumes USB power events.
pub(crate) struct VbusInterruptHandler;

impl interrupt::typelevel::Handler<interrupt::typelevel::CLOCK_POWER> for VbusInterruptHandler {
    unsafe fn on_interrupt() {
        let pwr = embassy_nrf::pac::POWER;
        let detected = pwr.events_usbdetected().read() != 0;
        let removed = pwr.events_usbremoved().read() != 0;
        if detected {
            pwr.events_usbdetected().write_value(0);
        }
        if removed {
            pwr.events_usbremoved().write_value(0);
        }
        if pwr.events_usbpwrrdy().read() != 0 {
            pwr.events_usbpwrrdy().write_value(0);
            USB_READY.signal(());
        }
        if detected || removed {
            VBUS_PRESENT
                .sender()
                .send(od_nrf::power::usb_vbus_present());
        }
    }
}

/// Enable USB VBUS and regulator-ready interrupts (call after MPSL owns `CLOCK_POWER`).
pub(crate) fn enable_vbus_interrupts() {
    let pwr = embassy_nrf::pac::POWER;
    pwr.events_usbdetected().write_value(0);
    pwr.events_usbremoved().write_value(0);
    pwr.events_usbpwrrdy().write_value(0);
    pwr.intenset().write(|w| {
        w.set_usbdetected(true);
        w.set_usbremoved(true);
        w.set_usbpwrrdy(true);
    });
}

#[embassy_executor::task]
pub(crate) async fn watchdog_task(mut handle: WatchdogHandle) -> ! {
    loop {
        handle.pet();
        Timer::after_secs(WDT_PET_INTERVAL_SECS).await;
    }
}

/// Allow up to ten seconds for USB diagnostics before resetting a failed
/// trial image. On battery, reset without waiting for a host.
pub(crate) async fn report_startup_failure(stage: &str, err: &impl core::fmt::Debug) {
    for _ in 0..5 {
        if !od_nrf::power::usb_vbus_present() {
            break;
        }
        usb_println!("{} failed: {:?}, rebooting", stage, err);
        Timer::after_secs(2).await;
    }
}

#[embassy_executor::task]
pub(crate) async fn usb_console_task(
    mut usbd: Peri<'static, USBD>,
    clock: &'static SharedHfclk,
) -> ! {
    use embassy_futures::select::{select, Either};
    let mut edges = VBUS_PRESENT.receiver().unwrap();
    loop {
        // Consume any old edge before sampling the physical level. Even a fast
        // unplug/replug that coalesces to "present" starts a fresh session.
        edges.try_get();
        if !od_nrf::power::usb_vbus_present() {
            edges.changed().await;
            continue;
        }
        let _lease = match select(edges.changed(), clock.acquire()).await {
            Either::First(_) => continue,
            Either::Second(Ok(lease)) => lease,
            Either::Second(Err(_)) => {
                // Never enumerate on an unconfirmed crystal.
                select(edges.changed(), Timer::after_millis(100)).await;
                continue;
            }
        };
        let vbus = SoftwareVbusDetect::new(true, false);
        let driver = UsbDriver::new(usbd.reborrow(), Irqs, &vbus);
        let detached = async {
            while !embassy_nrf::pac::POWER.usbregstatus().read().outputrdy() {
                if matches!(
                    select(edges.changed(), USB_READY.wait()).await,
                    Either::First(_)
                ) {
                    vbus.detected(false);
                    return;
                }
            }
            vbus.ready();
            edges.changed().await;
            vbus.detected(false);
        };
        usb_serial::run_usb_serial(driver, detached).await;
    }
}

#[embassy_executor::task]
pub(crate) async fn mpsl_task(mpsl: &'static mpsl::MultiprotocolServiceLayer<'static>) -> ! {
    mpsl.run().await
}

#[embassy_executor::task(pool_size = 8)]
pub(crate) async fn button_task(mut pin: Input<'static>, id: u8, inverted: bool) {
    use embassy_futures::select::{select, Either};
    use od_device::power::{encode_msd_button_byte, MSD_BUTTON_PRESS_COUNT_MASK};
    let mut pressed = false;
    let mut count = 0u8;
    loop {
        if pressed && id == 0 {
            let wait_release = async {
                if inverted {
                    pin.wait_for_high().await;
                } else {
                    pin.wait_for_low().await;
                }
            };
            if matches!(
                select(wait_release, Timer::after_secs(3)).await,
                Either::Second(())
            ) {
                app::CLAIM_WINDOW.open();
                crate::usb_println!(
                    "sec2: claim mode opened ({}s) via button 0 hold",
                    app::CLAIM_WINDOW.remaining_s()
                );
                if inverted {
                    pin.wait_for_high().await;
                } else {
                    pin.wait_for_low().await;
                }
            }
        } else if pressed == inverted {
            pin.wait_for_high().await;
        } else {
            pin.wait_for_low().await;
        }
        Timer::after_millis(20).await;
        let active = pin.is_high() ^ inverted;
        if active != pressed {
            pressed = active;
            if pressed {
                count = count.wrapping_add(1u8) & MSD_BUTTON_PRESS_COUNT_MASK;
            }
            app::TELEMETRY.update_buttons(encode_msd_button_byte(id, count, pressed), pressed);
            app::notify_msd_changed();
        }
    }
}

/// Switched battery divider settling delay (`10 ms`) before SAADC burst sampling.
const BATT_DIVIDER_SETTLE_MS: u64 = 10;

fn set_divider_enabled(batt_en: &mut Option<Output<'static>>, inverted: bool, enable: bool) {
    let Some(pin) = batt_en.as_mut() else {
        return;
    };
    let level = if enable ^ inverted {
        Level::High
    } else {
        Level::Low
    };
    pin.set_level(level);
}

/// Returns `true` when `CMD_POWER_OFF` is pending, off-USB, wakeable/latchable,
/// and all `SleepLock` guards have been released so the caller may drop awake
/// borrows and invoke `Ready::prepare_shutdown`.
fn check_power_off_ready(sleep_plan: &SleepPinPlan, access: &WakeAccess<'_>) -> bool {
    if !app::TELEMETRY.is_power_off_requested() {
        return false;
    }
    if od_nrf::power::usb_vbus_present() {
        app::TELEMETRY.clear_power_off_requested();
        return false;
    }
    let can_shutdown = sleep_plan.has_unconditional_external_wake_up_to(NRF52840_MAX_PIN)
        || sleep_plan.can_release_power_latch();
    if !can_shutdown {
        // Permanent refusal (e.g. NoWakeSource) — clear so we do not spin.
        app::TELEMETRY.clear_power_off_requested();
        return false;
    }
    if !access.lock().can_deep_sleep() {
        // Preserve `power_off_requested`: the monitor loop zero-poll awaits
        // `access.lock().wait_can_deep_sleep()` on the next iteration.
        return false;
    }
    app::TELEMETRY.clear_power_off_requested();
    true
}

/// Hardware handles and power policy owned by [`run_board_monitor`].
pub(crate) struct BoardMonitorHw {
    pub(crate) mpsl: &'static mpsl::MultiprotocolServiceLayer<'static>,
    pub(crate) saadc: od_nrf::adc::DormantSaadc<'static>,
    pub(crate) batt_en: Option<Output<'static>>,
    pub(crate) batt_inverted: bool,
    pub(crate) internal_vdd: bool,
    pub(crate) charger_cfg: ChargerConfig,
    pub(crate) sleep_plan: SleepPinPlan,
}

/// Runs periodic battery OCV sampling (via `hypnos::runner::run_battery_ocv_guarded`
/// over dormant `SAADC`), charger sense, die temperature polling, and `CMD_POWER_OFF`
/// gating. Returns only when System OFF shutdown is admitted and all `SleepLock` guards
/// are released, allowing `main()` to drop awake borrows and call `Ready::prepare_shutdown`.
pub(crate) async fn run_board_monitor(hw: BoardMonitorHw, access: &WakeAccess<'_>) {
    let BoardMonitorHw {
        mpsl,
        mut saadc,
        mut batt_en,
        batt_inverted,
        internal_vdd,
        charger_cfg,
        sleep_plan,
    } = hw;
    let mut vbus_rx = VBUS_PRESENT.receiver().unwrap();
    let mut last_temperature = Instant::now();
    let settle_delay = if batt_en.is_some() {
        Duration::from_millis(BATT_DIVIDER_SETTLE_MS)
    } else {
        Duration::from_millis(0)
    };
    let mut battery_policy = miser::battery::BatterySamplerPolicy::new(
        miser::battery::DEFAULT_POST_LOAD_HOLDOFF_MS,
        0,
        2,
    );
    app::TELEMETRY.seed_battery_policy(&mut battery_policy);
    let mut auto_cal =
        BatteryAutoCalibrator::new(&app::TELEMETRY, ScalingUnit::NordicRaw10, internal_vdd);

    loop {
        let interval_ms = telemetry_sample_interval_ms(od_nrf::power::usb_vbus_present());
        let power_off_ready = async {
            if app::TELEMETRY.is_power_off_requested() {
                access.lock().wait_can_deep_sleep().await;
            } else {
                POWER_OFF_WAKE.wait().await;
            }
        };
        embassy_futures::select::select3(
            Timer::after_millis(u64::from(interval_ms)),
            vbus_rx.changed(),
            power_off_ready,
        )
        .await;

        if check_power_off_ready(&sleep_plan, access) {
            return;
        }

        let usb_vbus = od_nrf::power::usb_vbus_present();
        let charge_state = od_nrf::power::read_charge_state(charger_cfg, usb_vbus);
        if let Some(c) = charge_state {
            app::TELEMETRY.update_charging(c);
        }
        let charging = charge_state.unwrap_or(false);
        let prev_msd = od_device::control::build_msd_payload_from(app::current_msd_telemetry());

        let mut raw_sample: Option<od_nrf::radio_silent_adc::RadioSilentSample> = None;
        match od_nrf::hypnos::runner::run_battery_ocv_guarded(
            access,
            &mut battery_policy,
            || {
                (
                    app::TELEMETRY.is_heavy_load_active(),
                    app::TELEMETRY.heavy_load_seq(),
                )
            },
            settle_delay,
            |enable| set_divider_enabled(&mut batt_en, batt_inverted, enable),
            async {
                let sample =
                    od_nrf::radio_silent_adc::read_pin_mv_prefer_radio_silent(mpsl, &mut saadc)
                        .await;
                raw_sample = Some(sample);
                let scaled_mv = if internal_vdd {
                    sample.pin_mv
                } else {
                    app::TELEMETRY.scale_nordic_adc_mv(sample.pin_mv)
                };
                Some(scaled_mv)
            },
        )
        .await
        {
            Ok(Some(settled_mv)) => {
                let mut final_mv = settled_mv;
                if let Some(sample) = raw_sample {
                    let now_secs = u32::try_from(Instant::now().as_secs()).unwrap_or(u32::MAX);
                    let outcome = auto_cal.observe(
                        &app::TELEMETRY,
                        now_secs,
                        sample.pin_mv,
                        charging,
                        true,
                        sample.radio_silent,
                    );
                    if matches!(
                        outcome,
                        od_proto::battery_cal::CalibrationOutcome::CommitScale { .. }
                    ) && !internal_vdd
                    {
                        final_mv = app::TELEMETRY.scale_nordic_adc_mv(sample.pin_mv);
                        battery_policy.seed_idle_sample(final_mv, app::TELEMETRY.heavy_load_seq());
                    }
                }
                app::TELEMETRY.update_power_direct_mv(final_mv, usb_vbus);
            }
            Ok(None) | Err(_) => {
                app::TELEMETRY.update_usb_powered(usb_vbus);
            }
        }

        if last_temperature.elapsed().as_secs() >= od_device::power::TEMPERATURE_INTERVAL_SECS {
            app::TELEMETRY.update_temperature_half_c(od_nrf::temp::read_half_c(mpsl));
            last_temperature = Instant::now();
        }
        if od_device::control::build_msd_payload_from(app::current_msd_telemetry()) != prev_msd {
            app::notify_ble_msd_changed();
        }

        if check_power_off_ready(&sleep_plan, access) {
            return;
        }
    }
}
