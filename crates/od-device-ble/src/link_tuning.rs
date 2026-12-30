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
const CONN_IDLE_RELAX_DELAY: Duration = Duration::from_secs(2);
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
pub(crate) enum LinkActivity {
    /// Normal idle/command state: relax after `CONN_IDLE_RELAX_DELAY` of silence.
    #[default]
    Idle,
    /// Bulk RX/TX in progress (image upload or OTA): keep fast 7.5–11.25 ms CI.
    BulkTransfer,
    /// Panel waveform refresh in progress: relax immediately (0 s delay) to
    /// `idle_conn_params()` until a subsequent command or upload wakes the link.
    Refreshing,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LinkInfo {
    pub(crate) rssi_dbm: i8,
    pub(crate) tx_phy: u8,
    pub(crate) rx_phy: u8,
    pub(crate) last_active: Option<Instant>,
    pub(crate) activity: LinkActivity,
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
                activity: LinkActivity::Idle,
                ..LinkInfo::default()
            }),
            waker: RefCell::new(None),
        }
    }

    pub(crate) fn record_activity(&self, bulk_transfer: bool) {
        self.record_activity_at(Instant::now(), bulk_transfer);
    }

    fn record_activity_at(&self, now: Instant, bulk_transfer: bool) {
        let mut info = self.info.get();
        info.last_active = Some(now);
        info.activity = if bulk_transfer {
            LinkActivity::BulkTransfer
        } else {
            LinkActivity::Idle
        };
        self.info.set(info);
        if let Some(w) = self.waker.borrow_mut().take() {
            w.wake();
        }
    }

    /// Transition from bulk data RX to panel refresh: relax BLE connection
    /// interval immediately (0 s delay) instead of holding 7.5–11.25 ms through
    /// a multi-second e-paper waveform.
    pub(crate) fn begin_refresh(&self) {
        let mut info = self.info.get();
        info.activity = LinkActivity::Refreshing;
        self.info.set(info);
        if let Some(w) = self.waker.borrow_mut().take() {
            w.wake();
        }
    }

    /// Exit `Refreshing` into `Idle` without bumping `last_active`, keeping the
    /// link relaxed while the completion notification flushes and the host
    /// disconnects (any new GATT write/upload will call `record_activity`).
    pub(crate) fn end_refresh(&self) {
        let mut info = self.info.get();
        if info.activity == LinkActivity::Refreshing {
            info.activity = LinkActivity::Idle;
            info.last_active = None;
            self.info.set(info);
        }
    }

    fn should_relax_at(&self, now: Instant) -> bool {
        let info = self.info.get();
        match info.activity {
            LinkActivity::BulkTransfer => false,
            LinkActivity::Refreshing => true,
            LinkActivity::Idle => info
                .last_active
                .is_none_or(|t| now.saturating_duration_since(t) >= CONN_IDLE_RELAX_DELAY),
        }
    }

    fn should_wake_from_relax_at(&self, now: Instant) -> bool {
        let info = self.info.get();
        match info.activity {
            LinkActivity::BulkTransfer => true,
            LinkActivity::Refreshing => false,
            LinkActivity::Idle => info
                .last_active
                .is_some_and(|t| now.saturating_duration_since(t) < CONN_IDLE_RELAX_DELAY),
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
            if self.should_wake_from_relax_at(Instant::now()) {
                core::task::Poll::Ready(())
            } else {
                *self.waker.borrow_mut() = Some(cx.waker().clone());
                core::task::Poll::Pending
            }
        })
        .await;
    }

    async fn wait_until_not_bulk_transfer(&self) {
        core::future::poll_fn(|cx| {
            if self.info.get().activity != LinkActivity::BulkTransfer {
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
            let now = Instant::now();
            let info = monitor.snapshot();
            if monitor.should_relax_at(now) {
                let _ = with_timeout(
                    CONN_PARAM_UPDATE_TIMEOUT,
                    conn.update_connection_params(stack, &idle_conn_params()),
                )
                .await;
                relaxed = true;
            } else if info.activity == LinkActivity::BulkTransfer {
                if conn.params().conn_interval > active_conn_params().max_connection_interval {
                    let _ = with_timeout(
                        CONN_PARAM_UPDATE_TIMEOUT,
                        conn.update_connection_params(stack, &active_conn_params()),
                    )
                    .await;
                }
                monitor.wait_until_not_bulk_transfer().await;
            } else {
                let last_active = info.last_active.unwrap_or(now);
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

/// Transition from data reception to panel refresh: keep board-level transfer
/// guards active (`on_ble_transfer_active(true)`) while immediately relaxing
/// the BLE connection interval (`100–150 ms`, latency `4`) for the duration of
/// the waveform.
pub(crate) fn begin_refresh_activity<P: ConfigPersistence>(
    monitor: &LinkMonitor,
    persistence: &mut P,
) {
    persistence.on_ble_transfer_active(true);
    monitor.begin_refresh();
}

/// Complete panel refresh: release board-level transfer guards while keeping
/// the BLE link relaxed until a subsequent GATT write or upload arrives.
pub(crate) fn end_refresh_activity<P: ConfigPersistence>(
    monitor: &LinkMonitor,
    persistence: &mut P,
) {
    monitor.end_refresh();
    persistence.on_ble_transfer_active(false);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_transition_relaxes_immediately_and_stays_relaxed_until_next_activity() {
        let t0 = Instant::from_secs(10);
        let monitor = LinkMonitor::new(t0);

        // Fresh connection stays active for CONN_IDLE_RELAX_DELAY (2 s).
        assert!(!monitor.should_relax_at(t0));
        assert!(monitor.should_relax_at(t0 + CONN_IDLE_RELAX_DELAY));

        // Bulk data RX pins active interval even past 2 s without extra writes.
        monitor.record_activity_at(t0, true);
        assert_eq!(monitor.snapshot().activity, LinkActivity::BulkTransfer);
        assert!(!monitor.should_relax_at(t0 + Duration::from_secs(10)));
        assert!(monitor.should_wake_from_relax_at(t0 + Duration::from_secs(10)));

        // Transitioning into panel refresh relaxes immediately (0 s delay) and
        // stays parked in relaxed state even though `last_active` is recent.
        let t_refresh = t0 + Duration::from_millis(50);
        monitor.begin_refresh();
        assert_eq!(monitor.snapshot().activity, LinkActivity::Refreshing);
        assert!(monitor.should_relax_at(t_refresh));
        assert!(!monitor.should_wake_from_relax_at(t_refresh));

        // Ending refresh returns to Idle without snapping back to 7.5 ms while
        // the completion notification flushes and the host disconnects.
        let t_done = t_refresh + Duration::from_secs(15);
        monitor.end_refresh();
        assert_eq!(monitor.snapshot().activity, LinkActivity::Idle);
        assert!(monitor.should_relax_at(t_done));
        assert!(!monitor.should_wake_from_relax_at(t_done));

        // A new GATT command or second upload on the same connection wakes
        // `tune_link` back to the fast active interval immediately.
        let t_next = t_done + Duration::from_millis(100);
        monitor.record_activity_at(t_next, true);
        assert_eq!(monitor.snapshot().activity, LinkActivity::BulkTransfer);
        assert!(!monitor.should_relax_at(t_next));
        assert!(monitor.should_wake_from_relax_at(t_next));
    }
}
