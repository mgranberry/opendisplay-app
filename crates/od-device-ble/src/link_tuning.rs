//! Active BLE link parameter tuning (7.5–11.25 ms active interval, DLE,
//! RSSI-gated 2M PHY) and idle interval relaxation.

use bt_hci::cmd::le::{LeReadLocalSupportedFeatures, LeReadPhy, LeSetDataLength, LeSetPhy};
use bt_hci::controller::{ControllerCmdAsync, ControllerCmdSync};
use core::cell::{Cell, RefCell};
use embassy_futures::select::select;
use embassy_time::{with_timeout, Duration, Instant, Timer};
use trouble_host::prelude::*;

use crate::persistence::ConfigPersistence;

/// Minimum RSSI (dBm) required before requesting 2M PHY so marginal proxy links stay on 1M.
const PHY_2M_MIN_RSSI_DBM: i8 = -75;
/// Idle time without GATT command writes or an active upload before relaxing connection interval.
/// Kept at 5 s so BlueZ/ESPHome BLE proxy GATT discovery (~2.5–3.5 s) completes at fast CI;
/// panel refresh still relaxes immediately (0 s) via `LinkActivity::Refreshing`.
const CONN_IDLE_RELAX_DELAY: Duration = Duration::from_secs(5);
/// Timeout for L2CAP connection parameter updates without stalling initial DLE/PHY tuning.
const CONN_PARAM_UPDATE_TIMEOUT: Duration = Duration::from_millis(600);
/// Settle interval between active-param upgrade retries when the central has not yet
/// applied an `active_conn_params()` request during `BulkTransfer`.
const BULK_INTERVAL_CHECK_PERIOD: Duration = Duration::from_millis(500);
/// Maximum active-interval upgrade retries per slow episode during a bulk transfer
/// (reset once the link actually reaches active speed or leaves `BulkTransfer`) so a
/// central that refuses 7.5–11.25 ms is never spammed.
const MAX_BULK_UPGRADE_RETRIES: u8 = 3;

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
    pub(crate) params_epoch: u32,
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

    /// Record a central `ConnectionParamsUpdated` event and wake `tune_link` so
    /// any late-arriving idle interval update landing mid-upload triggers immediate
    /// active-interval recovery regardless of how long the central deferred it.
    pub(crate) fn record_conn_params_updated(&self) {
        let mut info = self.info.get();
        info.params_epoch = info.params_epoch.wrapping_add(1);
        self.info.set(info);
        if let Some(w) = self.waker.borrow_mut().take() {
            w.wake();
        }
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

    async fn wait_until_not_bulk_or_params_changed(&self, observed_epoch: u32) {
        core::future::poll_fn(|cx| {
            let info = self.info.get();
            if info.activity != LinkActivity::BulkTransfer || info.params_epoch != observed_epoch {
                core::task::Poll::Ready(())
            } else {
                *self.waker.borrow_mut() = Some(cx.waker().clone());
                core::task::Poll::Pending
            }
        })
        .await;
    }

    async fn wait_for_non_idle(&self) {
        core::future::poll_fn(|cx| {
            let info = self.info.get();
            if info.activity != LinkActivity::Idle || info.last_active.is_none() {
                core::task::Poll::Ready(())
            } else {
                *self.waker.borrow_mut() = Some(cx.waker().clone());
                core::task::Poll::Pending
            }
        })
        .await;
    }
}

