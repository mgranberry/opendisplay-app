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

use od_proto::direct::DisplayedBaselineState;
use od_proto::direct_receiver::{
    DirectInflater, DirectReceiveError, DirectReceiveEvent, DirectReceiveOutcome,
    DirectReceivePhase, DirectReceiver, DirectReceiverConfig,
};
use od_proto::generated::wire_constants as wire;
use od_proto::obligations::{ArmedTimerGuard, LeaseSlot, TransferGen};
use od_proto::pipe_receiver::{
    PipeLimits, PipeReceiveError, PipeReceiveEvent, PipeReceiveOutcome, PipeReceivePhase,
    PipeReceiver, PipeReceiverConfig,
};
use od_proto::response::ResponseEncoder;

use crate::display_types::{
    DeviceError, DevicePacket, DeviceProtocol, DeviceReply, DisplayConfiguration, DisplaySink,
    RefreshMode, UploadStartOutcome, CURRENT_COMMAND_ENVELOPE_PREFIX, MAX_DEVICE_REPLY_LEN,
};
use crate::drive_admission::{
    self, DecodedDriveStart, DriveAdmissionOutcome, UNKNOWN_TEMPERATURE_C,
};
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

/// Pre-validated display configuration carrying initialized Direct and Pipe receivers,
/// allowing [`SharedDevice::from_validated`] to construct the large `DeviceInflater`
/// and optional reorder buffer directly in place (e.g. inside `StaticCell::init_with`)
/// without a `Result<SharedDevice, _>` stack copy.
pub struct ValidatedDisplay {
    receiver: DirectReceiver,
    pipe_receiver: PipeReceiver,
}

impl TransferMux {
    pub(crate) fn validate(
        display: DisplayConfiguration,
        capacity: usize,
    ) -> Result<ValidatedDisplay, DeviceError> {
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
        Ok(ValidatedDisplay {
            receiver,
            pipe_receiver,
        })
    }

    pub(crate) fn from_validated(validated: ValidatedDisplay) -> Self {
        Self {
            receiver: validated.receiver,
            pipe_receiver: validated.pipe_receiver,
            #[cfg(feature = "pipe-sr")]
            pipe_reorder: [0u8; PIPE_SR_REORDER_LEN],
            active: ActiveProtocol::Idle,
            temperature_c: UNKNOWN_TEMPERATURE_C,
            inflater: DeviceInflater::new(),
        }
    }

    pub(crate) fn set_temperature_c(&mut self, temp_c: i8) {
        self.temperature_c = temp_c;
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active != ActiveProtocol::Idle
    }

