//! Centralized BLE GATT notification gating, v1 sealing, and session teardown
//! (`A8`, `A10`, `A11`).
//!
//! Every outbound GATT notification in `od-device-ble` routes through this
//! module so CCCD subscription (`should_notify`), ATT MTU payload capacity,
//! bounded send deadlines, and fail-closed v1 sealing cannot be bypassed.

use embassy_futures::select::{select, Either};
use embassy_time::{Instant, Timer};
use od_device::control::TransferTimings;
use od_device::security::{seal_v1_reply_session, DeviceAuthSession};
use od_device::DisplaySink;
use od_proto::generated::wire_constants as wire;
use trouble_host::prelude::*;

use crate::persistence::ConfigPersistence;
use crate::{Client, CHARACTERISTIC_CAPACITY};

/// Outbound reply protection mode matching the inbound command's security wrapper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReplyProtection {
    Plain,
    V1(u16),
    #[cfg(feature = "sec2-ecdh")]
    Sec2,
}

impl ReplyProtection {
    /// Returns `true` when the outbound reply must be sealed before transmission.
    #[inline]
    pub(crate) const fn is_protected(self) -> bool {
        !matches!(self, Self::Plain)
    }

    /// Maximum plaintext bytes that fit inside `att_cap` after applying this protection wrapper.
    #[cfg(any(feature = "sleep-trace", test))]
    #[inline]
    pub(crate) fn plaintext_budget(self, att_cap: usize) -> usize {
        match self {
            Self::Plain => att_cap,
            Self::V1(_) => od_device::security::v1_plaintext_budget(att_cap),
            #[cfg(feature = "sec2-ecdh")]
            Self::Sec2 => att_cap.saturating_sub(wire::OD_SEC2_SEALED_OVERHEAD_D2H as usize),
        }
    }

    /// Returns `true` when sealing `plain_len` bytes under this protection wrapper fits in `att_cap`.
    #[inline]
    pub(crate) fn sealed_fits(self, plain_len: usize, att_cap: usize) -> bool {
        match self {
            Self::Plain => plain_len <= att_cap,
            Self::V1(_) => od_device::security::v1_sealed_fits(plain_len, att_cap),
            #[cfg(feature = "sec2-ecdh")]
            Self::Sec2 => plain_len
                .checked_add(wire::OD_SEC2_SEALED_OVERHEAD_D2H as usize)
                .is_some_and(|n| n <= att_cap),
        }
    }

    /// Seals `plain_reply` into `out` when protected; returns `None` on overflow or crypto error.
    pub(crate) fn seal_into(
        self,
        auth: &mut DeviceAuthSession,
        #[cfg(feature = "sec2-ecdh")] sec2: &mut od_device::security::LiveSec2Session,
        aes: &dyn od_device::control::BlockCipher128,
        plain_reply: &[u8],
        now_ms: u64,
        out: &mut [u8],
    ) -> Option<usize> {
        match self {
            Self::Plain => {
                if plain_reply.len() > out.len() {
                    return None;
                }
                out[..plain_reply.len()].copy_from_slice(plain_reply);
                Some(plain_reply.len())
            }
            Self::V1(op) => seal_v1_reply_session(auth, aes, op, plain_reply, now_ms, out),
            #[cfg(feature = "sec2-ecdh")]
            Self::Sec2 => sec2.seal_reply(aes, plain_reply, out),
        }
    }
}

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

/// Seals `plain_reply` under `protection` when protected (failing closed
/// with teardown instead of ever falling back to plaintext, `A8`), then sends
/// via [`notify_or_teardown`].
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn seal_and_notify_or_teardown<
    const FRAME: usize,
    S: DisplaySink,
    P: ConfigPersistence,
