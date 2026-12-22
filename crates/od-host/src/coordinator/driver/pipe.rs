//! Pipe upload protocol session driver with pipelined DATA, SACK, and auto-commit.

use std::collections::VecDeque;

use od_proto::direct::{DirectRefreshMode, DriveStartConfig, TransferCapabilities, TransferRoute};
use od_proto::drive_modes::PartialState;
use od_proto::generated::wire_constants as wire;
use od_proto::pipe::{
    PipeDisposition, PipeError, PipeEvent, PipePartial, PipeRefreshMode, PipeStartConfig,
    PipeStartNack, PipeTransfer, PIPE_PARTIAL_EXTENSION_LEN, PIPE_START_FRAME_LEN,
};
use od_proto::sack::{FrameIndex, RetransmitPlan, SackError, MAX_SACK_WINDOW};

use super::super::state::WriteKind;
use super::super::types::{
    FailureReason, ProgressUnits, StepResult, UploadImageSpec, UploadRefreshMode,
};
use super::{
    compress_all, usize_to_u64, validate_partial_upload_inputs, DriverDeadlineKind, DriverPoll,
    DriverProgress, DriverTransmit, UploadDeadlines, ValidatedPartialInputs,
    PIPE_END_ETAG_FRAME_LEN, PIPE_END_FRAME_LEN,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PipePhase {
    Negotiating,
    StreamingData,
    EndQueued { sent: bool },
    AwaitingRefresh,
    Completed,
}

pub(crate) struct PipeUploadDriver {
    transfer: PipeTransfer,
    compressed: Vec<u8>,
    offset: usize,
    max_payload: usize,
    payload_cap: usize,
    pending_retransmits: VecDeque<FrameIndex>,
    retry_eligible_at: [Option<u64>; MAX_SACK_WINDOW],
    pending_control: Option<Vec<u8>>,
    control_write_in_flight: bool,
    early_notifications: VecDeque<Vec<u8>>,
    max_pending_notifications: usize,
    phase: PipePhase,
    is_partial: bool,
    uncompressed_full_frame: bool,
    /// Deferred `PipeEvent::Complete` held until all pipelined `PipeData` writes finish.
    pending_completion: Option<StepResult>,
    retries: u32,
    refresh_mode: PipeRefreshMode,
    new_etag: Option<u32>,
    deadlines: UploadDeadlines,
    ack_retry_timeout_ms: u64,
    tail_flush_timeout_ms: u64,
    ack_retry_deadline_ms: Option<u64>,
    /// Tracks whether a 1-frame tail-flush probe was already attempted at this
    /// `window_base`; if unacked frames still remain, the next timeout escalates
    /// to full-window unacked retransmission.
    tail_probed_base: Option<u32>,
}

impl PipeUploadDriver {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(
        now_ms: u64,
        inactivity_timeout_ms: u64,
        refresh_timeout_ms: u64,
        ack_retry_timeout_ms: u64,
        tail_flush_timeout_ms: u64,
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
        let partial = if spec.want_partial {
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
            Some(PipePartial {
                old_etag,
                x: rect.x,
                y: rect.y,
                w: rect.w,
                h: rect.h,
            })
        } else {
            None
        };

        if let Some(p) = partial {
            let valid = u32::try_from(raw_len)
                .ok()
                .is_some_and(|len_u32| p.validate_for_panel(spec.width, spec.height, len_u32));
            if !valid {
                return Err(FailureReason::Protocol(
                    "partial pipe geometry invalid for panel".into(),
                ));
            }
        }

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

        // Pipe frames default to wire::PIPE_MAX_FRAME (244) because older firmware rejects
        // client_max_frame > 244 and pipelined CMD_DRIVE_WRITE_START (0x0085) has no
        // max_frame negotiation field in its ACK (receiver caps at its transport PipeLimits).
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

        let mut transfer = PipeTransfer::new();
        let mut start_buf = [0u8; PIPE_START_FRAME_LEN + PIPE_PARTIAL_EXTENSION_LEN];
        let written = if let Some(drive_mode) = spec.drive_mode {
            if spec.want_partial {
                return Err(FailureReason::Protocol(
                    "partial pipelined drive upload is unsupported".into(),
                ));
            }
            let client_max_frame = u16::try_from(pipe_max_frame)
                .map_err(|_| FailureReason::Protocol("pipe max frame exceeds u16".into()))?;
            let drive_refresh = match spec.refresh_mode {
                UploadRefreshMode::Full => DirectRefreshMode::Full,
                UploadRefreshMode::Fast => DirectRefreshMode::Fast,
                UploadRefreshMode::Partial => DirectRefreshMode::Partial,
            };
            let drive_flags = u8::try_from(wire::DRIVE_WRITE_FLAG_PIPELINED)
                .map_err(|_| FailureReason::Protocol("drive pipelined flag out of range".into()))?
                | if use_compression {
                    u8::try_from(wire::DRIVE_WRITE_FLAG_COMPRESSED).map_err(|_| {
                        FailureReason::Protocol("drive compressed flag out of range".into())
                    })?
                } else {
                    0
                };
            let drive_cfg = DriveStartConfig {
                mode: drive_mode,
                refresh: drive_refresh,
                flags: drive_flags,
                reserved: 0,
                old_etag: None,
                rect: None,
                uncompressed_size: if use_compression {
                    Some(total_size)
                } else {
                    None
                },
            };
            transfer
                .start_drive_pipelined(drive_cfg, total_size, client_max_frame, &mut start_buf)
                .map_err(|e| FailureReason::Protocol(format!("drive pipe start: {e:?}")))?
        } else {
            transfer
                .start(config, &mut start_buf)
                .map_err(|e| FailureReason::Protocol(format!("pipe start: {e:?}")))?
        };

        let compressed = if use_compression {
            let c = compress_all(&spec.frame_bytes)?;
            // Release raw frame_bytes once compressed unless a drive_mode upload may
            // fall back to Direct 0x0085 on OD_ERR_DRIVE_UNSUPPORTED.
            if spec.drive_mode.is_none() {
                spec.frame_bytes = Vec::new();
            }
            c
        } else if spec.drive_mode.is_some() {
            spec.frame_bytes.clone()
        } else {
            core::mem::take(&mut spec.frame_bytes)
        };

        let refresh_mode = match spec.refresh_mode {
            UploadRefreshMode::Full => PipeRefreshMode::Full,
            UploadRefreshMode::Fast => PipeRefreshMode::Fast,
            UploadRefreshMode::Partial => PipeRefreshMode::Partial,
        };

        Ok(Self {
            transfer,
            compressed,
            offset: 0,
            max_payload,
            payload_cap: pipe_max_frame
                .saturating_sub(wire::PIPE_FRAME_OVERHEAD as usize)
                .max(1),
            pending_retransmits: VecDeque::new(),
            retry_eligible_at: [None; MAX_SACK_WINDOW],
            pending_control: Some(start_buf[..written].to_vec()),
            control_write_in_flight: false,
            early_notifications: VecDeque::new(),
            max_pending_notifications,
            phase: PipePhase::Negotiating,
            is_partial: spec.want_partial,
            uncompressed_full_frame: spec.drive_mode.is_none()
                && !use_compression
                && !spec.want_partial,
            pending_completion: None,
            retries: 0,
            refresh_mode,
            new_etag: spec.new_etag,
            deadlines: UploadDeadlines::new(now_ms, inactivity_timeout_ms, refresh_timeout_ms),
            ack_retry_timeout_ms,
            tail_flush_timeout_ms,
            ack_retry_deadline_ms: None,
            tail_probed_base: None,
        })
    }

    pub(crate) fn is_outcome_uncertain(&self) -> bool {
        matches!(
            self.phase,
            PipePhase::EndQueued { sent: true } | PipePhase::AwaitingRefresh
        ) || (self.uncompressed_full_frame
            && self.offset == self.compressed.len()
            && !self.compressed.is_empty())
    }

    pub(crate) fn next_deadline(&self) -> Option<(u64, DriverDeadlineKind)> {
        Some(self.deadlines.next_deadline(self.ack_retry_deadline_ms))
    }

    fn payload_range(&self, idx: FrameIndex) -> core::ops::Range<usize> {
        let start = (idx.logical() as usize).saturating_mul(self.payload_cap);
        let end = start
            .saturating_add(self.payload_cap)
            .min(self.compressed.len());
        start..end
    }

    fn acknowledged_bytes(&self) -> u64 {
        let base = self.transfer.window_base().map_or(0, FrameIndex::logical);
        usize_to_u64(
            (base as usize)
                .saturating_mul(self.payload_cap)
                .min(self.compressed.len()),
        )
    }

    fn enqueue_retransmits(&mut self, plan: RetransmitPlan) {
        for idx in plan.iter() {
            if !self.pending_retransmits.contains(&idx) {
                self.pending_retransmits.push_back(idx);
            }
        }
    }

    fn recompute_ack_retry_deadline(&mut self) {
        if !self.transfer.is_base_retry_eligible() {
            self.ack_retry_deadline_ms = None;
            return;
        }
        self.ack_retry_deadline_ms = self
            .transfer
            .window_base()
            .and_then(|base| self.retry_eligible_at[(base.logical() as usize) % MAX_SACK_WINDOW]);
    }

    fn emit_pipelined_data(
        &mut self,
        idx: FrameIndex,
        frame: &[u8],
        slots_left: &mut usize,
        transmits: &mut Vec<DriverTransmit>,
    ) {
        self.transfer.mark_data_write_submitted(idx);
        self.retry_eligible_at[(idx.logical() as usize) % MAX_SACK_WINDOW] = None;
        *slots_left -= 1;
        transmits.push(DriverTransmit {
            kind: WriteKind::PipeData(idx),
            frame: frame.to_vec(),
        });
        self.recompute_ack_retry_deadline();
    }

    fn process_frame(&mut self, now_ms: u64, frame: &[u8]) -> DriverProgress {
        let uncertain = self.is_outcome_uncertain();
        let old_base = self.transfer.window_base().map_or(0, FrameIndex::logical);
        match self.transfer.handle_frame(frame) {
            Ok(PipeEvent::Negotiated(neg)) => {
                self.phase = PipePhase::StreamingData;
                self.payload_cap = neg.effective_payload_cap.max(1);
                self.deadlines.renew_inactivity(now_ms);
                DriverProgress::AcceptedProgress {
                    sent: usize_to_u64(self.offset),
                    acknowledged: 0,
                    total: Some(usize_to_u64(self.compressed.len())),
                    units: ProgressUnits::Bytes,
                    retries: self.retries,
                    awaiting_refresh: false,
                    compression_downgraded: false,
                }
            }
            Ok(PipeEvent::Acked(sack)) => {
                for l in old_base..sack.window_base.logical() {
                    self.retry_eligible_at[(l as usize) % MAX_SACK_WINDOW] = None;
                }
                let has_retransmits = !sack.retransmit.is_empty();
                let made_progress = sack.newly_acked > 0 || sack.base_advanced > 0;
                self.enqueue_retransmits(sack.retransmit);
                if made_progress || has_retransmits {
                    let next_dl = now_ms.saturating_add(self.ack_retry_timeout_ms);
                    for slot_dl in self.retry_eligible_at.iter_mut().flatten() {
                        *slot_dl = next_dl;
                    }
                }
                self.recompute_ack_retry_deadline();
                if made_progress {
                    self.deadlines.renew_inactivity(now_ms);
                    DriverProgress::AcceptedProgress {
                        sent: usize_to_u64(self.offset),
                        acknowledged: self.acknowledged_bytes(),
                        total: Some(usize_to_u64(self.compressed.len())),
                        units: ProgressUnits::Bytes,
                        retries: self.retries,
                        awaiting_refresh: false,
                        compression_downgraded: false,
                    }
                } else if has_retransmits {
                    DriverProgress::NeedsPoll
                } else {
                    DriverProgress::None
                }
            }
            Ok(PipeEvent::EndAcked) => {
                self.phase = PipePhase::AwaitingRefresh;
                self.pending_retransmits.clear();
                self.retry_eligible_at = [None; MAX_SACK_WINDOW];
                self.ack_retry_deadline_ms = None;
                self.deadlines.enter_refresh(now_ms);
                DriverProgress::AcceptedProgress {
                    sent: usize_to_u64(self.compressed.len()),
                    acknowledged: usize_to_u64(self.compressed.len()),
                    total: Some(usize_to_u64(self.compressed.len())),
                    units: ProgressUnits::Bytes,
                    retries: self.retries,
                    awaiting_refresh: true,
                    compression_downgraded: false,
                }
            }
            Ok(PipeEvent::Complete { new_etag }) => {
                self.phase = PipePhase::Completed;
                let step_res = StepResult::ImageUploaded {
                    route: TransferRoute::Pipe,
                    etag: new_etag,
                    is_partial: self.is_partial,
                    retries: self.retries,
                };
                if self.transfer.data_writes_in_flight() > 0 {
                    self.pending_completion = Some(step_res);
                    DriverProgress::None
                } else {
                    DriverProgress::Completed(step_res)
                }
            }
            Err(PipeError::StartRejected(PipeStartNack::Other(_), PipeDisposition::Replan))
                if self.phase == PipePhase::Negotiating && !self.is_partial =>
            {
                DriverProgress::FallbackToDirect
            }
            Err(e) => DriverProgress::Failed {
                reason: classify_pipe_error(e),
                outcome_uncertain: uncertain,
            },
        }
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
        let uncertain = self.is_outcome_uncertain();
        let current_base = self.transfer.window_base().map(FrameIndex::logical);
        let use_single_tail_probe = !self.uncompressed_full_frame
            && self
                .transfer
                .tail_probe_needed(self.offset >= self.compressed.len())
            && self.tail_probed_base != current_base;
        let res = if use_single_tail_probe {
            self.tail_probed_base = current_base;
            self.transfer.timeout_retransmit()
        } else {
            self.transfer.timeout_retransmit_window()
        };
        match res {
            Ok(plan) => {
                for idx in plan.iter() {
                    self.retry_eligible_at[(idx.logical() as usize) % MAX_SACK_WINDOW] = None;
                }
                self.enqueue_retransmits(plan);
                self.recompute_ack_retry_deadline();
                DriverProgress::None
            }
            Err(PipeError::StartRejected(PipeStartNack::Other(_), PipeDisposition::Replan))
                if self.phase == PipePhase::Negotiating && !self.is_partial =>
            {
                DriverProgress::FallbackToDirect
            }
            Err(e) => DriverProgress::Failed {
                reason: classify_pipe_error(e),
                outcome_uncertain: uncertain,
            },
        }
    }

    pub(crate) fn poll(&mut self, now_ms: u64, available_write_slots: usize) -> DriverPoll {
        if let Some(phase) = self.deadlines.expired_phase(now_ms) {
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
        let mut slots_left = available_write_slots;
        let mut tx_scratch = [0u8; od_proto::pipe::PIPE_MAX_FRAME_IP as usize];

        if !self.control_write_in_flight && slots_left > 0 {
            if let Some(frame) = self.pending_control.take() {
                if frame.len() > self.max_payload {
                    return DriverPoll {
                        transmits,
                        next_deadline: self.next_deadline(),
                        progress: DriverProgress::Failed {
                            reason: FailureReason::Protocol(
                                "control frame exceeds route max_payload".into(),
                            ),
                            outcome_uncertain: self.is_outcome_uncertain(),
                        },
                    };
                }
                self.control_write_in_flight = true;
                if self.phase == (PipePhase::EndQueued { sent: false }) {
                    self.phase = PipePhase::EndQueued { sent: true };
                }
                transmits.push(DriverTransmit {
                    kind: WriteKind::Control,
                    frame,
                });
                return DriverPoll {
                    transmits,
                    next_deadline: self.next_deadline(),
                    progress: DriverProgress::None,
                };
            }
        }

        let start_offset = self.offset;
        while self.phase == PipePhase::StreamingData
            && !self.control_write_in_flight
            && slots_left > 0
        {
            if let Some(idx) = self.pending_retransmits.front().copied() {
                let is_active = self.transfer.window_base().is_some_and(|base| idx >= base);
                if !is_active {
                    self.pending_retransmits.pop_front();
                    continue;
                }
                let range = self.payload_range(idx);
                let payload = &self.compressed[range];
                match self
                    .transfer
                    .retransmit_frame(idx, payload, &mut tx_scratch)
                {
                    Ok(written) => {
                        self.pending_retransmits.pop_front();
                        self.retries += 1;
                        self.emit_pipelined_data(
                            idx,
                            &tx_scratch[..written],
                            &mut slots_left,
                            &mut transmits,
                        );
                        continue;
                    }
                    Err(e) => {
                        return DriverPoll {
                            transmits,
                            next_deadline: self.next_deadline(),
                            progress: DriverProgress::Failed {
                                reason: classify_pipe_error(e),
                                outcome_uncertain: self.is_outcome_uncertain(),
                            },
                        };
                    }
                }
            } else if self.offset < self.compressed.len() {
                let start = self.offset;
                let end = start
                    .saturating_add(self.payload_cap)
                    .min(self.compressed.len());
                let chunk = &self.compressed[start..end];
                match self.transfer.next_data_frame(chunk, &mut tx_scratch) {
                    Ok((idx, written)) => {
                        self.offset = end;
                        self.emit_pipelined_data(
                            idx,
                            &tx_scratch[..written],
                            &mut slots_left,
                            &mut transmits,
                        );
                        continue;
                    }
                    Err(PipeError::WindowFull) => break,
                    Err(e) => {
                        return DriverPoll {
                            transmits,
                            next_deadline: self.next_deadline(),
                            progress: DriverProgress::Failed {
                                reason: classify_pipe_error(e),
                                outcome_uncertain: self.is_outcome_uncertain(),
                            },
                        };
                    }
                }
            } else if self.transfer.all_acked()
                && self.pending_retransmits.is_empty()
                && self.transfer.data_writes_in_flight() == 0
            {
                if self.uncompressed_full_frame {
                    break;
                }
                let end_len = if self.new_etag.is_some() {
                    PIPE_END_ETAG_FRAME_LEN
                } else {
                    PIPE_END_FRAME_LEN
                };
                if end_len > self.max_payload {
                    return DriverPoll {
                        transmits,
                        next_deadline: self.next_deadline(),
                        progress: DriverProgress::Failed {
                            reason: FailureReason::Protocol(
                                "control frame exceeds route max_payload".into(),
                            ),
                            outcome_uncertain: self.is_outcome_uncertain(),
                        },
                    };
                }
                match self
                    .transfer
                    .encode_end(self.refresh_mode, self.new_etag, &mut tx_scratch)
                {
                    Ok(written) => {
                        self.ack_retry_deadline_ms = None;
                        self.control_write_in_flight = true;
                        self.phase = PipePhase::EndQueued { sent: true };
                        transmits.push(DriverTransmit {
                            kind: WriteKind::Control,
                            frame: tx_scratch[..written].to_vec(),
                        });
                        break;
                    }
                    Err(e) => {
                        return DriverPoll {
                            transmits,
                            next_deadline: self.next_deadline(),
                            progress: DriverProgress::Failed {
                                reason: classify_pipe_error(e),
                                outcome_uncertain: self.is_outcome_uncertain(),
                            },
                        };
                    }
                }
            }
            break;
        }

        let progress = if self.offset > start_offset {
            DriverProgress::AcceptedProgress {
                sent: usize_to_u64(self.offset),
                acknowledged: self.acknowledged_bytes(),
                total: Some(usize_to_u64(self.compressed.len())),
                units: ProgressUnits::Bytes,
                retries: self.retries,
                awaiting_refresh: false,
                compression_downgraded: false,
            }
        } else {
            DriverProgress::None
        };
        DriverPoll {
            transmits,
            next_deadline: self.next_deadline(),
            progress,
        }
    }

    pub(crate) fn on_write_completed(&mut self, now_ms: u64, kind: WriteKind) -> DriverProgress {
        if let WriteKind::PipeData(index) = kind {
            let tail_flush = !self.uncompressed_full_frame
                && self
                    .transfer
                    .tail_probe_needed(self.offset >= self.compressed.len());
            let retry_ms = if tail_flush {
                self.tail_flush_timeout_ms
            } else {
                self.ack_retry_timeout_ms
            };
            let target_deadline = now_ms.saturating_add(retry_ms);
            if self.transfer.mark_data_write_completed(index) {
                self.retry_eligible_at[(index.logical() as usize) % MAX_SACK_WINDOW] =
                    Some(target_deadline);
            }
            if tail_flush {
                for d in self.retry_eligible_at.iter_mut().flatten() {
                    *d = (*d).min(target_deadline);
                }
            }
            self.recompute_ack_retry_deadline();
            if self.transfer.data_writes_in_flight() == 0 {
                if let Some(step_res) = self.pending_completion.take() {
                    return DriverProgress::Completed(step_res);
                }
            }
            return DriverProgress::None;
        }

        self.control_write_in_flight = false;
        while let Some(frame) = self.early_notifications.pop_front() {
            let p = self.process_frame(now_ms, &frame);
            if !matches!(p, DriverProgress::None) {
                if !matches!(p, DriverProgress::AcceptedProgress { .. }) {
                    return p;
                }
                if self.early_notifications.is_empty() {
                    return p;
                }
            }
        }
        DriverProgress::None
    }

    pub(crate) fn on_notification(&mut self, now_ms: u64, frame: &[u8]) -> DriverProgress {
        if self.control_write_in_flight {
            if self.early_notifications.len() >= self.max_pending_notifications {
                return DriverProgress::Failed {
                    reason: FailureReason::Protocol("early notification buffer overflow".into()),
                    outcome_uncertain: self.is_outcome_uncertain(),
                };
            }
            self.early_notifications.push_back(frame.to_vec());
            return DriverProgress::None;
        }
        self.process_frame(now_ms, frame)
    }
}

fn classify_pipe_error(err: PipeError) -> FailureReason {
    match err {
        PipeError::AuthRequired => FailureReason::AuthFailed("protocol auth required".into()),
        PipeError::StartRejected(PipeStartNack::EtagMismatch, _) => FailureReason::StaleEtag,
        PipeError::Sack(SackError::RetryBudgetExceeded) => FailureReason::RetryBudgetExceeded,
        other => FailureReason::Protocol(format!("pipe error: {other:?}")),
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn pipe_upload_driver_drive_mode_emits_pipelined_0x0085_and_ends_with_0x0072() {
        let mut spec = UploadImageSpec {
            width: 800,
            height: 480,
            frame_bytes: vec![0xA5; 1024],
            prefer_compression: false,
            want_partial: false,
            partial_rect: None,
            new_etag: None,
            refresh_mode: UploadRefreshMode::Full,
            require_auth: false,
            security: od_proto::direct::DirectSecurity::Plaintext,
            drive_mode: Some(2),
        };
        let caps = TransferCapabilities {
            supports_pipe: true,
            supports_compression: true,
            supports_partial: true,
            is_1bpp: true,
        };
        let partial_state = PartialState::default();
        let mut driver = PipeUploadDriver::start(
            0,
            5_000,
            5_000,
            500,
            500,
            8,
            16,
            4,
            244,
            caps,
            &partial_state,
            &mut spec,
        )
        .expect("pipe drive start");

        let cmd_drive_start = u8::try_from(wire::CMD_DRIVE_WRITE_START).expect("u8");
        let flag_pipelined = u8::try_from(wire::DRIVE_WRITE_FLAG_PIPELINED).expect("u8");
        let cmd_pipe_data = u8::try_from(wire::CMD_PIPE_WRITE_DATA).expect("u8");
        let cmd_direct_end = u8::try_from(wire::CMD_DIRECT_WRITE_END).expect("u8");

        let p0 = driver.poll(0, 16);
        assert_eq!(p0.transmits.len(), 1);
        let w = &p0.transmits[0];
        assert_eq!(w.frame[0], 0x00);
        assert_eq!(w.frame[1], cmd_drive_start);
        assert_eq!(w.frame[2], 2);
        assert_eq!(w.frame[4] & flag_pipelined, 0x02);
        assert!(!driver.uncompressed_full_frame);
        driver.on_write_completed(1, w.kind);

        let p = driver.on_notification(2, &[0x00, cmd_drive_start, 2, 1, 0x7f]);
        assert!(!matches!(p, DriverProgress::Failed { .. }));

        let p1 = driver.poll(3, 16);
        assert!(!p1.transmits.is_empty());
        let mut last_seq = 0u8;
        for dw in &p1.transmits {
            assert_eq!(dw.frame[0], 0x00);
            assert_eq!(dw.frame[1], cmd_pipe_data);
            last_seq = dw.frame[2];
            driver.on_write_completed(4, dw.kind);
        }
        let ack = [0x00, cmd_pipe_data, last_seq, 0xFF, 0xFF, 0xFF, 0xFF];
        let _ = driver.on_notification(5, &ack);

        let p2 = driver.poll(6, 16);
        assert_eq!(p2.transmits.len(), 1);
        assert_eq!(&p2.transmits[0].frame[..3], &[0x00, cmd_direct_end, 0x00]);
    }

    #[test]
    fn pipe_upload_driver_drive_mode_unsupported_nack_triggers_fallback_to_direct() {
        let caps = TransferCapabilities {
            supports_pipe: true,
            supports_compression: true,
            supports_partial: false,
            is_1bpp: false,
        };
        let mut spec = UploadImageSpec {
            frame_bytes: vec![0xAA; 16],
            width: 8,
            height: 4,
            want_partial: false,
            partial_rect: None,
            new_etag: None,
            refresh_mode: UploadRefreshMode::Full,
            prefer_compression: true,
            require_auth: false,
            security: od_proto::direct::DirectSecurity::Plaintext,
            drive_mode: Some(3),
        };
        let partial_state = PartialState::default();
        let mut driver = PipeUploadDriver::start(
            0,
            5_000,
            5_000,
            500,
            500,
            8,
            16,
            4,
            244,
            caps,
            &partial_state,
            &mut spec,
        )
        .expect("pipe drive start");

        let p0 = driver.poll(0, 16);
        assert_eq!(p0.transmits.len(), 1);
        driver.on_write_completed(1, p0.transmits[0].kind);

        let cmd_drive_start = u8::try_from(wire::CMD_DRIVE_WRITE_START).expect("u8");
        let err_unsupported = u8::try_from(wire::OD_ERR_DRIVE_UNSUPPORTED).expect("u8");
        let p = driver.on_notification(2, &[0xFF, cmd_drive_start, err_unsupported, 3]);
        assert!(matches!(p, DriverProgress::FallbackToDirect));
    }
}
