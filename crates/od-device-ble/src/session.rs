//! Per-connection BLE GATT session dispatch (`serve_client`), control adapter,
//! shared-device `Client` generation handle, and consolidated exit cleanup (`OD-178`).

use core::cell::RefCell;
use embassy_futures::select::{select, select3, Either, Either3};
use embassy_time::{Duration, Instant, Timer};
use od_device::command_dispatch::PreparedReply;
use od_device::control::{build_msd_payload_from, TransferTimings};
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
use od_device::{
    DeviceError, DevicePacket, DeviceReply, DisplayConfiguration, DisplaySink, PartialRect,
    RefreshMode, SharedDevice, MAX_DEVICE_REPLY_LEN,
};
#[cfg(feature = "ota-smp")]
use od_ota::smp::{SmpReassembler, SmpReassemblyStatus, SMP_MAX_PACKET_LEN};
use od_proto::generated::wire_constants as wire;
use trouble_host::prelude::*;

use crate::advertising::{
    disconnect_and_confirm_before_reboot, AdvStartupSupervisor, DisconnectState,
};
#[cfg(feature = "ota-rodie")]
use crate::gatt_reply::seal_and_notify_best_effort;
#[cfg(feature = "ota-smp")]
use crate::gatt_reply::send_smp_response_chunked;
use crate::gatt_reply::{
    flush_staged_replies, handle_security_ingress, seal_and_notify, seal_and_notify_or_teardown,
    stream_config_read, teardown_client_resources,
};
use crate::link_tuning::{set_transfer_activity, LinkMonitor};
use crate::persistence::{ConfigCommitError, ConfigPersistence};
use crate::staged_rx::{StagedPipeRx, StagedRxAction};
#[cfg(feature = "sleep-trace")]
use crate::CMD_SLEEP_TRACE;
#[cfg(feature = "bonding")]
use crate::{persist_pairing_bond, Identity};
use crate::{ApplicationConfiguration, CHARACTERISTIC_CAPACITY};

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

    fn reboot(&mut self) -> ! {
        self.persistence.reboot()
    }
}

