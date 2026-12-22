//! Active BLE link parameter tuning (7.5–11.25 ms active interval, DLE,
//! RSSI-gated 2M PHY) and idle interval relaxation.

use bt_hci::cmd::le::{LeReadLocalSupportedFeatures, LeReadPhy, LeSetDataLength, LeSetPhy};
use bt_hci::controller::{ControllerCmdAsync, ControllerCmdSync};
use core::cell::{Cell, RefCell};
use embassy_time::{with_timeout, Duration, Instant, Timer};
use trouble_host::prelude::*;

use crate::persistence::ConfigPersistence;

/// Minimum RSSI (dBm) required before requesting 2M PHY so marginal proxy links stay on 1M.
const PHY_2M_MIN_RSSI_DBM: i8 = -75;
/// Idle time without GATT command writes or an active upload before relaxing connection interval.
const CONN_IDLE_RELAX_DELAY: Duration = Duration::from_secs(10);
/// Timeout for L2CAP connection parameter updates without stalling initial DLE/PHY tuning.
const CONN_PARAM_UPDATE_TIMEOUT: Duration = Duration::from_millis(600);

/// Controller capabilities required for link-speed tuning
/// (`update_connection_params` + DLE + margin-aware 2M PHY).
pub trait LinkController:
    Controller
    + ControllerCmdSync<LeReadLocalSupportedFeatures>
    + ControllerCmdSync<LeSetDataLength>
    + ControllerCmdSync<LeReadPhy>
    + ControllerCmdAsync<LeSetPhy>
{
}

impl<T> LinkController for T where
    T: Controller
        + ControllerCmdSync<LeReadLocalSupportedFeatures>
        + ControllerCmdSync<LeSetDataLength>
        + ControllerCmdSync<LeReadPhy>
        + ControllerCmdAsync<LeSetPhy>
{
}

fn active_conn_params() -> RequestedConnParams {
    RequestedConnParams {
        min_connection_interval: Duration::from_micros(7500),
        max_connection_interval: Duration::from_micros(11250),
        max_latency: 0,
        min_event_length: Duration::from_micros(7500),
        max_event_length: Duration::from_micros(7500),
        supervision_timeout: Duration::from_secs(4),
    }
}

fn idle_conn_params() -> RequestedConnParams {
    RequestedConnParams {
        // Idle links wake the radio about every 0.75 s: max interval x (1 + latency). A 150 ms
        // interval keeps each GATT round trip short enough for discovery and commands to finish
        // promptly (a ~1 s interval made new connections time out in service discovery), while
        // staying inside Apple's accessory rules: interval_max x (latency + 1) <= 2 s,
        // interval_min + 15 ms <= interval_max, and 3 x that product < supervision timeout <= 6 s.
        min_connection_interval: Duration::from_millis(100),
        max_connection_interval: Duration::from_millis(150),
        max_latency: 4,
        min_event_length: Duration::from_millis(0),
        max_event_length: Duration::from_millis(0),
        supervision_timeout: Duration::from_secs(5),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LinkInfo {
    pub(crate) rssi_dbm: i8,
    pub(crate) tx_phy: u8,
    pub(crate) rx_phy: u8,
    pub(crate) last_active: Option<Instant>,
    pub(crate) upload_active: bool,
}

pub(crate) struct LinkMonitor {
    info: Cell<LinkInfo>,
    waker: RefCell<Option<core::task::Waker>>,
}

impl LinkMonitor {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            info: Cell::new(LinkInfo {
                last_active: Some(now),
                ..LinkInfo::default()
            }),
            waker: RefCell::new(None),
        }
    }

    pub(crate) fn record_activity(&self, upload_active: bool) {
        let mut info = self.info.get();
        info.last_active = Some(Instant::now());
        info.upload_active = upload_active;
        self.info.set(info);
        if let Some(w) = self.waker.borrow_mut().take() {
            w.wake();
        }
    }

    fn record_rssi(&self, rssi_dbm: i8) {
        let mut info = self.info.get();
        info.rssi_dbm = rssi_dbm;
        self.info.set(info);
    }

    pub(crate) fn record_phy(&self, tx: PhyKind, rx: PhyKind) {
        let mut info = self.info.get();
        info.tx_phy = phy_to_mbps(tx);
        info.rx_phy = phy_to_mbps(rx);
        self.info.set(info);
    }

    fn seed_phy_if_unset(&self, tx: PhyKind, rx: PhyKind) {
        let mut info = self.info.get();
        if info.tx_phy == 0 {
            info.tx_phy = phy_to_mbps(tx);
            info.rx_phy = phy_to_mbps(rx);
            self.info.set(info);
        }
    }

    pub(crate) fn snapshot(&self) -> LinkInfo {
        self.info.get()
    }

    async fn wait_for_activity(&self) {
        core::future::poll_fn(|cx| {
            let info = self.info.get();
            let last_active = info.last_active.unwrap_or_else(Instant::now);
            if info.upload_active || last_active.elapsed() < CONN_IDLE_RELAX_DELAY {
                core::task::Poll::Ready(())
            } else {
                *self.waker.borrow_mut() = Some(cx.waker().clone());
                core::task::Poll::Pending
            }
        })
        .await;
    }

    async fn wait_until_not_uploading(&self) {
        core::future::poll_fn(|cx| {
            if !self.info.get().upload_active {
                core::task::Poll::Ready(())
            } else {
                *self.waker.borrow_mut() = Some(cx.waker().clone());
                core::task::Poll::Pending
            }
        })
        .await;
    }
}

