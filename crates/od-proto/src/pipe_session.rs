//! A Pipe transfer driven through one transport-independent session operation.

use crate::generated::wire_constants as wire;
use crate::pipe::{
    PipeError, PipeEvent, PipeRefreshMode, PipeStartConfig, PipeTransfer,
    PIPE_PARTIAL_EXTENSION_LEN, PIPE_START_FRAME_LEN,
};
use crate::response::{DecodeError, SessionPhase};
use crate::sack::{FrameIndex, RetransmitPlan};
use crate::session::{
    EventResult, Ms, OperationId, PollResult, ReplyMode, Request, Session, StartError,
    TransportEvent,
};

/// Errors from the session or the Pipe state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeSessionError {
    Session(StartError),
    Pipe(PipeError),
    InputNotFinished,
    InputAlreadyFinished,
}

impl From<StartError> for PipeSessionError {
    fn from(error: StartError) -> Self {
        Self::Session(error)
    }
}

impl From<PipeError> for PipeSessionError {
    fn from(error: PipeError) -> Self {
        Self::Pipe(error)
    }
}

/// Result of routing a transport event through a Pipe operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeSessionEvent {
    Applied,
    Ignored,
    Rejected(DecodeError),
    Pipe(PipeEvent),
}

/// Physical panel bounds used to validate a partial update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PipePanel {
    pub width: u16,
    pub height: u16,
}

/// Slice-free snapshot of [`PipeSession`] state for pause/resume.
pub struct PipeSessionState {
    pipe: PipeTransfer,
    operation: OperationId,
    input_finished: bool,
    terminal: bool,
}

/// A session operation which owns only Pipe bookkeeping. All frame bytes are caller-owned.
///
/// The caller must retain each outstanding compressed payload, or reproduce it exactly,
/// until its frame index is below `SackUpdate::window_base`. A selectively
/// acknowledged frame can still be needed for rewind recovery. Process
/// retransmit plans before generating more data. The
/// session adapter must buffer notifications that arrive before the `Sent` callback.
pub struct PipeSession<'s, 'buffers> {
    session: &'s mut Session<'buffers>,
    pipe: PipeTransfer,
    operation: OperationId,
    input_finished: bool,
    terminal: bool,
    paused: bool,
}

impl<'buffers> Session<'buffers> {
    /// Begin one Pipe operation. For partial updates, pass the physical panel dimensions.
    /// `scratch` is caller-owned and must fit the START frame.
    pub fn start_pipe<'s>(
        &'s mut self,
        mut config: PipeStartConfig,
        panel: Option<PipePanel>,
        scratch: &mut [u8],
        send_at: Ms,
        deadline: Ms,
    ) -> Result<PipeSession<'s, 'buffers>, PipeSessionError> {
        if let Some(partial) = config.partial {
            let Some(panel) = panel else {
                return Err(PipeError::InvalidPartial.into());
            };
            if !partial.validate_for_panel(panel.width, panel.height, config.total_size) {
                return Err(PipeError::InvalidPartial.into());
            }
        }
        config.client_max_frame = config
            .client_max_frame
            .min(u16::try_from(self.transmit_capacity()).unwrap_or(u16::MAX));
        if config.client_max_frame <= wire::PIPE_FRAME_OVERHEAD as u16 {
            return Err(PipeError::InvalidConfig.into());
        }
        let start_len = PIPE_START_FRAME_LEN
            + if config.partial.is_some() {
                PIPE_PARTIAL_EXTENSION_LEN
            } else {
                0
            };
        self.prepare_new_operation(start_len, send_at, deadline)?;
        if scratch.len() < start_len {
            return Err(PipeError::BufferTooShort.into());
        }
        let mut pipe = PipeTransfer::new();
        let len = pipe.start(config, scratch)?;
        let operation = self.start(Request {
            frame: &scratch[..len],
            phase: SessionPhase::Reply,
            mode: ReplyMode::Stream,
            send_at,
            deadline,
        })?;
        Ok(PipeSession {
            session: self,
            pipe,
            operation,
            input_finished: false,
            terminal: false,
            paused: false,
        })
    }
}

impl<'s, 'buffers> PipeSession<'s, 'buffers> {
    /// Resume a [`PipeSession`] from a previously paused [`PipeSessionState`].
    pub fn resume(
        session: &'s mut Session<'buffers>,
        state: PipeSessionState,
    ) -> Result<Self, StartError> {
        if !session.matches_resumed_operation(state.operation, state.terminal) {
            return Err(StartError::Busy);
        }
        Ok(Self {
            session,
            pipe: state.pipe,
            operation: state.operation,
            input_finished: state.input_finished,
            terminal: state.terminal,
            paused: false,
        })
    }

