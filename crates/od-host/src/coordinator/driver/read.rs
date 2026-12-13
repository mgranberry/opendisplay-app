//! ConfigRead and ReadIdent protocol session drivers.

use od_proto::config::FlexEnvelope;
use od_proto::config_read::{ChunkSlot, ConfigReader, ConfigReaderState, ReadProgress};
use od_proto::direct::TransferCapabilities;
use od_proto::drive_modes::DriveModeCapabilities;
use od_proto::generated::tlv_schema::DisplayConfigRef;
use od_proto::generated::wire_constants as wire;
use od_proto::session::{Outcome, PollResult, ReplyMode, TransportEvent};

use super::super::types::{FailureReason, ProgressUnits, StepResult, TimeoutPhase};
use super::{
    decode_ident_step_result, map_session_outcome, session_deadline, to_ms, DriverDeadlineKind,
    DriverPoll, DriverProgress, SessionBuffers, CONFIG_CHUNK_SLOTS, CONFIG_STAGING_CAP,
};

#[derive(Debug)]
pub(crate) struct ReadIdentDriver {
    session: SessionBuffers,
    deadline_ms: u64,
    deadline_kind: DriverDeadlineKind,
}

impl ReadIdentDriver {
    pub(crate) fn start(
        now_ms: u64,
        timeout_ms: u64,
        max_payload: usize,
        max_pending_notifications: usize,
        deadline_kind: DriverDeadlineKind,
    ) -> Result<Self, FailureReason> {
        let session = SessionBuffers::start_command(
            wire::CMD_READ_IDENT,
            ReplyMode::Single,
            now_ms,
            timeout_ms,
            max_payload,
            max_pending_notifications,
            "read_ident",
        )?;
        Ok(Self {
            session,
            deadline_ms: now_ms.saturating_add(timeout_ms),
            deadline_kind,
        })
    }

    pub(crate) fn poll(&mut self, now_ms: u64) -> DriverPoll {
        self.session.poll_single(
            now_ms,
            (self.deadline_ms, self.deadline_kind),
            "read_ident send failed",
            decode_ident_step_result,
        )
    }

    pub(crate) fn on_write_completed(&mut self, now_ms: u64) -> DriverProgress {
        let timeout_phase = self.deadline_kind.timeout_phase();
        self.session
            .complete_write_and_drain(now_ms, false, |session, frame| {
                (
                    Self::process_frame(session, now_ms, timeout_phase, frame),
                    false,
                )
            })
    }

    pub(crate) fn on_notification(&mut self, now_ms: u64, frame: &[u8]) -> DriverProgress {
        if let Some(p) = self.session.try_buffer_early(frame, false) {
            return p;
        }
        let timeout_phase = self.deadline_kind.timeout_phase();
        Self::process_frame(&mut self.session, now_ms, timeout_phase, frame)
    }

    fn process_frame(
        session: &mut SessionBuffers,
        now_ms: u64,
        timeout_phase: TimeoutPhase,
        frame: &[u8],
    ) -> DriverProgress {
        match session.with_session(|s, op| {
            let _ = s.on_event(op, to_ms(now_ms), TransportEvent::Notification(frame));
            match s.poll(to_ms(now_ms)) {
                PollResult::Complete {
                    outcome: Outcome::Reply(reply),
                    ..
                } => decode_ident_step_result(reply),
                PollResult::Complete { outcome, .. } => {
                    map_session_outcome(outcome, timeout_phase, false, "read_ident send failed")
                }
                PollResult::Idle
                | PollResult::Transmit { .. }
                | PollResult::WaitNotification { .. }
                | PollResult::Timer { .. } => DriverProgress::None,
            }
        }) {
            Ok(p) => p,
            Err(reason) => DriverProgress::Failed {
                reason,
                outcome_uncertain: false,
            },
        }
    }
}

#[derive(Debug)]
struct ConfigReadCore {
    reader_state: Option<ConfigReaderState>,
    staging: Vec<u8>,
    slots: Vec<ChunkSlot>,
    chunks_received: u64,
    timeout_ms: u64,
    deadline_ms: u64,
    deadline_kind: DriverDeadlineKind,
}

