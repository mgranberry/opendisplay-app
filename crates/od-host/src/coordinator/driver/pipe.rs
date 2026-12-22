//! Host Pipe upload driver adapting the clockless `od_proto::pipe_sender::PipeSender`
//! (`OD-113`) to wall-clock `UploadDeadlines`, bounded early control notifications,
//! and coordinator `DriverProgress` reporting.

use std::collections::VecDeque;

use od_proto::direct::{DirectRefreshMode, DriveStartConfig, TransferCapabilities, TransferRoute};
use od_proto::drive_modes::PartialState;
use od_proto::generated::wire_constants as wire;
use od_proto::pipe::{
    PipeDisposition, PipeError, PipeEvent, PipePartial, PipeRefreshMode, PipeStartConfig,
    PipeStartNack, PIPE_MAX_FRAME_IP, PIPE_PARTIAL_EXTENSION_LEN, PIPE_START_FRAME_LEN,
};
use od_proto::pipe_sender::{
    AckTimerEffect, PipeSendStep, PipeSender, PipeSenderError, SliceSourceState,
};
use od_proto::sack::{FrameIndex, SackError, MAX_SACK_WINDOW};

use super::super::state::WriteKind;
use super::super::types::{
    FailureReason, ProgressUnits, StepResult, UploadImageSpec, UploadRefreshMode,
};
use super::{
    compress_all, usize_to_u64, validate_partial_upload_inputs, DriverDeadlineKind, DriverPoll,
    DriverProgress, DriverTransmit, UploadDeadlines, ValidatedPartialInputs,
};

pub(crate) struct PipeUploadDriver {
    sender: PipeSender,
    pub(super) compressed: Vec<u8>,
    source_state: SliceSourceState,
    max_payload: usize,
    payload_cap: usize,
    early_notifications: VecDeque<Vec<u8>>,
    max_pending_notifications: usize,
    is_partial: bool,
    deadlines: UploadDeadlines,
    ack_retry_timeout_ms: u64,
    tail_flush_timeout_ms: u64,
    ack_retry_deadline_ms: Option<u64>,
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
        if raw_len == 0 {
            return Err(FailureReason::Protocol("pipe start: empty image".into()));
        }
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

        let total_size = u32::try_from(raw_len)
            .map_err(|_| FailureReason::Protocol("image exceeds u32".into()))?;
        let pipe_max_frame = max_payload.min(wire::PIPE_MAX_FRAME as usize);
        let client_max_frame = u16::try_from(pipe_max_frame)
            .map_err(|_| FailureReason::Protocol("pipe max frame exceeds u16".into()))?;
        if usize::from(client_max_frame) <= wire::PIPE_FRAME_OVERHEAD as usize {
            return Err(FailureReason::Protocol(
                "pipe max_frame below frame overhead".into(),
            ));
        }

        let refresh_mode = match spec.refresh_mode {
            UploadRefreshMode::Full => PipeRefreshMode::Full,
            UploadRefreshMode::Fast => PipeRefreshMode::Fast,
            UploadRefreshMode::Partial => PipeRefreshMode::Partial,
        };

        let sender = if let Some(drive_mode) = spec.drive_mode {
            if spec.want_partial {
                return Err(FailureReason::Protocol(
                    "partial pipelined drive upload is unsupported".into(),
                ));
            }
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
            if !drive_cfg.is_valid() {
                return Err(FailureReason::Protocol("invalid drive pipe config".into()));
            }
            let start_len = 2usize.saturating_add(drive_cfg.header_len());
            if start_len > max_payload {
                return Err(FailureReason::Protocol(
                    "control frame exceeds route max_payload".into(),
                ));
            }
            PipeSender::new_drive_pipelined(
                drive_cfg,
                total_size,
                client_max_frame,
                refresh_mode,
                spec.new_etag,
                u8::try_from(MAX_SACK_WINDOW).unwrap_or(32),
            )
        } else {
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
            let max_proto_window = u8::try_from(wire::PIPE_ACK_MASK_BITS).unwrap_or(32);
            let clamped_window = req_window.clamp(1, max_proto_window);
            let clamped_ack_every = req_ack_every.clamp(1, clamped_window);
            let config = PipeStartConfig {
                flags,
                req_window: clamped_window,
                req_ack_every: clamped_ack_every,
                client_max_frame,
                total_size,
                partial,
            };
            PipeSender::new_pipe(
                config,
                refresh_mode,
                spec.new_etag,
                u8::try_from(MAX_SACK_WINDOW).unwrap_or(32),
            )
        };

        let compressed = if use_compression {
            let c = compress_all(&spec.frame_bytes)?;
            if spec.drive_mode.is_none() {
                spec.frame_bytes = Vec::new();
            }
            c
        } else if spec.drive_mode.is_some() {
            spec.frame_bytes.clone()
        } else {
            core::mem::take(&mut spec.frame_bytes)
        };

