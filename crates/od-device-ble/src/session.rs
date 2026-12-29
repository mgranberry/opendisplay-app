//! Per-connection BLE GATT session dispatch (`serve_client`), control adapter,
//! shared-device `Client` generation handle, and consolidated exit cleanup (`OD-178`).

use core::cell::RefCell;
use embassy_time::{Duration, Instant};
use od_device::command_dispatch::PreparedReply;
use od_device::control::{build_msd_payload_from, TransferTimings};
use od_device::ota::OtaSink;
#[cfg(feature = "ota-rodie")]
use od_device::ota::{OtaAction, OtaReceiver};
use od_device::security::{ConnectionSecurity, ReplyProtection};
#[cfg(feature = "ota-smp")]
use od_device::smp_ota::SmpOtaReceiver;
use od_device::storage::ConfigWriteReassembler;
#[cfg(all(test, feature = "ota-rodie"))]
use od_device::PartialRect;
#[cfg(test)]
use od_device::RefreshMode;
use od_device::{
    DeviceError, DevicePacket, DeviceReply, DisplayConfiguration, DisplaySink, RefreshOutcome,
    RefreshTicket, SharedDevice, MAX_DEVICE_REPLY_LEN,
};
#[cfg(feature = "ota-smp")]
use od_ota::smp::{SmpReassembler, SMP_MAX_PACKET_LEN};
use od_proto::generated::wire_constants as wire;
use trouble_host::prelude::*;

mod commands;
mod upload;

use crate::advertising::{AdvStartupSupervisor, DisconnectState};
use crate::gatt_reply::{seal_and_notify_or_teardown, teardown_client_resources};
use crate::link_tuning::{set_transfer_activity, LinkMonitor};
use crate::persistence::{ConfigCommitError, ConfigPersistence};
#[cfg(feature = "bonding")]
use crate::Identity;
use crate::{ApplicationConfiguration, CHARACTERISTIC_CAPACITY};

use commands::{
    await_next_event, handle_gatt_event, init_connection_security, process_security_ingress,
    try_dispatch_service_command, EventStep, IngressStep, ServiceStep,
};
use upload::{
    dispatch_upload_packet, finish_upload_refresh, prepare_begin_frame_and_abort,
    run_deferred_begin_frame, DeferredBeginOutcome,
};

/// Maximum interval without an accepted upload command or completed image.
const CONNECTION_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Gratuitous Pipe SACK idle delay when `ack_every > 1` leaves unacknowledged frames.
const PIPE_IDLE_SACK_DELAY: Duration = Duration::from_millis(75);
/// Delay before resetting after `CMD_CONFIG_WRITE` or `CMD_REBOOT` so BLE ACK flushes.
const REBOOT_FLUSH_DELAY: Duration = Duration::from_millis(150);

/// Exit reason returned by the main session loop so every exit path flows
/// through one consolidated cleanup block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SessionExit {
    disconnect_state: DisconnectState,
    initiate_disconnect: bool,
}

impl SessionExit {
    const fn local_disconnect() -> Self {
        Self {
            disconnect_state: DisconnectState::Pending,
            initiate_disconnect: true,
        }
    }

    const fn remote_disconnected() -> Self {
        Self {
            disconnect_state: DisconnectState::Observed,
            initiate_disconnect: false,
        }
    }

    const fn from_disconnect_state(disconnect_state: DisconnectState) -> Self {
        Self {
            disconnect_state,
            initiate_disconnect: matches!(disconnect_state, DisconnectState::Pending),
        }
    }
}

/// Transport-neutral control adapter bridging BLE `ApplicationConfiguration`,
/// `DisplaySink`, and `ConfigPersistence` into `od_device::control::DeviceControl`.
struct BleControlAdapter<'a, S, P> {
    config: &'a ApplicationConfiguration<'a>,
    sink: &'a mut S,
    persistence: &'a mut P,
}

