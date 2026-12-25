//! Centralized BLE GATT notification gating, v1/SEC2 sealing, and session teardown
//! (`A8`, `A10`, `A11`, `OD-178`).
//!
//! Every outbound GATT notification in `od-device-ble` routes through this
//! module so CCCD subscription (`should_notify`), ATT MTU payload capacity,
//! bounded send deadlines, and fail-closed v1/SEC2 sealing cannot be bypassed.
//! Raw `try_notify_bounded` and `notify_raw` are strictly private to this module;
//! every application reply must supply [`PreparedReply`] (or [`SealedReplyStaging`])
//! paired with [`ReplyProtection`].

use embassy_futures::select::{select, Either};
use embassy_time::{Instant, Timer};
use od_device::command_dispatch::PreparedReply;
use od_device::control::{DeviceControl, TransferTimings};
use od_device::security::{
    ConnectionIngress, ConnectionSecurity, ReplyProtection, SealedReplyStaging,
};
use od_device::DisplaySink;
use trouble_host::prelude::*;

use crate::persistence::ConfigPersistence;
use crate::session::Client;
use crate::CHARACTERISTIC_CAPACITY;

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

/// Private raw GATT notification sender bounded by `deadline`, enforcing
/// [`can_send_notify`] before calling `trouble-host::notify_raw`.
///
/// Strictly private to `gatt_reply.rs` so no application handler or staging loop
/// can emit an unsealed notification bypassing [`PreparedReply`] + [`ReplyProtection`].
async fn try_notify_bounded(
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

/// Sends an MCUmgr SMP response over the dedicated SMP characteristic in
/// `att_payload_cap`-sized GATT notifications, enforcing CCCD subscription and
/// `deadline` (`OD-138`).
#[cfg(feature = "ota-smp")]
#[inline(never)]
pub(crate) async fn send_smp_response_chunked(
    smp_char: &Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    connection: &GattConnection<'_, '_, DefaultPacketPool>,
    payload: &[u8],
    deadline: Instant,
) -> bool {
    let cap = att_payload_cap(connection);
    if cap == 0 || payload.is_empty() {
        return false;
    }
    let mut offset = 0usize;
    while offset < payload.len() {
        let end = (offset + cap).min(payload.len());
        if !try_notify_bounded(smp_char, connection, &payload[offset..end], deadline).await {
            return false;
        }
        offset = end;
    }
    true
}

/// Releases active upload / display-rail ownership, clears transfer activity,
/// and flushes any accumulated [`TransferTimings`] without touching the raw
/// BLE HCI connection handle.
pub(crate) async fn teardown_client_resources<
    const FRAME: usize,
    S: DisplaySink,
    P: ConfigPersistence,
>(
    client: &mut Client<'_, FRAME>,
    sink: &mut S,
    persistence: &mut P,
    timings: &mut TransferTimings,
) {
    if client.disconnect() {
        sink.abort().await;
    }
    persistence.on_ble_transfer_active(false);
    if timings.has_activity() {
        persistence.on_transfer_timings(timings);
        timings.reset();
    }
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
    teardown_client_resources(client, sink, persistence, timings).await;
    if initiate_disconnect {
        connection.raw().disconnect();
    }
}

/// Routes an incoming BLE command frame through [`ConnectionSecurity::handle_ingress`],
/// keeping raw handshake/auth fragment notifications confined to `gatt_reply.rs`.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_security_ingress<'a, C: DeviceControl>(
    command: &Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    connection: &GattConnection<'_, '_, DefaultPacketPool>,
    sec: &mut ConnectionSecurity,
    bytes: &'a [u8],
    now_ms: u64,
    busy: bool,
    control: &mut C,
    session_scratch: &mut [u8],
    plain_out: &'a mut [u8; 256],
    deadline: Instant,
) -> Result<ConnectionIngress<'a>, ()> {
    sec.handle_ingress(
        bytes,
        now_ms,
        busy,
        control,
        session_scratch,
        plain_out,
        async |frag| {
            if try_notify_bounded(command, connection, frag, deadline).await {
                Ok(())
            } else {
                Err(())
            }
        },
    )
    .await
}

/// Seals `prepared` under `protection` via [`ConnectionSecurity::seal_prepared_reply`]
/// (failing closed instead of ever falling back to plaintext, `A8`) and sends it
/// over GATT bounded by `deadline`.
///
/// Used when the caller cannot pass `&mut sink` for immediate teardown (e.g. while
/// `DisplaySink::begin_frame()` holds `&mut sink`) and will break into the session's
/// consolidated cleanup block on `false`.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn seal_and_notify<P: ConfigPersistence>(
    command: &Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    connection: &GattConnection<'_, '_, DefaultPacketPool>,
    sec: &mut ConnectionSecurity,
    protection: ReplyProtection,
    prepared: PreparedReply<'_>,
    deadline: Instant,
    persistence: &P,
) -> bool {
    let mut sealed_buf = [0u8; 288];
    let tx_slice: &[u8] = if protection.is_protected() {
        let Some(sealed) = sec.seal_prepared_reply(
            od_device::control::BoardCrypto::aes_engine(persistence.board_crypto()),
            protection,
            prepared,
            Instant::now().as_millis(),
            &mut sealed_buf,
        ) else {
            return false;
        };
        sealed.as_bytes()
    } else {
        prepared.as_bytes()
    };
    try_notify_bounded(command, connection, tx_slice, deadline).await
}

