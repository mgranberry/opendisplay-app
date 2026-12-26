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
async fn finish_upload_refresh<'stack, 'server, S, P, const FRAME: usize>(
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
    set_transfer_activity(monitor, persistence, true);
    timings.conn_interval_us = connection.raw().params().conn_interval.as_micros() as u32;
    let ref_start = Instant::now();
    if let Some(started) = *upload_start {
        timings.transfer_us = ref_start.saturating_duration_since(started).as_micros();
    }
    let ok = sink.refresh(refresh_mode).await.is_ok();
    timings.refresh_us = ref_start.elapsed().as_micros();
    if let Some(started) = *upload_start {
        timings.total_us = started.elapsed().as_micros();
    }
    timings.completed = ok;
    let info = monitor.snapshot();
    timings.rssi_dbm = info.rssi_dbm;
    timings.tx_phy = info.tx_phy;
    timings.rx_phy = info.rx_phy;
    *deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
    let refresh_prot = *upload_protection;
    *upload_protection = ReplyProtection::Plain;
    if let Ok(refresh_reply) = client.complete_refresh(ok) {
        set_transfer_activity(monitor, persistence, false);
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
    persistence.on_transfer_timings(timings);
    timings.reset();
    *upload_start = None;
    true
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
        if refresh_pending
            && !finish_upload_refresh(
                command,
                connection,
                &mut sec,
                &mut upload_protection,
                refresh_mode,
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
mod tests;

#[cfg(kani)]
mod kani_dispatch_proofs;