fn phy_to_mbps(phy: PhyKind) -> u8 {
    match phy {
        PhyKind::Le2M => 2,
        PhyKind::Le1M | PhyKind::LeCoded | PhyKind::LeCodedS2 => 1,
    }
}

pub(crate) async fn tune_link<C: LinkController>(
    conn: &trouble_host::connection::Connection<'_, DefaultPacketPool>,
    stack: &Stack<'_, C, DefaultPacketPool>,
    monitor: &LinkMonitor,
) {
    let _ = with_timeout(
        CONN_PARAM_UPDATE_TIMEOUT,
        conn.update_connection_params(stack, &active_conn_params()),
    )
    .await;
    let _ = with_timeout(
        Duration::from_millis(300),
        conn.update_data_length(stack, 251, 2120),
    )
    .await;
    let mut rssi_dbm = 0i8;
    if let Ok(Ok(rssi)) = with_timeout(Duration::from_millis(200), conn.rssi(stack)).await {
        rssi_dbm = rssi;
        monitor.record_rssi(rssi);
    }
    if rssi_dbm == 0 || rssi_dbm >= PHY_2M_MIN_RSSI_DBM {
        let _ = with_timeout(
            Duration::from_millis(300),
            conn.set_phy(stack, PhyKind::Le2M),
        )
        .await;
    }
    Timer::after(Duration::from_millis(150)).await;
    if monitor.snapshot().tx_phy == 0 {
        if let Ok(Ok((tx, rx))) =
            with_timeout(Duration::from_millis(200), conn.read_phy(stack)).await
        {
            monitor.seed_phy_if_unset(tx, rx);
        }
    }

    let mut relaxed = false;
    loop {
        if !relaxed {
            let info = monitor.snapshot();
            let last_active = info.last_active.unwrap_or_else(Instant::now);
            if !info.upload_active && last_active.elapsed() >= CONN_IDLE_RELAX_DELAY {
                let _ = with_timeout(
                    CONN_PARAM_UPDATE_TIMEOUT,
                    conn.update_connection_params(stack, &idle_conn_params()),
                )
                .await;
                relaxed = true;
            } else if info.upload_active {
                if conn.params().conn_interval > active_conn_params().max_connection_interval {
                    let _ = with_timeout(
                        CONN_PARAM_UPDATE_TIMEOUT,
                        conn.update_connection_params(stack, &active_conn_params()),
                    )
                    .await;
                }
                monitor.wait_until_not_uploading().await;
            } else {
                Timer::at(last_active + CONN_IDLE_RELAX_DELAY).await;
            }
        } else {
            monitor.wait_for_activity().await;
            let _ = with_timeout(
                CONN_PARAM_UPDATE_TIMEOUT,
                conn.update_connection_params(stack, &active_conn_params()),
            )
            .await;
            relaxed = false;
        }
    }
}

pub(crate) fn set_transfer_activity<P: ConfigPersistence>(
    monitor: &LinkMonitor,
    persistence: &mut P,
    active: bool,
) {
    monitor.record_activity(active);
    persistence.on_ble_transfer_active(active);
}
