//! Direct and 1bpp partial upload protocol session driver.

use od_proto::direct::{
    select_transfer_route, DirectError, DirectEvent, DirectRefreshMode, DriveStartConfig,
    PartialNack, PartialStartConfig, TransferCapabilities, TransferRoute,
};
use od_proto::direct_session::{
    DirectSession, DirectSessionError, DirectSessionEvent, DirectSessionState, DirectStart,
};
use od_proto::drive_modes::PartialState;
use od_proto::generated::wire_constants as wire;
use od_proto::session::{OperationId, PollResult, Session, TransportEvent};

use super::super::state::WriteKind;
use super::super::types::{
    FailureReason, ProgressUnits, StepResult, UploadImageSpec, UploadRefreshMode,
};
use super::{
    compress_all, map_session_outcome, session_deadline, to_ms, tx_buf_cap, usize_to_u64,
    validate_partial_upload_inputs, DriverDeadlineKind, DriverPoll, DriverProgress, DriverTransmit,
    SessionBuffers, UploadDeadlines, ValidatedPartialInputs, DIRECT_SCRATCH_CAP,
    DIRECT_START_BARE_LEN, DIRECT_START_COMPRESSED_HEADER_LEN, DIRECT_START_PARTIAL_HEADER_LEN,
    SESSION_REPLY_CAP,
};

