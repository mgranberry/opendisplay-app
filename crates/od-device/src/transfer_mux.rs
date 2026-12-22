//! Single-owner transfer multiplexer (`TransferMux`), `DeviceCore`, `SharedCommittedEtag`,
//! and generation-fenced `SharedDevice` (`OD-174`).
//!
//! [`TransferMux`] is the sole owner of `ActiveProtocol`, `DirectReceiver`, `PipeReceiver`,
//! optional `pipe-sr` reorder storage, and [`DeviceInflater`]. Active-protocol checks happen
//! structurally at the `TransferMux` boundary before any mutable decoder or receiver access,
//! eliminating scattered `was_active` early-NACK guards in callers.
//!
//! # Compile-time boundaries
//!
//! 1. **Private `TransferMux` active variant & inflater fields** — callers outside
//!    `transfer_mux.rs` cannot inspect or mutate `active`, `inflater`, `receiver`,
//!    or `pipe_receiver`, nor call `inflater.reset()` directly:
//!
//! ```compile_fail
//! use od_device::transfer_mux::TransferMux;
//!
//! fn tamper(mux: &mut TransferMux) {
//!     mux.inflater.reset();
//! }
//! ```
//!
//! Compiling twin (borrowing the shared inflater only through `SharedDevice::inflater_mut()`
//! when no display upload is active):
//!
//! ```
//! use od_device::{DisplayConfiguration, SharedDevice};
//!
//! let display = DisplayConfiguration {
//!     width: 16,
//!     height: 8,
//!     color_scheme: 0,
//!     supports_partial: false,
//! };
//! let mut dev = SharedDevice::<16>::new(display).unwrap();
//! assert!(dev.inflater_mut().is_some());
//! ```
//!
//! 2. **Single mutable borrower on `SharedDevice::inflater_mut()`** — two callers
//!    cannot hold simultaneous mutable borrows of the shared inflater:
//!
//! ```compile_fail
//! use od_device::{DisplayConfiguration, SharedDevice};
//!
//! let display = DisplayConfiguration {
//!     width: 16,
//!     height: 8,
//!     color_scheme: 0,
//!     supports_partial: false,
//! };
//! let mut dev = SharedDevice::<16>::new(display).unwrap();
//! let a = dev.inflater_mut();
//! let b = dev.inflater_mut();
//! assert!(a.is_some() && b.is_some());
//! ```
//!
//! Compiling twin (sequential borrows across idle boundaries):
//!
//! ```
//! use od_device::{DisplayConfiguration, SharedDevice};
//!
//! let display = DisplayConfiguration {
//!     width: 16,
//!     height: 8,
//!     color_scheme: 0,
//!     supports_partial: false,
//! };
//! let mut dev = SharedDevice::<16>::new(display).unwrap();
//! assert!(dev.inflater_mut().is_some());
//! assert!(dev.inflater_mut().is_some());
//! ```

use core::num::NonZeroU32;

use od_proto::direct_receiver::{
    DirectInflater, DirectReceiveError, DirectReceiveEvent, DirectReceiveOutcome,
    DirectReceivePhase, DirectReceiver, DirectReceiverConfig,
};
use od_proto::generated::wire_constants::{self as wire, CommandOpcode};
use od_proto::pipe_receiver::{
    PipeLimits, PipeReceiveError, PipeReceiveEvent, PipeReceiveOutcome, PipeReceivePhase,
    PipeReceiver, PipeReceiverConfig,
};
use od_proto::response::ResponseEncoder;

use crate::display_types::{
    DeviceError, DevicePacket, DeviceProtocol, DeviceReply, DisplayConfiguration, DisplaySink,
    RefreshMode, UploadStartOutcome, CURRENT_COMMAND_ENVELOPE_PREFIX, MAX_DEVICE_REPLY_LEN,
};
use crate::drive_admission::{self, DriveAdmissionOutcome, UNKNOWN_TEMPERATURE_C};
use crate::inflater_adapter::DeviceInflater;

/// Matches `trouble-host`'s `default-packet-pool-size-32` (`32 x 251 B` = ~8 KiB).
const BLE_PACKET_POOL_SIZE: u8 = 32;
/// Reserve 4 pool slots for TX SACK / GATT notifications and link-control PDUs.
const PIPE_TX_HEADROOM: u8 = 4;
const PIPE_MAX_WINDOW: u8 = BLE_PACKET_POOL_SIZE - PIPE_TX_HEADROOM;
const PIPE_MAX_ACK_EVERY: u8 = 8;

/// Default Pipe negotiation ceilings sized for BLE's 32-slot packet pool.
pub const PIPE_BLE_LIMITS: PipeLimits = PipeLimits {
    max_window: PIPE_MAX_WINDOW,
    max_ack_every: PIPE_MAX_ACK_EVERY,
    max_frame: wire::PIPE_MAX_FRAME as u16,
};

