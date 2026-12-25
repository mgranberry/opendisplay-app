//! Wi-Fi STA connection lifecycle, modem-sleep coexistence, and TX power
//! policy driver for Xteink X4 (ESP32-C3, 802.11b/g/n).

use embassy_futures::select::{select3, Either3};
use embassy_time::{Instant, Timer};
use esp_radio::wifi::{PowerSaveMode, WifiController};
use od_device_net::wifi_power::{WifiPowerConfig, WifiPowerPolicy, WifiPowerState};

use super::WifiActivityTracker;

/// Owns `WifiController`, reconnecting on disconnect and applying
/// [`WifiPowerPolicy`] transitions for USB/battery/activity changes.
pub(super) async fn run_connection_loop(
    mut controller: WifiController<'_>,
    power_cfg: WifiPowerConfig,
    activity: &WifiActivityTracker,
) -> ! {
    // ESP32-C3 is an 802.11b/g/n (Wi-Fi 4) target without Wi-Fi 6 Individual TWT
    // hardware, so `WifiPowerPolicy` selects `ModemSleepMax` on battery idle.
    let mut policy = WifiPowerPolicy::new(power_cfg, false);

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
                        esp_println::println!(
                            "wifi: ps={} tx_qdbm={} usb={} listen={}",
                            want_state.as_str(),
                            want_tx,
                            usb,
                            power_cfg.listen_interval
                        );
                        applied_state = Some(want_state);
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
