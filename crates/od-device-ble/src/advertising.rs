//! BLE advertising cadence, startup reachability supervision, MSD telemetry
//! refresh, and explicit disconnect confirmation for offline flash safety.

use embassy_futures::select::{select, select3, Either, Either3};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{with_timeout, Duration, Instant, Timer};
use od_device::control::{build_msd_payload_from, MsdTelemetry};
use trouble_host::prelude::*;

use crate::persistence::ConfigPersistence;
use crate::{Server, OPENDISPLAY_BLE_SERVICE_UUID_16};

/// Fast BLE advertising boost (20–30 ms) during post-boot, post-disconnect, and button-press windows,
/// matching upstream OpenDisplay.
const ADV_INTERVAL_FAST_MIN: Duration = Duration::from_millis(20);
const ADV_INTERVAL_FAST_MAX: Duration = Duration::from_millis(30);
/// Idle BLE advertising interval (1 s), matching upstream OpenDisplay's 1,000 ms ceiling while
/// staying inside Linux's hardcoded 2 s `HCI_LE_CONN_TIMEOUT` and Apple's 1,285 ms guideline.
const ADV_INTERVAL_IDLE: Duration = Duration::from_secs(1);
/// Duration of the fast advertising boost before relaxing to `ADV_INTERVAL_IDLE`.
const ADV_FAST_WINDOW: Duration = Duration::from_secs(3);
/// Length byte plus AD type byte in front of every AD structure.
const AD_HEADER_LEN: usize = 2;

/// Consecutive advertising start failures before declaring BLE startup fatal
/// (~5 s at 250 ms retry cadence) so a pending OTA image can roll back instead
/// of staying unreachable while a monitor task keeps feeding the watchdog.
const MAX_STARTUP_ADV_FAILURES: u8 = 20;
/// Maximum wall-clock time from BLE bring-up until first successful advertising
/// start. Bounds an indefinitely pending `peripheral.advertise()` call even when
/// the controller never returns an error and the executor stays live.
const STARTUP_ADV_DEADLINE: Duration = Duration::from_secs(10);
/// Minimum stable runtime after first successful BLE advertisement before confirming
/// boot/OTA health (`OD-97`). Matches `ADV_FAST_WINDOW` so routine boots add zero extra wakeups.
const HEALTHY_STABLE_WINDOW: Duration = ADV_FAST_WINDOW;
/// Backoff interval when `confirm_advertising_healthy()` is temporarily unsettled
/// (e.g. low battery or transient flash error), preventing any tight retry loop.
const HEALTHY_RETRY_INTERVAL: Duration = Duration::from_secs(30);
/// Drain window after dropping an active `Advertiser` so `trouble-host`'s runner
/// finishes `LE Set Advertising Enable (false)` in the controller before blocking
/// flash erases execute inside `confirm_advertising_healthy()`.
const ADV_STOP_DRAIN: Duration = Duration::from_millis(50);

static MSD_TELEMETRY_CHANGED: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Notify the BLE advertising loop that live MSD telemetry (buttons, battery, temperature) changed.
pub fn notify_msd_telemetry_changed() {
    MSD_TELEMETRY_CHANGED.signal(());
}

fn advertising_params(fast: bool) -> AdvertisementParameters {
    let (interval_min, interval_max) = if fast {
        (ADV_INTERVAL_FAST_MIN, ADV_INTERVAL_FAST_MAX)
    } else {
        (ADV_INTERVAL_IDLE, ADV_INTERVAL_IDLE)
    };
    AdvertisementParameters {
        interval_min,
        interval_max,
        ..Default::default()
    }
}

fn advertising_deadline(
    deadline: Instant,
    previous_press: u8,
    telemetry: MsdTelemetry,
    now: Instant,
) -> Instant {
    if telemetry.loop_counter != previous_press {
        now + ADV_FAST_WINDOW
    } else {
        deadline
    }
}

async fn wait_telemetry_changed<P: ConfigPersistence>(persistence: &P, initial: MsdTelemetry) {
    let initial_payload = build_msd_payload_from(initial);
    loop {
        if build_msd_payload_from(persistence.msd_telemetry()) != initial_payload {
            return;
        }
        MSD_TELEMETRY_CHANGED.wait().await;
    }
}