#[cfg(feature = "pipe-sr")]
const PIPE_SR_REORDER_LEN: usize = 8 * (od_proto::pipe::PIPE_MAX_FRAME_IP as usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveProtocol {
    Idle,
    Direct,
    Pipe,
}

/// Sole owner of active upload protocol state (`ActiveProtocol`), Direct and Pipe
/// receivers, optional `pipe-sr` reorder storage, and the shared [`DeviceInflater`].
///
/// All fields and [`Self::reset`] are private to `transfer_mux.rs` so no external
/// module can mutate `ActiveProtocol` or call `inflater.reset()` without passing
/// through `TransferMux`'s structural guards.
pub struct TransferMux {
    receiver: DirectReceiver,
    pipe_receiver: PipeReceiver,
    #[cfg(feature = "pipe-sr")]
    pipe_reorder: [u8; PIPE_SR_REORDER_LEN],
    active: ActiveProtocol,
    temperature_c: i8,
    inflater: DeviceInflater,
}

impl TransferMux {
    pub(crate) fn new(display: DisplayConfiguration, capacity: usize) -> Result<Self, DeviceError> {
        let expected = display.frame_len().ok_or(DeviceError::UnsupportedDisplay)?;
        if expected > capacity {
            return Err(DeviceError::FrameTooLarge);
        }
        let is_1bpp = display.color_scheme == wire::ColorScheme::Mono as u8;
        let expected_u32 = u32::try_from(expected).map_err(|_| DeviceError::FrameTooLarge)?;
        let receiver = DirectReceiver::new(DirectReceiverConfig {
            panel_width: display.width,
            panel_height: display.height,
            expected_frame_bytes: expected_u32,
            supports_compression: cfg!(any(feature = "bounded-inflate", feature = "zlib-rs")),
            supports_partial: display.supports_partial,
            is_1bpp,
            initial_etag: None,
        })
        .map_err(|_| DeviceError::UnsupportedDisplay)?;
        let pipe_receiver = PipeReceiver::new(PipeReceiverConfig {
            panel_width: display.width,
            panel_height: display.height,
            expected_frame_bytes: expected_u32,
            max_window: PIPE_MAX_WINDOW,
            max_ack_every: PIPE_MAX_ACK_EVERY,
            max_frame: wire::PIPE_MAX_FRAME as u16,
            supports_selective_repeat: cfg!(feature = "pipe-sr"),
            supports_compression: cfg!(any(feature = "bounded-inflate", feature = "zlib-rs")),
            supports_partial: display.supports_partial,
            is_1bpp,
            initial_etag: None,
        })
        .map_err(|_| DeviceError::UnsupportedDisplay)?;
        Ok(Self {
            receiver,
            pipe_receiver,
            #[cfg(feature = "pipe-sr")]
            pipe_reorder: [0u8; PIPE_SR_REORDER_LEN],
            active: ActiveProtocol::Idle,
            temperature_c: UNKNOWN_TEMPERATURE_C,
            inflater: DeviceInflater::new(),
        })
    }

    pub(crate) fn set_temperature_c(&mut self, temp_c: i8) {
        self.temperature_c = temp_c;
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active != ActiveProtocol::Idle
    }

    pub(crate) fn is_compressed_active(&self) -> bool {
        self.is_active() && self.inflater.is_active()
    }

    pub(crate) fn pipe_ack_every(&self) -> Option<u8> {
        if self.active == ActiveProtocol::Pipe {
            let n = self.pipe_receiver.effective_ack_every();
            (n > 0).then_some(n)
        } else {
            None
        }
    }

    pub(crate) fn has_pending_sack(&self) -> bool {
        self.active == ActiveProtocol::Pipe && self.pipe_receiver.has_pending_sack()
    }

    pub(crate) fn encode_idle_sack(&mut self, out: &mut [u8]) -> Result<usize, DeviceError> {
        if self.active != ActiveProtocol::Pipe {
            return Ok(0);
        }
        self.pipe_receiver
            .encode_idle_sack(out)
            .map_err(|err| match err {
                PipeReceiveError::BufferTooShort => DeviceError::PacketTooLarge,
                _ => DeviceError::InvalidRequest,
            })
    }

    pub(crate) fn set_pipe_limits(&mut self, limits: PipeLimits) -> Result<(), DeviceError> {
        self.pipe_receiver
            .set_limits(limits)
            .map_err(|err| match err {
                PipeReceiveError::InvalidConfig | PipeReceiveError::WrongPhase => {
                    DeviceError::InvalidRequest
                }
                _ => DeviceError::InvalidRequest,
            })
    }

    /// Borrow the shared inflater only when the multiplexer is strictly idle.
    pub(crate) fn inflater_mut_when_idle(&mut self) -> Option<&mut DeviceInflater> {
        if self.active != ActiveProtocol::Idle {
            return None;
        }
        Some(&mut self.inflater)
    }

    pub(crate) fn committed_etag(&self) -> Option<u32> {
        self.receiver.committed_etag()
    }

    pub(crate) fn sync_committed_etag(&mut self, etag: Option<u32>) {
        self.receiver.set_committed_etag(etag);
        self.pipe_receiver.set_committed_etag(etag);
    }

    /// Explicitly abort any active transfer and return the multiplexer to `Idle`.
    pub(crate) fn abort(&mut self) {
        self.reset();
    }

    /// Sole reset point for receivers, `inflater`, and `ActiveProtocol`.
    fn reset(&mut self) {
        self.receiver.reset();
        self.pipe_receiver.reset();
        self.inflater.reset();
        self.active = ActiveProtocol::Idle;
    }

    fn encode_protocol_nack(op_byte: u8) -> Result<DeviceReply, DeviceError> {
        let mut reply_buf = [0u8; MAX_DEVICE_REPLY_LEN];
        let len =
            ResponseEncoder::encode_nack(CommandOpcode(u16::from(op_byte)), &[], &mut reply_buf)
                .map_err(|_| DeviceError::InvalidRequest)?;
        DeviceReply::from_slice(&reply_buf[..len], false, false, None)
    }

    fn classify_request(&self, request: &[u8]) -> Result<(u8, bool), DeviceError> {
        let (&prefix, rest) = request.split_first().ok_or(DeviceError::InvalidRequest)?;
        let (&op_byte, _) = rest.split_first().ok_or(DeviceError::InvalidRequest)?;
        if prefix != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Err(DeviceError::InvalidRequest);
        }
        let is_pipe = matches!(
            u32::from(op_byte),
            wire::CMD_PIPE_WRITE_START | wire::CMD_PIPE_WRITE_DATA | wire::CMD_PIPE_WRITE_END
        ) || (u32::from(op_byte) == wire::CMD_DIRECT_WRITE_END
            && self.active == ActiveProtocol::Pipe
            && self.pipe_receiver.is_drive_pipelined());
        Ok((op_byte, is_pipe))
    }

    fn map_pipe_error(err: PipeReceiveError) -> DeviceError {
        match err {
            PipeReceiveError::InvalidFrame
            | PipeReceiveError::InvalidConfig
            | PipeReceiveError::WrongPhase => DeviceError::InvalidRequest,
            PipeReceiveError::BufferTooShort | PipeReceiveError::ReorderBufferTooShort => {
                DeviceError::FrameTooLarge
            }
        }
    }

    fn map_direct_error(err: DirectReceiveError) -> DeviceError {
        match err {
            DirectReceiveError::InvalidFrame
            | DirectReceiveError::InvalidConfig
            | DirectReceiveError::WrongPhase => DeviceError::InvalidRequest,
            DirectReceiveError::BufferTooShort => DeviceError::FrameTooLarge,
        }
    }

    fn finish_pipe_outcome(
        &mut self,
        outcome: PipeReceiveOutcome,
        reply_buf: &[u8; MAX_DEVICE_REPLY_LEN],
    ) -> Result<DeviceReply, DeviceError> {
        let mut begin_frame_pending = false;
        let mut refresh_pending = false;
        let mut refresh_mode = RefreshMode::Full;
        let mut partial_rect = None;
        let mut abort_pending = false;
        let mut data_offset = None;
        let mut pipe_ooo = false;
        let mut pipe_dup = false;

        match outcome.event {
            PipeReceiveEvent::Started { .. } => {
                self.active = ActiveProtocol::Pipe;
                begin_frame_pending = true;
                partial_rect = self.pipe_receiver.active_partial_rect();
            }
            PipeReceiveEvent::DataAccepted {
                delivered_bytes,
                buffered_ooo,
                duplicate_or_stale,
                ..
            } => {
                if delivered_bytes > 0 {
                    data_offset = usize::try_from(delivered_bytes).ok();
                }
                pipe_ooo = buffered_ooo;
                pipe_dup = duplicate_or_stale;
            }
            PipeReceiveEvent::AutoCommitRefreshRequested => {
                refresh_pending = true;
            }
            PipeReceiveEvent::RefreshRequested { refresh, .. } => {
                refresh_pending = true;
                refresh_mode = refresh.into();
            }
            _ => {}
        }

        if self.pipe_receiver.phase() == PipeReceivePhase::Failed {
            abort_pending = self.active == ActiveProtocol::Pipe;
            self.reset();
        }

        let mut reply = DeviceReply::with_lifecycle(
            &reply_buf[..outcome.reply_len],
            begin_frame_pending,
            refresh_pending,
            abort_pending,
            false,
            data_offset,
        )?;
        reply.partial_rect = partial_rect;
        reply.refresh_mode = refresh_mode;
        reply.pipe_ooo = pipe_ooo;
        reply.pipe_dup = pipe_dup;
        Ok(reply)
    }

    fn finish_direct_outcome(
        &mut self,
        outcome: DirectReceiveOutcome,
        reply_buf: &[u8; MAX_DEVICE_REPLY_LEN],
    ) -> Result<DeviceReply, DeviceError> {
        let mut begin_frame_pending = false;
        let mut refresh_pending = false;
        let mut refresh_mode = RefreshMode::Full;
        let mut partial_rect = None;
        let mut abort_pending = false;
        let mut data_offset = None;

        match outcome.event {
            DirectReceiveEvent::Started { .. } => {
                self.active = ActiveProtocol::Direct;
                begin_frame_pending = true;
                partial_rect = self.receiver.active_partial_rect();
            }
            DirectReceiveEvent::DataWritten { offset, .. } => {
                data_offset = usize::try_from(offset).ok();
            }
            DirectReceiveEvent::RefreshRequested { refresh, .. } => {
                refresh_pending = true;
                refresh_mode = refresh.into();
            }
            _ => {}
        }

        if self.receiver.phase() == DirectReceivePhase::Failed {
            abort_pending = self.active == ActiveProtocol::Direct;
            self.reset();
        }

        let mut reply = DeviceReply::with_lifecycle(
            &reply_buf[..outcome.reply_len],
            begin_frame_pending,
            refresh_pending,
            abort_pending,
            false,
            data_offset,
        )?;
        reply.partial_rect = partial_rect;
        reply.refresh_mode = refresh_mode;
        Ok(reply)
    }

    /// Admit and begin a `CMD_DRIVE_WRITE_START` (`0x0085`) transfer.
    ///
    /// Rejects immediately with `OD_ERR_DRIVE_PANEL_BUSY` whenever `self.active != Idle`
    /// without touching `inflater`, `sequence_scratch`, or either receiver.
    pub(crate) fn start_drive_write(
        &mut self,
        request: &[u8],
        config_blob: &[u8],
        capacity: usize,
        sequence_scratch: Option<&mut [u8]>,
    ) -> Result<(DeviceReply, usize), DeviceError> {
        let (config, initial_data, initial_offset) =
            drive_admission::decode_drive_write_start(request)?;

        if self.active != ActiveProtocol::Idle {
            return drive_admission::drive_start_nack(
                wire::OD_ERR_DRIVE_PANEL_BUSY,
                config.mode,
                request.len(),
            );
        }

        let admitted = match drive_admission::admit_drive_write_start(
            config,
            initial_data,
            initial_offset,
            request.len(),
            config_blob,
            self.temperature_c,
            capacity,
            &mut self.inflater,
            sequence_scratch,
        )? {
            DriveAdmissionOutcome::Rejected(reply, offset) => return Ok((reply, offset)),
            DriveAdmissionOutcome::Admitted(admitted) => admitted,
        };

        let mut reply_buf = [0u8; MAX_DEVICE_REPLY_LEN];
        if admitted.is_pipelined {
            let outcome = self
                .pipe_receiver
                .begin_drive_pipelined(
                    admitted.config,
                    admitted.passes,
                    admitted.expected_bytes,
                    self.temperature_c,
                    &mut self.inflater,
                    &mut reply_buf,
                )
                .map_err(Self::map_pipe_error)?;

            let mut begin_frame_pending = false;
            let mut drive_mode = None;
            let mut active_display = None;
            if let PipeReceiveEvent::Started { .. } = outcome.event {
                self.active = ActiveProtocol::Pipe;
                begin_frame_pending = true;
                drive_mode = Some(admitted.config.mode);
                active_display = Some(admitted.panel_display);
            }
            if self.pipe_receiver.phase() == PipeReceivePhase::Failed {
                self.reset();
            }

            let mut reply = DeviceReply::with_lifecycle(
                &reply_buf[..outcome.reply_len],
                begin_frame_pending,
                false,
                false,
                false,
                None,
            )?;
            reply.drive_mode = drive_mode;
            reply.active_display = active_display;
            reply.partial_rect = admitted.config.rect;
            reply.skip_old_plane = admitted.skip_old_plane;
            return Ok((reply, request.len()));
        }

        let outcome = self
            .receiver
            .begin_drive_write(
                admitted.config,
                admitted.passes,
                admitted.expected_bytes,
                self.temperature_c,
                &mut self.inflater,
                &mut reply_buf,
            )
            .map_err(Self::map_direct_error)?;

        let mut begin_frame_pending = false;
        let mut drive_mode = None;
        let mut active_display = None;
        match outcome.event {
            DirectReceiveEvent::Started { .. } => {
                self.active = ActiveProtocol::Direct;
                begin_frame_pending = true;
                drive_mode = Some(admitted.config.mode);
                active_display = Some(admitted.panel_display);
            }
            DirectReceiveEvent::Rejected { .. }
                if self.receiver.phase() == DirectReceivePhase::Failed =>
            {
                self.reset();
            }
            _ => {}
        }

        let mut reply = DeviceReply::with_lifecycle(
            &reply_buf[..outcome.reply_len],
            begin_frame_pending,
            false,
            false,
            false,
            None,
        )?;
        reply.partial_rect = admitted.config.rect;
        reply.drive_mode = drive_mode;
        reply.active_display = active_display;
        reply.skip_old_plane = admitted.skip_old_plane;
        Ok((reply, admitted.initial_offset))
    }

    /// Begin a `CMD_DIRECT_WRITE_START` (`0x0070`) or `CMD_PARTIAL_WRITE_START` (`0x0076`)
    /// header without streaming inline payload yet.
    ///
    /// Rejects immediately whenever `self.active != Idle` without touching `inflater`
    /// or either receiver.
    pub(crate) fn start_direct_or_partial(
        &mut self,
        request: &[u8],
    ) -> Result<(DeviceReply, usize), DeviceError> {
        let (&prefix, rest) = request.split_first().ok_or(DeviceError::InvalidRequest)?;
        let (&op_byte, _) = rest.split_first().ok_or(DeviceError::InvalidRequest)?;
        if prefix != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Err(DeviceError::InvalidRequest);
        }

        if self.active != ActiveProtocol::Idle {
            return Ok((Self::encode_protocol_nack(op_byte)?, request.len()));
        }

        let mut reply_buf = [0u8; MAX_DEVICE_REPLY_LEN];
        let (outcome, initial_offset) = self
            .receiver
            .begin_start_header(request, &mut self.inflater, &mut reply_buf)
            .map_err(Self::map_direct_error)?;

        let mut begin_frame_pending = false;
        let mut partial_rect = None;
        if let DirectReceiveEvent::Started { .. } = outcome.event {
            self.active = ActiveProtocol::Direct;
            begin_frame_pending = true;
            partial_rect = self.receiver.active_partial_rect();
        }
        if self.receiver.phase() == DirectReceivePhase::Failed {
            self.reset();
        }

        let mut reply = DeviceReply::with_lifecycle(
            &reply_buf[..outcome.reply_len],
            begin_frame_pending,
            false,
            false,
            false,
            None,
        )?;
        reply.partial_rect = partial_rect;
        Ok((reply, initial_offset))
    }

    /// Streams optional inline `initial_data` after `begin_frame` succeeds.
    pub(crate) async fn feed_initial_drive_data_streaming<E, F>(
        &mut self,
        initial_data: &[u8],
        chunk_buf: &mut [u8],
        sink: F,
    ) -> Result<(), DeviceError>
    where
        F: core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), E>,
    {
        if self
            .receiver
            .feed_initial_drive_data_async(initial_data, &mut self.inflater, chunk_buf, sink)
            .await
            .is_err()
        {
            self.reset();
            return Err(DeviceError::InvalidRequest);
        }
        Ok(())
    }

    pub(crate) fn handle_request_with_fallible_sink(
        &mut self,
        request: &[u8],
        sink: impl FnMut(u32, &[u8]) -> Result<(), ()>,
    ) -> Result<DeviceReply, DeviceError> {
        let (op_byte, is_pipe) = self.classify_request(request)?;
        let mut reply_buf = [0u8; MAX_DEVICE_REPLY_LEN];

        if is_pipe {
            if self.active == ActiveProtocol::Direct {
                return Self::encode_protocol_nack(op_byte);
            }
            #[cfg(feature = "pipe-sr")]
            let reorder: &mut [u8] = &mut self.pipe_reorder;
            #[cfg(not(feature = "pipe-sr"))]
            let reorder: &mut [u8] = &mut [];
            let outcome = self
                .pipe_receiver
                .handle_frame(request, &mut self.inflater, reorder, &mut reply_buf, sink)
                .map_err(Self::map_pipe_error)?;
            return self.finish_pipe_outcome(outcome, &reply_buf);
        }

        if self.active == ActiveProtocol::Pipe {
            return Self::encode_protocol_nack(op_byte);
        }

        let outcome = self
            .receiver
            .handle_frame(request, &mut self.inflater, &mut reply_buf, sink)
            .map_err(Self::map_direct_error)?;
        self.finish_direct_outcome(outcome, &reply_buf)
    }

    pub(crate) async fn handle_request_with_async_sink<E, F>(
        &mut self,
        request: &[u8],
        chunk_buf: &mut [u8],
        sink: F,
    ) -> Result<DeviceReply, DeviceError>
    where
        F: core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), E>,
    {
        let (op_byte, is_pipe) = self.classify_request(request)?;
        let mut reply_buf = [0u8; MAX_DEVICE_REPLY_LEN];

        if is_pipe {
            if self.active == ActiveProtocol::Direct {
                return Self::encode_protocol_nack(op_byte);
            }
            #[cfg(feature = "pipe-sr")]
            let reorder: &mut [u8] = &mut self.pipe_reorder;
            #[cfg(not(feature = "pipe-sr"))]
            let reorder: &mut [u8] = &mut [];
            let outcome = self
                .pipe_receiver
                .handle_frame_async(
                    request,
                    &mut self.inflater,
                    reorder,
                    &mut reply_buf,
                    chunk_buf,
                    sink,
                )
                .await
                .map_err(Self::map_pipe_error)?;
            return self.finish_pipe_outcome(outcome, &reply_buf);
        }

        if self.active == ActiveProtocol::Pipe {
            return Self::encode_protocol_nack(op_byte);
        }

        let outcome = self
            .receiver
            .handle_frame_async(request, &mut self.inflater, &mut reply_buf, chunk_buf, sink)
            .await
            .map_err(Self::map_direct_error)?;
        self.finish_direct_outcome(outcome, &reply_buf)
    }

    pub(crate) fn complete_refresh(&mut self, success: bool) -> Result<DeviceReply, DeviceError> {
        let mut reply_buf = [0u8; MAX_DEVICE_REPLY_LEN];
        match self.active {
            ActiveProtocol::Direct => {
                let outcome = self
                    .receiver
                    .complete_refresh(success, &mut reply_buf)
                    .map_err(Self::map_direct_error)?;
                if success {
                    self.pipe_receiver
                        .set_committed_etag(self.receiver.committed_etag());
                }
                self.reset();
                DeviceReply::from_slice(&reply_buf[..outcome.reply_len], false, success, None)
            }
            ActiveProtocol::Pipe => {
                let outcome = self
                    .pipe_receiver
                    .complete_refresh(success, &mut reply_buf)
                    .map_err(Self::map_pipe_error)?;
                if success {
                    self.receiver
                        .set_committed_etag(self.pipe_receiver.committed_etag());
                }
                self.reset();
                DeviceReply::from_slice(&reply_buf[..outcome.reply_len], false, success, None)
            }
            ActiveProtocol::Idle => Err(DeviceError::InvalidRequest),
        }
    }
}