impl<S: DisplaySink, P: ConfigPersistence> od_device::control::DeviceControl
    for BleControlAdapter<'_, S, P>
{
    type Crypto = P::Crypto;

    fn board_crypto(&self) -> &Self::Crypto {
        self.persistence.board_crypto()
    }

    fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
        self.persistence.board_crypto_mut()
    }

    fn ident(&self) -> od_device::control::DeviceIdentConfig {
        od_device::control::DeviceIdentConfig {
            display: self.config.display,
            target: self.config.target,
            panel_ic_type: self.config.panel_ic_type,
            board: self.config.board,
        }
    }

    fn current_config(&self) -> &[u8] {
        self.persistence.current_config()
    }

    async fn commit_config(
        &mut self,
        blob: &[u8],
    ) -> Result<(), od_device::control::ControlCommitError> {
        if !self.sink.validate_config_commit(blob) {
            return Err(od_device::control::ControlCommitError::Failed);
        }
        self.persistence
            .commit_config(blob)
            .await
            .map_err(|e| match e {
                ConfigCommitError::Busy => od_device::control::ControlCommitError::Busy,
                ConfigCommitError::Failed => od_device::control::ControlCommitError::Failed,
            })
    }

    async fn clear_config(
        &mut self,
        scratch: &mut [u8],
    ) -> Result<(), od_device::control::ControlCommitError> {
        self.persistence
            .clear_config(scratch)
            .await
            .map_err(|e| match e {
                ConfigCommitError::Busy => od_device::control::ControlCommitError::Busy,
                ConfigCommitError::Failed => od_device::control::ControlCommitError::Failed,
            })
    }

    fn allow_write(&self) -> bool {
        self.persistence.allow_write()
    }

    fn clear_reboot_flag(&mut self) {
        self.persistence.clear_reboot_flag();
    }

    fn msd_payload(&self) -> Option<[u8; 14]> {
        Some(build_msd_payload_from(self.persistence.msd_telemetry()))
    }

    fn power_off(&mut self) -> bool {
        self.persistence.power_off()
    }

    fn deep_sleep(
        &mut self,
        req: od_device::control::DeepSleepRequest,
    ) -> Result<od_device::control::DeepSleepAck, od_device::control::DeepSleepError> {
        self.persistence.deep_sleep(req)
    }

    fn supports_dfu(&self) -> bool {
        self.persistence.supports_dfu()
    }

    fn enter_dfu(&mut self) -> ! {
        self.persistence.enter_dfu()
    }

    fn led_activate(
        &mut self,
        instance: u8,
        pattern: od_proto::lifecycle::LedFlashPattern,
    ) -> od_device::control::FeedbackOutcome {
        self.persistence.led_activate(instance, pattern)
    }

    fn led_stop(&mut self, instance: u8) -> od_device::control::FeedbackOutcome {
        self.persistence.led_stop(instance)
    }

    fn buzzer_play(
        &mut self,
        instance: u8,
        outer_repeats: u8,
        patterns: &[u8],
    ) -> od_device::control::FeedbackOutcome {
        self.persistence
            .buzzer_play(instance, outer_repeats, patterns)
    }

    fn reboot(&mut self) -> ! {
        self.persistence.reboot()
    }
}

#[inline]
pub(super) const fn saturating_us_u32(us: u64) -> u32 {
    if us > u32::MAX as u64 {
        u32::MAX
    } else {
        us as u32
    }
}

