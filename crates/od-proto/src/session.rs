//! Transport-independent driver for one outstanding protocol operation.

use crate::crypto::{
    open_sec2_record, sec2_nonce, CryptoBackend, CryptoSessionOutcome, KeySlot, Sec2RecordError,
    SecureNotificationResult, CRYPTO_TAG_LEN,
};
use crate::generated::wire_constants::{self as wire, CommandOpcode};
use crate::lifecycle::{
    encode_lifecycle_command, LifecycleCommand, LifecycleError, OperationCapability,
};
use crate::response::{DecodeError, Response, ResponseDecoder, SessionPhase};

/// Milliseconds on a monotonic wrapping `u32` clock supplied by the caller.
pub type Ms = u32;

/// SEC2 plaintext hard-NACK crypto-engine code (client §9.5).
const SEC2_ENGINE_FAULT: u8 = 0x00;
const SEC2_COMMAND_OPCODE_LEN: usize = 2;

/// Maximum time interval that can be ordered unambiguously by a wrapping clock.
const MAX_UNAMBIGUOUS_INTERVAL_MS: Ms = i32::MAX as u32;

fn is_before(left: Ms, right: Ms) -> bool {
    let forward_distance = right.wrapping_sub(left);
    forward_distance != 0 && forward_distance <= MAX_UNAMBIGUOUS_INTERVAL_MS
}

fn is_valid_timing(send_at: Ms, deadline: Ms) -> bool {
    is_before(send_at, deadline)
}

fn is_sec2_plaintext_opcode(opcode: u16) -> bool {
    matches!(
        u32::from(opcode),
        wire::CMD_FIRMWARE_VERSION
            | wire::CMD_READ_MSD
            | wire::CMD_READ_IDENT
            | wire::CMD_AUTHENTICATE
            | wire::CMD_SEC_STATUS
            | wire::CMD_SEC_CLAIM
            | wire::CMD_SEC_AUTH
    )
}

/// Identifies a single operation for transport callbacks and timers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OperationId(u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyMode {
    /// Finish on the first notification accepted by the response decoder.
    Single,
    /// Finish as soon as the transport accepts the frame; ignore replies.
    SendOnly,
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

/// Caller-owned SEC2 receive buffers and per-connection D→H counter watermark.
pub struct Sec2Notification<'a> {
    pub key_slot: KeySlot,
    pub frame: &'a [u8],
    pub plaintext_scratch: &'a mut [u8],
    pub last_accepted_counter: &'a mut u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartError {
    Busy,
    MissingOpcode,
    UnsupportedOpcode,
    InvalidTiming,
    FrameTooLarge,
    OperationIdsExhausted,
    InvalidLifecycleCommand,
    UnsupportedOperation,
    CapabilityUnknown,
}

/// Failure to create an outgoing SEC2 record before a session operation starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecureStartError<E> {
    Start(StartError),
    InvalidCounter,
    Backend(E),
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
    /// The transport accepted the frame; the peer's result is unknown.
    Sent,
    Finished,
    Aborted,
    TimedOut {
        frame_sent: bool,
    },
    TransportFailed,
    Disconnected {
        frame_sent: bool,
    },
    ReplyTooLarge,
    /// SEC2 reported that the secure session is no longer active.
    SecureSessionGone,
    /// An unauthenticated SEC2 refusal terminated the operation with an error.
    SecureFailure(SecureFailure),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecureFailure {
    Oversize,
    CryptoEngine,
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
    Sent,
    Finished,
    Aborted,
    TimedOut { frame_sent: bool },
    TransportFailed,
    Disconnected { frame_sent: bool },
    ReplyTooLarge,
    SecureSessionGone,
    SecureFailure(SecureFailure),
}

/// Error when resuming a paused [`Session`] with undersized buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumeError {
    BufferTooSmall,
}

