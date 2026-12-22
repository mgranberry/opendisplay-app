//! Wi-Fi STA connection lifecycle, modem-sleep coexistence, TX power, and
//! optional Wi-Fi 6 Individual TWT policy driver.

use embassy_futures::select::{select3, Either3};
use embassy_time::{Instant, Timer};
use esp_radio::wifi::{PowerSaveMode, WifiController};
use od_device_net::wifi_power::{WifiPowerConfig, WifiPowerPolicy, WifiPowerState, WifiTwtParams};

use super::WifiActivityTracker;

/// Owns `WifiController`, reconnecting on disconnect and applying
/// [`WifiPowerPolicy`] transitions for USB/battery/activity changes.
pub(super) async fn run_connection_loop(
    mut controller: WifiController<'_>,
    power_cfg: WifiPowerConfig,
    activity: &WifiActivityTracker,
) -> ! {
    // ESP32-C3 is Wi-Fi 4 (802.11b/g/n); Wi-Fi 6 Individual TWT is enabled
    // via `--features wifi-twt` on Wi-Fi 6 targets (ESP32-C5/C6).
    let hw_supports_twt = cfg!(feature = "wifi-twt");
    let mut policy = WifiPowerPolicy::new(power_cfg, hw_supports_twt);

    loop {
        match controller.connect_async().await {
            Ok(info) => {
                esp_println::println!(
                    "wifi: connected (channel={}, heap_free={})",
                    info.channel,
                    esp_alloc::HEAP.free()
                );
                let mut applied_state: Option<WifiPowerState> = None;
                let mut applied_tx_qdbm: Option<i8> = None;
                let mut twt_active = false;

                loop {
                    let now_ms = Instant::now().as_millis();
                    let act_ms = activity.last_activity_ms();
                    if act_ms != 0 {
                        policy.on_activity(act_ms);
                    }
                    let usb = crate::app::TELEMETRY.snapshot().usb_powered;
                    let active = activity.session_active();
                    let want_state = policy.target_state(usb, active, now_ms);
                    let want_tx = policy.target_tx_power_qdbm(usb);

                    if applied_tx_qdbm != Some(want_tx) {
                        let _ = controller.set_max_tx_power(want_tx);
                        applied_tx_qdbm = Some(want_tx);
                    }
                    if applied_state != Some(want_state) {
                        // Under concurrent BLE + Wi-Fi software coexistence,
                        // ESP-IDF/esp-radio requires at least `Minimum` modem sleep
                        // so the coex arbiter can time-share the 2.4 GHz radio cleanly.
                        let ps = match want_state {
                            WifiPowerState::HighPerformance | WifiPowerState::ModemSleepMin => {
                                PowerSaveMode::Minimum
                            }
                            WifiPowerState::ModemSleepMax | WifiPowerState::TwtSleep => {
                                PowerSaveMode::Maximum
                            }
                        };
                        if let Err(err) = controller.set_power_saving(ps) {
                            esp_println::println!("wifi: set_power_saving({:?}) err={:?}", ps, err);
                        }
                        let final_state = apply_twt_state(
                            &controller,
                            want_state,
                            policy.config().twt,
                            &mut twt_active,
                            &mut policy,
                        )
                        .await;
                        esp_println::println!(
                            "wifi: ps={} tx_qdbm={} usb={} listen={}",
                            final_state.as_str(),
                            want_tx,
                            usb,
                            power_cfg.listen_interval
                        );
                        applied_state = Some(final_state);
                    }

                    let grace_fut = async {
                        match policy.grace_remaining_ms(usb, active, now_ms) {
                            Some(rem) => Timer::after_millis(rem.max(50)).await,
                            None => core::future::pending().await,
                        }
                    };
                    match select3(
                        controller.wait_for_disconnect_async(),
                        select3(
                            activity.wait_notify(),
                            crate::app::wait_wifi_power_changed(),
                            grace_fut,
                        ),
                        core::future::pending::<()>(),
                    )
                    .await
                    {
                        Either3::First(_) => {
                            policy.on_disconnected();
                            esp_println::println!("wifi: disconnected, retrying in 5s");
                            break;
                        }
                        Either3::Second(_) => {}
                        Either3::Third(()) => unreachable!(),
                    }
                }
            }
            Err(err) => {
                esp_println::println!("wifi: connect failed: {:?}, retrying in 5s", err);
            }
        }
        Timer::after_secs(5).await;
    }
}

/// Applies Wi-Fi 6 Individual TWT setup/teardown transitions on targets with
/// 802.11ax hardware (`esp_radio::wifi::twt`), falling back cleanly to
/// [`WifiPowerState::ModemSleepMax`] when the AP rejects TWT or on Wi-Fi 4 chips.
#[cfg(feature = "wifi-twt")]
async fn apply_twt_state(
    controller: &WifiController<'_>,
    want_state: WifiPowerState,
    twt: WifiTwtParams,
    twt_active: &mut bool,
    policy: &mut WifiPowerPolicy,
) -> WifiPowerState {
    use esp_hal::time::Duration as HalDuration;
    use esp_radio::wifi::twt::{FlowTarget, FlowType, ITwtConfig, SetupCommand};

    match want_state {
        WifiPowerState::TwtSleep => {
            if !*twt_active {
                let cfg = ITwtConfig::default()
                    .with_setup_cmd(SetupCommand::Request)
                    .with_trigger_enabled(twt.trigger_enabled)
                    .with_flow_type(if twt.unannounced {
                        FlowType::Unannounced
                    } else {
                        FlowType::Announced
                    })
                    .with_wake_interval(HalDuration::from_millis(u64::from(twt.wake_interval_ms)))
                    .with_min_wake_duration(HalDuration::from_millis(u64::from(
                        twt.min_wake_duration_ms,
                    )));
                match controller.itwt_setup(cfg).await {
                    Ok(_) => {
                        *twt_active = true;
                        WifiPowerState::TwtSleep
                    }
                    Err(_) => {
                        policy.on_twt_rejected();
                        WifiPowerState::ModemSleepMax
                    }
                }
            } else {
                WifiPowerState::TwtSleep
            }
        }
        other => {
            if *twt_active {
                let _ = controller.itwt_teardown(FlowTarget::All).await;
                *twt_active = false;
            }
            other
        }
    }
}

#[cfg(not(feature = "wifi-twt"))]
async fn apply_twt_state(
    _controller: &WifiController<'_>,
    want_state: WifiPowerState,
    _twt: WifiTwtParams,
    _twt_active: &mut bool,
    _policy: &mut WifiPowerPolicy,
) -> WifiPowerState {
    want_state
}