impl ConfigReadCore {
    fn process_frame(
        &mut self,
        session: &mut SessionBuffers,
        now_ms: u64,
        frame: &[u8],
    ) -> DriverProgress {
        let Some(r_state) = self.reader_state.take() else {
            return DriverProgress::None;
        };
        let Ok(mut reader) = ConfigReader::resume(r_state, &mut self.staging, &mut self.slots)
        else {
            return DriverProgress::Failed {
                reason: FailureReason::Protocol("config reader resume failed".into()),
                outcome_uncertain: false,
            };
        };

        let res = session.with_session(|s, op| {
            let ev = s.on_event(op, to_ms(now_ms), TransportEvent::Notification(frame));
            match ev {
                od_proto::session::EventResult::Notification(_) => match reader.push(frame) {
                    Ok(ReadProgress::Pending) => {
                        self.chunks_received += 1;
                        self.deadline_ms = now_ms.saturating_add(self.timeout_ms);
                        let _ = s.extend_deadline(
                            to_ms(now_ms),
                            session_deadline(now_ms, self.timeout_ms),
                        );
                        DriverProgress::AcceptedProgress {
                            acknowledged: self.chunks_received,
                            total: None,
                            units: ProgressUnits::Chunks,
                            retries: 0,
                            awaiting_refresh: false,
                            compression_downgraded: false,
                        }
                    }
                    Ok(ReadProgress::Duplicate) => DriverProgress::None,
                    Ok(ReadProgress::NoConfig) => {
                        s.finish(op);
                        DriverProgress::Completed(StepResult::ConfigRead {
                            raw_config: Vec::new(),
                            capabilities: None,
                        })
                    }
                    Ok(ReadProgress::Complete) => {
                        s.finish(op);
                        let raw = reader.completed().unwrap_or(&[]).to_vec();
                        let env = match FlexEnvelope::parse(&raw) {
                            Ok(env) => env,
                            Err(e) => {
                                return DriverProgress::Failed {
                                    reason: FailureReason::Protocol(format!(
                                        "invalid flex config envelope: {e:?}"
                                    )),
                                    outcome_uncertain: false,
                                };
                            }
                        };
                        let mut primary_display: Option<DisplayConfigRef<'_>> = None;
                        for item in env.tlvs().iter_of::<DisplayConfigRef<'_>>() {
                            match item {
                                Ok((_, display)) if display.instance_number() == 0 => {
                                    if primary_display.is_some() {
                                        return DriverProgress::Failed {
                                            reason: FailureReason::Protocol(
                                                "duplicate primary display config".into(),
                                            ),
                                            outcome_uncertain: false,
                                        };
                                    }
                                    primary_display = Some(display);
                                }
                                Ok(_) => {}
                                Err(e) => {
                                    return DriverProgress::Failed {
                                        reason: FailureReason::Protocol(format!(
                                            "invalid display config TLV: {e:?}"
                                        )),
                                        outcome_uncertain: false,
                                    };
                                }
                            }
                        }
                        let (caps, panel, transfer_caps) = if let Some(d) = primary_display {
                            let caps = match DriveModeCapabilities::from_flex(&env, 0) {
                                Ok(caps) => caps,
                                Err(e) => {
                                    return DriverProgress::Failed {
                                        reason: FailureReason::Protocol(format!(
                                            "invalid drive mode capabilities: {e:?}"
                                        )),
                                        outcome_uncertain: false,
                                    };
                                }
                            };
                            let w = d.pixel_width();
                            let h = d.pixel_height();
                            let panel = (w > 0 && h > 0).then_some((w, h));
                            let tm = u32::from(d.transmission_modes());
                            let supports_pipe = (tm & wire::OD_TRANSMISSION_MODE_PIPE_WRITE) != 0;
                            let supports_compression = (tm
                                & (wire::OD_TRANSMISSION_MODE_STREAMING_DECOMPRESSION
                                    | wire::OD_TRANSMISSION_MODE_ZIP))
                                != 0;
                            let tc = TransferCapabilities {
                                supports_pipe,
                                supports_compression,
                                supports_partial: caps.supports_partial_update()
                                    && !caps.partial_requires_full_frame(),
                                is_1bpp: caps.is_1bpp(),
                            };
                            (Some(caps), panel, Some(tc))
                        } else {
                            (None, None, None)
                        };
                        DriverProgress::CompletedConfig {
                            result: StepResult::ConfigRead {
                                raw_config: raw,
                                capabilities: caps,
                            },
                            panel,
                            transfer_caps,
                        }
                    }
                    Err(e) => {
                        s.abort(op);
                        DriverProgress::Failed {
                            reason: FailureReason::Protocol(format!("config_read: {e:?}")),
                            outcome_uncertain: false,
                        }
                    }
                },
                _ => DriverProgress::None,
            }
        });
        self.reader_state = Some(reader.into_state());
        match res {
            Ok(p) => p,
            Err(reason) => DriverProgress::Failed {
                reason,
                outcome_uncertain: false,
            },
        }
    }
}

#[derive(Debug)]
pub(crate) struct ConfigReadDriver {
    session: SessionBuffers,
    core: ConfigReadCore,
}

impl ConfigReadDriver {
    pub(crate) fn start(
        now_ms: u64,
        timeout_ms: u64,
        max_payload: usize,
        max_pending_notifications: usize,
        deadline_kind: DriverDeadlineKind,
    ) -> Result<Self, FailureReason> {
        let mut staging = vec![0u8; CONFIG_STAGING_CAP];
        let mut slots = vec![ChunkSlot::default(); CONFIG_CHUNK_SLOTS];
        let session = SessionBuffers::start_command(
            wire::CMD_CONFIG_READ,
            ReplyMode::Stream,
            now_ms,
            timeout_ms,
            max_payload,
            max_pending_notifications,
            "config_read",
        )?;
        let reader_state = ConfigReader::new(&mut staging, &mut slots).into_state();

        Ok(Self {
            session,
            core: ConfigReadCore {
                reader_state: Some(reader_state),
                staging,
                slots,
                chunks_received: 0,
                timeout_ms,
                deadline_ms: now_ms.saturating_add(timeout_ms),
                deadline_kind,
            },
        })
    }

    pub(crate) fn poll(&mut self, now_ms: u64) -> DriverPoll {
        self.session.poll_single(
            now_ms,
            (self.core.deadline_ms, self.core.deadline_kind),
            "config read send failed",
            |_| DriverProgress::None,
        )
    }

    pub(crate) fn on_write_completed(&mut self, now_ms: u64) -> DriverProgress {
        let core = &mut self.core;
        self.session
            .complete_write_and_drain(now_ms, false, |session, frame| {
                (core.process_frame(session, now_ms, frame), false)
            })
    }

    pub(crate) fn on_notification(&mut self, now_ms: u64, frame: &[u8]) -> DriverProgress {
        if let Some(p) = self.session.try_buffer_early(frame, false) {
            return p;
        }
        self.core.process_frame(&mut self.session, now_ms, frame)
    }
}