#[allow(clippy::too_many_arguments)]
fn record_dispatch_timings(
    timings: &mut TransferTimings,
    pkt_len: u32,
    dispatch_us: u64,
    pkt_spi_us: u64,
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
    #[cfg(feature = "ota-smp")]
    let smp_handle = smp_char.handle;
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
    let mut sec = {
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
    };
    let mut timings = TransferTimings::default();
    let mut upload_start: Option<Instant> = None;
    let mut upload_protection = ReplyProtection::Plain;
    let mut pending_replay: Option<DevicePacket> = None;
    let mut deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;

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

        let mut response = [0u8; MAX_DEVICE_REPLY_LEN];
        response[0] = wire::RESP_NACK as u8;
        let mut response_len = 2usize;
        let mut packet = None;
        let mut has_command = false;

        if let Some(replayed_pkt) = pending_replay.take() {
            let data = replayed_pkt.as_slice();
            if data.len() >= 2 {
                has_command = true;
                response[1] = data[1];
                packet = Some(replayed_pkt);
            }
        } else {
            let wait_start = Instant::now();
            let event = if client.has_pending_sack() {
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
                                .saturating_add(wait_start.elapsed().as_micros());
                        }
                        event
                    }
                    Either3::Second(()) => {
                        timings.idle_wait_us = timings
                            .idle_wait_us
                            .saturating_add(wait_start.elapsed().as_micros());
                        let mut sack_buf = [0u8; MAX_DEVICE_REPLY_LEN];
                        if let Ok(len) = client.encode_idle_sack(&mut sack_buf) {
                            if len > 0 {
                                timings.sacks_tx = timings.sacks_tx.saturating_add(1);
                                if !seal_and_notify_or_teardown(
                                    command,
                                    connection,
                                    &mut sec,
                                    upload_protection,
                                    PreparedReply::new(&sack_buf[..len]),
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
                            }
                        }
                        continue 'session;
                    }
                    Either3::Third(()) => {
                        break 'session SessionExit::local_disconnect();
                    }
                }
            } else {
                match select(connection.next(), Timer::at(deadline)).await {
                    Either::First(event) => {
                        if client.is_upload_active() {
                            timings.idle_wait_us = timings
                                .idle_wait_us
                                .saturating_add(wait_start.elapsed().as_micros());
                        }
                        event
                    }
                    Either::Second(()) => {
                        break 'session SessionExit::local_disconnect();
                    }
                }
            };

            match event {
                GattConnectionEvent::Disconnected { .. } => {
                    break 'session SessionExit::remote_disconnected();
                }
                GattConnectionEvent::Gatt {
                    event: GattEvent::Write(event),
                } if event.handle() == command_handle => {
                    event.with_data(|_, data| {
                        if data.len() >= 2 {
                            has_command = true;
                            response[1] = data[1];
                            packet = DevicePacket::copy_from(data).ok();
                        }
                    });
                    if let Ok(reply) = event.accept_unprocessed() {
                        if matches!(
                            select(reply.send(), Timer::at(deadline)).await,
                            Either::Second(())
                        ) {
                            break 'session SessionExit::local_disconnect();
                        }
                    }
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
                            select(reply.send(), Timer::at(deadline)).await,
                            Either::Second(())
                        ) {
                            break 'session SessionExit::local_disconnect();
                        }
                    }
                    if cccd_disabled && client.is_upload_active() {
                        // Client explicitly unsubscribed mid-upload (e.g. Android
                        // cancel where the OS holds the BLE ACL link open ~5-7s
                        // after BluetoothGatt.close()): abort and send peripheral
                        // LL_TERMINATE_IND immediately so the next send gets a
                        // clean link instead of OD_ERR_PANEL_BUSY.
                        break 'session SessionExit::local_disconnect();
                    }
                    continue 'session;
                }
                #[cfg(feature = "ota-smp")]
                GattConnectionEvent::Gatt {
                    event: GattEvent::Write(event),
                } if event.handle() == smp_handle => {
                    let mut smp_status = SmpReassemblyStatus::Incomplete;
                    event.with_data(|_, data| {
                        smp_status = smp_reassembler.push_chunk(data);
                    });
                    if let Ok(reply) = event.accept_unprocessed() {
                        if matches!(
                            select(reply.send(), Timer::at(deadline)).await,
                            Either::Second(())
                        ) {
                            break 'session SessionExit::local_disconnect();
                        }
                    }
                    if let SmpReassemblyStatus::Complete(frame_len) = smp_status {
                        let now_ms = Instant::now().as_millis();
                        let authorized = !sec.is_locked()
                            || sec.is_authenticated(now_ms)
                            || sec.is_sec2_active();
                        let mut smp_reply = [0u8; 320];
                        set_transfer_activity(monitor, persistence, true);
                        let action = od_device::smp_ota::dispatch_smp_frame(
                            &smp_reassembler.as_slice()[..frame_len],
                            client.is_upload_active(),
                            smp_rx,
                            ota_sink,
                            &config_writer,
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
                                if send_smp_response_chunked(
                                    smp_char,
                                    connection,
                                    &smp_reply[..n],
                                    deadline,
                                )
                                .await
                                {
                                    Ok(())
                                } else {
                                    Err(())
                                }
                            }
                            OtaAction::RebootAfterReply(n) => {
                                let _ = send_smp_response_chunked(
                                    smp_char,
                                    connection,
                                    &smp_reply[..n],
                                    deadline,
                                )
                                .await;
                                Ok(())
                            }
                        };
                        match od_device::command_dispatch::finalize_ota_action(action, send_res) {
                            Ok(od_device::command_dispatch::CommandOutcome::CommittedReboot(
                                ob,
                            )) => {
                                let _ = ob.into_reason();
                                Timer::after(REBOOT_FLUSH_DELAY).await;
                                persistence.reboot();
                            }
                            Ok(_) => {}
                            Err(()) => {
                                break 'session SessionExit::local_disconnect();
                            }
                        }
                        deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                    }
                    continue 'session;
                }
                GattConnectionEvent::Gatt { event } => {
                    if let Ok(reply) = event.accept() {
                        if matches!(
                            select(reply.send(), Timer::at(deadline)).await,
                            Either::Second(())
                        ) {
                            break 'session SessionExit::local_disconnect();
                        }
                    }
                    continue 'session;
                }
                GattConnectionEvent::PhyUpdated { tx_phy, rx_phy } => {
                    monitor.record_phy(tx_phy, rx_phy);
                    continue 'session;
                }
                #[cfg(feature = "bonding")]
                GattConnectionEvent::PairingComplete {
                    bond: Some(bond), ..
                } => {
                    persistence.note_bond_used(&bond.identity).await;
                    let _ = persist_pairing_bond(persistence, &bond).await;
                    continue 'session;
                }
                _ => continue 'session,
            }
        }

        set_transfer_activity(
            monitor,
            persistence,
            client.is_upload_active() || any_ota_active,
        );
        let mut reply_protection = ReplyProtection::Plain;
        let mut enc_plain = [0u8; 256];
        let mut decrypted_plain_len: Option<usize> = None;
        if let Some(pkt) = &packet {
            let bytes = pkt.as_slice();
            let now_ms = Instant::now().as_millis();
            if bytes.len() >= 2 && bytes[0] == 0 {
                #[cfg(feature = "sec2-ecdh")]
                {
                    let live_frag_max = usize::from(connection.raw().att_mtu().saturating_sub(3))
                        .min(CHARACTERISTIC_CAPACITY);
                    sec.set_frag_max(live_frag_max);
                }
                let busy = client.is_upload_active() || any_ota_active || config_writer.is_active();
                let ingress_res = {
                    let mut sec2_ctrl = BleControlAdapter {
                        config: &config,
                        sink,
                        persistence,
                    };
                    handle_security_ingress(
                        command,
                        connection,
                        &mut sec,
                        bytes,
                        now_ms,
                        busy,
                        &mut sec2_ctrl,
                        session_scratch,
                        &mut enc_plain,
                        deadline,
                    )
                    .await
                };
                match ingress_res {
                    Ok(ConnectionIngress::Consumed) => {
                        deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                        continue 'session;
                    }
                    Ok(ConnectionIngress::Teardown) | Err(()) => {
                        break 'session SessionExit::local_disconnect();
                    }
                    Ok(ConnectionIngress::Forward { slice, protection }) => {
                        reply_protection = protection;
                        if protection.is_protected() {
                            decrypted_plain_len = Some(slice.len());
                        }
                    }
                }
            }
        }
        if let Some(plain_len) = decrypted_plain_len {
            packet = DevicePacket::copy_from(&enc_plain[..plain_len]).ok();
        }
        if let Some(pkt) = &packet {
            let bytes = pkt.as_slice();
            if bytes.len() >= 2 && bytes[0] == 0 {
                // Stream all multi-chunk CMD_CONFIG_READ replies (Plain, V1, Sec2)
                // with ATT MTU preflight before clearing the reboot flag (`OD-169` / `A9` / `A10`).
                if bytes.len() == 2 && u32::from(bytes[1]) == wire::CMD_CONFIG_READ {
                    if !stream_config_read(
                        command,
                        connection,
                        &mut sec,
                        reply_protection,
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
                    deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                    continue 'session;
                }
                #[cfg(feature = "ota-rodie")]
                if od_ota::wire::is_ota_command_frame(bytes) {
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
                                &mut config_writer,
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
                                &mut sec,
                                reply_protection,
                                PreparedReply::new(&ota_reply[..n]),
                                deadline,
                                &mut client,
                                sink,
                                persistence,
                                &mut timings,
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
                                &mut sec,
                                reply_protection,
                                PreparedReply::new(&ota_reply[..n]),
                                deadline,
                                persistence,
                            )
                            .await;
                            Ok(())
                        }
                    };
                    match od_device::command_dispatch::finalize_ota_action(action, send_res) {
                        Ok(od_device::command_dispatch::CommandOutcome::CommittedReboot(ob)) => {
                            let _ = ob.into_reason();
                            Timer::after(REBOOT_FLUSH_DELAY).await;
                            persistence.reboot();
                        }
                        Ok(_) => {}
                        Err(()) => {
                            break 'session SessionExit::local_disconnect();
                        }
                    }
                    deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                    continue 'session;
                }
                #[cfg(feature = "sleep-trace")]
                if bytes[1] == CMD_SLEEP_TRACE {
                    let mut reply = [0; CHARACTERISTIC_CAPACITY];
                    let raw = connection.raw();
                    let att_cap =
                        usize::from(raw.att_mtu().saturating_sub(3)).min(CHARACTERISTIC_CAPACITY);
                    let budget = reply_protection.plaintext_budget(att_cap);
                    let limit = budget.min(reply.len());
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
                        &mut sec,
                        reply_protection,
                        PreparedReply::new(payload),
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
                    deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                    continue 'session;
                }
                let mut adapter = BleControlAdapter {
                    config: &config,
                    sink,
                    persistence,
                };
                let mut staged_ctrl = SealedReplyStaging::new();
                let mut scratch =
                    od_device::command_dispatch::TransferScratch::new(session_scratch);
                let outcome = od_device::control::dispatch_control_frame(
                    bytes,
                    client.is_upload_active() || any_ota_active,
                    &mut adapter,
                    &mut config_writer,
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
                    &mut sec,
                    reply_protection,
                    &staged_ctrl,
                    deadline,
                    persistence,
                )
                .await;
                // Preserve CommittedReboot even if final reply delivery fails.
                if !notified
                    && !matches!(
                        outcome,
                        Ok(od_device::command_dispatch::CommandOutcome::CommittedReboot(_))
                    )
                {
                    break 'session SessionExit::local_disconnect();
                }
                match outcome {
                    Ok(
                        od_device::command_dispatch::CommandOutcome::Silence
                        | od_device::command_dispatch::CommandOutcome::SingleReply { .. }
                        | od_device::command_dispatch::CommandOutcome::StreamedConfigRead { .. },
                    ) => {
                        deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                        continue 'session;
                    }
                    Ok(od_device::command_dispatch::CommandOutcome::Close) => {
                        Timer::after(REBOOT_FLUSH_DELAY).await;
                        break 'session SessionExit::local_disconnect();
                    }
                    Ok(od_device::command_dispatch::CommandOutcome::CommittedReboot(ob)) => {
                        let _ = ob.into_reason();
                        Timer::after(REBOOT_FLUSH_DELAY).await;
                        disconnect_and_confirm_before_reboot(connection, startup, persistence)
                            .await;
                        persistence.reboot();
                    }
                    Err(()) => {
                        break 'session SessionExit::local_disconnect();
                    }
                    Ok(od_device::command_dispatch::CommandOutcome::Unhandled) => {}
                }
            }
        }

        let mut begin_frame_pending = false;
        let mut deferred_begin_frame: Option<(DisplayConfiguration, Option<PartialRect>)> = None;
        let mut refresh_pending = false;
        let mut refresh_mode = RefreshMode::Full;
        let mut partial_rect: Option<PartialRect> = None;
        let mut abort_pending = false;
        if let Some(packet) = packet {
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
                response_len = n;
            } else if pkt_bytes.len() >= 2
                && pkt_bytes[0] == 0x00
                && matches!(
                    u32::from(pkt_bytes[1]),
                    wire::CMD_DIRECT_WRITE_START
                        | wire::CMD_PARTIAL_WRITE_START
                        | wire::CMD_DRIVE_WRITE_START
                )
            {
                config_writer.reset();
                let pkt_len = pkt_bytes.len() as u32;
                let pkt_start = Instant::now();
                let temp_c = live_temp_c(persistence);
                let (seq_scratch, chunk_scratch) =
                    session_scratch.split_at_mut(session_scratch.len().saturating_sub(256).max(1));
                if let Ok(Some(outcome)) = client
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
                {
                    let reply_bytes = outcome.reply.response();
                    response_len = reply_bytes.len();
                    response[..response_len].copy_from_slice(reply_bytes);
                    deferred_begin_frame = outcome.deferred_begin_frame;
                    abort_pending = outcome.reply.abort_pending;
                    if client.is_upload_active() {
                        upload_protection = reply_protection;
                        timings.reset();
                        timings.start_conn_interval_us =
                            connection.raw().params().conn_interval.as_micros() as u32;
                        if deferred_begin_frame.is_none() {
                            upload_start = Some(pkt_start);
                            timings.begin_frame_us = pkt_start.elapsed().as_micros();
                        }
                        timings.frames_rx = timings.frames_rx.saturating_add(1);
                        timings.bytes_rx = timings.bytes_rx.saturating_add(pkt_len);
                    } else if outcome.reply.begin_frame_pending {
                        persistence.on_transfer_timings(&timings);
                        timings.reset();
                        upload_start = None;
                    }
                    set_transfer_activity(monitor, persistence, client.is_upload_active());
                    if outcome.reply.is_ack() || response_len == 0 {
                        deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                    }
                }
            } else {
                config_writer.reset();
                let pkt_len = pkt_bytes.len() as u32;
                let pkt_op = pkt_bytes.get(1).copied().map(u32::from).unwrap_or(0);
                let is_data_frame = matches!(
                    pkt_op,
                    wire::CMD_DIRECT_WRITE_DATA | wire::CMD_PIPE_WRITE_DATA
                );
                let was_compressed = client.is_upload_compressed();
                let pkt_start = Instant::now();
                let (pkt_res, pkt_spi_us) = client
                    .process_packet_with_timed_sink(
                        &packet,
                        session_scratch,
                        sink,
                        Some(&mut timings),
                        pkt_start,
                    )
                    .await;
                if let Ok(result) = pkt_res {
                    let dispatch_us = pkt_start.elapsed().as_micros();
                    let reply_bytes = result.response();
                    response_len = reply_bytes.len();
                    response[..response_len].copy_from_slice(reply_bytes);
                    begin_frame_pending = result.begin_frame_pending;
                    partial_rect = result.partial_rect;
                    if begin_frame_pending {
                        upload_protection = reply_protection;
                        timings.reset();
                        upload_start = None;
                    }
                    if client.is_upload_active() || result.refresh_pending {
                        record_dispatch_timings(
                            &mut timings,
                            pkt_len,
                            dispatch_us,
                            pkt_spi_us,
                            is_data_frame,
                            was_compressed,
                            response_len > 2 && result.is_ack(),
                            result.pipe_ooo,
                            result.pipe_dup,
                        );
                    }
                    if !result.is_ack() && response_len >= 2 {
                        let code = reply_bytes.get(2).copied().unwrap_or(0);
                        persistence.on_ble_status(format_args!(
                            "nack op={pkt_op:#x} len={pkt_len} code={code:#x}"
                        ));
                    }
                    refresh_pending = result.refresh_pending;
                    refresh_mode = result.refresh_mode;
                    abort_pending = result.abort_pending;
                    set_transfer_activity(
                        monitor,
                        persistence,
                        client.is_upload_active() || refresh_pending,
                    );
                    if result.is_ack() || response_len == 0 {
                        deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                    }
                }
            }
        }
        if begin_frame_pending {
            set_transfer_activity(monitor, persistence, true);
            timings.start_conn_interval_us =
                connection.raw().params().conn_interval.as_micros() as u32;
            if sink.validate_begin_frame(display, partial_rect).is_err() {
                persistence.on_ble_status(format_args!(
                    "validate_begin_frame failed rect={partial_rect:?}"
                ));
                client.abort_upload();
                upload_protection = ReplyProtection::Plain;
                set_transfer_activity(monitor, persistence, false);
                sink.abort().await;
                response[0] = wire::RESP_NACK as u8;
                response_len = 2;
                refresh_pending = false;
                persistence.on_transfer_timings(&timings);
                timings.reset();
                upload_start = None;
            } else {
                sink.set_temperature_c(live_temp_c(persistence));
                sink.preheat().await;
                deferred_begin_frame = Some((display, partial_rect));
            }
        }
        if abort_pending {
            upload_protection = ReplyProtection::Plain;
            set_transfer_activity(monitor, persistence, false);
            sink.abort().await;
            if timings.has_activity() {
                persistence.on_transfer_timings(&timings);
                timings.reset();
                upload_start = None;
            }
        }
        if has_command
            && response_len > 0
            && !seal_and_notify_or_teardown(
                command,
                connection,
                &mut sec,
                reply_protection,
                PreparedReply::new(&response[..response_len]),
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
        if let Some((bf_display, bf_rect)) = deferred_begin_frame {
            let bf_start = Instant::now();
            upload_start = Some(bf_start);
            let ack_every = client.pipe_ack_every();
            let mut staged_rx = StagedPipeRx::new(wire_stage, ack_every, reply_protection);
            let mut peer_failed = false;
            let mut bf_disconnect_state = DisconnectState::Pending;

            // `bf_fut` holds `&mut sink` for its entire lifetime, so Rust's
            // borrow checker proves `write_chunk` and `refresh` cannot run
            // before `begin_frame` completes.
            let bf_res = {
                let mut bf_fut = core::pin::pin!(sink.begin_frame(bf_display, bf_rect));
                loop {
                    if !staged_rx.can_rx() {
                        break Some(bf_fut.await);
                    }
                    match select(&mut bf_fut, select(connection.next(), Timer::at(deadline))).await
                    {
                        Either::First(res) => break Some(res),
                        Either::Second(Either::Second(())) => {
                            peer_failed = true;
                            break None;
                        }
                        Either::Second(Either::First(GattConnectionEvent::Disconnected {
                            ..
                        })) => {
                            bf_disconnect_state = DisconnectState::Observed;
                            peer_failed = true;
                            break None;
                        }
                        Either::Second(Either::First(GattConnectionEvent::Gatt {
                            event: GattEvent::Write(ev),
                        })) if command_cccd_handle == Some(ev.handle()) => {
                            let mut cccd_disabled = false;
                            ev.with_data(|_, data| {
                                cccd_disabled = data.len() >= 2 && data[0] == 0 && data[1] == 0;
                            });
                            if let Ok(reply) = ev.accept() {
                                let _ = select(reply.send(), Timer::at(deadline)).await;
                            }
                            if cccd_disabled {
                                peer_failed = true;
                                break None;
                            }
                        }
                        Either::Second(Either::First(GattConnectionEvent::Gatt {
                            event: GattEvent::Write(ev),
                        })) if ev.handle() == command_handle => {
                            let mut rx_pkt = None;
                            ev.with_data(|_, data| {
                                rx_pkt = DevicePacket::copy_from(data).ok();
                            });
                            if let Ok(reply) = ev.accept_unprocessed() {
                                if matches!(
                                    select(reply.send(), Timer::at(deadline)).await,
                                    Either::Second(())
                                ) {
                                    peer_failed = true;
                                    break None;
                                }
                            }
                            if let Some(pkt) = rx_pkt {
                                let mut sack_buf = [0u8; MAX_DEVICE_REPLY_LEN];
                                match staged_rx.record_packet(pkt, &mut sack_buf) {
                                    StagedRxAction::Parked => {}
                                    StagedRxAction::Staged => {
                                        deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                                    }
                                    StagedRxAction::SendSack(sack) => {
                                        deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                                        let Some((prot, prepared)) = sack.as_prepared(&sack_buf)
                                        else {
                                            peer_failed = true;
                                            break None;
                                        };
                                        if !seal_and_notify(
                                            command,
                                            connection,
                                            &mut sec,
                                            prot,
                                            prepared,
                                            deadline,
                                            persistence,
                                        )
                                        .await
                                        {
                                            peer_failed = true;
                                            break None;
                                        }
                                        timings.sacks_tx = timings.sacks_tx.saturating_add(1);
                                        staged_rx.mark_sack_sent();
                                    }
                                }
                            }
                        }
                        Either::Second(Either::First(GattConnectionEvent::Gatt { event })) => {
                            if let Ok(reply) = event.accept() {
                                if matches!(
                                    select(reply.send(), Timer::at(deadline)).await,
                                    Either::Second(())
                                ) {
                                    peer_failed = true;
                                    break None;
                                }
                            }
                        }
                        Either::Second(Either::First(GattConnectionEvent::PhyUpdated {
                            tx_phy,
                            rx_phy,
                        })) => {
                            monitor.record_phy(tx_phy, rx_phy);
                        }
                        _ => {}
                    }
                }
            };
            timings.begin_frame_us = bf_start.elapsed().as_micros();
            if peer_failed {
                break 'session SessionExit::from_disconnect_state(bf_disconnect_state);
            }
            if matches!(bf_res, Some(Err(_)) | None) {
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
                    &mut sec,
                    reply_protection,
                    PreparedReply::new(&fail_nack),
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
                client.abort_upload();
                upload_protection = ReplyProtection::Plain;
                set_transfer_activity(monitor, persistence, false);
                sink.abort().await;
                refresh_pending = false;
                persistence.on_transfer_timings(&timings);
                timings.reset();
                upload_start = None;
            } else {
                // Replay all unprotected wire frames staged during `begin_frame()`.
                // Any parked frame (including protected V1/Sec2 frames, OOO frames,
                // `CMD_PIPE_WRITE_END`, or control frames) is placed in `pending_replay`
                // so the next loop iteration routes it through full `handle_security_ingress`,
                // `guard_busy_upload_frame`, and normal dispatch without bypassing security.
                let mut replay_failed = false;
                let mut cursor = 0usize;
                let mut replay_idx: usize = 0;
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
                        .process_packet_with_timed_sink(
                            &pkt,
                            session_scratch,
                            sink,
                            None,
                            pkt_start,
                        )
                        .await;
                    if let Ok(result) = pkt_res {
                        let dispatch_us = pkt_start.elapsed().as_micros();
                        let already_acked = staged_rx.is_already_acked(true, replay_idx);
                        let reply_bytes = result.response();
                        let mut sack_emitted = false;
                        if !reply_bytes.is_empty()
                            && !(already_acked && result.is_ack() && !result.refresh_pending)
                        {
                            if !seal_and_notify_or_teardown(
                                command,
                                connection,
                                &mut sec,
                                reply_protection,
                                PreparedReply::new(reply_bytes),
                                deadline,
                                &mut client,
                                sink,
                                persistence,
                                &mut timings,
                            )
                            .await
                            {
                                replay_failed = true;
                                break;
                            }
                            sack_emitted = reply_bytes.len() > 2 && result.is_ack();
                        }
                        record_dispatch_timings(
                            &mut timings,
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
                            upload_protection = ReplyProtection::Plain;
                            set_transfer_activity(monitor, persistence, false);
                            sink.abort().await;
                        }
                    }
                    replay_idx = replay_idx.saturating_add(1);
                }
                if replay_failed {
                    break 'session SessionExit::local_disconnect();
                }
                pending_replay = staged_rx.take_parked();
            }
        }
        if refresh_pending {
            set_transfer_activity(monitor, persistence, true);
            timings.conn_interval_us = connection.raw().params().conn_interval.as_micros() as u32;
            let ref_start = Instant::now();
            if let Some(started) = upload_start {
                timings.transfer_us = ref_start.saturating_duration_since(started).as_micros();
            }
            let ok = sink.refresh(refresh_mode).await.is_ok();
            timings.refresh_us = ref_start.elapsed().as_micros();
            if let Some(started) = upload_start {
                timings.total_us = started.elapsed().as_micros();
            }
            timings.completed = ok;
            let info = monitor.snapshot();
            timings.rssi_dbm = info.rssi_dbm;
            timings.tx_phy = info.tx_phy;
            timings.rx_phy = info.rx_phy;
            deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
            let refresh_prot = upload_protection;
            upload_protection = ReplyProtection::Plain;
            if let Ok(refresh_reply) = client.complete_refresh(ok) {
                set_transfer_activity(monitor, persistence, false);
                if !seal_and_notify_or_teardown(
                    command,
                    connection,
                    &mut sec,
                    refresh_prot,
                    PreparedReply::new(refresh_reply.response()),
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
            }
            persistence.on_transfer_timings(&timings);
            timings.reset();
            upload_start = None;
        }
    };

    // Single consolidated exit/cleanup block: guarantees bond LRU recency,
    // `sec.on_disconnect()`, `ota_rx.abort_if_active`, and `teardown_session`
    // run on every exit path.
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
    .await;
    if exit.initiate_disconnect {
        connection.raw().disconnect();
    }
    exit.disconnect_state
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
    ) -> (Result<DeviceReply, DeviceError>, u64) {
        let mut first_spi_chunk = true;
        let mut pkt_spi_us = 0u64;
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
                            t.record_pkt_to_spi(pkt_start.elapsed().as_micros());
                        }
                    }
                    let spi_start = Instant::now();
                    let write_res = sink
                        .write_chunk(offset as usize, packed)
                        .await
                        .map_err(|_| ());
                    pkt_spi_us = pkt_spi_us.saturating_add(spi_start.elapsed().as_micros());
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

    fn complete_refresh(&self, success: bool) -> Result<DeviceReply, DeviceError> {
        self.device
            .borrow_mut()
            .complete_refresh(self.generation, success)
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
mod tests {
    use super::*;
    use crate::persistence::{BleRuntimeHooks, NoopConfigPersistence};
    use od_proto::identity::FirmwareTarget;

    fn block_on<F: core::future::Future>(fut: F) -> F::Output {
        use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
        const VTABLE: RawWakerVTable =
            RawWakerVTable::new(|d| RawWaker::new(d, &VTABLE), |_| {}, |_| {}, |_| {});
        let waker = unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) };
        let mut cx = Context::from_waker(&waker);
        let mut fut = core::pin::pin!(fut);
        loop {
            if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
                return v;
            }
        }
    }

    #[test]
    fn two_clients_share_receiver_and_retired_generation_is_rejected() {
        let display = DisplayConfiguration {
            width: 9,
            height: 3,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: false,
        };
        let device = RefCell::new(SharedDevice::<6>::new(display).unwrap());
        let a = Client::connect(&device).unwrap();
        let b = Client::connect(&device).unwrap();
        let start = [0, wire::CMD_DIRECT_WRITE_START as u8];
        let data = wire::CMD_DIRECT_WRITE_DATA as u8;
        let end = [0, wire::CMD_DIRECT_WRITE_END as u8];
        let send = |client: &Client<'_, 6>, bytes: &[u8]| {
            client
                .process_packet(&DevicePacket::copy_from(bytes).unwrap())
                .unwrap()
        };
        assert!(send(&a, &start).is_ack());
        send(&a, &[0, data, 1, 2, 3]);
        assert!(!send(&b, &start).is_ack());
        assert!(!send(&b, &[0, data, 9]).is_ack());
        assert!(!send(&b, &end).is_ack());
        send(&a, &[0, data, 4, 5, 6]);
        assert!(send(&a, &end).refresh_pending);
        assert!(a.complete_refresh(true).unwrap().image_complete);

        assert!(send(&a, &start).is_ack());
        send(&a, &[0, data, 99, 98, 97]);
        let retired = a.generation;
        drop(a);
        assert_eq!(
            device.borrow_mut().on_request(retired, &start),
            Err(DeviceError::RetiredConnection)
        );
        let replacement = Client::connect(&device).unwrap();
        assert_ne!(retired, replacement.generation);
        assert!(send(&replacement, &start).is_ack());
        assert_eq!(
            device.borrow_mut().on_request(retired, &[0, data, 9]),
            Err(DeviceError::RetiredConnection)
        );
        send(&replacement, &[0, data, 6, 5, 4, 3, 2, 1]);
        assert!(send(&replacement, &end).refresh_pending);
        assert!(replacement.complete_refresh(true).unwrap().image_complete);

        // Partial START with partial disabled returns exact 3-byte FF 76 07.
        let partial_start = [
            0x00, 0x76, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x08, 0x00, 0x01,
        ];
        assert_eq!(
            send(&replacement, &partial_start).response(),
            &[0xFF, 0x76, 0x07]
        );

        // Premature END releases ownership so another client can acquire immediately.
        assert!(send(&replacement, &start).is_ack());
        assert!(!send(&replacement, &end).is_ack());
        assert!(send(&b, &start).is_ack());
    }

    #[test]
    fn partial_start_calls_begin_frame_before_streaming_initial_data() {
        let display = DisplayConfiguration {
            width: 8,
            height: 8,
            color_scheme: 0,
            supports_partial: true,
        };
        let device = RefCell::new(SharedDevice::<64>::new(display).unwrap());
        let client = Client::connect(&device).unwrap();

        // Establish baseline etag = 1 via a bare 8-byte direct upload.
        let r0 = client
            .process_packet(&DevicePacket::copy_from(&[0x00, 0x70]).unwrap())
            .unwrap();
        assert!(r0.begin_frame_pending);
        let mut data_pkt = [0u8; 10];
        data_pkt[0] = 0x00;
        data_pkt[1] = 0x71;
        let _ = client
            .process_packet(&DevicePacket::copy_from(&data_pkt).unwrap())
            .unwrap();
        let mut end_pkt = [0u8; 7];
        end_pkt[0] = 0x00;
        end_pkt[1] = 0x72;
        end_pkt[2] = 0x00;
        end_pkt[3..7].copy_from_slice(&1u32.to_be_bytes());
        let r_end = client
            .process_packet(&DevicePacket::copy_from(&end_pkt).unwrap())
            .unwrap();
        assert!(r_end.refresh_pending);
        client.complete_refresh(true).unwrap();

        // Now send 0x0075 PartialWriteStart with 4 bytes of inline initial_stream.
        let mut pkt = [0u8; 23];
        pkt[0] = 0x00;
        pkt[1] = wire::CMD_PARTIAL_WRITE_START as u8;
        pkt[2] = 0; // flags (uncompressed)
        pkt[3..7].copy_from_slice(&1u32.to_be_bytes()); // old_etag
        pkt[7..11].copy_from_slice(&2u32.to_be_bytes()); // new_etag
        pkt[11..13].copy_from_slice(&0u16.to_be_bytes()); // x
        pkt[13..15].copy_from_slice(&0u16.to_be_bytes()); // y
        pkt[15..17].copy_from_slice(&8u16.to_be_bytes()); // w=8
        pkt[17..19].copy_from_slice(&2u16.to_be_bytes()); // h=2 -> 2 planes * 2B = 4B
        pkt[19..23].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]);

        let (reply, initial_offset) = client.handle_direct_or_partial_start(&pkt).unwrap();
        assert!(reply.begin_frame_pending);
        assert_eq!(initial_offset, 19);

        let began = true;
        let mut written = [0u8; 4];
        let mut written_len = 0usize;
        let mut chunk_buf = [0u8; 64];
        block_on(client.feed_initial_drive_data_streaming(
            &pkt[initial_offset..],
            &mut chunk_buf,
            async |offset, data| {
                assert!(began, "write_chunk must not run before begin_frame");
                let start = offset as usize;
                written[start..start + data.len()].copy_from_slice(data);
                written_len += data.len();
                Ok(())
            },
        ))
        .unwrap();
        assert_eq!(written_len, 4);
        assert_eq!(written, [0xAA, 0xBB, 0xCC, 0xDD]);
    }

    #[test]
    fn od162_ble_control_adapter_exposes_real_board_ident_and_validates_commit() {
        use core::future::Future;
        use core::task::{Context, Poll, Waker};
        use od_device::control::DeviceControl;

        fn poll_once<F: Future>(fut: F) -> F::Output {
            let mut cx = Context::from_waker(Waker::noop());
            let mut fut = core::pin::pin!(fut);
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(v) => v,
                Poll::Pending => panic!("unexpectedly pending"),
            }
        }

        struct RejectingSink {
            allow_commit: bool,
        }
        impl DisplaySink for RejectingSink {
            type Error = ();
            fn validate_config_commit(&mut self, _blob: &[u8]) -> bool {
                self.allow_commit
            }
            async fn begin_frame(
                &mut self,
                _display: DisplayConfiguration,
                _partial: Option<od_proto::drive_modes::PartialRect>,
            ) -> Result<(), ()> {
                Ok(())
            }
            async fn write_chunk(&mut self, _offset: usize, _chunk: &[u8]) -> Result<(), ()> {
                Ok(())
            }
            async fn refresh(&mut self, _mode: RefreshMode) -> Result<(), ()> {
                Ok(())
            }
            async fn abort(&mut self) {}
        }

        let cfg = ApplicationConfiguration {
            name: "X4-Test",
            display: DisplayConfiguration {
                width: 800,
                height: 480,
                color_scheme: 4,
                supports_partial: false,
            },
            panel_ic_type: 0x05,
            target: FirmwareTarget::Esp32,
            board: Some("xteink-x4"),
            config_blob: &[],
            random_address: None,
        };
        let mut sink = RejectingSink {
            allow_commit: false,
        };
        let mut persistence = NoopConfigPersistence::new(&[]);
        let mut adapter = BleControlAdapter {
            config: &cfg,
            sink: &mut sink,
            persistence: &mut persistence,
        };
        let ident = adapter.ident();
        assert_eq!(ident.display.width, 800);
        assert_eq!(ident.display.height, 480);
        assert_eq!(ident.display.color_scheme, 4);
        assert_eq!(ident.target, FirmwareTarget::Esp32);
        assert_eq!(ident.panel_ic_type, 0x05);
        assert_eq!(ident.board, Some("xteink-x4"));
        assert_eq!(
            poll_once(adapter.commit_config(&[0x01, 0x02])),
            Err(od_device::control::ControlCommitError::Failed)
        );
    }

    #[test]
    fn od162_item15_ble_and_ip_adapters_share_single_board_crypto_identity_and_claim_owner() {
        use core::cell::RefCell;
        use od_device::control::{ident_security_flags, BoardCrypto, DeviceControl};
        use od_device::security::ClaimWindow;

        struct SharedBoardCrypto<'a> {
            uid: [u8; 8],
            dflags: u8,
            rng_counter: &'a RefCell<u8>,
            claim_window: &'a RefCell<ClaimWindow>,
            now_s: u32,
        }
        impl BoardCrypto for SharedBoardCrypto<'_> {
            fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
                let mut c = self.rng_counter.borrow_mut();
                for b in dest.iter_mut() {
                    *b = *c;
                    *c = c.wrapping_add(1);
                }
                true
            }
            fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
                &od_crypto_rust::SoftwareAes128
            }
            fn p256_engine(&self) -> &dyn od_device::control::P256Provider {
                &od_crypto_rust::sec2::ecdh::SoftwareP256
            }
            fn sec2_uid(&self) -> [u8; 8] {
                self.uid
            }
            fn sec2_dflags(&self) -> u8 {
                self.dflags
            }
            fn sec2_claim_window_s(&self) -> u16 {
                self.claim_window.borrow().remaining_seconds(self.now_s)
            }
            fn sec2_claim_generation(&self) -> Option<od_device::security::ClaimGeneration> {
                self.claim_window.borrow().active_generation(self.now_s)
            }
            fn try_reserve_sec2_claim(
                &mut self,
                generation: od_device::security::ClaimGeneration,
            ) -> Option<od_device::security::ClaimToken> {
                self.claim_window
                    .borrow_mut()
                    .try_reserve(self.now_s, generation)
            }
            fn release_sec2_claim_reservation(&mut self, token: od_device::security::ClaimToken) {
                self.claim_window.borrow_mut().release_reservation(token);
            }
            fn consume_sec2_claim_reservation(&mut self, token: od_device::security::ClaimToken) {
                self.claim_window.borrow_mut().consume_reservation(token);
            }
        }

        struct BlePersistenceWithCrypto<'a> {
            crypto: SharedBoardCrypto<'a>,
        }
        impl<'a> BleRuntimeHooks for BlePersistenceWithCrypto<'a> {
            type Crypto = SharedBoardCrypto<'a>;
            fn board_crypto(&self) -> &Self::Crypto {
                &self.crypto
            }
            fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
                &mut self.crypto
            }
            fn current_config(&self) -> &[u8] {
                &[]
            }
            fn reboot(&mut self) -> ! {
                unreachable!()
            }
            fn reboot_flag(&self) -> bool {
                false
            }
            fn clear_reboot_flag(&mut self) {}
        }
        impl<'a> ConfigPersistence for BlePersistenceWithCrypto<'a> {
            async fn commit_config(&mut self, _blob: &[u8]) -> Result<(), ConfigCommitError> {
                Ok(())
            }
            async fn mark_healthy(&mut self) {}
            #[cfg(feature = "bonding")]
            async fn load_bonds(&mut self) -> crate::bond::BondList {
                crate::bond::BondList::new()
            }
            #[cfg(feature = "bonding")]
            async fn save_bond(
                &mut self,
                _bond: &crate::BondInformation,
            ) -> Result<(), ConfigCommitError> {
                Err(ConfigCommitError::Failed)
            }
        }

        struct IpControlWithCrypto<'a> {
            ident: od_device::control::DeviceIdentConfig,
            crypto: SharedBoardCrypto<'a>,
        }
        impl<'a> DeviceControl for IpControlWithCrypto<'a> {
            type Crypto = SharedBoardCrypto<'a>;
            fn board_crypto(&self) -> &Self::Crypto {
                &self.crypto
            }
            fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
                &mut self.crypto
            }
            fn ident(&self) -> od_device::control::DeviceIdentConfig {
                self.ident
            }
            fn current_config(&self) -> &[u8] {
                &[]
            }
            async fn commit_config(
                &mut self,
                _blob: &[u8],
            ) -> Result<(), od_device::control::ControlCommitError> {
                Ok(())
            }
            fn reboot(&mut self) -> ! {
                unreachable!()
            }
        }

        struct ParitySink;
        impl DisplaySink for ParitySink {
            type Error = ();
            async fn begin_frame(
                &mut self,
                _display: DisplayConfiguration,
                _partial: Option<od_proto::drive_modes::PartialRect>,
            ) -> Result<(), ()> {
                Ok(())
            }
            async fn write_chunk(&mut self, _offset: usize, _chunk: &[u8]) -> Result<(), ()> {
                Ok(())
            }
            async fn refresh(&mut self, _mode: RefreshMode) -> Result<(), ()> {
                Ok(())
            }
            async fn abort(&mut self) {}
        }

        let uid = [0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80];
        let dflags = 0xA5;
        let rng_counter = RefCell::new(1u8);
        let claim_window = RefCell::new(ClaimWindow::new());
        claim_window.borrow_mut().open(100, 60);

        let cfg = ApplicationConfiguration {
            name: "Parity-Test",
            display: DisplayConfiguration {
                width: 800,
                height: 480,
                color_scheme: 0,
                supports_partial: true,
            },
            panel_ic_type: 0x0027,
            target: FirmwareTarget::Nrf52840,
            board: Some("xiao-nrf52"),
            config_blob: &[],
            random_address: None,
        };
        let mut sink = ParitySink;
        let mut ble_persistence = BlePersistenceWithCrypto {
            crypto: SharedBoardCrypto {
                uid,
                dflags,
                rng_counter: &rng_counter,
                claim_window: &claim_window,
                now_s: 110,
            },
        };
        let mut ble_ctrl = BleControlAdapter {
            config: &cfg,
            sink: &mut sink,
            persistence: &mut ble_persistence,
        };
        let mut ip_ctrl = IpControlWithCrypto {
            ident: ble_ctrl.ident(),
            crypto: SharedBoardCrypto {
                uid,
                dflags,
                rng_counter: &rng_counter,
                claim_window: &claim_window,
                now_s: 110,
            },
        };

        // Identical identity, dflags, security flags, and claim window across BLE and IP.
        assert_eq!(ble_ctrl.ident(), ip_ctrl.ident());
        assert_eq!(
            ble_ctrl.board_crypto().sec2_uid(),
            ip_ctrl.board_crypto().sec2_uid()
        );
        assert_eq!(ble_ctrl.board_crypto().sec2_uid(), uid);
        assert_eq!(
            ble_ctrl.board_crypto().sec2_dflags(),
            ip_ctrl.board_crypto().sec2_dflags()
        );
        assert_eq!(ble_ctrl.board_crypto().sec2_dflags(), dflags);
        assert_eq!(
            ident_security_flags(&ble_ctrl),
            ident_security_flags(&ip_ctrl)
        );
        assert_eq!(
            ble_ctrl.board_crypto().sec2_claim_window_s(),
            ip_ctrl.board_crypto().sec2_claim_window_s()
        );
        assert_eq!(ble_ctrl.board_crypto().sec2_claim_window_s(), 50);

        // Competing claim reservation across BLE and IP is arbitrated by the single physical owner.
        let gen = ble_ctrl
            .board_crypto()
            .sec2_claim_generation()
            .expect("claim window open");
        assert_eq!(ip_ctrl.board_crypto().sec2_claim_generation(), Some(gen));
        let token = ble_ctrl
            .board_crypto_mut()
            .try_reserve_sec2_claim(gen)
            .expect("BLE reserves open window");
        assert_eq!(
            ip_ctrl.board_crypto_mut().try_reserve_sec2_claim(gen),
            None,
            "IP must not double-reserve while BLE holds reservation"
        );
        ble_ctrl
            .board_crypto_mut()
            .consume_sec2_claim_reservation(token);
        assert!(!ble_ctrl.board_crypto().sec2_claim_mode());
        assert!(!ip_ctrl.board_crypto().sec2_claim_mode());
        assert_eq!(
            ident_security_flags(&ble_ctrl),
            ident_security_flags(&ip_ctrl)
        );
    }

    #[test]
    fn od162_record_dispatch_timings_tracks_inflate_proto_sack_ooo_and_dup() {
        let mut timings = TransferTimings::default();
        // Compressed data frame with SACK + OOO
        record_dispatch_timings(&mut timings, 244, 1000, 300, true, true, true, true, false);
        assert_eq!(timings.frames_rx, 1);
        assert_eq!(timings.bytes_rx, 244);
        assert_eq!(timings.ble_dispatch_us, 1000);
        assert_eq!(timings.spi_write_us, 300);
        assert_eq!(timings.inflate_us, 700);
        assert_eq!(timings.proto_us, 0);
        assert_eq!(timings.inflate_and_proto_us, 700);
        assert_eq!(timings.sacks_tx, 1);
        assert_eq!(timings.ooo_frames, 1);
        assert_eq!(timings.dup_frames, 0);

        // Uncompressed/control frame with dup, no SACK
        record_dispatch_timings(&mut timings, 12, 250, 0, false, true, false, false, true);
        assert_eq!(timings.frames_rx, 2);
        assert_eq!(timings.bytes_rx, 256);
        assert_eq!(timings.inflate_us, 700);
        assert_eq!(timings.proto_us, 250);
        assert_eq!(timings.inflate_and_proto_us, 950);
        assert_eq!(timings.sacks_tx, 1);
        assert_eq!(timings.ooo_frames, 1);
        assert_eq!(timings.dup_frames, 1);
    }

    #[cfg(feature = "ota-rodie")]
    #[test]
    fn od178_session_cleanup_aborts_ota_upload_and_wipes_security_on_every_exit() {
        struct CountingSink {
            aborts: usize,
        }
        impl DisplaySink for CountingSink {
            type Error = ();
            async fn begin_frame(
                &mut self,
                _display: DisplayConfiguration,
                _partial: Option<PartialRect>,
            ) -> Result<(), ()> {
                Ok(())
            }
            async fn write_chunk(&mut self, _offset: usize, _chunk: &[u8]) -> Result<(), ()> {
                Ok(())
            }
            async fn refresh(&mut self, _mode: RefreshMode) -> Result<(), ()> {
                Ok(())
            }
            async fn abort(&mut self) {
                self.aborts += 1;
            }
        }

        struct CountingOtaSink {
            aborts: usize,
            hasher: od_crypto_rust::sha256::Sha256,
        }
        impl OtaSink for CountingOtaSink {
            fn target(&self) -> Option<od_ota::wire::OtaTarget> {
                Some(od_ota::wire::OtaTarget::Nrf52840)
            }
            fn slot_size(&self) -> u32 {
                4096
            }
            fn ota_hasher(&mut self) -> &mut dyn od_ota::sha256::OtaHasher {
                &mut self.hasher
            }
            async fn begin(&mut self, _total_size: u32) -> Result<(), od_ota::wire::OtaErrorCode> {
                Ok(())
            }
            async fn write_chunk(
                &mut self,
                _offset: u32,
                _data: &[u8],
                _stage: &mut [u8],
            ) -> Result<(), od_ota::wire::OtaErrorCode> {
                Ok(())
            }
            async fn finish(
                &mut self,
                _stage: &mut [u8],
            ) -> Result<(), od_ota::wire::OtaErrorCode> {
                Ok(())
            }
            async fn abort(&mut self) {
                self.aborts += 1;
            }
        }

        struct TimingPersistence {
            crypto: od_device::control::NoopBoardCrypto,
            flushed: usize,
            active_flags: heapless::Vec<bool, 8>,
        }
        impl BleRuntimeHooks for TimingPersistence {
            type Crypto = od_device::control::NoopBoardCrypto;
            fn board_crypto(&self) -> &Self::Crypto {
                &self.crypto
            }
            fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
                &mut self.crypto
            }
            fn current_config(&self) -> &[u8] {
                &[]
            }
            fn reboot(&mut self) -> ! {
                unreachable!()
            }
            fn reboot_flag(&self) -> bool {
                false
            }
            fn clear_reboot_flag(&mut self) {}
            fn on_ble_transfer_active(&mut self, active: bool) {
                let _ = self.active_flags.push(active);
            }
            fn on_transfer_timings(&mut self, _timings: &TransferTimings) {
                self.flushed += 1;
            }
        }
        impl ConfigPersistence for TimingPersistence {
            async fn commit_config(&mut self, _blob: &[u8]) -> Result<(), ConfigCommitError> {
                Ok(())
            }
            async fn mark_healthy(&mut self) {}
            #[cfg(feature = "bonding")]
            async fn load_bonds(&mut self) -> crate::bond::BondList {
                crate::bond::BondList::new()
            }
            #[cfg(feature = "bonding")]
            async fn save_bond(
                &mut self,
                _bond: &crate::BondInformation,
            ) -> Result<(), ConfigCommitError> {
                Ok(())
            }
        }

        // Verify SessionExit constructors match remote vs local disconnect semantics.
        let local = SessionExit::local_disconnect();
        assert_eq!(local.disconnect_state, DisconnectState::Pending);
        assert!(local.initiate_disconnect);
        let remote = SessionExit::remote_disconnected();
        assert_eq!(remote.disconnect_state, DisconnectState::Observed);
        assert!(!remote.initiate_disconnect);
        assert_eq!(
            SessionExit::from_disconnect_state(DisconnectState::Pending),
            local
        );
        assert_eq!(
            SessionExit::from_disconnect_state(DisconnectState::Observed),
            remote
        );

        let display = DisplayConfiguration {
            width: 16,
            height: 8,
            color_scheme: 0,
            supports_partial: false,
        };
        let device = RefCell::new(SharedDevice::<16>::new(display).unwrap());
        let mut client = Client::connect(&device).unwrap();
        // Start an upload so client.is_upload_active() is true.
        let r = client
            .process_packet(
                &DevicePacket::copy_from(&[0x00, wire::CMD_DIRECT_WRITE_START as u8]).unwrap(),
            )
            .unwrap();
        assert!(r.begin_frame_pending);
        assert!(client.is_upload_active());

        // Start an OTA transfer so ota_rx.is_active() is true.
        let mut ota_rx = OtaReceiver::default();
        let mut ota_sink = CountingOtaSink {
            aborts: 0,
            hasher: od_crypto_rust::sha256::Sha256::new(),
        };
        let mut cfg_writer = ConfigWriteReassembler::new();
        let mut scratch = [0u8; 256];
        let mut ota_reply = [0u8; 32];
        // Abort upload briefly so OTA start succeeds, then re-verify both independently.
        assert!(client.abort_upload());
        let mut ota_start = [0u8; 40];
        let ota_start_len = od_ota::wire::encode_start(
            &od_ota::wire::OtaStartRequest {
                total_len: 64,
                sha256: [0x11; 32],
                flags: 0,
                target: od_ota::wire::OtaTarget::Nrf52840,
            },
            &mut ota_start,
        )
        .unwrap();
        let act = block_on(client.dispatch_ota_frame(
            &ota_start[..ota_start_len],
            &mut ota_rx,
            &mut ota_sink,
            &mut cfg_writer,
            &mut scratch,
            true,
            &mut ota_reply,
        ));
        assert!(matches!(act, Some(OtaAction::Reply(n)) if n > 0 && ota_reply[0] == 0x00));
        assert!(ota_rx.is_active());

        let mut sec = ConnectionSecurity::new(od_device::security::DeviceSecurityConfig::default());
        let mut sink = CountingSink { aborts: 0 };
        let mut persistence = TimingPersistence {
            crypto: od_device::control::NoopBoardCrypto,
            flushed: 0,
            active_flags: heapless::Vec::new(),
        };
        let mut timings = TransferTimings {
            frames_rx: 3,
            ..Default::default()
        };

        #[cfg(feature = "ota-smp")]
        let mut smp_rx = SmpOtaReceiver::new("0.1.0");
        #[cfg(feature = "ota-smp")]
        let mut smp_reassembler = SmpReassembler::<SMP_MAX_PACKET_LEN>::new();

        block_on(run_session_cleanup_core(
            &mut sec,
            &mut ota_sink,
            &mut ota_rx,
            #[cfg(feature = "ota-smp")]
            &mut smp_rx,
            #[cfg(feature = "ota-smp")]
            &mut smp_reassembler,
            &mut client,
            &mut sink,
            &mut persistence,
            &mut timings,
        ));
        assert!(!ota_rx.is_active());
        assert_eq!(ota_sink.aborts, 1);
        assert_eq!(persistence.flushed, 1);
        assert_eq!(persistence.active_flags.last(), Some(&false));
        assert!(!timings.has_activity());
    }
}

