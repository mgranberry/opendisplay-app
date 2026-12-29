//! Unified host image upload driver over `od_proto::image_upload::ImageUpload` (`OD-115`).
//!
//! Replaces both `PipeUploadDriver` and `DirectUploadDriver` with a single thin adapter
//! owning only host clocks (`UploadDeadlines` + Pipe ACK retry deadline), bounded early-
//! notification queuing keyed by `ImageUpload::control_epoch()`, and payload buffer lifetime
//! (retaining raw bytes only when uncompressed or Direct compression-refusal fallback is possible).

use std::collections::VecDeque;

#[cfg(test)]
use od_proto::direct::TransferCapabilities;
use od_proto::direct::{DirectError, PartialNack};
#[cfg(test)]
use od_proto::drive_modes::PartialState;
use od_proto::generated::wire_constants as wire;
use od_proto::image_upload::{
    ImageUpload, ImageUploadContext, ImageUploadError, ImageUploadFailure, ImageUploadInitError,
    ImageUploadRequest, NotificationGate, PhaseTimerEffect, RandomAccessSourceState,
    UploadCompletion, UploadPoll, UploadProgress, UploadProgressUnits, UploadTimers,
};
use od_proto::obligations::TransferGen;
use od_proto::pipe::{PipeError, PipeStartNack};
use od_proto::pipe_sender::AckTimerEffect;
use od_proto::sack::SackError;
#[cfg(test)]
use od_proto::upload_policy::UpdateKind;
use od_proto::upload_policy::{
    CompressionPolicy, UploadBaseline, UploadEncoding, UploadPolicyError,
};

use super::super::state::WriteKind;
use super::super::step_plan::ResolvedUploadPlan;
use super::super::types::{FailureReason, ProgressUnits, StepResult};
#[cfg(test)]
use super::super::types::{UploadImageSpec, UploadRefreshMode};
use super::{
    compress_all, DriverDeadlineKind, DriverPoll, DriverProgress, DriverTransmit, UploadDeadlines,
};

fn classify_init_error(err: ImageUploadInitError) -> FailureReason {
    match err {
        ImageUploadInitError::Policy(UploadPolicyError::MissingBaseline) => {
            FailureReason::StaleEtag
        }
        other => FailureReason::Protocol(format!("upload policy rejected request: {other:?}")),
    }
}

fn classify_upload_error<E: core::fmt::Debug>(err: ImageUploadError<E>) -> FailureReason {
    match err {
        ImageUploadError::Direct(DirectError::AuthRequired)
        | ImageUploadError::Pipe(PipeError::AuthRequired) => {
            FailureReason::AuthFailed("protocol auth required".into())
        }
        ImageUploadError::Direct(DirectError::PartialRejected(PartialNack::EtagMismatch))
        | ImageUploadError::Pipe(PipeError::StartRejected(PipeStartNack::EtagMismatch, _))
        | ImageUploadError::Init(ImageUploadInitError::Policy(
            UploadPolicyError::MissingBaseline,
        )) => FailureReason::StaleEtag,
        ImageUploadError::Direct(DirectError::DriveRejected { err, .. })
        | ImageUploadError::Pipe(PipeError::StartRejected(PipeStartNack::Other(err), _))
            if u32::from(err) == wire::OD_ERR_DRIVE_ETAG_MISMATCH =>
        {
            FailureReason::StaleEtag
        }
        ImageUploadError::Pipe(PipeError::Sack(SackError::RetryBudgetExceeded)) => {
            FailureReason::RetryBudgetExceeded
        }
        other => FailureReason::Protocol(format!("image upload error: {other:?}")),
    }
}

fn map_progress(p: UploadProgress) -> DriverProgress {
    DriverProgress::AcceptedProgress {
        sent: u64::from(p.sent),
        acknowledged: u64::from(p.acknowledged),
        total: p.total.map(u64::from),
        units: match p.units {
            UploadProgressUnits::Bytes => ProgressUnits::Bytes,
            UploadProgressUnits::Frames => ProgressUnits::Chunks,
        },
        retries: u32::from(p.retries),
        awaiting_refresh: p.awaiting_refresh,
        compression_downgraded: p.compression_downgraded,
    }
}

/// Payload bytes transferred into [`ImageUploadDriver::start_from_plan`] on either
/// initial start (`Fresh`) or single Pipe-to-Direct fallback (`Fallback`).
pub(crate) enum UploadPreparedPayload {
    Fresh(Vec<u8>),
    Fallback {
        raw_bytes: Option<Vec<u8>>,
        compressed_bytes: Option<Vec<u8>>,
    },
}

