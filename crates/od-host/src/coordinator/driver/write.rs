//! `CMD_CONFIG_WRITE` / `CMD_CONFIG_CHUNK` protocol session driver.
//!
//! Stop-and-wait: each frame from [`ConfigWriter`] is one single-reply request. The device ACKs
//! every chunk, then resets itself after the final ACK so the new config takes effect.

use od_proto::config::{ConfigWriter, ConfigWriterState, WriteProgress};
use od_proto::generated::wire_constants as wire;
use od_proto::session::{Outcome, PollResult, ReplyMode, TransportEvent};

use super::super::types::{FailureReason, ProgressUnits, StepResult, TimeoutPhase};
use super::{
    map_session_outcome, to_ms, usize_to_u64, DriverDeadlineKind, DriverPoll, DriverProgress,
    SessionBuffers,
};

/// Command header plus the optional total-length prefix plus one chunk.
const WRITE_FRAME_CAP: usize = wire::BLE_CMD_HEADER_SIZE as usize + 2 + ConfigWriter::CHUNK_SIZE;

/// What one device reply means for the write.
enum ReplyStep {
    NextFrame(Vec<u8>),
    Done,
    Failed(FailureReason),
}

pub(crate) struct ConfigWriteDriver {
    session: SessionBuffers,
    config: Vec<u8>,
    writer: ConfigWriterState,
    frames_acked: u64,
    final_frame_sent: bool,
    max_payload: usize,
    early_cap: usize,
    timeout_ms: u64,
    deadline_ms: u64,
    deadline_kind: DriverDeadlineKind,
}

impl ConfigWriteDriver {
    pub(crate) fn start(
        now_ms: u64,
        timeout_ms: u64,
        max_payload: usize,
        max_pending_notifications: usize,
        deadline_kind: DriverDeadlineKind,
        config: Vec<u8>,
    ) -> Result<Self, FailureReason> {
        let mut writer = ConfigWriter::new(&config)
            .map_err(|e| FailureReason::Protocol(format!("config write: {e:?}")))?;
        let mut frame_buf = [0u8; WRITE_FRAME_CAP];
        let first = writer
            .next_frame(&mut frame_buf)
            .map_err(|e| FailureReason::Protocol(format!("config write: {e:?}")))?
            .ok_or_else(|| FailureReason::Protocol("config write: empty config".into()))?
            .bytes
            .to_vec();
        let session = SessionBuffers::start_frame(
            &first,
            ReplyMode::Single,
            now_ms,
            timeout_ms,
            max_payload,
            max_pending_notifications,
            "config_write",
        )?;
        let writer = writer.pause();
        Ok(Self {
            session,
            config,
            writer,
            frames_acked: 0,
            final_frame_sent: false,
            max_payload,
            early_cap: max_pending_notifications,
            timeout_ms,
            deadline_ms: now_ms.saturating_add(timeout_ms),
            deadline_kind,
        })
    }

    /// The device may already have committed the config once the last frame is on the wire.
    pub(crate) fn is_outcome_uncertain(&self) -> bool {
        self.final_frame_sent
    }

    pub(crate) fn poll(&mut self, now_ms: u64) -> DriverPoll {
        let poll = self.session.poll_single(
            now_ms,
            (self.deadline_ms, self.deadline_kind),
            "config write send failed",
            |_| DriverProgress::None,
        );
        if !poll.transmits.is_empty() && self.on_last_frame() {
            self.final_frame_sent = true;
        }
        poll
    }

    /// True while the frame currently on the wire is the last one.
    fn on_last_frame(&self) -> bool {
        self.frames_acked + 1 == self.total_frames()
    }

    /// Config bytes the device has ACKed so far (every frame carries one full chunk).
    fn bytes_acked(&self) -> usize {
        usize::try_from(self.frames_acked)
            .map_or(self.config.len(), |frames| {
                frames.saturating_mul(ConfigWriter::CHUNK_SIZE)
            })
            .min(self.config.len())
    }

    fn total_frames(&self) -> u64 {
        let len = self.config.len();
        if len <= ConfigWriter::CHUNK_SIZE {
            1
        } else {
            usize_to_u64(len.div_ceil(ConfigWriter::CHUNK_SIZE))
        }
    }

    pub(crate) fn on_write_completed(&mut self, now_ms: u64) -> DriverProgress {
        let timeout_phase = self.deadline_kind.timeout_phase();
        let uncertain = self.final_frame_sent;
        let mut replies = Vec::new();
        let progress = self
            .session
            .complete_write_and_drain(now_ms, uncertain, |_, frame| {
                replies.push(frame.to_vec());
                (DriverProgress::None, false)
            });
        if !matches!(progress, DriverProgress::None) {
            return progress;
        }
        for frame in replies {
            let p = self.handle_reply_frame(now_ms, timeout_phase, &frame);
            if !matches!(p, DriverProgress::None) {
                return p;
            }
        }
        DriverProgress::None
    }