/// Serializable, slice-free snapshot of [`Session`] state for pause/resume.
#[derive(Debug, PartialEq, Eq)]
pub struct SessionState {
    state: State,
    generation: u32,
    tx_len: usize,
    expected: CommandOpcode,
    phase: SessionPhase,
    mode: ReplyMode,
    send_at: Ms,
    deadline: Ms,
    secure: bool,
}

impl SessionState {
    pub const fn new() -> Self {
        Self {
            state: State::Idle,
            generation: 0,
            tx_len: 0,
            expected: CommandOpcode(0),
            phase: SessionPhase::Reply,
            mode: ReplyMode::Single,
            send_at: 0,
            deadline: 0,
            secure: false,
        }
    }

    pub const fn is_idle(&self) -> bool {
        matches!(self.state, State::Idle)
    }
}

impl Default for SessionState {
    fn default() -> Self {
        Self::new()
    }
}

/// Supply caller-owned transmit and reply buffers and use timestamps from one
/// monotonic `u32` millisecond clock. Compared timestamps must be less than 2^31
/// milliseconds apart; this includes the operation duration and time between
/// clock observations. Install the receive handler before sending. Report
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
    generation: u32,
    tx_len: usize,
    expected: CommandOpcode,
    phase: SessionPhase,
    mode: ReplyMode,
    send_at: Ms,
    deadline: Ms,
    secure: bool,
}

