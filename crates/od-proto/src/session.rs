//! Transport-independent driver for one outstanding protocol operation.

use crate::generated::wire_constants::CommandOpcode;
use crate::response::{DecodeError, Response, ResponseDecoder, SessionPhase};

/// Milliseconds on a monotonic clock supplied by the caller.
pub type Ms = u64;

/// Identifies a single operation for transport callbacks and timers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OperationId(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyMode {
    /// Finish on the first notification accepted by the response decoder.
    Single,
    /// Let the caller inspect replies and decide when the operation finishes.
    Stream,
}

#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    /// Complete wire frame, including the big-endian command opcode.
    pub frame: &'a [u8],
    pub phase: SessionPhase,
    pub mode: ReplyMode,
    /// The first time this frame may be offered for transmission.
    pub send_at: Ms,
    /// Absolute deadline for the whole operation, including transmission.
    pub deadline: Ms,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartError {
    Busy,
    MissingOpcode,
    UnsupportedOpcode,
    InvalidTiming,
    FrameTooLarge,
    OperationIdsExhausted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportEvent<'a> {
    /// The transport accepted the frame for sending. This is not a peer ACK.
    Sent,
    SendFailed,
    Disconnected,
    TimerElapsed,
    Notification(&'a [u8]),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventResult<'a> {
    Applied,
    Ignored,
    Rejected(DecodeError),
    Notification(Response<'a>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome<'a> {
    Reply(&'a [u8]),
    Finished,
    Aborted,
    TimedOut,
    TransportFailed,
    ReplyTooLarge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollResult<'a> {
    Idle,
    Transmit {
        operation: OperationId,
        frame: &'a [u8],
    },
    WaitNotification {
        operation: OperationId,
        deadline: Ms,
    },
    Timer {
        operation: OperationId,
        at: Ms,
    },
    Complete {
        operation: OperationId,
        outcome: Outcome<'a>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Idle,
    Scheduled,
    Sending,
    Waiting,
    Complete(Completion),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Completion {
    Reply(usize),
    Finished,
    Aborted,
    TimedOut,
    TransportFailed,
    ReplyTooLarge,
}

/// Supply caller-owned transmit and reply buffers and use timestamps from one
/// monotonic clock. Install the receive handler before sending. Report
/// [`TransportEvent::Sent`] when the transport accepts the frame. If receive and
/// send-completion callbacks can arrive out of order, buffer early notifications
/// in the adapter and deliver them after `Sent` in receive order.
///
/// Operation IDs are local to this session instance. Route events through the
/// originating connection or session generation before checking the operation
/// ID. Associate queued callbacks with the operation that registered them.
///
/// The wire protocol carries no transaction ID for identical echoes. If a reply
/// from an earlier operation could still arrive, retire its receive path before
/// reusing that opcode. After a timeout or cancellation, this may require a new
/// connection.
pub struct Session<'a> {
    tx: &'a mut [u8],
    reply: &'a mut [u8],
    state: State,
    generation: u64,
    tx_len: usize,
    expected: CommandOpcode,
    phase: SessionPhase,
    mode: ReplyMode,
    send_at: Ms,
    deadline: Ms,
}

impl<'a> Session<'a> {
    pub fn new(tx: &'a mut [u8], reply: &'a mut [u8]) -> Self {
        Self {
            tx,
            reply,
            state: State::Idle,
            generation: 0,
            tx_len: 0,
            expected: CommandOpcode(0),
            phase: SessionPhase::Reply,
            mode: ReplyMode::Single,
            send_at: 0,
            deadline: 0,
        }
    }

    pub fn start(&mut self, request: Request<'_>) -> Result<OperationId, StartError> {
        if self.state != State::Idle {
            return Err(StartError::Busy);
        }
        let [high, low, ..] = request.frame else {
            return Err(StartError::MissingOpcode);
        };
        if *high != 0 {
            return Err(StartError::UnsupportedOpcode);
        }
        if request.send_at >= request.deadline {
            return Err(StartError::InvalidTiming);
        }
        let generation = self
            .generation
            .checked_add(1)
            .ok_or(StartError::OperationIdsExhausted)?;
        self.tx
            .get_mut(..request.frame.len())
            .ok_or(StartError::FrameTooLarge)?
            .copy_from_slice(request.frame);
        self.generation = generation;
        self.tx_len = request.frame.len();
        self.expected = CommandOpcode(u16::from(*low));
        self.phase = request.phase;
        self.mode = request.mode;
        self.send_at = request.send_at;
        self.deadline = request.deadline;
        self.state = State::Scheduled;
        Ok(OperationId(generation))
    }

    /// Offers each transmission exactly once and consumes each completion once.
    /// While the transport owns the send, poll returns its deadline as a timer.
    pub fn poll(&mut self, now: Ms) -> PollResult<'_> {
        self.expire(now);
        let operation = OperationId(self.generation);
        match self.state {
            State::Idle => PollResult::Idle,
            State::Scheduled if now < self.send_at => PollResult::Timer {
                operation,
                at: self.send_at,
            },
            State::Scheduled => {
                self.state = State::Sending;
                PollResult::Transmit {
                    operation,
                    frame: &self.tx[..self.tx_len],
                }
            }
            State::Sending => PollResult::Timer {
                operation,
                at: self.deadline,
            },
            State::Waiting => PollResult::WaitNotification {
                operation,
                deadline: self.deadline,
            },
            State::Complete(completion) => {
                self.state = State::Idle;
                let outcome = match completion {
                    Completion::Reply(len) => Outcome::Reply(&self.reply[..len]),
                    Completion::Finished => Outcome::Finished,
                    Completion::Aborted => Outcome::Aborted,
                    Completion::TimedOut => Outcome::TimedOut,
                    Completion::TransportFailed => Outcome::TransportFailed,
                    Completion::ReplyTooLarge => Outcome::ReplyTooLarge,
                };
                PollResult::Complete { operation, outcome }
            }
        }
    }

    pub fn on_event<'frame>(
        &mut self,
        operation: OperationId,
        now: Ms,
        event: TransportEvent<'frame>,
    ) -> EventResult<'frame> {
        if !self.is_active(operation) {
            return EventResult::Ignored;
        }
        if self.expire(now) {
            return EventResult::Applied;
        }
        match (self.state, event) {
            (State::Sending, TransportEvent::Sent) => self.state = State::Waiting,
            (State::Sending, TransportEvent::SendFailed) | (_, TransportEvent::Disconnected) => {
                self.state = State::Complete(Completion::TransportFailed);
            }
            (_, TransportEvent::TimerElapsed) => return EventResult::Ignored,
            (State::Waiting, TransportEvent::Notification(frame)) => {
                let response = match ResponseDecoder::decode(self.expected, self.phase, frame) {
                    Ok(response) => response,
                    Err(error) => return EventResult::Rejected(error),
                };
                if self.mode == ReplyMode::Single {
                    if let Some(reply) = self.reply.get_mut(..frame.len()) {
                        reply.copy_from_slice(frame);
                        self.state = State::Complete(Completion::Reply(frame.len()));
                    } else {
                        self.state = State::Complete(Completion::ReplyTooLarge);
                    }
                }
                return EventResult::Notification(response);
            }
            _ => return EventResult::Ignored,
        }
        EventResult::Applied
    }

    /// Updates the response context for an active streaming reply, such as
    /// switching from an upload acknowledgement to a refresh notification.
    pub fn expect(
        &mut self,
        operation: OperationId,
        opcode: CommandOpcode,
        phase: SessionPhase,
    ) -> bool {
        if !self.is_active(operation)
            || self.state != State::Waiting
            || self.mode != ReplyMode::Stream
            || opcode.0 > u16::from(u8::MAX)
        {
            return false;
        }
        self.expected = opcode;
        self.phase = phase;
        true
    }

    pub fn finish(&mut self, operation: OperationId) -> bool {
        if !self.is_active(operation)
            || self.state != State::Waiting
            || self.mode != ReplyMode::Stream
        {
            return false;
        }
        self.state = State::Complete(Completion::Finished);
        true
    }

    pub fn abort(&mut self, operation: OperationId) -> bool {
        if !self.is_active(operation) {
            return false;
        }
        self.state = State::Complete(Completion::Aborted);
        true
    }

    fn is_active(&self, operation: OperationId) -> bool {
        operation == OperationId(self.generation)
            && matches!(
                self.state,
                State::Scheduled | State::Sending | State::Waiting
            )
    }

    fn expire(&mut self, now: Ms) -> bool {
        if now >= self.deadline && self.is_active(OperationId(self.generation)) {
            self.state = State::Complete(Completion::TimedOut);
            return true;
        }
        false
    }
}