#[allow(clippy::too_many_arguments)]
fn record_dispatch_timings(
    timings: &mut TransferTimings,
    pkt_len: u32,
    dispatch_us: u32,
    pkt_spi_us: u32,
    is_data_frame: bool,
    was_compressed: bool,
    sack_emitted: bool,
    pipe_ooo: bool,
    pipe_dup: bool,
) {
    let non_spi_us = dispatch_us.saturating_sub(pkt_spi_us);
    timings.frames_rx = timings.frames_rx.saturating_add(1);
    timings.bytes_rx = timings.bytes_rx.saturating_add(pkt_len);
    timings.ble_dispatch_us = timings.ble_dispatch_us.saturating_add(dispatch_us);
    timings.spi_write_us = timings.spi_write_us.saturating_add(pkt_spi_us);
    if is_data_frame && was_compressed {
        timings.inflate_us = timings.inflate_us.saturating_add(non_spi_us);
    } else {
        timings.proto_us = timings.proto_us.saturating_add(non_spi_us);
    }
    timings.inflate_and_proto_us = timings.inflate_us.saturating_add(timings.proto_us);
    if sack_emitted {
        timings.sacks_tx = timings.sacks_tx.saturating_add(1);
    }
    if pipe_ooo {
        timings.ooo_frames = timings.ooo_frames.saturating_add(1);
    }
    if pipe_dup {
        timings.dup_frames = timings.dup_frames.saturating_add(1);
    }
}

/// Consolidated per-session exit cleanup shared by every `serve_client` exit path.
///
/// Guarantees `sec.on_disconnect()`, `ota_rx.abort_if_active`, `smp_rx.abort_if_active`
/// and `smp_reassembler.reset()` (`ota-smp`), and upload/panel rail + timing teardown
/// always run regardless of which branch exited.
#[allow(clippy::too_many_arguments)]
async fn run_session_cleanup_core<
    const FRAME: usize,
    S: DisplaySink,
    P: ConfigPersistence,
    O: OtaSink,
>(
    sec: &mut ConnectionSecurity,
    #[cfg_attr(
        not(any(feature = "ota-rodie", feature = "ota-smp")),
        allow(unused_variables)
    )]
    ota_sink: &mut O,
    #[cfg(feature = "ota-rodie")] ota_rx: &mut OtaReceiver,
    #[cfg(feature = "ota-smp")] smp_rx: &mut SmpOtaReceiver,
    #[cfg(feature = "ota-smp")] smp_reassembler: &mut SmpReassembler<SMP_MAX_PACKET_LEN>,
    client: &mut Client<'_, FRAME>,
    sink: &mut S,
    persistence: &mut P,
    timings: &mut TransferTimings,
) {
    sec.on_disconnect();
    #[cfg(feature = "ota-rodie")]
    ota_rx.abort_if_active(ota_sink).await;
    #[cfg(feature = "ota-smp")]
    {
        smp_rx.abort_if_active(ota_sink).await;
        smp_reassembler.reset();
    }
    teardown_client_resources(client, sink, persistence, timings).await;
}