/// Direct and Pipe image receiver state shared by all platform applications.
pub struct DeviceCore<const CAPACITY: usize> {
    mux: TransferMux,
}

impl<const CAPACITY: usize> DeviceProtocol for DeviceCore<CAPACITY> {
    type Error = DeviceError;

    async fn process_packet(&mut self, packet: DevicePacket) -> Result<DeviceReply, Self::Error> {
        self.on_request(packet.as_slice())
    }
}

impl<const CAPACITY: usize> DeviceCore<CAPACITY> {
    pub fn new(display: DisplayConfiguration) -> Result<Self, DeviceError> {
        Ok(Self {
            mux: TransferMux::new(display, CAPACITY)?,
        })
    }

    /// Update the live board temperature (°C) reported in `CMD_DRIVE_WRITE_START` ACKs.
    pub fn set_temperature_c(&mut self, temp_c: i8) {
        self.mux.set_temperature_c(temp_c);
    }

    /// Update the transport-specific Pipe negotiation ceilings while idle.
    pub fn set_pipe_limits(&mut self, limits: PipeLimits) -> Result<(), DeviceError> {
        self.mux.set_pipe_limits(limits)
    }

    pub(crate) fn is_active(&self) -> bool {
        self.mux.is_active()
    }

    pub fn has_pending_sack(&self) -> bool {
        self.mux.has_pending_sack()
    }

    pub fn encode_idle_sack(&mut self, out: &mut [u8]) -> Result<usize, DeviceError> {
        self.mux.encode_idle_sack(out)
    }

    /// Processes `CMD_DRIVE_WRITE_START` (`0x0085`) against `config_blob`, returning
    /// `(reply, initial_data_offset)` where `initial_data_offset` is the byte offset
    /// within `request` where optional inline payload bytes begin.
    pub fn handle_drive_write_start(
        &mut self,
        request: &[u8],
        config_blob: &[u8],
    ) -> Result<(DeviceReply, usize), DeviceError> {
        self.handle_drive_write_start_with_scratch(request, config_blob, None)
    }

    /// Variant of [`Self::handle_drive_write_start`] accepting optional caller scratch
    /// (at least `MODE_SEQUENCE_OUTPUT_MAX` = 1024 B) so compressed `DisplayMode`
    /// sequences can be inspected for `Window`/`RECT` capability without stack growth.
    pub fn handle_drive_write_start_with_scratch(
        &mut self,
        request: &[u8],
        config_blob: &[u8],
        sequence_scratch: Option<&mut [u8]>,
    ) -> Result<(DeviceReply, usize), DeviceError> {
        self.mux
            .start_drive_write(request, config_blob, CAPACITY, sequence_scratch)
    }

    /// Processes `CMD_DIRECT_WRITE_START` (`0x0070`) or `CMD_PARTIAL_WRITE_START` (`0x0076`)
    /// without streaming any inline `initial_zlib` / `initial_stream` bytes yet, returning
    /// `(reply, initial_offset)`. Callers must run `begin_frame` before calling
    /// [`Self::feed_initial_drive_data_streaming`] on `&request[initial_offset..]`.
    pub fn handle_direct_or_partial_start(
        &mut self,
        request: &[u8],
    ) -> Result<(DeviceReply, usize), DeviceError> {
        self.mux.start_direct_or_partial(request)
    }