fn conn_params_need_active_upgrade(conn_interval: Duration, peripheral_latency: u16) -> bool {
    conn_interval > active_conn_params().max_connection_interval || peripheral_latency > 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinkTuningAction {
    RequestIdleParams,
    RequestActiveParams,
    WaitForActivity,
    WaitIdleUntil(Instant),
    WaitBulkCheck { epoch: u32, until: Instant },
    WaitBulkDone(u32),
}

#[derive(Clone, Copy, Debug, Default)]
struct LinkTuningState {
    relaxed: bool,
    retry_not_before: Option<Instant>,
    bulk_upgrade_retries: u8,
}

impl LinkTuningState {
    fn next_action(
        &mut self,
        monitor: &LinkMonitor,
        now: Instant,
        conn_interval: Duration,
        peripheral_latency: u16,
    ) -> LinkTuningAction {
        let info = monitor.snapshot();

        if self.relaxed {
            if monitor.should_wake_from_relax_at(now) {
                self.relaxed = false;
                self.retry_not_before = Some(now + BULK_INTERVAL_CHECK_PERIOD);
                self.bulk_upgrade_retries = 0;
                return LinkTuningAction::RequestActiveParams;
            }
            return LinkTuningAction::WaitForActivity;
        }

        if monitor.should_relax_at(now) {
            self.relaxed = true;
            self.retry_not_before = None;
            self.bulk_upgrade_retries = 0;
            return LinkTuningAction::RequestIdleParams;
        }

        if info.activity == LinkActivity::BulkTransfer {
            let slow = conn_params_need_active_upgrade(conn_interval, peripheral_latency);
            if slow {
                if let Some(until) = self.retry_not_before {
                    if now < until {
                        return LinkTuningAction::WaitBulkCheck {
                            epoch: info.params_epoch,
                            until,
                        };
                    }
                    self.retry_not_before = None;
                }
                if self.bulk_upgrade_retries < MAX_BULK_UPGRADE_RETRIES {
                    self.bulk_upgrade_retries += 1;
                    self.retry_not_before = Some(now + BULK_INTERVAL_CHECK_PERIOD);
                    return LinkTuningAction::RequestActiveParams;
                }
                return LinkTuningAction::WaitBulkDone(info.params_epoch);
            }

            // Connection is currently fast: reset retry budget so a later drop
            // (e.g. a delayed central idle update) gets a fresh recovery, and
            // park event-driven on `params_epoch` with zero periodic timers.
            self.retry_not_before = None;
            self.bulk_upgrade_retries = 0;
            return LinkTuningAction::WaitBulkDone(info.params_epoch);
        }

        // `LinkActivity::Idle` before `CONN_IDLE_RELAX_DELAY` expires.
        self.retry_not_before = None;
        self.bulk_upgrade_retries = 0;
        let last_active = info.last_active.unwrap_or(now);
        LinkTuningAction::WaitIdleUntil(last_active + CONN_IDLE_RELAX_DELAY)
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

    let mut state = LinkTuningState::default();
    loop {
        let params = conn.params();
        match state.next_action(
            monitor,
            Instant::now(),
            params.conn_interval,
            params.peripheral_latency,
        ) {
            LinkTuningAction::RequestIdleParams => {
                let _ = with_timeout(
                    CONN_PARAM_UPDATE_TIMEOUT,
                    conn.update_connection_params(stack, &idle_conn_params()),
                )
                .await;
            }
            LinkTuningAction::RequestActiveParams => {
                let _ = with_timeout(
                    CONN_PARAM_UPDATE_TIMEOUT,
                    conn.update_connection_params(stack, &active_conn_params()),
                )
                .await;
            }
            LinkTuningAction::WaitForActivity => {
                monitor.wait_for_activity().await;
            }
            LinkTuningAction::WaitIdleUntil(deadline) => {
                let _ = select(Timer::at(deadline), monitor.wait_for_non_idle()).await;
            }
            LinkTuningAction::WaitBulkCheck { epoch, until } => {
                let _ = select(
                    monitor.wait_until_not_bulk_or_params_changed(epoch),
                    Timer::at(until),
                )
                .await;
            }
            LinkTuningAction::WaitBulkDone(epoch) => {
                monitor.wait_until_not_bulk_or_params_changed(epoch).await;
            }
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

        // Fresh connection stays active for CONN_IDLE_RELAX_DELAY (5 s).
        assert!(!monitor.should_relax_at(t0 + Duration::from_secs(4)));
        assert!(monitor.should_relax_at(t0 + CONN_IDLE_RELAX_DELAY));

        // Bulk data RX pins active interval even past 5 s without extra writes.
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

    #[test]
    fn refresh_interrupts_idle_timer_waker_immediately() {
        use core::future::Future;
        use core::pin::pin;
        use core::sync::atomic::{AtomicUsize, Ordering};
        use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

        static WAKES: AtomicUsize = AtomicUsize::new(0);
        unsafe fn clone(_: *const ()) -> RawWaker {
            RawWaker::new(core::ptr::null(), &VTABLE)
        }
        unsafe fn wake(_: *const ()) {
            WAKES.fetch_add(1, Ordering::SeqCst);
        }
        unsafe fn wake_by_ref(_: *const ()) {
            WAKES.fetch_add(1, Ordering::SeqCst);
        }
        unsafe fn drop_waker(_: *const ()) {}
        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, wake, wake_by_ref, drop_waker);

        WAKES.store(0, Ordering::SeqCst);
        // SAFETY: no-op static vtable with null data pointer.
        let waker = unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) };
        let mut cx = Context::from_waker(&waker);

        let t0 = Instant::from_secs(10);
        let monitor = LinkMonitor::new(t0);
        let mut state = LinkTuningState::default();
        let fast = Duration::from_micros(7500);

        // Fresh Idle connection within the 5 s window enters WaitIdleUntil.
        assert_eq!(
            state.next_action(&monitor, t0 + Duration::from_millis(200), fast, 0),
            LinkTuningAction::WaitIdleUntil(t0 + CONN_IDLE_RELAX_DELAY)
        );

        // Polling `wait_for_non_idle` parks and registers our waker.
        let mut fut = pin!(monitor.wait_for_non_idle());
        assert_eq!(fut.as_mut().poll(&mut cx), Poll::Pending);
        assert_eq!(WAKES.load(Ordering::SeqCst), 0);

        // A fast upload starts and finishes into Refreshing well before t0 + 5 s.
        monitor.begin_refresh();
        assert_eq!(WAKES.load(Ordering::SeqCst), 1);
        assert_eq!(fut.as_mut().poll(&mut cx), Poll::Ready(()));

        // Next state-machine step immediately requests idle params (0 s delay).
        assert_eq!(
            state.next_action(&monitor, t0 + Duration::from_millis(350), fast, 0),
            LinkTuningAction::RequestIdleParams
        );
    }

    #[test]
    fn late_idle_update_landing_during_next_upload_triggers_active_recovery() {
        use core::future::Future;
        use core::pin::pin;
        use core::sync::atomic::{AtomicUsize, Ordering};
        use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

        static WAKES: AtomicUsize = AtomicUsize::new(0);
        unsafe fn clone(_: *const ()) -> RawWaker {
            RawWaker::new(core::ptr::null(), &VTABLE)
        }
        unsafe fn wake(_: *const ()) {
            WAKES.fetch_add(1, Ordering::SeqCst);
        }
        unsafe fn wake_by_ref(_: *const ()) {
            WAKES.fetch_add(1, Ordering::SeqCst);
        }
        unsafe fn drop_waker(_: *const ()) {}
        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, wake, wake_by_ref, drop_waker);

        WAKES.store(0, Ordering::SeqCst);
        // SAFETY: no-op static vtable with null data pointer.
        let waker = unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) };
        let mut cx = Context::from_waker(&waker);

        let t0 = Instant::from_secs(10);
        let monitor = LinkMonitor::new(t0);
        let mut state = LinkTuningState::default();
        let fast = Duration::from_micros(7500);
        let slow = Duration::from_millis(150);

        // 1. Refresh transmits idle params; central hasn't applied them yet.
        monitor.begin_refresh();
        assert_eq!(
            state.next_action(&monitor, t0 + Duration::from_millis(100), fast, 0),
            LinkTuningAction::RequestIdleParams
        );

        // 2. Refresh completes quickly and Upload #2 starts before idle update lands.
        monitor.end_refresh();
        monitor.record_activity_at(t0 + Duration::from_millis(400), true);
        assert_eq!(
            state.next_action(&monitor, t0 + Duration::from_millis(400), fast, 0),
            LinkTuningAction::RequestActiveParams
        );

        // 3. `conn.params()` still shows 7.5 ms -> parks event-driven in WaitBulkDone(epoch=0)
        //    with zero periodic timer wakeups.
        assert_eq!(
            state.next_action(&monitor, t0 + Duration::from_millis(450), fast, 0),
            LinkTuningAction::WaitBulkDone(0)
        );
        let mut fut = pin!(monitor.wait_until_not_bulk_or_params_changed(0));
        assert_eq!(fut.as_mut().poll(&mut cx), Poll::Pending);

        // 4. Even 20 seconds later, central applies the delayed 150 ms / latency 4 update
        //    -> `GattConnectionEvent::ConnectionParamsUpdated` wakes `tune_link` immediately!
        monitor.record_conn_params_updated();
        assert_eq!(WAKES.load(Ordering::SeqCst), 1);
        assert_eq!(fut.as_mut().poll(&mut cx), Poll::Ready(()));
        assert_eq!(
            state.next_action(&monitor, t0 + Duration::from_secs(20), slow, 4),
            LinkTuningAction::RequestActiveParams
        );

        // 5. Central applies active params (7.5 ms, latency 0) -> event-driven park at epoch 2.
        monitor.record_conn_params_updated();
        assert_eq!(
            state.next_action(&monitor, t0 + Duration::from_secs(21), fast, 0),
            LinkTuningAction::WaitBulkDone(2)
        );
    }

    #[test]
    fn permanently_slow_central_stops_retrying_after_budget() {
        let t0 = Instant::from_secs(10);
        let monitor = LinkMonitor::new(t0);
        let mut state = LinkTuningState::default();
        let slow_15ms = Duration::from_millis(15);

        // Central repeatedly negotiates 15 ms asynchronously at +90 ms during
        // WaitBulkCheck: holdoff must enforce the full 500 ms spacing before
        // each retry and cap at MAX_BULK_UPGRADE_RETRIES without looping.
        monitor.record_activity_at(t0, true);
        let mut now = t0;
        let mut retries = 0u8;
        let mut parked_epoch = None;
        for _ in 0..16 {
            match state.next_action(&monitor, now, slow_15ms, 0) {
                LinkTuningAction::RequestActiveParams => {
                    retries += 1;
                    // Immediate next iteration enters WaitBulkCheck with 500 ms deadline.
                    let deadline = now + BULK_INTERVAL_CHECK_PERIOD;
                    let epoch_before = monitor.snapshot().params_epoch;
                    assert_eq!(
                        state.next_action(&monitor, now + Duration::from_millis(1), slow_15ms, 0),
                        LinkTuningAction::WaitBulkCheck {
                            epoch: epoch_before,
                            until: deadline,
                        }
                    );
                    // Async slow ConnectionParamsUpdated arrives at +90 ms: must keep
                    // holding off until the full 500 ms deadline, NOT burst retry #2.
                    monitor.record_conn_params_updated();
                    assert_eq!(
                        state.next_action(&monitor, now + Duration::from_millis(90), slow_15ms, 0),
                        LinkTuningAction::WaitBulkCheck {
                            epoch: epoch_before + 1,
                            until: deadline,
                        }
                    );
                    now = deadline;
                }
                LinkTuningAction::WaitBulkCheck { until, .. } => {
                    now = until;
                }
                LinkTuningAction::WaitBulkDone(epoch) => {
                    parked_epoch = Some(epoch);
                    break;
                }
                other => panic!("unexpected action: {other:?}"),
            }
        }
        assert_eq!(retries, MAX_BULK_UPGRADE_RETRIES);
        assert_eq!(parked_epoch, Some(u32::from(MAX_BULK_UPGRADE_RETRIES)));

        // Even if another slow ConnectionParamsUpdated arrives while parked,
        // retry budget stays exhausted and never loops.
        monitor.record_conn_params_updated();
        assert_eq!(
            state.next_action(&monitor, t0 + Duration::from_secs(10), slow_15ms, 0),
            LinkTuningAction::WaitBulkDone(u32::from(MAX_BULK_UPGRADE_RETRIES) + 1)
        );

        // Once the link actually becomes fast, the retry budget resets so a
        // later drop to idle speed recovers cleanly.
        monitor.record_conn_params_updated();
        assert_eq!(
            state.next_action(
                &monitor,
                t0 + Duration::from_secs(11),
                Duration::from_micros(7500),
                0
            ),
            LinkTuningAction::WaitBulkDone(u32::from(MAX_BULK_UPGRADE_RETRIES) + 2)
        );
        monitor.record_conn_params_updated();
        assert_eq!(
            state.next_action(
                &monitor,
                t0 + Duration::from_secs(12),
                Duration::from_millis(150),
                4
            ),
            LinkTuningAction::RequestActiveParams
        );
    }
}