    /// Pause this [`PipeSession`] without aborting the underlying operation.
    pub fn pause(mut self) -> PipeSessionState {
        self.paused = true;
        PipeSessionState {
            pipe: core::mem::take(&mut self.pipe),
            operation: self.operation,
            input_finished: self.input_finished,
            terminal: self.terminal,
        }
    }

    /// Extend the underlying session's deadline monotonically on accepted progress.
    pub fn extend_deadline(&mut self, now: Ms, new_deadline: Ms) -> Result<(), StartError> {
        self.session.extend_deadline(now, new_deadline)
    }

    /// Set the underlying session's deadline for an explicit phase transition.
    pub fn set_deadline(&mut self, now: Ms, new_deadline: Ms) -> Result<(), StartError> {
        self.session.set_deadline(now, new_deadline)
    }
}

impl PipeSession<'_, '_> {
    pub const fn operation(&self) -> OperationId {
        self.operation
    }
    pub fn pipe(&self) -> &PipeTransfer {
        &self.pipe
    }
    pub fn poll(&mut self, now: Ms) -> PollResult<'_> {
        let result = self.session.poll(now);
        if matches!(result, PollResult::Idle | PollResult::Complete { .. }) {
            self.terminal = true;
        }
        result
    }

    /// Route a transport event. START, DATA, END and refresh responses share one operation ID.
    pub fn on_event(
        &mut self,
        operation: OperationId,
        now: Ms,
        event: TransportEvent<'_>,
    ) -> Result<PipeSessionEvent, PipeSessionError> {
        if operation != self.operation {
            return Ok(PipeSessionEvent::Ignored);
        }
        let frame = match event {
            TransportEvent::Notification(frame) => Some(frame),
            _ => None,
        };
        if self.pipe.accepts_automatic_end()
            && frame == Some(&[wire::RESP_ACK as u8, wire::CMD_PIPE_WRITE_END as u8][..])
        {
            self.session.expect(
                self.operation,
                wire::CommandOpcode(wire::CMD_PIPE_WRITE_END as u16),
                SessionPhase::PipeEnd,
            );
        }
        let event_result = self.session.on_event(operation, now, event);
        if self.session.is_terminal_for(self.operation) {
            self.terminal = true;
        }
        match event_result {
            EventResult::Applied => Ok(PipeSessionEvent::Applied),
            EventResult::Ignored => Ok(PipeSessionEvent::Ignored),
            EventResult::Rejected(error) => Ok(PipeSessionEvent::Rejected(error)),
            EventResult::Notification(_) => {
                let Some(frame) = frame else {
                    return Ok(PipeSessionEvent::Ignored);
                };
                let result = match self.pipe.handle_frame(frame) {
                    Ok(result) => result,
                    Err(error) => {
                        self.session.abort(self.operation);
                        self.terminal = true;
                        return Err(error.into());
                    }
                };
                if result == PipeEvent::EndAcked {
                    self.input_finished = true;
                    self.session.expect(
                        self.operation,
                        wire::CommandOpcode(wire::CMD_PIPE_WRITE_END as u16),
                        SessionPhase::Refresh,
                    );
                } else if matches!(result, PipeEvent::Complete { .. }) {
                    self.session.finish(self.operation);
                    self.terminal = true;
                }
                Ok(PipeSessionEvent::Pipe(result))
            }
        }
    }

    /// Queue one new compressed payload. Retain it externally until its frame index is retired.
    pub fn queue_data(
        &mut self,
        now: Ms,
        payload: &[u8],
        scratch: &mut [u8],
    ) -> Result<FrameIndex, PipeSessionError> {
        if self.input_finished {
            return Err(PipeSessionError::InputAlreadyFinished);
        }
        let len = payload
            .len()
            .checked_add(wire::PIPE_FRAME_OVERHEAD as usize)
            .ok_or(PipeError::InvalidConfig)?;
        self.session
            .prepare_stream_frame(self.operation, now, len)?;
        let (index, written) = self.pipe.next_data_frame(payload, scratch)?;
        self.session.queue_stream_frame(
            self.operation,
            now,
            &scratch[..written],
            SessionPhase::Reply,
        )?;
        Ok(index)
    }

    /// Request recovery after an ACK timeout, including a short final cadence tail.
    pub fn timeout_retransmit(&mut self) -> Result<RetransmitPlan, PipeSessionError> {
        match self.pipe.timeout_retransmit() {
            Ok(plan) => Ok(plan),
            Err(error) => {
                if matches!(
                    error,
                    PipeError::Sack(crate::sack::SackError::RetryBudgetExceeded)
                ) {
                    self.session.abort(self.operation);
                    self.terminal = true;
                }
                Err(error.into())
            }
        }
    }

    /// Indicate that the compressor has emitted its complete zlib trailer.
    pub fn finish_input(&mut self) {
        self.input_finished = true;
    }

    /// Whether a short final burst may need a timed duplicate probe for an ACK.
    pub fn tail_probe_needed(&self) -> bool {
        self.pipe.tail_probe_needed(self.input_finished)
    }

    /// Queue a payload identified by a previously returned retransmission plan.
    pub fn queue_retransmit(
        &mut self,
        now: Ms,
        index: FrameIndex,
        payload: &[u8],
        scratch: &mut [u8],
    ) -> Result<(), PipeSessionError> {
        let len = payload
            .len()
            .checked_add(wire::PIPE_FRAME_OVERHEAD as usize)
            .ok_or(PipeError::InvalidConfig)?;
        self.session
            .prepare_stream_frame(self.operation, now, len)?;
        let written = self.pipe.retransmit_frame(index, payload, scratch)?;
        self.session.queue_stream_frame(
            self.operation,
            now,
            &scratch[..written],
            SessionPhase::Reply,
        )?;
        Ok(())
    }

    pub fn queue_end(
        &mut self,
        now: Ms,
        refresh: PipeRefreshMode,
        new_etag: Option<u32>,
        scratch: &mut [u8],
    ) -> Result<(), PipeSessionError> {
        if !self.input_finished {
            return Err(PipeSessionError::InputNotFinished);
        }
        let len = if new_etag.is_some() { 7 } else { 3 };
        self.session
            .prepare_stream_frame(self.operation, now, len)?;
        let written = self.pipe.encode_end(refresh, new_etag, scratch)?;
        self.session.queue_stream_frame(
            self.operation,
            now,
            &scratch[..written],
            SessionPhase::PipeEnd,
        )?;
        Ok(())
    }

    pub fn abort(&mut self) -> bool {
        let aborted = self.session.abort(self.operation);
        self.terminal = true;
        aborted
    }
}