    /// Streams optional inline `initial_data` from `CMD_DRIVE_WRITE_START` (`0x0085`)
    /// into `sink` after `begin_frame` has succeeded.
    pub async fn feed_initial_drive_data_streaming<E, F>(
        &mut self,
        initial_data: &[u8],
        chunk_buf: &mut [u8],
        sink: F,
    ) -> Result<(), DeviceError>
    where
        F: core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), E>,
    {
        self.mux
            .feed_initial_drive_data_streaming(initial_data, chunk_buf, sink)
            .await
    }

    /// Consume one unencrypted v2 request payload and return its command reply.
    /// The transport adapter owns notification delivery and triggers `complete_refresh`
    /// when `reply.refresh_pending` is true.
    pub fn on_request(&mut self, request: &[u8]) -> Result<DeviceReply, DeviceError> {
        self.on_request_with_sink(request, |_, _| {})
    }

    /// Consume one unencrypted v2 request payload, forwarding unpacked/decompressed
    /// pixel chunks to `sink`.
    pub fn on_request_with_sink(
        &mut self,
        request: &[u8],
        mut sink: impl FnMut(u32, &[u8]),
    ) -> Result<DeviceReply, DeviceError> {
        self.on_request_with_fallible_sink(request, |offset, chunk| {
            sink(offset, chunk);
            Ok(())
        })
    }

    /// Consume one unencrypted v2 request payload, forwarding unpacked/decompressed
    /// pixel chunks to fallible `sink`.
    pub fn on_request_with_fallible_sink(
        &mut self,
        request: &[u8],
        sink: impl FnMut(u32, &[u8]) -> Result<(), ()>,
    ) -> Result<DeviceReply, DeviceError> {
        self.mux.handle_request_with_fallible_sink(request, sink)
    }

    /// Async variant of [`Self::on_request_with_fallible_sink`] streaming
    /// uncompressed and pull-inflated chunks into an async display sink.
    pub async fn on_request_with_async_sink<E, F>(
        &mut self,
        request: &[u8],
        chunk_buf: &mut [u8],
        sink: F,
    ) -> Result<DeviceReply, DeviceError>
    where
        F: core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), E>,
    {
        self.mux
            .handle_request_with_async_sink(request, chunk_buf, sink)
            .await
    }

    /// Complete the pending display refresh and return the receiver to `Idle`.
    pub fn complete_refresh(&mut self, success: bool) -> Result<DeviceReply, DeviceError> {
        self.mux.complete_refresh(success)
    }

    /// Explicitly abort any active transfer and return the receiver to `Idle`.
    pub fn abort(&mut self) {
        self.mux.abort();
    }
}

fn encode_upload_start_nack(
    op_byte: u8,
    drive_mode: Option<u8>,
    drive_code: u8,
) -> Result<DeviceReply, DeviceError> {
    let mut nack = [wire::RESP_NACK as u8, op_byte, 0, 0];
    let len = if u32::from(op_byte) == wire::CMD_DRIVE_WRITE_START {
        nack[2] = drive_code;
        nack[3] = drive_mode.unwrap_or(0);
        4
    } else if u32::from(op_byte) == wire::CMD_PARTIAL_WRITE_START {
        nack[2] = od_proto::direct::PartialNack::Stream.to_wire();
        3
    } else {
        2
    };
    DeviceReply::from_slice(&nack[..len], false, false, None)
}

/// Cross-transport committed panel ETag cell (`T11`).
///
/// When two [`SharedDevice`] instances (e.g., concurrent BLE and Thread) drive
/// one physical panel, sharing a `SharedCommittedEtag` ensures a full or partial
/// commit on route B immediately updates or invalidates route A's committed ETag
/// baseline so stale partial updates are always rejected.
pub struct SharedCommittedEtag {
    valid: core::sync::atomic::AtomicBool,
    etag: core::sync::atomic::AtomicU32,
}

impl SharedCommittedEtag {
    pub const fn new() -> Self {
        Self {
            valid: core::sync::atomic::AtomicBool::new(false),
            etag: core::sync::atomic::AtomicU32::new(0),
        }
    }

    pub fn load(&self) -> Option<u32> {
        if self.valid.load(core::sync::atomic::Ordering::Acquire) {
            Some(self.etag.load(core::sync::atomic::Ordering::Acquire))
        } else {
            None
        }
    }

    pub fn store(&self, etag: Option<u32>) {
        match etag {
            Some(v) => {
                self.etag.store(v, core::sync::atomic::Ordering::Release);
                self.valid
                    .store(true, core::sync::atomic::Ordering::Release);
            }
            None => {
                self.valid
                    .store(false, core::sync::atomic::Ordering::Release);
            }
        }
    }
}

impl Default for SharedCommittedEtag {
    fn default() -> Self {
        Self::new()
    }
}

/// Routes multiple transport connections to one display receiver.
///
/// Each live connection must receive a distinct generation from the transport.
/// The owner is released explicitly on disconnect, abort, inactivity expiry, or
/// after a complete upload.
pub struct SharedDevice<const CAPACITY: usize> {
    core: DeviceCore<CAPACITY>,
    owner: Option<NonZeroU32>,
    next_generation: u32,
    connections: [Option<NonZeroU32>; 4],
    shared_etag: Option<&'static SharedCommittedEtag>,
}

impl<const CAPACITY: usize> SharedDevice<CAPACITY> {
    pub fn new(display: DisplayConfiguration) -> Result<Self, DeviceError> {
        Ok(Self {
            core: DeviceCore::new(display)?,
            owner: None,
            next_generation: 0,
            connections: [None; 4],
            shared_etag: None,
        })
    }

    /// Attach a shared cross-transport ETag cell so concurrent transports
    /// (BLE + Thread/Wi-Fi) driving the same physical panel stay synchronized (`T11`).
    pub fn with_shared_etag(mut self, shared: &'static SharedCommittedEtag) -> Self {
        self.shared_etag = Some(shared);
        self.sync_etag_from_shared();
        self
    }

    fn sync_etag_from_shared(&mut self) {
        if let Some(shared) = self.shared_etag {
            self.core.mux.sync_committed_etag(shared.load());
        }
    }

    fn publish_etag_to_shared(&self) {
        if let Some(shared) = self.shared_etag {
            shared.store(self.core.mux.committed_etag());
        }
    }

    fn is_connected(&self, generation: u32) -> bool {
        NonZeroU32::new(generation).is_some_and(|g| self.connections.contains(&Some(g)))
    }

    fn is_owner(&self, generation: u32) -> bool {
        NonZeroU32::new(generation).is_some_and(|g| self.owner == Some(g))
    }

    fn is_other_owner(&self, generation: u32) -> bool {
        self.owner.is_some_and(|owner| owner.get() != generation)
    }

    fn sync_owner_after_core_step(&mut self, generation: u32) {
        let Some(gen_nz) = NonZeroU32::new(generation) else {
            return;
        };
        if self.owner == Some(gen_nz) && !self.core.is_active() {
            self.owner = None;
        } else if self.owner.is_none() && self.core.is_active() {
            self.owner = Some(gen_nz);
        }
    }

    /// Register a connection and return its unique generation. Generations are
    /// never reused during this receiver's lifetime, including after disconnect.
    pub fn connect(&mut self) -> Result<u32, DeviceError> {
        let slot = self
            .connections
            .iter_mut()
            .find(|slot| slot.is_none())
            .ok_or(DeviceError::ConnectionCapacity)?;
        let generation = self
            .next_generation
            .checked_add(1)
            .ok_or(DeviceError::GenerationExhausted)?;
        let gen_nz = NonZeroU32::new(generation).ok_or(DeviceError::GenerationExhausted)?;
        self.next_generation = generation;
        *slot = Some(gen_nz);
        Ok(generation)
    }

    pub fn has_pending_sack(&self, generation: u32) -> bool {
        self.is_owner(generation) && self.core.has_pending_sack()
    }

    pub fn is_upload_active(&self) -> bool {
        self.owner.is_some()
    }

    /// Borrow the shared inflater for a mutually exclusive protocol phase
    /// (such as Unified BLE OTA). Returns `None` while a display upload owns it.
    pub fn inflater_mut(&mut self) -> Option<&mut impl DirectInflater> {
        if self.owner.is_some() {
            return None;
        }
        self.core.mux.inflater_mut_when_idle()
    }

    pub fn is_upload_compressed(&self) -> bool {
        self.owner.is_some() && self.core.mux.is_compressed_active()
    }

    /// Negotiated pipelined `ack_every` cadence when a pipe upload is active,
    /// or `None` for non-pipelined / idle states.
    pub fn pipe_ack_every(&self) -> Option<u8> {
        if self.owner.is_some() {
            self.core.mux.pipe_ack_every()
        } else {
            None
        }
    }

    pub fn encode_idle_sack(
        &mut self,
        generation: u32,
        out: &mut [u8],
    ) -> Result<usize, DeviceError> {
        if !self.is_owner(generation) {
            return Ok(0);
        }
        self.core.encode_idle_sack(out)
    }

    pub fn on_request(
        &mut self,
        generation: u32,
        request: &[u8],
    ) -> Result<DeviceReply, DeviceError> {
        self.on_request_with_sink(generation, request, |_, _| {})
    }

    pub fn on_request_with_sink(
        &mut self,
        generation: u32,
        request: &[u8],
        mut sink: impl FnMut(u32, &[u8]),
    ) -> Result<DeviceReply, DeviceError> {
        self.on_request_with_fallible_sink(generation, request, |offset, chunk| {
            sink(offset, chunk);
            Ok(())
        })
    }

