//! Centralized BLE GATT notification gating, v1 sealing, and session teardown
//! (`A8`, `A10`, `A11`).
//!
//! Every outbound GATT notification in `od-device-ble` routes through this
//! module so CCCD subscription (`should_notify`), ATT MTU payload capacity,
//! bounded send deadlines, and fail-closed v1 sealing cannot be bypassed.

use embassy_futures::select::{select, Either};
use embassy_time::{Instant, Timer};
use od_device::control::TransferTimings;
use od_device::sec2_dispatch::seal_v1_reply_session;
use od_device::security::DeviceAuthSession;
use od_device::DisplaySink;
use trouble_host::prelude::*;

use crate::persistence::ConfigPersistence;
use crate::{Client, CHARACTERISTIC_CAPACITY};

/// Negotiated ATT notification value capacity (`ATT_MTU - 3`), clamped to the
/// local characteristic buffer ceiling (`CHARACTERISTIC_CAPACITY`).
#[inline]
pub(crate) fn att_payload_cap(connection: &GattConnection<'_, '_, DefaultPacketPool>) -> usize {
    usize::from(connection.raw().att_mtu().saturating_sub(3)).min(CHARACTERISTIC_CAPACITY)
}

/// Returns `true` when CCCD notifications are enabled and `payload_len` fits
/// inside the negotiated ATT notification value capacity (`trouble-host 0.8.0`
/// returns `Ok(())` when unsubscribed and silently truncates oversized values, `A10`).
#[inline]
pub(crate) fn can_send_notify(
    command: &Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    connection: &GattConnection<'_, '_, DefaultPacketPool>,
    payload_len: usize,
) -> bool {
    command.should_notify(connection) && payload_len <= att_payload_cap(connection)
}

/// Sends a single GATT notification bounded by `deadline`, enforcing
/// [`can_send_notify`] before calling `trouble-host::notify_raw`.
pub(crate) async fn try_notify_bounded(
    command: &Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    connection: &GattConnection<'_, '_, DefaultPacketPool>,
    payload: &[u8],
    deadline: Instant,
) -> bool {
    if !can_send_notify(command, connection, payload.len()) {
        return false;
    }
    matches!(
        select(
            command.notify_raw(connection, payload, false),
            Timer::at(deadline)
        )
        .await,
        Either::First(Ok(()))
    )
}

/// Central teardown helper guaranteeing no timeout, notify failure, or control
/// command (`CMD_POWER_OFF`) can leave a switched panel rail energized or drop
/// transfer telemetry.
pub(crate) async fn teardown_session<const FRAME: usize, S: DisplaySink, P: ConfigPersistence>(
    client: &mut Client<'_, FRAME>,
    sink: &mut S,
    persistence: &mut P,
    timings: &mut TransferTimings,
    connection: &GattConnection<'_, '_, DefaultPacketPool>,
    initiate_disconnect: bool,
) {
    if client.disconnect() {
        sink.abort().await;
    }
    persistence.on_ble_transfer_active(false);
    if timings.has_activity() {
        persistence.on_transfer_timings(timings);
        timings.reset();
    }
    if initiate_disconnect {
        connection.raw().disconnect();
    }
}

/// Sends a GATT notification bounded by `deadline`, running [`teardown_session`]
/// and returning `false` if subscription/capacity fails, sending fails, or
/// `deadline` expires.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn notify_or_teardown<const FRAME: usize, S: DisplaySink, P: ConfigPersistence>(
    command: &Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    connection: &GattConnection<'_, '_, DefaultPacketPool>,
    payload: &[u8],
    deadline: Instant,
    client: &mut Client<'_, FRAME>,
    sink: &mut S,
    persistence: &mut P,
    timings: &mut TransferTimings,
) -> bool {
    if try_notify_bounded(command, connection, payload, deadline).await {
        true
    } else {
        teardown_session(client, sink, persistence, timings, connection, true).await;
        false
    }
}

/// Seals `plain_reply` under `encrypted_opcode` when present (failing closed
/// with teardown instead of ever falling back to plaintext, `A8`), then sends
/// via [`notify_or_teardown`].
#[allow(clippy::too_many_arguments)]
pub(crate) async fn seal_and_notify_or_teardown<
    const FRAME: usize,
    S: DisplaySink,
    P: ConfigPersistence,
>(
    command: &Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    connection: &GattConnection<'_, '_, DefaultPacketPool>,
    auth: &mut DeviceAuthSession,
    encrypted_opcode: Option<u16>,
    plain_reply: &[u8],
    deadline: Instant,
    client: &mut Client<'_, FRAME>,
    sink: &mut S,
    persistence: &mut P,
    timings: &mut TransferTimings,
) -> bool {
    let mut sealed_buf = [0u8; 288];
    let tx_slice: &[u8] = if let Some(op) = encrypted_opcode {
        let Some(n) = seal_v1_reply_session(
            auth,
            persistence.aes_engine(),
            op,
            plain_reply,
            Instant::now().as_millis(),
            &mut sealed_buf,
        ) else {
            teardown_session(client, sink, persistence, timings, connection, true).await;
            return false;
        };
        &sealed_buf[..n]
    } else {
        plain_reply
    };
    notify_or_teardown(
        command,
        connection,
        tx_slice,
        deadline,
        client,
        sink,
        persistence,
        timings,
    )
    .await
}