impl Drop for PipeSession<'_, '_> {
    fn drop(&mut self) {
        if !self.paused && !self.terminal {
            self.session.abort(self.operation);
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::{PipeSession, PipeSessionEvent};
    use crate::pipe::PipeStartConfig;
    use crate::session::{Outcome, PollResult, Session, StartError, TransportEvent};

    // Pinned 12-byte Pipe START wire frame: opcode(2 BE), version(1), flags(1), req_window(1),
    // req_ack_every(1), client_max_frame(2 LE), total_size(4 LE).
    const EXPECTED_PIPE_START: [u8; 12] = [
        0x00, 0x80, // CMD_PIPE_WRITE_START (128)
        0x01, // PIPE_VERSION = 1
        0x00, // flags = 0
        0x01, // req_window = 1
        0x01, // req_ack_every = 1
        0x20, 0x00, // client_max_frame = 32 LE
        0x04, 0x00, 0x00, 0x00, // total_size = 4 LE
    ];

    #[kani::proof]
    #[kani::unwind(16)]
    fn proof_pipe_session_pause_resume_and_drop_abort() {
        let mut tx = [0u8; 32];
        let mut reply = [0u8; 32];
        let mut scratch = [0u8; 32];
        let cfg = PipeStartConfig {
            flags: 0,
            total_size: 4,
            client_max_frame: 32,
            req_window: 1,
            req_ack_every: 1,
            partial: None,
        };

        let mut session = Session::new(&mut tx, &mut reply);
        let pipe = session.start_pipe(cfg, None, &mut scratch, 0, 100).unwrap();
        let op = pipe.operation();

        // Pausing must NOT abort the underlying session.
        let paused = pipe.pause();
        assert_eq!(session.active_operation(), Some(op));

        // Resuming and stepping through transmit + Sent matches pinned wire bytes and exact Applied result.
        let mut resumed = PipeSession::resume(&mut session, paused).unwrap();
        assert_eq!(
            resumed.poll(0),
            PollResult::Transmit {
                operation: op,
                frame: &EXPECTED_PIPE_START,
            }
        );
        assert_eq!(
            resumed.on_event(op, 0, TransportEvent::Sent),
            Ok(PipeSessionEvent::Applied)
        );

        // Dropping a live PipeSession aborts the underlying session exactly once (next poll is Idle).
        drop(resumed);
        assert_eq!(
            session.poll(10),
            PollResult::Complete {
                operation: op,
                outcome: Outcome::Aborted,
            }
        );
        assert_eq!(session.poll(10), PollResult::Idle);

        // Resuming a non-terminal state against an idle session fails with Busy.
        let mut session2 = Session::new(&mut tx, &mut reply);
        let pipe2 = session2
            .start_pipe(cfg, None, &mut scratch, 0, 100)
            .unwrap();
        let paused2 = pipe2.pause();
        let mut idle_session = Session::new(&mut tx, &mut reply);
        assert_eq!(
            PipeSession::resume(&mut idle_session, paused2).err(),
            Some(StartError::Busy)
        );
    }
}