    pub fn on_request_with_fallible_sink(
        &mut self,
        generation: u32,
        request: &[u8],
        sink: impl FnMut(u32, &[u8]) -> Result<(), ()>,
    ) -> Result<DeviceReply, DeviceError> {
        if !self.is_connected(generation) {
            return Err(DeviceError::RetiredConnection);
        }
        let (&prefix, rest) = request.split_first().ok_or(DeviceError::InvalidRequest)?;
        let (&command, _) = rest.split_first().ok_or(DeviceError::InvalidRequest)?;
        if prefix != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Err(DeviceError::InvalidRequest);
        }
        if self.is_other_owner(generation) {
            let mut nack = [0u8; 2];
            ResponseEncoder::encode_nack(CommandOpcode(u16::from(command)), &[], &mut nack)
                .map_err(|_| DeviceError::InvalidRequest)?;
            return DeviceReply::from_slice(&nack, false, false, None);
        }
        if self.owner.is_none() {
            self.sync_etag_from_shared();
        }
        let result = self.core.on_request_with_fallible_sink(request, sink)?;
        self.sync_owner_after_core_step(generation);
        Ok(result)
    }

    /// Single-monomorphization helper over `S: DisplaySink` so callers with
    /// distinct outer generic parameters (e.g., TCP vs UDP reply closures) share
    /// one `on_request_with_async_sink` instantiation.
    pub async fn on_request_with_display_sink<S: DisplaySink>(
        &mut self,
        generation: u32,
        request: &[u8],
        chunk_buf: &mut [u8],
        sink: &mut S,
    ) -> Result<DeviceReply, DeviceError> {
        self.on_request_with_async_sink(generation, request, chunk_buf, async |offset, chunk| {
            sink.write_chunk(offset as usize, chunk).await
        })
        .await
    }

    pub async fn on_request_with_async_sink<E, F>(
        &mut self,
        generation: u32,
        request: &[u8],
        chunk_buf: &mut [u8],
        sink: F,
    ) -> Result<DeviceReply, DeviceError>
    where
        F: core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), E>,
    {
        if !self.is_connected(generation) {
            return Err(DeviceError::RetiredConnection);
        }
        let (&prefix, rest) = request.split_first().ok_or(DeviceError::InvalidRequest)?;
        let (&command, _) = rest.split_first().ok_or(DeviceError::InvalidRequest)?;
        if prefix != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Err(DeviceError::InvalidRequest);
        }
        if self.is_other_owner(generation) {
            let mut nack = [0u8; 2];
            ResponseEncoder::encode_nack(CommandOpcode(u16::from(command)), &[], &mut nack)
                .map_err(|_| DeviceError::InvalidRequest)?;
            return DeviceReply::from_slice(&nack, false, false, None);
        }
        if self.owner.is_none() {
            self.sync_etag_from_shared();
        }
        let result = self
            .core
            .mux
            .handle_request_with_async_sink(request, chunk_buf, sink)
            .await?;
        self.sync_owner_after_core_step(generation);
        Ok(result)
    }

    pub fn set_temperature_c(&mut self, temp_c: i8) {
        self.core.set_temperature_c(temp_c);
    }

    pub fn set_pipe_limits(&mut self, limits: PipeLimits) -> Result<(), DeviceError> {
        self.core.set_pipe_limits(limits)
    }

    /// Single-source-of-truth dispatcher for `CMD_DIRECT_WRITE_START` (`0x0070`),
    /// `CMD_PARTIAL_WRITE_START` (`0x0076`), and `CMD_DRIVE_WRITE_START` (`0x0085`).
    ///
    /// Returns `Ok(None)` if `request` is not one of those three start opcodes.
    /// Otherwise validates the header, runs `sink.begin_frame` (or validates + preheats
    /// when `defer_empty_drive_begin` is `true` for a header-only `DRIVE_WRITE_START`),
    /// streams any inline initial payload bytes into `sink`, and returns the exact wire
    /// ACK or NACK reply.
    #[allow(clippy::too_many_arguments)]
    pub async fn dispatch_upload_start_with_sink<S: DisplaySink>(
        &mut self,
        generation: u32,
        request: &[u8],
        config_blob: &[u8],
        temp_c: i8,
        default_display: DisplayConfiguration,
        defer_empty_drive_begin: bool,
        sequence_scratch: &mut [u8],
        chunk_buf: &mut [u8],
        sink: &mut S,
    ) -> Result<Option<UploadStartOutcome>, DeviceError> {
        if request.len() < 2 || request[0] != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Ok(None);
        }
        let op_byte = request[1];
        let is_drive = u32::from(op_byte) == wire::CMD_DRIVE_WRITE_START;
        let is_partial = u32::from(op_byte) == wire::CMD_PARTIAL_WRITE_START;
        let is_direct = u32::from(op_byte) == wire::CMD_DIRECT_WRITE_START;
        if !is_drive && !is_partial && !is_direct {
            return Ok(None);
        }

        self.set_temperature_c(temp_c);
        sink.set_temperature_c(temp_c);

        let (reply, initial_offset) = if is_drive {
            self.handle_drive_write_start_with_scratch(
                generation,
                request,
                config_blob,
                Some(sequence_scratch),
            )?
        } else {
            self.handle_direct_or_partial_start(generation, request)?
        };

        let mut outcome = UploadStartOutcome {
            reply,
            deferred_begin_frame: None,
            had_inline_data: initial_offset < request.len(),
        };

        if outcome.reply.abort_pending {
            sink.abort().await;
        }
        if !outcome.reply.begin_frame_pending {
            return Ok(Some(outcome));
        }

        let target_display = outcome.reply.active_display.unwrap_or(default_display);
        sink.select_drive_mode(outcome.reply.drive_mode);
        sink.set_skip_old_plane(outcome.reply.skip_old_plane);

        if is_drive && defer_empty_drive_begin && initial_offset >= request.len() {
            if sink
                .validate_begin_frame(target_display, outcome.reply.partial_rect)
                .is_err()
            {
                self.abort_upload(generation);
                sink.abort().await;
                let nack = [
                    wire::RESP_NACK as u8,
                    op_byte,
                    wire::OD_ERR_DRIVE_SEQ_UNSUPPORTED as u8,
                    outcome.reply.drive_mode.unwrap_or(0),
                ];
                outcome.reply = DeviceReply::from_slice(&nack, false, false, None)?;
                return Ok(Some(outcome));
            }
            sink.preheat().await;
            outcome.deferred_begin_frame = Some((target_display, outcome.reply.partial_rect));
            return Ok(Some(outcome));
        }

        if sink
            .begin_frame(target_display, outcome.reply.partial_rect)
            .await
            .is_err()
        {
            self.abort_upload(generation);
            sink.abort().await;
            outcome.reply = encode_upload_start_nack(
                op_byte,
                outcome.reply.drive_mode,
                wire::OD_ERR_DRIVE_PANEL_BUSY as u8,
            )?;
            return Ok(Some(outcome));
        }

        if initial_offset < request.len()
            && self
                .feed_initial_drive_data_streaming(
                    generation,
                    &request[initial_offset..],
                    chunk_buf,
                    async |offset, chunk| sink.write_chunk(offset as usize, chunk).await,
                )
                .await
                .is_err()
        {
            self.abort_upload(generation);
            sink.abort().await;
            outcome.reply = encode_upload_start_nack(
                op_byte,
                outcome.reply.drive_mode,
                wire::OD_ERR_DRIVE_BAD_SIZE as u8,
            )?;
            return Ok(Some(outcome));
        }

        Ok(Some(outcome))
    }

    pub fn handle_drive_write_start(
        &mut self,
        generation: u32,
        request: &[u8],
        config_blob: &[u8],
    ) -> Result<(DeviceReply, usize), DeviceError> {
        self.handle_drive_write_start_with_scratch(generation, request, config_blob, None)
    }

    pub fn handle_drive_write_start_with_scratch(
        &mut self,
        generation: u32,
        request: &[u8],
        config_blob: &[u8],
        sequence_scratch: Option<&mut [u8]>,
    ) -> Result<(DeviceReply, usize), DeviceError> {
        if !self.is_connected(generation) {
            return Err(DeviceError::RetiredConnection);
        }
        if self.is_other_owner(generation) {
            let mode = request.get(2).copied().unwrap_or(0);
            let mut nack = [0u8; 4];
            let len = ResponseEncoder::encode_drive_start_nack(
                wire::OD_ERR_DRIVE_PANEL_BUSY as u8,
                mode,
                &mut nack,
            )
            .map_err(|_| DeviceError::InvalidRequest)?;
            return Ok((
                DeviceReply::from_slice(&nack[..len], false, false, None)?,
                request.len(),
            ));
        }
        if self.owner.is_none() {
            self.sync_etag_from_shared();
        }
        let (reply, offset) = self.core.handle_drive_write_start_with_scratch(
            request,
            config_blob,
            sequence_scratch,
        )?;
        self.sync_owner_after_core_step(generation);
        Ok((reply, offset))
    }

    pub fn handle_direct_or_partial_start(
        &mut self,
        generation: u32,
        request: &[u8],
    ) -> Result<(DeviceReply, usize), DeviceError> {
        if !self.is_connected(generation) {
            return Err(DeviceError::RetiredConnection);
        }
        let (&prefix, rest) = request.split_first().ok_or(DeviceError::InvalidRequest)?;
        let (&command, _) = rest.split_first().ok_or(DeviceError::InvalidRequest)?;
        if prefix != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Err(DeviceError::InvalidRequest);
        }
        if self.is_other_owner(generation) {
            let mut nack = [0u8; 2];
            ResponseEncoder::encode_nack(CommandOpcode(u16::from(command)), &[], &mut nack)
                .map_err(|_| DeviceError::InvalidRequest)?;
            return Ok((
                DeviceReply::from_slice(&nack, false, false, None)?,
                request.len(),
            ));
        }
        if self.owner.is_none() {
            self.sync_etag_from_shared();
        }
        let (reply, offset) = self.core.handle_direct_or_partial_start(request)?;
        self.sync_owner_after_core_step(generation);
        Ok((reply, offset))
    }

    pub async fn feed_initial_drive_data_streaming<E, F>(
        &mut self,
        generation: u32,
        initial_data: &[u8],
        chunk_buf: &mut [u8],
        sink: F,
    ) -> Result<(), DeviceError>
    where
        F: core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), E>,
    {
        if !self.is_owner(generation) {
            return Err(DeviceError::InvalidRequest);
        }
        let res = self
            .core
            .mux
            .feed_initial_drive_data_streaming(initial_data, chunk_buf, sink)
            .await;
        if res.is_err() {
            self.owner = None;
        }
        res
    }

    /// Complete the owning connection's pending refresh and release ownership.
    pub fn complete_refresh(
        &mut self,
        generation: u32,
        success: bool,
    ) -> Result<DeviceReply, DeviceError> {
        if !self.is_connected(generation) {
            return Err(DeviceError::RetiredConnection);
        }
        if !self.is_owner(generation) {
            return Err(DeviceError::InvalidRequest);
        }
        let reply = self.core.complete_refresh(success)?;
        if success {
            self.publish_etag_to_shared();
        }
        self.owner = None;
        Ok(reply)
    }

    /// Discard an owner's incomplete upload state.
    /// Returns whether this connection owned an upload. The caller must also
    /// abort or recover any panel-side staging for that connection.
    pub fn abort_upload(&mut self, generation: u32) -> bool {
        if !self.is_owner(generation) {
            return false;
        }
        self.core.abort();
        self.owner = None;
        true
    }

    /// Expire an inactive upload owned by `generation`, deterministically releasing
    /// the active transfer and generation lease while preserving committed ETag state.
    pub fn expire_inactive_upload(&mut self, generation: u32) -> bool {
        self.abort_upload(generation)
    }

    /// Disconnect a connection and return `true` if an active upload was aborted.
    pub fn disconnect(&mut self, generation: u32) -> bool {
        let aborted = self.abort_upload(generation);
        if let Some(gen_nz) = NonZeroU32::new(generation) {
            if let Some(slot) = self
                .connections
                .iter_mut()
                .find(|slot| **slot == Some(gen_nz))
            {
                *slot = None;
            }
        }
        aborted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_capacity_and_exhaustion_fail_closed() {
        let display = DisplayConfiguration {
            width: 9,
            height: 3,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: false,
        };
        let mut device = SharedDevice::<6>::new(display).unwrap();
        for generation in 1..=4 {
            assert_eq!(device.connect(), Ok(generation));
        }
        assert_eq!(device.connect(), Err(DeviceError::ConnectionCapacity));
        device.disconnect(2);
        assert_eq!(device.connect(), Ok(5));
        device.disconnect(5);
        device.next_generation = u32::MAX;
        assert_eq!(device.connect(), Err(DeviceError::GenerationExhausted));
        assert_eq!(
            device.on_request(2, &[0, wire::CMD_DIRECT_WRITE_START as u8]),
            Err(DeviceError::RetiredConnection)
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    const KANI_DISPLAY: DisplayConfiguration = DisplayConfiguration {
        width: 16,
        height: 8,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: false,
    };

    /// Build a minimal valid `CMD_PIPE_WRITE_START` frame (total_size = 16, max_frame = 11 -> payload_cap = 8).
    const PIPE_START_FRAME: [u8; 12] = [
        0x00,
        wire::CMD_PIPE_WRITE_START as u8,
        wire::PIPE_VERSION as u8,
        0x00, // flags (uncompressed, full)
        4,    // req_window
        2,    // req_ack_every
        11,
        0, // client_max_frame = 11 (LE) -> payload_cap = 8
        16,
        0,
        0,
        0, // total_size = 16 (LE)
    ];

    /// Minimal valid `CMD_DRIVE_WRITE_START` frame (mode=0, refresh=Full, flags=0, reserved=0u16).
    const DRIVE_START_FRAME: [u8; 7] = [
        0x00,
        wire::CMD_DRIVE_WRITE_START as u8,
        0x00, // mode
        0x00, // refresh
        0x00, // flags
        0x00,
        0x00, // reserved (u16 LE)
    ];

    /// Helper to create a `SharedDevice<16>` with an active `Direct` upload owned by
    /// `owner`, a second connected `foreign`, and a symbolically seeded `SharedCommittedEtag`.
    ///
    /// Uses `begin_drive_write` for setup so CBMC does not symbolically execute
    /// `DirectReceiver::begin_start_header` / `CommandDecoder::decode_direct` twice.
    fn setup_active_direct(
        etag_cell: &'static SharedCommittedEtag,
        initial_etag: Option<u32>,
    ) -> (SharedDevice<16>, u32, u32) {
        let Ok(mut device) = SharedDevice::<16>::new(KANI_DISPLAY) else {
            panic!("display config valid");
        };
        let Ok(owner) = device.connect() else {
            panic!("connect owner");
        };
        let Ok(foreign) = device.connect() else {
            panic!("connect foreign");
        };
        let cfg = od_proto::direct::DriveStartConfig {
            mode: 0,
            refresh: od_proto::direct::DirectRefreshMode::Full,
            flags: 0,
            reserved: 0,
            old_etag: None,
            rect: None,
            uncompressed_size: None,
        };
        let mut reply_buf = [0u8; MAX_DEVICE_REPLY_LEN];
        let Ok(outcome) = device.core.mux.receiver.begin_drive_write(
            cfg,
            1,
            16,
            22,
            &mut device.core.mux.inflater,
            &mut reply_buf,
        ) else {
            panic!("direct start");
        };
        let Ok(start_reply) = device.core.mux.finish_direct_outcome(outcome, &reply_buf) else {
            panic!("direct finish start");
        };
        assert!(start_reply.begin_frame_pending);
        device.sync_owner_after_core_step(owner);
        etag_cell.store(initial_etag);
        device = device.with_shared_etag(etag_cell);
        (device, owner, foreign)
    }

    /// Helper to create a `SharedDevice<16>` with an active `Pipe` upload owned by
    /// `owner`, a second connected `foreign`, and a symbolically seeded `SharedCommittedEtag`.
    ///
    /// Uses `begin_drive_pipelined` for setup so CBMC does not symbolically execute
    /// `PipeReceiver::handle_frame` (and its `u32 % effective_window` divider) twice.
    fn setup_active_pipe(
        etag_cell: &'static SharedCommittedEtag,
        initial_etag: Option<u32>,
    ) -> (SharedDevice<16>, u32, u32) {
        let Ok(mut device) = SharedDevice::<16>::new(KANI_DISPLAY) else {
            panic!("display config valid");
        };
        let Ok(()) = device.set_pipe_limits(PipeLimits {
            max_window: 4,
            max_ack_every: 2,
            max_frame: 11,
        }) else {
            panic!("pipe limits valid");
        };
        let Ok(owner) = device.connect() else {
            panic!("connect owner");
        };
        let Ok(foreign) = device.connect() else {
            panic!("connect foreign");
        };
        let cfg = od_proto::direct::DriveStartConfig {
            mode: 0,
            refresh: od_proto::direct::DirectRefreshMode::Full,
            flags: wire::DRIVE_WRITE_FLAG_PIPELINED as u8,
            reserved: 0,
            old_etag: None,
            rect: None,
            uncompressed_size: None,
        };
        let mut reply_buf = [0u8; MAX_DEVICE_REPLY_LEN];
        let Ok(outcome) = device.core.mux.pipe_receiver.begin_drive_pipelined(
            cfg,
            1,
            16,
            22,
            &mut device.core.mux.inflater,
            &mut reply_buf,
        ) else {
            panic!("pipe start");
        };
        let Ok(start_reply) = device.core.mux.finish_pipe_outcome(outcome, &reply_buf) else {
            panic!("pipe finish start");
        };
        assert!(start_reply.begin_frame_pending);
        device.sync_owner_after_core_step(owner);
        etag_cell.store(initial_etag);
        device = device.with_shared_etag(etag_cell);
        (device, owner, foreign)
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn proof_transfer_mux_direct_rejects_competing_start_and_foreign_gen() {
        static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

        let has_etag: bool = kani::any();
        let etag_val: u32 = kani::any();
        let initial_etag = if has_etag { Some(etag_val) } else { None };
        let (mut device, owner, foreign) = setup_active_direct(&ETAG_CELL, initial_etag);

        let inf_active: bool = kani::any();
        let inf_expected: u32 = kani::any();
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        device.core.mux.inflater.kani_seed(inf_active, inf_expected);

        let before_active = device.core.mux.active;
        let before_phase = device.core.mux.receiver.phase();
        let before_received = device.core.mux.receiver.received_bytes();
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        let before_inflater = device.core.mux.inflater.kani_snapshot();
        let before_owner = device.owner;
        let before_committed = device.core.mux.committed_etag();

        let is_foreign: bool = kani::any();
        let caller = if is_foreign { foreign } else { owner };

        let Ok((reply, _)) = device
            .handle_direct_or_partial_start(caller, &[0x00, wire::CMD_DIRECT_WRITE_START as u8])
        else {
            panic!("competing direct start");
        };

        assert!(!reply.is_ack());
        assert!(!reply.begin_frame_pending);
        assert!(!reply.abort_pending);
        assert!(device.core.mux.active == before_active);
        assert!(device.core.mux.receiver.phase() == before_phase);
        assert!(device.core.mux.receiver.received_bytes() == before_received);
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        assert!(device.core.mux.inflater.kani_snapshot() == before_inflater);
        assert!(device.owner == before_owner);
        assert!(ETAG_CELL.load() == initial_etag);
        assert!(device.core.mux.committed_etag() == before_committed);
        assert!(device.inflater_mut().is_none());

        kani::cover!(!is_foreign);
        kani::cover!(is_foreign);
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn proof_transfer_mux_direct_rejects_competing_drive_start() {
        static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

        let has_etag: bool = kani::any();
        let etag_val: u32 = kani::any();
        let initial_etag = if has_etag { Some(etag_val) } else { None };
        let (mut device, owner, foreign) = setup_active_direct(&ETAG_CELL, initial_etag);

        let inf_active: bool = kani::any();
        let inf_expected: u32 = kani::any();
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        device.core.mux.inflater.kani_seed(inf_active, inf_expected);

        let before_active = device.core.mux.active;
        let before_phase = device.core.mux.receiver.phase();
        let before_received = device.core.mux.receiver.received_bytes();
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        let before_inflater = device.core.mux.inflater.kani_snapshot();
        let before_owner = device.owner;
        let before_committed = device.core.mux.committed_etag();

        let is_foreign: bool = kani::any();
        let caller = if is_foreign { foreign } else { owner };

        let Ok((reply, _)) = device.handle_drive_write_start(caller, &DRIVE_START_FRAME, &[])
        else {
            panic!("competing drive start");
        };

        assert!(!reply.is_ack());
        assert!(!reply.begin_frame_pending);
        assert!(!reply.abort_pending);
        assert!(device.core.mux.active == before_active);
        assert!(device.core.mux.receiver.phase() == before_phase);
        assert!(device.core.mux.receiver.received_bytes() == before_received);
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        assert!(device.core.mux.inflater.kani_snapshot() == before_inflater);
        assert!(device.owner == before_owner);
        assert!(ETAG_CELL.load() == initial_etag);
        assert!(device.core.mux.committed_etag() == before_committed);
        assert!(device.inflater_mut().is_none());

        kani::cover!(!is_foreign);
        kani::cover!(is_foreign);
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn proof_transfer_mux_direct_rejects_cross_protocol_pipe_start() {
        static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

        let has_etag: bool = kani::any();
        let etag_val: u32 = kani::any();
        let initial_etag = if has_etag { Some(etag_val) } else { None };
        let (mut device, owner, foreign) = setup_active_direct(&ETAG_CELL, initial_etag);

        let inf_active: bool = kani::any();
        let inf_expected: u32 = kani::any();
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        device.core.mux.inflater.kani_seed(inf_active, inf_expected);

        let before_active = device.core.mux.active;
        let before_phase = device.core.mux.receiver.phase();
        let before_received = device.core.mux.receiver.received_bytes();
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        let before_inflater = device.core.mux.inflater.kani_snapshot();
        let before_owner = device.owner;
        let before_committed = device.core.mux.committed_etag();

        let is_foreign: bool = kani::any();
        let caller = if is_foreign { foreign } else { owner };

        let Ok(reply) = device.on_request(caller, &PIPE_START_FRAME) else {
            panic!("direct cross-protocol pipe start");
        };

        assert!(!reply.is_ack());
        assert!(!reply.begin_frame_pending);
        assert!(!reply.abort_pending);
        assert!(device.core.mux.active == before_active);
        assert!(device.core.mux.receiver.phase() == before_phase);
        assert!(device.core.mux.receiver.received_bytes() == before_received);
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        assert!(device.core.mux.inflater.kani_snapshot() == before_inflater);
        assert!(device.owner == before_owner);
        assert!(ETAG_CELL.load() == initial_etag);
        assert!(device.core.mux.committed_etag() == before_committed);
        assert!(device.inflater_mut().is_none());

        kani::cover!(!is_foreign);
        kani::cover!(is_foreign);
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn proof_transfer_mux_direct_rejects_invalid_cmd() {
        static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

        let has_etag: bool = kani::any();
        let etag_val: u32 = kani::any();
        let initial_etag = if has_etag { Some(etag_val) } else { None };
        let (mut device, owner, foreign) = setup_active_direct(&ETAG_CELL, initial_etag);

        let inf_active: bool = kani::any();
        let inf_expected: u32 = kani::any();
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        device.core.mux.inflater.kani_seed(inf_active, inf_expected);

        let before_active = device.core.mux.active;
        let before_phase = device.core.mux.receiver.phase();
        let before_received = device.core.mux.receiver.received_bytes();
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        let before_inflater = device.core.mux.inflater.kani_snapshot();
        let before_owner = device.owner;
        let before_committed = device.core.mux.committed_etag();

        let is_foreign: bool = kani::any();
        let caller = if is_foreign { foreign } else { owner };

        let Ok(reply) = device.on_request(caller, &[0x00, 0xEE]) else {
            panic!("direct invalid opcode");
        };

        assert!(!reply.is_ack());
        assert!(!reply.begin_frame_pending);
        assert!(!reply.abort_pending);
        assert!(device.core.mux.active == before_active);
        assert!(device.core.mux.receiver.phase() == before_phase);
        assert!(device.core.mux.receiver.received_bytes() == before_received);
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        assert!(device.core.mux.inflater.kani_snapshot() == before_inflater);
        assert!(device.owner == before_owner);
        assert!(ETAG_CELL.load() == initial_etag);
        assert!(device.core.mux.committed_etag() == before_committed);
        assert!(device.inflater_mut().is_none());

        kani::cover!(!is_foreign);
        kani::cover!(is_foreign);
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn proof_transfer_mux_direct_rejects_oversized_data() {
        static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

        let has_etag: bool = kani::any();
        let etag_val: u32 = kani::any();
        let initial_etag = if has_etag { Some(etag_val) } else { None };
        let (mut device, owner, foreign) = setup_active_direct(&ETAG_CELL, initial_etag);

        let inf_active: bool = kani::any();
        let inf_expected: u32 = kani::any();
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        device.core.mux.inflater.kani_seed(inf_active, inf_expected);

        let before_active = device.core.mux.active;
        let before_phase = device.core.mux.receiver.phase();
        let before_received = device.core.mux.receiver.received_bytes();
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        let before_inflater = device.core.mux.inflater.kani_snapshot();
        let before_owner = device.owner;
        let before_committed = device.core.mux.committed_etag();

        let is_foreign: bool = kani::any();
        let caller = if is_foreign { foreign } else { owner };
        let mut oversized = [0u8; 19];
        oversized[0] = 0x00;
        oversized[1] = wire::CMD_DIRECT_WRITE_DATA as u8;

        let Ok(reply) = device.on_request(caller, &oversized) else {
            panic!("direct oversized data");
        };

        assert!(!reply.is_ack());
        assert!(!reply.begin_frame_pending);
        assert!(!reply.abort_pending);
        assert!(device.core.mux.active == before_active);
        assert!(device.core.mux.receiver.phase() == before_phase);
        assert!(device.core.mux.receiver.received_bytes() == before_received);
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        assert!(device.core.mux.inflater.kani_snapshot() == before_inflater);
        assert!(device.owner == before_owner);
        assert!(ETAG_CELL.load() == initial_etag);
        assert!(device.core.mux.committed_etag() == before_committed);
        assert!(device.inflater_mut().is_none());

        kani::cover!(!is_foreign);
        kani::cover!(is_foreign);
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn proof_transfer_mux_pipe_rejects_competing_start_and_foreign_gen() {
        static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

        let has_etag: bool = kani::any();
        let etag_val: u32 = kani::any();
        let initial_etag = if has_etag { Some(etag_val) } else { None };
        let (mut device, owner, foreign) = setup_active_pipe(&ETAG_CELL, initial_etag);

        let inf_active: bool = kani::any();
        let inf_expected: u32 = kani::any();
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        device.core.mux.inflater.kani_seed(inf_active, inf_expected);

        let before_active = device.core.mux.active;
        let before_phase = device.core.mux.pipe_receiver.phase();
        let before_written = device.core.mux.pipe_receiver.written_bytes();
        let before_expected_seq = device.core.mux.pipe_receiver.expected_seq();
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        let before_inflater = device.core.mux.inflater.kani_snapshot();
        let before_owner = device.owner;
        let before_committed = device.core.mux.committed_etag();

        let is_foreign: bool = kani::any();
        let caller = if is_foreign { foreign } else { owner };

        let Ok((reply, _)) = device
            .handle_direct_or_partial_start(caller, &[0x00, wire::CMD_DIRECT_WRITE_START as u8])
        else {
            panic!("cross-protocol direct start");
        };

        assert!(!reply.is_ack());
        assert!(!reply.begin_frame_pending);
        assert!(!reply.abort_pending);
        assert!(device.core.mux.active == before_active);
        assert!(device.core.mux.pipe_receiver.phase() == before_phase);
        assert!(device.core.mux.pipe_receiver.written_bytes() == before_written);
        assert!(device.core.mux.pipe_receiver.expected_seq() == before_expected_seq);
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        assert!(device.core.mux.inflater.kani_snapshot() == before_inflater);
        assert!(device.owner == before_owner);
        assert!(ETAG_CELL.load() == initial_etag);
        assert!(device.core.mux.committed_etag() == before_committed);
        assert!(device.inflater_mut().is_none());

        kani::cover!(!is_foreign);
        kani::cover!(is_foreign);
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn proof_transfer_mux_pipe_rejects_competing_drive_start() {
        static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

        let has_etag: bool = kani::any();
        let etag_val: u32 = kani::any();
        let initial_etag = if has_etag { Some(etag_val) } else { None };
        let (mut device, owner, foreign) = setup_active_pipe(&ETAG_CELL, initial_etag);

        let inf_active: bool = kani::any();
        let inf_expected: u32 = kani::any();
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        device.core.mux.inflater.kani_seed(inf_active, inf_expected);

        let before_active = device.core.mux.active;
        let before_phase = device.core.mux.pipe_receiver.phase();
        let before_written = device.core.mux.pipe_receiver.written_bytes();
        let before_expected_seq = device.core.mux.pipe_receiver.expected_seq();
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        let before_inflater = device.core.mux.inflater.kani_snapshot();
        let before_owner = device.owner;
        let before_committed = device.core.mux.committed_etag();

        let is_foreign: bool = kani::any();
        let caller = if is_foreign { foreign } else { owner };

        let Ok((reply, _)) = device.handle_drive_write_start(caller, &DRIVE_START_FRAME, &[])
        else {
            panic!("competing drive start");
        };

        assert!(!reply.is_ack());
        assert!(!reply.begin_frame_pending);
        assert!(!reply.abort_pending);
        assert!(device.core.mux.active == before_active);
        assert!(device.core.mux.pipe_receiver.phase() == before_phase);
        assert!(device.core.mux.pipe_receiver.written_bytes() == before_written);
        assert!(device.core.mux.pipe_receiver.expected_seq() == before_expected_seq);
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        assert!(device.core.mux.inflater.kani_snapshot() == before_inflater);
        assert!(device.owner == before_owner);
        assert!(ETAG_CELL.load() == initial_etag);
        assert!(device.core.mux.committed_etag() == before_committed);
        assert!(device.inflater_mut().is_none());

        kani::cover!(!is_foreign);
        kani::cover!(is_foreign);
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn proof_transfer_mux_pipe_rejects_invalid_cmd() {
        static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

        let has_etag: bool = kani::any();
        let etag_val: u32 = kani::any();
        let initial_etag = if has_etag { Some(etag_val) } else { None };
        let (mut device, owner, foreign) = setup_active_pipe(&ETAG_CELL, initial_etag);

        let inf_active: bool = kani::any();
        let inf_expected: u32 = kani::any();
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        device.core.mux.inflater.kani_seed(inf_active, inf_expected);

        let before_active = device.core.mux.active;
        let before_phase = device.core.mux.pipe_receiver.phase();
        let before_written = device.core.mux.pipe_receiver.written_bytes();
        let before_expected_seq = device.core.mux.pipe_receiver.expected_seq();
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        let before_inflater = device.core.mux.inflater.kani_snapshot();
        let before_owner = device.owner;
        let before_committed = device.core.mux.committed_etag();

        let is_foreign: bool = kani::any();
        let caller = if is_foreign { foreign } else { owner };

        let Ok(reply) = device.on_request(caller, &[0x00, 0xEE]) else {
            panic!("pipe invalid opcode");
        };

        assert!(!reply.is_ack());
        assert!(!reply.begin_frame_pending);
        assert!(!reply.abort_pending);
        assert!(device.core.mux.active == before_active);
        assert!(device.core.mux.pipe_receiver.phase() == before_phase);
        assert!(device.core.mux.pipe_receiver.written_bytes() == before_written);
        assert!(device.core.mux.pipe_receiver.expected_seq() == before_expected_seq);
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        assert!(device.core.mux.inflater.kani_snapshot() == before_inflater);
        assert!(device.owner == before_owner);
        assert!(ETAG_CELL.load() == initial_etag);
        assert!(device.core.mux.committed_etag() == before_committed);
        assert!(device.inflater_mut().is_none());

        kani::cover!(!is_foreign);
        kani::cover!(is_foreign);
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn proof_transfer_mux_pipe_rejects_competing_pipe_start() {
        static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

        let has_etag: bool = kani::any();
        let etag_val: u32 = kani::any();
        let initial_etag = if has_etag { Some(etag_val) } else { None };
        let (mut device, owner, foreign) = setup_active_pipe(&ETAG_CELL, initial_etag);

        let inf_active: bool = kani::any();
        let inf_expected: u32 = kani::any();
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        device.core.mux.inflater.kani_seed(inf_active, inf_expected);

        let before_active = device.core.mux.active;
        let before_phase = device.core.mux.pipe_receiver.phase();
        let before_written = device.core.mux.pipe_receiver.written_bytes();
        let before_expected_seq = device.core.mux.pipe_receiver.expected_seq();
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        let before_inflater = device.core.mux.inflater.kani_snapshot();
        let before_owner = device.owner;
        let before_committed = device.core.mux.committed_etag();

        let is_foreign: bool = kani::any();
        let caller = if is_foreign { foreign } else { owner };

        let Ok(reply) = device.on_request(caller, &PIPE_START_FRAME) else {
            panic!("pipe competing start request");
        };

        assert!(!reply.is_ack());
        assert!(!reply.begin_frame_pending);
        assert!(!reply.abort_pending);
        assert!(device.core.mux.active == before_active);
        assert!(device.core.mux.pipe_receiver.phase() == before_phase);
        assert!(device.core.mux.pipe_receiver.written_bytes() == before_written);
        assert!(device.core.mux.pipe_receiver.expected_seq() == before_expected_seq);
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        assert!(device.core.mux.inflater.kani_snapshot() == before_inflater);
        assert!(device.owner == before_owner);
        assert!(ETAG_CELL.load() == initial_etag);
        assert!(device.core.mux.committed_etag() == before_committed);
        assert!(device.inflater_mut().is_none());

        kani::cover!(!is_foreign);
        kani::cover!(is_foreign);
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn proof_transfer_mux_pipe_rejects_oversized_data() {
        static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

        let has_etag: bool = kani::any();
        let etag_val: u32 = kani::any();
        let initial_etag = if has_etag { Some(etag_val) } else { None };
        let (mut device, owner, foreign) = setup_active_pipe(&ETAG_CELL, initial_etag);

        let inf_active: bool = kani::any();
        let inf_expected: u32 = kani::any();
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        device.core.mux.inflater.kani_seed(inf_active, inf_expected);

        let before_active = device.core.mux.active;
        let before_phase = device.core.mux.pipe_receiver.phase();
        let before_written = device.core.mux.pipe_receiver.written_bytes();
        let before_expected_seq = device.core.mux.pipe_receiver.expected_seq();
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        let before_inflater = device.core.mux.inflater.kani_snapshot();
        let before_owner = device.owner;
        let before_committed = device.core.mux.committed_etag();

        let is_foreign: bool = kani::any();
        let caller = if is_foreign { foreign } else { owner };
        // Default BLE max_frame is PIPE_MAX_FRAME (244) -> payload_cap = 241.
        // Set tight pipe limits in setup or send 245 bytes (payload_len = 242 > 241)?
        // Even better: set_pipe_limits(max_frame=11 -> payload_cap=8) before start!
        let mut oversized = [0u8; 12];
        oversized[0] = 0x00;
        oversized[1] = wire::CMD_PIPE_WRITE_DATA as u8;
        oversized[2] = 0; // seq = 0, 9 bytes payload > payload_cap = 8

        let Ok(reply) = device.on_request(caller, &oversized) else {
            panic!("pipe oversized data request");
        };

        assert!(!reply.is_ack());
        assert!(!reply.begin_frame_pending);
        assert!(!reply.abort_pending);
        assert!(device.core.mux.active == before_active);
        assert!(device.core.mux.pipe_receiver.phase() == before_phase);
        assert!(device.core.mux.pipe_receiver.written_bytes() == before_written);
        assert!(device.core.mux.pipe_receiver.expected_seq() == before_expected_seq);
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        assert!(device.core.mux.inflater.kani_snapshot() == before_inflater);
        assert!(device.owner == before_owner);
        assert!(ETAG_CELL.load() == initial_etag);
        assert!(device.core.mux.committed_etag() == before_committed);
        assert!(device.inflater_mut().is_none());

        kani::cover!(!is_foreign);
        kani::cover!(is_foreign);
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn proof_transfer_mux_direct_release_on_disconnect_abort_or_expiry_preserves_etag() {
        static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

        let has_etag: bool = kani::any();
        let etag_val: u32 = kani::any();
        let initial_etag = if has_etag { Some(etag_val) } else { None };
        let (mut device, owner, other) = setup_active_direct(&ETAG_CELL, initial_etag);

        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        device.core.mux.inflater.kani_seed(true, 16);

        // Non-owner cannot abort or expire the owner's active transfer.
        assert!(!device.abort_upload(other));
        assert!(!device.expire_inactive_upload(other));
        assert!(device.owner.map(NonZeroU32::get) == Some(owner));
        assert!(device.core.mux.active == ActiveProtocol::Direct);

        let action: u8 = kani::any();
        kani::assume(action <= 2);

        let released = match action {
            0 => device.disconnect(owner),
            1 => device.abort_upload(owner),
            _ => device.expire_inactive_upload(owner),
        };
        assert!(released);
        assert!(device.owner.is_none());
        assert!(device.core.mux.active == ActiveProtocol::Idle);
        assert!(device.core.mux.receiver.phase() == DirectReceivePhase::Idle);
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        {
            let snap = device.core.mux.inflater.kani_snapshot();
            assert!(!snap.active);
            assert!(snap.expected == 0);
            assert!(snap.reset_count == 1);
        }
        assert!(device.inflater_mut().is_some());
        assert!(ETAG_CELL.load() == initial_etag);
        assert!(device.core.mux.committed_etag() == initial_etag);

        if action == 0 {
            assert!(!device.is_connected(owner));
            assert!(device.complete_refresh(owner, true) == Err(DeviceError::RetiredConnection));
        }

        kani::cover!(action == 0);
        kani::cover!(action == 1);
        kani::cover!(action == 2);
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn proof_transfer_mux_pipe_release_on_disconnect_abort_or_expiry_preserves_etag() {
        static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

        let has_etag: bool = kani::any();
        let etag_val: u32 = kani::any();
        let initial_etag = if has_etag { Some(etag_val) } else { None };
        let (mut device, owner, other) = setup_active_pipe(&ETAG_CELL, initial_etag);

        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        device.core.mux.inflater.kani_seed(true, 16);

        // Non-owner cannot abort or expire the owner's active transfer.
        assert!(!device.abort_upload(other));
        assert!(!device.expire_inactive_upload(other));
        assert!(device.owner.map(NonZeroU32::get) == Some(owner));
        assert!(device.core.mux.active == ActiveProtocol::Pipe);

        let action: u8 = kani::any();
        kani::assume(action <= 2);

        let released = match action {
            0 => device.disconnect(owner),
            1 => device.abort_upload(owner),
            _ => device.expire_inactive_upload(owner),
        };
        assert!(released);
        assert!(device.owner.is_none());
        assert!(device.core.mux.active == ActiveProtocol::Idle);
        assert!(device.core.mux.pipe_receiver.phase() == PipeReceivePhase::Idle);
        #[cfg(not(any(feature = "bounded-inflate", feature = "zlib-rs")))]
        {
            let snap = device.core.mux.inflater.kani_snapshot();
            assert!(!snap.active);
            assert!(snap.expected == 0);
            assert!(snap.reset_count == 1);
        }
        assert!(device.inflater_mut().is_some());
        assert!(ETAG_CELL.load() == initial_etag);
        assert!(device.core.mux.committed_etag() == initial_etag);

        if action == 0 {
            assert!(!device.is_connected(owner));
            assert!(device.complete_refresh(owner, true) == Err(DeviceError::RetiredConnection));
        }

        kani::cover!(action == 0);
        kani::cover!(action == 1);
        kani::cover!(action == 2);
    }
}