/// Thin host adapter over [`ImageUpload`] for all transfer paths (`Pipe`, `Direct`, `Partial`,
/// and FW 3.x `drive_mode`).
pub(crate) struct ImageUploadDriver {
    engine: ImageUpload,
    source_state: RandomAccessSourceState,
    raw_bytes: Option<Vec<u8>>,
    compressed_bytes: Option<Vec<u8>>,
    early_notifications: VecDeque<(TransferGen, Vec<u8>)>,
    max_pending_notifications: usize,
    max_payload: usize,
    deadlines: UploadDeadlines,
    ack_retry_timeout_ms: u64,
    tail_flush_timeout_ms: u64,
    ack_retry_deadline_ms: Option<u64>,
}

impl ImageUploadDriver {
    /// Constructs an [`ImageUploadDriver`] from a [`ResolvedUploadPlan`] via the
    /// single `step_plan` preparation path (used by both initial start and fallback).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_from_plan(
        plan: &ResolvedUploadPlan,
        payload: UploadPreparedPayload,
        deadlines: UploadDeadlines,
        ack_retry_timeout_ms: u64,
        tail_flush_timeout_ms: u64,
        max_pending_notifications: usize,
        pipe_req_window: u8,
        pipe_req_ack_every: u8,
        max_in_flight_writes: u8,
        retain_raw_for_fallback: bool,
    ) -> Result<Self, FailureReason> {
        let baseline = plan
            .refresh_intent
            .baseline_etag()
            .map_or(UploadBaseline::None, |etag| UploadBaseline::Verified {
                etag,
            });
        let req = ImageUploadRequest {
            kind: plan.refresh_intent.update_kind(),
            width: plan.width,
            height: plan.height,
            partial_rect: plan.partial_rect,
            baseline,
            proposed_etag: plan.proposed_etag,
            compression: if plan.prefer_compression {
                CompressionPolicy::Auto
            } else {
                CompressionPolicy::ForceUncompressed
            },
            uncompressed_size: plan.uncompressed_size,
        };
        let mut ctx = ImageUploadContext::new(
            plan.capabilities,
            plan.supports_fast_refresh,
            plan.max_payload,
            plan.security,
            max_in_flight_writes,
        );
        ctx.partial_requires_full_frame = plan.partial_requires_full_frame;
        ctx.drive_mode_supports_rect = plan.drive_mode_supports_rect;
        ctx.drive_expected_passes = plan.drive_expected_passes.max(1);
        ctx.partial_wire_layout = plan.partial_wire_layout;
        ctx.partial_rect_alignment = plan.partial_rect_alignment;
        ctx.require_auth = plan.require_auth;
        ctx.pipe_req_window = pipe_req_window.max(1);
        ctx.pipe_req_ack_every = pipe_req_ack_every.max(1);

        let reject_pipelined_rect = plan.partial_rect.is_some() && plan.drive_mode_supports_rect;
        let engine = if let Some(mode) = plan.drive_mode {
            ImageUpload::new_with_drive_mode(
                req,
                mode,
                plan.drive_pipe_unsupported || reject_pipelined_rect,
                ctx,
            )
            .map_err(classify_init_error)?
        } else {
            ImageUpload::new(req, ctx).map_err(classify_init_error)?
        };

        let keep_raw = engine.needs_raw_fallback() || retain_raw_for_fallback;
        let (raw_bytes, compressed_bytes) = match payload {
            UploadPreparedPayload::Fresh(raw_taken) => {
                if engine.active_encoding() == UploadEncoding::Compressed {
                    let comp = compress_all(&raw_taken)?;
                    if keep_raw {
                        (Some(raw_taken), Some(comp))
                    } else {
                        // Non-fallback Pipe compressed transfers never downgrade to raw.
                        (None, Some(comp))
                    }
                } else {
                    (Some(raw_taken), None)
                }
            }
            UploadPreparedPayload::Fallback {
                raw_bytes,
                compressed_bytes,
            } => {
                if engine.active_encoding() == UploadEncoding::Compressed {
                    let comp = match compressed_bytes {
                        Some(c) => c,
                        None => {
                            let raw_ref = raw_bytes.as_deref().ok_or_else(|| {
                                FailureReason::Protocol(
                                    "missing raw payload for fallback compression".into(),
                                )
                            })?;
                            compress_all(raw_ref)?
                        }
                    };
                    if keep_raw {
                        (raw_bytes, Some(comp))
                    } else {
                        (None, Some(comp))
                    }
                } else {
                    let raw = raw_bytes.ok_or_else(|| {
                        FailureReason::Protocol("missing raw payload for direct fallback".into())
                    })?;
                    (Some(raw), None)
                }
            }
        };

        Ok(Self {
            engine,
            source_state: RandomAccessSourceState::new(),
            raw_bytes,
            compressed_bytes,
            early_notifications: VecDeque::new(),
            max_pending_notifications,
            max_payload: plan.max_payload,
            deadlines,
            ack_retry_timeout_ms,
            tail_flush_timeout_ms,
            ack_retry_deadline_ms: None,
        })
    }

    pub(crate) fn into_fallback_payload(self) -> UploadPreparedPayload {
        UploadPreparedPayload::Fallback {
            raw_bytes: self.raw_bytes,
            compressed_bytes: self.compressed_bytes,
        }
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start(
        now_ms: u64,
        inactivity_timeout_ms: u64,
        refresh_timeout_ms: u64,
        ack_retry_timeout_ms: u64,
        tail_flush_timeout_ms: u64,
        max_pending_notifications: usize,
        pipe_req_window: u8,
        pipe_req_ack_every: u8,
        max_in_flight_writes: u8,
        max_payload: usize,
        capabilities: TransferCapabilities,
        supports_fast_refresh: bool,
        partial_requires_full_frame: bool,
        drive_mode_supports_rect: bool,
        drive_pipe_unsupported: bool,
        partial_state: &PartialState,
        spec: &mut UploadImageSpec,
    ) -> Result<Self, FailureReason> {
        let uncompressed_size = u32::try_from(spec.frame_bytes.len())
            .map_err(|_| FailureReason::Protocol("image exceeds u32".into()))?;
        let kind = if spec.want_partial {
            UpdateKind::Partial
        } else {
            match spec.refresh_mode {
                UploadRefreshMode::Full => UpdateKind::Full,
                UploadRefreshMode::Fast => UpdateKind::Fast,
                UploadRefreshMode::Partial => UpdateKind::Partial,
            }
        };
        let baseline = partial_state
            .displayed_etag()
            .map_or(UploadBaseline::None, |etag| UploadBaseline::Verified {
                etag,
            });
        let req = ImageUploadRequest {
            kind,
            width: spec.width,
            height: spec.height,
            partial_rect: spec.partial_rect,
            baseline,
            proposed_etag: spec.new_etag,
            compression: if spec.prefer_compression {
                CompressionPolicy::Auto
            } else {
                CompressionPolicy::ForceUncompressed
            },
            uncompressed_size,
        };
        let mut ctx = ImageUploadContext::new(
            capabilities,
            supports_fast_refresh,
            max_payload,
            spec.security,
            max_in_flight_writes,
        );
        ctx.partial_requires_full_frame = partial_requires_full_frame;
        ctx.drive_mode_supports_rect = drive_mode_supports_rect;
        ctx.require_auth = spec.require_auth;
        ctx.pipe_req_window = pipe_req_window.max(1);
        ctx.pipe_req_ack_every = pipe_req_ack_every.max(1);

        let reject_pipelined_rect = spec.partial_rect.is_some() && drive_mode_supports_rect;
        let engine = if let Some(mode) = spec.drive_mode {
            ImageUpload::new_with_drive_mode(
                req,
                mode,
                drive_pipe_unsupported || reject_pipelined_rect,
                ctx,
            )
            .map_err(classify_init_error)?
        } else {
            ImageUpload::new(req, ctx).map_err(classify_init_error)?
        };

        let raw_taken = core::mem::take(&mut spec.frame_bytes);
        let (raw_bytes, compressed_bytes) =
            if engine.active_encoding() == UploadEncoding::Compressed {
                let comp = compress_all(&raw_taken)?;
                if engine.needs_raw_fallback() {
                    (Some(raw_taken), Some(comp))
                } else {
                    (None, Some(comp))
                }
            } else {
                (Some(raw_taken), None)
            };

        Ok(Self {
            engine,
            source_state: RandomAccessSourceState::new(),
            raw_bytes,
            compressed_bytes,
            early_notifications: VecDeque::new(),
            max_pending_notifications,
            max_payload,
            deadlines: UploadDeadlines::new(now_ms, inactivity_timeout_ms, refresh_timeout_ms),
            ack_retry_timeout_ms,
            tail_flush_timeout_ms,
            ack_retry_deadline_ms: None,
        })
    }

    pub(crate) fn max_concurrent_writes(&self) -> usize {
        usize::from(self.engine.max_in_flight_writes())
    }

    pub(crate) fn is_outcome_uncertain(&self) -> bool {
        self.engine.is_outcome_uncertain()
    }

    pub(crate) fn next_deadline(&self) -> Option<(u64, DriverDeadlineKind)> {
        Some(self.deadlines.next_deadline(self.ack_retry_deadline_ms))
    }

    #[cfg(test)]
    pub(super) fn compressed_len(&self) -> usize {
        self.compressed_bytes.as_ref().map_or(0, Vec::len)
    }

    fn apply_timers(&mut self, now_ms: u64, timers: UploadTimers) {
        self.ack_retry_deadline_ms = timers.ack.apply(
            self.ack_retry_deadline_ms,
            now_ms,
            self.ack_retry_timeout_ms,
            self.tail_flush_timeout_ms,
        );
        match timers.phase {
            PhaseTimerEffect::Unchanged => {}
            PhaseTimerEffect::RenewInactivity => {
                let _ = self.deadlines.renew_inactivity(now_ms);
            }
            PhaseTimerEffect::EnterRefresh => {
                let _ = self.deadlines.enter_refresh(now_ms);
            }
            PhaseTimerEffect::CancelAll => {
                self.ack_retry_deadline_ms = None;
            }
        }
    }

    fn completed_result(&self, c: UploadCompletion) -> StepResult {
        StepResult::ImageUploaded {
            route: self.engine.diagnostic_route(),
            etag: c.committed_etag,
            is_partial: self.engine.is_partial(),
            retries: u32::from(c.retries),
        }
    }

    fn map_failure<E: core::fmt::Debug>(
        &mut self,
        now_ms: u64,
        fail: ImageUploadFailure<E>,
    ) -> DriverProgress {
        self.apply_timers(now_ms, fail.timers);
        if matches!(fail.error, ImageUploadError::DrivePipeUnsupported) {
            return DriverProgress::FallbackToDirect;
        }
        DriverProgress::Failed {
            reason: classify_upload_error(fail.error),
            outcome_uncertain: fail.outcome_uncertain,
        }
    }

    fn prune_stale_early(&mut self) {
        let epoch = self.engine.control_epoch_gen();
        while let Some(&(e, _)) = self.early_notifications.front() {
            if e < epoch {
                self.early_notifications.pop_front();
            } else {
                break;
            }
        }
    }

    fn process_notification(&mut self, now_ms: u64, frame: &[u8]) -> DriverProgress {
        let res = {
            let mut bound = self
                .source_state
                .bind_slices(self.raw_bytes.as_deref(), self.compressed_bytes.as_deref());
            self.engine.on_notification(frame, &mut bound)
        };
        match res {
            Ok(ev) => {
                self.apply_timers(now_ms, ev.timers);
                self.prune_stale_early();
                if let Some(done) = ev.completed {
                    self.early_notifications.clear();
                    return DriverProgress::Completed(self.completed_result(done));
                }
                if let Some(p) = ev.progress {
                    return map_progress(p);
                }
                if ev.timers.ack != AckTimerEffect::Unchanged {
                    DriverProgress::NeedsPoll
                } else {
                    DriverProgress::None
                }
            }
            Err(fail) => self.map_failure(now_ms, fail),
        }
    }

    pub(crate) fn poll(&mut self, now_ms: u64, available_write_slots: usize) -> DriverPoll {
        if let Some(phase) = self.deadlines.expired_phase(now_ms) {
            self.ack_retry_deadline_ms = None;
            return DriverPoll {
                transmits: Vec::new(),
                next_deadline: self.next_deadline(),
                progress: DriverProgress::TimedOut {
                    phase,
                    outcome_uncertain: self.is_outcome_uncertain(),
                },
            };
        }

        let mut transmits = Vec::new();
        let mut last_progress: Option<UploadProgress> = None;
        let mut scratch = vec![0u8; self.engine.required_scratch_len()];
        let budget = available_write_slots.min(self.engine.available_write_credits());

        for _ in 0..budget.max(1) {
            let poll_res = {
                let mut bound = self
                    .source_state
                    .bind_slices(self.raw_bytes.as_deref(), self.compressed_bytes.as_deref());
                self.engine.poll_transmit(&mut bound, &mut scratch)
            };
            match poll_res {
                Ok(UploadPoll::Transmit {
                    token,
                    len,
                    timers,
                    progress,
                }) => {
                    if len > self.max_payload {
                        let fail = self
                            .engine
                            .on_transport_failure::<core::convert::Infallible>();
                        let p = self.map_failure(now_ms, fail);
                        return DriverPoll {
                            transmits,
                            next_deadline: self.next_deadline(),
                            progress: p,
                        };
                    }
                    self.apply_timers(now_ms, timers);
                    if let Some(p) = progress {
                        last_progress = Some(p);
                    }
                    transmits.push(DriverTransmit {
                        kind: WriteKind::UploadTx(token),
                        frame: scratch[..len].to_vec(),
                    });
                    if transmits.len() >= available_write_slots {
                        break;
                    }
                }
                Ok(UploadPoll::Wait(_)) | Ok(UploadPoll::Done) => break,
                Ok(UploadPoll::Complete(done)) => {
                    self.ack_retry_deadline_ms = None;
                    return DriverPoll {
                        transmits,
                        next_deadline: self.next_deadline(),
                        progress: DriverProgress::Completed(self.completed_result(done)),
                    };
                }
                Err(fail) => {
                    let p = self.map_failure(now_ms, fail);
                    return DriverPoll {
                        transmits,
                        next_deadline: self.next_deadline(),
                        progress: p,
                    };
                }
            }
        }

        DriverPoll {
            transmits,
            next_deadline: self.next_deadline(),
            progress: last_progress.map_or(DriverProgress::None, map_progress),
        }
    }

    pub(crate) fn on_write_completed(&mut self, now_ms: u64, kind: WriteKind) -> DriverProgress {
        let WriteKind::UploadTx(token) = kind else {
            return DriverProgress::None;
        };
        let ev = {
            let mut bound = self
                .source_state
                .bind_slices(self.raw_bytes.as_deref(), self.compressed_bytes.as_deref());
            self.engine.on_write_completed(token, &mut bound)
        };
        if !ev.matched {
            return DriverProgress::None;
        }
        self.apply_timers(now_ms, ev.timers);
        if let Some(done) = ev.completed {
            self.early_notifications.clear();
            return DriverProgress::Completed(self.completed_result(done));
        }

        let mut last_progress = DriverProgress::None;
        while !self.engine.is_terminal()
            && self.engine.notification_gate() == NotificationGate::Accept
        {
            self.prune_stale_early();
            let Some((_, frame)) = self.early_notifications.pop_front() else {
                break;
            };
            let p = self.process_notification(now_ms, &frame);
            if !matches!(p, DriverProgress::None) {
                if !matches!(p, DriverProgress::AcceptedProgress { .. }) {
                    return p;
                }
                last_progress = p;
            }
        }
        last_progress
    }

    pub(crate) fn on_notification(&mut self, now_ms: u64, frame: &[u8]) -> DriverProgress {
        self.prune_stale_early();
        if let NotificationGate::GateUntilWriteComplete { epoch } = self.engine.notification_gate()
        {
            if self.early_notifications.len() >= self.max_pending_notifications {
                return DriverProgress::Failed {
                    reason: FailureReason::Protocol("early notification buffer overflow".into()),
                    outcome_uncertain: self.is_outcome_uncertain(),
                };
            }
            self.early_notifications.push_back((epoch, frame.to_vec()));
            return DriverProgress::None;
        }
        self.process_notification(now_ms, frame)
    }

    pub(crate) fn on_ack_retry_timeout(&mut self, now_ms: u64) -> DriverProgress {
        if self.deadlines.expired_phase(now_ms).is_some() {
            self.ack_retry_deadline_ms = None;
            return DriverProgress::None;
        }
        if self
            .ack_retry_deadline_ms
            .is_none_or(|deadline| now_ms < deadline)
        {
            return DriverProgress::None;
        }
        match self.engine.on_ack_timeout::<core::convert::Infallible>() {
            Ok(timers) => {
                self.apply_timers(now_ms, timers);
                DriverProgress::NeedsPoll
            }
            Err(fail) => self.map_failure(now_ms, fail),
        }
    }
}