/// Consolidated exit finalization: bond LRU recency, security/OTA/upload teardown,
/// and optional local disconnect initiation.
#[allow(clippy::too_many_arguments)]
async fn finalize_session_exit<'stack, 'server, S, P, O, const FRAME: usize>(
    exit: SessionExit,
    connection: &GattConnection<'stack, 'server, DefaultPacketPool>,
    sec: &mut ConnectionSecurity,
    ota_sink: &mut O,
    #[cfg(feature = "ota-rodie")] ota_rx: &mut OtaReceiver,
    #[cfg(feature = "ota-smp")] smp_rx: &mut SmpOtaReceiver,
    #[cfg(feature = "ota-smp")] smp_reassembler: &mut SmpReassembler<SMP_MAX_PACKET_LEN>,
    client: &mut Client<'_, FRAME>,
    sink: &mut S,
    persistence: &mut P,
    timings: &mut TransferTimings,
) -> DisconnectState
where
    S: DisplaySink,
    P: ConfigPersistence,
    O: OtaSink,
{
    #[cfg(feature = "bonding")]
    {
        let raw = connection.raw();
        if raw.is_bonded_peer() && raw.security_level().is_ok_and(|s| s.encrypted()) {
            let identity = Identity {
                addr: raw.peer_address(),
                irk: None,
            };
            persistence.note_bond_used(&identity).await;
        }
    }
    run_session_cleanup_core(
        sec,
        ota_sink,
        #[cfg(feature = "ota-rodie")]
        ota_rx,
        #[cfg(feature = "ota-smp")]
        smp_rx,
        #[cfg(feature = "ota-smp")]
        smp_reassembler,
        client,
        sink,
        persistence,
        timings,
    )
    .await;
    if exit.initiate_disconnect {
        connection.raw().disconnect();
    }
    exit.disconnect_state
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn serve_client<'stack, 'server, S, P, O, const FRAME: usize>(
    connection: &GattConnection<'stack, 'server, DefaultPacketPool>,
    command: &'server Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    #[cfg(feature = "ota-smp")] smp_char: &'server Characteristic<
        heapless::Vec<u8, CHARACTERISTIC_CAPACITY>,
    >,
    config: ApplicationConfiguration<'_>,
    device: &RefCell<SharedDevice<FRAME>>,
    sink: &mut S,
    persistence: &mut P,
    #[cfg_attr(
        not(any(feature = "ota-rodie", feature = "ota-smp")),
        allow(unused_variables)
    )]
    ota_sink: &mut O,
    #[cfg(feature = "ota-rodie")] ota_rx: &mut OtaReceiver,
    #[cfg(feature = "ota-smp")] smp_rx: &mut SmpOtaReceiver,
    #[cfg(feature = "ota-smp")] smp_reassembler: &mut SmpReassembler<SMP_MAX_PACKET_LEN>,
    monitor: &LinkMonitor,
    startup: &mut AdvStartupSupervisor,
    session_scratch: &mut [u8],
    wire_stage: &mut [u8],
) -> DisconnectState
where
    S: DisplaySink,
    P: ConfigPersistence,
    O: OtaSink,
{
    let display = config.display;
    let command_handle = command.handle;
    let command_cccd_handle = command.cccd_handle;
    let Ok(mut client) = Client::connect(device) else {
        #[cfg(feature = "ota-rodie")]
        ota_rx.abort_if_active(ota_sink).await;
        #[cfg(feature = "ota-smp")]
        {
            smp_rx.abort_if_active(ota_sink).await;
            smp_reassembler.reset();
        }
        connection.raw().disconnect();
        return DisconnectState::Pending;
    };

    let mut config_writer = ConfigWriteReassembler::new();
    let mut sec = init_connection_security(connection, persistence);
    let mut timings = TransferTimings::default();
    let mut upload_start: Option<Instant> = None;
    let mut upload_protection = ReplyProtection::Plain;
    let mut pending_replay: Option<DevicePacket> = None;
    let mut deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
    let mut response = [0u8; MAX_DEVICE_REPLY_LEN];

    let exit: SessionExit = 'session: loop {
        #[cfg(feature = "ota-rodie")]
        let rodie_ota_active = ota_rx.is_active();
        #[cfg(not(feature = "ota-rodie"))]
        let rodie_ota_active = false;
        #[cfg(feature = "ota-smp")]
        let smp_ota_active = smp_rx.is_active();
        #[cfg(not(feature = "ota-smp"))]
        let smp_ota_active = false;
        let any_ota_active = rodie_ota_active || smp_ota_active;

        persistence.on_ble_transfer_active(client.is_upload_active() || any_ota_active);
        if !client.is_upload_active() {
            upload_protection = ReplyProtection::Plain;
        }
        if Instant::now() >= deadline {
            break 'session SessionExit::local_disconnect();
        }

        response[0] = wire::RESP_NACK as u8;
        response[1] = 0;

        let mut packet = pending_replay.take();
        let has_command = if let Some(replayed_pkt) = packet.as_ref() {
            let data = replayed_pkt.as_slice();
            if data.len() >= 2 {
                response[1] = data[1];
                true
            } else {
                packet = None;
                false
            }
        } else {
            let event = match await_next_event(
                connection,
                command,
                &mut sec,
                upload_protection,
                deadline,
                &mut client,
                sink,
                persistence,
                &mut timings,
                &mut response,
            )
            .await
            {
                Ok(Some(ev)) => ev,
                Ok(None) => continue 'session,
                Err(exit) => break 'session exit,
            };
            match handle_gatt_event(
                event,
                connection,
                command_handle,
                command_cccd_handle,
                #[cfg(feature = "ota-smp")]
                smp_char,
                &mut sec,
                &config_writer,
                rodie_ota_active,
                &mut deadline,
                &client,
                persistence,
                ota_sink,
                #[cfg(feature = "ota-smp")]
                smp_rx,
                #[cfg(feature = "ota-smp")]
                smp_reassembler,
                monitor,
                session_scratch,
                &mut response,
                &mut packet,
            )
            .await
            {
                EventStep::Command { has_command } => has_command,
                EventStep::Continue => continue 'session,
                EventStep::Exit(exit) => break 'session exit,
            }
        };

        set_transfer_activity(
            monitor,
            persistence,
            client.is_upload_active() || any_ota_active,
        );

        let busy_ingress = client.is_upload_active() || any_ota_active || config_writer.is_active();
        let reply_protection = match process_security_ingress(
            command,
            connection,
            &config,
            &mut sec,
            &mut packet,
            busy_ingress,
            sink,
            persistence,
            session_scratch,
            &mut deadline,
        )
        .await
        {
            IngressStep::Forward(protection) => protection,
            IngressStep::Continue => continue 'session,
            IngressStep::Exit(exit) => break 'session exit,
        };

        if let Some(pkt) = &packet {
            match try_dispatch_service_command(
                pkt.as_slice(),
                command,
                connection,
                &config,
                &mut sec,
                reply_protection,
                &mut config_writer,
                any_ota_active,
                #[cfg(feature = "ota-rodie")]
                smp_ota_active,
                &mut deadline,
                &mut client,
                sink,
                persistence,
                ota_sink,
                #[cfg(feature = "ota-rodie")]
                ota_rx,
                monitor,
                startup,
                session_scratch,
                &mut timings,
            )
            .await
            {
                ServiceStep::Handled => continue 'session,
                ServiceStep::Exit(exit) => break 'session exit,
                ServiceStep::Unhandled => {}
            }
        }

        let mut step = dispatch_upload_packet(
            packet.as_ref(),
            connection,
            display,
            any_ota_active,
            reply_protection,
            &mut upload_protection,
            &mut upload_start,
            &mut config_writer,
            &mut deadline,
            &client,
            sink,
            persistence,
            monitor,
            &mut timings,
            session_scratch,
            &mut response,
        )
        .await;

        prepare_begin_frame_and_abort(
            &mut step,
            connection,
            display,
            &mut upload_protection,
            &mut upload_start,
            &client,
            sink,
            persistence,
            monitor,
            &mut timings,
            &mut response,
        )
        .await;

        if has_command
            && step.response_len > 0
            && !seal_and_notify_or_teardown(
                command,
                connection,
                &mut sec,
                reply_protection,
                PreparedReply::new(&response[..step.response_len]),
                deadline,
                &mut client,
                sink,
                persistence,
                &mut timings,
            )
            .await
        {
            break 'session SessionExit::local_disconnect();
        }

        if let Some((bf_display, bf_rect)) = step.deferred_begin_frame {
            match run_deferred_begin_frame(
                bf_display,
                bf_rect,
                command,
                command_cccd_handle,
                connection,
                &mut sec,
                reply_protection,
                &mut upload_protection,
                &mut upload_start,
                &mut deadline,
                &mut client,
                sink,
                persistence,
                monitor,
                &mut timings,
                session_scratch,
                wire_stage,
                &mut response,
                &mut pending_replay,
            )
            .await
            {
                DeferredBeginOutcome::Exit(exit) => break 'session exit,
                DeferredBeginOutcome::Aborted => {
                    step.refresh_pending = false;
                }
                DeferredBeginOutcome::Ready {
                    refresh_pending,
                    refresh_mode,
                } => {
                    if refresh_pending {
                        step.refresh_pending = true;
                        step.refresh_mode = refresh_mode;
                    }
                }
            }
        }

        if step.refresh_pending
            && !finish_upload_refresh(
                command,
                connection,
                &mut sec,
                &mut upload_protection,
                step.refresh_mode,
                &mut upload_start,
                &mut deadline,
                &mut client,
                sink,
                persistence,
                monitor,
                &mut timings,
            )
            .await
        {
            break 'session SessionExit::local_disconnect();
        }
    };

    finalize_session_exit(
        exit,
        connection,
        &mut sec,
        ota_sink,
        #[cfg(feature = "ota-rodie")]
        ota_rx,
        #[cfg(feature = "ota-smp")]
        smp_rx,
        #[cfg(feature = "ota-smp")]
        smp_reassembler,
        &mut client,
        sink,
        persistence,
        &mut timings,
    )
    .await
}

