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
#[cfg(feature = "sec2-ecdh")]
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
    #[cfg(any(feature = "sleep-trace", test, kani))]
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

/// Pure ATT notification value capacity (`ATT_MTU - 3`) clamped to
/// `CHARACTERISTIC_CAPACITY` (`OD-159` / `A10`).
#[inline]
pub(crate) const fn att_payload_cap_for_mtu(att_mtu: u16) -> usize {
    let raw = att_mtu.saturating_sub(3) as usize;
    if raw < CHARACTERISTIC_CAPACITY {
        raw
    } else {
        CHARACTERISTIC_CAPACITY
    }
}

/// Pure GATT notification admission decision (`OD-159` / `A10`): requires active
/// CCCD subscription and `payload_len` within the negotiated, clamped ATT capacity.
#[inline]
pub(crate) const fn notify_admitted(subscribed: bool, att_mtu: u16, payload_len: usize) -> bool {
    subscribed && payload_len <= att_payload_cap_for_mtu(att_mtu)
}

/// Negotiated ATT notification value capacity (`ATT_MTU - 3`), clamped to the
/// local characteristic buffer ceiling (`CHARACTERISTIC_CAPACITY`).
#[inline]
pub(crate) fn att_payload_cap(connection: &GattConnection<'_, '_, DefaultPacketPool>) -> usize {
    att_payload_cap_for_mtu(connection.raw().att_mtu())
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
    notify_admitted(
        command.should_notify(connection),
        connection.raw().att_mtu(),
        payload_len,
    )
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
            od_device::control::BoardCrypto::aes_engine(persistence.board_crypto()),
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
    if !command.should_notify(connection) {
        teardown_session(client, sink, persistence, timings, connection, true).await;
        return false;
    }
    let res = {
        let blob = persistence.current_config();
        let aes = od_device::control::BoardCrypto::aes_engine(persistence.board_crypto());
        od_device::security::stream_sealed_config_read(
            blob,
            |plain_len| protection.sealed_fits(plain_len, cap),
            |plain, sealed_buf| {
                protection.seal_into(
                    auth,
                    #[cfg(feature = "sec2-ecdh")]
                    sec2,
                    aes,
                    plain,
                    Instant::now().as_millis(),
                    sealed_buf,
                )
            },
            async |chunk| {
                if try_notify_bounded(command, connection, chunk, deadline).await {
                    Ok(())
                } else {
                    Err(())
                }
            },
        )
        .await
    };
    match res {
        Ok(()) => {
            persistence.clear_reboot_flag();
            true
        }
        Err(_) => {
            teardown_session(client, sink, persistence, timings, connection, true).await;
            false
        }
    }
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

    #[test]
    fn od162_item11_unsubscribe_and_dynamic_mtu_changes_gate_notification_admission() {
        use super::{att_payload_cap_for_mtu, notify_admitted};

        // Initial high MTU (247 -> cap 244) with active CCCD subscription admits 244 B.
        assert_eq!(att_payload_cap_for_mtu(247), 244);
        assert!(notify_admitted(true, 247, 244));
        assert!(!notify_admitted(true, 247, 245));

        // Mid-session unsubscribe immediately rejects even a 1-byte notification.
        assert!(!notify_admitted(false, 247, 1));
        assert!(!notify_admitted(false, 247, 244));

        // Dynamic MTU shrinkage: 185 -> cap 182; previously valid 200 B payload is now rejected.
        assert_eq!(att_payload_cap_for_mtu(185), 182);
        assert!(notify_admitted(true, 185, 182));
        assert!(!notify_admitted(true, 185, 200));

        // Default ATT_MTU (23 -> cap 20): a 21 B reply is rejected, 20 B is admitted.
        assert_eq!(att_payload_cap_for_mtu(23), 20);
        assert!(notify_admitted(true, 23, 20));
        assert!(!notify_admitted(true, 23, 21));

        // Dynamic MTU growth beyond CHARACTERISTIC_CAPACITY clamps to the ceiling.
        let cap_high = att_payload_cap_for_mtu(517);
        assert_eq!(cap_high, crate::CHARACTERISTIC_CAPACITY);
        assert!(notify_admitted(true, 517, cap_high));
        assert!(!notify_admitted(true, 517, cap_high + 1));

        // V1 protection tracks the live shrunk cap when MTU drops mid-session.
        let v1 = ReplyProtection::V1(0x0040);
        let budget_247 = v1.plaintext_budget(att_payload_cap_for_mtu(247));
        let budget_185 = v1.plaintext_budget(att_payload_cap_for_mtu(185));
        assert!(v1.sealed_fits(budget_247, att_payload_cap_for_mtu(247)));
        assert!(!v1.sealed_fits(budget_247, att_payload_cap_for_mtu(185)));
        assert!(v1.sealed_fits(budget_185, att_payload_cap_for_mtu(185)));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn proof_od159_notify_admission_enforces_subscription_mtu_and_ceiling() {
        let subscribed: bool = kani::any();
        let att_mtu: u16 = kani::any();
        let payload_len: usize = kani::any();

        let cap = att_payload_cap_for_mtu(att_mtu);
        // Independent pinned characteristic ceiling (244 B) and ATT header (3 B).
        assert!(cap <= 244);
        if att_mtu <= 3 {
            assert!(cap == 0);
        } else {
            let mtu_payload = usize::from(att_mtu - 3);
            assert!(cap == if mtu_payload < 244 { mtu_payload } else { 244 });
        }

        let admitted = notify_admitted(subscribed, att_mtu, payload_len);
        if !subscribed {
            assert!(!admitted);
        } else {
            assert!(admitted == (payload_len <= cap));
        }

        kani::cover!(admitted, "admitted notification");
        kani::cover!(!subscribed && payload_len <= cap, "rejected unsubscribed");
        kani::cover!(
            subscribed && att_mtu > 3 && att_mtu < 247 && payload_len == cap + 1,
            "rejected one byte over negotiated MTU"
        );
        kani::cover!(
            subscribed && att_mtu >= 247 && payload_len == 245,
            "rejected one byte over characteristic ceiling"
        );
    }

    #[kani::proof]
    fn proof_od159_reply_protection_budget_and_sealed_fits_exact_boundary() {
        let att_mtu: u16 = kani::any();
        let plain_len: usize = kani::any();
        let cap = att_payload_cap_for_mtu(att_mtu);

        let mode: u8 = kani::any();
        let (protection, expected_overhead): (ReplyProtection, usize) = match mode {
            0 => (ReplyProtection::Plain, 0),
            1 => (ReplyProtection::V1(kani::any()), 31),
            #[cfg(feature = "sec2-ecdh")]
            2 => (ReplyProtection::Sec2, 17),
            _ => return,
        };

        let budget = protection.plaintext_budget(cap);
        let fits = protection.sealed_fits(plain_len, cap);

        if cap < expected_overhead {
            assert!(budget == 0);
            assert!(!fits);
        } else {
            assert!(budget == cap - expected_overhead);
            assert!(protection.sealed_fits(budget, cap));
            assert!(!protection.sealed_fits(budget + 1, cap));
            assert!(fits == (plain_len <= budget));
        }

        if fits {
            let sealed_len = plain_len + expected_overhead;
            assert!(sealed_len <= cap);
            assert!(sealed_len <= 244);
            assert!(notify_admitted(true, att_mtu, sealed_len));
        }

        kani::cover!(fits && mode == 0, "plain fits");
        kani::cover!(fits && mode == 1, "v1 fits");
        kani::cover!(
            !fits && cap < expected_overhead,
            "mtu too small for wrapper"
        );
        #[cfg(feature = "sec2-ecdh")]
        kani::cover!(fits && mode == 2, "sec2 fits");
    }

    #[kani::proof]
    fn proof_od159_reply_protection_monotonic_in_mtu_and_len() {
        let mtu_lo: u16 = kani::any();
        let mtu_hi: u16 = kani::any();
        kani::assume(mtu_lo <= mtu_hi);
        let len_lo: usize = kani::any();
        let len_hi: usize = kani::any();
        kani::assume(len_lo <= len_hi);

        let cap_lo = att_payload_cap_for_mtu(mtu_lo);
        let cap_hi = att_payload_cap_for_mtu(mtu_hi);
        assert!(cap_lo <= cap_hi);

        let mode: u8 = kani::any();
        let protection = match mode {
            0 => ReplyProtection::Plain,
            1 => ReplyProtection::V1(0x0041),
            #[cfg(feature = "sec2-ecdh")]
            2 => ReplyProtection::Sec2,
            _ => return,
        };

        assert!(protection.plaintext_budget(cap_lo) <= protection.plaintext_budget(cap_hi));
        if protection.sealed_fits(len_hi, cap_lo) {
            assert!(protection.sealed_fits(len_lo, cap_hi));
        }
    }
}