/// Seals `prepared` under `protection` via [`seal_and_notify`] (failing closed with
/// teardown instead of ever falling back to plaintext, `A8`).
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn seal_and_notify_or_teardown<
    const FRAME: usize,
    S: DisplaySink,
    P: ConfigPersistence,
>(
    command: &Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    connection: &GattConnection<'_, '_, DefaultPacketPool>,
    sec: &mut ConnectionSecurity,
    protection: ReplyProtection,
    prepared: PreparedReply<'_>,
    deadline: Instant,
    client: &mut Client<'_, FRAME>,
    sink: &mut S,
    persistence: &mut P,
    timings: &mut TransferTimings,
) -> bool {
    if seal_and_notify(
        command,
        connection,
        sec,
        protection,
        prepared,
        deadline,
        persistence,
    )
    .await
    {
        true
    } else {
        teardown_session(client, sink, persistence, timings, connection, true).await;
        false
    }
}

/// Best-effort sealed notification used only when a durable reboot obligation
/// (e.g. `OtaAction::RebootAfterReply`) must proceed even if final reply delivery fails.
#[cfg(feature = "ota-rodie")]
#[inline(never)]
pub(crate) async fn seal_and_notify_best_effort<P: ConfigPersistence>(
    command: &Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    connection: &GattConnection<'_, '_, DefaultPacketPool>,
    sec: &mut ConnectionSecurity,
    protection: ReplyProtection,
    prepared: PreparedReply<'_>,
    deadline: Instant,
    persistence: &P,
) {
    let _ = seal_and_notify(
        command,
        connection,
        sec,
        protection,
        prepared,
        deadline,
        persistence,
    )
    .await;
}

/// Flushes all control replies staged in [`SealedReplyStaging`] under `protection`
/// (`Plain`, `V1`, or `Sec2`), sealing and notifying each through `try_notify_bounded`.
#[inline(never)]
pub(crate) async fn flush_staged_replies<P: ConfigPersistence>(
    command: &Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    connection: &GattConnection<'_, '_, DefaultPacketPool>,
    sec: &mut ConnectionSecurity,
    protection: ReplyProtection,
    staged: &SealedReplyStaging,
    deadline: Instant,
    persistence: &P,
) -> bool {
    staged
        .flush_protected(
            sec,
            od_device::control::BoardCrypto::aes_engine(persistence.board_crypto()),
            protection,
            Instant::now().as_millis(),
            async |wire_bytes| {
                if try_notify_bounded(command, connection, wire_bytes, deadline).await {
                    Ok(())
                } else {
                    Err(())
                }
            },
        )
        .await
        .is_ok()
}

/// Streams a multi-chunk `CMD_CONFIG_READ` reply (for `Plain`, `V1`, or `Sec2`)
/// chunk-by-chunk after preflighting subscription and ATT capacity for every
/// chunk (`OD-169` / `A9` / `A10`). Clears the reboot flag only after every chunk is sent.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn stream_config_read<const FRAME: usize, S: DisplaySink, P: ConfigPersistence>(
    command: &Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    connection: &GattConnection<'_, '_, DefaultPacketPool>,
    sec: &mut ConnectionSecurity,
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
                sec.seal_reply(
                    aes,
                    protection,
                    plain,
                    Instant::now().as_millis(),
                    sealed_buf,
                )
                .map(|s| s.len())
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
        Ok(_chunks) => {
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
    use od_crypto_rust::SoftwareAes128;
    use od_device::security::{ConnectionSecurity, DeviceSecurityConfig, ReplyProtection};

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

        let mut sec = ConnectionSecurity::new(DeviceSecurityConfig::default());
        let mut out = [0u8; 16];
        let sealed = sec
            .seal_reply(
                &SoftwareAes128,
                ReplyProtection::Plain,
                &[0x00, 0x70],
                0,
                &mut out,
            )
            .expect("plain copy fits");
        assert_eq!(sealed.as_bytes(), &[0x00, 0x70]);

        let s2 = ReplyProtection::Sec2;
        assert!(s2.is_protected());
        assert_eq!(s2.plaintext_budget(244), 244 - 17);
        assert!(s2.sealed_fits(244 - 17, 244));
        assert!(!s2.sealed_fits(244 - 16, 244));
        // Without active SEC2 session keys, sealing fails closed.
        assert!(sec
            .seal_reply(&SoftwareAes128, s2, &[0x00, 0x70], 0, &mut out)
            .is_none());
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
