//! Upload start/data/end dispatch, pre-notify hooks, overlapped `begin_frame`
//! with `StagedPipeRx` replay, and refresh completion helpers for `session::serve_client`.
//!
//! All helpers are private to `session`, called strictly from `serve_client`
//! (single monomorphization), and borrow caller-owned `response`, `session_scratch`,
//! and `wire_stage` buffers by `&mut` ref (zero stack buffer duplication).

use embassy_futures::select::{select, Either};
use embassy_time::{Instant, Timer};
use od_device::command_dispatch::PreparedReply;
use od_device::control::TransferTimings;
use od_device::security::{ConnectionSecurity, ReplyProtection};
use od_device::storage::ConfigWriteReassembler;
use od_device::{
    DevicePacket, DisplayConfiguration, DisplaySink, PartialRect, RefreshMode, RefreshOutcome,
    MAX_DEVICE_REPLY_LEN,
};
use od_proto::generated::wire_constants as wire;
use trouble_host::prelude::*;

use super::{
    live_temp_c, record_dispatch_timings, saturating_us_u32, Client, SessionExit,
    CONNECTION_IDLE_TIMEOUT,
};
use crate::advertising::DisconnectState;
use crate::gatt_reply::{seal_and_notify, seal_and_notify_or_teardown};
use crate::link_tuning::{
    begin_refresh_activity, end_refresh_activity, set_transfer_activity, LinkMonitor,
};
use crate::persistence::ConfigPersistence;
use crate::staged_rx::{StagedPipeRx, StagedRxAction};
use crate::CHARACTERISTIC_CAPACITY;

/// Per-packet upload lifecycle directives produced by [`dispatch_upload_packet`].
pub(super) struct UploadStep {
    pub(super) response_len: usize,
    pub(super) begin_frame_pending: bool,
    pub(super) deferred_begin_frame: Option<(DisplayConfiguration, Option<PartialRect>)>,
    pub(super) refresh_pending: bool,
    pub(super) refresh_mode: RefreshMode,
    pub(super) partial_rect: Option<PartialRect>,
    pub(super) abort_pending: bool,
}

impl UploadStep {
    pub(super) const fn default_nack() -> Self {
        Self {
            response_len: 2,
            begin_frame_pending: false,
            deferred_begin_frame: None,
            refresh_pending: false,
            refresh_mode: RefreshMode::Full,
            partial_rect: None,
            abort_pending: false,
        }
    }
}

/// Outcome of running an overlapped `begin_frame` + `StagedPipeRx` replay cycle.
pub(super) enum DeferredBeginOutcome {
    Ready {
        refresh_pending: bool,
        refresh_mode: RefreshMode,
    },
    Aborted,
    Exit(SessionExit),
}

/// Dispatch one upload packet (busy guard, start opcode, or data/end packet),
/// writing any outbound reply into the caller-borrowed `response` buffer.
#[allow(clippy::too_many_arguments)]
pub(super) async fn dispatch_upload_packet<'stack, 'server, S, P, const FRAME: usize>(
    packet: Option<&DevicePacket>,
    connection: &GattConnection<'stack, 'server, DefaultPacketPool>,
    display: DisplayConfiguration,
    any_ota_active: bool,
    reply_protection: ReplyProtection,
    upload_protection: &mut ReplyProtection,
    upload_start: &mut Option<Instant>,
    config_writer: &mut ConfigWriteReassembler,
    deadline: &mut Instant,
    client: &Client<'_, FRAME>,
    sink: &mut S,
    persistence: &mut P,
    monitor: &LinkMonitor,
    timings: &mut TransferTimings,
    session_scratch: &mut [u8],
    response: &mut [u8; MAX_DEVICE_REPLY_LEN],
) -> UploadStep
where
    S: DisplaySink,
    P: ConfigPersistence,
{
    let mut step = UploadStep::default_nack();
    let Some(packet) = packet else {
        return step;
    };
    let pkt_bytes = packet.as_slice();
    let mut busy_nack = [0u8; 4];
    if let Some(n) = od_device::command_dispatch::guard_busy_upload_frame(
        pkt_bytes,
        any_ota_active,
        persistence.allow_write(),
        &mut busy_nack,
    ) {
        // While OTA is active it owns `session_scratch` for flash-page staging,
        // so display packets must not run `client` or overwrite the buffer.
        response[..n].copy_from_slice(&busy_nack[..n]);
        step.response_len = n;
        return step;
    }

    config_writer.reset();
    if is_upload_start_packet(pkt_bytes) {
        dispatch_upload_start(
            pkt_bytes,
            connection,
            display,
            reply_protection,
            upload_protection,
            upload_start,
            deadline,
            client,
            sink,
            persistence,
            monitor,
            timings,
            session_scratch,
            response,
            &mut step,
        )
        .await;
    } else {
        dispatch_upload_data_or_end(
            packet,
            reply_protection,
            upload_protection,
            upload_start,
            deadline,
            client,
            sink,
            persistence,
            monitor,
            timings,
            session_scratch,
            response,
            &mut step,
        )
        .await;
    }
    step
}

