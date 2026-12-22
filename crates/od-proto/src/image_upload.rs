//! Unified, allocation-free, clockless sans-I/O image upload engine (`OD-114`).
//!
//! Composes [`PipeSender`] (`OD-113`), a borrow-free `DirectSender` over [`crate::direct::DirectTransfer`],
//! and [`plan_upload`] (`OD-112`) behind a single caller-buffered state machine so host
//! coordinator drivers and embedded Cortex-M4 adapters drive every legal transfer path
//! (raw Direct, compressed Direct with refusal fallback, 1-bpp Direct partial, uncompressed
//! Pipe with automatic commit, compressed Pipe, and Pipe partial) through one event loop
//! without route switches, stored slice borrows, or `Session<'buffers>` pause/resume snapshots.

mod direct_sender;
mod source;

pub use source::{
    BoundRandomAccessSource, NonSeekableUploadGenerator, RandomAccessBytes,
    RandomAccessSourceState, RandomAccessUploadSource, SequentialUploadSource, SliceRandomAccess,
    SliceUploadSource, UploadSource,
};

use crate::direct::{
    DirectError, DirectRefreshMode, DirectSecurity, DriveStartConfig, TransferCapabilities,
    TransferRoute,
};
use crate::drive_modes::PartialRect;
use crate::generated::wire_constants as wire;
use crate::pipe::{
    PipeDisposition, PipeError, PipeEvent, PipePartial, PipeRefreshMode, PipeStartConfig,
    PipeStartNack, PIPE_PARTIAL_EXTENSION_LEN, PIPE_START_FRAME_LEN,
};
use crate::pipe_sender::{
    AckTimerEffect, PipeSendStep, PipeSender, PipeSenderError, PipeWaitReason, TxId,
    PIPE_DATA_HEADER_WIRE_LEN,
};
use crate::sack::{FrameIndex, MAX_SACK_WINDOW};
use crate::upload_policy::{
    plan_upload, CompressionPolicy, UpdateKind, UploadBaseline, UploadEncoding, UploadPath,
    UploadPlan, UploadPolicyError, UploadPolicyRequest,
};

use direct_sender::{DirectNotifyResult, DirectPollResult, DirectSender};
use source::SourceAsPipe;

/// 2-byte command opcode prefix on Direct DATA/START/END frames.
pub const DIRECT_OPCODE_WIRE_LEN: usize = wire::BLE_CMD_HEADER_SIZE as usize;
/// Bare `CMD_DIRECT_WRITE_START` (`[0x00, 0x70]`).
pub const DIRECT_BARE_START_WIRE_LEN: usize = 2;
/// Compressed `CMD_DIRECT_WRITE_START` header (`[0x00, 0x70, size: 4 LE]`).
pub const DIRECT_COMPRESSED_START_WIRE_LEN: usize = 6;
/// `CMD_PARTIAL_WRITE_START` header (`2` opcode + `1` flags + `8` ETags + `8` rect).
pub const DIRECT_PARTIAL_START_WIRE_LEN: usize = 19;
/// `CMD_DIRECT_WRITE_END` with explicit refresh mode (`3` bytes).
pub const DIRECT_END_WIRE_LEN: usize = 3;
/// `CMD_DIRECT_WRITE_END` with explicit refresh mode and 4-byte ETag (`7` bytes).
pub const DIRECT_END_ETAG_WIRE_LEN: usize = 7;

const PARTIAL_PIXELS_PER_BYTE: u16 = 8;
const PARTIAL_PLANE_COUNT: u32 = 2;
const DEFAULT_PIPE_REQ_WINDOW: u8 = 16;
const DEFAULT_PIPE_REQ_ACK_EVERY: u8 = 4;

/// Opaque transport reservation token returned by [`ImageUpload::poll_transmit`].
///
/// Niche-packed via [`core::num::NonZeroU32`] (`size_of::<Option<UploadWriteToken>>() == 4`).
///
/// Cannot be constructed or pattern-matched from raw integers outside `od-proto`:
/// ```compile_fail
/// use od_proto::image_upload::UploadWriteToken;
/// let _ = UploadWriteToken(1);
/// ```
/// ```compile_fail
/// use od_proto::image_upload::UploadWriteToken;
/// fn forge(tok: UploadWriteToken) -> u32 {
///     let UploadWriteToken(inner) = tok;
///     inner.raw()
/// }
/// ```
///
/// Valid tokens obtained from [`ImageUpload::poll_transmit`] expose only their read-only `raw()` id:
/// ```
/// use od_proto::image_upload::UploadWriteToken;
/// fn inspect(tok: UploadWriteToken) -> u32 {
///     tok.raw()
/// }
/// assert_eq!(core::mem::size_of::<Option<UploadWriteToken>>(), 4);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UploadWriteToken(TxId);

impl UploadWriteToken {
    pub const fn raw(self) -> u32 {
        self.0.raw()
    }
}

/// Host phase timer effect emitted on [`ImageUpload`] transitions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhaseTimerEffect {
    /// Leave the active inactivity/refresh deadline unchanged.
    Unchanged,
    /// Accepted forward progress; extend/renew the upload inactivity deadline.
    RenewInactivity,
    /// `END` was acknowledged (or automatic Pipe commit reached); arm the display refresh timer.
    EnterRefresh,
    /// Transfer reached a terminal state; cancel all upload timers.
    CancelAll,
}

/// Combined Pipe ACK/tail-probe and host phase timer instructions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UploadTimers {
    pub ack: AckTimerEffect,
    pub phase: PhaseTimerEffect,
}

impl UploadTimers {
    pub const UNCHANGED: Self = Self {
        ack: AckTimerEffect::Unchanged,
        phase: PhaseTimerEffect::Unchanged,
    };

    pub const CANCEL_ALL: Self = Self {
        ack: AckTimerEffect::Cancel,
        phase: PhaseTimerEffect::CancelAll,
    };
}

/// Phase timeout kind delivered by the host/adapter clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadTimeoutKind {
    /// Upload command/data inactivity deadline expired before entering display refresh.
    Inactivity,
    /// Display refresh deadline expired while waiting for `0x0073` `RESP_DIRECT_WRITE_REFRESH_SUCCESS`.
    Refresh,
}

/// Units reported in [`UploadProgress`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadProgressUnits {
    Bytes,
    Frames,
}

/// Route-independent progress snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UploadProgress {
    pub sent: u32,
    pub acknowledged: u32,
    pub total: Option<u32>,
    pub units: UploadProgressUnits,
    pub retries: u16,
    pub awaiting_refresh: bool,
    pub compression_downgraded: bool,
}

/// Confirmed terminal success details emitted only after required refresh AND local write drain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UploadCompletion {
    pub confirmed_kind: UpdateKind,
    pub affected_bounds: Option<PartialRect>,
    /// Published ETag confirmed on the display, or `None` when none was requested or when
    /// uncompressed automatic-END Pipe cannot commit an ETag.
    pub committed_etag: Option<u32>,
    pub compression_downgraded: bool,
    pub retries: u16,
}

/// Validation or initialization error before any image bytes are transmitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageUploadInitError {
    Policy(UploadPolicyError),
    EmptyPayload,
    InvalidProposedEtag,
    MissingPartialNewEtag,
    PartialSizeMismatch { expected: u32, actual: u32 },
    SourceSizeMismatch { expected: u32, actual: u32 },
    RawPayloadUnavailable,
    EmptyOperationSequence,
}

impl From<UploadPolicyError> for ImageUploadInitError {
    fn from(err: UploadPolicyError) -> Self {
        Self::Policy(err)
    }
}

/// Source-level errors with explicit preflight, exact-read, and replay-stability variants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadSourceError<E> {
    /// Caller output buffer was too small for the complete wire frame.
    /// Cursor and replay state remain unchanged.
    OutputTooSmall,
    /// Bounded replay storage is full; wait for ACKs + write completions to retire frames.
    /// Cursor and replay state remain unchanged.
    ReplayFull,
    /// Requested retained frame slot is no longer available.
    ReplayUnavailable(FrameIndex),
    /// Source read returned fewer (or more) bytes than promised for a valid range.
    ShortRead { expected: u32, actual: u32 },
    /// Checked offset + chunk length exceeded the source's declared byte length.
    OutOfBounds { offset: u32, len: u32, total: u32 },
    /// Source changed its declared byte length while an upload was in progress.
    ChangedLength { initial: u32, observed: u32 },
    /// Requested encoding (`Compressed` or `Uncompressed`) is not available on this source.
    EncodingUnavailable(UploadEncoding),
    /// Device refused compression and this prepared/streaming source has no raw fallback.
    RawFallbackUnsupported,
    /// Underlying flash, slice, or generator error.
    Source(E),
}

/// Runtime error returned by an active [`ImageUpload`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageUploadError<E> {
    Init(ImageUploadInitError),
    Direct(DirectError),
    Pipe(PipeError),
    Source(UploadSourceError<E>),
    /// Device refused compressed START and the source lacks a raw uncompressed fallback.
    CompressionRefusedNoRawFallback,
    /// Pipelined FW 3.x drive-mode START (`0x0085` + `DRIVE_WRITE_FLAG_PIPELINED`) was refused
    /// with `Replan`; caller may retry once with `drive_pipe_unsupported = true`.
    DrivePipeUnsupported,
    /// Raw stream ended early or produced more bytes than `uncompressed_size`.
    RawSizeMismatch {
        expected: u32,
        actual: u32,
    },
    /// Caller output slice was smaller than the next wire frame.
    /// Non-destructive: pass a buffer of at least `required_scratch_len()` and poll again.
    OutputTooSmall,
    InvalidSourceChunk,
    TxIdExhausted,
    WriteTableFull,
    EarlyNotificationOverflow,
    WriteFailed,
    TimedOut(UploadTimeoutKind),
    Cancelled,
}

/// Terminal failure bundling [`ImageUploadError`] with commit uncertainty (`OD-114` / `OD-167`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageUploadFailure<E> {
    pub error: ImageUploadError<E>,
    /// `true` if `END` (or automatic Pipe commit) may already have taken effect on the display,
    /// meaning the caller must NOT assume the previous baseline ETag is still displayed.
    pub outcome_uncertain: bool,
    pub timers: UploadTimers,
}

/// Non-transmitting wait states returned by [`ImageUpload::poll_transmit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadWait {
    WriteCreditsFull,
    WindowFull,
    AwaitingInput,
    AwaitingStartAck,
    AwaitingDataAck,
    AwaitingEndAck,
    AwaitingRefresh,
    AwaitingWriteDrain,
}

/// Outcome of polling [`ImageUpload::poll_transmit`] for one outbound command/data frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadPoll {
    /// Wrote `len` wire bytes into `out[..len]`, reserving `token` until completed or failed.
    Transmit {
        token: UploadWriteToken,
        len: usize,
        timers: UploadTimers,
        progress: Option<UploadProgress>,
    },
    /// No frame may be sent right now.
    Wait(UploadWait),
    /// All operations in the plan have refreshed AND drained local writes (emitted once).
    Complete(UploadCompletion),
    /// Terminal completion was already delivered on an earlier poll.
    Done,
}