        Ok(Self {
            sender,
            compressed,
            source_state: SliceSourceState::new(),
            max_payload,
            payload_cap: pipe_max_frame
                .saturating_sub(wire::PIPE_FRAME_OVERHEAD as usize)
                .max(1),
            early_notifications: VecDeque::new(),
            max_pending_notifications,
            is_partial: spec.want_partial,
            deadlines: UploadDeadlines::new(now_ms, inactivity_timeout_ms, refresh_timeout_ms),
            ack_retry_timeout_ms,
            tail_flush_timeout_ms,
            ack_retry_deadline_ms: None,
        })
    }

    pub(crate) fn is_outcome_uncertain(&self) -> bool {
        self.sender.is_outcome_uncertain()
    }

    pub(crate) fn next_deadline(&self) -> Option<(u64, DriverDeadlineKind)> {
        Some(self.deadlines.next_deadline(self.ack_retry_deadline_ms))
    }

    fn apply_timer(&mut self, now_ms: u64, eff: AckTimerEffect) {
        self.ack_retry_deadline_ms = eff.apply(
            self.ack_retry_deadline_ms,
            now_ms,
            self.ack_retry_timeout_ms,
            self.tail_flush_timeout_ms,
        );
    }

    fn acknowledged_bytes(&self) -> u64 {
        let base = self
            .sender
            .transfer()
            .window_base()
            .map_or(0, FrameIndex::logical);
        usize_to_u64(
            (base as usize)
                .saturating_mul(self.payload_cap)
                .min(self.compressed.len()),
        )
    }

    fn completed_result(&self, etag: Option<u32>) -> StepResult {
        StepResult::ImageUploaded {
            route: TransferRoute::Pipe,
            etag,
            is_partial: self.is_partial,
            retries: self.sender.retransmitted_frames(),
        }
    }

    fn process_frame(&mut self, now_ms: u64, frame: &[u8]) -> DriverProgress {
        let uncertain = self.is_outcome_uncertain();
        let was_negotiating = self.sender.negotiated().is_none();
        let res = {
            let mut bound = self.source_state.bind(&self.compressed);
            self.sender.on_frame(frame, &mut bound)
        };
        match res {
            Ok((ev, timer)) => {
                self.apply_timer(now_ms, timer);
                match ev {
                    PipeEvent::Negotiated(neg) => {
                        self.payload_cap = neg.effective_payload_cap.max(1);
                        self.deadlines.renew_inactivity(now_ms);
                        DriverProgress::AcceptedProgress {
                            sent: usize_to_u64(self.source_state.cursor()),
                            acknowledged: 0,
                            total: Some(usize_to_u64(self.compressed.len())),
                            units: ProgressUnits::Bytes,
                            retries: self.sender.retransmitted_frames(),
                            awaiting_refresh: false,
                            compression_downgraded: false,
                        }
                    }
                    PipeEvent::Acked(sack) => {
                        let has_retransmits = !sack.retransmit.is_empty();
                        let made_progress = sack.newly_acked > 0 || sack.base_advanced > 0;
                        if made_progress {
                            self.deadlines.renew_inactivity(now_ms);
                            DriverProgress::AcceptedProgress {
                                sent: usize_to_u64(self.source_state.cursor()),
                                acknowledged: self.acknowledged_bytes(),
                                total: Some(usize_to_u64(self.compressed.len())),
                                units: ProgressUnits::Bytes,
                                retries: self.sender.retransmitted_frames(),
                                awaiting_refresh: false,
                                compression_downgraded: false,
                            }
                        } else if has_retransmits {
                            DriverProgress::NeedsPoll
                        } else {
                            DriverProgress::None
                        }
                    }
                    PipeEvent::EndAcked => {
                        self.deadlines.enter_refresh(now_ms);
                        DriverProgress::AcceptedProgress {
                            sent: usize_to_u64(self.compressed.len()),
                            acknowledged: usize_to_u64(self.compressed.len()),
                            total: Some(usize_to_u64(self.compressed.len())),
                            units: ProgressUnits::Bytes,
                            retries: self.sender.retransmitted_frames(),
                            awaiting_refresh: true,
                            compression_downgraded: false,
                        }
                    }
                    PipeEvent::Complete { new_etag } => {
                        if self.sender.data_writes_in_flight() > 0 {
                            DriverProgress::None
                        } else {
                            DriverProgress::Completed(self.completed_result(new_etag))
                        }
                    }
                }
            }
            Err(PipeSenderError::Pipe(PipeError::StartRejected(
                PipeStartNack::Other(_),
                PipeDisposition::Replan,
            ))) if was_negotiating && !self.is_partial => DriverProgress::FallbackToDirect,
            Err(PipeSenderError::Pipe(e)) => {
                self.ack_retry_deadline_ms = None;
                DriverProgress::Failed {
                    reason: classify_pipe_error(e),
                    outcome_uncertain: uncertain,
                }
            }
            Err(other) => {
                self.ack_retry_deadline_ms = None;
                DriverProgress::Failed {
                    reason: FailureReason::Protocol(format!("pipe sender error: {other:?}")),
                    outcome_uncertain: uncertain,
                }
            }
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
        let was_negotiating = self.sender.negotiated().is_none();
        match self
            .sender
            .on_ack_timeout::<core::convert::Infallible>(true)
        {
            Ok(timer) => {
                self.apply_timer(now_ms, timer);
                DriverProgress::None
            }
            Err(PipeSenderError::Pipe(PipeError::StartRejected(
                PipeStartNack::Other(_),
                PipeDisposition::Replan,
            ))) if was_negotiating && !self.is_partial => DriverProgress::FallbackToDirect,
            Err(PipeSenderError::Pipe(e)) => {
                self.ack_retry_deadline_ms = None;
                DriverProgress::Failed {
                    reason: classify_pipe_error(e),
                    outcome_uncertain: uncertain,
                }
            }
            Err(other) => {
                self.ack_retry_deadline_ms = None;
                DriverProgress::Failed {
                    reason: FailureReason::Protocol(format!("pipe timeout error: {other:?}")),
                    outcome_uncertain: uncertain,
                }
            }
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
        let mut tx_scratch = [0u8; PIPE_MAX_FRAME_IP as usize];
        let start_cursor = self.source_state.cursor();

        while slots_left > 0 {
            let uncertain_before = self.is_outcome_uncertain();
            let poll_res = {
                let mut bound = self.source_state.bind(&self.compressed);
                self.sender.poll_tx(&mut bound, &mut tx_scratch)
            };
            let poll = match poll_res {
                Ok(p) => p,
                Err(PipeSenderError::Pipe(e)) => {
                    self.ack_retry_deadline_ms = None;
                    return DriverPoll {
                        transmits,
                        next_deadline: self.next_deadline(),
                        progress: DriverProgress::Failed {
                            reason: classify_pipe_error(e),
                            outcome_uncertain: uncertain_before,
                        },
                    };
                }
                Err(other) => {
                    self.ack_retry_deadline_ms = None;
                    return DriverPoll {
                        transmits,
                        next_deadline: self.next_deadline(),
                        progress: DriverProgress::Failed {
                            reason: FailureReason::Protocol(format!("pipe poll error: {other:?}")),
                            outcome_uncertain: uncertain_before,
                        },
                    };
                }
            };
            self.apply_timer(now_ms, poll.timer);
            match poll.step {
                PipeSendStep::TransmitStart { tx_id, len }
                | PipeSendStep::TransmitEnd { tx_id, len } => {
                    if len > self.max_payload {
                        let _ = self.sender.on_transport_failure();
                        self.ack_retry_deadline_ms = None;
                        return DriverPoll {
                            transmits,
                            next_deadline: self.next_deadline(),
                            progress: DriverProgress::Failed {
                                reason: FailureReason::Protocol(
                                    "control frame exceeds route max_payload".into(),
                                ),
                                outcome_uncertain: uncertain_before,
                            },
                        };
                    }
                    transmits.push(DriverTransmit {
                        kind: WriteKind::PipeTx(tx_id),
                        frame: tx_scratch[..len].to_vec(),
                    });
                    return DriverPoll {
                        transmits,
                        next_deadline: self.next_deadline(),
                        progress: DriverProgress::None,
                    };
                }
                PipeSendStep::TransmitData { tx_id, len, .. } => {
                    slots_left -= 1;
                    transmits.push(DriverTransmit {
                        kind: WriteKind::PipeTx(tx_id),
                        frame: tx_scratch[..len].to_vec(),
                    });
                }
                PipeSendStep::Wait(_) => break,
                PipeSendStep::Complete { etag } => {
                    return DriverPoll {
                        transmits,
                        next_deadline: self.next_deadline(),
                        progress: DriverProgress::Completed(self.completed_result(etag)),
                    };
                }
            }
        }

        let progress = if self.source_state.cursor() > start_cursor {
            DriverProgress::AcceptedProgress {
                sent: usize_to_u64(self.source_state.cursor()),
                acknowledged: self.acknowledged_bytes(),
                total: Some(usize_to_u64(self.compressed.len())),
                units: ProgressUnits::Bytes,
                retries: self.sender.retransmitted_frames(),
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
        let WriteKind::PipeTx(tx_id) = kind else {
            return DriverProgress::None;
        };
        let was_ctrl = self.sender.is_control_write_in_flight();
        let res = {
            let mut bound = self.source_state.bind(&self.compressed);
            self.sender.on_tx_completed_with_source(tx_id, &mut bound)
        };
        if !res.matched {
            return DriverProgress::None;
        }
        self.apply_timer(now_ms, res.timer);
        if let Some(etag) = res.completed {
            return DriverProgress::Completed(self.completed_result(etag));
        }

        if was_ctrl && !self.sender.is_control_write_in_flight() {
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
        }
        DriverProgress::None
    }

    pub(crate) fn on_notification(&mut self, now_ms: u64, frame: &[u8]) -> DriverProgress {
        if self.sender.is_control_write_in_flight() {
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
        assert!(!driver.is_outcome_uncertain());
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
        assert!(driver.is_outcome_uncertain());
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