fn live_temp_c<P: ConfigPersistence>(persistence: &P) -> i8 {
    od_device::temp_c_from_half_c(persistence.msd_telemetry().temperature_half_c)
}

/// Transport-independent connection boundary. The generation is captured when
/// the connection is accepted and travels with every request.
pub(crate) struct Client<'a, const FRAME: usize> {
    device: &'a RefCell<SharedDevice<FRAME>>,
    generation: u32,
}

impl<'a, const FRAME: usize> Client<'a, FRAME> {
    pub(crate) fn connect(device: &'a RefCell<SharedDevice<FRAME>>) -> Result<Self, DeviceError> {
        let mut dev = device.borrow_mut();
        let _ = dev.set_pipe_limits(od_device::PIPE_BLE_LIMITS);
        let generation = dev.connect()?;
        drop(dev);
        Ok(Self { device, generation })
    }

    #[allow(clippy::await_holding_refcell_ref, clippy::too_many_arguments)]
    async fn dispatch_upload_start_with_sink<S: DisplaySink>(
        &self,
        request: &[u8],
        config_blob: &[u8],
        temp_c: i8,
        default_display: DisplayConfiguration,
        defer_empty_drive_begin: bool,
        sequence_scratch: &mut [u8],
        chunk_buf: &mut [u8],
        sink: &mut S,
    ) -> Result<Option<od_device::UploadStartOutcome>, DeviceError> {
        self.device
            .borrow_mut()
            .dispatch_upload_start_with_sink(
                self.generation,
                request,
                config_blob,
                temp_c,
                default_display,
                defer_empty_drive_begin,
                sequence_scratch,
                chunk_buf,
                sink,
            )
            .await
    }