/// Flags (3 B) + manufacturer data (2 B header + 2 B company + payload) leave this much of the
/// 31-byte advertising packet for the name's AD structure (2 B header + name bytes).
fn encode_advertising_data(
    name: &str,
    telemetry: MsdTelemetry,
    adv_out: &mut [u8; 31],
    scan_out: &mut [u8; 31],
) -> (usize, usize) {
    let msd = build_msd_payload_from(telemetry);
    let flags = AdStructure::Flags(LE_GENERAL_DISCOVERABLE | BR_EDR_NOT_SUPPORTED);
    let manufacturer = AdStructure::ManufacturerSpecificData {
        company_identifier: od_proto::identity::MANUFACTURER_ID,
        payload: &msd,
    };
    // The complete name goes in the advertisement when it fits (passive scanners see it).
    // Otherwise the advertisement carries as much of it as fits, flagged as shortened, and the
    // scan response (always) carries the complete name for active scanners.
    let adv_len = match AdStructure::encode_slice(
        &[
            flags,
            manufacturer,
            AdStructure::CompleteLocalName(name.as_bytes()),
        ],
        adv_out,
    ) {
        Ok(len) => len,
        Err(_) => {
            let bare = AdStructure::encode_slice(&[flags, manufacturer], adv_out).unwrap_or(0);
            let room = adv_out
                .len()
                .saturating_sub(bare)
                .saturating_sub(AD_HEADER_LEN);
            let shortened = &name.as_bytes()[..floor_char_boundary(name, room)];
            if shortened.is_empty() {
                bare
            } else {
                AdStructure::encode_slice(
                    &[
                        flags,
                        manufacturer,
                        AdStructure::ShortenedLocalName(shortened),
                    ],
                    adv_out,
                )
                .unwrap_or(bare)
            }
        }
    };
    let services = [OPENDISPLAY_BLE_SERVICE_UUID_16.to_le_bytes()];
    let scan_len = AdStructure::encode_slice(
        &[
            AdStructure::CompleteServiceUuids16(&services),
            AdStructure::CompleteLocalName(name.as_bytes()),
        ],
        scan_out,
    )
    .or_else(|_| {
        AdStructure::encode_slice(&[AdStructure::CompleteServiceUuids16(&services)], scan_out)
    })
    .unwrap_or(0);
    (adv_len, scan_len)
}

