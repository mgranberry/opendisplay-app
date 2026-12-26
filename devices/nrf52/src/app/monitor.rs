//! Background tasks, USB VBUS IRQ bridge, watchdog, buttons, and board monitor for nRF52840.

use embassy_nrf::gpio::{Input, Output};
use embassy_nrf::interrupt;
use embassy_nrf::peripherals::USBD;
use embassy_nrf::usb::{vbus_detect::SoftwareVbusDetect, Driver as UsbDriver};
use embassy_nrf::wdt::WatchdogHandle;
use embassy_nrf::Peri;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_sync::watch::Watch;
use embassy_time::{Instant, Timer};
use nrf_sdc::mpsl;
use od_device::config::ChargerConfig;
use od_device::power::{telemetry_sample_interval_ms, SleepPinPlan};
use od_nrf::hfclk::SharedHfclk;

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

#[embassy_executor::task]
pub(crate) async fn board_monitor_task(
    mpsl: &'static mpsl::MultiprotocolServiceLayer<'static>,
    mut saadc: od_nrf::adc::DormantSaadc<'static>,
    mut batt_en: Option<Output<'static>>,
    batt_inverted: bool,
    internal_vdd: bool,
    charger_cfg: ChargerConfig,
    sleep_plan: SleepPinPlan,
    preserve_xiao_qspi_csn: bool,
    sleep_lock: &'static od_device::power::SleepLock,
) {
    let mut vbus_rx = VBUS_PRESENT.receiver().unwrap();
    let mut last_temperature = Instant::now();
    let mut battery_policy = od_device::power::BatterySamplerPolicy::default();
    app::TELEMETRY.seed_battery_policy(&mut battery_policy);
    loop {
        let interval_ms = telemetry_sample_interval_ms(od_nrf::power::usb_vbus_present());
        // Sample on the slow battery cadence, immediately on a VBUS plug/unplug or power-off,
        // and zero-poll wait on `sleep_lock.wait_can_deep_sleep()` if a prior power-off was
        // deferred by an active transfer/flash/refresh `SleepGuard`.
        let power_off_ready = async {
            if app::TELEMETRY.is_power_off_requested() {
                sleep_lock.wait_can_deep_sleep().await;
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

        let usb_vbus = od_nrf::power::usb_vbus_present();
        if let Some(charging) = od_nrf::power::read_charge_state(charger_cfg, usb_vbus) {
            app::TELEMETRY.update_charging(charging);
        }
        let prev_msd = od_device::control::build_msd_payload_from(app::current_msd_telemetry());
        let now_ms = Instant::now().as_millis();
        if app::TELEMETRY.can_sample_battery_now(&mut battery_policy, now_ms) {
            let measured_mv = od_nrf::adc::read_pin_mv_with_optional_enable(
                &mut saadc,
                batt_en.as_mut(),
                batt_inverted,
            )
            .await;
            let scaled_mv = if internal_vdd {
                measured_mv
            } else {
                app::TELEMETRY.scale_nordic_adc_mv(measured_mv)
            };
            let _ = app::TELEMETRY.record_battery_sample(
                &mut battery_policy,
                scaled_mv,
                now_ms,
                usb_vbus,
            );
        } else {
            app::TELEMETRY.update_usb_powered(usb_vbus);
        }
        if last_temperature.elapsed().as_secs() >= od_device::power::TEMPERATURE_INTERVAL_SECS {
            app::TELEMETRY.update_temperature_half_c(od_nrf::temp::read_half_c(mpsl));
            last_temperature = Instant::now();
        }
        if od_device::control::build_msd_payload_from(app::current_msd_telemetry()) != prev_msd {
            app::notify_ble_msd_changed();
        }

        // Idle System OFF is disabled (no RTC timer wake on nRF52840), but explicit
        // CMD_POWER_OFF is still honored when off USB, no SleepGuard is held, and a
        // button/analog wake or power latch exists.
        if app::TELEMETRY.is_power_off_requested() {
            if od_nrf::power::usb_vbus_present() {
                app::TELEMETRY.clear_power_off_requested();
            } else {
                let ctx = od_nrf::power::nrf52840_system_off_context(false, true);
                match od_device::power::DeepSleepPermit::try_new(sleep_lock, &sleep_plan, ctx) {
                    Ok(permit) => {
                        app::TELEMETRY.clear_power_off_requested();
                        let extra: &[u8] = if preserve_xiao_qspi_csn { &[25] } else { &[] };
                        od_nrf::power::enter_system_off_with_plan(permit, &sleep_plan, extra);
                    }
                    Err(od_device::power::DeepSleepDenyReason::SleepLocked) => {
                        // Preserve `power_off_requested`: `power_off_ready` awaits
                        // `sleep_lock.wait_can_deep_sleep()` on the next loop iteration.
                    }
                    Err(_) => {
                        // Permanent refusal (e.g. NoWakeSource) — clear so we do not spin.
                        app::TELEMETRY.clear_power_off_requested();
                    }
                }
            }
        }
    }
}
