//! Per-event GATT intake, security ingress, OTA (`ota-rodie` / `ota-smp`),
//! `sleep-trace`, and control/config/reboot vertical handlers for `session::serve_client`.
//!
//! All helpers are private to `session`, called strictly from `serve_client`
//! (preserving single monomorphization), and borrow caller-owned `response` and
//! `session_scratch` slices by `&mut` ref.

use embassy_futures::select::{select, select3, Either, Either3};
use embassy_time::{Instant, Timer};
use od_device::command_dispatch::{CommandOutcome, PreparedReply, RebootReason, TransferScratch};
use od_device::control::TransferTimings;
#[cfg(any(feature = "ota-rodie", feature = "ota-smp"))]
use od_device::ota::OtaAction;
#[cfg(feature = "ota-rodie")]
use od_device::ota::OtaReceiver;
use od_device::ota::OtaSink;
use od_device::security::{
    ConnectionIngress, ConnectionSecurity, ReplyProtection, SealedReplyStaging,
};
#[cfg(feature = "ota-smp")]
use od_device::smp_ota::SmpOtaReceiver;
use od_device::storage::ConfigWriteReassembler;
use od_device::{DevicePacket, DisplaySink, MAX_DEVICE_REPLY_LEN};
#[cfg(feature = "ota-smp")]
use od_ota::smp::{SmpReassembler, SmpReassemblyStatus, SMP_MAX_PACKET_LEN};
use od_proto::generated::wire_constants as wire;
use trouble_host::prelude::*;

use super::{
    BleControlAdapter, Client, SessionExit, CONNECTION_IDLE_TIMEOUT, PIPE_IDLE_SACK_DELAY,
    REBOOT_FLUSH_DELAY,
};
use crate::advertising::{disconnect_and_confirm_before_reboot, AdvStartupSupervisor};
#[cfg(feature = "ota-rodie")]
use crate::gatt_reply::seal_and_notify_best_effort;
#[cfg(feature = "ota-smp")]
use crate::gatt_reply::send_smp_response_chunked;
use crate::gatt_reply::{
    flush_staged_replies, handle_security_ingress, seal_and_notify_or_teardown, stream_config_read,
};
#[cfg(any(feature = "ota-rodie", feature = "ota-smp"))]
use crate::link_tuning::set_transfer_activity;
use crate::link_tuning::LinkMonitor;
#[cfg(feature = "bonding")]
use crate::persist_pairing_bond;
use crate::persistence::ConfigPersistence;
#[cfg(feature = "sleep-trace")]
use crate::CMD_SLEEP_TRACE;
use crate::{ApplicationConfiguration, CHARACTERISTIC_CAPACITY};

/// Result of waiting for and classifying the next GATT event or replayed packet.
pub(super) enum EventStep {
    Command { has_command: bool },
    Continue,
    Exit(SessionExit),
}

/// Result of routing a raw incoming command frame through `ConnectionSecurity`.
pub(super) enum IngressStep {
    Forward(ReplyProtection),
    Continue,
    Exit(SessionExit),
}

/// Result of dispatching service-level commands (config read, OTA, sleep-trace, control).
pub(super) enum ServiceStep {
    Handled,
    Unhandled,
    Exit(SessionExit),
}

/// Build the per-connection [`ConnectionSecurity`] from active config + board crypto.
pub(super) fn init_connection_security<'stack, 'server, P: ConfigPersistence>(
    #[cfg_attr(not(feature = "sec2-ecdh"), allow(unused_variables))] connection: &GattConnection<
        'stack,
        'server,
        DefaultPacketPool,
    >,
    persistence: &P,
) -> ConnectionSecurity {
    let sec_cfg =
        od_device::security::DeviceSecurityConfig::from_blob(persistence.current_config());
    #[cfg(feature = "sec2-ecdh")]
    {
        let crypto = persistence.board_crypto();
        let frag_max = usize::from(connection.raw().att_mtu().saturating_sub(3)).min(98);
        ConnectionSecurity::new_with_sec2_params_and_engine(
            od_device::control::BoardCrypto::aes_engine(crypto),
            sec_cfg,
            od_device::control::BoardCrypto::sec2_uid(crypto),
            od_device::control::BoardCrypto::sec2_dflags(crypto),
            od_device::control::BoardCrypto::sec2_claim_mode(crypto),
            frag_max,
        )
    }
    #[cfg(not(feature = "sec2-ecdh"))]
    {
        ConnectionSecurity::new(sec_cfg)
    }
}