fn classify_direct_session_error(err: DirectSessionError) -> FailureReason {
    match err {
        DirectSessionError::Direct(DirectError::AuthRequired) => {
            FailureReason::AuthFailed("protocol auth required".into())
        }
        DirectSessionError::Direct(DirectError::PartialRejected(PartialNack::EtagMismatch)) => {
            FailureReason::StaleEtag
        }
        other => FailureReason::Protocol(format!("direct error: {other:?}")),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirectPhase {
    StreamingData,
    EndQueued { sent: bool },
    AwaitingRefresh,
    Completed,
}

struct DirectCore {
    direct_state: Option<DirectSessionState>,
    raw_bytes: Vec<u8>,
    compressed: Option<Vec<u8>>,
    offset: usize,
    max_payload: usize,
    max_data_chunk: usize,
    is_partial: bool,
    awaiting_protocol_ack: bool,
    phase: DirectPhase,
    refresh_mode: DirectRefreshMode,
    new_etag: Option<u32>,
    deadlines: UploadDeadlines,
}

impl DirectCore {
    fn is_outcome_uncertain(&self) -> bool {
        matches!(
            self.phase,
            DirectPhase::EndQueued { sent: true } | DirectPhase::AwaitingRefresh
        )
    }

    fn next_deadline(&self) -> Option<(u64, DriverDeadlineKind)> {
        Some(self.deadlines.next_deadline(None))
    }

    fn active_bytes(&self) -> &[u8] {
        self.compressed.as_deref().unwrap_or(&self.raw_bytes)
    }

    fn renew_inactivity(&mut self, direct: &mut DirectSession<'_, '_>, now_ms: u64) {
        let dl = self.deadlines.renew_inactivity(now_ms);
        let _ = direct.extend_deadline(to_ms(now_ms), dl);
    }

    fn with_direct<R>(
        &mut self,
        session: &mut SessionBuffers,
        f: impl FnOnce(&mut DirectSession<'_, '_>, OperationId, &mut Self) -> R,
    ) -> Result<R, FailureReason> {
        let d_state = self
            .direct_state
            .take()
            .ok_or_else(|| FailureReason::Protocol("direct state missing".into()))?;
        session.with_session(|s, op| {
            let mut direct = DirectSession::resume(s, d_state)
                .map_err(|_| FailureReason::Protocol("direct resume failed".into()))?;
            let out = f(&mut direct, op, self);
            self.direct_state = Some(direct.pause());
            Ok(out)
        })?
    }

    /// Processes a notification frame, returning `(progress, stop_early_drain)`.
    fn process_frame(
        &mut self,
        session: &mut SessionBuffers,
        now_ms: u64,
        frame: &[u8],
    ) -> (DriverProgress, bool) {
        let uncertain = self.is_outcome_uncertain();
        let mut reset_control_epoch = false;
        let out = match self.with_direct(session, |direct, op, core| {
            match direct.on_event(op, to_ms(now_ms), TransportEvent::Notification(frame)) {
                Ok(DirectSessionEvent::CompressionRefused { .. }) => {
                    core.compressed = None;
                    core.offset = 0;
                    let mut scratch = [0u8; wire::BLE_CMD_HEADER_SIZE as usize];
                    if let Err(e) = direct.restart_uncompressed(to_ms(now_ms), &mut scratch) {
                        return (
                            DriverProgress::Failed {
                                reason: classify_direct_session_error(e),
                                outcome_uncertain: false,
                            },
                            true,
                        );
                    }
                    reset_control_epoch = true;
                    core.awaiting_protocol_ack = true;
                    core.renew_inactivity(direct, now_ms);
                    (
                        DriverProgress::AcceptedProgress {
                            sent: 0,
                            acknowledged: 0,
                            total: Some(usize_to_u64(core.active_bytes().len())),
                            units: ProgressUnits::Bytes,
                            retries: 0,
                            awaiting_refresh: false,
                            compression_downgraded: true,
                        },
                        // Stop draining early frames: bare START must be transmitted first.
                        true,
                    )
                }
                Ok(DirectSessionEvent::Direct(DirectEvent::Started))
                | Ok(DirectSessionEvent::Direct(DirectEvent::DriveStartAccepted(_)))
                | Ok(DirectSessionEvent::Direct(DirectEvent::DataAcked)) => {
                    core.awaiting_protocol_ack = false;
                    core.renew_inactivity(direct, now_ms);
                    (
                        DriverProgress::AcceptedProgress {
                            sent: usize_to_u64(core.offset),
                            acknowledged: usize_to_u64(core.offset),
                            total: Some(usize_to_u64(core.active_bytes().len())),
                            units: ProgressUnits::Bytes,
                            retries: 0,
                            awaiting_refresh: false,
                            compression_downgraded: false,
                        },
                        false,
                    )
                }
                Ok(DirectSessionEvent::Direct(DirectEvent::EndAcked)) => {
                    core.phase = DirectPhase::AwaitingRefresh;
                    let dl = core.deadlines.enter_refresh(now_ms);
                    let _ = direct.set_deadline(to_ms(now_ms), dl);
                    let total = usize_to_u64(core.active_bytes().len());
                    (
                        DriverProgress::AcceptedProgress {
                            sent: total,
                            acknowledged: total,
                            total: Some(total),
                            units: ProgressUnits::Bytes,
                            retries: 0,
                            awaiting_refresh: true,
                            compression_downgraded: false,
                        },
                        false,
                    )
                }
                Ok(DirectSessionEvent::Direct(DirectEvent::Complete { new_etag })) => {
                    core.phase = DirectPhase::Completed;
                    let route = if core.is_partial {
                        TransferRoute::Partial1bpp
                    } else if core.compressed.is_some() {
                        TransferRoute::DirectCompressed
                    } else {
                        TransferRoute::DirectUncompressed
                    };
                    (
                        DriverProgress::Completed(StepResult::ImageUploaded {
                            route,
                            etag: new_etag,
                            is_partial: core.is_partial,
                            retries: 0,
                        }),
                        true,
                    )
                }
                Ok(_) => (DriverProgress::None, false),
                Err(e) => (
                    DriverProgress::Failed {
                        reason: classify_direct_session_error(e),
                        outcome_uncertain: uncertain,
                    },
                    true,
                ),
            }
        }) {
            Ok(out) => out,
            Err(reason) => (
                DriverProgress::Failed {
                    reason,
                    outcome_uncertain: uncertain,
                },
                true,
            ),
        };
        if reset_control_epoch {
            session.begin_new_control_request();
        }
        out
    }
}

pub(crate) struct DirectUploadDriver {
    session: SessionBuffers,
    core: DirectCore,
}

impl DirectUploadDriver {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(
        now_ms: u64,
        inactivity_timeout_ms: u64,
        refresh_timeout_ms: u64,
        max_pending_notifications: usize,
        max_payload: usize,
        capabilities: TransferCapabilities,
        partial_state: &PartialState,
        spec: &mut UploadImageSpec,
    ) -> Result<Self, FailureReason> {
        let route = select_transfer_route(
            &TransferCapabilities {
                supports_pipe: false,
                ..capabilities
            },
            spec.want_partial,
        );
        if spec.want_partial && route != TransferRoute::Partial1bpp {
            return Err(FailureReason::Protocol(
                "partial direct upload requires 1bpp partial support".into(),
            ));
        }

        let (start, compressed, is_partial) = if let Some(mode) = spec.drive_mode {
            let refresh = match spec.refresh_mode {
                UploadRefreshMode::Full => DirectRefreshMode::Full,
                UploadRefreshMode::Fast => DirectRefreshMode::Fast,
                UploadRefreshMode::Partial => DirectRefreshMode::Partial,
            };
            let (compressed, uncompressed_size) =
                if spec.prefer_compression && capabilities.supports_compression {
                    let sz = u32::try_from(spec.frame_bytes.len())
                        .map_err(|_| FailureReason::Protocol("image exceeds u32".into()))?;
                    (Some(compress_all(&spec.frame_bytes)?), Some(sz))
                } else {
                    (None, None)
                };
            let mut flags = 0u8;
            if uncompressed_size.is_some() {
                flags |= u8::try_from(wire::DRIVE_WRITE_FLAG_COMPRESSED)
                    .map_err(|_| FailureReason::Protocol("invalid drive compressed flag".into()))?;
            }
            if spec.partial_rect.is_some() {
                flags |= u8::try_from(wire::DRIVE_WRITE_FLAG_RECT)
                    .map_err(|_| FailureReason::Protocol("invalid drive rect flag".into()))?;
            }
            let cfg = DriveStartConfig {
                mode,
                refresh,
                flags,
                reserved: 0,
                old_etag: None,
                rect: spec.partial_rect,
                uncompressed_size,
            };
            (
                DirectStart::Drive {
                    config: cfg,
                    initial_data: &[],
                },
                compressed,
                false,
            )
        } else {
            match route {
                TransferRoute::Partial1bpp => {
                    let ValidatedPartialInputs {
                        rect,
                        old_etag,
                        new_etag,
                    } = validate_partial_upload_inputs(partial_state, spec)?;
                    let cfg = PartialStartConfig {
                        flags: 0,
                        old_etag,
                        new_etag,
                        x: rect.x,
                        y: rect.y,
                        w: rect.w,
                        h: rect.h,
                        is_1bpp: true,
                    };
                    (
                        DirectStart::Partial {
                            config: cfg,
                            initial_stream: &[],
                            panel_width: spec.width,
                            panel_height: spec.height,
                        },
                        None,
                        true,
                    )
                }
                TransferRoute::DirectCompressed if spec.prefer_compression => {
                    let uncompressed_size = u32::try_from(spec.frame_bytes.len())
                        .map_err(|_| FailureReason::Protocol("image exceeds u32".into()))?;
                    let comp = compress_all(&spec.frame_bytes)?;
                    (
                        DirectStart::Compressed {
                            uncompressed_size,
                            initial_zlib: &[],
                        },
                        Some(comp),
                        false,
                    )
                }
                _ => (DirectStart::Uncompressed, None, false),
            }
        };

        let start_frame_len = match start {
            DirectStart::Compressed { initial_zlib, .. } => {
                DIRECT_START_COMPRESSED_HEADER_LEN.saturating_add(initial_zlib.len())
            }
            DirectStart::Uncompressed => DIRECT_START_BARE_LEN,
            DirectStart::Partial { initial_stream, .. } => {
                DIRECT_START_PARTIAL_HEADER_LEN.saturating_add(initial_stream.len())
            }
            DirectStart::Drive {
                config,
                initial_data,
            } => 2usize
                .saturating_add(config.header_len())
                .saturating_add(initial_data.len()),
        };
        if start_frame_len > max_payload {
            return Err(FailureReason::Protocol(
                "control frame exceeds route max_payload".into(),
            ));
        }

        let mut tx_buf = vec![0u8; tx_buf_cap(max_payload)];
        let mut reply_buf = vec![0u8; SESSION_REPLY_CAP];
        let mut scratch = [0u8; DIRECT_SCRATCH_CAP];

        let (session_state, direct_state, operation) = {
            let mut session = Session::new(&mut tx_buf, &mut reply_buf);
            let direct = session
                .start_direct(
                    start,
                    spec.security,
                    capabilities,
                    &mut scratch,
                    to_ms(now_ms),
                    session_deadline(now_ms, inactivity_timeout_ms),
                )
                .map_err(|e| FailureReason::Protocol(format!("direct start: {e:?}")))?;
            let operation = direct.operation();
            let direct_state = direct.pause();
            (session.into_state(), direct_state, operation)
        };

        let refresh_mode = match spec.refresh_mode {
            UploadRefreshMode::Full => DirectRefreshMode::Full,
            UploadRefreshMode::Fast => DirectRefreshMode::Fast,
            UploadRefreshMode::Partial => DirectRefreshMode::Partial,
        };

        let max_data_chunk = max_payload
            .saturating_sub(wire::BLE_CMD_HEADER_SIZE as usize)
            .min(spec.security.max_data_payload())
            .max(1);

        let raw_bytes = core::mem::take(&mut spec.frame_bytes);

        Ok(Self {
            session: SessionBuffers::new(
                session_state,
                tx_buf,
                reply_buf,
                operation,
                max_pending_notifications,
            ),
            core: DirectCore {
                direct_state: Some(direct_state),
                raw_bytes,
                compressed,
                offset: 0,
                max_payload,
                max_data_chunk,
                is_partial,
                awaiting_protocol_ack: true,
                phase: DirectPhase::StreamingData,
                refresh_mode,
                new_etag: spec.new_etag,
                deadlines: UploadDeadlines::new(now_ms, inactivity_timeout_ms, refresh_timeout_ms),
            },
        })
    }

    pub(crate) fn is_outcome_uncertain(&self) -> bool {
        self.core.is_outcome_uncertain()
    }

    pub(crate) fn poll(&mut self, now_ms: u64) -> DriverPoll {
        if let Some(phase) = self.core.deadlines.expired_phase(now_ms) {
            return DriverPoll {
                transmits: Vec::new(),
                next_deadline: self.core.next_deadline(),
                progress: DriverProgress::TimedOut {
                    phase,
                    outcome_uncertain: self.core.is_outcome_uncertain(),
                },
            };
        }

        let mut write_in_flight = self.session.is_write_in_flight();
        let timeout_phase = self.core.deadlines.timeout_phase();
        let mut transmits = Vec::new();

        let progress = match self.core.with_direct(&mut self.session, |direct, _, core| {
            // Strict ACK-gating: never queue next DATA or END until previous protocol ACK arrives.
            let mut sent_progress: Option<(u64, u64, u64)> = None;
            if core.phase == DirectPhase::StreamingData
                && !write_in_flight
                && !core.awaiting_protocol_ack
            {
                let mut scratch = [0u8; DIRECT_SCRATCH_CAP];
                let active_len = core.active_bytes().len();
                let prev_offset = core.offset;
                if core.offset < active_len {
                    let end = core
                        .offset
                        .saturating_add(core.max_data_chunk)
                        .min(active_len);
                    let chunk = &core.active_bytes()[core.offset..end];
                    match direct.queue_data(to_ms(now_ms), chunk, &mut scratch) {
                        Ok(()) => {
                            core.offset = end;
                            core.awaiting_protocol_ack = true;
                            sent_progress = Some((
                                usize_to_u64(core.offset),
                                usize_to_u64(prev_offset),
                                usize_to_u64(active_len),
                            ));
                        }
                        Err(e) => {
                            return DriverProgress::Failed {
                                reason: classify_direct_session_error(e),
                                outcome_uncertain: core.is_outcome_uncertain(),
                            };
                        }
                    }
                } else {
                    match direct.queue_end(
                        to_ms(now_ms),
                        Some(core.refresh_mode),
                        core.new_etag,
                        &mut scratch,
                    ) {
                        Ok(()) => {
                            core.phase = DirectPhase::EndQueued { sent: false };
                            core.awaiting_protocol_ack = true;
                        }
                        Err(e) => {
                            return DriverProgress::Failed {
                                reason: classify_direct_session_error(e),
                                outcome_uncertain: core.is_outcome_uncertain(),
                            };
                        }
                    }
                }
            }

            match direct.poll(to_ms(now_ms)) {
                PollResult::Transmit { frame, .. } => {
                    if frame.len() > core.max_payload {
                        return DriverProgress::Failed {
                            reason: FailureReason::Protocol(
                                "control frame exceeds route max_payload".into(),
                            ),
                            outcome_uncertain: core.is_outcome_uncertain(),
                        };
                    }
                    write_in_flight = true;
                    if core.phase == (DirectPhase::EndQueued { sent: false }) {
                        core.phase = DirectPhase::EndQueued { sent: true };
                    }
                    transmits.push(DriverTransmit {
                        kind: WriteKind::Control,
                        frame: frame.to_vec(),
                    });
                    if let Some((sent, acknowledged, total)) = sent_progress {
                        DriverProgress::AcceptedProgress {
                            sent,
                            acknowledged,
                            total: Some(total),
                            units: ProgressUnits::Bytes,
                            retries: 0,
                            awaiting_refresh: false,
                            compression_downgraded: false,
                        }
                    } else {
                        DriverProgress::None
                    }
                }
                PollResult::Complete { outcome, .. } => map_session_outcome(
                    outcome,
                    timeout_phase,
                    core.is_outcome_uncertain(),
                    "direct send failed",
                ),
                PollResult::Idle
                | PollResult::WaitNotification { .. }
                | PollResult::Timer { .. } => DriverProgress::None,
            }
        }) {
            Ok(p) => p,
            Err(reason) => DriverProgress::Failed {
                reason,
                outcome_uncertain: self.core.is_outcome_uncertain(),
            },
        };

        if write_in_flight {
            self.session.mark_write_in_flight();
        }
        DriverPoll {
            transmits,
            next_deadline: self.core.next_deadline(),
            progress,
        }
    }

    pub(crate) fn on_write_completed(&mut self, now_ms: u64) -> DriverProgress {
        let uncertain = self.core.is_outcome_uncertain();
        let core = &mut self.core;
        self.session
            .complete_write_and_drain(now_ms, uncertain, |session, frame| {
                core.process_frame(session, now_ms, frame)
            })
    }

    pub(crate) fn on_notification(&mut self, now_ms: u64, frame: &[u8]) -> DriverProgress {
        let uncertain = self.core.is_outcome_uncertain();
        if let Some(p) = self.session.try_buffer_early(frame, uncertain) {
            return p;
        }
        self.core.process_frame(&mut self.session, now_ms, frame).0
    }
}
