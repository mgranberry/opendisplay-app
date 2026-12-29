//! ESP32-C3 Wi-Fi STA (`esp-radio` + `embassy-net` DHCPv4) + mDNS discovery
//! (`_opendisplay._tcp.local`) bridging into [`od_device_net`] (`OD-158`).

mod mdns;
mod power;
mod session;

use core::cell::Cell;

use embassy_futures::join::join3;
use embassy_net::{Config as NetConfig, StackResources};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::Instant;
use esp_radio::wifi::sta::StationConfig;
use esp_radio::wifi::{
    AuthenticationMethodConfig, Config as WifiConfigMode, ControllerConfig, Interface,
    PowerSaveMode, WifiController,
};
use od_device::control::DeviceControl;
use od_device::ota::OtaSink;
use od_device::{DisplayConfiguration, DisplaySink, SharedDevice};
use od_device_net::discovery::{NetDeviceIdentity, OPENDISPLAY_TCP_PORT};
pub use od_device_net::wifi_config::{extract_wifi_config, WifiCredentials};
use od_device_net::wifi_power::WifiPowerConfig;
use static_cell::StaticCell;

/// Shared intra-task power-save coordination between `session::run_session_loop`
/// (session activity) and `power::run_connection_loop` (which owns `WifiController`).
pub(super) struct WifiActivityTracker {
    session_active: Cell<bool>,
    last_activity_ms: Cell<u64>,
    power_notify: Signal<NoopRawMutex, ()>,
}

impl WifiActivityTracker {
    fn new() -> Self {
        Self {
            session_active: Cell::new(false),
            last_activity_ms: Cell::new(0),
            power_notify: Signal::new(),
        }
    }

    pub(super) fn mark_activity(&self, active: bool) {
        self.session_active.set(active);
        crate::app::TELEMETRY.set_ip_transfer_active(active);
        self.last_activity_ms.set(Instant::now().as_millis());
        self.power_notify.signal(());
    }

    pub(super) fn session_active(&self) -> bool {
        self.session_active.get()
    }

    pub(super) fn last_activity_ms(&self) -> u64 {
        self.last_activity_ms.get()
    }

    pub(super) async fn wait_notify(&self) {
        self.power_notify.wait().await;
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_wifi_server<
    const CAPACITY: usize,
    D: DisplaySink,
    C: DeviceControl,
    O: OtaSink,
>(
    wifi_periph: esp_hal::peripherals::WIFI<'static>,
    creds: WifiCredentials,
    ble_mac: [u8; 6],
    display: DisplayConfiguration,
    device: &mut SharedDevice<CAPACITY>,
    sink: &mut D,
    control: &mut C,
    ota_sink: &mut O,
) -> ! {
    let power_cfg = WifiPowerConfig::default();
    let mut controller = match WifiController::new(wifi_periph, ControllerConfig::default()) {
        Ok(c) => c,
        Err(err) => {
            esp_println::println!("wifi: controller init failed: {:?}", err);
            core::future::pending::<()>().await;
            unreachable!()
        }
    };
    let initial_usb = crate::app::TELEMETRY.snapshot().usb_powered;
    let _ = controller.set_power_saving(if initial_usb {
        PowerSaveMode::Minimum
    } else {
        PowerSaveMode::Maximum
    });

    let auth = if creds.password().is_empty() {
        AuthenticationMethodConfig::Open
    } else {
        match creds.password().try_into() {
            Ok(pw) => AuthenticationMethodConfig::WpaWpa2Personal(pw),
            Err(_) => {
                esp_println::println!("wifi: invalid password length");
                core::future::pending::<()>().await;
                unreachable!()
            }
        }
    };
    let Ok(ssid) = creds.ssid().try_into() else {
        esp_println::println!("wifi: invalid SSID length");
        core::future::pending::<()>().await;
        unreachable!()
    };
    let sta_cfg = StationConfig::default()
        .with_ssid(ssid)
        .with_authentication(auth)
        .with_listen_interval(power_cfg.listen_interval);
    if let Err(err) = controller.set_config(&WifiConfigMode::Station(sta_cfg)) {
        esp_println::println!("wifi: set_config failed: {:?}", err);
        core::future::pending::<()>().await;
        unreachable!()
    }

    let iface = Interface::station();
    let seed = u64::from_le_bytes([
        ble_mac[0], ble_mac[1], ble_mac[2], ble_mac[3], ble_mac[4], ble_mac[5], 0x58, 0x34,
    ]);
    static NET_RESOURCES: StaticCell<StackResources<5>> = StaticCell::new();
    let net_resources = NET_RESOURCES.init_with(StackResources::<5>::new);
    let (stack, mut net_runner) = embassy_net::new(
        iface,
        NetConfig::dhcpv4(Default::default()),
        net_resources,
        seed,
    );

    let identity = NetDeviceIdentity::from_mac(ble_mac);
    esp_println::println!(
        "wifi: starting STA ssid='{}' host={} inst={} port={}",
        creds.ssid(),
        identity.host(),
        identity.instance(),
        OPENDISPLAY_TCP_PORT
    );

    let activity = WifiActivityTracker::new();
    let conn_fut = power::run_connection_loop(controller, power_cfg, &activity);
    let server_fut = session::run_session_loop(
        stack, &identity, display, &activity, device, sink, control, ota_sink,
    );

    let _ = join3(conn_fut, net_runner.run(), server_fut).await;
    unreachable!()
}