    pub(crate) fn is_refreshing(&self) -> bool {
        match self.active {
            ActiveProtocol::Direct => self.receiver.phase() == DirectReceivePhase::Refreshing,
            ActiveProtocol::Pipe => self.pipe_receiver.phase() == PipeReceivePhase::Refreshing,
            ActiveProtocol::Idle => false,
        }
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

    pub(crate) fn baseline_state(&self) -> DisplayedBaselineState {
        match self.active {
            ActiveProtocol::Pipe => self.pipe_receiver.baseline_state(),
            ActiveProtocol::Direct | ActiveProtocol::Idle => self.receiver.baseline_state(),
        }
    }

    #[cfg(kani)]
    pub(crate) fn committed_etag(&self) -> Option<u32> {
        self.baseline_state().known_u32()
    }

    pub(crate) fn sync_baseline_state(&mut self, state: DisplayedBaselineState) {
        self.receiver.set_baseline_state(state);
        self.pipe_receiver.set_baseline_state(state);
    }

    #[cfg(kani)]
    pub(crate) fn sync_committed_etag(&mut self, etag: Option<u32>) {
        self.sync_baseline_state(DisplayedBaselineState::from_option(etag));
    }

    /// Explicitly abort any active transfer and return the multiplexer to `Idle`.
    pub(crate) fn abort(&mut self) {
        self.reset();
    }

    /// Sole reset point for receivers, `inflater`, and `ActiveProtocol`.
    fn reset(&mut self) {
        let active = self.active;
        self.receiver.reset();
        self.pipe_receiver.reset();
        match active {
            ActiveProtocol::Direct => self
                .pipe_receiver
                .set_baseline_state(self.receiver.baseline_state()),
            ActiveProtocol::Pipe => self
                .receiver
                .set_baseline_state(self.pipe_receiver.baseline_state()),
            ActiveProtocol::Idle => {}
        }
        self.inflater.reset();
        self.active = ActiveProtocol::Idle;
    }

    fn mark_active_updating(&mut self, prior: DisplayedBaselineState) {
        let stashed_prior = match prior.known_etag() {
            Some(nz) => DisplayedBaselineState::Known(nz),
            None => DisplayedBaselineState::Unknown,
        };
        match self.active {
            ActiveProtocol::Direct => {
                self.receiver
                    .set_baseline_state(DisplayedBaselineState::Updating);
                self.pipe_receiver.set_baseline_state(stashed_prior);
            }
            ActiveProtocol::Pipe => {
                self.pipe_receiver
                    .set_baseline_state(DisplayedBaselineState::Updating);
                self.receiver.set_baseline_state(stashed_prior);
            }
            ActiveProtocol::Idle => {}
        }
    }

    fn encode_busy_reply(request: &[u8]) -> Result<DeviceReply, DeviceError> {
        let mut reply_buf = [0u8; 4];
        let len = crate::command_dispatch::encode_busy_upload_nack(request, &mut reply_buf);
        if len == 0 {
            return Err(DeviceError::InvalidRequest);
        }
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
        prior_baseline: DisplayedBaselineState,
        replaced_prior: bool,
    ) -> Result<DeviceReply, DeviceError> {
        let mut begin_frame_pending = false;
        let mut refresh_pending = false;
        let mut refresh_mode = RefreshMode::Full;
        let mut partial_rect = None;
        let mut abort_pending = replaced_prior;
        let mut data_offset = None;
        let mut pipe_ooo = false;
        let mut pipe_dup = false;

        match outcome.event {
            PipeReceiveEvent::Started { .. } => {
                self.active = ActiveProtocol::Pipe;
                self.mark_active_updating(prior_baseline);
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
            abort_pending = abort_pending || self.active == ActiveProtocol::Pipe;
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
        prior_baseline: DisplayedBaselineState,
        replaced_prior: bool,
    ) -> Result<DeviceReply, DeviceError> {
        let mut begin_frame_pending = false;
        let mut refresh_pending = false;
        let mut refresh_mode = RefreshMode::Full;
        let mut partial_rect = None;
        let mut abort_pending = replaced_prior;
        let mut data_offset = None;

        match outcome.event {
            DirectReceiveEvent::Started { .. } => {
                self.active = ActiveProtocol::Direct;
                self.mark_active_updating(prior_baseline);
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
            abort_pending = abort_pending || self.active == ActiveProtocol::Direct;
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
    /// - Malformed `0x0085` headers return `FF 85 <code> <mode>` without mutating any
    ///   active transfer (`R10` / `R11`).
    /// - While `Refreshing` (physical panel busy), rejects with `OD_ERR_DRIVE_PANEL_BUSY`.
    /// - While `Receiving` from the same owner (`allow_same_owner_replace == true`),
    ///   aborts the prior in-flight transfer, resets scratch/inflater, and admits the
    ///   replacement (`R11`), setting `reply.abort_pending = true`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_drive_write(
        &mut self,
        request: &[u8],
        config_blob: &[u8],
        temperature_c: i8,
        capacity: usize,
        sequence_scratch: Option<&mut [u8]>,
        allow_same_owner_replace: bool,
    ) -> Result<(DeviceReply, usize), DeviceError> {
        let (config, initial_data, initial_offset) =
            match drive_admission::decode_drive_write_start(request)? {
                DecodedDriveStart::Valid {
                    config,
                    initial_data,
                    initial_offset,
                } => (config, initial_data, initial_offset),
                DecodedDriveStart::Malformed { mode, code } => {
                    return drive_admission::drive_start_nack(u32::from(code), mode, request.len());
                }
            };

        // Run pure wire-flag preflight BEFORE touching any active transfer (`R11` / `R13`).
        let is_pipelined = config.flags & (wire::DRIVE_WRITE_FLAG_PIPELINED as u8) != 0;
        if let Err(code) = config.preflight_wire_flags(is_pipelined) {
            return drive_admission::drive_start_nack(u32::from(code), config.mode, request.len());
        }

        let mut replaced_prior = false;
        if self.active != ActiveProtocol::Idle {
            if !allow_same_owner_replace || self.is_refreshing() {
                return drive_admission::drive_start_nack(
                    wire::OD_ERR_DRIVE_PANEL_BUSY,
                    config.mode,
                    request.len(),
                );
            }
            self.reset();
            replaced_prior = true;
        }

        let prior_baseline = self.baseline_state();
        let admitted = match drive_admission::admit_drive_write_start(
            config,
            initial_data,
            initial_offset,
            request.len(),
            config_blob,
            prior_baseline,
            temperature_c,
            capacity,
            &mut self.inflater,
            sequence_scratch,
        )? {
            DriveAdmissionOutcome::Rejected(mut reply, offset) => {
                reply.abort_pending = replaced_prior;
                return Ok((reply, offset));
            }
            DriveAdmissionOutcome::Admitted(admitted) => admitted,
        };

        if admitted.is_pipelined {
            return self.begin_drive_pipelined(
                &admitted,
                request.len(),
                prior_baseline,
                replaced_prior,
            );
        }
        self.begin_drive_direct(&admitted, prior_baseline, replaced_prior)
    }

    fn build_drive_start_reply(
        reply_bytes: &[u8],
        started: bool,
        abort_pending: bool,
        admitted: &crate::drive_admission::AdmittedDriveStart,
    ) -> Result<DeviceReply, DeviceError> {
        let mut reply =
            DeviceReply::with_lifecycle(reply_bytes, started, false, abort_pending, false, None)?;
        reply.partial_rect = admitted.rect();
        reply.skip_old_plane = admitted.skip_old_plane;
        if started {
            reply.drive_mode = Some(admitted.config.mode);
            reply.active_display = Some(admitted.panel_display);
        }
        Ok(reply)
    }

    fn begin_drive_pipelined(
        &mut self,
        admitted: &crate::drive_admission::AdmittedDriveStart,
        request_len: usize,
        prior_baseline: DisplayedBaselineState,
        replaced_prior: bool,
    ) -> Result<(DeviceReply, usize), DeviceError> {
        let mut reply_buf = [0u8; MAX_DEVICE_REPLY_LEN];
        let outcome = self
            .pipe_receiver
            .begin_drive_pipelined(
                admitted.config,
                admitted.passes,
                admitted.expected_bytes,
                admitted.temperature_c,
                &mut self.inflater,
                &mut reply_buf,
            )
            .map_err(Self::map_pipe_error)?;

        let started = matches!(outcome.event, PipeReceiveEvent::Started { .. });
        if started {
            self.active = ActiveProtocol::Pipe;
            self.mark_active_updating(prior_baseline);
        }
        if self.pipe_receiver.phase() == PipeReceivePhase::Failed {
            self.reset();
        }
        let reply = Self::build_drive_start_reply(
            &reply_buf[..outcome.reply_len],
            started,
            replaced_prior,
            admitted,
        )?;
        Ok((reply, request_len))
    }

    fn begin_drive_direct(
        &mut self,
        admitted: &crate::drive_admission::AdmittedDriveStart,
        prior_baseline: DisplayedBaselineState,
        replaced_prior: bool,
    ) -> Result<(DeviceReply, usize), DeviceError> {
        let mut reply_buf = [0u8; MAX_DEVICE_REPLY_LEN];
        let outcome = self
            .receiver
            .begin_drive_write(
                admitted.config,
                admitted.passes,
                admitted.expected_bytes,
                admitted.temperature_c,
                &mut self.inflater,
                &mut reply_buf,
            )
            .map_err(Self::map_direct_error)?;

        let started = matches!(outcome.event, DirectReceiveEvent::Started { .. });
        if started {
            self.active = ActiveProtocol::Direct;
            self.mark_active_updating(prior_baseline);
        } else if matches!(outcome.event, DirectReceiveEvent::Rejected { .. })
            && self.receiver.phase() == DirectReceivePhase::Failed
        {
            self.reset();
        }
        let reply = Self::build_drive_start_reply(
            &reply_buf[..outcome.reply_len],
            started,
            replaced_prior,
            admitted,
        )?;
        Ok((reply, admitted.initial_offset))
    }

    /// Begin a `CMD_DIRECT_WRITE_START` (`0x0070`) or `CMD_PARTIAL_WRITE_START` (`0x0076`)
    /// header without streaming inline payload yet.
    ///
    /// - While `Refreshing` (or `allow_same_owner_replace == false`), rejects with `Busy`.
    /// - While `Receiving` with `allow_same_owner_replace == true`, validates the header first;
    ///   if valid, aborts the prior in-flight transfer and admits the replacement (`R11`).
    pub(crate) fn start_direct_or_partial(
        &mut self,
        request: &[u8],
        allow_same_owner_replace: bool,
    ) -> Result<(DeviceReply, usize), DeviceError> {
        let (&prefix, rest) = request.split_first().ok_or(DeviceError::InvalidRequest)?;
        let (&_op_byte, _) = rest.split_first().ok_or(DeviceError::InvalidRequest)?;
        if prefix != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Err(DeviceError::InvalidRequest);
        }

        let mut replaced_prior = false;
        if self.active != ActiveProtocol::Idle {
            if !allow_same_owner_replace || self.is_refreshing() {
                return Ok((Self::encode_busy_reply(request)?, request.len()));
            }
            // Validate replacement header before disturbing the active transfer (`R11`).
            if !matches!(
                od_proto::command::CommandDecoder::decode_direct(request),
                Ok(od_proto::command::Command::DirectWriteStart(_)
                    | od_proto::command::Command::PartialWriteStart { .. })
            ) {
                return Ok((Self::encode_busy_reply(request)?, request.len()));
            }
            self.reset();
            replaced_prior = true;
        }

        let prior_baseline = self.baseline_state();
        let mut reply_buf = [0u8; MAX_DEVICE_REPLY_LEN];
        let (outcome, initial_offset) = self
            .receiver
            .begin_start_header(request, &mut self.inflater, &mut reply_buf)
            .map_err(Self::map_direct_error)?;

        let mut begin_frame_pending = false;
        let mut partial_rect = None;
        if let DirectReceiveEvent::Started { .. } = outcome.event {
            self.active = ActiveProtocol::Direct;
            self.mark_active_updating(prior_baseline);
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
            replaced_prior,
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

    fn is_valid_replacement_start(request: &[u8], is_pipe: bool) -> bool {
        if is_pipe {
            matches!(
                od_proto::command::CommandDecoder::decode_pipe(request),
                Ok(od_proto::command::Command::PipeWriteStart(_))
            )
        } else {
            matches!(
                od_proto::command::CommandDecoder::decode_direct(request),
                Ok(od_proto::command::Command::DirectWriteStart(_)
                    | od_proto::command::Command::PartialWriteStart { .. })
            )
        }
    }

    pub(crate) fn handle_request_with_fallible_sink(
        &mut self,
        request: &[u8],
        allow_same_owner_replace: bool,
        sink: impl FnMut(u32, &[u8]) -> Result<(), ()>,
    ) -> Result<DeviceReply, DeviceError> {
        let (_op_byte, is_pipe) = self.classify_request(request)?;
        let mut replaced_prior = false;
        if self.active != ActiveProtocol::Idle && crate::is_upload_start_frame(request) {
            if !allow_same_owner_replace
                || self.is_refreshing()
                || !Self::is_valid_replacement_start(request, is_pipe)
            {
                return Self::encode_busy_reply(request);
            }
            self.reset();
            replaced_prior = true;
        }
        let prior_baseline = self.baseline_state();
        let mut reply_buf = [0u8; MAX_DEVICE_REPLY_LEN];

        if is_pipe {
            if self.active == ActiveProtocol::Direct {
                return Self::encode_busy_reply(request);
            }
            #[cfg(feature = "pipe-sr")]
            let reorder: &mut [u8] = &mut self.pipe_reorder;
            #[cfg(not(feature = "pipe-sr"))]
            let reorder: &mut [u8] = &mut [];
            let outcome = self
                .pipe_receiver
                .handle_frame(request, &mut self.inflater, reorder, &mut reply_buf, sink)
                .map_err(Self::map_pipe_error)?;
            return self.finish_pipe_outcome(outcome, &reply_buf, prior_baseline, replaced_prior);
        }

        if self.active == ActiveProtocol::Pipe {
            return Self::encode_busy_reply(request);
        }

        let outcome = self
            .receiver
            .handle_frame(request, &mut self.inflater, &mut reply_buf, sink)
            .map_err(Self::map_direct_error)?;
        self.finish_direct_outcome(outcome, &reply_buf, prior_baseline, replaced_prior)
    }

    pub(crate) async fn handle_request_with_async_sink<E, F>(
        &mut self,
        request: &[u8],
        allow_same_owner_replace: bool,
        chunk_buf: &mut [u8],
        sink: F,
    ) -> Result<DeviceReply, DeviceError>
    where
        F: core::ops::AsyncFnMut(u32, &[u8]) -> Result<(), E>,
    {
        let (_op_byte, is_pipe) = self.classify_request(request)?;
        let mut replaced_prior = false;
        if self.active != ActiveProtocol::Idle && crate::is_upload_start_frame(request) {
            if !allow_same_owner_replace
                || self.is_refreshing()
                || !Self::is_valid_replacement_start(request, is_pipe)
            {
                return Self::encode_busy_reply(request);
            }
            self.reset();
            replaced_prior = true;
        }
        let prior_baseline = self.baseline_state();
        let mut reply_buf = [0u8; MAX_DEVICE_REPLY_LEN];

        if is_pipe {
            if self.active == ActiveProtocol::Direct {
                return Self::encode_busy_reply(request);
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
            return self.finish_pipe_outcome(outcome, &reply_buf, prior_baseline, replaced_prior);
        }

        if self.active == ActiveProtocol::Pipe {
            return Self::encode_busy_reply(request);
        }

        let outcome = self
            .receiver
            .handle_frame_async(request, &mut self.inflater, &mut reply_buf, chunk_buf, sink)
            .await
            .map_err(Self::map_direct_error)?;
        self.finish_direct_outcome(outcome, &reply_buf, prior_baseline, replaced_prior)
    }

    pub(crate) fn complete_refresh_outcome(
        &mut self,
        outcome_kind: RefreshOutcome,
    ) -> Result<DeviceReply, DeviceError> {
        let mut reply_buf = [0u8; MAX_DEVICE_REPLY_LEN];
        let success = matches!(outcome_kind, RefreshOutcome::Completed);
        match self.active {
            ActiveProtocol::Direct => {
                let prior = self.pipe_receiver.baseline_state();
                let outcome = match outcome_kind {
                    RefreshOutcome::Completed => self
                        .receiver
                        .complete_refresh(true, &mut reply_buf)
                        .map_err(Self::map_direct_error)?,
                    RefreshOutcome::FailedAfterPanelMutation => self
                        .receiver
                        .complete_refresh(false, &mut reply_buf)
                        .map_err(Self::map_direct_error)?,
                    RefreshOutcome::RejectedBeforePanelMutation => self
                        .receiver
                        .complete_refresh_rejected_before_mutation(prior, &mut reply_buf)
                        .map_err(Self::map_direct_error)?,
                };
                self.pipe_receiver
                    .set_baseline_state(self.receiver.baseline_state());
                self.reset();
                DeviceReply::from_slice(&reply_buf[..outcome.reply_len], false, success, None)
            }
            ActiveProtocol::Pipe => {
                let prior = self.receiver.baseline_state();
                let outcome = match outcome_kind {
                    RefreshOutcome::Completed => self
                        .pipe_receiver
                        .complete_refresh(true, &mut reply_buf)
                        .map_err(Self::map_pipe_error)?,
                    RefreshOutcome::FailedAfterPanelMutation => self
                        .pipe_receiver
                        .complete_refresh(false, &mut reply_buf)
                        .map_err(Self::map_pipe_error)?,
                    RefreshOutcome::RejectedBeforePanelMutation => self
                        .pipe_receiver
                        .complete_refresh_rejected_before_mutation(prior, &mut reply_buf)
                        .map_err(Self::map_pipe_error)?,
                };
                self.receiver
                    .set_baseline_state(self.pipe_receiver.baseline_state());
                self.reset();
                DeviceReply::from_slice(&reply_buf[..outcome.reply_len], false, success, None)
            }
            ActiveProtocol::Idle => Err(DeviceError::InvalidRequest),
        }
    }

    pub(crate) fn complete_refresh(&mut self, success: bool) -> Result<DeviceReply, DeviceError> {
        let kind = if success {
            RefreshOutcome::Completed
        } else {
            RefreshOutcome::FailedAfterPanelMutation
        };
        self.complete_refresh_outcome(kind)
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
    pub fn validate_display(
        display: DisplayConfiguration,
    ) -> Result<ValidatedDisplay, DeviceError> {
        TransferMux::validate(display, CAPACITY)
    }

    pub fn from_validated(validated: ValidatedDisplay) -> Self {
        Self {
            mux: TransferMux::from_validated(validated),
        }
    }

    pub fn new(display: DisplayConfiguration) -> Result<Self, DeviceError> {
        Ok(Self::from_validated(Self::validate_display(display)?))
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
        let temp_c = self.mux.temperature_c;
        self.mux.start_drive_write(
            request,
            config_blob,
            temp_c,
            CAPACITY,
            sequence_scratch,
            true,
        )
    }

    /// Processes `CMD_DIRECT_WRITE_START` (`0x0070`) or `CMD_PARTIAL_WRITE_START` (`0x0076`)
    /// without streaming any inline `initial_zlib` / `initial_stream` bytes yet, returning
    /// `(reply, initial_offset)`. Callers must run `begin_frame` before calling
    /// [`Self::feed_initial_drive_data_streaming`] on `&request[initial_offset..]`.
    pub fn handle_direct_or_partial_start(
        &mut self,
        request: &[u8],
    ) -> Result<(DeviceReply, usize), DeviceError> {
        self.mux.start_direct_or_partial(request, true)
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
        self.mux
            .handle_request_with_fallible_sink(request, true, sink)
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
            .handle_request_with_async_sink(request, true, chunk_buf, sink)
            .await
    }

    /// Complete the pending display refresh with a typed [`RefreshOutcome`].
    pub fn complete_refresh_outcome(
        &mut self,
        outcome: RefreshOutcome,
    ) -> Result<DeviceReply, DeviceError> {
        self.mux.complete_refresh_outcome(outcome)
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
        nack[2] = if drive_code == wire::OD_ERR_DRIVE_PANEL_BUSY as u8 {
            wire::OD_ERR_PANEL_BUSY as u8
        } else {
            od_proto::direct::PartialNack::Stream.to_wire()
        };
        3
    } else if drive_code == wire::OD_ERR_DRIVE_PANEL_BUSY as u8 {
        nack[2] = wire::OD_ERR_PANEL_BUSY as u8;
        3
    } else {
        2
    };
    DeviceReply::from_slice(&nack[..len], false, false, None)
}

/// Cross-transport displayed panel baseline cell (`T11`, `OD-203` `R02`).
///
/// Tracks the full [`DisplayedBaselineState`] (`Unknown | Known(NonZeroU32) | Updating`)
/// so admitting a `START` on route A immediately transitions the shared baseline to
/// `Updating`, and abort/failure/disconnect transitions it to `Unknown` — preventing
/// stale ETag resurrection across transports.
pub struct SharedCommittedEtag {
    state: core::sync::atomic::AtomicU8,
    etag: core::sync::atomic::AtomicU32,
}

const SHARED_BASELINE_UNKNOWN: u8 = 0;
const SHARED_BASELINE_KNOWN: u8 = 1;
const SHARED_BASELINE_UPDATING: u8 = 2;

impl SharedCommittedEtag {
    pub const fn new() -> Self {
        Self {
            state: core::sync::atomic::AtomicU8::new(SHARED_BASELINE_UNKNOWN),
            etag: core::sync::atomic::AtomicU32::new(0),
        }
    }

    pub fn load_state(&self) -> DisplayedBaselineState {
        match self.state.load(core::sync::atomic::Ordering::Acquire) {
            SHARED_BASELINE_KNOWN => {
                let raw = self.etag.load(core::sync::atomic::Ordering::Acquire);
                match NonZeroU32::new(raw) {
                    Some(nz) => DisplayedBaselineState::Known(nz),
                    None => DisplayedBaselineState::Unknown,
                }
            }
            SHARED_BASELINE_UPDATING => DisplayedBaselineState::Updating,
            _ => DisplayedBaselineState::Unknown,
        }
    }

    pub fn store_state(&self, state: DisplayedBaselineState) {
        match state {
            DisplayedBaselineState::Known(nz) => {
                self.etag
                    .store(nz.get(), core::sync::atomic::Ordering::Release);
                self.state
                    .store(SHARED_BASELINE_KNOWN, core::sync::atomic::Ordering::Release);
            }
            DisplayedBaselineState::Updating => {
                self.state.store(
                    SHARED_BASELINE_UPDATING,
                    core::sync::atomic::Ordering::Release,
                );
            }
            DisplayedBaselineState::Unknown => {
                self.state.store(
                    SHARED_BASELINE_UNKNOWN,
                    core::sync::atomic::Ordering::Release,
                );
            }
        }
    }

    pub fn load(&self) -> Option<u32> {
        self.load_state().known_u32()
    }

    pub fn store(&self, etag: Option<u32>) {
        self.store_state(DisplayedBaselineState::from_option(etag));
    }
}

impl Default for SharedCommittedEtag {
    fn default() -> Self {
        Self::new()
    }
}

/// Typed physical panel refresh outcome (`OD-203` `R14` / `§6.5`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshOutcome {
    /// Physical panel refresh succeeded; commit the transfer's proposed ETag (or `Unknown` if none).
    Completed,
    /// Controller rejected the operation **before** modifying the physical panel;
    /// restores the prior known baseline if one existed before this transfer.
    RejectedBeforePanelMutation,
    /// Physical panel refresh failed or timed out after panel mutation may have begun;
    /// displayed baseline becomes `Unknown`.
    FailedAfterPanelMutation,
}

/// Transfer-scoped linear completion permit minted when a transfer enters physical
/// refresh (`OD-203` `R14`, `G21`).
///
/// Private fields prevent callers from forging a ticket or confusing receiver instances,
/// connection generations, and transfer generations:
///
/// ```compile_fail
/// use core::num::{NonZeroU32, NonZeroU64};
/// use od_device::RefreshTicket;
/// use od_proto::obligations::TransferGen;
///
/// let _forged = RefreshTicket {
///     ticket_id: NonZeroU64::new(1).unwrap(),
///     conn_gen: NonZeroU32::new(1).unwrap(),
///     transfer_gen: TransferGen::new(1),
/// };
/// ```
///
/// Compiling twin (minted by `SharedDevice::take_refresh_ticket` and consumed by
/// `SharedDevice::complete_refresh_with_ticket`):
///
/// ```
/// use od_device::{DisplayConfiguration, RefreshOutcome, SharedDevice};
///
/// let display = DisplayConfiguration {
///     width: 16,
///     height: 8,
///     color_scheme: 0,
///     supports_partial: false,
/// };
/// let mut dev = SharedDevice::<16>::new(display).unwrap();
/// let conn = dev.connect().unwrap();
/// dev.on_request(conn, &[0x00, 0x70]).unwrap();
/// let mut data = [0u8; 18];
/// data[1] = 0x71;
/// dev.on_request(conn, &data).unwrap();
/// dev.on_request(conn, &[0x00, 0x72, 0x00, 0x11, 0x22, 0x33, 0x44]).unwrap();
/// let ticket = dev.take_refresh_ticket(conn).expect("refresh ticket");
/// let reply = dev
///     .complete_refresh_with_ticket(ticket, RefreshOutcome::Completed)
///     .unwrap();
/// assert!(reply.image_complete);
/// ```
#[must_use = "RefreshTicket must be passed to SharedDevice::complete_refresh_with_ticket or explicitly retired"]
#[derive(Debug, PartialEq, Eq)]
pub struct RefreshTicket {
    ticket_id: core::num::NonZeroU64,
    conn_gen: NonZeroU32,
    transfer_gen: TransferGen,
    #[cfg(any(test, debug_assertions, kani))]
    disarmed: bool,
}

impl RefreshTicket {
    const fn new(
        ticket_id: core::num::NonZeroU64,
        conn_gen: NonZeroU32,
        transfer_gen: TransferGen,
    ) -> Self {
        Self {
            ticket_id,
            conn_gen,
            transfer_gen,
            #[cfg(any(test, debug_assertions, kani))]
            disarmed: false,
        }
    }

    pub const fn connection_gen(&self) -> u32 {
        self.conn_gen.get()
    }

    pub const fn transfer_gen(&self) -> TransferGen {
        self.transfer_gen
    }

    /// Explicitly retire an unused ticket on cancellation/teardown without completing refresh.
    pub fn retire(mut self) {
        self.disarm();
    }

    fn disarm(&mut self) {
        #[cfg(any(test, debug_assertions, kani))]
        {
            self.disarmed = true;
        }
    }
}

#[cfg(any(test, debug_assertions, kani))]
impl Drop for RefreshTicket {
    fn drop(&mut self) {
        assert!(
            self.disarmed,
            "RefreshTicket dropped without complete_refresh_with_ticket() or retire()"
        );
    }
}

/// Routes multiple transport connections to one display receiver.
///
/// Each live connection must receive a distinct generation from the transport,
/// and each admitted transfer attempt receives its own monotonic `transfer_gen`.
/// The owner is released explicitly on disconnect, abort, inactivity expiry, or
/// after a complete upload.
struct ActiveTransferLease {
    conn_gen: NonZeroU32,
    transfer_gen: TransferGen,
    timer: ArmedTimerGuard,
}

impl ActiveTransferLease {
    const fn new(conn_gen: NonZeroU32, transfer_gen: TransferGen, timer: ArmedTimerGuard) -> Self {
        Self {
            conn_gen,
            transfer_gen,
            timer,
        }
    }

    fn release(self) {
        self.timer.disarm();
    }
}

/// Race-free 64-bit monotonic allocator over a pair of 32-bit atomics guarded by
/// a 32-bit atomic lock (used on 32-bit targets without 64-bit atomics such as
/// `thumbv7em-none-eabihf`, and unit-tested directly on host).
#[cfg(any(test, all(not(target_has_atomic = "64"), target_has_atomic = "32")))]
fn alloc_u64_from_atomic_pair(
    lock: &core::sync::atomic::AtomicU32,
    lo_cell: &core::sync::atomic::AtomicU32,
    hi_cell: &core::sync::atomic::AtomicU32,
) -> core::num::NonZeroU64 {
    use core::sync::atomic::Ordering;

    while lock
        .compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }

    let lo = lo_cell.load(Ordering::Relaxed);
    let hi = hi_cell.load(Ordering::Relaxed);
    let cur = (u64::from(hi) << 32) | u64::from(lo);
    let Some(next) = cur.checked_add(1) else {
        lock.store(0, Ordering::Release);
        panic!("SharedDevice instance_id exhausted");
    };
    lo_cell.store(next as u32, Ordering::Relaxed);
    hi_cell.store((next >> 32) as u32, Ordering::Relaxed);
    lock.store(0, Ordering::Release);

    let Some(nz) = core::num::NonZeroU64::new(cur) else {
        panic!("SharedDevice instance_id exhausted");
    };
    nz
}

/// Allocate a strictly monotonic, non-wrapping 64-bit identifier used for both
/// [`SharedDevice`] receiver identities and per-issuance [`RefreshTicket`] IDs
/// so tickets from destroyed instances or wrapped `u32` transfer generations
/// can never collide (`OD-203` `R14`).
fn next_non_zero_u64() -> core::num::NonZeroU64 {
    #[cfg(target_has_atomic = "64")]
    {
        static NEXT_NON_ZERO_U64: core::sync::atomic::AtomicU64 =
            core::sync::atomic::AtomicU64::new(1);

        let mut cur = NEXT_NON_ZERO_U64.load(core::sync::atomic::Ordering::Relaxed);
        loop {
            let Some(next) = cur.checked_add(1) else {
                panic!("SharedDevice monotonic u64 id exhausted");
            };
            match NEXT_NON_ZERO_U64.compare_exchange_weak(
                cur,
                next,
                core::sync::atomic::Ordering::Relaxed,
                core::sync::atomic::Ordering::Relaxed,
            ) {
                Ok(id) => {
                    let Some(nz) = core::num::NonZeroU64::new(id) else {
                        panic!("SharedDevice monotonic u64 id exhausted");
                    };
                    return nz;
                }
                Err(observed) => cur = observed,
            }
        }
    }

    #[cfg(all(not(target_has_atomic = "64"), target_has_atomic = "32"))]
    {
        static LOCK: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        static NEXT_LO: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);
        static NEXT_HI: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        alloc_u64_from_atomic_pair(&LOCK, &NEXT_LO, &NEXT_HI)
    }

    #[cfg(not(target_has_atomic = "32"))]
    {
        static NEXT_LO: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);
        static NEXT_HI: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

        let lo = NEXT_LO.load(core::sync::atomic::Ordering::Relaxed);
        let hi = NEXT_HI.load(core::sync::atomic::Ordering::Relaxed);
        let cur = (u64::from(hi) << 32) | u64::from(lo);
        let Some(next) = cur.checked_add(1) else {
            panic!("SharedDevice monotonic u64 id exhausted");
        };
        NEXT_LO.store(next as u32, core::sync::atomic::Ordering::Relaxed);
        NEXT_HI.store((next >> 32) as u32, core::sync::atomic::Ordering::Relaxed);
        let Some(nz) = core::num::NonZeroU64::new(cur) else {
            panic!("SharedDevice monotonic u64 id exhausted");
        };
        nz
    }
}

pub struct SharedDevice<const CAPACITY: usize> {
    core: DeviceCore<CAPACITY>,
    owner_lease: LeaseSlot<ActiveTransferLease>,
    issued_refresh_ticket_id: Option<core::num::NonZeroU64>,
    next_generation: TransferGen,
    next_transfer_gen: TransferGen,
    connections: [Option<NonZeroU32>; 4],
    shared_etag: Option<&'static SharedCommittedEtag>,
}

impl<const CAPACITY: usize> Drop for SharedDevice<CAPACITY> {
    fn drop(&mut self) {
        if let Some(lease) = self.owner_lease.take() {
            lease.release();
        }
    }
}

impl<const CAPACITY: usize> SharedDevice<CAPACITY> {
    pub fn validate_display(
        display: DisplayConfiguration,
    ) -> Result<ValidatedDisplay, DeviceError> {
        DeviceCore::<CAPACITY>::validate_display(display)
    }

    pub fn from_validated(validated: ValidatedDisplay) -> Self {
        Self {
            core: DeviceCore::from_validated(validated),
            owner_lease: LeaseSlot::empty(),
            issued_refresh_ticket_id: None,
            next_generation: TransferGen::new(0),
            next_transfer_gen: TransferGen::new(0),
            connections: [None; 4],
            shared_etag: None,
        }
    }

    pub fn new(display: DisplayConfiguration) -> Result<Self, DeviceError> {
        Ok(Self::from_validated(Self::validate_display(display)?))
    }

    /// Attach a shared cross-transport ETag cell in place without moving `Self` by value.
    pub fn set_shared_etag(&mut self, shared: &'static SharedCommittedEtag) {
        self.shared_etag = Some(shared);
        self.sync_etag_from_shared();
    }

    /// Attach a shared cross-transport ETag cell so concurrent transports
    /// (BLE + Thread/Wi-Fi) driving the same physical panel stay synchronized (`T11`).
    pub fn with_shared_etag(mut self, shared: &'static SharedCommittedEtag) -> Self {
        self.set_shared_etag(shared);
        self
    }

    pub fn baseline_state(&self) -> DisplayedBaselineState {
        self.core.mux.baseline_state()
    }

    /// Invalidate the committed display baseline (`DisplayedBaselineState::Unknown`)
    /// when idle (e.g., after `CMD_CONFIG_CLEAR` resets device config).
    pub fn invalidate_baseline(&mut self) {
        if !self.is_upload_active() {
            self.core
                .mux
                .sync_baseline_state(DisplayedBaselineState::Unknown);
            self.publish_baseline_to_shared();
        }
    }

    fn sync_etag_from_shared(&mut self) {
        if let Some(shared) = self.shared_etag {
            self.core.mux.sync_baseline_state(shared.load_state());
        }
    }

    fn publish_baseline_to_shared(&self) {
        if let Some(shared) = self.shared_etag {
            shared.store_state(self.core.mux.baseline_state());
        }
    }

    fn next_transfer_generation(&mut self) -> TransferGen {
        let next = self.next_transfer_gen.get().wrapping_add(1).max(1);
        let gen = TransferGen::new(next);
        self.next_transfer_gen = gen;
        gen
    }

    fn is_connected(&self, generation: u32) -> bool {
        NonZeroU32::new(generation).is_some_and(|g| self.connections.contains(&Some(g)))
    }

    #[cfg(kani)]
    fn owner_generation(&self) -> Option<TransferGen> {
        self.owner_lease
            .as_ref()
            .map(|lease| TransferGen::new(lease.conn_gen.get()))
    }

    fn is_owner(&self, generation: u32) -> bool {
        NonZeroU32::new(generation).is_some_and(|g| {
            self.owner_lease
                .as_ref()
                .is_some_and(|lease| lease.conn_gen.get() == g.get())
        })
    }

    fn is_other_owner(&self, generation: u32) -> bool {
        self.owner_lease
            .as_ref()
            .is_some_and(|lease| lease.conn_gen.get() != generation)
    }

    fn sync_owner_after_core_step(&mut self, generation: u32, replaced_prior: bool) {
        let Some(gen_nz) = NonZeroU32::new(generation) else {
            return;
        };
        if self.is_owner(gen_nz.get()) && !self.core.is_active() {
            if let Some(lease) = self.owner_lease.take() {
                lease.release();
            }
            self.issued_refresh_ticket_id = None;
            self.publish_baseline_to_shared();
        } else if self.core.is_active() && (!self.owner_lease.is_occupied() || replaced_prior) {
            if let Some(old_lease) = self.owner_lease.take() {
                old_lease.release();
            }
            self.issued_refresh_ticket_id = None;
            let transfer_gen = self.next_transfer_generation();
            let _ = self.owner_lease.install(ActiveTransferLease::new(
                gen_nz,
                transfer_gen,
                ArmedTimerGuard::arm_backstop(0),
            ));
            self.publish_baseline_to_shared();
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
            .get()
            .checked_add(1)
            .ok_or(DeviceError::GenerationExhausted)?;
        let gen_nz = NonZeroU32::new(generation).ok_or(DeviceError::GenerationExhausted)?;
        self.next_generation = TransferGen::new(generation);
        *slot = Some(gen_nz);
        Ok(generation)
    }

    pub fn has_pending_sack(&self, generation: u32) -> bool {
        self.is_owner(generation) && self.core.has_pending_sack()
    }

    pub fn is_upload_active(&self) -> bool {
        self.owner_lease.is_occupied()
    }

    /// Borrow the shared inflater for a mutually exclusive protocol phase
    /// (such as Unified BLE OTA). Returns `None` while a display upload owns it.
    pub fn inflater_mut(&mut self) -> Option<&mut impl DirectInflater> {
        if self.owner_lease.is_occupied() {
            return None;
        }
        self.core.mux.inflater_mut_when_idle()
    }

    pub fn is_upload_compressed(&self) -> bool {
        self.owner_lease.is_occupied() && self.core.mux.is_compressed_active()
    }

    /// Negotiated pipelined `ack_every` cadence when a pipe upload is active,
    /// or `None` for non-pipelined / idle states.
    pub fn pipe_ack_every(&self) -> Option<u8> {
        if self.owner_lease.is_occupied() {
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
        let (&_command, _) = rest.split_first().ok_or(DeviceError::InvalidRequest)?;
        if prefix != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Err(DeviceError::InvalidRequest);
        }
        if self.is_other_owner(generation) {
            return TransferMux::encode_busy_reply(request);
        }
        if !self.owner_lease.is_occupied() {
            self.sync_etag_from_shared();
        }
        let result = self.core.on_request_with_fallible_sink(request, sink)?;
        self.sync_owner_after_core_step(generation, result.abort_pending);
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
        let (&_command, _) = rest.split_first().ok_or(DeviceError::InvalidRequest)?;
        if prefix != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Err(DeviceError::InvalidRequest);
        }
        if self.is_other_owner(generation) {
            return TransferMux::encode_busy_reply(request);
        }
        if !self.owner_lease.is_occupied() {
            self.sync_etag_from_shared();
        }
        let result = self
            .core
            .mux
            .handle_request_with_async_sink(request, true, chunk_buf, sink)
            .await?;
        self.sync_owner_after_core_step(generation, result.abort_pending);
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

        let (reply, initial_offset) = if is_drive {
            self.handle_drive_write_start_with_scratch_and_temp(
                generation,
                request,
                config_blob,
                temp_c,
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
            // Clear after executing `sink.abort()` here so callers (e.g. BLE/TCP
            // upload loops) do NOT double-abort the replacement transfer (`OD-203`).
            outcome.reply.abort_pending = false;
        }
        if !outcome.reply.begin_frame_pending {
            return Ok(Some(outcome));
        }

        // Apply temperature & mode to the display sink ONLY after ownership, lease,
        // and header/mode admission have all succeeded (`OD-203` `R13`, `G20`).
        self.set_temperature_c(temp_c);
        sink.set_temperature_c(temp_c);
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
        let temp_c = self.core.mux.temperature_c;
        self.handle_drive_write_start_with_scratch_and_temp(
            generation,
            request,
            config_blob,
            temp_c,
            sequence_scratch,
        )
    }

    pub fn handle_drive_write_start_with_scratch_and_temp(
        &mut self,
        generation: u32,
        request: &[u8],
        config_blob: &[u8],
        temp_c: i8,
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
        if !self.owner_lease.is_occupied() {
            self.sync_etag_from_shared();
        }
        let (reply, offset) = self.core.mux.start_drive_write(
            request,
            config_blob,
            temp_c,
            CAPACITY,
            sequence_scratch,
            true,
        )?;
        self.sync_owner_after_core_step(generation, reply.abort_pending);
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
        let (&_command, _) = rest.split_first().ok_or(DeviceError::InvalidRequest)?;
        if prefix != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Err(DeviceError::InvalidRequest);
        }
        if self.is_other_owner(generation) {
            return Ok((TransferMux::encode_busy_reply(request)?, request.len()));
        }
        if !self.owner_lease.is_occupied() {
            self.sync_etag_from_shared();
        }
        let (reply, offset) = self.core.handle_direct_or_partial_start(request)?;
        self.sync_owner_after_core_step(generation, reply.abort_pending);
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
            self.issued_refresh_ticket_id = None;
            if let Some(lease) = self.owner_lease.take() {
                lease.release();
            }
            self.publish_baseline_to_shared();
        }
        res
    }

    /// Mint the single transfer-scoped [`RefreshTicket`] for `generation`'s active
    /// transfer once it has entered the `Refreshing` phase (`OD-203` `R14`).
    ///
    /// Returns `None` if `generation` is not the active owner, the transfer is not
    /// in `Refreshing`, or a ticket was already minted for this transfer attempt.
    pub fn take_refresh_ticket(&mut self, generation: u32) -> Option<RefreshTicket> {
        if !self.is_connected(generation)
            || !self.core.mux.is_refreshing()
            || self.issued_refresh_ticket_id.is_some()
        {
            return None;
        }
        let lease = self.owner_lease.as_ref()?;
        if lease.conn_gen.get() != generation {
            return None;
        }
        let ticket_id = next_non_zero_u64();
        self.issued_refresh_ticket_id = Some(ticket_id);
        Some(RefreshTicket::new(
            ticket_id,
            lease.conn_gen,
            lease.transfer_gen,
        ))
    }

    /// Complete the transfer identified by `ticket` with a typed [`RefreshOutcome`],
    /// fencing delayed completions across same-connection transfer replacements,
    /// `u32` `transfer_gen` wraparound, and independent [`SharedDevice`] instances
    /// (`OD-203` `R14`, `G21`).
    pub fn complete_refresh_with_ticket(
        &mut self,
        mut ticket: RefreshTicket,
        outcome: RefreshOutcome,
    ) -> Result<DeviceReply, DeviceError> {
        let ticket_id = ticket.ticket_id;
        let conn_gen = ticket.conn_gen;
        let transfer_gen = ticket.transfer_gen;
        ticket.disarm();

        if self.issued_refresh_ticket_id != Some(ticket_id) {
            return Err(DeviceError::InvalidRequest);
        }
        if !self.is_connected(conn_gen.get()) {
            return Err(DeviceError::RetiredConnection);
        }
        let matches_active = self
            .owner_lease
            .as_ref()
            .is_some_and(|lease| lease.conn_gen == conn_gen && lease.transfer_gen == transfer_gen);
        if !matches_active {
            return Err(DeviceError::InvalidRequest);
        }
        let reply = self.core.complete_refresh_outcome(outcome)?;
        self.publish_baseline_to_shared();
        self.issued_refresh_ticket_id = None;
        if let Some(lease) = self.owner_lease.take() {
            lease.release();
        }
        Ok(reply)
    }

    /// Complete the owning connection's pending refresh and release ownership.
    ///
    /// Prefer [`Self::take_refresh_ticket`] + [`Self::complete_refresh_with_ticket`]
    /// for attempt-fenced completions with typed [`RefreshOutcome`].
    pub fn complete_refresh(
        &mut self,
        generation: u32,
        success: bool,
    ) -> Result<DeviceReply, DeviceError> {
        if !self.is_connected(generation) {
            return Err(DeviceError::RetiredConnection);
        }
        let Some(lease) = self.owner_lease.as_ref() else {
            return Err(DeviceError::InvalidRequest);
        };
        if lease.conn_gen.get() != generation || self.issued_refresh_ticket_id.is_some() {
            return Err(DeviceError::InvalidRequest);
        }
        let outcome = if success {
            RefreshOutcome::Completed
        } else {
            RefreshOutcome::FailedAfterPanelMutation
        };
        let reply = self.core.complete_refresh_outcome(outcome)?;
        self.publish_baseline_to_shared();
        self.issued_refresh_ticket_id = None;
        if let Some(lease) = self.owner_lease.take() {
            lease.release();
        }
        Ok(reply)
    }

    /// Discard an owner's incomplete upload state and invalidate the displayed
    /// baseline (`Updating -> Unknown`, `OD-203` `R02`).
    /// Returns whether this connection owned an upload. The caller must also
    /// abort or recover any panel-side staging for that connection.
    pub fn abort_upload(&mut self, generation: u32) -> bool {
        if !self.is_owner(generation) {
            return false;
        }
        self.core.abort();
        self.publish_baseline_to_shared();
        self.issued_refresh_ticket_id = None;
        if let Some(lease) = self.owner_lease.take() {
            lease.release();
        }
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
mod tests;

#[cfg(test)]
mod refresh_ticket_tests {
    use super::*;

    fn test_display() -> DisplayConfiguration {
        DisplayConfiguration {
            width: 16,
            height: 8,
            color_scheme: 0,
            supports_partial: false,
        }
    }

    fn advance_to_refreshing(dev: &mut SharedDevice<16>, conn: u32, etag: [u8; 4]) {
        let start = dev.on_request(conn, &[0x00, 0x70]).unwrap();
        assert!(start.begin_frame_pending);
        let mut data = [0u8; 18];
        data[1] = 0x71;
        dev.on_request(conn, &data).unwrap();
        let end_frame = [0x00, 0x72, 0x00, etag[0], etag[1], etag[2], etag[3]];
        let end = dev.on_request(conn, &end_frame).unwrap();
        assert!(end.refresh_pending);
    }

    #[test]
    fn cross_instance_refresh_ticket_is_rejected_without_corrupting_receiver_b() {
        let mut dev_a = SharedDevice::<16>::new(test_display()).unwrap();
        let mut dev_b = SharedDevice::<16>::new(test_display()).unwrap();

        let conn_a = dev_a.connect().unwrap();
        let conn_b = dev_b.connect().unwrap();
        assert_eq!(conn_a, 1);
        assert_eq!(conn_b, 1);

        advance_to_refreshing(&mut dev_a, conn_a, [0xAA, 0xAA, 0xAA, 0xAA]);
        advance_to_refreshing(&mut dev_b, conn_b, [0xBB, 0xBB, 0xBB, 0xBB]);
        assert_eq!(dev_b.baseline_state(), DisplayedBaselineState::Updating);

        // Mint ticket from A at (conn_gen=1, transfer_gen=1) and pass it to B at (1, 1).
        let ticket_a = dev_a.take_refresh_ticket(conn_a).unwrap();
        assert_eq!(ticket_a.connection_gen(), 1);
        assert_eq!(ticket_a.transfer_gen(), TransferGen::new(1));

        let err = dev_b
            .complete_refresh_with_ticket(ticket_a, RefreshOutcome::Completed)
            .unwrap_err();
        assert_eq!(err, DeviceError::InvalidRequest);

        // B's ownership, refreshing state, and Updating baseline must remain intact!
        assert!(dev_b.is_upload_active());
        assert_eq!(dev_b.baseline_state(), DisplayedBaselineState::Updating);

        // B can still mint and complete its own ticket cleanly.
        let ticket_b = dev_b.take_refresh_ticket(conn_b).unwrap();
        let done_b = dev_b
            .complete_refresh_with_ticket(ticket_b, RefreshOutcome::Completed)
            .unwrap();
        assert!(done_b.image_complete);
        assert!(!dev_b.is_upload_active());
        assert_eq!(
            dev_b.baseline_state(),
            DisplayedBaselineState::Known(NonZeroU32::new(0xBBBB_BBBB).unwrap())
        );
    }

    #[test]
    fn ticket_from_destroyed_receiver_is_rejected_by_reconstructed_receiver() {
        let ticket_old = {
            let mut old_dev = SharedDevice::<16>::new(test_display()).unwrap();
            let conn = old_dev.connect().unwrap();
            advance_to_refreshing(&mut old_dev, conn, [0x11, 0x22, 0x33, 0x44]);
            old_dev.take_refresh_ticket(conn).unwrap()
        };

        let mut new_dev = SharedDevice::<16>::new(test_display()).unwrap();
        let conn = new_dev.connect().unwrap();
        advance_to_refreshing(&mut new_dev, conn, [0x55, 0x66, 0x77, 0x88]);

        let err = new_dev
            .complete_refresh_with_ticket(ticket_old, RefreshOutcome::Completed)
            .unwrap_err();
        assert_eq!(err, DeviceError::InvalidRequest);
        assert!(new_dev.is_upload_active());
        assert_eq!(new_dev.baseline_state(), DisplayedBaselineState::Updating);

        let ticket_new = new_dev.take_refresh_ticket(conn).unwrap();
        let done = new_dev
            .complete_refresh_with_ticket(ticket_new, RefreshOutcome::Completed)
            .unwrap();
        assert!(done.image_complete);
        assert_eq!(
            new_dev.baseline_state(),
            DisplayedBaselineState::Known(NonZeroU32::new(0x5566_7788).unwrap())
        );
    }

    #[test]
    fn instance_id_does_not_wrap_after_65535_allocations() {
        // Reproduces the u16 wrap counterexample (`OD-203` `R14`):
        // 1. Construct receiver A and retain its first refresh ticket.
        let ticket_a = {
            let mut dev_a = SharedDevice::<16>::new(test_display()).unwrap();
            let conn_a = dev_a.connect().unwrap();
            advance_to_refreshing(&mut dev_a, conn_a, [0xAA, 0xAA, 0xAA, 0xAA]);
            dev_a.take_refresh_ticket(conn_a).unwrap()
        };

        // 2. Construct and discard 65,534 receivers (which wrapped NonZeroU16 back to A's ID).
        for _ in 0..65_534 {
            let dev = SharedDevice::<16>::new(test_display()).unwrap();
            core::hint::black_box(&dev);
        }

        // 3. Construct receiver B, advance to Refreshing, and mint B's own ticket.
        let mut dev_b = SharedDevice::<16>::new(test_display()).unwrap();
        let conn_b = dev_b.connect().unwrap();
        advance_to_refreshing(&mut dev_b, conn_b, [0xBB, 0xBB, 0xBB, 0xBB]);
        let ticket_b = dev_b.take_refresh_ticket(conn_b).unwrap();

        // 4. Submit A's retained stale ticket to B — must be rejected without mutating B.
        let err = dev_b
            .complete_refresh_with_ticket(ticket_a, RefreshOutcome::Completed)
            .unwrap_err();
        assert_eq!(err, DeviceError::InvalidRequest);
        assert!(dev_b.is_upload_active());
        assert_eq!(dev_b.baseline_state(), DisplayedBaselineState::Updating);

        // 5. B completes cleanly with its own ticket.
        let done = dev_b
            .complete_refresh_with_ticket(ticket_b, RefreshOutcome::Completed)
            .unwrap();
        assert!(done.image_complete);
        assert!(!dev_b.is_upload_active());
        assert_eq!(
            dev_b.baseline_state(),
            DisplayedBaselineState::Known(NonZeroU32::new(0xBBBB_BBBB).unwrap())
        );
    }

    #[test]
    fn atomic_pair_u64_allocator_carries_cleanly_across_u32_rollover() {
        use core::sync::atomic::AtomicU32;

        let lock = AtomicU32::new(0);
        let lo = AtomicU32::new(u32::MAX - 1);
        let hi = AtomicU32::new(0);

        assert_eq!(
            alloc_u64_from_atomic_pair(&lock, &lo, &hi).get(),
            0x0000_0000_FFFF_FFFE
        );
        assert_eq!(
            alloc_u64_from_atomic_pair(&lock, &lo, &hi).get(),
            0x0000_0000_FFFF_FFFF
        );
        assert_eq!(
            alloc_u64_from_atomic_pair(&lock, &lo, &hi).get(),
            0x0000_0001_0000_0000
        );
        assert_eq!(
            alloc_u64_from_atomic_pair(&lock, &lo, &hi).get(),
            0x0000_0001_0000_0001
        );
    }

    #[test]
    fn stale_refresh_ticket_is_rejected_even_after_u32_transfer_gen_wraps() {
        // Reproduces the u32 transfer_gen recycling counterexample (`OD-203` `R14`):
        // 1. Retain the first refresh ticket and abort its upload.
        let mut dev = SharedDevice::<16>::new(test_display()).unwrap();
        let conn = dev.connect().unwrap();
        advance_to_refreshing(&mut dev, conn, [0xAA, 0xAA, 0xAA, 0xAA]);
        let stale_ticket = dev.take_refresh_ticket(conn).unwrap();
        assert_eq!(stale_ticket.connection_gen(), 1);
        assert_eq!(stale_ticket.transfer_gen(), TransferGen::new(1));
        assert!(dev.abort_upload(conn));

        // 2. Simulate 4,294,967,294 additional transfers so the next transfer wraps
        //    `u32` `transfer_gen` back to `1` on the same receiver and connection.
        dev.next_transfer_gen = TransferGen::new(u32::MAX);

        // 3. Advance the new transfer to `Refreshing` and mint its ticket.
        advance_to_refreshing(&mut dev, conn, [0xBB, 0xBB, 0xBB, 0xBB]);
        let live_ticket = dev.take_refresh_ticket(conn).unwrap();
        assert_eq!(live_ticket.connection_gen(), stale_ticket.connection_gen());
        assert_eq!(live_ticket.transfer_gen(), stale_ticket.transfer_gen());
        assert_ne!(live_ticket, stale_ticket);

        // 4. Submit the original stale ticket — must be rejected without mutating baseline or ownership.
        let err = dev
            .complete_refresh_with_ticket(stale_ticket, RefreshOutcome::Completed)
            .unwrap_err();
        assert_eq!(err, DeviceError::InvalidRequest);
        assert!(dev.is_upload_active());
        assert_eq!(dev.baseline_state(), DisplayedBaselineState::Updating);

        // 5. The live ticket still completes cleanly and publishes the current transfer's baseline.
        let done = dev
            .complete_refresh_with_ticket(live_ticket, RefreshOutcome::Completed)
            .unwrap();
        assert!(done.image_complete);
        assert!(!dev.is_upload_active());
        assert_eq!(
            dev.baseline_state(),
            DisplayedBaselineState::Known(NonZeroU32::new(0xBBBB_BBBB).unwrap())
        );
    }
}

#[cfg(kani)]
mod kani_proofs;
