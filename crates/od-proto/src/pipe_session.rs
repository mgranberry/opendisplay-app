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
        })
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
        self.session.poll(now)
    }

    /// Route a transport event. START, DATA, END and refresh responses share one operation ID.
    pub fn on_event(
        &mut self,
        operation: OperationId,
        now: Ms,
        event: TransportEvent<'_>,
    ) -> Result<PipeSessionEvent, PipeSessionError> {
        let frame = match event {
            TransportEvent::Notification(frame) => Some(frame),
            _ => None,
        };
        if operation == self.operation
            && self.pipe.accepts_automatic_end()
            && frame == Some(&[wire::RESP_ACK as u8, wire::CMD_PIPE_WRITE_END as u8][..])
        {
            self.session.expect(
                self.operation,
                wire::CommandOpcode(wire::CMD_PIPE_WRITE_END as u16),
                SessionPhase::PipeEnd,
            );
        }
        match self.session.on_event(operation, now, event) {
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
        self.session.abort(self.operation)
    }
}

impl Drop for PipeSession<'_, '_> {
    fn drop(&mut self) {
        self.session.abort(self.operation);
    }
}