/// Await the next GATT connection event, connection idle deadline, or pending
/// gratuitous Pipe SACK timer.
///
/// Reuses `response` for idle SACK encoding to avoid an extra `[u8; MAX_DEVICE_REPLY_LEN]`
/// stack buffer in the `serve_client` async frame.
#[allow(clippy::too_many_arguments)]
pub(super) async fn await_next_event<'stack, 'server, S, P, const FRAME: usize>(
    connection: &'stack GattConnection<'stack, 'server, DefaultPacketPool>,
    command: &'server Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    sec: &mut ConnectionSecurity,
    upload_protection: ReplyProtection,
    deadline: Instant,
    client: &mut Client<'_, FRAME>,
    sink: &mut S,
    persistence: &mut P,
    timings: &mut TransferTimings,
    response: &mut [u8; MAX_DEVICE_REPLY_LEN],
) -> Result<Option<GattConnectionEvent<'stack, 'server, DefaultPacketPool>>, SessionExit>
where
    S: DisplaySink,
    P: ConfigPersistence,
{
    let wait_start = Instant::now();
    if !client.has_pending_sack() {
        return match select(connection.next(), Timer::at(deadline)).await {
            Either::First(event) => {
                if client.is_upload_active() {
                    timings.idle_wait_us = timings
                        .idle_wait_us
                        .saturating_add(super::saturating_us_u32(wait_start.elapsed().as_micros()));
                }
                Ok(Some(event))
            }
            Either::Second(()) => Err(SessionExit::local_disconnect()),
        };
    }

    match select3(
        connection.next(),
        Timer::after(PIPE_IDLE_SACK_DELAY),
        Timer::at(deadline),
    )
    .await
    {
        Either3::First(event) => {
            if client.is_upload_active() {
                timings.idle_wait_us = timings
                    .idle_wait_us
                    .saturating_add(super::saturating_us_u32(wait_start.elapsed().as_micros()));
            }
            Ok(Some(event))
        }
        Either3::Second(()) => {
            timings.idle_wait_us = timings
                .idle_wait_us
                .saturating_add(super::saturating_us_u32(wait_start.elapsed().as_micros()));
            send_idle_sack(
                command,
                connection,
                sec,
                upload_protection,
                deadline,
                client,
                sink,
                persistence,
                timings,
                response,
            )
            .await?;
            Ok(None)
        }
        Either3::Third(()) => Err(SessionExit::local_disconnect()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_idle_sack<'stack, 'server, S, P, const FRAME: usize>(
    command: &'server Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    connection: &GattConnection<'stack, 'server, DefaultPacketPool>,
    sec: &mut ConnectionSecurity,
    upload_protection: ReplyProtection,
    deadline: Instant,
    client: &mut Client<'_, FRAME>,
    sink: &mut S,
    persistence: &mut P,
    timings: &mut TransferTimings,
    response: &mut [u8; MAX_DEVICE_REPLY_LEN],
) -> Result<(), SessionExit>
where
    S: DisplaySink,
    P: ConfigPersistence,
{
    let Ok(len) = client.encode_idle_sack(response) else {
        return Ok(());
    };
    if len == 0 {
        return Ok(());
    }
    timings.sacks_tx = timings.sacks_tx.saturating_add(1);
    if !seal_and_notify_or_teardown(
        command,
        connection,
        sec,
        upload_protection,
        PreparedReply::new(&response[..len]),
        deadline,
        client,
        sink,
        persistence,
        timings,
    )
    .await
    {
        return Err(SessionExit::local_disconnect());
    }
    Ok(())
}

/// Dispatch one received `GattConnectionEvent` into a command packet, continue, or exit.
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_gatt_event<'stack, 'server, P, O, const FRAME: usize>(
    event: GattConnectionEvent<'stack, 'server, DefaultPacketPool>,
    connection: &GattConnection<'stack, 'server, DefaultPacketPool>,
    command_handle: u16,
    command_cccd_handle: Option<u16>,
    #[cfg(feature = "ota-smp")] smp_char: &'server Characteristic<
        heapless::Vec<u8, CHARACTERISTIC_CAPACITY>,
    >,
    sec: &mut ConnectionSecurity,
    config_writer: &ConfigWriteReassembler,
    rodie_ota_active: bool,
    deadline: &mut Instant,
    client: &Client<'_, FRAME>,
    persistence: &mut P,
    #[cfg_attr(not(feature = "ota-smp"), allow(unused_variables))] ota_sink: &mut O,
    #[cfg(feature = "ota-smp")] smp_rx: &mut SmpOtaReceiver,
    #[cfg(feature = "ota-smp")] smp_reassembler: &mut SmpReassembler<SMP_MAX_PACKET_LEN>,
    monitor: &LinkMonitor,
    #[cfg_attr(not(feature = "ota-smp"), allow(unused_variables))] session_scratch: &mut [u8],
    response: &mut [u8; MAX_DEVICE_REPLY_LEN],
    packet_out: &mut Option<DevicePacket>,
) -> EventStep
where
    P: ConfigPersistence,
    O: OtaSink,
{
    #[cfg(not(feature = "ota-smp"))]
    let _ = (connection, sec, config_writer, rodie_ota_active);
    #[cfg(not(any(feature = "ota-smp", feature = "bonding")))]
    let _ = persistence;

    match event {
        GattConnectionEvent::Disconnected { .. } => {
            EventStep::Exit(SessionExit::remote_disconnected())
        }
        GattConnectionEvent::Gatt {
            event: GattEvent::Write(event),
        } if event.handle() == command_handle => {
            let mut has_command = false;
            *packet_out = None;
            event.with_data(|_, data| {
                if data.len() >= 2 {
                    has_command = true;
                    response[1] = data[1];
                    *packet_out = DevicePacket::copy_from(data).ok();
                }
            });
            if let Ok(reply) = event.accept_unprocessed() {
                if matches!(
                    select(reply.send(), Timer::at(*deadline)).await,
                    Either::Second(())
                ) {
                    return EventStep::Exit(SessionExit::local_disconnect());
                }
            }
            EventStep::Command { has_command }
        }
        GattConnectionEvent::Gatt {
            event: GattEvent::Write(event),
        } if command_cccd_handle == Some(event.handle()) => {
            let mut cccd_disabled = false;
            event.with_data(|_, data| {
                cccd_disabled = data.len() >= 2 && data[0] == 0 && data[1] == 0;
            });
            if let Ok(reply) = event.accept() {
                if matches!(
                    select(reply.send(), Timer::at(*deadline)).await,
                    Either::Second(())
                ) {
                    return EventStep::Exit(SessionExit::local_disconnect());
                }
            }
            if cccd_disabled && client.is_upload_active() {
                // Client explicitly unsubscribed mid-upload (e.g. Android
                // cancel where the OS holds the BLE ACL link open ~5-7s
                // after BluetoothGatt.close()): abort and send peripheral
                // LL_TERMINATE_IND immediately so the next send gets a
                // clean link instead of OD_ERR_PANEL_BUSY.
                return EventStep::Exit(SessionExit::local_disconnect());
            }
            EventStep::Continue
        }
        #[cfg(feature = "ota-smp")]
        GattConnectionEvent::Gatt {
            event: GattEvent::Write(event),
        } if event.handle() == smp_char.handle => {
            handle_smp_write(
                event,
                smp_char,
                connection,
                sec,
                config_writer,
                rodie_ota_active,
                deadline,
                client,
                persistence,
                ota_sink,
                smp_rx,
                smp_reassembler,
                monitor,
                session_scratch,
            )
            .await
        }
        GattConnectionEvent::Gatt { event } => {
            if let Ok(reply) = event.accept() {
                if matches!(
                    select(reply.send(), Timer::at(*deadline)).await,
                    Either::Second(())
                ) {
                    return EventStep::Exit(SessionExit::local_disconnect());
                }
            }
            EventStep::Continue
        }
        GattConnectionEvent::PhyUpdated { tx_phy, rx_phy } => {
            monitor.record_phy(tx_phy, rx_phy);
            EventStep::Continue
        }
        GattConnectionEvent::ConnectionParamsUpdated { .. } => {
            monitor.record_conn_params_updated();
            EventStep::Continue
        }
        #[cfg(feature = "bonding")]
        GattConnectionEvent::PairingComplete {
            bond: Some(bond), ..
        } => {
            persistence.note_bond_used(&bond.identity).await;
            let _ = persist_pairing_bond(persistence, &bond).await;
            EventStep::Continue
        }
        _ => EventStep::Continue,
    }
}

#[cfg(feature = "ota-smp")]
#[allow(clippy::too_many_arguments)]
async fn handle_smp_write<'stack, 'server, P, O, const FRAME: usize>(
    event: WriteEvent<'stack, 'server, DefaultPacketPool>,
    smp_char: &'server Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    connection: &GattConnection<'stack, 'server, DefaultPacketPool>,
    sec: &mut ConnectionSecurity,
    config_writer: &ConfigWriteReassembler,
    rodie_ota_active: bool,
    deadline: &mut Instant,
    client: &Client<'_, FRAME>,
    persistence: &mut P,
    ota_sink: &mut O,
    smp_rx: &mut SmpOtaReceiver,
    smp_reassembler: &mut SmpReassembler<SMP_MAX_PACKET_LEN>,
    monitor: &LinkMonitor,
    session_scratch: &mut [u8],
) -> EventStep
where
    P: ConfigPersistence,
    O: OtaSink,
{
    let mut smp_status = SmpReassemblyStatus::Incomplete;
    event.with_data(|_, data| {
        smp_status = smp_reassembler.push_chunk(data);
    });
    if let Ok(reply) = event.accept_unprocessed() {
        if matches!(
            select(reply.send(), Timer::at(*deadline)).await,
            Either::Second(())
        ) {
            return EventStep::Exit(SessionExit::local_disconnect());
        }
    }
    let SmpReassemblyStatus::Complete(frame_len) = smp_status else {
        return EventStep::Continue;
    };

    let now_ms = Instant::now().as_millis();
    let authorized = !sec.is_locked() || sec.is_authenticated(now_ms) || sec.is_sec2_active();
    let mut smp_reply = [0u8; 320];
    set_transfer_activity(monitor, persistence, true);
    let action = od_device::smp_ota::dispatch_smp_frame(
        &smp_reassembler.as_slice()[..frame_len],
        client.is_upload_active(),
        smp_rx,
        ota_sink,
        config_writer,
        rodie_ota_active,
        session_scratch,
        persistence.allow_write(),
        authorized,
        &mut smp_reply,
    )
    .await;
    smp_reassembler.reset();
    set_transfer_activity(
        monitor,
        persistence,
        client.is_upload_active() || rodie_ota_active || smp_rx.is_active(),
    );

    let send_res = match action {
        OtaAction::None => Ok(()),
        OtaAction::Reply(n) => {
            if send_smp_response_chunked(smp_char, connection, &smp_reply[..n], *deadline).await {
                Ok(())
            } else {
                Err(())
            }
        }
        OtaAction::RebootAfterReply(n) => {
            let _ =
                send_smp_response_chunked(smp_char, connection, &smp_reply[..n], *deadline).await;
            Ok(())
        }
    };
    match od_device::command_dispatch::finalize_ota_action(action, send_res) {
        Ok(CommandOutcome::CommittedReboot(ob)) => {
            let _ = ob.into_reason();
            Timer::after(REBOOT_FLUSH_DELAY).await;
            persistence.reboot();
        }
        Ok(_) => {
            *deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
            EventStep::Continue
        }
        Err(()) => EventStep::Exit(SessionExit::local_disconnect()),
    }
}

/// Run `ConnectionSecurity::handle_ingress` on an incoming command packet.
///
/// Mutates `packet` in place (avoiding 272 B return-value copies) and scopes
/// `enc_plain` inside this helper so its 256 B buffer does not remain live in
/// `serve_client` across unrelated control/OTA/upload/refresh awaits.
#[allow(clippy::too_many_arguments)]
pub(super) async fn process_security_ingress<'stack, 'server, S, P>(
    command: &'server Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    connection: &GattConnection<'stack, 'server, DefaultPacketPool>,
    config: &ApplicationConfiguration<'_>,
    sec: &mut ConnectionSecurity,
    packet: &mut Option<DevicePacket>,
    busy: bool,
    sink: &mut S,
    persistence: &mut P,
    session_scratch: &mut [u8],
    deadline: &mut Instant,
) -> IngressStep
where
    S: DisplaySink,
    P: ConfigPersistence,
{
    let Some(pkt) = packet.as_ref() else {
        return IngressStep::Forward(ReplyProtection::Plain);
    };
    let bytes = pkt.as_slice();
    if bytes.len() < 2 || bytes[0] != 0 {
        return IngressStep::Forward(ReplyProtection::Plain);
    }

    #[cfg(feature = "sec2-ecdh")]
    {
        let live_frag_max =
            usize::from(connection.raw().att_mtu().saturating_sub(3)).min(CHARACTERISTIC_CAPACITY);
        sec.set_frag_max(live_frag_max);
    }

    let now_ms = Instant::now().as_millis();
    let mut enc_plain = [0u8; 256];
    let ingress_res = {
        let mut sec2_ctrl = BleControlAdapter {
            config,
            sink,
            persistence,
        };
        handle_security_ingress(
            command,
            connection,
            sec,
            bytes,
            now_ms,
            busy,
            &mut sec2_ctrl,
            session_scratch,
            &mut enc_plain,
            *deadline,
        )
        .await
    };
    match ingress_res {
        Ok(ConnectionIngress::Consumed) => {
            *deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
            IngressStep::Continue
        }
        Ok(ConnectionIngress::Teardown) | Err(()) => {
            IngressStep::Exit(SessionExit::local_disconnect())
        }
        Ok(ConnectionIngress::Forward { slice, protection }) => {
            let plain_len = protection.is_protected().then_some(slice.len());
            if let Some(len) = plain_len {
                *packet = DevicePacket::copy_from(&enc_plain[..len]).ok();
            }
            IngressStep::Forward(protection)
        }
    }
}

/// Dispatch service-level commands (`CMD_CONFIG_READ`, `ota-rodie`, `sleep-trace`,
/// and transport-neutral control/config/reboot commands) before upload routing.
#[allow(clippy::too_many_arguments)]
pub(super) async fn try_dispatch_service_command<'stack, 'server, S, P, O, const FRAME: usize>(
    bytes: &[u8],
    command: &'server Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    connection: &GattConnection<'stack, 'server, DefaultPacketPool>,
    config: &ApplicationConfiguration<'_>,
    sec: &mut ConnectionSecurity,
    reply_protection: ReplyProtection,
    config_writer: &mut ConfigWriteReassembler,
    any_ota_active: bool,
    #[cfg(feature = "ota-rodie")] smp_ota_active: bool,
    deadline: &mut Instant,
    client: &mut Client<'_, FRAME>,
    sink: &mut S,
    persistence: &mut P,
    #[cfg_attr(not(feature = "ota-rodie"), allow(unused_variables))] ota_sink: &mut O,
    #[cfg(feature = "ota-rodie")] ota_rx: &mut OtaReceiver,
    #[cfg_attr(not(feature = "ota-rodie"), allow(unused_variables))] monitor: &LinkMonitor,
    startup: &mut AdvStartupSupervisor,
    session_scratch: &mut [u8],
    timings: &mut TransferTimings,
) -> ServiceStep
where
    S: DisplaySink,
    P: ConfigPersistence,
    O: OtaSink,
{
    if bytes.len() < 2 || bytes[0] != 0 {
        return ServiceStep::Unhandled;
    }

    // Stream all multi-chunk CMD_CONFIG_READ replies (Plain, V1, Sec2)
    // with ATT MTU preflight before clearing the reboot flag (`OD-169` / `A9` / `A10`).
    if bytes.len() == 2 && u32::from(bytes[1]) == wire::CMD_CONFIG_READ {
        if !stream_config_read(
            command,
            connection,
            sec,
            reply_protection,
            *deadline,
            client,
            sink,
            persistence,
            timings,
        )
        .await
        {
            return ServiceStep::Exit(SessionExit::local_disconnect());
        }
        *deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
        return ServiceStep::Handled;
    }

    #[cfg(feature = "ota-rodie")]
    if od_ota::wire::is_ota_command_frame(bytes) {
        return handle_rodie_ota_command(
            bytes,
            command,
            connection,
            sec,
            reply_protection,
            config_writer,
            smp_ota_active,
            deadline,
            client,
            sink,
            persistence,
            ota_sink,
            ota_rx,
            monitor,
            session_scratch,
            timings,
        )
        .await;
    }

    #[cfg(feature = "sleep-trace")]
    if bytes[1] == CMD_SLEEP_TRACE {
        return handle_sleep_trace_command(
            bytes,
            command,
            connection,
            sec,
            reply_protection,
            any_ota_active,
            deadline,
            client,
            sink,
            persistence,
            timings,
        )
        .await;
    }

    handle_control_command(
        bytes,
        command,
        connection,
        config,
        sec,
        reply_protection,
        config_writer,
        client.is_upload_active() || any_ota_active,
        deadline,
        client,
        sink,
        persistence,
        startup,
        session_scratch,
    )
    .await
}

#[cfg(feature = "ota-rodie")]
#[allow(clippy::too_many_arguments)]
async fn handle_rodie_ota_command<'stack, 'server, S, P, O, const FRAME: usize>(
    bytes: &[u8],
    command: &'server Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    connection: &GattConnection<'stack, 'server, DefaultPacketPool>,
    sec: &mut ConnectionSecurity,
    reply_protection: ReplyProtection,
    config_writer: &mut ConfigWriteReassembler,
    smp_ota_active: bool,
    deadline: &mut Instant,
    client: &mut Client<'_, FRAME>,
    sink: &mut S,
    persistence: &mut P,
    ota_sink: &mut O,
    ota_rx: &mut OtaReceiver,
    monitor: &LinkMonitor,
    session_scratch: &mut [u8],
    timings: &mut TransferTimings,
) -> ServiceStep
where
    S: DisplaySink,
    P: ConfigPersistence,
    O: OtaSink,
{
    let mut ota_reply = [0u8; 32];
    // Publish transfer activity before awaiting flash/OTA setup so
    // background RC calibration and CPU clock policy see it immediately.
    set_transfer_activity(monitor, persistence, true);
    let action = if smp_ota_active {
        match od_ota::wire::encode_error_reply(
            bytes[1],
            od_ota::wire::OtaErrorCode::Busy,
            &mut ota_reply,
        ) {
            Ok(n) => OtaAction::Reply(n),
            Err(_) => OtaAction::None,
        }
    } else {
        client
            .dispatch_ota_frame(
                bytes,
                ota_rx,
                ota_sink,
                config_writer,
                session_scratch,
                persistence.allow_write(),
                &mut ota_reply,
            )
            .await
            .unwrap_or(OtaAction::None)
    };
    set_transfer_activity(
        monitor,
        persistence,
        client.is_upload_active() || ota_rx.is_active() || smp_ota_active,
    );

    let send_res = match action {
        OtaAction::None => Ok(()),
        OtaAction::Reply(n) => {
            if seal_and_notify_or_teardown(
                command,
                connection,
                sec,
                reply_protection,
                PreparedReply::new(&ota_reply[..n]),
                *deadline,
                client,
                sink,
                persistence,
                timings,
            )
            .await
            {
                Ok(())
            } else {
                Err(())
            }
        }
        OtaAction::RebootAfterReply(n) => {
            seal_and_notify_best_effort(
                command,
                connection,
                sec,
                reply_protection,
                PreparedReply::new(&ota_reply[..n]),
                *deadline,
                persistence,
            )
            .await;
            Ok(())
        }
    };
    match od_device::command_dispatch::finalize_ota_action(action, send_res) {
        Ok(CommandOutcome::CommittedReboot(ob)) => {
            let _ = ob.into_reason();
            Timer::after(REBOOT_FLUSH_DELAY).await;
            persistence.reboot();
        }
        Ok(_) => {
            *deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
            ServiceStep::Handled
        }
        Err(()) => ServiceStep::Exit(SessionExit::local_disconnect()),
    }
}

#[cfg(feature = "sleep-trace")]
#[allow(clippy::too_many_arguments)]
async fn handle_sleep_trace_command<'stack, 'server, S, P, const FRAME: usize>(
    bytes: &[u8],
    command: &'server Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    connection: &GattConnection<'stack, 'server, DefaultPacketPool>,
    sec: &mut ConnectionSecurity,
    reply_protection: ReplyProtection,
    any_ota_active: bool,
    deadline: &mut Instant,
    client: &mut Client<'_, FRAME>,
    sink: &mut S,
    persistence: &mut P,
    timings: &mut TransferTimings,
) -> ServiceStep
where
    S: DisplaySink,
    P: ConfigPersistence,
{
    let mut reply = [0; CHARACTERISTIC_CAPACITY];
    let raw = connection.raw();
    let att_cap = usize::from(raw.att_mtu().saturating_sub(3)).min(CHARACTERISTIC_CAPACITY);
    let limit = reply_protection.plaintext_budget(att_cap).min(reply.len());
    let encrypted = raw.security_level().is_ok_and(|s| s.encrypted());
    let busy = client.is_upload_active() || any_ota_active;
    if !encrypted && raw.is_bonded_peer() && !busy {
        let _ = raw.request_security();
    }
    let len = if encrypted && !busy {
        persistence.sleep_trace(&bytes[2..], &mut reply[..limit])
    } else {
        None
    };
    let nack = [
        if encrypted {
            wire::RESP_NACK
        } else {
            wire::RESP_AUTH_REQUIRED
        } as u8,
        CMD_SLEEP_TRACE,
        limit as u8,
        u8::from(busy),
        u8::from(raw.is_bonded_peer()),
    ];
    let payload = len.and_then(|n| reply[..limit].get(..n)).unwrap_or(&nack);
    if !seal_and_notify_or_teardown(
        command,
        connection,
        sec,
        reply_protection,
        PreparedReply::new(payload),
        *deadline,
        client,
        sink,
        persistence,
        timings,
    )
    .await
    {
        return ServiceStep::Exit(SessionExit::local_disconnect());
    }
    *deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
    ServiceStep::Handled
}

#[allow(clippy::too_many_arguments)]
async fn handle_control_command<'stack, 'server, S, P, const FRAME: usize>(
    bytes: &[u8],
    command: &'server Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    connection: &GattConnection<'stack, 'server, DefaultPacketPool>,
    config: &ApplicationConfiguration<'_>,
    sec: &mut ConnectionSecurity,
    reply_protection: ReplyProtection,
    config_writer: &mut ConfigWriteReassembler,
    busy: bool,
    deadline: &mut Instant,
    client: &mut Client<'_, FRAME>,
    sink: &mut S,
    persistence: &mut P,
    startup: &mut AdvStartupSupervisor,
    session_scratch: &mut [u8],
) -> ServiceStep
where
    S: DisplaySink,
    P: ConfigPersistence,
{
    let mut adapter = BleControlAdapter {
        config,
        sink,
        persistence,
    };
    let mut staged_ctrl = SealedReplyStaging::new();
    let mut scratch = TransferScratch::new(session_scratch);
    let outcome = od_device::control::dispatch_control_frame(
        bytes,
        busy,
        &mut adapter,
        config_writer,
        &mut scratch,
        async |reply| {
            if !staged_ctrl.push(reply) {
                // Never fall back to unprotected plaintext on overflow (A8).
                return Err(());
            }
            Ok(())
        },
    )
    .await;

    let notified = flush_staged_replies(
        command,
        connection,
        sec,
        reply_protection,
        &staged_ctrl,
        *deadline,
        persistence,
    )
    .await;
    // Preserve CommittedReboot even if final reply delivery fails.
    if !notified && !matches!(outcome, Ok(CommandOutcome::CommittedReboot(_))) {
        return ServiceStep::Exit(SessionExit::local_disconnect());
    }

    match outcome {
        Ok(
            CommandOutcome::Silence
            | CommandOutcome::SingleReply { .. }
            | CommandOutcome::StreamedConfigRead { .. },
        ) => {
            *deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
            ServiceStep::Handled
        }
        Ok(CommandOutcome::Close) => {
            Timer::after(REBOOT_FLUSH_DELAY).await;
            ServiceStep::Exit(SessionExit::local_disconnect())
        }
        Ok(CommandOutcome::CommittedReboot(ob)) => {
            let reason = ob.into_reason();
            if matches!(reason, RebootReason::ConfigCleared) {
                client.invalidate_baseline();
            }
            Timer::after(REBOOT_FLUSH_DELAY).await;
            disconnect_and_confirm_before_reboot(connection, startup, persistence).await;
            match reason {
                RebootReason::EnterDfu => persistence.enter_dfu(),
                RebootReason::OtaCommitted
                | RebootReason::ConfigCommitted
                | RebootReason::ConfigCleared
                | RebootReason::ExplicitCommand => persistence.reboot(),
            }
        }
        Err(()) => ServiceStep::Exit(SessionExit::local_disconnect()),
        Ok(CommandOutcome::Unhandled) => ServiceStep::Unhandled,
    }
}