fn is_upload_start_packet(pkt_bytes: &[u8]) -> bool {
    pkt_bytes.len() >= 2
        && pkt_bytes[0] == 0x00
        && matches!(
            u32::from(pkt_bytes[1]),
            wire::CMD_DIRECT_WRITE_START
                | wire::CMD_PARTIAL_WRITE_START
                | wire::CMD_DRIVE_WRITE_START
        )
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_upload_start<'stack, 'server, S, P, const FRAME: usize>(
    pkt_bytes: &[u8],
    connection: &GattConnection<'stack, 'server, DefaultPacketPool>,
    display: DisplayConfiguration,
    reply_protection: ReplyProtection,
    upload_protection: &mut ReplyProtection,
    upload_start: &mut Option<Instant>,
    deadline: &mut Instant,
    client: &Client<'_, FRAME>,
    sink: &mut S,
    persistence: &mut P,
    monitor: &LinkMonitor,
    timings: &mut TransferTimings,
    session_scratch: &mut [u8],
    response: &mut [u8; MAX_DEVICE_REPLY_LEN],
    step: &mut UploadStep,
) where
    S: DisplaySink,
    P: ConfigPersistence,
{
    let pkt_len = pkt_bytes.len() as u32;
    let pkt_start = Instant::now();
    let temp_c = live_temp_c(persistence);
    let (seq_scratch, chunk_scratch) =
        session_scratch.split_at_mut(session_scratch.len().saturating_sub(256).max(1));
    let Ok(Some(outcome)) = client
        .dispatch_upload_start_with_sink(
            pkt_bytes,
            persistence.current_config(),
            temp_c,
            display,
            true,
            seq_scratch,
            chunk_scratch,
            sink,
        )
        .await
    else {
        return;
    };

    let reply_bytes = outcome.reply.response();
    step.response_len = reply_bytes.len();
    response[..step.response_len].copy_from_slice(reply_bytes);
    step.deferred_begin_frame = outcome.deferred_begin_frame;
    step.abort_pending = outcome.reply.abort_pending;
    if client.is_upload_active() {
        *upload_protection = reply_protection;
        timings.reset();
        timings.start_conn_interval_us = connection.raw().params().conn_interval.as_micros() as u32;
        if step.deferred_begin_frame.is_none() {
            *upload_start = Some(pkt_start);
            timings.begin_frame_us = saturating_us_u32(pkt_start.elapsed().as_micros());
        }
        timings.frames_rx = timings.frames_rx.saturating_add(1);
        timings.bytes_rx = timings.bytes_rx.saturating_add(pkt_len);
    } else if outcome.reply.begin_frame_pending {
        persistence.on_transfer_timings(timings);
        timings.reset();
        *upload_start = None;
    }
    set_transfer_activity(monitor, persistence, client.is_upload_active());
    if outcome.reply.is_ack() || step.response_len == 0 {
        *deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_upload_data_or_end<S, P, const FRAME: usize>(
    packet: &DevicePacket,
    reply_protection: ReplyProtection,
    upload_protection: &mut ReplyProtection,
    upload_start: &mut Option<Instant>,
    deadline: &mut Instant,
    client: &Client<'_, FRAME>,
    sink: &mut S,
    persistence: &mut P,
    monitor: &LinkMonitor,
    timings: &mut TransferTimings,
    session_scratch: &mut [u8],
    response: &mut [u8; MAX_DEVICE_REPLY_LEN],
    step: &mut UploadStep,
) where
    S: DisplaySink,
    P: ConfigPersistence,
{
    let pkt_bytes = packet.as_slice();
    let pkt_len = pkt_bytes.len() as u32;
    let pkt_op = pkt_bytes.get(1).copied().map(u32::from).unwrap_or(0);
    let is_data_frame = matches!(
        pkt_op,
        wire::CMD_DIRECT_WRITE_DATA | wire::CMD_PIPE_WRITE_DATA
    );
    let was_compressed = client.is_upload_compressed();
    let pkt_start = Instant::now();
    let (pkt_res, pkt_spi_us) = client
        .process_packet_with_timed_sink(packet, session_scratch, sink, Some(timings), pkt_start)
        .await;
    let Ok(result) = pkt_res else {
        return;
    };

    let dispatch_us = saturating_us_u32(pkt_start.elapsed().as_micros());
    let reply_bytes = result.response();
    step.response_len = reply_bytes.len();
    response[..step.response_len].copy_from_slice(reply_bytes);
    step.begin_frame_pending = result.begin_frame_pending;
    step.partial_rect = result.partial_rect;
    if step.begin_frame_pending {
        *upload_protection = reply_protection;
        timings.reset();
        *upload_start = None;
    }
    if client.is_upload_active() || result.refresh_pending {
        record_dispatch_timings(
            timings,
            pkt_len,
            dispatch_us,
            pkt_spi_us,
            is_data_frame,
            was_compressed,
            step.response_len > 2 && result.is_ack(),
            result.pipe_ooo,
            result.pipe_dup,
        );
    }
    if !result.is_ack() && step.response_len >= 2 {
        let code = reply_bytes.get(2).copied().unwrap_or(0);
        persistence.on_ble_status(format_args!(
            "nack op={pkt_op:#x} len={pkt_len} code={code:#x}"
        ));
    }
    step.refresh_pending = result.refresh_pending;
    step.refresh_mode = result.refresh_mode;
    step.abort_pending = result.abort_pending;
    if step.refresh_pending {
        begin_refresh_activity(monitor, persistence);
    } else {
        set_transfer_activity(monitor, persistence, client.is_upload_active());
    }
    if result.is_ack() || step.response_len == 0 {
        *deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
    }
}

/// Apply pre-notification `begin_frame` validation/preheat and `abort_pending` hooks.
#[allow(clippy::too_many_arguments)]
pub(super) async fn prepare_begin_frame_and_abort<'stack, 'server, S, P, const FRAME: usize>(
    step: &mut UploadStep,
    connection: &GattConnection<'stack, 'server, DefaultPacketPool>,
    display: DisplayConfiguration,
    upload_protection: &mut ReplyProtection,
    upload_start: &mut Option<Instant>,
    client: &Client<'_, FRAME>,
    sink: &mut S,
    persistence: &mut P,
    monitor: &LinkMonitor,
    timings: &mut TransferTimings,
    response: &mut [u8; MAX_DEVICE_REPLY_LEN],
) where
    S: DisplaySink,
    P: ConfigPersistence,
{
    if step.abort_pending {
        sink.abort().await;
        if !step.begin_frame_pending {
            *upload_protection = ReplyProtection::Plain;
            set_transfer_activity(monitor, persistence, false);
            if timings.has_activity() {
                persistence.on_transfer_timings(timings);
                timings.reset();
                *upload_start = None;
            }
        }
    }
    if step.begin_frame_pending {
        set_transfer_activity(monitor, persistence, true);
        timings.start_conn_interval_us = connection.raw().params().conn_interval.as_micros() as u32;
        if sink
            .validate_begin_frame(display, step.partial_rect)
            .is_err()
        {
            persistence.on_ble_status(format_args!(
                "validate_begin_frame failed rect={:?}",
                step.partial_rect
            ));
            client.abort_upload();
            *upload_protection = ReplyProtection::Plain;
            set_transfer_activity(monitor, persistence, false);
            sink.abort().await;
            response[0] = wire::RESP_NACK as u8;
            step.response_len = 2;
            step.refresh_pending = false;
            persistence.on_transfer_timings(timings);
            timings.reset();
            *upload_start = None;
        } else {
            sink.set_temperature_c(live_temp_c(persistence));
            sink.preheat().await;
            step.deferred_begin_frame = Some((display, step.partial_rect));
        }
    }
}

/// Run `sink.begin_frame` concurrently with BLE RX staging into `wire_stage`,
/// preserving explicit CCCD `0x0000` cancel teardown (`4e4d3fe`), then replay
/// staged unprotected frames or emit the `OD_ERR_PANEL_BUSY` NACK on error.
///
/// Reuses caller-borrowed `response` for staged Pipe SACK encoding.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_deferred_begin_frame<'stack, 'server, S, P, const FRAME: usize>(
    bf_display: DisplayConfiguration,
    bf_rect: Option<PartialRect>,
    command: &'server Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    command_cccd_handle: Option<u16>,
    connection: &GattConnection<'stack, 'server, DefaultPacketPool>,
    sec: &mut ConnectionSecurity,
    reply_protection: ReplyProtection,
    upload_protection: &mut ReplyProtection,
    upload_start: &mut Option<Instant>,
    deadline: &mut Instant,
    client: &mut Client<'_, FRAME>,
    sink: &mut S,
    persistence: &mut P,
    monitor: &LinkMonitor,
    timings: &mut TransferTimings,
    session_scratch: &mut [u8],
    wire_stage: &mut [u8],
    response: &mut [u8; MAX_DEVICE_REPLY_LEN],
    pending_replay: &mut Option<DevicePacket>,
) -> DeferredBeginOutcome
where
    S: DisplaySink,
    P: ConfigPersistence,
{
    let bf_start = Instant::now();
    *upload_start = Some(bf_start);
    let ack_every = client.pipe_ack_every();
    let mut staged_rx = StagedPipeRx::new(wire_stage, ack_every, reply_protection);

    // `bf_fut` holds `&mut sink` for its entire lifetime, so Rust's borrow checker
    // proves `write_chunk` and `refresh` cannot run before `begin_frame` completes.
    let stage_res = overlap_begin_frame_with_rx(
        bf_display,
        bf_rect,
        command,
        command_cccd_handle,
        connection,
        sec,
        deadline,
        sink,
        persistence,
        monitor,
        timings,
        &mut staged_rx,
        response,
    )
    .await;
    timings.begin_frame_us = saturating_us_u32(bf_start.elapsed().as_micros());

    let bf_ok = match stage_res {
        Err(exit) => return DeferredBeginOutcome::Exit(exit),
        Ok(ok) => ok,
    };

    if !bf_ok {
        return handle_begin_frame_failure(
            ack_every,
            command,
            connection,
            sec,
            reply_protection,
            upload_protection,
            upload_start,
            *deadline,
            client,
            sink,
            persistence,
            monitor,
            timings,
        )
        .await;
    }

    replay_staged_frames(
        &mut staged_rx,
        command,
        connection,
        sec,
        reply_protection,
        upload_protection,
        *deadline,
        client,
        sink,
        persistence,
        monitor,
        timings,
        session_scratch,
        pending_replay,
    )
    .await
}

/// Shallow select loop overlapping `sink.begin_frame` with incoming BLE events.
#[allow(clippy::too_many_arguments)]
async fn overlap_begin_frame_with_rx<'stack, 'server, S, P>(
    bf_display: DisplayConfiguration,
    bf_rect: Option<PartialRect>,
    command: &'server Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    command_cccd_handle: Option<u16>,
    connection: &GattConnection<'stack, 'server, DefaultPacketPool>,
    sec: &mut ConnectionSecurity,
    deadline: &mut Instant,
    sink: &mut S,
    persistence: &mut P,
    monitor: &LinkMonitor,
    timings: &mut TransferTimings,
    staged_rx: &mut StagedPipeRx<'_>,
    sack_buf: &mut [u8; MAX_DEVICE_REPLY_LEN],
) -> Result<bool, SessionExit>
where
    S: DisplaySink,
    P: ConfigPersistence,
{
    let command_handle = command.handle;
    let mut bf_fut = core::pin::pin!(sink.begin_frame(bf_display, bf_rect));
    loop {
        if !staged_rx.can_rx() {
            return Ok(bf_fut.await.is_ok());
        }
        let gatt_event =
            match select(&mut bf_fut, select(connection.next(), Timer::at(*deadline))).await {
                Either::First(res) => return Ok(res.is_ok()),
                Either::Second(Either::Second(())) => return Err(SessionExit::local_disconnect()),
                Either::Second(Either::First(ev)) => ev,
            };
        handle_staged_begin_event(
            gatt_event,
            command,
            command_handle,
            command_cccd_handle,
            connection,
            sec,
            deadline,
            persistence,
            monitor,
            timings,
            staged_rx,
            sack_buf,
        )
        .await?;
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_staged_begin_event<'stack, 'server, P>(
    event: GattConnectionEvent<'stack, 'server, DefaultPacketPool>,
    command: &'server Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    command_handle: u16,
    command_cccd_handle: Option<u16>,
    connection: &GattConnection<'stack, 'server, DefaultPacketPool>,
    sec: &mut ConnectionSecurity,
    deadline: &mut Instant,
    persistence: &mut P,
    monitor: &LinkMonitor,
    timings: &mut TransferTimings,
    staged_rx: &mut StagedPipeRx<'_>,
    sack_buf: &mut [u8; MAX_DEVICE_REPLY_LEN],
) -> Result<(), SessionExit>
where
    P: ConfigPersistence,
{
    match event {
        GattConnectionEvent::Disconnected { .. } => Err(SessionExit::from_disconnect_state(
            DisconnectState::Observed,
        )),
        GattConnectionEvent::Gatt {
            event: GattEvent::Write(ev),
        } if command_cccd_handle == Some(ev.handle()) => {
            let mut cccd_disabled = false;
            ev.with_data(|_, data| {
                cccd_disabled = data.len() >= 2 && data[0] == 0 && data[1] == 0;
            });
            if let Ok(reply) = ev.accept() {
                let _ = select(reply.send(), Timer::at(*deadline)).await;
            }
            if cccd_disabled {
                return Err(SessionExit::local_disconnect());
            }
            Ok(())
        }
        GattConnectionEvent::Gatt {
            event: GattEvent::Write(ev),
        } if ev.handle() == command_handle => {
            let mut rx_pkt = None;
            ev.with_data(|_, data| {
                rx_pkt = DevicePacket::copy_from(data).ok();
            });
            if let Ok(reply) = ev.accept_unprocessed() {
                if matches!(
                    select(reply.send(), Timer::at(*deadline)).await,
                    Either::Second(())
                ) {
                    return Err(SessionExit::local_disconnect());
                }
            }
            let Some(pkt) = rx_pkt else {
                return Ok(());
            };
            match staged_rx.record_packet(pkt, sack_buf) {
                StagedRxAction::Parked => Ok(()),
                StagedRxAction::Staged => {
                    *deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                    Ok(())
                }
                StagedRxAction::SendSack(sack) => {
                    *deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                    let Some((prot, prepared)) = sack.as_prepared(sack_buf) else {
                        return Err(SessionExit::local_disconnect());
                    };
                    if !seal_and_notify(
                        command,
                        connection,
                        sec,
                        prot,
                        prepared,
                        *deadline,
                        persistence,
                    )
                    .await
                    {
                        return Err(SessionExit::local_disconnect());
                    }
                    timings.sacks_tx = timings.sacks_tx.saturating_add(1);
                    staged_rx.mark_sack_sent();
                    Ok(())
                }
            }
        }
        GattConnectionEvent::Gatt { event } => {
            if let Ok(reply) = event.accept() {
                if matches!(
                    select(reply.send(), Timer::at(*deadline)).await,
                    Either::Second(())
                ) {
                    return Err(SessionExit::local_disconnect());
                }
            }
            Ok(())
        }
        GattConnectionEvent::PhyUpdated { tx_phy, rx_phy } => {
            monitor.record_phy(tx_phy, rx_phy);
            Ok(())
        }
        GattConnectionEvent::ConnectionParamsUpdated { .. } => {
            monitor.record_conn_params_updated();
            Ok(())
        }
        _ => Ok(()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_begin_frame_failure<'stack, 'server, S, P, const FRAME: usize>(
    ack_every: Option<u8>,
    command: &'server Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    connection: &GattConnection<'stack, 'server, DefaultPacketPool>,
    sec: &mut ConnectionSecurity,
    reply_protection: ReplyProtection,
    upload_protection: &mut ReplyProtection,
    upload_start: &mut Option<Instant>,
    deadline: Instant,
    client: &mut Client<'_, FRAME>,
    sink: &mut S,
    persistence: &mut P,
    monitor: &LinkMonitor,
    timings: &mut TransferTimings,
) -> DeferredBeginOutcome
where
    S: DisplaySink,
    P: ConfigPersistence,
{
    let data_op = if ack_every.is_some() {
        wire::CMD_PIPE_WRITE_DATA as u8
    } else {
        wire::CMD_DIRECT_WRITE_DATA as u8
    };
    let fail_nack = [
        wire::RESP_NACK as u8,
        data_op,
        wire::OD_ERR_PANEL_BUSY as u8,
    ];
    if !seal_and_notify_or_teardown(
        command,
        connection,
        sec,
        reply_protection,
        PreparedReply::new(&fail_nack),
        deadline,
        client,
        sink,
        persistence,
        timings,
    )
    .await
    {
        return DeferredBeginOutcome::Exit(SessionExit::local_disconnect());
    }
    client.abort_upload();
    *upload_protection = ReplyProtection::Plain;
    set_transfer_activity(monitor, persistence, false);
    sink.abort().await;
    persistence.on_transfer_timings(timings);
    timings.reset();
    *upload_start = None;
    DeferredBeginOutcome::Aborted
}

/// Replay all unprotected wire frames staged during `begin_frame()`.
///
/// Any parked frame (including protected V1/Sec2 frames, OOO frames,
/// `CMD_PIPE_WRITE_END`, or control frames) is returned as `pending_replay`
/// so the next loop iteration routes it through full `handle_security_ingress`,
/// `guard_busy_upload_frame`, and normal dispatch without bypassing security.
#[allow(clippy::too_many_arguments)]
async fn replay_staged_frames<'stack, 'server, S, P, const FRAME: usize>(
    staged_rx: &mut StagedPipeRx<'_>,
    command: &'server Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    connection: &GattConnection<'stack, 'server, DefaultPacketPool>,
    sec: &mut ConnectionSecurity,
    reply_protection: ReplyProtection,
    upload_protection: &mut ReplyProtection,
    deadline: Instant,
    client: &mut Client<'_, FRAME>,
    sink: &mut S,
    persistence: &mut P,
    monitor: &LinkMonitor,
    timings: &mut TransferTimings,
    session_scratch: &mut [u8],
    pending_replay: &mut Option<DevicePacket>,
) -> DeferredBeginOutcome
where
    S: DisplaySink,
    P: ConfigPersistence,
{
    let mut refresh_pending = false;
    let mut refresh_mode = RefreshMode::Full;
    let mut cursor = 0usize;
    let mut replay_idx = 0usize;

    while let Some(frame_bytes) = staged_rx.next_frame(&mut cursor) {
        let Ok(pkt) = DevicePacket::copy_from(frame_bytes) else {
            replay_idx = replay_idx.saturating_add(1);
            continue;
        };
        let pkt_bytes = pkt.as_slice();
        let pkt_len = pkt_bytes.len() as u32;
        let pkt_op = pkt_bytes.get(1).copied().map(u32::from).unwrap_or(0);
        let is_data_frame = matches!(
            pkt_op,
            wire::CMD_DIRECT_WRITE_DATA | wire::CMD_PIPE_WRITE_DATA
        );
        let was_compressed = client.is_upload_compressed();
        let pkt_start = Instant::now();
        let (pkt_res, pkt_spi_us) = client
            .process_packet_with_timed_sink(&pkt, session_scratch, sink, None, pkt_start)
            .await;
        if let Ok(result) = pkt_res {
            let dispatch_us = saturating_us_u32(pkt_start.elapsed().as_micros());
            let already_acked = staged_rx.is_already_acked(true, replay_idx);
            let reply_bytes = result.response();
            let mut sack_emitted = false;
            if !reply_bytes.is_empty()
                && !(already_acked && result.is_ack() && !result.refresh_pending)
            {
                if !seal_and_notify_or_teardown(
                    command,
                    connection,
                    sec,
                    reply_protection,
                    PreparedReply::new(reply_bytes),
                    deadline,
                    client,
                    sink,
                    persistence,
                    timings,
                )
                .await
                {
                    return DeferredBeginOutcome::Exit(SessionExit::local_disconnect());
                }
                sack_emitted = reply_bytes.len() > 2 && result.is_ack();
            }
            record_dispatch_timings(
                timings,
                pkt_len,
                dispatch_us,
                pkt_spi_us,
                is_data_frame,
                was_compressed,
                sack_emitted,
                result.pipe_ooo,
                result.pipe_dup,
            );
            if result.refresh_pending {
                refresh_pending = true;
                refresh_mode = result.refresh_mode;
            }
            if result.abort_pending {
                *upload_protection = ReplyProtection::Plain;
                set_transfer_activity(monitor, persistence, false);
                sink.abort().await;
            }
        }
        replay_idx = replay_idx.saturating_add(1);
    }

    *pending_replay = staged_rx.take_parked();
    DeferredBeginOutcome::Ready {
        refresh_pending,
        refresh_mode,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn finish_upload_refresh<'stack, 'server, S, P, const FRAME: usize>(
    command: &'server Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    connection: &GattConnection<'stack, 'server, DefaultPacketPool>,
    sec: &mut ConnectionSecurity,
    upload_protection: &mut ReplyProtection,
    refresh_mode: RefreshMode,
    upload_start: &mut Option<Instant>,
    deadline: &mut Instant,
    client: &mut Client<'_, FRAME>,
    sink: &mut S,
    persistence: &mut P,
    monitor: &LinkMonitor,
    timings: &mut TransferTimings,
) -> bool
where
    S: DisplaySink,
    P: ConfigPersistence,
{
    timings.conn_interval_us = connection.raw().params().conn_interval.as_micros() as u32;
    begin_refresh_activity(monitor, persistence);
    let ref_start = Instant::now();
    if let Some(started) = *upload_start {
        timings.transfer_us =
            saturating_us_u32(ref_start.saturating_duration_since(started).as_micros());
    }
    let refresh_ticket = client.take_refresh_ticket();
    let ok = sink.refresh(refresh_mode).await.is_ok();
    end_refresh_activity(monitor, persistence);
    timings.refresh_us = saturating_us_u32(ref_start.elapsed().as_micros());
    if let Some(started) = *upload_start {
        timings.total_us = saturating_us_u32(started.elapsed().as_micros());
    }
    timings.completed = ok;
    let info = monitor.snapshot();
    timings.rssi_dbm = info.rssi_dbm;
    timings.tx_phy = info.tx_phy;
    timings.rx_phy = info.rx_phy;
    *deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
    let refresh_prot = *upload_protection;
    *upload_protection = ReplyProtection::Plain;
    let refresh_outcome = if ok {
        RefreshOutcome::Completed
    } else {
        RefreshOutcome::FailedAfterPanelMutation
    };
    if let Some(ticket) = refresh_ticket {
        if let Ok(refresh_reply) = client.complete_refresh_with_ticket(ticket, refresh_outcome) {
            if !seal_and_notify_or_teardown(
                command,
                connection,
                sec,
                refresh_prot,
                PreparedReply::new(refresh_reply.response()),
                *deadline,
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
    }
    persistence.on_transfer_timings(timings);
    timings.reset();
    *upload_start = None;
    true
}