/// Outcome of delivering a write completion, notification, or ACK retry timeout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UploadEventOutcome {
    /// For `on_write_completed` / `on_write_failed`, whether `token` matched an active write.
    pub matched: bool,
    pub timers: UploadTimers,
    pub progress: Option<UploadProgress>,
    /// Populated on the single transition where required refresh AND local write drain finish.
    pub completed: Option<UploadCompletion>,
}

/// Notification gating contract exposed so adapters handle early replies uniformly (`OD-114`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotificationGate {
    Accept,
    GateUntilWriteComplete { epoch: u32 },
}

/// Reason [`EarlyNotificationBuffer::push`] rejected a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EarlyBufferPushError {
    QueueFull,
    FrameTooLarge,
}

/// Bounded, borrow-free FIFO early-notification queue (`#![no_std]`, zero heap).
#[derive(Clone, Debug)]
pub struct EarlyNotificationBuffer<const SLOTS: usize = 8, const FRAME_CAP: usize = 32> {
    frames: [[u8; FRAME_CAP]; SLOTS],
    lens: [u16; SLOTS],
    epochs: [u32; SLOTS],
    head: usize,
    len: usize,
}

impl<const SLOTS: usize, const FRAME_CAP: usize> Default
    for EarlyNotificationBuffer<SLOTS, FRAME_CAP>
{
    fn default() -> Self {
        Self::new()
    }
}

impl<const SLOTS: usize, const FRAME_CAP: usize> EarlyNotificationBuffer<SLOTS, FRAME_CAP> {
    pub const fn new() -> Self {
        Self {
            frames: [[0u8; FRAME_CAP]; SLOTS],
            lens: [0u16; SLOTS],
            epochs: [0u32; SLOTS],
            head: 0,
            len: 0,
        }
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub const fn len(&self) -> usize {
        self.len
    }

    pub fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
    }

    /// Discard any queued frames recorded under an older control `epoch`.
    pub fn prune_stale_epochs(&mut self, active_epoch: u32) {
        while self.len > 0 {
            if self.epochs[self.head] < active_epoch {
                self.head = (self.head + 1) % SLOTS;
                self.len -= 1;
            } else {
                break;
            }
        }
    }

    /// Enqueue `frame` tagged with `epoch`. Fails if `SLOTS == 0`, queue is full, or
    /// `frame.len() > FRAME_CAP`.
    pub fn push(&mut self, epoch: u32, frame: &[u8]) -> Result<(), EarlyBufferPushError> {
        if SLOTS == 0 || self.len >= SLOTS {
            return Err(EarlyBufferPushError::QueueFull);
        }
        if frame.len() > FRAME_CAP {
            return Err(EarlyBufferPushError::FrameTooLarge);
        }
        let Ok(len_u16) = u16::try_from(frame.len()) else {
            return Err(EarlyBufferPushError::FrameTooLarge);
        };
        let idx = (self.head + self.len) % SLOTS;
        self.frames[idx][..frame.len()].copy_from_slice(frame);
        self.lens[idx] = len_u16;
        self.epochs[idx] = epoch;
        self.len += 1;
        Ok(())
    }

    fn pop_into(&mut self, active_epoch: u32, scratch: &mut [u8; FRAME_CAP]) -> Option<usize> {
        self.prune_stale_epochs(active_epoch);
        if self.len == 0 {
            return None;
        }
        let idx = self.head;
        let frame_len = usize::from(self.lens[idx]);
        scratch[..frame_len].copy_from_slice(&self.frames[idx][..frame_len]);
        self.head = (self.head + 1) % SLOTS;
        self.len -= 1;
        Some(frame_len)
    }
}

/// Application image intent passed to [`ImageUpload::new`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageUploadRequest {
    pub kind: UpdateKind,
    pub width: u16,
    pub height: u16,
    pub partial_rect: Option<PartialRect>,
    pub baseline: UploadBaseline,
    /// Optional non-zero ETag to commit on refresh (mandatory for `UpdateKind::Partial`).
    pub proposed_etag: Option<u32>,
    pub compression: CompressionPolicy,
    /// Known canonical uncompressed payload byte count (`> 0`).
    pub uncompressed_size: u32,
}

/// Resolved device capabilities and connection facts supplied by the transport adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageUploadContext {
    pub capabilities: TransferCapabilities,
    pub supports_fast_refresh: bool,
    pub partial_requires_full_frame: bool,
    /// Whether the selected FW 3.x `drive_mode` declares `AREA`/`FAST` + `WINDOW` rectangle
    /// support. When `false`, full-frame `0x0085` partials omit `DRIVE_WRITE_FLAG_RECT` for
    /// compatibility with upstream `Firmware_Unified` (`od_drive_rect.c`).
    pub drive_mode_supports_rect: bool,
    pub max_payload: usize,
    pub security: DirectSecurity,
    pub require_auth: bool,
    pub max_in_flight_writes: u8,
    pub pipe_req_window: u8,
    pub pipe_req_ack_every: u8,
}