    fn has_pending_sack(&self) -> bool {
        self.device.borrow().has_pending_sack(self.generation)
    }

    fn is_upload_active(&self) -> bool {
        self.device.borrow().is_upload_active()
    }

    pub(super) fn invalidate_baseline(&mut self) {
        self.device.borrow_mut().invalidate_baseline();
    }

    fn is_upload_compressed(&self) -> bool {
        self.device.borrow().is_upload_compressed()
    }

    fn pipe_ack_every(&self) -> Option<u8> {
        self.device.borrow().pipe_ack_every()
    }

    fn encode_idle_sack(&self, out: &mut [u8]) -> Result<usize, DeviceError> {
        self.device
            .borrow_mut()
            .encode_idle_sack(self.generation, out)
    }

    #[cfg(test)]
    fn process_packet(&self, packet: &DevicePacket) -> Result<DeviceReply, DeviceError> {
        self.device
            .borrow_mut()
            .on_request(self.generation, packet.as_slice())
    }

    // `serve_client` is the sole borrower during `MAX_CONNECTIONS == 1`, and the
    // async `sink` closure only drives `DisplaySink::write_chunk`. Keeping one
    // helper avoids duplicating `DeviceCore::on_request_with_async_sink` across
    // call sites in `serve_client`.
    #[allow(clippy::await_holding_refcell_ref)]
    async fn process_packet_with_timed_sink<S: DisplaySink>(
        &self,
        packet: &DevicePacket,
        chunk_buf: &mut [u8],
        sink: &mut S,
        mut timings: Option<&mut TransferTimings>,
        pkt_start: Instant,
    ) -> (Result<DeviceReply, DeviceError>, u32) {
        let mut first_spi_chunk = true;
        let mut pkt_spi_us = 0u32;
        let res = self
            .device
            .borrow_mut()
            .on_request_with_async_sink(
                self.generation,
                packet.as_slice(),
                chunk_buf,
                async |offset, packed| {
                    if first_spi_chunk {
                        first_spi_chunk = false;
                        if let Some(t) = timings.as_deref_mut() {
                            t.record_pkt_to_spi(saturating_us_u32(pkt_start.elapsed().as_micros()));
                        }
                    }
                    let spi_start = Instant::now();
                    let write_res = sink
                        .write_chunk(offset as usize, packed)
                        .await
                        .map_err(|_| ());
                    pkt_spi_us = pkt_spi_us
                        .saturating_add(saturating_us_u32(spi_start.elapsed().as_micros()));
                    write_res
                },
            )
            .await;
        (res, pkt_spi_us)
    }