impl<'a> Session<'a> {
    pub(crate) const fn transmit_capacity(&self) -> usize {
        self.tx.len()
    }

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
            secure: false,
        }
    }

    /// Resume a [`Session`] from a previously saved [`SessionState`] and caller-owned buffers.
    pub fn resume(
        state: SessionState,
        tx: &'a mut [u8],
        reply: &'a mut [u8],
    ) -> Result<Self, ResumeError> {
        if tx.len() < state.tx_len {
            return Err(ResumeError::BufferTooSmall);
        }
        if let State::Complete(Completion::Reply(n)) = state.state {
            if reply.len() < n {
                return Err(ResumeError::BufferTooSmall);
            }
        }
        Ok(Self {
            tx,
            reply,
            state: state.state,
            generation: state.generation,
            tx_len: state.tx_len,
            expected: state.expected,
            phase: state.phase,
            mode: state.mode,
            send_at: state.send_at,
            deadline: state.deadline,
            secure: state.secure,
        })
    }

    /// Extract the slice-free [`SessionState`] so the caller can release buffer borrows.
    pub fn into_state(self) -> SessionState {
        SessionState {
            state: self.state,
            generation: self.generation,
            tx_len: self.tx_len,
            expected: self.expected,
            phase: self.phase,
            mode: self.mode,
            send_at: self.send_at,
            deadline: self.deadline,
            secure: self.secure,
        }
    }

    /// Returns the active [`OperationId`] if an operation is currently in progress.
    pub const fn active_operation(&self) -> Option<OperationId> {
        if matches!(self.state, State::Idle | State::Complete(_)) {
            None
        } else {
            Some(OperationId(self.generation))
        }
    }

    /// Extend the active operation's deadline monotonically on accepted progress.
    pub fn extend_deadline(&mut self, now: Ms, new_deadline: Ms) -> Result<(), StartError> {
        self.expire(now);
        if matches!(self.state, State::Idle | State::Complete(_)) {
            return Err(StartError::Busy);
        }
        if !is_valid_timing(now, new_deadline) || is_before(new_deadline, self.deadline) {
            return Err(StartError::InvalidTiming);
        }
        self.deadline = new_deadline;
        Ok(())
    }

    /// Set the active operation's deadline for an explicit phase transition.
    pub fn set_deadline(&mut self, now: Ms, new_deadline: Ms) -> Result<(), StartError> {
        self.expire(now);
        if matches!(self.state, State::Idle | State::Complete(_)) {
            return Err(StartError::Busy);
        }
        if !is_valid_timing(now, new_deadline) {
            return Err(StartError::InvalidTiming);
        }
        self.deadline = new_deadline;
        Ok(())
    }

    pub(crate) const fn is_terminal_for(&self, operation: OperationId) -> bool {
        match self.state {
            State::Idle => true,
            State::Complete(_) => self.generation == operation.0,
            State::Scheduled | State::Sending | State::Waiting => false,
        }
    }

    pub(crate) const fn matches_resumed_operation(
        &self,
        operation: OperationId,
        terminal: bool,
    ) -> bool {
        if self.generation != operation.0 {
            return false;
        }
        match self.state {
            State::Scheduled | State::Sending | State::Waiting | State::Complete(_) => true,
            State::Idle => terminal,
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
        self.prepare_new_operation(request.frame.len(), request.send_at, request.deadline)?;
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
        self.secure = false;
        self.state = State::Scheduled;
        Ok(OperationId(generation))
    }

    /// Start one SEC2 H->D record. The caller owns the key slot and monotonically
    /// increasing send counter; the session constructs the protocol nonce/AAD.
    /// The request frame is the plaintext command frame (opcode followed by body).
    /// Once this calls `seal_in_place`, retire `counter` even if the backend
    /// returns an error: a provider may have used the nonce or modified storage.
    pub fn start_sec2<B: CryptoBackend>(
        &mut self,
        backend: &mut B,
        key_slot: KeySlot,
        counter: u32,
        request: Request<'_>,
    ) -> Result<OperationId, SecureStartError<B::Error>> {
        if counter == 0 || counter == u32::MAX {
            return Err(SecureStartError::InvalidCounter);
        }
        let [high, low, ..] = request.frame else {
            return Err(SecureStartError::Start(StartError::MissingOpcode));
        };
        if *high != 0 {
            return Err(SecureStartError::Start(StartError::UnsupportedOpcode));
        }
        if is_sec2_plaintext_opcode(u16::from_be_bytes([*high, *low])) {
            return Err(SecureStartError::Start(StartError::UnsupportedOpcode));
        }
        let frame_len = request
            .frame
            .len()
            .checked_add(wire::OD_SEC2_SEALED_OVERHEAD_H2D as usize - SEC2_COMMAND_OPCODE_LEN)
            .ok_or(SecureStartError::Start(StartError::FrameTooLarge))?;
        self.prepare_new_operation(frame_len, request.send_at, request.deadline)
            .map_err(SecureStartError::Start)?;
        let generation = self
            .generation
            .checked_add(1)
            .ok_or(SecureStartError::Start(StartError::OperationIdsExhausted))?;
        let storage = self
            .tx
            .get_mut(..frame_len)
            .ok_or(SecureStartError::Start(StartError::FrameTooLarge))?;
        storage[..2].copy_from_slice(&request.frame[..2]);
        storage[2..6].copy_from_slice(&counter.to_le_bytes());
        let ciphertext_end = frame_len - CRYPTO_TAG_LEN;
        storage[6..ciphertext_end].copy_from_slice(&request.frame[2..]);
        let nonce = sec2_nonce(false, counter);
        let aad = [wire::OD_SEC2_VERSION as u8, *high, *low];
        let (header_and_ciphertext, tag_storage) = storage.split_at_mut(ciphertext_end);
        let tag_out: &mut [u8; CRYPTO_TAG_LEN] = tag_storage
            .try_into()
            .expect("tag length is fixed by the checked frame layout");
        backend
            .seal_in_place(
                key_slot,
                &nonce,
                &aad,
                &mut header_and_ciphertext[6..],
                tag_out,
            )
            .map_err(SecureStartError::Backend)?;
        self.generation = generation;
        self.tx_len = frame_len;
        self.expected = CommandOpcode(u16::from(*low));
        self.phase = request.phase;
        self.mode = request.mode;
        self.send_at = request.send_at;
        self.deadline = request.deadline;
        self.secure = true;
        self.state = State::Scheduled;
        Ok(OperationId(generation))
    }

    /// Authenticate a SEC2 D->H record before routing it to this operation.
    /// `plaintext_scratch` must fit the largest record the connection accepts;
    /// use one receive watermark for the full connection, initialized to zero.
    /// SEC2 D→H requires strictly increasing counters; this method rejects 0,
    /// `u32::MAX`, and any counter at or below the watermark.
    /// This opens even when no operation is waiting, so unrelated records still
    /// advance the connection-wide watermark without replacing a pending reply.
    pub fn on_sec2_notification<'s, B: CryptoBackend>(
        &'s mut self,
        backend: &mut B,
        operation: OperationId,
        now: Ms,
        notification: Sec2Notification<'_>,
    ) -> SecureNotificationResult<'s, B::Error> {
        let plaintext_len = match open_sec2_record(
            backend,
            notification.key_slot,
            notification.frame,
            notification.plaintext_scratch,
            notification.last_accepted_counter,
        ) {
            Err(Sec2RecordError::InvalidFrame) => {
                return SecureNotificationResult::Rejected(DecodeError::InvalidFrame)
            }
            Err(Sec2RecordError::ReplayCounter) => {
                return SecureNotificationResult::Rejected(DecodeError::ReplayCounter)
            }
            Err(Sec2RecordError::AuthenticationFailed) => {
                return SecureNotificationResult::Crypto(CryptoSessionOutcome::AuthenticationFailed)
            }
            Err(Sec2RecordError::Backend(error)) => {
                return SecureNotificationResult::Crypto(CryptoSessionOutcome::BackendError(error))
            }
            Ok(plaintext_len) => plaintext_len,
        };
        if !self.secure
            || !self.is_active(operation)
            || self.expire(now)
            || self.state != State::Waiting
        {
            return SecureNotificationResult::Ignored;
        }
        let Some(reply) = self.reply.get_mut(..plaintext_len) else {
            return SecureNotificationResult::Rejected(DecodeError::InvalidFrame);
        };
        reply.copy_from_slice(&notification.plaintext_scratch[..plaintext_len]);
        let response = match ResponseDecoder::decode(
            self.expected,
            self.phase,
            &self.reply[..plaintext_len],
        ) {
            Ok(response) => response,
            Err(error) => return SecureNotificationResult::Rejected(error),
        };
        if self.mode == ReplyMode::Single {
            self.state = State::Complete(Completion::Reply(plaintext_len));
        }
        SecureNotificationResult::Notification(response)
    }

    /// Start a typed lifecycle/peripheral command after an explicit capability check.
    /// The command is encoded directly into caller-owned session storage.
    pub fn start_lifecycle(
        &mut self,
        command: LifecycleCommand<'_>,
        capability: OperationCapability,
        send_at: Ms,
        deadline: Ms,
    ) -> Result<OperationId, StartError> {
        match capability {
            OperationCapability::Supported => {}
            OperationCapability::Unsupported => return Err(StartError::UnsupportedOperation),
            OperationCapability::Unknown => return Err(StartError::CapabilityUnknown),
        }
        let (frame_len, _) = command
            .encoded_layout()
            .map_err(|_| StartError::InvalidLifecycleCommand)?;
        self.prepare_new_operation(frame_len, send_at, deadline)?;
        {
            let storage = self
                .tx
                .get_mut(..frame_len)
                .ok_or(StartError::FrameTooLarge)?;
            encode_lifecycle_command(command, storage).map_err(|error| match error {
                LifecycleError::BufferTooShort => StartError::FrameTooLarge,
                _ => StartError::InvalidLifecycleCommand,
            })?;
        }
        let generation = self
            .generation
            .checked_add(1)
            .ok_or(StartError::OperationIdsExhausted)?;
        self.generation = generation;
        self.tx_len = frame_len;
        self.expected = CommandOpcode(command.opcode());
        self.phase = SessionPhase::Reply;
        self.mode = if command.is_send_only() {
            ReplyMode::SendOnly
        } else {
            ReplyMode::Single
        };
        self.send_at = send_at;
        self.deadline = deadline;
        self.secure = false;
        self.state = State::Scheduled;
        Ok(OperationId(generation))
    }

    /// Start a typed `READ_MSD` request. Support is caller-supplied because the
    /// command's target coverage varies by firmware family.
    pub fn start_read_msd(
        &mut self,
        capability: OperationCapability,
        send_at: Ms,
        deadline: Ms,
    ) -> Result<OperationId, StartError> {
        match capability {
            OperationCapability::Supported => {}
            OperationCapability::Unsupported => return Err(StartError::UnsupportedOperation),
            OperationCapability::Unknown => return Err(StartError::CapabilityUnknown),
        }
        let frame = (wire::CMD_READ_MSD as u16).to_be_bytes();
        self.start(Request {
            frame: &frame,
            phase: SessionPhase::Reply,
            mode: ReplyMode::Single,
            send_at,
            deadline,
        })
    }

    pub(crate) fn prepare_new_operation(
        &self,
        frame_len: usize,
        send_at: Ms,
        deadline: Ms,
    ) -> Result<(), StartError> {
        if self.state != State::Idle {
            return Err(StartError::Busy);
        }
        if !is_valid_timing(send_at, deadline) {
            return Err(StartError::InvalidTiming);
        }
        if self.generation == u32::MAX {
            return Err(StartError::OperationIdsExhausted);
        }
        if frame_len > self.tx.len() {
            return Err(StartError::FrameTooLarge);
        }
        Ok(())
    }

    /// Offers each transmission exactly once and consumes each completion once.
    /// While the transport owns the send, poll returns its deadline as a timer.
    pub fn poll(&mut self, now: Ms) -> PollResult<'_> {
        self.expire(now);
        let operation = OperationId(self.generation);
        match self.state {
            State::Idle => PollResult::Idle,
            State::Scheduled if is_before(now, self.send_at) => PollResult::Timer {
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
                    Completion::Sent => Outcome::Sent,
                    Completion::Finished => Outcome::Finished,
                    Completion::Aborted => Outcome::Aborted,
                    Completion::TimedOut { frame_sent } => Outcome::TimedOut { frame_sent },
                    Completion::TransportFailed => Outcome::TransportFailed,
                    Completion::Disconnected { frame_sent } => Outcome::Disconnected { frame_sent },
                    Completion::ReplyTooLarge => Outcome::ReplyTooLarge,
                    Completion::SecureSessionGone => Outcome::SecureSessionGone,
                    Completion::SecureFailure(failure) => Outcome::SecureFailure(failure),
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
            (State::Sending, TransportEvent::Sent) => {
                if self.mode == ReplyMode::SendOnly {
                    self.state = State::Complete(Completion::Sent);
                } else {
                    self.state = State::Waiting;
                }
            }
            (State::Sending, TransportEvent::SendFailed) => {
                self.state = State::Complete(Completion::TransportFailed);
            }
            (State::Waiting, TransportEvent::Disconnected) => {
                self.state = State::Complete(Completion::Disconnected { frame_sent: true });
            }
            (State::Scheduled | State::Sending, TransportEvent::Disconnected) => {
                self.state = State::Complete(Completion::Disconnected { frame_sent: false });
            }
            (_, TransportEvent::TimerElapsed) => return EventResult::Ignored,
            (State::Waiting, TransportEvent::Notification(frame)) => {
                if self.secure {
                    if frame.len() == 3
                        && frame[0] == wire::RESP_ACK as u8
                        && frame[1] == self.expected.0 as u8
                        && frame[2] == wire::RESP_AUTH_REQUIRED as u8
                    {
                        self.state = State::Complete(Completion::SecureSessionGone);
                        return EventResult::Applied;
                    }
                    if frame.len() == 3
                        && frame[0] == wire::RESP_NACK as u8
                        && frame[1] == self.expected.0 as u8
                        && frame[2] == wire::RESP_AUTH_REQUIRED as u8
                    {
                        self.state =
                            State::Complete(Completion::SecureFailure(SecureFailure::Oversize));
                        return EventResult::Applied;
                    }
                    if (frame.len() == 3 || (frame.len() == 4 && frame[3] == 0))
                        && frame[0] == wire::RESP_NACK as u8
                        && frame[1] == self.expected.0 as u8
                        && frame[2] == SEC2_ENGINE_FAULT
                    {
                        self.state =
                            State::Complete(Completion::SecureFailure(SecureFailure::CryptoEngine));
                        return EventResult::Applied;
                    }
                    return EventResult::Rejected(DecodeError::UnexpectedResponse);
                }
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

    // Reuse the same operation ID for each frame in a streaming operation.
    pub(crate) fn prepare_stream_frame(
        &mut self,
        operation: OperationId,
        now: Ms,
        frame_len: usize,
    ) -> Result<(), StartError> {
        if !self.is_active(operation)
            || self.state != State::Waiting
            || self.mode != ReplyMode::Stream
        {
            return Err(StartError::Busy);
        }
        if !is_before(now, self.deadline) {
            return Err(StartError::InvalidTiming);
        }
        if frame_len < 2 {
            return Err(StartError::MissingOpcode);
        }
        if frame_len > self.tx.len() {
            return Err(StartError::FrameTooLarge);
        }
        Ok(())
    }

    pub(crate) fn queue_stream_frame(
        &mut self,
        operation: OperationId,
        now: Ms,
        frame: &[u8],
        phase: SessionPhase,
    ) -> Result<(), StartError> {
        self.prepare_stream_frame(operation, now, frame.len())?;
        let [high, low, ..] = frame else {
            return Err(StartError::MissingOpcode);
        };
        if *high != 0 {
            return Err(StartError::UnsupportedOpcode);
        }
        self.tx[..frame.len()].copy_from_slice(frame);
        self.tx_len = frame.len();
        self.expected = CommandOpcode(u16::from(*low));
        self.phase = phase;
        self.send_at = now;
        self.state = State::Scheduled;
        self.secure = false;
        Ok(())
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
        if !is_before(now, self.deadline) && self.is_active(OperationId(self.generation)) {
            let frame_sent = self.state == State::Waiting;
            self.state = State::Complete(Completion::TimedOut { frame_sent });
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::{OperationId, ReplyMode, Request, Session, SessionPhase, StartError};

    #[test]
    fn operation_generation_stops_at_u32_max() {
        let mut tx = [0; 2];
        let mut reply = [];
        let mut session = Session::new(&mut tx, &mut reply);
        session.generation = u32::MAX - 1;
        let request = Request {
            frame: &[0, 0x40],
            phase: SessionPhase::Reply,
            mode: ReplyMode::Single,
            send_at: 0,
            deadline: 1,
        };

        assert_eq!(session.start(request), Ok(OperationId(u32::MAX)));
        session.state = super::State::Idle;
        assert_eq!(
            session.start(request),
            Err(StartError::OperationIdsExhausted)
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::{
        Completion, EventResult, Ms, OperationId, Outcome, PollResult, ReplyMode, Request,
        ResumeError, Session, SessionPhase, StartError, State, TransportEvent,
    };

    const FRAME_LEN: usize = 2;
    const MAX_BUF_LEN: usize = 6;
    const READ_MSD_FRAME: [u8; FRAME_LEN] = [0x00, 0x46];
    const READ_MSD_ACK: [u8; 5] = [0x00, 0x46, 0x01, 0x02, 0x03];
    const HALF_RANGE_U64: u64 = 1u64 << 31;
    const MOD_U64: u64 = 1u64 << 32;

    /// Independent widened 64-bit modular forward distance oracle.
    fn modular_delta(origin: Ms, target: Ms) -> u64 {
        (u64::from(target) + MOD_U64 - u64::from(origin)) & (MOD_U64 - 1)
    }

    fn oracle_strictly_before(origin: Ms, target: Ms) -> bool {
        let delta = modular_delta(origin, target);
        delta > 0 && delta < HALF_RANGE_U64
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn proof_session_deadline_update_boundaries_and_expiry_precedence() {
        let mut tx = [0u8; MAX_BUF_LEN];
        let mut reply = [0u8; MAX_BUF_LEN];
        let mut session = Session::new(&mut tx, &mut reply);
        assert_eq!(session.active_operation(), None);

        let send_at: Ms = kani::any();
        let initial_window: u32 = kani::any();
        kani::assume(initial_window > 0 && initial_window < (HALF_RANGE_U64 as u32));
        let deadline = send_at.wrapping_add(initial_window);

        let op = session
            .start(Request {
                frame: &READ_MSD_FRAME,
                phase: SessionPhase::Reply,
                mode: ReplyMode::Single,
                send_at,
                deadline,
            })
            .unwrap();
        assert_eq!(session.active_operation(), Some(op));
        assert_eq!(
            session.poll(send_at),
            PollResult::Transmit {
                operation: op,
                frame: &READ_MSD_FRAME,
            }
        );
        assert_eq!(
            session.on_event(op, send_at, TransportEvent::Sent),
            EventResult::Applied
        );

        let progress_now: Ms = kani::any();
        let new_deadline: Ms = kani::any();
        let use_extend: bool = kani::any();

        let expired = !oracle_strictly_before(progress_now, deadline);
        let valid_window = oracle_strictly_before(progress_now, new_deadline);
        let monotonic_ok = !oracle_strictly_before(new_deadline, deadline);

        let res = if use_extend {
            session.extend_deadline(progress_now, new_deadline)
        } else {
            session.set_deadline(progress_now, new_deadline)
        };

        if expired {
            assert_eq!(res, Err(StartError::Busy));
            assert_eq!(
                session.state,
                State::Complete(Completion::TimedOut { frame_sent: true })
            );
            assert_eq!(session.active_operation(), None);
            kani::cover!(modular_delta(progress_now, deadline) == 0);
            kani::cover!(modular_delta(progress_now, deadline) == HALF_RANGE_U64);
        } else if !valid_window || (use_extend && !monotonic_ok) {
            assert_eq!(res, Err(StartError::InvalidTiming));
            assert_eq!(session.deadline, deadline);
            assert_eq!(session.active_operation(), Some(op));
            kani::cover!(modular_delta(progress_now, new_deadline) == 0);
            kani::cover!(modular_delta(progress_now, new_deadline) == HALF_RANGE_U64);
            kani::cover!(modular_delta(progress_now, new_deadline) == MOD_U64 - 1);
            kani::cover!(use_extend && valid_window && !monotonic_ok);
        } else {
            assert_eq!(res, Ok(()));
            assert_eq!(session.deadline, new_deadline);
            assert_eq!(session.active_operation(), Some(op));
            kani::cover!(modular_delta(progress_now, new_deadline) == 1);
            kani::cover!(modular_delta(progress_now, new_deadline) == HALF_RANGE_U64 - 1);
            kani::cover!(!use_extend && !monotonic_ok);
            kani::cover!(send_at > deadline);
        }
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn proof_session_pause_resume_step_equivalence_and_boundaries() {
        let mut tx_direct = [0u8; MAX_BUF_LEN];
        let mut reply_direct = [0u8; MAX_BUF_LEN];
        let mut tx_paused = [0u8; MAX_BUF_LEN];
        let mut reply_paused = [0u8; MAX_BUF_LEN];

        let send_at: Ms = 0xFFFF_FFFC;
        let deadline: Ms = 100;
        let req = Request {
            frame: &READ_MSD_FRAME,
            phase: SessionPhase::Reply,
            mode: ReplyMode::Single,
            send_at,
            deadline,
        };

        let mut direct = Session::new(&mut tx_direct, &mut reply_direct);
        let op_d = direct.start(req).unwrap();

        let mut paused = Session::new(&mut tx_paused, &mut reply_paused);
        let op_p = paused.start(req).unwrap();
        assert_eq!(op_d, op_p);

        // Pause/resume at Scheduled: check 1-byte-short and exact-capacity buffers.
        let saved = paused.into_state();
        assert_eq!(
            Session::resume(saved, &mut tx_paused[..FRAME_LEN - 1], &mut reply_paused).err(),
            Some(ResumeError::BufferTooSmall)
        );
        let saved = {
            let mut tmp = Session::new(&mut tx_paused, &mut reply_paused);
            let _ = tmp.start(req).unwrap();
            tmp.into_state()
        };
        let mut paused =
            Session::resume(saved, &mut tx_paused[..FRAME_LEN], &mut reply_paused).unwrap();
        assert_eq!(direct.poll(send_at), paused.poll(send_at));

        // Pause/resume at Sending.
        let saved = paused.into_state();
        let mut paused = Session::resume(saved, &mut tx_paused, &mut reply_paused).unwrap();
        assert_eq!(
            direct.on_event(
                OperationId(op_d.0.wrapping_add(1)),
                send_at,
                TransportEvent::Sent
            ),
            EventResult::Ignored
        );
        assert_eq!(
            paused.on_event(
                OperationId(op_p.0.wrapping_add(1)),
                send_at,
                TransportEvent::Sent
            ),
            EventResult::Ignored
        );
        assert_eq!(
            direct.on_event(op_d, send_at, TransportEvent::Sent),
            paused.on_event(op_p, send_at, TransportEvent::Sent)
        );

        // Pause/resume at Waiting.
        let saved = paused.into_state();
        let mut paused = Session::resume(saved, &mut tx_paused, &mut reply_paused).unwrap();
        assert_eq!(direct.poll(10), paused.poll(10));
        assert!(matches!(
            direct.on_event(op_d, 20, TransportEvent::Notification(&READ_MSD_ACK)),
            EventResult::Notification(_)
        ));
        assert!(matches!(
            paused.on_event(op_p, 20, TransportEvent::Notification(&READ_MSD_ACK)),
            EventResult::Notification(_)
        ));
        assert_eq!(direct.active_operation(), None);
        assert_eq!(paused.active_operation(), None);

        // Pause/resume at Complete(Reply): check 1-byte-short and exact-capacity reply buffer.
        let saved_complete = paused.into_state();
        assert_eq!(
            Session::resume(
                saved_complete,
                &mut tx_paused,
                &mut reply_paused[..READ_MSD_ACK.len() - 1]
            )
            .err(),
            Some(ResumeError::BufferTooSmall)
        );
        // Re-run to Complete(Reply) and resume with exact reply length.
        let mut paused2 = Session::new(&mut tx_paused, &mut reply_paused);
        let op2 = paused2.start(req).unwrap();
        let _ = paused2.poll(send_at);
        let _ = paused2.on_event(op2, send_at, TransportEvent::Sent);
        let _ = paused2.on_event(op2, 20, TransportEvent::Notification(&READ_MSD_ACK));
        let saved2 = paused2.into_state();
        let mut paused2 = Session::resume(
            saved2,
            &mut tx_paused,
            &mut reply_paused[..READ_MSD_ACK.len()],
        )
        .unwrap();
        assert_eq!(
            direct.poll(20),
            PollResult::Complete {
                operation: op_d,
                outcome: Outcome::Reply(&READ_MSD_ACK),
            }
        );
        assert_eq!(
            paused2.poll(20),
            PollResult::Complete {
                operation: op2,
                outcome: Outcome::Reply(&READ_MSD_ACK),
            }
        );
    }
}