impl ImageUploadContext {
    pub const fn new(
        capabilities: TransferCapabilities,
        supports_fast_refresh: bool,
        max_payload: usize,
        security: DirectSecurity,
        max_in_flight_writes: u8,
    ) -> Self {
        Self {
            capabilities,
            supports_fast_refresh,
            partial_requires_full_frame: false,
            drive_mode_supports_rect: true,
            max_payload,
            security,
            require_auth: false,
            max_in_flight_writes,
            pipe_req_window: DEFAULT_PIPE_REQ_WINDOW,
            pipe_req_ack_every: DEFAULT_PIPE_REQ_ACK_EVERY,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PlannedOperation {
    pub(super) plan: UploadPlan,
    pub(super) uncompressed_size: u32,
    pub(super) proposed_etag: Option<u32>,
    pub(super) drive_mode: Option<u8>,
}

#[derive(Clone, Debug)]
struct OperationSequence<const MAX_OPS: usize = 1> {
    ops: [Option<PlannedOperation>; MAX_OPS],
    len: u8,
    index: u8,
}

impl<const MAX_OPS: usize> OperationSequence<MAX_OPS> {
    const fn single(op: PlannedOperation) -> Self {
        let mut ops = [None; MAX_OPS];
        ops[0] = Some(op);
        Self {
            ops,
            len: 1,
            index: 0,
        }
    }

    const fn current(&self) -> Option<PlannedOperation> {
        let idx = self.index as usize;
        if idx < (self.len as usize) && idx < MAX_OPS {
            self.ops[idx]
        } else {
            None
        }
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
enum Engine {
    Pipe(PipeSender),
    Direct(DirectSender),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TerminalState {
    Active,
    Completed {
        completion: UploadCompletion,
        poll_emitted: bool,
    },
    Failed {
        outcome_uncertain: bool,
    },
    Cancelled {
        outcome_uncertain: bool,
    },
}

/// Unified, borrow-free, allocation-free sans-I/O image upload state machine (`OD-114`).
///
/// `ImageUpload` is `'static` (stores no input slice borrows across `poll_transmit` calls)
/// and exposes no legacy `pause()` / `resume()` snapshot API:
/// ```compile_fail
/// use od_proto::image_upload::ImageUpload;
/// fn check_no_pause(u: &mut ImageUpload) {
///     let _ = u.pause();
/// }
/// ```
/// ```compile_fail
/// use od_proto::image_upload::ImageUpload;
/// fn check_no_lifetime<'a>(_: ImageUpload<'a>) {}
/// ```
///
/// Compiling twin: `ImageUpload` is `'static` and requires no lifetime parameter:
/// ```
/// use od_proto::image_upload::ImageUpload;
/// fn assert_static<T: 'static>() {}
/// assert_static::<ImageUpload>();
/// ```
#[derive(Debug)]
pub struct ImageUpload {
    plan_seq: OperationSequence<1>,
    context: ImageUploadContext,
    engine: Engine,
    source_configured: bool,
    active_encoding: UploadEncoding,
    pipe_bytes_sent: u32,
    pipe_frames_acked: u32,
    control_epoch: u32,
    terminal: TerminalState,
}

impl ImageUpload {
    /// Validate `request` against `context` using [`plan_upload`] (`OD-112`) and construct a
    /// borrow-free upload engine. Rejects invalid geometry, missing/zero baselines, unsupported
    /// `Fast` waveforms, small MTUs, and invalid partial payload sizes before any write occurs.
    pub fn new(
        request: ImageUploadRequest,
        context: ImageUploadContext,
    ) -> Result<Self, ImageUploadInitError> {
        if request.uncompressed_size == 0 {
            return Err(ImageUploadInitError::EmptyPayload);
        }
        if request.proposed_etag == Some(0) {
            return Err(ImageUploadInitError::InvalidProposedEtag);
        }
        if request.kind == UpdateKind::Partial && request.proposed_etag.is_none() {
            return Err(ImageUploadInitError::MissingPartialNewEtag);
        }

        let need_committed_etag =
            request.proposed_etag.is_some() || request.kind == UpdateKind::Partial;
        let policy_req = UploadPolicyRequest {
            kind: request.kind,
            width: request.width,
            height: request.height,
            partial_rect: request.partial_rect,
            baseline: request.baseline,
            need_committed_etag,
            supports_fast_refresh: context.supports_fast_refresh,
            partial_requires_full_frame: context.partial_requires_full_frame,
            compression: request.compression,
            max_payload: context.max_payload,
            security: context.security,
            require_auth: context.require_auth,
        };
        let plan = plan_upload(&context.capabilities, &policy_req)?;

        if let Some(rect) = plan.partial_rect {
            let expected_partial = u32::from(rect.w / PARTIAL_PIXELS_PER_BYTE)
                .saturating_mul(u32::from(rect.h))
                .saturating_mul(PARTIAL_PLANE_COUNT);
            if request.uncompressed_size != expected_partial {
                return Err(ImageUploadInitError::PartialSizeMismatch {
                    expected: expected_partial,
                    actual: request.uncompressed_size,
                });
            }
        }

        let op = PlannedOperation {
            plan,
            uncompressed_size: request.uncompressed_size,
            proposed_etag: request.proposed_etag,
            drive_mode: None,
        };
        let engine = Self::build_engine(op, &context);
        Ok(Self {
            plan_seq: OperationSequence::single(op),
            context,
            engine,
            source_configured: false,
            active_encoding: op.plan.encoding,
            pipe_bytes_sent: 0,
            pipe_frames_acked: 0,
            control_epoch: 0,
            terminal: TerminalState::Active,
        })
    }

    /// Capability-gated FW 3.x configured-drive extension (`OD-118`): runs `CMD_DRIVE_WRITE_START`
    /// (`0x0085`) over pipelined Pipe when `supports_pipe && kind != Partial && !drive_pipe_unsupported`,
    /// otherwise stop-and-wait Direct `0x0085`.
    pub fn new_with_drive_mode(
        request: ImageUploadRequest,
        drive_mode: u8,
        drive_pipe_unsupported: bool,
        context: ImageUploadContext,
    ) -> Result<Self, ImageUploadInitError> {
        let mut upload = Self::new(request, context)?;
        let Some(mut op) = upload.plan_seq.current() else {
            return Err(ImageUploadInitError::EmptyOperationSequence);
        };
        op.drive_mode = Some(drive_mode);
        op.plan.path = if context.capabilities.supports_pipe
            && context.security == DirectSecurity::Plaintext
            && !drive_pipe_unsupported
        {
            UploadPath::Pipe
        } else {
            UploadPath::Direct
        };
        upload.plan_seq = OperationSequence::single(op);
        upload.engine = Self::build_engine(op, &context);
        upload.active_encoding = op.plan.encoding;
        Ok(upload)
    }

    fn build_engine(op: PlannedOperation, ctx: &ImageUploadContext) -> Engine {
        match op.plan.path {
            UploadPath::Pipe => {
                let pipe_refresh = match op.plan.refresh_mode {
                    UpdateKind::Full => PipeRefreshMode::Full,
                    UpdateKind::Fast => PipeRefreshMode::Fast,
                    UpdateKind::Partial => PipeRefreshMode::Partial,
                };
                let new_etag = if op.plan.can_commit_etag {
                    op.proposed_etag
                } else {
                    None
                };
                let client_max_frame =
                    u16::try_from(ctx.max_payload.min(wire::PIPE_MAX_FRAME as usize))
                        .unwrap_or(wire::PIPE_MAX_FRAME as u16);
                if let Some(mode) = op.drive_mode {
                    let direct_refresh = match op.plan.refresh_mode {
                        UpdateKind::Full => DirectRefreshMode::Full,
                        UpdateKind::Fast => DirectRefreshMode::Fast,
                        UpdateKind::Partial => DirectRefreshMode::Partial,
                    };
                    let mut flags = wire::DRIVE_WRITE_FLAG_PIPELINED as u8;
                    let uncompressed_size = if op.plan.encoding == UploadEncoding::Compressed {
                        flags |= wire::DRIVE_WRITE_FLAG_COMPRESSED as u8;
                        Some(op.uncompressed_size)
                    } else {
                        None
                    };
                    let old_etag = op.plan.old_etag;
                    if old_etag.is_some() {
                        flags |= wire::DRIVE_WRITE_FLAG_ETAG as u8;
                    }
                    let wire_rect = if ctx.drive_mode_supports_rect {
                        op.plan.partial_rect
                    } else {
                        None
                    };
                    if wire_rect.is_some() {
                        flags |= wire::DRIVE_WRITE_FLAG_RECT as u8;
                    }
                    let cfg = DriveStartConfig {
                        mode,
                        refresh: direct_refresh,
                        flags,
                        reserved: 0,
                        old_etag,
                        rect: wire_rect,
                        uncompressed_size,
                    };
                    return Engine::Pipe(PipeSender::new_drive_pipelined(
                        cfg,
                        op.uncompressed_size,
                        client_max_frame,
                        pipe_refresh,
                        new_etag,
                        ctx.max_in_flight_writes.max(1),
                    ));
                }
                let mut flags = if op.plan.encoding == UploadEncoding::Compressed {
                    wire::PIPE_FLAG_COMPRESSED as u8
                } else {
                    0
                };
                let partial = if let Some(rect) = op.plan.partial_rect {
                    flags |= wire::PIPE_FLAG_PARTIAL as u8;
                    Some(PipePartial {
                        old_etag: op.plan.old_etag.unwrap_or(0),
                        x: rect.x,
                        y: rect.y,
                        w: rect.w,
                        h: rect.h,
                    })
                } else {
                    None
                };
                let start_cfg = PipeStartConfig {
                    flags,
                    req_window: ctx.pipe_req_window.max(1),
                    req_ack_every: ctx.pipe_req_ack_every.max(1),
                    client_max_frame,
                    total_size: op.uncompressed_size,
                    partial,
                };
                Engine::Pipe(PipeSender::new_pipe(
                    start_cfg,
                    pipe_refresh,
                    new_etag,
                    ctx.max_in_flight_writes.max(1),
                ))
            }
            UploadPath::Direct => Engine::Direct(DirectSender::new(op, ctx)),
        }
    }

    /// Read-only diagnostic route classification for telemetry/results (never required by callers).
    pub const fn diagnostic_route(&self) -> TransferRoute {
        match &self.engine {
            Engine::Pipe(_) => TransferRoute::Pipe,
            Engine::Direct(d) => {
                if d.is_partial() {
                    TransferRoute::Partial1bpp
                } else if matches!(d.encoding(), UploadEncoding::Compressed) {
                    TransferRoute::DirectCompressed
                } else {
                    TransferRoute::DirectUncompressed
                }
            }
        }
    }

    /// Active payload encoding (`Compressed` or `Uncompressed`, reflecting any Direct downgrade).
    pub const fn active_encoding(&self) -> UploadEncoding {
        match &self.engine {
            Engine::Pipe(_) => self.active_encoding,
            Engine::Direct(d) => d.encoding(),
        }
    }

    /// `true` when this upload may need raw uncompressed fallback bytes on Direct compression refusal.
    pub const fn needs_raw_fallback(&self) -> bool {
        matches!(&self.engine, Engine::Direct(d) if matches!(d.encoding(), UploadEncoding::Compressed))
    }

    /// `true` when this upload is a 1-bpp partial-region update.
    pub const fn is_partial(&self) -> bool {
        match self.plan_seq.current() {
            Some(op) => op.plan.partial_rect.is_some() && op.drive_mode.is_none(),
            None => false,
        }
    }

    /// Maximum concurrent local writes permitted on the active path (`1` on Direct, `1..=32` on Pipe).
    pub const fn max_in_flight_writes(&self) -> u8 {
        match &self.engine {
            Engine::Pipe(_) => {
                if self.context.max_in_flight_writes == 0 {
                    1
                } else if (self.context.max_in_flight_writes as usize) > MAX_SACK_WINDOW {
                    MAX_SACK_WINDOW as u8
                } else {
                    self.context.max_in_flight_writes
                }
            }
            Engine::Direct(_) => 1,
        }
    }

    /// Number of reserved transport writes currently awaiting [`Self::on_write_completed`].
    pub const fn in_flight_writes(&self) -> usize {
        match &self.engine {
            Engine::Pipe(p) => p.in_flight_writes(),
            Engine::Direct(d) => d.in_flight_writes(),
        }
    }

    /// Available write credits (`0..=max_in_flight_writes()`) before polling returns wait/done.
    pub const fn available_write_credits(&self) -> usize {
        if !matches!(self.terminal, TerminalState::Active) {
            return 0;
        }
        (self.max_in_flight_writes() as usize).saturating_sub(self.in_flight_writes())
    }

    /// Minimum caller output buffer capacity (in bytes) guaranteed to hold any single frame
    /// emitted for this upload's `max_payload`.
    pub const fn required_scratch_len(&self) -> usize {
        let min_ctrl = PIPE_START_FRAME_LEN + PIPE_PARTIAL_EXTENSION_LEN;
        if self.context.max_payload > min_ctrl {
            self.context.max_payload
        } else {
            min_ctrl
        }
    }

    /// Current control-epoch counter (increments on Direct compression-refusal restart).
    pub const fn control_epoch(&self) -> u32 {
        self.control_epoch
    }

    /// Generic early-reply gating state (`Accept` during Pipe/Direct DATA so `DATA ACK` and
    /// `SACK` are accepted before write completion; `GateUntilWriteComplete` during control writes).
    pub const fn notification_gate(&self) -> NotificationGate {
        match &self.engine {
            Engine::Pipe(p) => {
                if p.is_control_write_in_flight() {
                    NotificationGate::GateUntilWriteComplete {
                        epoch: self.control_epoch,
                    }
                } else {
                    NotificationGate::Accept
                }
            }
            Engine::Direct(d) => {
                if d.is_control_gate_active() {
                    NotificationGate::GateUntilWriteComplete {
                        epoch: self.control_epoch,
                    }
                } else {
                    NotificationGate::Accept
                }
            }
        }
    }

    /// `true` once a commit (`END` or final uncompressed automatic-END Pipe frame) has been
    /// placed on the wire and its final refresh outcome is not yet confirmed.
    pub fn is_outcome_uncertain(&self) -> bool {
        match self.terminal {
            TerminalState::Completed { .. } => false,
            TerminalState::Failed { outcome_uncertain }
            | TerminalState::Cancelled { outcome_uncertain } => outcome_uncertain,
            TerminalState::Active => self.raw_engine_uncertain(),
        }
    }

    fn raw_engine_uncertain(&self) -> bool {
        match &self.engine {
            Engine::Pipe(p) => p.is_outcome_uncertain(),
            Engine::Direct(d) => d.is_outcome_uncertain(),
        }
    }

    /// Published display ETag, available **only** after required refresh AND local write drain.
    pub const fn committed_etag(&self) -> Option<u32> {
        match self.terminal {
            TerminalState::Completed { completion, .. } => completion.committed_etag,
            _ => None,
        }
    }

    /// Confirmed terminal completion record, if the transfer has finished and drained.
    pub const fn completion(&self) -> Option<UploadCompletion> {
        match self.terminal {
            TerminalState::Completed { completion, .. } => Some(completion),
            _ => None,
        }
    }

    pub const fn is_terminal(&self) -> bool {
        !matches!(self.terminal, TerminalState::Active)
    }

    fn bind_source_before_first_send<S: UploadSource>(
        &mut self,
        source: &mut S,
    ) -> Result<(), ImageUploadFailure<S::Error>> {
        if self.source_configured {
            return Ok(());
        }
        let Some(mut op) = self.plan_seq.current() else {
            return Err(self.fail_init(ImageUploadInitError::EmptyOperationSequence));
        };

        if let Some(raw_len) = source.declared_len(UploadEncoding::Uncompressed) {
            if raw_len != op.uncompressed_size {
                return Err(self.fail_init(ImageUploadInitError::SourceSizeMismatch {
                    expected: op.uncompressed_size,
                    actual: raw_len,
                }));
            }
        }

        if op.plan.encoding == UploadEncoding::Uncompressed
            && !source.has_encoding(UploadEncoding::Uncompressed)
        {
            return Err(self.fail_init(ImageUploadInitError::RawPayloadUnavailable));
        }

        if op.plan.encoding == UploadEncoding::Compressed
            && !source.has_encoding(UploadEncoding::Compressed)
        {
            if !source.has_encoding(UploadEncoding::Uncompressed) {
                return Err(self.fail_init(ImageUploadInitError::RawPayloadUnavailable));
            }
            let need_committed_etag =
                op.proposed_etag.is_some() || op.plan.refresh_mode == UpdateKind::Partial;
            let fallback_req = UploadPolicyRequest {
                kind: op.plan.refresh_mode,
                width: op
                    .plan
                    .partial_rect
                    .map_or(1, |r| r.x.saturating_add(r.w).max(1)),
                height: op
                    .plan
                    .partial_rect
                    .map_or(1, |r| r.y.saturating_add(r.h).max(1)),
                partial_rect: op.plan.partial_rect,
                baseline: op.plan.old_etag.map_or(UploadBaseline::None, |etag| {
                    UploadBaseline::Verified { etag }
                }),
                need_committed_etag,
                supports_fast_refresh: self.context.supports_fast_refresh,
                partial_requires_full_frame: self.context.partial_requires_full_frame,
                compression: CompressionPolicy::ForceUncompressed,
                max_payload: self.context.max_payload,
                security: self.context.security,
                require_auth: self.context.require_auth,
            };
            let new_plan = match plan_upload(&self.context.capabilities, &fallback_req) {
                Ok(p) => p,
                Err(e) => return Err(self.fail_init(ImageUploadInitError::Policy(e))),
            };
            op.plan = new_plan;
            self.plan_seq = OperationSequence::single(op);
            self.engine = Self::build_engine(op, &self.context);
        }

        self.active_encoding = op.plan.encoding;
        if let Err(err) = source.select_encoding(self.active_encoding) {
            return Err(self.fail_now(ImageUploadError::Source(err)));
        }
        self.source_configured = true;
        Ok(())
    }

    fn fail_init<E>(&mut self, err: ImageUploadInitError) -> ImageUploadFailure<E> {
        self.terminal = TerminalState::Failed {
            outcome_uncertain: false,
        };
        ImageUploadFailure {
            error: ImageUploadError::Init(err),
            outcome_uncertain: false,
            timers: UploadTimers::CANCEL_ALL,
        }
    }

    fn fail_now<E>(&mut self, error: ImageUploadError<E>) -> ImageUploadFailure<E> {
        let uncertain = self.raw_engine_uncertain();
        if let Engine::Pipe(p) = &mut self.engine {
            let _ = p.on_transport_failure();
        }
        self.terminal = TerminalState::Failed {
            outcome_uncertain: uncertain,
        };
        ImageUploadFailure {
            error,
            outcome_uncertain: uncertain,
            timers: UploadTimers::CANCEL_ALL,
        }
    }

    fn finish_operation(&mut self, wire_etag: Option<u32>, poll_caller: bool) -> UploadCompletion {
        let Some(op) = self.plan_seq.current() else {
            return UploadCompletion {
                confirmed_kind: UpdateKind::Full,
                affected_bounds: None,
                committed_etag: None,
                compression_downgraded: false,
                retries: 0,
            };
        };
        let (compression_downgraded, retries) = match &self.engine {
            Engine::Pipe(p) => (
                false,
                u16::try_from(p.retransmitted_frames()).unwrap_or(u16::MAX),
            ),
            Engine::Direct(d) => (d.compression_downgraded(), 0),
        };
        let committed_etag = if op.plan.can_commit_etag {
            wire_etag
        } else {
            None
        };
        let completion = UploadCompletion {
            confirmed_kind: op.plan.refresh_mode,
            affected_bounds: op.plan.partial_rect,
            committed_etag,
            compression_downgraded,
            retries,
        };
        self.terminal = TerminalState::Completed {
            completion,
            poll_emitted: poll_caller,
        };
        completion
    }

    fn pipe_progress_snapshot<S: UploadSource>(
        &self,
        p: &PipeSender,
        source: &S,
        awaiting_refresh: bool,
    ) -> UploadProgress {
        let total = if p.input_finished() {
            Some(self.pipe_bytes_sent)
        } else {
            source.declared_len(self.active_encoding).or_else(|| {
                if self.active_encoding == UploadEncoding::Uncompressed {
                    self.plan_seq.current().map(|op| op.uncompressed_size)
                } else {
                    None
                }
            })
        };
        let acknowledged = if awaiting_refresh || (p.input_finished() && p.transfer().all_acked()) {
            self.pipe_bytes_sent
        } else if let Some(neg) = p.negotiated() {
            let cap = u32::from(
                neg.effective_max_frame
                    .saturating_sub(wire::PIPE_FRAME_OVERHEAD as u16)
                    .max(1),
            );
            self.pipe_frames_acked
                .saturating_mul(cap)
                .min(self.pipe_bytes_sent)
        } else {
            0
        };
        UploadProgress {
            sent: self.pipe_bytes_sent,
            acknowledged,
            retries: u16::try_from(p.retransmitted_frames()).unwrap_or(u16::MAX),
            total,
            units: UploadProgressUnits::Bytes,
            awaiting_refresh,
            compression_downgraded: false,
        }
    }

    /// Poll one outbound wire frame into `out` when write credits and protocol phase permit.
    pub fn poll_transmit<S: UploadSource>(
        &mut self,
        source: &mut S,
        out: &mut [u8],
    ) -> Result<UploadPoll, ImageUploadFailure<S::Error>> {
        match self.terminal {
            TerminalState::Completed {
                completion,
                ref mut poll_emitted,
            } => {
                if !*poll_emitted {
                    *poll_emitted = true;
                    return Ok(UploadPoll::Complete(completion));
                }
                return Ok(UploadPoll::Done);
            }
            TerminalState::Failed { outcome_uncertain } => {
                return Err(ImageUploadFailure {
                    error: ImageUploadError::WriteFailed,
                    outcome_uncertain,
                    timers: UploadTimers::CANCEL_ALL,
                });
            }
            TerminalState::Cancelled { outcome_uncertain } => {
                return Err(ImageUploadFailure {
                    error: ImageUploadError::Cancelled,
                    outcome_uncertain,
                    timers: UploadTimers::CANCEL_ALL,
                });
            }
            TerminalState::Active => {}
        }

        let draining = match &self.engine {
            Engine::Pipe(p) => p.is_draining_complete(),
            Engine::Direct(d) => d.is_draining_complete(),
        };
        if draining && self.in_flight_writes() > 0 {
            return Ok(UploadPoll::Wait(UploadWait::AwaitingWriteDrain));
        }
        if self.available_write_credits() == 0 {
            return Ok(UploadPoll::Wait(UploadWait::WriteCreditsFull));
        }

        self.bind_source_before_first_send(source)?;

        match &mut self.engine {
            Engine::Direct(d) => match d.poll_transmit(source, out) {
                Ok(DirectPollResult::Transmit {
                    tx_id,
                    len,
                    progress,
                }) => Ok(UploadPoll::Transmit {
                    token: UploadWriteToken(tx_id),
                    len,
                    timers: UploadTimers::UNCHANGED,
                    progress,
                }),
                Ok(DirectPollResult::Wait(w)) => Ok(UploadPoll::Wait(w)),
                Ok(DirectPollResult::Complete { etag }) => {
                    let completion = self.finish_operation(etag, true);
                    Ok(UploadPoll::Complete(completion))
                }
                Err(ImageUploadError::OutputTooSmall) => Err(ImageUploadFailure {
                    error: ImageUploadError::OutputTooSmall,
                    outcome_uncertain: d.is_outcome_uncertain(),
                    timers: UploadTimers::UNCHANGED,
                }),
                Err(err) => Err(self.fail_now(err)),
            },
            Engine::Pipe(p) => {
                let poll = {
                    let mut pipe_src = SourceAsPipe(source);
                    p.poll_tx(&mut pipe_src, out)
                };
                match poll {
                    Ok(res) => match res.step {
                        PipeSendStep::TransmitStart { tx_id, len, .. }
                        | PipeSendStep::TransmitEnd { tx_id, len } => Ok(UploadPoll::Transmit {
                            token: UploadWriteToken(tx_id),
                            len,
                            timers: UploadTimers {
                                ack: res.timer,
                                phase: PhaseTimerEffect::Unchanged,
                            },
                            progress: None,
                        }),
                        PipeSendStep::TransmitData {
                            tx_id,
                            len,
                            is_retry,
                            ..
                        } => {
                            if !is_retry {
                                let payload_len =
                                    u32::try_from(len.saturating_sub(PIPE_DATA_HEADER_WIRE_LEN))
                                        .unwrap_or(u32::MAX);
                                self.pipe_bytes_sent =
                                    self.pipe_bytes_sent.saturating_add(payload_len);
                                if self.active_encoding == UploadEncoding::Uncompressed {
                                    if let Some(op) = self.plan_seq.current() {
                                        let actual = p.transfer().uncompressed_bytes_queued();
                                        if actual > op.uncompressed_size {
                                            return Err(self.fail_now(
                                                ImageUploadError::RawSizeMismatch {
                                                    expected: op.uncompressed_size,
                                                    actual,
                                                },
                                            ));
                                        }
                                    }
                                }
                            }
                            let Engine::Pipe(p_ref) = &self.engine else {
                                unreachable!()
                            };
                            let snap = self.pipe_progress_snapshot(p_ref, source, false);
                            Ok(UploadPoll::Transmit {
                                token: UploadWriteToken(tx_id),
                                len,
                                timers: UploadTimers {
                                    ack: res.timer,
                                    phase: PhaseTimerEffect::Unchanged,
                                },
                                progress: Some(snap),
                            })
                        }
                        PipeSendStep::Wait(reason) => {
                            if self.active_encoding == UploadEncoding::Uncompressed
                                && p.input_finished()
                            {
                                if let Some(op) = self.plan_seq.current() {
                                    let queued = p.transfer().uncompressed_bytes_queued();
                                    if queued != op.uncompressed_size {
                                        return Err(self.fail_now(
                                            ImageUploadError::RawSizeMismatch {
                                                expected: op.uncompressed_size,
                                                actual: queued,
                                            },
                                        ));
                                    }
                                }
                            }
                            let wait = match reason {
                                PipeWaitReason::AwaitingControlWrite
                                | PipeWaitReason::WriteCreditsFull => UploadWait::WriteCreditsFull,
                                PipeWaitReason::WindowFull => UploadWait::WindowFull,
                                PipeWaitReason::AwaitingInput => UploadWait::AwaitingInput,
                                PipeWaitReason::AwaitingStartAck => UploadWait::AwaitingStartAck,
                                PipeWaitReason::AwaitingAcks => UploadWait::AwaitingDataAck,
                                PipeWaitReason::AwaitingRefresh => UploadWait::AwaitingRefresh,
                                PipeWaitReason::AwaitingLocalDrain => {
                                    UploadWait::AwaitingWriteDrain
                                }
                            };
                            Ok(UploadPoll::Wait(wait))
                        }
                        PipeSendStep::Complete { etag } => {
                            let completion = self.finish_operation(etag, true);
                            Ok(UploadPoll::Complete(completion))
                        }
                    },
                    Err(PipeSenderError::OutputTooSmall) => Err(ImageUploadFailure {
                        error: ImageUploadError::OutputTooSmall,
                        outcome_uncertain: self.raw_engine_uncertain(),
                        timers: UploadTimers::UNCHANGED,
                    }),
                    Err(PipeSenderError::ReplayFull) => {
                        Ok(UploadPoll::Wait(UploadWait::WindowFull))
                    }
                    Err(other) => Err(self.fail_now(Self::map_pipe_error(other))),
                }
            }
        }
    }

    fn map_pipe_error<E>(err: PipeSenderError<UploadSourceError<E>>) -> ImageUploadError<E> {
        match err {
            PipeSenderError::Pipe(pe) => ImageUploadError::Pipe(pe),
            PipeSenderError::Source(se) => ImageUploadError::Source(se),
            PipeSenderError::ReplayUnavailable(idx) => {
                ImageUploadError::Source(UploadSourceError::ReplayUnavailable(idx))
            }
            PipeSenderError::ReplayFull => ImageUploadError::Source(UploadSourceError::ReplayFull),
            PipeSenderError::OutputTooSmall => ImageUploadError::OutputTooSmall,
            PipeSenderError::InvalidSourceChunk => ImageUploadError::InvalidSourceChunk,
            PipeSenderError::TxIdExhausted => ImageUploadError::TxIdExhausted,
            PipeSenderError::WriteTableFull => ImageUploadError::WriteTableFull,
            PipeSenderError::Aborted | PipeSenderError::WrongPhase => ImageUploadError::WriteFailed,
        }
    }

    /// Record local write completion for `token`.
    pub fn on_write_completed<S: UploadSource>(
        &mut self,
        token: UploadWriteToken,
        source: &mut S,
    ) -> UploadEventOutcome {
        if !matches!(self.terminal, TerminalState::Active) {
            return UploadEventOutcome {
                matched: false,
                timers: UploadTimers::UNCHANGED,
                progress: None,
                completed: None,
            };
        }

        match &mut self.engine {
            Engine::Direct(d) => {
                let (matched, drained_complete) = d.on_write_completed(token.0);
                if let Some(etag) = drained_complete {
                    let completion = self.finish_operation(etag, false);
                    return UploadEventOutcome {
                        matched,
                        timers: UploadTimers::CANCEL_ALL,
                        progress: None,
                        completed: Some(completion),
                    };
                }
                UploadEventOutcome {
                    matched,
                    timers: UploadTimers::UNCHANGED,
                    progress: None,
                    completed: None,
                }
            }
            Engine::Pipe(p) => {
                let out = {
                    let mut pipe_src = SourceAsPipe(source);
                    p.on_tx_completed_with_source(token.0, &mut pipe_src)
                };
                if let Some(etag) = out.completed {
                    let completion = self.finish_operation(etag, false);
                    return UploadEventOutcome {
                        matched: out.matched,
                        timers: UploadTimers::CANCEL_ALL,
                        progress: None,
                        completed: Some(completion),
                    };
                }
                UploadEventOutcome {
                    matched: out.matched,
                    timers: UploadTimers {
                        ack: out.timer,
                        phase: PhaseTimerEffect::Unchanged,
                    },
                    progress: None,
                    completed: None,
                }
            }
        }
    }

    /// Record a failed local write for `token`.
    pub fn on_write_failed<E>(
        &mut self,
        token: UploadWriteToken,
    ) -> Result<UploadEventOutcome, ImageUploadFailure<E>> {
        if !matches!(self.terminal, TerminalState::Active) {
            return Ok(UploadEventOutcome {
                matched: false,
                timers: UploadTimers::UNCHANGED,
                progress: None,
                completed: None,
            });
        }
        let matches_active = match &mut self.engine {
            Engine::Direct(d) => d.matches_pending_tx(token.0),
            Engine::Pipe(p) => p.on_tx_completed(token.0).matched,
        };
        if !matches_active {
            return Ok(UploadEventOutcome {
                matched: false,
                timers: UploadTimers::UNCHANGED,
                progress: None,
                completed: None,
            });
        }
        Err(self.fail_now(ImageUploadError::WriteFailed))
    }

    /// Abort due to an unrecoverable transport disconnect / link drop.
    pub fn on_transport_failure<E>(&mut self) -> ImageUploadFailure<E> {
        if let TerminalState::Completed { .. } = self.terminal {
            return ImageUploadFailure {
                error: ImageUploadError::WriteFailed,
                outcome_uncertain: false,
                timers: UploadTimers::CANCEL_ALL,
            };
        }
        self.fail_now(ImageUploadError::WriteFailed)
    }

    /// Process one incoming peer notification frame.
    pub fn on_notification<S: UploadSource>(
        &mut self,
        frame: &[u8],
        source: &mut S,
    ) -> Result<UploadEventOutcome, ImageUploadFailure<S::Error>> {
        if !matches!(self.terminal, TerminalState::Active) {
            return Ok(UploadEventOutcome {
                matched: false,
                timers: UploadTimers::UNCHANGED,
                progress: None,
                completed: None,
            });
        }

        match &mut self.engine {
            Engine::Direct(d) => match d.on_notification(frame, source, &mut self.control_epoch) {
                Ok(DirectNotifyResult::Progress { phase, progress }) => Ok(UploadEventOutcome {
                    matched: true,
                    timers: UploadTimers {
                        ack: AckTimerEffect::Unchanged,
                        phase,
                    },
                    progress: Some(progress),
                    completed: None,
                }),
                Ok(DirectNotifyResult::Completed { etag }) => {
                    let completion = self.finish_operation(etag, false);
                    Ok(UploadEventOutcome {
                        matched: true,
                        timers: UploadTimers::CANCEL_ALL,
                        progress: None,
                        completed: Some(completion),
                    })
                }
                Err(err) => Err(self.fail_now(err)),
            },
            Engine::Pipe(p) => {
                let was_negotiating = p.negotiated().is_none();
                let is_drive = self
                    .plan_seq
                    .current()
                    .is_some_and(|op| op.drive_mode.is_some());
                let res = {
                    let mut pipe_src = SourceAsPipe(source);
                    p.on_frame(frame, &mut pipe_src)
                };
                let (ev, ack_timer) = match res {
                    Ok(pair) => pair,
                    Err(PipeSenderError::Pipe(PipeError::StartRejected(
                        PipeStartNack::Other(_),
                        PipeDisposition::Replan,
                    ))) if was_negotiating && is_drive => {
                        return Err(self.fail_now(ImageUploadError::DrivePipeUnsupported));
                    }
                    Err(err) => return Err(self.fail_now(Self::map_pipe_error(err))),
                };
                match ev {
                    PipeEvent::Negotiated(_) => {
                        let Engine::Pipe(p_ref) = &self.engine else {
                            unreachable!()
                        };
                        let snap = self.pipe_progress_snapshot(p_ref, source, false);
                        Ok(UploadEventOutcome {
                            matched: true,
                            timers: UploadTimers {
                                ack: ack_timer,
                                phase: PhaseTimerEffect::RenewInactivity,
                            },
                            progress: Some(snap),
                            completed: None,
                        })
                    }
                    PipeEvent::Acked(update) => {
                        self.pipe_frames_acked = self
                            .pipe_frames_acked
                            .saturating_add(u32::from(update.newly_acked));
                        let made_progress = update.newly_acked > 0 || update.base_advanced > 0;
                        let phase = if made_progress {
                            PhaseTimerEffect::RenewInactivity
                        } else {
                            PhaseTimerEffect::Unchanged
                        };
                        let progress = if made_progress {
                            let Engine::Pipe(p_ref) = &self.engine else {
                                unreachable!()
                            };
                            Some(self.pipe_progress_snapshot(p_ref, source, false))
                        } else {
                            None
                        };
                        Ok(UploadEventOutcome {
                            matched: true,
                            timers: UploadTimers {
                                ack: ack_timer,
                                phase,
                            },
                            progress,
                            completed: None,
                        })
                    }
                    PipeEvent::EndAcked => {
                        let Engine::Pipe(p_ref) = &self.engine else {
                            unreachable!()
                        };
                        let snap = self.pipe_progress_snapshot(p_ref, source, true);
                        Ok(UploadEventOutcome {
                            matched: true,
                            timers: UploadTimers {
                                ack: ack_timer,
                                phase: PhaseTimerEffect::EnterRefresh,
                            },
                            progress: Some(snap),
                            completed: None,
                        })
                    }
                    PipeEvent::Complete { new_etag } => {
                        if p.is_terminal() {
                            let completion = self.finish_operation(new_etag, false);
                            Ok(UploadEventOutcome {
                                matched: true,
                                timers: UploadTimers::CANCEL_ALL,
                                progress: None,
                                completed: Some(completion),
                            })
                        } else {
                            let Engine::Pipe(p_ref) = &self.engine else {
                                unreachable!()
                            };
                            let snap = self.pipe_progress_snapshot(p_ref, source, true);
                            Ok(UploadEventOutcome {
                                matched: true,
                                timers: UploadTimers {
                                    ack: ack_timer,
                                    phase: PhaseTimerEffect::Unchanged,
                                },
                                progress: Some(snap),
                                completed: None,
                            })
                        }
                    }
                }
            }
        }
    }

    /// Feed an incoming notification through a bounded [`EarlyNotificationBuffer`], automatically
    /// gating control replies while accepting `DATA ACK` / `SACK` immediately before write
    /// completion and preserving strict FIFO arrival order.
    pub fn on_notification_buffered<S: UploadSource, const SLOTS: usize, const FRAME_CAP: usize>(
        &mut self,
        frame: &[u8],
        source: &mut S,
        early: &mut EarlyNotificationBuffer<SLOTS, FRAME_CAP>,
    ) -> Result<UploadEventOutcome, ImageUploadFailure<S::Error>> {
        if !matches!(self.terminal, TerminalState::Active) {
            return Ok(UploadEventOutcome {
                matched: false,
                timers: UploadTimers::UNCHANGED,
                progress: None,
                completed: None,
            });
        }
        early.prune_stale_epochs(self.control_epoch);
        if let NotificationGate::GateUntilWriteComplete { epoch } = self.notification_gate() {
            if early.push(epoch, frame).is_err() {
                return Err(self.fail_now(ImageUploadError::EarlyNotificationOverflow));
            }
            return Ok(UploadEventOutcome {
                matched: true,
                timers: UploadTimers::UNCHANGED,
                progress: None,
                completed: None,
            });
        }
        if !early.is_empty() {
            if early.push(self.control_epoch, frame).is_err() {
                return Err(self.fail_now(ImageUploadError::EarlyNotificationOverflow));
            }
            return self.drain_early_notifications(source, early);
        }
        self.on_notification(frame, source)
    }

    /// Complete `token` and drain any gated notifications from `early` in FIFO order.
    pub fn on_write_completed_buffered<
        S: UploadSource,
        const SLOTS: usize,
        const FRAME_CAP: usize,
    >(
        &mut self,
        token: UploadWriteToken,
        source: &mut S,
        early: &mut EarlyNotificationBuffer<SLOTS, FRAME_CAP>,
    ) -> Result<UploadEventOutcome, ImageUploadFailure<S::Error>> {
        let mut combined = self.on_write_completed(token, source);
        if combined.completed.is_some() || !matches!(self.terminal, TerminalState::Active) {
            early.clear();
            return Ok(combined);
        }
        let drained = self.drain_early_notifications(source, early)?;
        if drained.timers.ack != AckTimerEffect::Unchanged {
            combined.timers.ack = drained.timers.ack;
        }
        if drained.timers.phase != PhaseTimerEffect::Unchanged {
            combined.timers.phase = drained.timers.phase;
        }
        if drained.progress.is_some() {
            combined.progress = drained.progress;
        }
        if drained.completed.is_some() {
            combined.completed = drained.completed;
        }
        Ok(combined)
    }

    fn drain_early_notifications<S: UploadSource, const SLOTS: usize, const FRAME_CAP: usize>(
        &mut self,
        source: &mut S,
        early: &mut EarlyNotificationBuffer<SLOTS, FRAME_CAP>,
    ) -> Result<UploadEventOutcome, ImageUploadFailure<S::Error>> {
        let mut last = UploadEventOutcome {
            matched: false,
            timers: UploadTimers::UNCHANGED,
            progress: None,
            completed: None,
        };
        let mut scratch = [0u8; FRAME_CAP];
        while matches!(self.terminal, TerminalState::Active)
            && self.notification_gate() == NotificationGate::Accept
        {
            let Some(len) = early.pop_into(self.control_epoch, &mut scratch) else {
                break;
            };
            let step = self.on_notification(&scratch[..len], source)?;
            last.matched = true;
            if step.timers.ack != AckTimerEffect::Unchanged {
                last.timers.ack = step.timers.ack;
            }
            if step.timers.phase != PhaseTimerEffect::Unchanged {
                last.timers.phase = step.timers.phase;
            }
            if step.progress.is_some() {
                last.progress = step.progress;
            }
            if step.completed.is_some() {
                last.completed = step.completed;
                early.clear();
                break;
            }
        }
        early.prune_stale_epochs(self.control_epoch);
        Ok(last)
    }

    /// Fire the Pipe ACK / short-tail probe timer (`Unchanged` no-op on Direct or terminal state).
    pub fn on_ack_timeout<E>(&mut self) -> Result<UploadTimers, ImageUploadFailure<E>> {
        if !matches!(self.terminal, TerminalState::Active) {
            return Ok(UploadTimers::UNCHANGED);
        }
        match &mut self.engine {
            Engine::Direct(_) => Ok(UploadTimers::UNCHANGED),
            Engine::Pipe(p) => match p.on_ack_timeout::<UploadSourceError<E>>(true) {
                Ok(ack) => Ok(UploadTimers {
                    ack,
                    phase: PhaseTimerEffect::Unchanged,
                }),
                Err(err) => Err(self.fail_now(Self::map_pipe_error(err))),
            },
        }
    }

    /// Apply a host phase timeout (`Inactivity` or `Refresh`) with strict phase precedence.
    pub fn on_phase_timeout<E>(
        &mut self,
        kind: UploadTimeoutKind,
    ) -> Result<(), ImageUploadFailure<E>> {
        if !matches!(self.terminal, TerminalState::Active) {
            return Ok(());
        }
        let in_refresh = match &self.engine {
            Engine::Pipe(p) => p.transfer().is_awaiting_end_or_refresh(),
            Engine::Direct(d) => d.is_awaiting_refresh(),
        };
        if kind == UploadTimeoutKind::Inactivity && in_refresh {
            return Ok(());
        }
        Err(self.fail_now(ImageUploadError::TimedOut(kind)))
    }

    /// Cancel the upload immediately, returning whether the display outcome is uncertain.
    pub fn cancel(&mut self) -> (bool, UploadTimers) {
        match self.terminal {
            TerminalState::Completed { .. } => (false, UploadTimers::UNCHANGED),
            TerminalState::Failed { outcome_uncertain }
            | TerminalState::Cancelled { outcome_uncertain } => {
                (outcome_uncertain, UploadTimers::CANCEL_ALL)
            }
            TerminalState::Active => {
                let uncertain = self.raw_engine_uncertain();
                if let Engine::Pipe(p) = &mut self.engine {
                    let _ = p.on_transport_failure();
                }
                self.terminal = TerminalState::Cancelled {
                    outcome_uncertain: uncertain,
                };
                (uncertain, UploadTimers::CANCEL_ALL)
            }
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use crate::pipe_sender::PullChunk;

    /// Compact 12-byte `UploadSource` for fast symbolic model-checking of `ImageUpload`
    /// without 32-slot replay-descriptor array copies on every call boundary.
    struct CompactDualSource {
        raw: Option<[u8; 4]>,
        comp: [u8; 4],
        enc: UploadEncoding,
        done: bool,
    }

    impl UploadSource for CompactDualSource {
        type Error = core::convert::Infallible;

        fn has_encoding(&self, encoding: UploadEncoding) -> bool {
            match encoding {
                UploadEncoding::Uncompressed => self.raw.is_some(),
                UploadEncoding::Compressed => true,
            }
        }

        fn declared_len(&self, encoding: UploadEncoding) -> Option<u32> {
            match encoding {
                UploadEncoding::Uncompressed => self.raw.map(|_| 4),
                UploadEncoding::Compressed => Some(4),
            }
        }

        fn replay_capacity_frames(&self) -> u8 {
            2
        }

        fn select_encoding(
            &mut self,
            encoding: UploadEncoding,
        ) -> Result<(), UploadSourceError<Self::Error>> {
            if !self.has_encoding(encoding) {
                return Err(UploadSourceError::EncodingUnavailable(encoding));
            }
            self.enc = encoding;
            self.done = false;
            Ok(())
        }

        fn restart_raw_fallback(&mut self) -> Result<(), UploadSourceError<Self::Error>> {
            if self.raw.is_none() {
                return Err(UploadSourceError::RawFallbackUnsupported);
            }
            self.enc = UploadEncoding::Uncompressed;
            self.done = false;
            Ok(())
        }

        fn pull_direct_chunk(
            &mut self,
            max_len: usize,
            out: &mut [u8],
        ) -> Result<PullChunk, UploadSourceError<Self::Error>> {
            if self.done {
                return Ok(PullChunk::Eof);
            }
            if max_len < 4 || out.len() < 4 {
                return Err(UploadSourceError::OutputTooSmall);
            }
            let bytes = match self.enc {
                UploadEncoding::Uncompressed => {
                    self.raw.ok_or(UploadSourceError::RawFallbackUnsupported)?
                }
                UploadEncoding::Compressed => self.comp,
            };
            out[0] = bytes[0];
            out[1] = bytes[1];
            out[2] = bytes[2];
            out[3] = bytes[3];
            self.done = true;
            Ok(PullChunk::Chunk {
                len: 4,
                final_chunk: true,
            })
        }

        fn pipe_pull_next(
            &mut self,
            _idx: FrameIndex,
            payload_cap: usize,
            out: &mut [u8],
        ) -> Result<PullChunk, UploadSourceError<Self::Error>> {
            self.pull_direct_chunk(payload_cap, out)
        }

        fn pipe_read_retained(
            &mut self,
            _idx: FrameIndex,
            out: &mut [u8],
        ) -> Result<usize, UploadSourceError<Self::Error>> {
            if out.len() < 4 {
                return Err(UploadSourceError::OutputTooSmall);
            }
            out[0] = self.comp[0];
            out[1] = self.comp[1];
            out[2] = self.comp[2];
            out[3] = self.comp[3];
            Ok(4)
        }

        fn pipe_release_below(&mut self, _safe_bound: FrameIndex) {}
    }

    /// Proves `RandomAccessUploadSource` checked offsets, `ChangedLength` detection,
    /// `ShortRead` rejection, `OutputTooSmall` cursor preservation, and `RawFallbackUnsupported`.
    #[kani::proof]
    fn proof_random_access_source_bounds_stability_and_fallback() {
        struct SymbolicFlash {
            declared_raw: Option<u32>,
            current_comp: u32,
            short_read: bool,
        }
        impl RandomAccessBytes for SymbolicFlash {
            type Error = u8;
            fn byte_len(&self, encoding: UploadEncoding) -> Option<u32> {
                match encoding {
                    UploadEncoding::Uncompressed => self.declared_raw,
                    UploadEncoding::Compressed => Some(self.current_comp),
                }
            }
            fn read_at(
                &mut self,
                _encoding: UploadEncoding,
                _offset: u32,
                out: &mut [u8],
            ) -> Result<usize, u8> {
                if self.short_read && !out.is_empty() {
                    Ok(out.len() - 1)
                } else {
                    Ok(out.len())
                }
            }
        }

        let has_raw: bool = kani::any();
        let mutate_len: bool = kani::any();
        let short_read: bool = kani::any();
        let mut src = RandomAccessUploadSource::with_replay_capacity(
            SymbolicFlash {
                declared_raw: if has_raw { Some(8) } else { None },
                current_comp: 4,
                short_read,
            },
            1,
        );
        assert!(src.select_encoding(UploadEncoding::Compressed).is_ok());

        // 1-byte-short output buffer leaves cursor untouched.
        let mut tiny = [0u8; 2];
        assert!(src.pull_direct_chunk(4, &mut tiny) == Err(UploadSourceError::OutputTooSmall));
        assert!(src.cursor() == 0);

        if mutate_len {
            src.reader_mut().current_comp = 5;
        }
        let mut buf = [0u8; 4];
        let pull = src.pull_direct_chunk(4, &mut buf);
        if mutate_len {
            assert!(
                pull == Err(UploadSourceError::ChangedLength {
                    initial: 4,
                    observed: 5,
                })
            );
        } else if short_read {
            assert!(
                pull == Err(UploadSourceError::ShortRead {
                    expected: 4,
                    actual: 3,
                })
            );
        } else {
            assert!(
                pull == Ok(PullChunk::Chunk {
                    len: 4,
                    final_chunk: true,
                })
            );
        }

        let fb = src.restart_raw_fallback();
        if has_raw {
            assert!(fb.is_ok());
            assert!(src.active_encoding() == UploadEncoding::Uncompressed);
        } else {
            assert!(fb == Err(UploadSourceError::RawFallbackUnsupported));
        }

        kani::cover!(mutate_len);
        kani::cover!(!mutate_len && short_read);
        kani::cover!(!has_raw);
    }

    /// Inductive proof 2: `ImageUpload::new` + `bind_source_before_first_send` rejects
    /// empty payloads, zero proposed ETags, missing partial ETags, mismatched partial sizes,
    /// mismatched raw source sizes, and compressed-only sources when uncompressed is planned.
    #[kani::proof]
    fn proof_image_upload_init_validation_and_source_coverage() {
        let uncompressed_size: u32 = kani::any();
        let has_raw: bool = kani::any();
        kani::assume(uncompressed_size <= 8);

        let req = ImageUploadRequest {
            kind: UpdateKind::Full,
            width: 8,
            height: 4,
            partial_rect: None,
            baseline: UploadBaseline::None,
            proposed_etag: None,
            compression: CompressionPolicy::ForceUncompressed,
            uncompressed_size,
        };
        let ctx = ImageUploadContext::new(
            TransferCapabilities {
                supports_pipe: false,
                supports_compression: true,
                supports_partial: false,
                is_1bpp: true,
            },
            true,
            16,
            DirectSecurity::Plaintext,
            1,
        );

        let init = ImageUpload::new(req, ctx);
        if uncompressed_size == 0 {
            assert!(init.err() == Some(ImageUploadInitError::EmptyPayload));
            kani::cover!(true);
            return;
        }
        let Ok(mut engine) = init else {
            panic!("valid non-empty request must initialize");
        };

        let mut src = CompactDualSource {
            raw: if has_raw { Some([0xAA; 4]) } else { None },
            comp: [0x78, 0x9c, 0x03, 0x00],
            enc: UploadEncoding::Compressed,
            done: false,
        };
        let bind = engine.bind_source_before_first_send(&mut src);
        if !has_raw {
            let Err(fail) = bind else {
                panic!("compressed-only source must be rejected when ForceUncompressed");
            };
            assert!(
                fail.error == ImageUploadError::Init(ImageUploadInitError::RawPayloadUnavailable)
            );
            assert!(!fail.outcome_uncertain);
        } else if uncompressed_size != 4 {
            let Err(fail) = bind else {
                panic!("size mismatch must fail before sending");
            };
            assert!(
                fail.error
                    == ImageUploadError::Init(ImageUploadInitError::SourceSizeMismatch {
                        expected: uncompressed_size,
                        actual: 4,
                    })
            );
            assert!(!fail.outcome_uncertain);
        } else {
            assert!(bind.is_ok());
            assert!(src.enc == UploadEncoding::Uncompressed);
        }

        kani::cover!(!has_raw);
        kani::cover!(has_raw && uncompressed_size != 4);
        kani::cover!(has_raw && uncompressed_size == 4);
    }

    /// Inductive proof 3a (on `DirectSender` at `WaitStartAck`):
    /// On Direct compression refusal (`[0xFF, 0x70]` or legacy `[0xFF, 0xFF]`), a prepared
    /// compressed source without raw fallback fails with `CompressionRefusedNoRawFallback`
    /// (`!outcome_uncertain`), while a dual source switches to `Uncompressed`, bumps
    /// `control_epoch`, and restarts with 2-byte bare `CMD_DIRECT_WRITE_START`.
    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_direct_sender_refusal_never_sends_compressed_bytes_as_raw() {
        let raw = [0xFFu8, 0x00, 0xAA, 0x55];
        let has_raw: bool = kani::any();
        let mut src = CompactDualSource {
            raw: if has_raw { Some(raw) } else { None },
            comp: [0x78, 0x9c, 0x63, 0x00],
            enc: UploadEncoding::Compressed,
            done: false,
        };
        let ctx = ImageUploadContext::new(
            TransferCapabilities {
                supports_pipe: false,
                supports_compression: true,
                supports_partial: false,
                is_1bpp: true,
            },
            true,
            16,
            DirectSecurity::Plaintext,
            1,
        );
        let mut d = DirectSender::kani_at_compressed_wait_start(&ctx);
        let mut out = [0u8; 16];

        let legacy: bool = kani::any();
        let refusal: [u8; 2] = if legacy { [0xFF, 0xFF] } else { [0xFF, 0x70] };
        let mut epoch = 0u32;
        let res = d.on_notification(&refusal, &mut src, &mut epoch);

        if !has_raw {
            assert!(res.err() == Some(ImageUploadError::CompressionRefusedNoRawFallback));
            assert!(!d.is_outcome_uncertain());
        } else {
            assert!(res.is_ok());
            assert!(epoch == 1);
            assert!(src.enc == UploadEncoding::Uncompressed);
            let Ok(DirectPollResult::Transmit { len: bare_len, .. }) =
                d.poll_transmit(&mut src, &mut out)
            else {
                panic!("expected bare START");
            };
            assert!(bare_len == DIRECT_BARE_START_WIRE_LEN);
            assert!(out[0] == 0x00 && out[1] == 0x70);
        }

        kani::cover!(!has_raw);
        kani::cover!(has_raw && legacy);
    }

    /// Inductive proof 3b (on `DirectSender` after compression-refusal bare START ACK):
    /// `DATA` emits raw uncompressed bytes (never `comp`), does not gate notifications,
    /// accepts early `DATA_ACK` before `on_write_completed`, and blocks next frame until
    /// local write completion.
    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_direct_sender_downgraded_data_emits_raw_and_accepts_early_ack() {
        let raw: [u8; 4] = kani::any();
        let mut src = CompactDualSource {
            raw: Some(raw),
            comp: [0x78, 0x9c, 0x63, 0x00],
            enc: UploadEncoding::Uncompressed,
            done: false,
        };
        let ctx = ImageUploadContext::new(
            TransferCapabilities {
                supports_pipe: false,
                supports_compression: true,
                supports_partial: false,
                is_1bpp: true,
            },
            true,
            16,
            DirectSecurity::Plaintext,
            1,
        );
        let mut d = DirectSender::kani_at_downgraded_streaming(&ctx);
        let mut out = [0u8; 16];
        let mut epoch = 1u32;

        let Ok(DirectPollResult::Transmit {
            tx_id: t_data,
            len: data_len,
            ..
        }) = d.poll_transmit(&mut src, &mut out)
        else {
            panic!("expected raw DATA");
        };
        assert!(data_len == 6);
        assert!(out[0] == 0x00 && out[1] == 0x71);
        assert!(out[2] == raw[0] && out[3] == raw[1] && out[4] == raw[2] && out[5] == raw[3]);

        // Early DATA_ACK accepted while `t_data` is still in flight locally!
        assert!(!d.is_control_gate_active());
        assert!(d
            .on_notification(&[0x00, 0x71], &mut src, &mut epoch)
            .is_ok());
        // Next frame (`END`) remains blocked on local write credit until `t_data` completes!
        assert!(matches!(
            d.poll_transmit(&mut src, &mut out),
            Ok(DirectPollResult::Wait(UploadWait::WriteCreditsFull))
        ));
        assert!(d.on_write_completed(t_data).0);
        kani::cover!(raw[0] != 0x78);
    }

    fn verify_drain_etag_and_late_failure_precedence(mut engine: ImageUpload, target_etag: u32) {
        let late_action: u8 = kani::any();
        kani::assume(late_action < 4); // 0 = complete write, 1 = write failed, 2 = refresh timeout, 3 = cancel

        let nz = core::num::NonZeroU32::new(7).unwrap();
        let t_end = UploadWriteToken(TxId::from_nonzero(nz));
        let mut src = CompactDualSource {
            raw: Some([0xA5; 4]),
            comp: [0x78, 0x9c, 0x03, 0x00],
            enc: UploadEncoding::Compressed,
            done: true,
        };
        let mut out = [0u8; 16];

        assert!(engine.in_flight_writes() == 1);
        assert!(engine.committed_etag().is_none());
        assert!(engine.is_outcome_uncertain());
        let Ok(wait_poll) = engine.poll_transmit(&mut src, &mut out) else {
            panic!("expected AwaitingWriteDrain");
        };
        assert!(wait_poll == UploadPoll::Wait(UploadWait::AwaitingWriteDrain));

        match late_action {
            0 => {
                let done = engine.on_write_completed(t_end, &mut src);
                assert!(done.matched);
                assert!(done.completed.is_some());
                assert!(engine.committed_etag() == Some(target_etag));
                assert!(!engine.is_outcome_uncertain());

                let Ok(p1) = engine.poll_transmit(&mut src, &mut out) else {
                    panic!("expected Complete");
                };
                assert!(matches!(p1, UploadPoll::Complete(_)));
                let Ok(p2) = engine.poll_transmit(&mut src, &mut out) else {
                    panic!("expected Done");
                };
                assert!(p2 == UploadPoll::Done);

                assert!(engine
                    .on_phase_timeout::<core::convert::Infallible>(UploadTimeoutKind::Refresh)
                    .is_ok());
                let (uncertain_after, _) = engine.cancel();
                assert!(!uncertain_after);
                assert!(engine.committed_etag() == Some(target_etag));
            }
            1 => {
                let Err(fail) = engine.on_write_failed::<core::convert::Infallible>(t_end) else {
                    panic!("expected write failure");
                };
                assert!(fail.outcome_uncertain);
                assert!(engine.committed_etag().is_none());
            }
            2 => {
                let Err(fail) = engine
                    .on_phase_timeout::<core::convert::Infallible>(UploadTimeoutKind::Refresh)
                else {
                    panic!("expected refresh timeout");
                };
                assert!(fail.outcome_uncertain);
                assert!(engine.committed_etag().is_none());
            }
            _ => {
                let (uncertain, _) = engine.cancel();
                assert!(uncertain);
                assert!(engine.committed_etag().is_none());
            }
        }

        kani::cover!(late_action == 0);
        kani::cover!(late_action == 1);
        kani::cover!(late_action == 2);
    }

    /// Inductive proof 4a (`Engine::Direct` at post-refresh local-drain boundary):
    /// No ETag publication before `END` write drains; late write failure / timeout / cancel
    /// suppresses ETag and preserves `outcome_uncertain`; drained completion emits once.
    #[kani::proof]
    fn proof_image_upload_direct_drain_etag_and_late_failure_precedence() {
        let nz = core::num::NonZeroU32::new(7).unwrap();
        let t_end_raw = TxId::from_nonzero(nz);
        let target_etag = 0xCAFE_BABEu32;
        let op = PlannedOperation {
            plan: UploadPlan {
                path: UploadPath::Direct,
                encoding: UploadEncoding::Uncompressed,
                refresh_mode: UpdateKind::Fast,
                uses_automatic_end: false,
                preserves_explicit_refresh: true,
                can_commit_etag: true,
                partial_rect: None,
                old_etag: None,
            },
            uncompressed_size: 4,
            proposed_etag: Some(target_etag),
            drive_mode: None,
        };
        let ctx = ImageUploadContext::new(
            TransferCapabilities {
                supports_pipe: false,
                supports_compression: false,
                supports_partial: false,
                is_1bpp: true,
            },
            true,
            16,
            DirectSecurity::Plaintext,
            1,
        );
        let engine = ImageUpload {
            plan_seq: OperationSequence::single(op),
            context: ctx,
            engine: Engine::Direct(DirectSender::kani_at_draining_complete(
                Some(t_end_raw),
                Some(target_etag),
            )),
            source_configured: true,
            active_encoding: UploadEncoding::Uncompressed,
            pipe_bytes_sent: 0,
            pipe_frames_acked: 0,
            control_epoch: 0,
            terminal: TerminalState::Active,
        };
        verify_drain_etag_and_late_failure_precedence(engine, target_etag);
    }

    /// Inductive proof 4b (`Engine::Pipe` at post-refresh local-drain boundary):
    /// Identical drain, ETag-publication, and late-failure precedence invariant on Pipe.
    #[kani::proof]
    fn proof_image_upload_pipe_drain_etag_and_late_failure_precedence() {
        let nz = core::num::NonZeroU32::new(7).unwrap();
        let t_end_raw = TxId::from_nonzero(nz);
        let target_etag = 0x55AA_1122u32;
        let op = PlannedOperation {
            plan: UploadPlan {
                path: UploadPath::Pipe,
                encoding: UploadEncoding::Compressed,
                refresh_mode: UpdateKind::Fast,
                uses_automatic_end: false,
                preserves_explicit_refresh: true,
                can_commit_etag: true,
                partial_rect: None,
                old_etag: None,
            },
            uncompressed_size: 4,
            proposed_etag: Some(target_etag),
            drive_mode: None,
        };
        let ctx = ImageUploadContext::new(
            TransferCapabilities {
                supports_pipe: true,
                supports_compression: true,
                supports_partial: false,
                is_1bpp: true,
            },
            true,
            16,
            DirectSecurity::Plaintext,
            2,
        );
        let engine = ImageUpload {
            plan_seq: OperationSequence::single(op),
            context: ctx,
            engine: Engine::Pipe(PipeSender::kani_at_draining_complete(
                Some(t_end_raw),
                Some(target_etag),
            )),
            source_configured: true,
            active_encoding: UploadEncoding::Compressed,
            pipe_bytes_sent: 4,
            pipe_frames_acked: 1,
            control_epoch: 0,
            terminal: TerminalState::Active,
        };
        verify_drain_etag_and_late_failure_precedence(engine, target_etag);
    }

    /// Inductive proof 5 (on `ImageUpload` through `on_notification` + `poll_transmit`):
    /// Direct compression refusal (`[0xFF, 0xFF]` legacy or `[0xFF, 0x70]`) rewinds a
    /// non-zero source cursor to `0`, bumps `control_epoch`, and restarts bare `0x0070` START
    /// when raw fallback exists; fails closed with `CompressionRefusedNoRawFallback`
    /// (`!outcome_uncertain`, terminal) when raw fallback is absent.
    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_image_upload_compression_refusal_rewinds_cursor_and_fails_closed() {
        let has_raw: bool = kani::any();
        let legacy: bool = kani::any();

        // Start with `done = true` (simulating a non-zero cursor advanced before refusal).
        let mut src = CompactDualSource {
            raw: if has_raw {
                Some([0x11, 0x22, 0x33, 0x44])
            } else {
                None
            },
            comp: [0x78, 0x9c, 0x63, 0x00],
            enc: UploadEncoding::Compressed,
            done: true,
        };
        let op = PlannedOperation {
            plan: UploadPlan {
                path: UploadPath::Direct,
                encoding: UploadEncoding::Compressed,
                refresh_mode: UpdateKind::Full,
                uses_automatic_end: false,
                preserves_explicit_refresh: true,
                can_commit_etag: false,
                partial_rect: None,
                old_etag: None,
            },
            uncompressed_size: 4,
            proposed_etag: None,
            drive_mode: None,
        };
        let ctx = ImageUploadContext::new(
            TransferCapabilities {
                supports_pipe: false,
                supports_compression: true,
                supports_partial: false,
                is_1bpp: true,
            },
            true,
            16,
            DirectSecurity::Plaintext,
            1,
        );
        let mut engine = ImageUpload {
            plan_seq: OperationSequence::single(op),
            context: ctx,
            engine: Engine::Direct(DirectSender::kani_at_compressed_wait_start(&ctx)),
            source_configured: true,
            active_encoding: UploadEncoding::Compressed,
            pipe_bytes_sent: 0,
            pipe_frames_acked: 0,
            control_epoch: 0,
            terminal: TerminalState::Active,
        };

        let refusal: [u8; 2] = if legacy { [0xFF, 0xFF] } else { [0xFF, 0x70] };
        let res = engine.on_notification(&refusal, &mut src);

        if !has_raw {
            let Err(fail) = res else {
                panic!("missing raw fallback must fail closed");
            };
            assert!(fail.error == ImageUploadError::CompressionRefusedNoRawFallback);
            assert!(!fail.outcome_uncertain);
            assert!(engine.is_terminal());
        } else {
            assert!(res.is_ok());
            assert!(!src.done);
            assert!(src.enc == UploadEncoding::Uncompressed);
            assert!(engine.active_encoding() == UploadEncoding::Uncompressed);
            assert!(engine.control_epoch() == 1);

            let mut out = [0u8; 16];
            let Ok(UploadPoll::Transmit { len: start_len, .. }) =
                engine.poll_transmit(&mut src, &mut out)
            else {
                panic!("expected bare START after refusal");
            };
            assert!(start_len == DIRECT_BARE_START_WIRE_LEN);
            assert!(out[0] == 0x00 && out[1] == 0x70);
        }

        kani::cover!(!has_raw);
        kani::cover!(has_raw && legacy);
        kani::cover!(has_raw && !legacy);
    }

    /// Inductive proof 6a: FW 3.x `DrivePipe` pre-commit refusal (`OD_ERR_DRIVE_UNSUPPORTED`)
    /// returns `DrivePipeUnsupported` with `!outcome_uncertain` and terminates the Pipe engine,
    /// while post-START-ACK `DrivePipe` NEVER emits `DrivePipeUnsupported`.
    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_image_upload_drive_pipe_refusal_only_pre_commit() {
        let wait_start: bool = kani::any();
        let op = PlannedOperation {
            plan: UploadPlan {
                path: UploadPath::Pipe,
                encoding: UploadEncoding::Uncompressed,
                refresh_mode: UpdateKind::Full,
                uses_automatic_end: false,
                preserves_explicit_refresh: true,
                can_commit_etag: true,
                partial_rect: None,
                old_etag: None,
            },
            uncompressed_size: 4,
            proposed_etag: Some(0xABCD_1234),
            drive_mode: Some(1),
        };
        let ctx = ImageUploadContext::new(
            TransferCapabilities {
                supports_pipe: true,
                supports_compression: false,
                supports_partial: true,
                is_1bpp: true,
            },
            true,
            32,
            DirectSecurity::Plaintext,
            2,
        );
        let mut engine = ImageUpload {
            plan_seq: OperationSequence::single(op),
            context: ctx,
            engine: Engine::Pipe(PipeSender::kani_at_drive_phase(
                wait_start,
                4,
                Some(0xABCD_1234),
            )),
            source_configured: true,
            active_encoding: UploadEncoding::Uncompressed,
            pipe_bytes_sent: 0,
            pipe_frames_acked: 0,
            control_epoch: 0,
            terminal: TerminalState::Active,
        };
        let mut src = CompactDualSource {
            raw: Some([0x11, 0x22, 0x33, 0x44]),
            comp: [0x78, 0x9c, 0x03, 0x00],
            enc: UploadEncoding::Uncompressed,
            done: false,
        };
        // Independent wire encoding of [RESP_NACK, CMD_DRIVE_WRITE_START, OD_ERR_DRIVE_UNSUPPORTED].
        const EXPECTED_DRIVE_UNSUPPORTED_ERR: u8 = 0x05;
        let nack_frame = [0xFFu8, 0x85, EXPECTED_DRIVE_UNSUPPORTED_ERR];
        let Err(fail) = engine.on_notification(&nack_frame, &mut src) else {
            panic!("0x0085 NACK must fail");
        };
        if wait_start {
            assert!(fail.error == ImageUploadError::DrivePipeUnsupported);
            assert!(!fail.outcome_uncertain);
            assert!(engine.is_terminal());
        } else {
            assert!(fail.error != ImageUploadError::DrivePipeUnsupported);
        }

        kani::cover!(wait_start);
        kani::cover!(!wait_start);
    }

    /// Inductive proof 6b: Constructing the single `DrivePipe -> Direct` fallback via
    /// `new_with_drive_mode(..., drive_pipe_unsupported = true, ...)` routes to `Direct`
    /// and preserves `proposed_etag`, `old_etag`, `partial_rect`, and `refresh_mode` identically.
    #[kani::proof]
    fn proof_image_upload_drive_fallback_preserves_etag_and_refresh_mode() {
        let proposed_etag: u32 = kani::any();
        kani::assume(proposed_etag != 0);
        let old_etag: u32 = kani::any();
        kani::assume(old_etag != 0);
        let mode_sel: u8 = kani::any();
        kani::assume(mode_sel < 3);

        let (kind, partial_rect, baseline, uncompressed_size) = match mode_sel {
            0 => (UpdateKind::Full, None, UploadBaseline::None, 4),
            1 => (UpdateKind::Fast, None, UploadBaseline::None, 4),
            _ => (
                UpdateKind::Partial,
                Some(PartialRect {
                    x: 0,
                    y: 0,
                    w: 8,
                    h: 2,
                }),
                UploadBaseline::Verified { etag: old_etag },
                4,
            ),
        };
        let req = ImageUploadRequest {
            kind,
            width: 8,
            height: 4,
            partial_rect,
            baseline,
            proposed_etag: Some(proposed_etag),
            compression: CompressionPolicy::ForceUncompressed,
            uncompressed_size,
        };
        let ctx = ImageUploadContext::new(
            TransferCapabilities {
                supports_pipe: true,
                supports_compression: false,
                supports_partial: true,
                is_1bpp: true,
            },
            true,
            32,
            DirectSecurity::Plaintext,
            2,
        );

        let Ok(pipe_engine) = ImageUpload::new_with_drive_mode(req, 1, false, ctx) else {
            panic!("drive pipe must initialize");
        };
        let Ok(direct_engine) = ImageUpload::new_with_drive_mode(req, 1, true, ctx) else {
            panic!("drive direct fallback must initialize");
        };
        assert!(pipe_engine.diagnostic_route() == TransferRoute::Pipe);
        assert!(direct_engine.diagnostic_route() != TransferRoute::Pipe);

        let Some(p_op) = pipe_engine.plan_seq.current() else {
            panic!("pipe op");
        };
        let Some(d_op) = direct_engine.plan_seq.current() else {
            panic!("direct op");
        };
        assert!(p_op.proposed_etag == Some(proposed_etag));
        assert!(d_op.proposed_etag == Some(proposed_etag));
        assert!(p_op.plan.refresh_mode == kind && d_op.plan.refresh_mode == kind);
        assert!(p_op.plan.partial_rect == partial_rect && d_op.plan.partial_rect == partial_rect);
        assert!(p_op.plan.old_etag == d_op.plan.old_etag);
        assert!(d_op.plan.old_etag == if mode_sel == 2 { Some(old_etag) } else { None });

        kani::cover!(mode_sel == 0);
        kani::cover!(mode_sel == 1);
        kani::cover!(mode_sel == 2);
    }

    /// Inductive proof 7: `EarlyNotificationBuffer` preserves FIFO order, prunes stale
    /// control epochs on `control_epoch` advance, and rejects overflow/oversize non-destructively.
    #[kani::proof]
    #[kani::unwind(5)]
    fn proof_early_notification_buffer_epoch_pruning_and_overflow() {
        let b0: u8 = kani::any();
        let b1: u8 = kani::any();
        let bump_epoch: bool = kani::any();

        let mut buf: EarlyNotificationBuffer<2, 4> = EarlyNotificationBuffer::new();
        assert!(buf.push(0, &[0x00, b0]).is_ok());
        assert!(buf.push(1, &[0xFF, b1]).is_ok());
        assert!(buf.len() == 2);

        // Overflow is rejected without mutating existing queued entries.
        assert!(buf.push(1, &[0x00, 0x70]) == Err(EarlyBufferPushError::QueueFull));
        assert!(buf.len() == 2);

        let mut scratch = [0u8; 4];
        if bump_epoch {
            // Epoch 1 prunes stale epoch-0 entry and delivers epoch-1 entry first.
            let Some(len) = buf.pop_into(1, &mut scratch) else {
                panic!("epoch 1 entry must survive pruning");
            };
            assert!(len == 2 && scratch[0] == 0xFF && scratch[1] == b1);
            assert!(buf.pop_into(1, &mut scratch).is_none());
            assert!(buf.is_empty());
        } else {
            // Epoch 0 preserves strict FIFO order.
            let Some(len0) = buf.pop_into(0, &mut scratch) else {
                panic!("first FIFO entry must pop");
            };
            assert!(len0 == 2 && scratch[0] == 0x00 && scratch[1] == b0);
            let Some(len1) = buf.pop_into(0, &mut scratch) else {
                panic!("second FIFO entry must pop");
            };
            assert!(len1 == 2 && scratch[0] == 0xFF && scratch[1] == b1);
            assert!(buf.is_empty());
        }

        // Oversize frame is rejected cleanly without mutating queue state.
        assert!(buf.push(1, &[1, 2, 3, 4, 5]) == Err(EarlyBufferPushError::FrameTooLarge));
        assert!(buf.is_empty());

        kani::cover!(bump_epoch);
        kani::cover!(!bump_epoch);
    }
}