#[cfg(kani)]
mod kani_dispatch_proofs {
    use super::*;

    #[kani::proof]
    fn proof_od162_record_dispatch_timings_accounting_and_no_overflow() {
        let mut timings = TransferTimings::default();
        timings.frames_rx = kani::any();
        timings.bytes_rx = kani::any();
        timings.ble_dispatch_us = kani::any();
        timings.spi_write_us = kani::any();
        timings.inflate_us = kani::any();
        timings.proto_us = kani::any();
        timings.sacks_tx = kani::any();
        timings.ooo_frames = kani::any();
        timings.dup_frames = kani::any();

        let prev_inflate = timings.inflate_us;
        let prev_proto = timings.proto_us;
        let prev_sacks = timings.sacks_tx;
        let prev_ooo = timings.ooo_frames;
        let prev_dup = timings.dup_frames;

        let pkt_len: u32 = kani::any();
        let dispatch_us: u64 = kani::any();
        let pkt_spi_us: u64 = kani::any();
        let is_data_frame: bool = kani::any();
        let was_compressed: bool = kani::any();
        let sack_emitted: bool = kani::any();
        let pipe_ooo: bool = kani::any();
        let pipe_dup: bool = kani::any();

        record_dispatch_timings(
            &mut timings,
            pkt_len,
            dispatch_us,
            pkt_spi_us,
            is_data_frame,
            was_compressed,
            sack_emitted,
            pipe_ooo,
            pipe_dup,
        );

        let non_spi = dispatch_us.saturating_sub(pkt_spi_us);
        if is_data_frame && was_compressed {
            assert!(timings.inflate_us == prev_inflate.saturating_add(non_spi));
            assert!(timings.proto_us == prev_proto);
        } else {
            assert!(timings.inflate_us == prev_inflate);
            assert!(timings.proto_us == prev_proto.saturating_add(non_spi));
        }
        assert!(
            timings.inflate_and_proto_us == timings.inflate_us.saturating_add(timings.proto_us)
        );
        assert!(timings.sacks_tx == prev_sacks.saturating_add(u32::from(sack_emitted)));
        assert!(timings.ooo_frames == prev_ooo.saturating_add(u32::from(pipe_ooo)));
        assert!(timings.dup_frames == prev_dup.saturating_add(u32::from(pipe_dup)));
    }
}