>(
    command: &Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    connection: &GattConnection<'_, '_, DefaultPacketPool>,
    auth: &mut DeviceAuthSession,
    #[cfg(feature = "sec2-ecdh")] sec2: &mut od_device::security::LiveSec2Session,
    protection: ReplyProtection,
    plain_reply: &[u8],
    deadline: Instant,
    client: &mut Client<'_, FRAME>,
    sink: &mut S,
    persistence: &mut P,
    timings: &mut TransferTimings,
) -> bool {
    let mut sealed_buf = [0u8; 288];
    let tx_slice: &[u8] = if protection.is_protected() {
        let Some(n) = protection.seal_into(
            auth,
            #[cfg(feature = "sec2-ecdh")]
            sec2,
            persistence.aes_engine(),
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

/// Streams a protected multi-chunk `CMD_CONFIG_READ` reply chunk-by-chunk
/// after preflighting subscription and sealed ATT capacity for every chunk
/// (`A9` / `A10`). Clears the reboot flag only after every chunk is sent.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn stream_protected_config_read<
    const FRAME: usize,
    S: DisplaySink,
    P: ConfigPersistence,
>(
    command: &Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    connection: &GattConnection<'_, '_, DefaultPacketPool>,
    auth: &mut DeviceAuthSession,
    #[cfg(feature = "sec2-ecdh")] sec2: &mut od_device::security::LiveSec2Session,
    protection: ReplyProtection,
    deadline: Instant,
    client: &mut Client<'_, FRAME>,
    sink: &mut S,
    persistence: &mut P,
    timings: &mut TransferTimings,
) -> bool {
    let cap = att_payload_cap(connection);
    let chunks = od_device::control::config_read_chunk_count(persistence.current_config().len());
    let mut all_fit = command.should_notify(connection);
    if all_fit {
        let blob = persistence.current_config();
        let mut cbuf = [0u8; od_device::control::MAX_CONFIG_CHUNK_FRAME_LEN];
        for idx in 0..chunks {
            let plain_len =
                od_device::control::encode_config_chunk(blob, idx, &mut cbuf).unwrap_or(2);
            if !protection.sealed_fits(plain_len, cap) {
                all_fit = false;
                break;
            }
        }
    }
    if !all_fit {
        teardown_session(client, sink, persistence, timings, connection, true).await;
        return false;
    }
    let mut sealed_buf = [0u8; 288];
    for idx in 0..chunks {
        let sealed_len = {
            let blob = persistence.current_config();
            let mut cbuf = [0u8; od_device::control::MAX_CONFIG_CHUNK_FRAME_LEN];
            let plain = match od_device::control::encode_config_chunk(blob, idx, &mut cbuf) {
                Ok(n) => &cbuf[..n],
                Err(_) => &[wire::RESP_NACK as u8, wire::CMD_CONFIG_READ as u8],
            };
            protection.seal_into(
                auth,
                #[cfg(feature = "sec2-ecdh")]
                sec2,
                persistence.aes_engine(),
                plain,
                Instant::now().as_millis(),
                &mut sealed_buf,
            )
        };
        let Some(n) = sealed_len else {
            teardown_session(client, sink, persistence, timings, connection, true).await;
            return false;
        };
        if !notify_or_teardown(
            command,
            connection,
            &sealed_buf[..n],
            deadline,
            client,
            sink,
            persistence,
            timings,
        )
        .await
        {
            return false;
        }
    }
    persistence.clear_reboot_flag();
    true
}

#[cfg(test)]
mod tests {
    use super::ReplyProtection;
    use od_device::control::SoftwareAes128;
    use od_device::security::{DeviceAuthSession, DeviceSecurityConfig};

    #[test]
    fn reply_protection_budgets_and_plain_roundtrip() {
        assert!(!ReplyProtection::Plain.is_protected());
        assert_eq!(ReplyProtection::Plain.plaintext_budget(244), 244);
        assert!(ReplyProtection::Plain.sealed_fits(244, 244));
        assert!(!ReplyProtection::Plain.sealed_fits(245, 244));

        let v1 = ReplyProtection::V1(0x0070);
        assert!(v1.is_protected());
        assert_eq!(
            v1.plaintext_budget(244),
            od_device::security::v1_plaintext_budget(244)
        );
        assert!(v1.sealed_fits(v1.plaintext_budget(244), 244));
        assert!(!v1.sealed_fits(v1.plaintext_budget(244) + 1, 244));

        let mut auth = DeviceAuthSession::new(DeviceSecurityConfig::default());
        #[cfg(feature = "sec2-ecdh")]
        let mut sec2 = od_device::security::LiveSec2Session::new([0u8; 8], 0, 30, None, 100);
        let mut out = [0u8; 16];
        let n = ReplyProtection::Plain
            .seal_into(
                &mut auth,
                #[cfg(feature = "sec2-ecdh")]
                &mut sec2,
                &SoftwareAes128,
                &[0x00, 0x70],
                0,
                &mut out,
            )
            .expect("plain copy fits");
        assert_eq!(&out[..n], &[0x00, 0x70]);

        #[cfg(feature = "sec2-ecdh")]
        {
            let s2 = ReplyProtection::Sec2;
            assert!(s2.is_protected());
            assert_eq!(s2.plaintext_budget(244), 244 - 17);
            assert!(s2.sealed_fits(244 - 17, 244));
            assert!(!s2.sealed_fits(244 - 16, 244));
            // Without active SEC2 session keys, sealing fails closed.
            assert!(s2
                .seal_into(
                    &mut auth,
                    &mut sec2,
                    &SoftwareAes128,
                    &[0x00, 0x70],
                    0,
                    &mut out
                )
                .is_none());
        }
    }
}
