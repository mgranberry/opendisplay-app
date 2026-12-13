//! Pipe upload protocol session driver with pipelined DATA, SACK, and auto-commit.

use std::collections::VecDeque;

use od_proto::direct::{TransferCapabilities, TransferRoute};
use od_proto::drive_modes::PartialState;
use od_proto::generated::wire_constants as wire;
use od_proto::pipe::{
    PipeError, PipeEvent, PipePartial, PipeRefreshMode, PipeStartConfig, PipeStartNack,
    PIPE_PARTIAL_EXTENSION_LEN, PIPE_START_FRAME_LEN,
};
use od_proto::pipe_session::{
    PipePanel, PipeSession, PipeSessionError, PipeSessionEvent, PipeSessionState,
};
use od_proto::sack::{FrameIndex, RetransmitPlan, SackError};
use od_proto::session::{OperationId, PollResult, Session, TransportEvent};

use super::super::state::WriteKind;
use super::super::types::{
    FailureReason, ProgressUnits, StepResult, UploadImageSpec, UploadRefreshMode,
};
use super::{
    compress_all, map_session_outcome, session_deadline, to_ms, tx_buf_cap, usize_to_u64,
    validate_partial_upload_inputs, DriverDeadlineKind, DriverPoll, DriverProgress, DriverTransmit,
    SessionBuffers, UploadDeadlines, ValidatedPartialInputs, PIPE_END_ETAG_FRAME_LEN,
    PIPE_END_FRAME_LEN, PIPE_START_SCRATCH_CAP, SESSION_REPLY_CAP,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PipePhase {
    Negotiating,
    StreamingData,
    EndQueued { sent: bool },
    AwaitingRefresh,
    Completed,
}

struct PipeInFlight {
    index: FrameIndex,
    range: core::ops::Range<usize>,
    pending_local_writes: usize,
    retry_eligible_at: Option<u64>,
}

struct PipeCore {
    pipe_state: Option<PipeSessionState>,
    compressed: Vec<u8>,
    offset: usize,
    max_payload: usize,
    payload_cap: usize,
    in_flight: VecDeque<PipeInFlight>,
    pending_retransmits: VecDeque<FrameIndex>,
    phase: PipePhase,
    is_partial: bool,
    uncompressed_full_frame: bool,
    /// Number of pipelined DATA transport writes currently awaiting `WriteCompleted`.
    data_writes_in_flight: usize,
    /// Deferred `PipeEvent::Complete` held until all pipelined `PipeData` writes finish.
    pending_completion: Option<StepResult>,
    acknowledged_bytes: u64,
    retries: u32,
    refresh_mode: PipeRefreshMode,
    new_etag: Option<u32>,
    deadlines: UploadDeadlines,
    ack_retry_timeout_ms: u64,
    ack_retry_deadline_ms: Option<u64>,
}

impl PipeCore {
    fn is_outcome_uncertain(&self) -> bool {
        matches!(
            self.phase,
            PipePhase::EndQueued { sent: true } | PipePhase::AwaitingRefresh
        ) || (self.uncompressed_full_frame
            && self.offset == self.compressed.len()
            && !self.compressed.is_empty())
    }

    fn next_deadline(&self) -> Option<(u64, DriverDeadlineKind)> {
        Some(self.deadlines.next_deadline(self.ack_retry_deadline_ms))
    }

    fn enqueue_retransmits(&mut self, plan: RetransmitPlan) {
        for idx in plan.iter() {
            if !self.pending_retransmits.contains(&idx) {
                self.pending_retransmits.push_back(idx);
            }
        }
    }

    fn recompute_ack_retry_deadline(&mut self) {
        // SackWindow::timeout_retransmit always probes the window base.
        // A later completion cannot make that probe eligible.
        self.ack_retry_deadline_ms = self
            .in_flight
            .front()
            .filter(|entry| entry.pending_local_writes == 0)
            .and_then(|entry| entry.retry_eligible_at);
    }

    fn emit_pipelined_data(
        &mut self,
        index: FrameIndex,
        pipe: &mut PipeSession<'_, '_>,
        op: OperationId,
        now_ms: u64,
        slots_left: &mut usize,
        transmits: &mut Vec<DriverTransmit>,
    ) {
        if let PollResult::Transmit { frame, .. } = pipe.poll(to_ms(now_ms)) {
            let frame_vec = frame.to_vec();
            let _ = pipe.on_event(op, to_ms(now_ms), TransportEvent::Sent);
            self.data_writes_in_flight += 1;
            *slots_left -= 1;
            if let Some(entry) = self.in_flight.iter_mut().find(|e| e.index == index) {
                entry.pending_local_writes += 1;
                entry.retry_eligible_at = None;
            }
            transmits.push(DriverTransmit {
                kind: WriteKind::PipeData(index),
                frame: frame_vec,
            });
            self.recompute_ack_retry_deadline();
        }
    }

    fn renew_inactivity(&mut self, pipe: &mut PipeSession<'_, '_>, now_ms: u64) {
        let dl = self.deadlines.renew_inactivity(now_ms);
        let _ = pipe.extend_deadline(to_ms(now_ms), dl);
    }

    fn with_pipe<R>(
        &mut self,
        session: &mut SessionBuffers,
        f: impl FnOnce(&mut PipeSession<'_, '_>, OperationId, &mut Self) -> R,
    ) -> Result<R, FailureReason> {
        let p_state = self
            .pipe_state
            .take()
            .ok_or_else(|| FailureReason::Protocol("pipe state missing".into()))?;
        session.with_session(|s, op| {
            let mut pipe = PipeSession::resume(s, p_state)
                .map_err(|_| FailureReason::Protocol("pipe resume failed".into()))?;
            let out = f(&mut pipe, op, self);
            self.pipe_state = Some(pipe.pause());
            Ok(out)
        })?
    }

    fn process_frame(
        &mut self,
        session: &mut SessionBuffers,
        now_ms: u64,
        frame: &[u8],
    ) -> DriverProgress {
        let uncertain = self.is_outcome_uncertain();
        match self.with_pipe(session, |pipe, op, core| {
            match pipe.on_event(op, to_ms(now_ms), TransportEvent::Notification(frame)) {
                Ok(PipeSessionEvent::Pipe(PipeEvent::Negotiated(neg))) => {
                    core.phase = PipePhase::StreamingData;
                    core.payload_cap = neg.effective_payload_cap.max(1);
                    core.renew_inactivity(pipe, now_ms);
                    DriverProgress::AcceptedProgress {
                        acknowledged: 0,
                        total: Some(usize_to_u64(core.compressed.len())),
                        units: ProgressUnits::Bytes,
                        retries: core.retries,
                        awaiting_refresh: false,
                        compression_downgraded: false,
                    }
                }
                Ok(PipeSessionEvent::Pipe(PipeEvent::Acked(sack))) => {
                    while let Some(front) = core.in_flight.front() {
                        if front.index < sack.window_base {
                            if let Some(retired) = core.in_flight.pop_front() {
                                core.acknowledged_bytes = core
                                    .acknowledged_bytes
                                    .saturating_add(usize_to_u64(retired.range.len()));
                            }
                        } else {
                            break;
                        }
                    }
                    let has_retransmits = !sack.retransmit.is_empty();
                    let made_progress = sack.newly_acked > 0 || sack.base_advanced > 0;
                    core.enqueue_retransmits(sack.retransmit);
                    if made_progress || has_retransmits {
                        let next_dl = now_ms.saturating_add(core.ack_retry_timeout_ms);
                        for entry in &mut core.in_flight {
                            if entry.pending_local_writes == 0 && entry.retry_eligible_at.is_some()
                            {
                                entry.retry_eligible_at = Some(next_dl);
                            }
                        }
                    }
                    core.recompute_ack_retry_deadline();
                    // Only real progress (newly_acked > 0 or base_advanced > 0) renews inactivity!
                    if made_progress {
                        core.renew_inactivity(pipe, now_ms);
                        DriverProgress::AcceptedProgress {
                            acknowledged: core.acknowledged_bytes,
                            total: Some(usize_to_u64(core.compressed.len())),
                            units: ProgressUnits::Bytes,
                            retries: core.retries,
                            awaiting_refresh: false,
                            compression_downgraded: false,
                        }
                    } else if has_retransmits {
                        DriverProgress::NeedsPoll
                    } else {
                        DriverProgress::None
                    }
                }
                Ok(PipeSessionEvent::Pipe(PipeEvent::EndAcked)) => {
                    core.phase = PipePhase::AwaitingRefresh;
                    core.in_flight.clear();
                    core.pending_retransmits.clear();
                    core.ack_retry_deadline_ms = None;
                    let dl = core.deadlines.enter_refresh(now_ms);
                    let _ = pipe.set_deadline(to_ms(now_ms), dl);
                    DriverProgress::AcceptedProgress {
                        acknowledged: usize_to_u64(core.compressed.len()),
                        total: Some(usize_to_u64(core.compressed.len())),
                        units: ProgressUnits::Bytes,
                        retries: core.retries,
                        awaiting_refresh: true,
                        compression_downgraded: false,
                    }
                }
                Ok(PipeSessionEvent::Pipe(PipeEvent::Complete { new_etag })) => {
                    core.phase = PipePhase::Completed;
                    let step_res = StepResult::ImageUploaded {
                        route: TransferRoute::Pipe,
                        etag: new_etag,
                        is_partial: core.is_partial,
                    };
                    if core.data_writes_in_flight > 0 {
                        core.pending_completion = Some(step_res);
                        DriverProgress::None
                    } else {
                        DriverProgress::Completed(step_res)
                    }
                }
                Ok(_) => DriverProgress::None,
                Err(e) => DriverProgress::Failed {
                    reason: classify_pipe_session_error(e),
                    outcome_uncertain: uncertain,
                },
            }
        }) {
            Ok(p) => p,
            Err(reason) => DriverProgress::Failed {
                reason,
                outcome_uncertain: uncertain,
            },
        }
    }
}

pub(crate) struct PipeUploadDriver {
    session: SessionBuffers,
    core: PipeCore,
}

impl PipeUploadDriver {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(
        now_ms: u64,
        inactivity_timeout_ms: u64,
        refresh_timeout_ms: u64,
        ack_retry_timeout_ms: u64,
        max_pending_notifications: usize,
        req_window: u8,
        req_ack_every: u8,
        max_payload: usize,
        transfer_caps: TransferCapabilities,
        partial_state: &PartialState,
        spec: &mut UploadImageSpec,
    ) -> Result<Self, FailureReason> {
        let raw_len = spec.frame_bytes.len();
        let use_compression = spec.prefer_compression && transfer_caps.supports_compression;

        let mut flags = if use_compression {
            u8::try_from(wire::PIPE_FLAG_COMPRESSED)
                .map_err(|_| FailureReason::Protocol("pipe compressed flag out of range".into()))?
        } else {
            0
        };
        let (partial, panel) = if spec.want_partial {
            if !transfer_caps.supports_partial {
                return Err(FailureReason::Protocol(
                    "partial pipe upload requires partial update capability".into(),
                ));
            }
            let ValidatedPartialInputs {
                rect,
                old_etag,
                new_etag: _,
            } = validate_partial_upload_inputs(partial_state, spec)?;
            flags |= u8::try_from(wire::PIPE_FLAG_PARTIAL)
                .map_err(|_| FailureReason::Protocol("pipe partial flag out of range".into()))?;
            (
                Some(PipePartial {
                    old_etag,
                    x: rect.x,
                    y: rect.y,
                    w: rect.w,
                    h: rect.h,
                }),
                Some(PipePanel {
                    width: spec.width,
                    height: spec.height,
                }),
            )
        } else {
            (None, None)
        };

        let start_frame_len = PIPE_START_FRAME_LEN
            + if spec.want_partial {
                PIPE_PARTIAL_EXTENSION_LEN
            } else {
                0
            };
        if start_frame_len > max_payload {
            return Err(FailureReason::Protocol(
                "control frame exceeds route max_payload".into(),
            ));
        }
        // Protocol defines Pipe START total_size as the decompressed byte total.
        let total_size = u32::try_from(raw_len)
            .map_err(|_| FailureReason::Protocol("image exceeds u32".into()))?;

        // Pipe frames are protocol-bounded by PIPE_MAX_FRAME even on higher-MTU routes (e.g. LAN).
        let pipe_max_frame = max_payload.min(wire::PIPE_MAX_FRAME as usize);
        let max_proto_window = u8::try_from(wire::PIPE_ACK_MASK_BITS).unwrap_or(32);
        let clamped_window = req_window.clamp(1, max_proto_window);
        let clamped_ack_every = req_ack_every.clamp(1, clamped_window);
        let config = PipeStartConfig {
            flags,
            req_window: clamped_window,
            req_ack_every: clamped_ack_every,
            client_max_frame: u16::try_from(pipe_max_frame)
                .map_err(|_| FailureReason::Protocol("pipe max frame exceeds u16".into()))?,
            total_size,
            partial,
        };

        let tx_cap = tx_buf_cap(pipe_max_frame);
        let mut tx_buf = vec![0u8; tx_cap];
        let mut reply_buf = vec![0u8; SESSION_REPLY_CAP];
        let mut scratch = [0u8; PIPE_START_SCRATCH_CAP];

        let (session_state, pipe_state, operation) = {
            let mut session = Session::new(&mut tx_buf, &mut reply_buf);
            let pipe = session
                .start_pipe(
                    config,
                    panel,
                    &mut scratch,
                    to_ms(now_ms),
                    session_deadline(now_ms, inactivity_timeout_ms),
                )
                .map_err(|e| FailureReason::Protocol(format!("pipe start: {e:?}")))?;
            let operation = pipe.operation();
            let pipe_state = pipe.pause();
            (session.into_state(), pipe_state, operation)
        };

        let compressed = if use_compression {
            let c = compress_all(&spec.frame_bytes)?;
            // Release raw frame_bytes once compressed; Pipe never rewinds to uncompressed.
            spec.frame_bytes = Vec::new();
            c
        } else {
            core::mem::take(&mut spec.frame_bytes)
        };

        let refresh_mode = match spec.refresh_mode {
            UploadRefreshMode::Full => PipeRefreshMode::Full,
            UploadRefreshMode::Fast => PipeRefreshMode::Fast,
            UploadRefreshMode::Partial => PipeRefreshMode::Partial,
        };

        Ok(Self {
            session: SessionBuffers::new(
                session_state,
                tx_buf,
                reply_buf,
                operation,
                max_pending_notifications,
            ),
            core: PipeCore {
                pipe_state: Some(pipe_state),
                compressed,
                offset: 0,
                max_payload,
                payload_cap: pipe_max_frame
                    .saturating_sub(wire::PIPE_FRAME_OVERHEAD as usize)
                    .max(1),
                in_flight: VecDeque::new(),
                pending_retransmits: VecDeque::new(),
                phase: PipePhase::Negotiating,
                is_partial: spec.want_partial,
                uncompressed_full_frame: !use_compression && !spec.want_partial,
                data_writes_in_flight: 0,
                pending_completion: None,
                acknowledged_bytes: 0,
                retries: 0,
                refresh_mode,
                new_etag: spec.new_etag,
                deadlines: UploadDeadlines::new(now_ms, inactivity_timeout_ms, refresh_timeout_ms),
                ack_retry_timeout_ms,
                ack_retry_deadline_ms: None,
            },
        })
    }

    pub(crate) fn is_outcome_uncertain(&self) -> bool {
        self.core.is_outcome_uncertain()
    }

    pub(crate) fn next_deadline(&self) -> Option<(u64, DriverDeadlineKind)> {
        self.core.next_deadline()
    }

    pub(crate) fn on_ack_retry_timeout(&mut self, now_ms: u64) -> DriverProgress {
        if self.core.deadlines.expired_phase(now_ms).is_some() {
            self.core.ack_retry_deadline_ms = None;
            return DriverProgress::None;
        }
        if self
            .core
            .ack_retry_deadline_ms
            .is_none_or(|deadline| now_ms < deadline)
        {
            return DriverProgress::None;
        }
        let uncertain = self.core.is_outcome_uncertain();
        match self.core.with_pipe(&mut self.session, |pipe, _, core| {
            match pipe.timeout_retransmit() {
                Ok(plan) => {
                    for idx in plan.iter() {
                        if let Some(entry) = core.in_flight.iter_mut().find(|e| e.index == idx) {
                            entry.retry_eligible_at = None;
                        }
                    }
                    core.enqueue_retransmits(plan);
                    core.recompute_ack_retry_deadline();
                    DriverProgress::None
                }
                Err(e) => DriverProgress::Failed {
                    reason: classify_pipe_session_error(e),
                    outcome_uncertain: uncertain,
                },
            }
        }) {
            Ok(p) => p,
            Err(reason) => DriverProgress::Failed {
                reason,
                outcome_uncertain: uncertain,
            },
        }
    }

    pub(crate) fn poll(&mut self, now_ms: u64, available_write_slots: usize) -> DriverPoll {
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

        let mut control_in_flight = self.session.is_write_in_flight();
        let timeout_phase = self.core.deadlines.timeout_phase();
        let mut transmits = Vec::new();
        let mut slots_left = available_write_slots;
        let mut tx_scratch = [0u8; wire::PIPE_MAX_FRAME as usize];

        let progress = match self.core.with_pipe(&mut self.session, |pipe, op, core| {
            while core.phase == PipePhase::StreamingData && !control_in_flight && slots_left > 0 {
                if let Some(&idx) = core.pending_retransmits.front() {
                    if let Some(range) = core
                        .in_flight
                        .iter()
                        .find(|e| e.index == idx)
                        .map(|e| e.range.clone())
                    {
                        let payload = &core.compressed[range];
                        match pipe.queue_retransmit(to_ms(now_ms), idx, payload, &mut tx_scratch) {
                            Ok(()) => {
                                core.pending_retransmits.pop_front();
                                core.retries += 1;
                                core.emit_pipelined_data(
                                    idx,
                                    pipe,
                                    op,
                                    now_ms,
                                    &mut slots_left,
                                    &mut transmits,
                                );
                                continue;
                            }
                            Err(e) => {
                                return DriverProgress::Failed {
                                    reason: classify_pipe_session_error(e),
                                    outcome_uncertain: core.is_outcome_uncertain(),
                                };
                            }
                        }
                    } else {
                        core.pending_retransmits.pop_front();
                        continue;
                    }
                } else if core.offset < core.compressed.len() {
                    let start = core.offset;
                    let end = start
                        .saturating_add(core.payload_cap)
                        .min(core.compressed.len());
                    let chunk = &core.compressed[start..end];
                    match pipe.queue_data(to_ms(now_ms), chunk, &mut tx_scratch) {
                        Ok(idx) => {
                            core.in_flight.push_back(PipeInFlight {
                                index: idx,
                                range: start..end,
                                pending_local_writes: 0,
                                retry_eligible_at: None,
                            });
                            core.offset = end;
                            if core.offset == core.compressed.len() {
                                pipe.finish_input();
                            }
                            core.emit_pipelined_data(
                                idx,
                                pipe,
                                op,
                                now_ms,
                                &mut slots_left,
                                &mut transmits,
                            );
                            continue;
                        }
                        Err(PipeSessionError::Pipe(PipeError::WindowFull)) => {
                            // Normal Pipe window bound reached; wait for SACK.
                            break;
                        }
                        Err(e) => {
                            return DriverProgress::Failed {
                                reason: classify_pipe_session_error(e),
                                outcome_uncertain: core.is_outcome_uncertain(),
                            };
                        }
                    }
                } else if core.in_flight.is_empty()
                    && core.pending_retransmits.is_empty()
                    && core.data_writes_in_flight == 0
                {
                    if core.uncompressed_full_frame {
                        // Uncompressed full-frame Pipe auto-commits on the device once all bytes
                        // are acknowledged; wait for automatic EndAcked/Complete without sending
                        // an explicit CMD_PIPE_WRITE_END.
                        break;
                    }
                    let end_len = if core.new_etag.is_some() {
                        PIPE_END_ETAG_FRAME_LEN
                    } else {
                        PIPE_END_FRAME_LEN
                    };
                    if end_len > core.max_payload {
                        return DriverProgress::Failed {
                            reason: FailureReason::Protocol(
                                "control frame exceeds route max_payload".into(),
                            ),
                            outcome_uncertain: core.is_outcome_uncertain(),
                        };
                    }
                    pipe.finish_input();
                    match pipe.queue_end(
                        to_ms(now_ms),
                        core.refresh_mode,
                        core.new_etag,
                        &mut tx_scratch,
                    ) {
                        Ok(()) => {
                            core.ack_retry_deadline_ms = None;
                            core.phase = PipePhase::EndQueued { sent: false };
                            break;
                        }
                        Err(e) => {
                            return DriverProgress::Failed {
                                reason: classify_pipe_session_error(e),
                                outcome_uncertain: core.is_outcome_uncertain(),
                            };
                        }
                    }
                }
                break;
            }

            // Single control-frame transmit & completion poll (START, END, or terminal outcome).
            // Never poll the session while START/END is scheduled unless a write slot is available,
            // because Session::poll offers each Scheduled transmission once (Scheduled -> Sending).
            if transmits.is_empty() {
                let waiting_to_send_control = matches!(
                    core.phase,
                    PipePhase::Negotiating | PipePhase::EndQueued { sent: false }
                );
                let can_transmit_control =
                    waiting_to_send_control && !control_in_flight && slots_left > 0;
                if !waiting_to_send_control || can_transmit_control {
                    match pipe.poll(to_ms(now_ms)) {
                        PollResult::Transmit { frame, .. } if can_transmit_control => {
                            if frame.len() > core.max_payload {
                                return DriverProgress::Failed {
                                    reason: FailureReason::Protocol(
                                        "control frame exceeds route max_payload".into(),
                                    ),
                                    outcome_uncertain: core.is_outcome_uncertain(),
                                };
                            }
                            control_in_flight = true;
                            if core.phase == (PipePhase::EndQueued { sent: false }) {
                                core.phase = PipePhase::EndQueued { sent: true };
                            }
                            transmits.push(DriverTransmit {
                                kind: WriteKind::Control,
                                frame: frame.to_vec(),
                            });
                        }
                        PollResult::Complete { outcome, .. } => {
                            return map_session_outcome(
                                outcome,
                                timeout_phase,
                                core.is_outcome_uncertain(),
                                "pipe send failed",
                            );
                        }
                        _ => {}
                    }
                }
            }

            DriverProgress::None
        }) {
            Ok(p) => p,
            Err(reason) => DriverProgress::Failed {
                reason,
                outcome_uncertain: self.core.is_outcome_uncertain(),
            },
        };

        if control_in_flight {
            self.session.mark_write_in_flight();
        }
        DriverPoll {
            transmits,
            next_deadline: self.core.next_deadline(),
            progress,
        }
    }

    pub(crate) fn on_write_completed(&mut self, now_ms: u64, kind: WriteKind) -> DriverProgress {
        if let WriteKind::PipeData(index) = kind {
            self.core.data_writes_in_flight = self.core.data_writes_in_flight.saturating_sub(1);
            if let Some(entry) = self
                .core
                .in_flight
                .iter_mut()
                .find(|entry| entry.index == index)
            {
                entry.pending_local_writes = entry.pending_local_writes.saturating_sub(1);
                if entry.pending_local_writes == 0 {
                    entry.retry_eligible_at =
                        Some(now_ms.saturating_add(self.core.ack_retry_timeout_ms));
                }
            }
            self.core.recompute_ack_retry_deadline();
            if self.core.data_writes_in_flight == 0 {
                if let Some(step_res) = self.core.pending_completion.take() {
                    return DriverProgress::Completed(step_res);
                }
            }
            return DriverProgress::None;
        }
        let uncertain = self.core.is_outcome_uncertain();
        let core = &mut self.core;
        self.session
            .complete_write_and_drain(now_ms, uncertain, |session, frame| {
                (core.process_frame(session, now_ms, frame), false)
            })
    }

    pub(crate) fn on_notification(&mut self, now_ms: u64, frame: &[u8]) -> DriverProgress {
        let uncertain = self.core.is_outcome_uncertain();
        if let Some(p) = self.session.try_buffer_early(frame, uncertain) {
            return p;
        }
        self.core.process_frame(&mut self.session, now_ms, frame)
    }
}

fn classify_pipe_session_error(err: PipeSessionError) -> FailureReason {
    match err {
        PipeSessionError::Pipe(PipeError::AuthRequired) => {
            FailureReason::AuthFailed("protocol auth required".into())
        }
        PipeSessionError::Pipe(PipeError::StartRejected(PipeStartNack::EtagMismatch, _)) => {
            FailureReason::StaleEtag
        }
        PipeSessionError::Pipe(PipeError::Sack(SackError::RetryBudgetExceeded)) => {
            FailureReason::RetryBudgetExceeded
        }
        other => FailureReason::Protocol(format!("pipe error: {other:?}")),
    }
}