/// Largest prefix length `<= max` that ends on a UTF-8 character boundary.
fn floor_char_boundary(text: &str, max: usize) -> usize {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// Permission to retry advertising after a drain attempt. A timeout permits
/// retrying but cannot authorize offline flash work.
pub(crate) struct ReadyToAdvertise {
    pub(crate) confirmed_offline: bool,
}

impl ReadyToAdvertise {
    pub(crate) const fn initial() -> Self {
        Self {
            confirmed_offline: true,
        }
    }

    pub(crate) fn prepare_advertising(self, startup: &mut AdvStartupSupervisor) {
        // An overdue confirmation may otherwise run before the first new
        // advertise attempt, even though we skipped on_ble_offline().
        // Latch `unconfirmed_disconnect` on timeout so `on_advertise_ok`
        // cannot re-arm `confirm_advertising_healthy()` until a subsequent
        // disconnect is explicitly confirmed.
        startup.on_disconnect_outcome(self.confirmed_offline);
    }
}

/// Zero-sized typestate token proving a connection is active and must be
/// passed to [`drain_disconnect`] to recover [`ReadyToAdvertise`].
pub(crate) struct ActiveConnection(());

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AdvStartupAction {
    None,
    FatalUnreachable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StartupAdvTimeout;

/// Await `peripheral.advertise(...)` bounded by `deadline` during initial BLE
/// bring-up. Once first advertising succeeds, `deadline` is `None` so later
/// advertising restarts and central waiting are never subject to the startup
/// deadline.
async fn await_advertise_with_startup_deadline<T, E, F>(
    adv_fut: F,
    deadline: Option<Instant>,
) -> Result<Result<T, E>, StartupAdvTimeout>
where
    F: core::future::Future<Output = Result<T, E>>,
{
    match deadline {
        Some(dl) => match select(adv_fut, Timer::at(dl)).await {
            Either::First(res) => Ok(res),
            Either::Second(()) => Err(StartupAdvTimeout),
        },
        None => Ok(adv_fut.await),
    }
}

/// Tracks BLE startup advertising bring-up and OTA confirmation independently
/// of flash preparation.
pub(crate) struct AdvStartupSupervisor {
    ever_advertised: bool,
    last_adv_ok: bool,
    unconfirmed_disconnect: bool,
    next_confirm_at: Option<Instant>,
    confirmed: bool,
    consecutive_failures: u8,
    deadline: Instant,
}

impl AdvStartupSupervisor {
    pub(crate) fn new(started_at: Instant) -> Self {
        Self {
            ever_advertised: false,
            last_adv_ok: false,
            unconfirmed_disconnect: false,
            next_confirm_at: None,
            confirmed: false,
            consecutive_failures: 0,
            deadline: started_at + STARTUP_ADV_DEADLINE,
        }
    }

    fn startup_deadline(&self) -> Option<Instant> {
        (!self.ever_advertised).then_some(self.deadline)
    }

    /// Next wake deadline to qualify or retry the healthy milestone once advertising
    /// has started, or `None` once confirmed (or before first advertisement).
    fn confirm_deadline(&self) -> Option<Instant> {
        if self.confirmed {
            return None;
        }
        self.next_confirm_at
    }

    /// Returns `true` when advertising succeeded on the last cycle, no disconnect
    /// remains unconfirmed, and the stable runtime (or retry backoff) deadline has
    /// elapsed, ready to confirm offline before starting the next advertising window.
    pub(crate) fn confirm_due(&self, now: Instant) -> bool {
        !self.confirmed
            && !self.unconfirmed_disconnect
            && self.last_adv_ok
            && self.next_confirm_at.is_some_and(|target| now >= target)
    }

    pub(crate) fn on_advertise_ok(&mut self, now: Instant) {
        self.ever_advertised = true;
        self.last_adv_ok = true;
        self.consecutive_failures = 0;
        if !self.confirmed && !self.unconfirmed_disconnect {
            let _ = self
                .next_confirm_at
                .get_or_insert(now + HEALTHY_STABLE_WINDOW);
        }
    }

    fn on_disconnect_outcome(&mut self, confirmed_offline: bool) {
        if confirmed_offline {
            self.unconfirmed_disconnect = false;
        } else {
            self.unconfirmed_disconnect = true;
            self.invalidate_stable_window();
        }
    }

    fn invalidate_stable_window(&mut self) {
        self.last_adv_ok = false;
        if !self.confirmed {
            self.next_confirm_at = None;
        }
    }

    pub(crate) fn on_confirm_result(&mut self, settled: bool, now: Instant) {
        if settled {
            self.confirmed = true;
            self.next_confirm_at = None;
        } else {
            self.next_confirm_at = Some(now + HEALTHY_RETRY_INTERVAL);
        }
    }

    fn on_advertise_err(&mut self, now: Instant) -> AdvStartupAction {
        self.last_adv_ok = false;
        if !self.confirmed {
            self.next_confirm_at = None;
        }
        if self.ever_advertised {
            return AdvStartupAction::None;
        }
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= MAX_STARTUP_ADV_FAILURES || now >= self.deadline {
            AdvStartupAction::FatalUnreachable
        } else {
            AdvStartupAction::None
        }
    }

    fn on_advertise_timeout(&self) -> AdvStartupAction {
        if self.ever_advertised {
            AdvStartupAction::None
        } else {
            AdvStartupAction::FatalUnreachable
        }
    }
}

/// Shared advertising and connection-acceptance state machine used by both
/// untuned and tuned peripheral loops so telemetry updates, fast/idle backoff,
/// error logging, and attribute-server setup stay consistent everywhere.
pub(crate) async fn accept_next_connection<
    'stack,
    'server,
    'values,
    C: Controller,
    P: ConfigPersistence,
>(
    ready: ReadyToAdvertise,
    peripheral: &mut Peripheral<'stack, C, DefaultPacketPool>,
    server: &'server Server<'values>,
    name: &str,
    persistence: &mut P,
    adv_logged: &mut bool,
    startup: &mut AdvStartupSupervisor,
) -> (
    GattConnection<'stack, 'server, DefaultPacketPool>,
    ActiveConnection,
) {
    ready.prepare_advertising(startup);
    // Each connection attempt starts at boot or after a disconnect. Refreshing
    // the advertisement for sensor changes must preserve the original deadline.
    let mut fast_until = Instant::now() + ADV_FAST_WINDOW;
    let mut previous_press = persistence.msd_telemetry().loop_counter;
    let mut advertiser_stop_pending = false;
    loop {
        if startup.confirm_due(Instant::now()) {
            if advertiser_stop_pending {
                // Dropping `Advertiser` only queues `LeSetAdvEnable(false)` in
                // `trouble-host`'s runner; yield and wait briefly so the controller
                // finishes disabling advertising before any blocking flash erase.
                Timer::after(ADV_STOP_DRAIN).await;
            }
            let settled = persistence.confirm_advertising_healthy().await;
            startup.on_confirm_result(settled, Instant::now());
        }
        let advertised_telemetry = persistence.msd_telemetry();
        let now = Instant::now();
        fast_until = advertising_deadline(fast_until, previous_press, advertised_telemetry, now);
        previous_press = advertised_telemetry.loop_counter;
        let fast_adv = now < fast_until;
        let mut advertisement = [0; 31];
        let mut scan_data = [0; 31];
        let (advertisement_len, scan_data_len) = encode_advertising_data(
            name,
            advertised_telemetry,
            &mut advertisement,
            &mut scan_data,
        );
        let advertiser = match await_advertise_with_startup_deadline(
            peripheral.advertise(
                &advertising_params(fast_adv),
                Advertisement::ConnectableScannableUndirected {
                    adv_data: &advertisement[..advertisement_len],
                    scan_data: &scan_data[..scan_data_len],
                },
            ),
            startup.startup_deadline(),
        )
        .await
        {
            Ok(Ok(adv)) => {
                if !*adv_logged {
                    persistence.on_ble_status(format_args!(
                        "advertising started adv_len={advertisement_len} scan_len={scan_data_len}"
                    ));
                    *adv_logged = true;
                }
                let was_unconfirmed_start = startup.confirm_deadline().is_none();
                startup.on_advertise_ok(Instant::now());
                // Align `fast_until` with the freshly armed `confirm_deadline` so
                // routine boots wake once at the exact 3 s boundary instead of twice.
                if fast_adv && was_unconfirmed_start {
                    if let Some(cd) = startup.confirm_deadline() {
                        fast_until = fast_until.max(cd);
                    }
                }
                adv
            }
            Ok(Err(err)) => {
                *adv_logged = false;
                advertiser_stop_pending = false;
                persistence.on_ble_status(format_args!("advertise failed: {err:?}"));
                if startup.on_advertise_err(Instant::now()) == AdvStartupAction::FatalUnreachable {
                    persistence.on_ble_fatal(format_args!(
                        "BLE startup advertising failed {} times",
                        MAX_STARTUP_ADV_FAILURES
                    ));
                }
                Timer::after(Duration::from_millis(250)).await;
                continue;
            }
            Err(StartupAdvTimeout) => {
                *adv_logged = false;
                advertiser_stop_pending = false;
                if startup.on_advertise_timeout() == AdvStartupAction::FatalUnreachable {
                    persistence.on_ble_fatal(format_args!(
                        "BLE startup advertising timed out after {}s",
                        STARTUP_ADV_DEADLINE.as_secs()
                    ));
                }
                Timer::after(Duration::from_millis(250)).await;
                continue;
            }
        };
        let next_timer = match (fast_adv.then_some(fast_until), startup.confirm_deadline()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let pending_conn = if let Some(deadline) = next_timer {
            match select3(
                advertiser.accept(),
                wait_telemetry_changed(persistence, advertised_telemetry),
                Timer::at(deadline),
            )
            .await
            {
                Either3::First(Ok(conn)) => {
                    advertiser_stop_pending = false;
                    conn
                }
                Either3::First(Err(err)) => {
                    *adv_logged = false;
                    advertiser_stop_pending = false;
                    startup.invalidate_stable_window();
                    persistence.on_ble_status(format_args!("accept failed: {err:?}"));
                    Timer::after(Duration::from_millis(100)).await;
                    continue;
                }
                Either3::Second(()) => {
                    advertiser_stop_pending = true;
                    continue;
                }
                Either3::Third(()) => {
                    advertiser_stop_pending = true;
                    continue;
                }
            }
        } else {
            match select(
                advertiser.accept(),
                wait_telemetry_changed(persistence, advertised_telemetry),
            )
            .await
            {
                Either::First(Ok(conn)) => {
                    advertiser_stop_pending = false;
                    conn
                }
                Either::First(Err(err)) => {
                    *adv_logged = false;
                    advertiser_stop_pending = false;
                    startup.invalidate_stable_window();
                    persistence.on_ble_status(format_args!("accept failed: {err:?}"));
                    Timer::after(Duration::from_millis(100)).await;
                    continue;
                }
                Either::Second(()) => {
                    advertiser_stop_pending = true;
                    continue;
                }
            }
        };
        match pending_conn.with_attribute_server(server) {
            Ok(connection) => return (connection, ActiveConnection(())),
            Err(err) => {
                *adv_logged = false;
                startup.invalidate_stable_window();
                persistence.on_ble_status(format_args!("gatt server attach failed: {err:?}"));
                Timer::after(Duration::from_millis(250)).await;
            }
        }
    }
}

/// Explicit evidence of whether `GattConnectionEvent::Disconnected` has already
/// been consumed from `connection.next()`.
///
/// We must not infer completion from `!connection.raw().is_connected()`: in
/// `trouble-host 0.8.0`, `request_disconnect()` immediately transitions the
/// connection out of `Connected` into `DisconnectRequest` before the controller
/// emits `HCI_Disconnection_Complete`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DisconnectState {
    Pending,
    Observed,
}

async fn wait_for_disconnect_event<F, Fut>(
    state: DisconnectState,
    timeout: Duration,
    mut next_is_disconnect: F,
) -> bool
where
    F: FnMut() -> Fut,
    Fut: core::future::Future<Output = bool>,
{
    if state == DisconnectState::Observed {
        return true;
    }
    matches!(
        with_timeout(timeout, async { while !next_is_disconnect().await {} }).await,
        Ok(())
    )
}

/// Wait briefly for `GattConnectionEvent::Disconnected` unless it was already
/// consumed while serving the connection. Returns `true` only on explicit event
/// confirmation.
async fn wait_for_disconnect<'stack, 'server>(
    connection: &GattConnection<'stack, 'server, DefaultPacketPool>,
    state: DisconnectState,
    timeout: Duration,
) -> bool {
    wait_for_disconnect_event(state, timeout, || async {
        matches!(
            connection.next().await,
            GattConnectionEvent::Disconnected { .. }
        )
    })
    .await
}

/// Disconnect the live BLE link, wait for `GattConnectionEvent::Disconnected`,
/// and settle a due healthy-boot/OTA confirmation offline before rebooting.
/// If the link does not disconnect within the drain budget, skip offline flash
/// work so blocking SPI flash writes never run over a live radio link.
pub(crate) async fn disconnect_and_confirm_before_reboot<'stack, 'server, P: ConfigPersistence>(
    connection: &GattConnection<'stack, 'server, DefaultPacketPool>,
    startup: &mut AdvStartupSupervisor,
    persistence: &mut P,
) {
    if startup.confirm_due(Instant::now()) {
        connection.raw().disconnect();
        if wait_for_disconnect(connection, DisconnectState::Pending, Duration::from_secs(2)).await {
            let settled = persistence.confirm_advertising_healthy().await;
            startup.on_confirm_result(settled, Instant::now());
        }
    }
}

/// Upper bound for waiting on `HCI_Disconnection_Complete` during session teardown:
/// BLE 5.x Core Spec Vol 6 Part B §4.5.2 allows `connSupervisionTimeout` up to `32 s`,
/// plus a `3 s` HCI scheduling margin so RF link-loss disconnects complete cleanly.
const DRAIN_DISCONNECT_TIMEOUT: Duration = Duration::from_secs(35);

/// Consume an active [`GattConnection`] and wait for `GattConnectionEvent::Disconnected`
/// (unless already observed) so single-connection controllers free the connection slot
/// and callers know whether offline flash maintenance and sleep/shutdown release are safe.
pub(crate) async fn drain_disconnect<'stack, 'server>(
    connection: GattConnection<'stack, 'server, DefaultPacketPool>,
    _active: ActiveConnection,
    disconnect_state: DisconnectState,
) -> ReadyToAdvertise {
    if disconnect_state == DisconnectState::Pending {
        connection.raw().disconnect();
    }
    let confirmed =
        wait_for_disconnect(&connection, disconnect_state, DRAIN_DISCONNECT_TIMEOUT).await;
    drop(connection);
    ReadyToAdvertise {
        confirmed_offline: confirmed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Value of the first AD structure of `ad_type` in `data`.
    fn ad_value(data: &[u8], ad_type: u8) -> Option<&[u8]> {
        let mut rest = data;
        while let [len, tail @ ..] = rest {
            let len = usize::from(*len);
            if len == 0 || tail.len() < len {
                return None;
            }
            let (structure, next) = tail.split_at(len);
            if structure[0] == ad_type {
                return Some(&structure[1..]);
            }
            rest = next;
        }
        None
    }

    #[test]
    fn only_button_presses_renew_fast_advertising() {
        let deadline = Instant::from_secs(10);
        let mut sample = MsdTelemetry {
            battery_mv: 3970,
            temperature_half_c: 52,
            ..Default::default()
        };
        sample.extra_dynamic_data[0] = 1;
        for seconds in [5, 10, 15] {
            assert_eq!(
                advertising_deadline(deadline, 0, sample, Instant::from_secs(seconds)),
                deadline
            );
        }
        let now = Instant::from_secs(16);
        sample.loop_counter = 1;
        assert_eq!(
            advertising_deadline(deadline, 0, sample, now),
            now + ADV_FAST_WINDOW
        );
        sample.loop_counter = 0;
        assert_eq!(
            advertising_deadline(deadline, u8::MAX, sample, now),
            now + ADV_FAST_WINDOW
        );
    }

    #[test]
    fn long_names_use_scan_response_and_shortened_advertised_name() {
        const SHORTENED_LOCAL_NAME: u8 = 0x08;
        const COMPLETE_LOCAL_NAME: u8 = 0x09;
        for (name, adv_complete) in [("OD-nRF52", true), ("Bedroom Mono", false)] {
            let (mut adv, mut scan) = ([0u8; 31], [0u8; 31]);
            let (adv_len, scan_len) =
                encode_advertising_data(name, MsdTelemetry::default(), &mut adv, &mut scan);
            let (adv, scan) = (&adv[..adv_len], &scan[..scan_len]);
            assert_eq!(ad_value(scan, COMPLETE_LOCAL_NAME), Some(name.as_bytes()));
            if adv_complete {
                assert_eq!(ad_value(adv, COMPLETE_LOCAL_NAME), Some(name.as_bytes()));
            } else {
                let short = ad_value(adv, SHORTENED_LOCAL_NAME).expect("shortened name");
                assert!(!short.is_empty() && name.as_bytes().starts_with(short));
                assert_eq!(ad_value(adv, COMPLETE_LOCAL_NAME), None);
            }
            assert!(
                ad_value(adv, 0xFF).is_some(),
                "manufacturer data stays in the advert"
            );
        }
    }

    #[test]
    fn adv_startup_supervisor_confirms_once_and_flags_repeated_startup_failures() {
        let t0 = Instant::from_secs(100);
        let t_stable = t0 + HEALTHY_STABLE_WINDOW;
        // Normal startup clears startup deadline on first advertise, waits out the stable
        // runtime interval, then confirms offline once confirmation settles.
        let mut sup = AdvStartupSupervisor::new(t0);
        assert_eq!(sup.startup_deadline(), Some(t0 + STARTUP_ADV_DEADLINE));
        assert_eq!(sup.confirm_deadline(), None);
        assert!(!sup.confirm_due(t_stable));
        sup.on_advertise_ok(t0);
        // Startup deadline clears immediately once advertising succeeds (normal waiting is unbounded).
        assert_eq!(sup.startup_deadline(), None);
        assert_eq!(sup.confirm_deadline(), Some(t_stable));
        // Before the stable runtime interval elapses, do not confirm yet.
        assert!(!sup.confirm_due(t0 + Duration::from_secs(1)));
        // An accept/advertise error clears last_adv_ok AND resets next_confirm_at so
        // confirmation requires a full fresh HEALTHY_STABLE_WINDOW of clean advertising.
        sup.invalidate_stable_window();
        assert_eq!(sup.confirm_deadline(), None);
        assert!(!sup.confirm_due(t_stable));
        sup.on_advertise_ok(t_stable);
        let t_stable_after_err = t_stable + HEALTHY_STABLE_WINDOW;
        assert_eq!(sup.confirm_deadline(), Some(t_stable_after_err));
        assert!(!sup.confirm_due(t_stable));
        assert!(sup.confirm_due(t_stable_after_err));
        // Unsettled confirmation (e.g. transient flash error or low battery) backs off before retrying.
        sup.on_confirm_result(false, t_stable_after_err);
        assert_eq!(
            sup.confirm_deadline(),
            Some(t_stable_after_err + HEALTHY_RETRY_INTERVAL)
        );
        assert!(!sup.confirm_due(t_stable_after_err + Duration::from_secs(1)));
        let t_retry = t_stable_after_err + HEALTHY_RETRY_INTERVAL;
        assert!(sup.confirm_due(t_retry));
        sup.on_confirm_result(true, t_retry);
        assert_eq!(sup.confirm_deadline(), None);
        assert!(!sup.confirm_due(t_retry + Duration::from_secs(2)));
        for _ in 0..MAX_STARTUP_ADV_FAILURES + 5 {
            assert_eq!(
                sup.on_advertise_err(t0 + STARTUP_ADV_DEADLINE),
                AdvStartupAction::None
            );
        }
        assert_eq!(sup.on_advertise_timeout(), AdvStartupAction::None);
        sup.on_advertise_ok(t_stable + Duration::from_secs(3));
        assert!(!sup.confirm_due(t_stable + Duration::from_secs(3)));

        // Transient startup errors below the bound still confirm once advertising succeeds & stabilizes.
        let mut transient = AdvStartupSupervisor::new(t0);
        for _ in 0..MAX_STARTUP_ADV_FAILURES - 1 {
            assert_eq!(transient.on_advertise_err(t0), AdvStartupAction::None);
        }
        transient.on_advertise_ok(t0);
        assert!(!transient.confirm_due(t0));
        assert!(transient.confirm_due(t_stable));

        // Repeated startup failures trigger FatalUnreachable without confirming healthy.
        let mut failing = AdvStartupSupervisor::new(t0);
        for _ in 0..MAX_STARTUP_ADV_FAILURES - 1 {
            assert_eq!(failing.on_advertise_err(t0), AdvStartupAction::None);
        }
        assert_eq!(
            failing.on_advertise_err(t0),
            AdvStartupAction::FatalUnreachable
        );
        assert!(!failing.confirm_due(t_stable));

        // Deadline expiry triggers FatalUnreachable independently of the error counter.
        let mut stalled = AdvStartupSupervisor::new(t0);
        assert_eq!(
            stalled.on_advertise_err(t0 + STARTUP_ADV_DEADLINE),
            AdvStartupAction::FatalUnreachable
        );
        assert_eq!(
            stalled.on_advertise_timeout(),
            AdvStartupAction::FatalUnreachable
        );
    }

    #[test]
    fn permanently_pending_advertise_times_out_before_first_start_only() {
        use core::future::Future;
        use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

        fn block_on<F: Future>(fut: F) -> F::Output {
            const VTABLE: RawWakerVTable =
                RawWakerVTable::new(|d| RawWaker::new(d, &VTABLE), |_| {}, |_| {}, |_| {});
            let waker = unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) };
            let mut cx = Context::from_waker(&waker);
            let mut fut = core::pin::pin!(fut);
            loop {
                if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
                    return v;
                }
                core::hint::spin_loop();
            }
        }

        let started = Instant::now();
        let sup = AdvStartupSupervisor::new(started);
        assert!(sup.startup_deadline().is_some());

        // Permanently pending advertise future must time out with an otherwise live executor.
        let short_deadline = started + Duration::from_millis(20);
        let res = block_on(await_advertise_with_startup_deadline(
            core::future::pending::<Result<(), ()>>(),
            Some(short_deadline),
        ));
        assert_eq!(res, Err(StartupAdvTimeout));
        assert_eq!(
            sup.on_advertise_timeout(),
            AdvStartupAction::FatalUnreachable
        );

        // Once advertising succeeds (deadline = None), a ready future completes without a deadline.
        let ready = block_on(await_advertise_with_startup_deadline(
            async { Ok::<u8, ()>(7) },
            None,
        ));
        assert_eq!(ready, Ok(Ok(7)));
    }

    #[test]
    fn disconnect_timeout_invalidates_due_confirmation_until_advertising_is_stable_again() {
        let start = Instant::from_secs(100);
        let due = start + HEALTHY_STABLE_WINDOW;
        let mut startup = AdvStartupSupervisor::new(start);
        startup.on_advertise_ok(start);
        ReadyToAdvertise {
            confirmed_offline: true,
        }
        .prepare_advertising(&mut startup);
        assert!(startup.confirm_due(due));
        ReadyToAdvertise {
            confirmed_offline: false,
        }
        .prepare_advertising(&mut startup);
        assert!(!startup.confirm_due(due));
        assert_eq!(startup.confirm_deadline(), None);
        // Even if advertising restarts and runs past the stable window, an unconfirmed
        // disconnect must keep `confirm_advertising_healthy()` blocked until a subsequent
        // disconnect is explicitly confirmed.
        startup.on_advertise_ok(due);
        assert_eq!(startup.confirm_deadline(), None);
        assert!(!startup.confirm_due(due));
        assert!(!startup.confirm_due(due + HEALTHY_STABLE_WINDOW));

        // Once a subsequent disconnect IS confirmed, a fresh stable window can arm again.
        let later = due + HEALTHY_STABLE_WINDOW;
        ReadyToAdvertise {
            confirmed_offline: true,
        }
        .prepare_advertising(&mut startup);
        startup.on_advertise_ok(later);
        assert!(!startup.confirm_due(later));
        assert!(startup.confirm_due(later + HEALTHY_STABLE_WINDOW));
    }

    #[test]
    fn wait_for_disconnect_requires_explicit_event_or_prior_observation() {
        use core::future::Future;
        use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

        fn block_on<F: Future>(fut: F) -> F::Output {
            const VTABLE: RawWakerVTable =
                RawWakerVTable::new(|d| RawWaker::new(d, &VTABLE), |_| {}, |_| {}, |_| {});
            let waker = unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) };
            let mut cx = Context::from_waker(&waker);
            let mut fut = core::pin::pin!(fut);
            loop {
                if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
                    return v;
                }
                core::hint::spin_loop();
            }
        }

        // Already-observed remote disconnect returns true immediately without polling next().
        let mut polls = 0usize;
        let observed = block_on(wait_for_disconnect_event(
            DisconnectState::Observed,
            Duration::from_millis(20),
            || {
                polls += 1;
                async { panic!("must not poll after Disconnected was already observed") }
            },
        ));
        assert!(observed);
        assert_eq!(polls, 0);

        // Local disconnect request (Pending) must ignore non-disconnect events and wait until
        // an explicit Disconnected event arrives.
        let mut seq = [false, false, true].into_iter();
        let mut consumed = 0usize;
        let confirmed = block_on(wait_for_disconnect_event(
            DisconnectState::Pending,
            Duration::from_millis(200),
            || {
                consumed += 1;
                let is_disc = seq.next().unwrap_or(false);
                async move { is_disc }
            },
        ));
        assert!(confirmed);
        assert_eq!(consumed, 3);

        // When no Disconnected event arrives before the deadline, return false (skip offline work).
        let timed_out = block_on(wait_for_disconnect_event(
            DisconnectState::Pending,
            Duration::from_millis(20),
            core::future::pending::<bool>,
        ));
        assert!(!timed_out);
    }
}