    #[cfg(feature = "ota-rodie")]
    #[allow(clippy::await_holding_refcell_ref, clippy::too_many_arguments)]
    async fn dispatch_ota_frame<O: OtaSink>(
        &self,
        frame: &[u8],
        ota_rx: &mut OtaReceiver,
        ota_sink: &mut O,
        config_writer: &mut ConfigWriteReassembler,
        session_scratch: &mut [u8],
        allow_write: bool,
        ota_reply: &mut [u8],
    ) -> Option<OtaAction> {
        let mut dev = self.device.borrow_mut();
        od_device::ota::dispatch_ota_frame(
            frame,
            &mut dev,
            ota_rx,
            ota_sink,
            config_writer,
            session_scratch,
            allow_write,
            ota_reply,
        )
        .await
    }

    fn abort_upload(&self) -> bool {
        self.device.borrow_mut().abort_upload(self.generation)
    }

    #[cfg(test)]
    fn handle_direct_or_partial_start(
        &self,
        request: &[u8],
    ) -> Result<(DeviceReply, usize), DeviceError> {
        self.device
            .borrow_mut()
            .handle_direct_or_partial_start(self.generation, request)
    }

    #[cfg(test)]
    #[allow(clippy::await_holding_refcell_ref)]
    async fn feed_initial_drive_data_streaming(
        &self,
        initial_data: &[u8],
        chunk_buf: &mut [u8],
        sink: impl core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), ()>,
    ) -> Result<(), DeviceError> {
        self.device
            .borrow_mut()
            .feed_initial_drive_data_streaming(self.generation, initial_data, chunk_buf, sink)
            .await
    }

    pub(super) fn take_refresh_ticket(&self) -> Option<RefreshTicket> {
        self.device
            .borrow_mut()
            .take_refresh_ticket(self.generation)
    }

    pub(super) fn complete_refresh_with_ticket(
        &self,
        ticket: RefreshTicket,
        outcome: RefreshOutcome,
    ) -> Result<DeviceReply, DeviceError> {
        self.device
            .borrow_mut()
            .complete_refresh_with_ticket(ticket, outcome)
    }

    pub(crate) fn disconnect(&mut self) -> bool {
        self.device.borrow_mut().disconnect(self.generation)
    }
}

impl<const FRAME: usize> Drop for Client<'_, FRAME> {
    fn drop(&mut self) {
        self.device.borrow_mut().disconnect(self.generation);
    }
}

#[cfg(test)]
mod tests;

#[cfg(kani)]
mod kani_dispatch_proofs;