    pub(crate) fn on_notification(&mut self, now_ms: u64, frame: &[u8]) -> DriverProgress {
        if let Some(p) = self.session.try_buffer_early(frame, self.final_frame_sent) {
            return p;
        }
        let timeout_phase = self.deadline_kind.timeout_phase();
        self.handle_reply_frame(now_ms, timeout_phase, frame)
    }

    fn handle_reply_frame(
        &mut self,
        now_ms: u64,
        timeout_phase: TimeoutPhase,
        frame: &[u8],
    ) -> DriverProgress {
        let uncertain = self.final_frame_sent;
        let writer_state = self.writer;
        let config = &self.config;
        let mut step = None;
        let session_progress = self.session.with_session(|s, op| {
            let _ = s.on_event(op, to_ms(now_ms), TransportEvent::Notification(frame));
            match s.poll(to_ms(now_ms)) {
                PollResult::Complete {
                    outcome: Outcome::Reply(reply),
                    ..
                } => {
                    step = Some(Self::advance(config, writer_state, reply));
                    DriverProgress::None
                }
                PollResult::Complete { outcome, .. } => map_session_outcome(
                    outcome,
                    timeout_phase,
                    uncertain,
                    "config write send failed",
                ),
                PollResult::Idle
                | PollResult::Transmit { .. }
                | PollResult::WaitNotification { .. }
                | PollResult::Timer { .. } => DriverProgress::None,
            }
        });
        let progress = match session_progress {
            Ok(p) => p,
            Err(reason) => {
                return DriverProgress::Failed {
                    reason,
                    outcome_uncertain: uncertain,
                }
            }
        };
        let Some((next_state, reply_step)) = step else {
            return progress;
        };
        self.writer = next_state;
        match reply_step {
            ReplyStep::Failed(reason) => DriverProgress::Failed {
                reason,
                outcome_uncertain: uncertain,
            },
            ReplyStep::Done => DriverProgress::Completed(StepResult::ConfigWritten {
                bytes: self.config.len(),
            }),
            ReplyStep::NextFrame(next) => {
                self.frames_acked += 1;
                self.deadline_ms = now_ms.saturating_add(self.timeout_ms);
                match SessionBuffers::start_frame(
                    &next,
                    ReplyMode::Single,
                    now_ms,
                    self.timeout_ms,
                    self.max_payload,
                    self.early_cap,
                    "config_write",
                ) {
                    Ok(session) => self.session = session,
                    Err(reason) => {
                        return DriverProgress::Failed {
                            reason,
                            outcome_uncertain: uncertain,
                        }
                    }
                }
                DriverProgress::AcceptedProgress {
                    sent: usize_to_u64(self.bytes_acked()),
                    acknowledged: usize_to_u64(self.bytes_acked()),
                    total: Some(usize_to_u64(self.config.len())),
                    units: ProgressUnits::Bytes,
                    retries: 0,
                    awaiting_refresh: false,
                    compression_downgraded: false,
                }
            }
        }
    }

    /// Feed one device reply to a resumed writer and produce the next frame, if any.
    fn advance(
        config: &[u8],
        state: ConfigWriterState,
        reply: &[u8],
    ) -> (ConfigWriterState, ReplyStep) {
        let Ok(mut writer) = ConfigWriter::resume(config, state) else {
            return (
                state,
                ReplyStep::Failed(FailureReason::Protocol(
                    "config writer resume failed".into(),
                )),
            );
        };
        let step = match writer.accept_response(reply) {
            Ok(WriteProgress::Complete) => ReplyStep::Done,
            Ok(WriteProgress::ChunkAccepted) => {
                let mut buf = [0u8; WRITE_FRAME_CAP];
                match writer.next_frame(&mut buf) {
                    Ok(Some(frame)) => ReplyStep::NextFrame(frame.bytes.to_vec()),
                    Ok(None) => ReplyStep::Done,
                    Err(e) => {
                        ReplyStep::Failed(FailureReason::Protocol(format!("config write: {e:?}")))
                    }
                }
            }
            Ok(WriteProgress::AuthenticationRequired) => ReplyStep::Failed(
                FailureReason::AuthFailed("config write requires authentication".into()),
            ),
            Ok(WriteProgress::IntegrityFailure) => ReplyStep::Failed(FailureReason::Protocol(
                "config write integrity failure".into(),
            )),
            Ok(WriteProgress::Rejected { opcode, details }) => {
                ReplyStep::Failed(FailureReason::Protocol(format!(
                    "config write rejected (opcode {opcode:#06x}, details {details:02x?})"
                )))
            }
            Err(e) => ReplyStep::Failed(FailureReason::Protocol(format!(
                "config write reply: {e:?}"
            ))),
        };
        (writer.pause(), step)
    }
}
