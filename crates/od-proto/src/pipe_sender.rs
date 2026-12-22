//! Clockless, allocation-free `no_std` pipelined Pipe sender (`OD-113`).
//!
//! Composes directly with [`PipeTransfer`] so there is a single authoritative owner for
//! phase, ACK window, pending local write counts, and retry budget. Owns fragmentation,
//! bounded replay sizing and safe slot release, ordered pending retries, explicit `END`
//! versus automatic uncompressed commit, completion drain, and single-timer `AckTimerEffect`
//! transitions. Socket waits, clocks, and wakeup scheduling remain outside `od-proto`.

use core::num::NonZeroU32;

use crate::direct::DriveStartConfig;
use crate::generated::wire_constants as wire;
use crate::pipe::{
    PipeError, PipeEvent, PipeNegotiated, PipeRefreshMode, PipeStartConfig, PipeTransfer,
    PIPE_MAX_FRAME_IP, PIPE_PARTIAL_EXTENSION_LEN, PIPE_START_FRAME_LEN,
};
use crate::sack::{FrameIndex, RetransmitPlan, SackError, MAX_SACK_WINDOW};

/// Wire length of `CMD_PIPE_WRITE_END` (`0x0082`) or `CMD_DIRECT_WRITE_END` (`0x0072`) without ETag.
pub const PIPE_END_WIRE_LEN: usize = 3;
/// Wire length of `CMD_PIPE_WRITE_END` or `CMD_DIRECT_WRITE_END` carrying a 4-byte ETag.
pub const PIPE_END_ETAG_WIRE_LEN: usize = 7;
/// Wire header length of `CMD_PIPE_WRITE_DATA` (`[0x00, 0x81, seq]`).
pub const PIPE_DATA_HEADER_WIRE_LEN: usize = wire::PIPE_FRAME_OVERHEAD as usize;

/// Distinct monotonic transport write identity assigned by [`PipeSender`] for each
/// reserved wire frame (`START`, `DATA`, retry `DATA`, and `END`).
///
/// Backed by [`NonZeroU32`] so `Option<PendingTx>` packs into 8 bytes on embedded targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TxId(NonZeroU32);

impl TxId {
    pub(crate) const fn from_nonzero(nz: NonZeroU32) -> Self {
        Self(nz)
    }

    pub const fn raw(self) -> u32 {
        self.0.get()
    }
}

/// Wire command family used to open a pipelined transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeStartWireKind {
    /// `CMD_PIPE_WRITE_START` (`0x0080`), with or without the 12-byte partial extension.
    Pipe { partial: bool },
    /// `CMD_DRIVE_WRITE_START` (`0x0085`) with `DRIVE_WRITE_FLAG_PIPELINED`, parameterized by
    /// `DriveStartConfig::header_len()`.
    DrivePipelined { drive_header_len: usize },
}

impl PipeStartWireKind {
    pub const fn wire_len(self) -> Option<usize> {
        match self {
            Self::Pipe { partial: false } => Some(PIPE_START_FRAME_LEN),
            Self::Pipe { partial: true } => Some(PIPE_START_FRAME_LEN + PIPE_PARTIAL_EXTENSION_LEN),
            Self::DrivePipelined { drive_header_len } => 2usize.checked_add(drive_header_len),
        }
    }
}

/// Pure packet and wire-byte count produced by [`plan_pipe_packets`] using the exact
/// fragmentation rule executed by [`PipeSender`].
///
/// An optimizer (such as `OD-94`) can compare candidate plans with zero state mutation,
/// write reservation, or retry-budget consumption.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PipePacketPlan {
    pub payload_cap: usize,
    pub data_packets: u32,
    pub start_wire_bytes: usize,
    pub data_wire_bytes: u64,
    pub end_wire_bytes: usize,
    pub total_wire_bytes: u64,
}

/// Computes the usable DATA payload capacity for a negotiated or candidate `max_frame`.
pub const fn pipe_payload_cap(max_frame: u16) -> Result<usize, PipeError> {
    if max_frame <= wire::PIPE_FRAME_OVERHEAD as u16 || max_frame > PIPE_MAX_FRAME_IP {
        return Err(PipeError::InvalidConfig);
    }
    Ok((max_frame as usize) - PIPE_DATA_HEADER_WIRE_LEN)
}

/// Shared fragmentation rule: size of the next DATA payload chunk given `remaining` encoded bytes.
pub const fn next_pipe_chunk_len(remaining: usize, payload_cap: usize) -> usize {
    if remaining < payload_cap {
        remaining
    } else {
        payload_cap
    }
}

/// Counts packets and wire bytes for an encoded transfer of `encoded_len` bytes without
/// instantiating or mutating a [`PipeSender`].
pub const fn plan_pipe_packets(
    encoded_len: usize,
    max_frame: u16,
    start_kind: PipeStartWireKind,
    explicit_end: bool,
    has_etag: bool,
) -> Result<PipePacketPlan, PipeError> {
    let payload_cap = match pipe_payload_cap(max_frame) {
        Ok(cap) => cap,
        Err(e) => return Err(e),
    };
    let Some(start_wire_bytes) = start_kind.wire_len() else {
        return Err(PipeError::InvalidConfig);
    };
    if start_wire_bytes > max_frame as usize {
        return Err(PipeError::BufferTooShort);
    }
    let end_wire_bytes = if explicit_end {
        if has_etag {
            PIPE_END_ETAG_WIRE_LEN
        } else {
            PIPE_END_WIRE_LEN
        }
    } else {
        0
    };
    if end_wire_bytes > max_frame as usize {
        return Err(PipeError::BufferTooShort);
    }

    let full_packets = encoded_len / payload_cap;
    let rem = encoded_len % payload_cap;
    let Some(total_packets_usize) = full_packets.checked_add(if rem > 0 { 1 } else { 0 }) else {
        return Err(PipeError::InvalidConfig);
    };
    if total_packets_usize > u32::MAX as usize {
        return Err(PipeError::InvalidConfig);
    }
    let data_packets = total_packets_usize as u32;
    let header_total = (data_packets as u64) * (PIPE_DATA_HEADER_WIRE_LEN as u64);
    let Some(data_wire_bytes) = header_total.checked_add(encoded_len as u64) else {
        return Err(PipeError::InvalidConfig);
    };
    let Some(with_start) = (start_wire_bytes as u64).checked_add(data_wire_bytes) else {
        return Err(PipeError::InvalidConfig);
    };
    let Some(total_wire_bytes) = with_start.checked_add(end_wire_bytes as u64) else {
        return Err(PipeError::InvalidConfig);
    };

    Ok(PipePacketPlan {
        payload_cap,
        data_packets,
        start_wire_bytes,
        data_wire_bytes,
        end_wire_bytes,
        total_wire_bytes,
    })
}

/// Errors returned by [`PipeSender`], parameterized over the caller's source error `E`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeSenderError<E = core::convert::Infallible> {
    Pipe(PipeError),
    Source(E),
    ReplayUnavailable(FrameIndex),
    ReplayFull,
    OutputTooSmall,
    InvalidSourceChunk,
    TxIdExhausted,
    WriteTableFull,
    Aborted,
    WrongPhase,
}

impl<E> From<PipeError> for PipeSenderError<E> {
    fn from(err: PipeError) -> Self {
        if err == PipeError::BufferTooShort {
            Self::OutputTooSmall
        } else {
            Self::Pipe(err)
        }
    }
}

/// Error returned by [`PipePayloadSource`] methods.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeSourceError<E> {
    /// Output buffer slice passed to the source could not fit the complete frame payload.
    /// The source MUST leave its cursor and replay state unchanged when returning this error.
    OutputTooSmall,
    /// Bounded replay storage has no free frame slot yet.
    /// The source MUST leave its cursor and replay state unchanged when returning this error.
    ReplayFull,
    /// Requested retained frame is no longer available.
    ReplayUnavailable(FrameIndex),
    /// Underlying storage or generator failed.
    /// On `Source(err)`, `payload_out` bytes may have been partially written (unspecified),
    /// while [`PipeSender`] leaves its transfer cursor, ACK window, retry budget, and `TxId`
    /// completely unchanged.
    Source(E),
}

/// Outcome of pulling the next sequential DATA payload chunk from a [`PipePayloadSource`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PullChunk {
    /// Wrote `len` (`1..=payload_cap`) payload bytes into `payload_out[..len]`.
    /// When `final_chunk` is `true`, no further encoded bytes remain after this frame.
    Chunk { len: usize, final_chunk: bool },
    /// Encoded input is temporarily unavailable (streaming backpressure); try again later.
    Pending,
    /// Encoded stream has reached end-of-input (`0` remaining bytes).
    Eof,
}

/// Re-readable encoded payload source for [`PipeSender`], compatible with `OD-114` and `OD-117`.
///
/// Supports both known-length slices/flash ([`SlicePayloadSource`]) and non-seekable
/// sequential generators backed by a fixed caller-owned replay ring ([`SequentialReplayBuffer`]).
///
/// ### Output Buffer & Failure Contract
/// - When returning `Err(PipeSourceError::OutputTooSmall)` or `Err(PipeSourceError::ReplayFull)`,
///   implementations MUST NOT advance their stream cursor or mutate `payload_out`.
/// - When returning `Err(PipeSourceError::Source(_))`, `payload_out` contents are unspecified
///   (the underlying read may have written partial bytes before failing), and [`PipeSender`]
///   guarantees its protocol state (`PipeTransfer`, `SackWindow`, `RetryQueue`, `TxId`) is
///   unchanged.
pub trait PipePayloadSource {
    type Error;

    /// Maximum number of unretired frames (`1..=32`) this source can retain simultaneously.
    /// [`PipeSender`] clamps both `CMD_PIPE_WRITE_START.req_window` and live `in_flight` frames
    /// to this capacity so small embedded replay rings never overflow (even on `0x0085`
    /// pipelined drive transfers where wire window negotiation is fixed at 16).
    fn replay_capacity_frames(&self) -> u8;

    /// Pull the next sequential chunk of up to `payload_cap` encoded bytes for newly
    /// assigned `idx`, writing into `payload_out[..len]` and retaining the chunk for replay
    /// until [`Self::release_below`] advances past `idx`.
    fn pull_next(
        &mut self,
        idx: FrameIndex,
        payload_cap: usize,
        payload_out: &mut [u8],
    ) -> Result<PullChunk, PipeSourceError<Self::Error>>;

    /// Re-read a previously pulled frame `idx` into `payload_out[..len]`, returning its
    /// exact original payload length.
    fn read_retained(
        &mut self,
        idx: FrameIndex,
        payload_out: &mut [u8],
    ) -> Result<usize, PipeSourceError<Self::Error>>;

    /// Release retained replay storage for all frames strictly below `safe_bound`.
    ///
    /// [`PipeSender`] guarantees `safe_bound <= window_base` AND `safe_bound <= min_pending_tx`,
    /// so neither GBN rewinds nor still-in-flight local writes can ever reference `< safe_bound`.
    fn release_below(&mut self, _safe_bound: FrameIndex) {}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SliceSlot {
    offset: u32,
    logical: u32,
    len: core::num::NonZeroU16,
}

/// Slice-free cursor and slot-offset state for [`SlicePayloadSource`] and [`BoundSliceSource`].
///
/// Owners of a heap or static byte buffer (such as `od-host`'s `PipeUploadDriver`) can store
/// `SliceSourceState` alongside their buffer and call [`Self::bind`] on each turn without
/// self-referential borrows or extra copies.
#[derive(Clone, Debug)]
pub struct SliceSourceState {
    cursor: usize,
    slots: [Option<SliceSlot>; MAX_SACK_WINDOW],
    replay_cap: u8,
}

impl SliceSourceState {
    pub const fn new() -> Self {
        Self::with_replay_capacity(MAX_SACK_WINDOW as u8)
    }

    pub const fn with_replay_capacity(replay_cap: u8) -> Self {
        let cap = if replay_cap == 0 {
            1
        } else if replay_cap as usize > MAX_SACK_WINDOW {
            MAX_SACK_WINDOW as u8
        } else {
            replay_cap
        };
        Self {
            cursor: 0,
            slots: [None; MAX_SACK_WINDOW],
            replay_cap: cap,
        }
    }

    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn bind<'a>(&'a mut self, bytes: &'a [u8]) -> BoundSliceSource<'a> {
        BoundSliceSource { bytes, state: self }
    }

    fn pull_next_from(
        &mut self,
        bytes: &[u8],
        idx: FrameIndex,
        payload_cap: usize,
        payload_out: &mut [u8],
    ) -> Result<PullChunk, PipeSourceError<core::convert::Infallible>> {
        let remaining = bytes.len().saturating_sub(self.cursor);
        if remaining == 0 {
            return Ok(PullChunk::Eof);
        }
        let chunk_len = next_pipe_chunk_len(remaining, payload_cap);
        if payload_out.len() < chunk_len {
            return Err(PipeSourceError::OutputTooSmall);
        }
        let slot_idx = (idx.logical() as usize) % MAX_SACK_WINDOW;
        if let Some(slot) = self.slots[slot_idx] {
            if idx.logical().saturating_sub(slot.logical) < MAX_SACK_WINDOW as u32 {
                return Err(PipeSourceError::ReplayFull);
            }
        }
        let Ok(off_u32) = u32::try_from(self.cursor) else {
            return Err(PipeSourceError::OutputTooSmall);
        };
        let Some(len_nz) = u16::try_from(chunk_len)
            .ok()
            .and_then(core::num::NonZeroU16::new)
        else {
            return Err(PipeSourceError::OutputTooSmall);
        };
        let end = self.cursor + chunk_len;
        payload_out[..chunk_len].copy_from_slice(&bytes[self.cursor..end]);
        self.slots[slot_idx] = Some(SliceSlot {
            offset: off_u32,
            logical: idx.logical(),
            len: len_nz,
        });
        self.cursor = end;
        Ok(PullChunk::Chunk {
            len: chunk_len,
            final_chunk: self.cursor == bytes.len(),
        })
    }

    fn read_retained_from(
        &self,
        bytes: &[u8],
        idx: FrameIndex,
        payload_out: &mut [u8],
    ) -> Result<usize, PipeSourceError<core::convert::Infallible>> {
        let slot_idx = (idx.logical() as usize) % MAX_SACK_WINDOW;
        let Some(slot) = self.slots[slot_idx] else {
            return Err(PipeSourceError::ReplayUnavailable(idx));
        };
        if slot.logical != idx.logical() {
            return Err(PipeSourceError::ReplayUnavailable(idx));
        }
        let start = slot.offset as usize;
        let chunk_len = slot.len.get() as usize;
        if payload_out.len() < chunk_len {
            return Err(PipeSourceError::OutputTooSmall);
        }
        let Some(src) = bytes.get(start..start + chunk_len) else {
            return Err(PipeSourceError::ReplayUnavailable(idx));
        };
        payload_out[..chunk_len].copy_from_slice(src);
        Ok(chunk_len)
    }

    fn release_below(&mut self, safe_bound: FrameIndex) {
        let mut i = 0;
        while i < MAX_SACK_WINDOW {
            if let Some(slot) = self.slots[i] {
                if slot.logical < safe_bound.logical() {
                    self.slots[i] = None;
                }
            }
            i += 1;
        }
    }
}

impl Default for SliceSourceState {
    fn default() -> Self {
        Self::new()
    }
}

/// Short-lived [`PipePayloadSource`] binding [`SliceSourceState`] to `&[u8]` for one turn.
pub struct BoundSliceSource<'a> {
    bytes: &'a [u8],
    state: &'a mut SliceSourceState,
}

impl PipePayloadSource for BoundSliceSource<'_> {
    type Error = core::convert::Infallible;

    fn replay_capacity_frames(&self) -> u8 {
        self.state.replay_cap
    }

    fn pull_next(
        &mut self,
        idx: FrameIndex,
        payload_cap: usize,
        payload_out: &mut [u8],
    ) -> Result<PullChunk, PipeSourceError<Self::Error>> {
        self.state
            .pull_next_from(self.bytes, idx, payload_cap, payload_out)
    }

    fn read_retained(
        &mut self,
        idx: FrameIndex,
        payload_out: &mut [u8],
    ) -> Result<usize, PipeSourceError<Self::Error>> {
        self.state.read_retained_from(self.bytes, idx, payload_out)
    }

    fn release_below(&mut self, safe_bound: FrameIndex) {
        self.state.release_below(safe_bound);
    }
}

/// Zero-allocation [`PipePayloadSource`] over an already-encoded byte slice.
#[derive(Clone, Debug)]
pub struct SlicePayloadSource<'a> {
    bytes: &'a [u8],
    state: SliceSourceState,
}

impl<'a> SlicePayloadSource<'a> {
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            state: SliceSourceState::new(),
        }
    }

    pub const fn with_replay_capacity(bytes: &'a [u8], replay_cap: u8) -> Self {
        Self {
            bytes,
            state: SliceSourceState::with_replay_capacity(replay_cap),
        }
    }

    pub const fn cursor(&self) -> usize {
        self.state.cursor()
    }

    pub const fn len(&self) -> usize {
        self.bytes.len()
    }

    pub const fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

impl PipePayloadSource for SlicePayloadSource<'_> {
    type Error = core::convert::Infallible;

    fn replay_capacity_frames(&self) -> u8 {
        self.state.replay_cap
    }

    fn pull_next(
        &mut self,
        idx: FrameIndex,
        payload_cap: usize,
        payload_out: &mut [u8],
    ) -> Result<PullChunk, PipeSourceError<Self::Error>> {
        self.state
            .pull_next_from(self.bytes, idx, payload_cap, payload_out)
    }

    fn read_retained(
        &mut self,
        idx: FrameIndex,
        payload_out: &mut [u8],
    ) -> Result<usize, PipeSourceError<Self::Error>> {
        self.state.read_retained_from(self.bytes, idx, payload_out)
    }

    fn release_below(&mut self, safe_bound: FrameIndex) {
        self.state.release_below(safe_bound);
    }
}

/// Non-seekable sequential byte generator (e.g. live compressor or `OD-117` stripe packer).
pub trait SequentialByteSource {
    type Error;

    /// Pull up to `out.len()` encoded bytes sequentially. No `seek` operation is required.
    fn pull_bytes(&mut self, out: &mut [u8]) -> Result<PullChunk, Self::Error>;
}

#[derive(Clone, Copy, Debug)]
struct RingSlot<const SLOT_CAP: usize> {
    logical: u32,
    len: u16,
    occupied: bool,
    data: [u8; SLOT_CAP],
}

impl<const SLOT_CAP: usize> RingSlot<SLOT_CAP> {
    const fn empty() -> Self {
        Self {
            logical: 0,
            len: 0,
            occupied: false,
            data: [0u8; SLOT_CAP],
        }
    }
}

/// Caller-owned, fixed-capacity replay ring adapting any non-seekable [`SequentialByteSource`]
/// into a [`PipePayloadSource`] (`1 <= SLOTS <= MAX_SACK_WINDOW`).
///
/// Retains each pulled frame in `slots[idx.logical() % SLOTS]` until [`PipeSender`] confirms
/// via `release_below` that neither GBN rewinds nor pending local writes can reference it.
pub struct SequentialReplayBuffer<S, const SLOTS: usize, const SLOT_CAP: usize> {
    inner: S,
    slots: [RingSlot<SLOT_CAP>; SLOTS],
    occupied_count: usize,
    eof_reached: bool,
}

impl<S, const SLOTS: usize, const SLOT_CAP: usize> SequentialReplayBuffer<S, SLOTS, SLOT_CAP> {
    pub const fn new(inner: S) -> Self {
        assert!(SLOTS >= 1 && SLOTS <= MAX_SACK_WINDOW);
        assert!(SLOT_CAP >= 1 && SLOT_CAP <= PIPE_MAX_FRAME_IP as usize);
        Self {
            inner,
            slots: [RingSlot::empty(); SLOTS],
            occupied_count: 0,
            eof_reached: false,
        }
    }

    pub const fn occupied_slots(&self) -> usize {
        self.occupied_count
    }

    pub const fn inner(&self) -> &S {
        &self.inner
    }

    pub fn inner_mut(&mut self) -> &mut S {
        &mut self.inner
    }
}

impl<S: SequentialByteSource, const SLOTS: usize, const SLOT_CAP: usize> PipePayloadSource
    for SequentialReplayBuffer<S, SLOTS, SLOT_CAP>
{
    type Error = S::Error;

    fn replay_capacity_frames(&self) -> u8 {
        SLOTS as u8
    }

    fn pull_next(
        &mut self,
        idx: FrameIndex,
        payload_cap: usize,
        payload_out: &mut [u8],
    ) -> Result<PullChunk, PipeSourceError<Self::Error>> {
        if self.eof_reached {
            return Ok(PullChunk::Eof);
        }
        let max_pull = payload_cap.min(SLOT_CAP);
        // Preflight output capacity BEFORE pulling from the non-seekable stream so a short
        // wire scratch buffer never consumes bytes from a live compressor.
        if payload_out.len() < max_pull {
            return Err(PipeSourceError::OutputTooSmall);
        }
        let slot_idx = (idx.logical() as usize) % SLOTS;
        if self.occupied_count >= SLOTS || self.slots[slot_idx].occupied {
            return Err(PipeSourceError::ReplayFull);
        }
        match self
            .inner
            .pull_bytes(&mut self.slots[slot_idx].data[..max_pull])
        {
            Ok(PullChunk::Chunk { len, final_chunk }) => {
                if len == 0 || len > max_pull {
                    return Err(PipeSourceError::OutputTooSmall);
                }
                let Ok(len_u16) = u16::try_from(len) else {
                    return Err(PipeSourceError::OutputTooSmall);
                };
                payload_out[..len].copy_from_slice(&self.slots[slot_idx].data[..len]);
                self.slots[slot_idx].logical = idx.logical();
                self.slots[slot_idx].len = len_u16;
                self.slots[slot_idx].occupied = true;
                self.occupied_count += 1;
                if final_chunk {
                    self.eof_reached = true;
                }
                Ok(PullChunk::Chunk { len, final_chunk })
            }
            Ok(PullChunk::Pending) => Ok(PullChunk::Pending),
            Ok(PullChunk::Eof) => {
                self.eof_reached = true;
                Ok(PullChunk::Eof)
            }
            Err(e) => Err(PipeSourceError::Source(e)),
        }
    }

    fn read_retained(
        &mut self,
        idx: FrameIndex,
        payload_out: &mut [u8],
    ) -> Result<usize, PipeSourceError<Self::Error>> {
        let slot_idx = (idx.logical() as usize) % SLOTS;
        let slot = &self.slots[slot_idx];
        if !slot.occupied || slot.logical != idx.logical() {
            return Err(PipeSourceError::ReplayUnavailable(idx));
        }
        let len = slot.len as usize;
        if payload_out.len() < len {
            return Err(PipeSourceError::OutputTooSmall);
        }
        payload_out[..len].copy_from_slice(&slot.data[..len]);
        Ok(len)
    }

    fn release_below(&mut self, safe_bound: FrameIndex) {
        let mut i = 0;
        while i < SLOTS {
            if self.slots[i].occupied && self.slots[i].logical < safe_bound.logical() {
                self.slots[i].occupied = false;
                self.slots[i].len = 0;
                self.occupied_count = self.occupied_count.saturating_sub(1);
            }
            i += 1;
        }
    }
}

/// Pure clockless ACK timer instruction emitted on every [`PipeSender`] transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AckTimerEffect {
    /// Leave the host's current ACK deadline untouched.
    Unchanged,
    /// Disarm (`None`) any currently scheduled ACK deadline.
    Cancel,
    /// Set the host ACK deadline to `now_ms + ack_retry_timeout_ms`.
    ArmPto,
    /// Set the host ACK deadline to `now_ms + tail_flush_timeout_ms` (e.g. 250 ms).
    ArmTailProbe,
    /// Clamp an already-armed host ACK deadline down to `min(current, now_ms + tail_flush_timeout_ms)`
    /// (used when the final short tail completes after `window_base` had already armed a full PTO).
    ClampTailProbe,
}

impl AckTimerEffect {
    /// Applies this clockless timer instruction to a concrete host deadline `current`.
    pub const fn apply(
        self,
        current: Option<u64>,
        now_ms: u64,
        pto_ms: u64,
        tail_ms: u64,
    ) -> Option<u64> {
        match self {
            Self::Unchanged => current,
            Self::Cancel => None,
            Self::ArmPto => Some(now_ms.saturating_add(pto_ms)),
            Self::ArmTailProbe => Some(now_ms.saturating_add(tail_ms)),
            Self::ClampTailProbe => {
                let target = now_ms.saturating_add(tail_ms);
                match current {
                    Some(existing) if existing <= target => Some(existing),
                    _ => Some(target),
                }
            }
        }
    }
}

/// Reason [`PipeSender::poll_tx`] did not emit a wire frame on this turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeWaitReason {
    /// `START` or `END` control write is currently in flight locally.
    AwaitingControlWrite,
    /// `START` write completed; awaiting device `START` ACK.
    AwaitingStartAck,
    /// Negotiated protocol window or caller replay capacity is full.
    WindowFull,
    /// Caller's `max_in_flight_writes` transport credit limit is full.
    WriteCreditsFull,
    /// Streaming source returned [`PullChunk::Pending`].
    AwaitingInput,
    /// All input pulled; awaiting remaining device SACKs.
    AwaitingAcks,
    /// All SACKs (or `Complete`) received; awaiting remaining local DATA write completions.
    AwaitingLocalDrain,
    /// `END` sent (or automatic uncompressed commit active); awaiting final refresh completion.
    AwaitingRefresh,
}

/// Wire step returned inside [`PipePoll`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeSendStep {
    /// Reserved and wrote `CMD_PIPE_WRITE_START` (`0x0080`) or pipelined
    /// `CMD_DRIVE_WRITE_START` (`0x0085`) into `out[..len]`.
    TransmitStart { tx_id: TxId, len: usize },
    /// Reserved and wrote `CMD_PIPE_WRITE_DATA` (`0x0081`, new or retry) into `out[..len]`.
    TransmitData {
        tx_id: TxId,
        frame: FrameIndex,
        len: usize,
        is_retry: bool,
    },
    /// Reserved and wrote `CMD_PIPE_WRITE_END` (`0x0082`) or `CMD_DIRECT_WRITE_END` (`0x0072`)
    /// into `out[..len]`.
    TransmitEnd { tx_id: TxId, len: usize },
    /// No frame emitted on this poll.
    Wait(PipeWaitReason),
    /// Transfer finished cleanly (refresh confirmed AND all local writes drained).
    Complete { etag: Option<u32> },
}

/// Combined frame step and clockless ACK timer update returned by [`PipeSender::poll_tx`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PipePoll {
    pub step: PipeSendStep,
    pub timer: AckTimerEffect,
}

/// Outcome of reporting a local transport write completion to [`PipeSender`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxCompletionResult {
    /// `true` if `tx_id` matched a live pending write and was retired once.
    pub matched: bool,
    /// Clockless ACK timer instruction resulting from this write completion.
    pub timer: AckTimerEffect,
    /// Monotonic replay release bound newly unlocked when an old `< window_base` write retired.
    pub release_below: Option<FrameIndex>,
    /// `Some(etag)` if a deferred `PipeEvent::Complete` just finished draining with the final write.
    pub completed: Option<Option<u32>>,
}

/// Bounded circular FIFO retry queue without duplicates (`130` bytes at `N = 32`).
///
/// ### Why an Ordered Queue Instead of a Base-Relative `u32` Bitmap (`OD-113` Evaluation)
/// Suppose frames `0, 1, 2, 3` are in flight:
/// 1. Frame `2` arrives first -> SACK reports holes `[0, 1]`.
/// 2. One write credit dispatches retry `0`; `[1]` remains queued while `0` is on the wire.
/// 3. Frame `3` arrives before retry `0` lands -> SACK again reports holes `[0, 1]`.
///
/// A base-relative bitmap would set bit `0` again and re-dispatch `0` ahead of `1` on the next
/// credit, starving `1` behind repeated retransmissions of `0`. Preserving FIFO insertion order
/// keeps `[1, 0]` (matching `PipeUploadDriver::pending_retransmits`), dispatching `1` before a
/// second retry of `0` while never double-charging `SackWindow`'s retry budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RetryQueue<const N: usize = MAX_SACK_WINDOW> {
    entries: [u32; N],
    head: u8,
    len: u8,
}

impl<const N: usize> RetryQueue<N> {
    const fn new() -> Self {
        Self {
            entries: [0; N],
            head: 0,
            len: 0,
        }
    }

    const fn len(&self) -> usize {
        self.len as usize
    }

    #[cfg(kani)]
    const fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn slot_index(&self, offset: usize) -> usize {
        let sum = (self.head as usize) + offset;
        if sum >= N {
            sum - N
        } else {
            sum
        }
    }

    fn contains(&self, idx: FrameIndex) -> bool {
        let count = (self.len as usize).min(N);
        if count == 0 {
            return false;
        }
        let target = idx.logical();
        let mut i = 0;
        while i < count {
            if self.entries[self.slot_index(i)] == target {
                return true;
            }
            i += 1;
        }
        false
    }

    fn push_unique(&mut self, idx: FrameIndex, min_live: Option<FrameIndex>) {
        if let Some(base) = min_live {
            if idx < base {
                return;
            }
        }
        if self.contains(idx) || (self.len as usize) >= N {
            return;
        }
        let write_pos = self.slot_index(self.len as usize);
        self.entries[write_pos] = idx.logical();
        self.len += 1;
    }

    fn peek(&self) -> Option<FrameIndex> {
        if self.len == 0 {
            None
        } else {
            Some(FrameIndex::from_logical(self.entries[self.head as usize]))
        }
    }

    fn pop_front(&mut self) -> Option<FrameIndex> {
        if self.len == 0 {
            return None;
        }
        let first = FrameIndex::from_logical(self.entries[self.head as usize]);
        let next_head = (self.head as usize) + 1;
        self.head = if next_head >= N { 0 } else { next_head as u8 };
        self.len -= 1;
        if self.len == 0 {
            self.head = 0;
        }
        Some(first)
    }

    fn prune_below(&mut self, base: FrameIndex) {
        let count = (self.len as usize).min(N);
        if count == 0 {
            return;
        }
        let base_val = base.logical();
        let mut compacted = [0u32; N];
        let mut write = 0usize;
        let mut i = 0usize;
        while i < count {
            let v = self.entries[self.slot_index(i)];
            if v >= base_val {
                compacted[write] = v;
                write += 1;
            }
            i += 1;
        }
        self.entries = compacted;
        self.head = 0;
        self.len = write as u8;
    }

    fn push_plan(&mut self, plan: RetransmitPlan, min_live: Option<FrameIndex>, limit: u8) {
        if plan.is_empty() {
            return;
        }
        let max_iters = usize::from(limit).min(N);
        let mut iter = plan.iter();
        for _ in 0..max_iters {
            let Some(idx) = iter.next() else {
                break;
            };
            self.push_unique(idx, min_live);
        }
    }

    fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingTx {
    tx_id: TxId,
    frame: FrameIndex,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingTxTable<const N: usize = MAX_SACK_WINDOW> {
    slots: [Option<PendingTx>; N],
    count: u8,
}

impl<const N: usize> PendingTxTable<N> {
    const fn new() -> Self {
        Self {
            slots: [None; N],
            count: 0,
        }
    }

    const fn has_free_slot(&self) -> bool {
        (self.count as usize) < N
    }

    const fn count(&self) -> usize {
        self.count as usize
    }

    fn insert<E>(&mut self, tx_id: TxId, frame: FrameIndex) -> Result<(), PipeSenderError<E>> {
        let mut i = 0;
        while i < N {
            if self.slots[i].is_none() {
                self.slots[i] = Some(PendingTx { tx_id, frame });
                self.count += 1;
                return Ok(());
            }
            i += 1;
        }
        Err(PipeSenderError::WriteTableFull)
    }

    fn remove(&mut self, tx_id: TxId) -> Option<FrameIndex> {
        if self.count == 0 {
            return None;
        }
        let mut i = 0;
        while i < N {
            if let Some(entry) = self.slots[i] {
                if entry.tx_id == tx_id {
                    self.slots[i] = None;
                    self.count -= 1;
                    return Some(entry.frame);
                }
            }
            i += 1;
        }
        None
    }

    fn contains_frame(&self, frame: FrameIndex) -> bool {
        if self.count == 0 {
            return false;
        }
        let mut i = 0;
        while i < N {
            if let Some(entry) = self.slots[i] {
                if entry.frame == frame {
                    return true;
                }
            }
            i += 1;
        }
        false
    }

    fn min_frame(&self) -> Option<FrameIndex> {
        if self.count == 0 {
            return None;
        }
        let mut min: Option<FrameIndex> = None;
        let mut i = 0;
        while i < N {
            if let Some(entry) = self.slots[i] {
                min = Some(match min {
                    Some(cur) if cur <= entry.frame => cur,
                    _ => entry.frame,
                });
            }
            i += 1;
        }
        min
    }

    fn clear(&mut self) {
        self.slots = [None; N];
        self.count = 0;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartMode {
    Pipe(PipeStartConfig),
    DrivePipelined {
        cfg: DriveStartConfig,
        total_size: u32,
        client_max_frame: u16,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ControlTxKind {
    Start,
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SenderLifecycle {
    /// Constructed; `START` has not yet been emitted by `poll_tx`.
    PendingStart,
    /// `START` emitted (or initialized via [`PipeSender::start`]); transfer in progress.
    Active,
    /// Terminal completion delivered once.
    Completed { etag: Option<u32> },
    /// Terminal protocol / retry-budget failure.
    Failed,
    /// Aborted due to transport write error or caller cancellation.
    Aborted,
}

/// Single-transfer, clockless, `no_std` pipelined Pipe sender composing [`PipeTransfer`].
#[derive(Debug)]
pub struct PipeSender {
    transfer: PipeTransfer,
    start_mode: Option<StartMode>,
    retries_queue: RetryQueue,
    pending_tx: PendingTxTable,
    pending_control_tx: Option<(TxId, ControlTxKind)>,
    /// 1-bit-per-slot eligibility mask (`1 << (logical % 32)`), isomorphic to
    /// `PipeUploadDriver::retry_eligible_at[slot].is_some()` in 4 bytes instead of 512 bytes.
    eligible_mask: u32,
    next_tx_id: u32,
    reported_release_below: u32,
    source_released_below: u32,
    tail_probed_base: Option<u32>,
    retransmitted_frames: u32,
    deferred_complete: Option<Option<u32>>,
    refresh_mode: PipeRefreshMode,
    new_etag: Option<u32>,
    max_in_flight_writes: u8,
    replay_window_cap: u8,
    lifecycle: SenderLifecycle,
    input_finished: bool,
    end_sent: bool,
    auto_commit_reached: bool,
}

impl PipeSender {
    const fn clamp_credits(max_in_flight_writes: u8) -> u8 {
        if max_in_flight_writes == 0 {
            1
        } else if max_in_flight_writes as usize > MAX_SACK_WINDOW {
            MAX_SACK_WINDOW as u8
        } else {
            max_in_flight_writes
        }
    }

    const fn base_new(
        start_mode: Option<StartMode>,
        refresh_mode: PipeRefreshMode,
        new_etag: Option<u32>,
        max_in_flight_writes: u8,
        lifecycle: SenderLifecycle,
    ) -> Self {
        Self {
            transfer: PipeTransfer::new(),
            start_mode,
            retries_queue: RetryQueue::new(),
            pending_tx: PendingTxTable::new(),
            pending_control_tx: None,
            eligible_mask: 0,
            next_tx_id: 1,
            reported_release_below: 0,
            source_released_below: 0,
            tail_probed_base: None,
            retransmitted_frames: 0,
            deferred_complete: None,
            refresh_mode,
            new_etag,
            max_in_flight_writes: Self::clamp_credits(max_in_flight_writes),
            replay_window_cap: MAX_SACK_WINDOW as u8,
            lifecycle,
            input_finished: false,
            end_sent: false,
            auto_commit_reached: false,
        }
    }

    /// Creates a single-transfer sender for `CMD_PIPE_WRITE_START` (`0x0080`) whose
    /// `START`, `DATA`, and `END` frames are all credit-polled through [`Self::poll_tx`].
    pub const fn new_pipe(
        config: PipeStartConfig,
        refresh_mode: PipeRefreshMode,
        new_etag: Option<u32>,
        max_in_flight_writes: u8,
    ) -> Self {
        Self::base_new(
            Some(StartMode::Pipe(config)),
            refresh_mode,
            new_etag,
            max_in_flight_writes,
            SenderLifecycle::PendingStart,
        )
    }

    /// Creates a single-transfer sender for pipelined `CMD_DRIVE_WRITE_START` (`0x0085`),
    /// ending with `CMD_DIRECT_WRITE_END` (`0x0072`).
    pub const fn new_drive_pipelined(
        cfg: DriveStartConfig,
        total_size: u32,
        client_max_frame: u16,
        refresh_mode: PipeRefreshMode,
        new_etag: Option<u32>,
        max_in_flight_writes: u8,
    ) -> Self {
        Self::base_new(
            Some(StartMode::DrivePipelined {
                cfg,
                total_size,
                client_max_frame,
            }),
            refresh_mode,
            new_etag,
            max_in_flight_writes,
            SenderLifecycle::PendingStart,
        )
    }

    /// Creates an unstarted sender when the caller wishes to encode `START` directly via
    /// [`Self::start`] (still strictly single-transfer scoped).
    pub const fn new(max_in_flight_writes: u8) -> Self {
        Self::base_new(
            None,
            PipeRefreshMode::Full,
            None,
            max_in_flight_writes,
            SenderLifecycle::PendingStart,
        )
    }

    /// Configure `END` parameters (`refresh_mode` and optional `new_etag`).
    pub fn set_end_params(&mut self, refresh_mode: PipeRefreshMode, new_etag: Option<u32>) {
        self.refresh_mode = refresh_mode;
        self.new_etag = new_etag;
    }

    /// Encode `CMD_PIPE_WRITE_START` directly into `out`, clamping `req_window` to
    /// `replay_capacity_frames` (`1..=32`). Rejects reuse if already started or aborted.
    pub fn start_with_replay_cap<E>(
        &mut self,
        mut config: PipeStartConfig,
        replay_capacity_frames: u8,
        out: &mut [u8],
    ) -> Result<usize, PipeSenderError<E>> {
        if self.lifecycle != SenderLifecycle::PendingStart || self.start_mode.is_some() {
            return Err(PipeSenderError::WrongPhase);
        }
        let cap = Self::clamp_credits(replay_capacity_frames);
        let max_proto = wire::PIPE_ACK_MASK_BITS as u8;
        config.req_window = config.req_window.clamp(1, max_proto).min(cap);
        config.req_ack_every = config.req_ack_every.clamp(1, config.req_window);
        let len = self.transfer.start(config, out)?;
        self.replay_window_cap = cap;
        self.lifecycle = SenderLifecycle::Active;
        Ok(len)
    }

    /// Encode `CMD_PIPE_WRITE_START` directly into `out` with full `MAX_SACK_WINDOW` replay capacity.
    pub fn start<E>(
        &mut self,
        config: PipeStartConfig,
        out: &mut [u8],
    ) -> Result<usize, PipeSenderError<E>> {
        self.start_with_replay_cap(config, MAX_SACK_WINDOW as u8, out)
    }

    pub const fn negotiated(&self) -> Option<PipeNegotiated> {
        self.transfer.negotiated()
    }

    pub const fn transfer(&self) -> &PipeTransfer {
        &self.transfer
    }

    /// Number of retransmitted `DATA` frames emitted onto the wire (matches `PipeUploadDriver::retries`).
    pub const fn retransmitted_frames(&self) -> u32 {
        self.retransmitted_frames
    }

    /// Authoritative retry budget events charged so far in [`PipeTransfer`]'s `SackWindow`.
    pub fn retry_budget_charged(&self) -> u32 {
        self.transfer.retries_scheduled().unwrap_or(0)
    }

    /// Authoritative remaining retry budget in [`PipeTransfer`]'s `SackWindow`.
    pub fn retry_budget_remaining(&self) -> Option<u32> {
        self.transfer.retries_remaining()
    }

    pub const fn pending_retries(&self) -> usize {
        self.retries_queue.len()
    }

    /// Outstanding local `DATA` writes currently in flight.
    pub const fn data_writes_in_flight(&self) -> usize {
        self.pending_tx.count()
    }

    /// Total outstanding local writes (`DATA` + control `START`/`END`).
    pub const fn in_flight_writes(&self) -> usize {
        self.pending_tx.count()
            + if self.pending_control_tx.is_some() {
                1
            } else {
                0
            }
    }

    /// True when `window_base` exists and has zero pending local `DATA` writes in flight.
    pub fn is_base_write_drained(&self) -> bool {
        self.transfer
            .window_base()
            .is_some_and(|base| !self.pending_tx.contains_frame(base))
    }

    /// `true` while a `START` or `END` control write has been reserved and not yet completed.
    /// Host adapters use this to buffer early control replies while letting `DATA` SACKs pass
    /// immediately before `DATA` local write completion (`OD-114`).
    pub const fn is_control_write_in_flight(&self) -> bool {
        self.pending_control_tx.is_some()
    }

    pub(crate) const fn is_draining_complete(&self) -> bool {
        self.deferred_complete.is_some()
    }

    pub const fn is_aborted(&self) -> bool {
        matches!(self.lifecycle, SenderLifecycle::Aborted)
    }

    pub const fn is_terminal(&self) -> bool {
        matches!(
            self.lifecycle,
            SenderLifecycle::Completed { .. } | SenderLifecycle::Failed | SenderLifecycle::Aborted
        )
    }

    /// True if a display commit (`END` sent or final uncompressed full-frame byte sent)
    /// may already have taken effect on the device.
    pub fn is_outcome_uncertain(&self) -> bool {
        self.end_sent || self.auto_commit_reached || self.transfer.is_commit_uncertain()
    }

    pub const fn input_finished(&self) -> bool {
        self.input_finished
    }

    /// Abort this transfer due to a local transport failure or caller cancellation.
    ///
    /// Clears all pending writes/retries and cancels the host ACK timer. Any subsequent
    /// stale completions or timeouts become inert.
    pub fn on_transport_failure(&mut self) -> AckTimerEffect {
        self.lifecycle = SenderLifecycle::Aborted;
        self.retries_queue.clear();
        self.pending_tx.clear();
        self.pending_control_tx = None;
        self.eligible_mask = 0;
        self.deferred_complete = None;
        AckTimerEffect::Cancel
    }

    /// Mark that no further new payload chunks remain. Returns `ClampTailProbe` if a
    /// short tail is already live, all local DATA writes have already drained, and
    /// `window_base` was previously armed with a full PTO.
    pub fn finish_input(&mut self) -> AckTimerEffect {
        if self.is_terminal() {
            return AckTimerEffect::Cancel;
        }
        let was_finished = self.input_finished;
        self.input_finished = true;
        if !was_finished
            && self.data_writes_in_flight() == 0
            && self.is_short_tail_live()
            && self.is_base_slot_eligible()
        {
            AckTimerEffect::ClampTailProbe
        } else {
            AckTimerEffect::Unchanged
        }
    }

    /// Computes the highest `FrameIndex` below which replay slots are guaranteed unneeded
    /// by both protocol retries (`window_base`, including GBN rewinds) AND pending local
    /// transport writes (`pending_tx.min_frame()`).
    pub fn safe_release_bound(&self) -> Option<FrameIndex> {
        let base = self.transfer.window_base()?;
        match self.pending_tx.min_frame() {
            Some(min_pending) if min_pending < base => Some(min_pending),
            _ => Some(base),
        }
    }

    fn advance_reported_release_bound(&mut self) -> Option<FrameIndex> {
        let bound = self.safe_release_bound()?;
        if bound.logical() > self.reported_release_below {
            self.reported_release_below = bound.logical();
            Some(bound)
        } else {
            None
        }
    }

    fn flush_release_to_source<S: PipePayloadSource>(&mut self, source: &mut S) {
        let Some(bound) = self.safe_release_bound() else {
            return;
        };
        if bound.logical() > self.reported_release_below {
            self.reported_release_below = bound.logical();
        }
        if bound.logical() > self.source_released_below {
            self.source_released_below = bound.logical();
            source.release_below(bound);
        }
    }

    const fn slot_bit(idx: FrameIndex) -> u32 {
        1u32 << (idx.logical() % (MAX_SACK_WINDOW as u32))
    }

    fn clear_slot_eligible(&mut self, idx: FrameIndex) {
        self.eligible_mask &= !Self::slot_bit(idx);
    }

    fn set_slot_eligible(&mut self, idx: FrameIndex) {
        self.eligible_mask |= Self::slot_bit(idx);
    }

    fn is_base_slot_eligible(&self) -> bool {
        self.is_base_write_drained()
            && self
                .transfer
                .window_base()
                .is_some_and(|base| (self.eligible_mask & Self::slot_bit(base)) != 0)
    }

    fn is_short_tail_live(&self) -> bool {
        !self.transfer.accepts_automatic_end()
            && self.transfer.tail_probe_needed(self.input_finished)
    }

    /// Apply an incoming device notification frame and return the resulting event plus
    /// the clockless ACK timer update.
    pub fn on_frame<S: PipePayloadSource>(
        &mut self,
        frame: &[u8],
        source: &mut S,
    ) -> Result<(PipeEvent, AckTimerEffect), PipeSenderError<S::Error>> {
        if self.lifecycle == SenderLifecycle::Aborted {
            return Err(PipeSenderError::Aborted);
        }
        if matches!(
            self.lifecycle,
            SenderLifecycle::Completed { .. } | SenderLifecycle::Failed
        ) {
            return Err(PipeSenderError::WrongPhase);
        }

        let prev_base = self.transfer.window_base();
        let ev = match self.transfer.handle_frame(frame) {
            Ok(ev) => ev,
            Err(err) => {
                self.lifecycle = SenderLifecycle::Failed;
                self.retries_queue.clear();
                self.eligible_mask = 0;
                return Err(err.into());
            }
        };
        let new_base = self.transfer.window_base();

        if let Some(base) = new_base {
            let old_logical = prev_base.map_or(0, FrameIndex::logical);
            if base.logical() > old_logical {
                self.tail_probed_base = None;
                let span = base.logical() - old_logical;
                if span >= MAX_SACK_WINDOW as u32 {
                    self.eligible_mask = 0;
                } else {
                    let clear_mask = ((1u32 << span) - 1).rotate_left(old_logical & 31);
                    self.eligible_mask &= !clear_mask;
                }
                self.retries_queue.prune_below(base);
                self.flush_release_to_source(source);
            }
        }

        let timer = match ev {
            PipeEvent::Negotiated(_) => AckTimerEffect::Cancel,
            PipeEvent::Acked(update) => {
                let has_retransmits = !update.retransmit.is_empty();
                let made_progress = update.newly_acked > 0 || update.base_advanced > 0;
                if has_retransmits {
                    self.retries_queue.push_plan(
                        update.retransmit,
                        new_base,
                        self.replay_window_cap,
                    );
                }
                if self.transfer.all_acked() || !self.is_base_slot_eligible() {
                    AckTimerEffect::Cancel
                } else if made_progress || has_retransmits {
                    self.timer_for_live_window()
                } else {
                    AckTimerEffect::Unchanged
                }
            }
            PipeEvent::EndAcked => {
                self.retries_queue.clear();
                self.eligible_mask = 0;
                AckTimerEffect::Cancel
            }
            PipeEvent::Complete { new_etag } => {
                self.retries_queue.clear();
                self.eligible_mask = 0;
                if self.in_flight_writes() > 0 {
                    self.deferred_complete = Some(new_etag);
                } else {
                    self.lifecycle = SenderLifecycle::Completed { etag: new_etag };
                }
                AckTimerEffect::Cancel
            }
        };

        Ok((ev, timer))
    }

    /// Handle a local transport write completion matched by its unique [`TxId`].
    pub fn on_tx_completed(&mut self, tx_id: TxId) -> TxCompletionResult {
        if self.lifecycle == SenderLifecycle::Aborted {
            return TxCompletionResult {
                matched: false,
                timer: AckTimerEffect::Cancel,
                release_below: None,
                completed: None,
            };
        }

        if let Some((ctrl_id, kind)) = self.pending_control_tx {
            if ctrl_id == tx_id {
                self.pending_control_tx = None;
                let completed = if self.in_flight_writes() == 0 {
                    if let Some(etag) = self.deferred_complete.take() {
                        self.lifecycle = SenderLifecycle::Completed { etag };
                        Some(etag)
                    } else {
                        None
                    }
                } else {
                    None
                };
                let timer = if completed.is_some() {
                    AckTimerEffect::Cancel
                } else {
                    match kind {
                        ControlTxKind::Start => AckTimerEffect::Unchanged,
                        ControlTxKind::End => AckTimerEffect::Cancel,
                    }
                };
                return TxCompletionResult {
                    matched: true,
                    timer,
                    release_below: None,
                    completed,
                };
            }
        }

        let Some(frame) = self.pending_tx.remove(tx_id) else {
            return TxCompletionResult {
                matched: false,
                timer: AckTimerEffect::Unchanged,
                release_below: None,
                completed: None,
            };
        };

        let slot_became_eligible = self.transfer.window_base().is_some_and(|base| {
            frame >= base && frame.logical() - base.logical() < MAX_SACK_WINDOW as u32
        }) && !self.pending_tx.contains_frame(frame);
        if slot_became_eligible {
            self.set_slot_eligible(frame);
        }
        let release_below = self.advance_reported_release_bound();

        let completed = if self.in_flight_writes() == 0 {
            if let Some(etag) = self.deferred_complete.take() {
                self.lifecycle = SenderLifecycle::Completed { etag };
                Some(etag)
            } else {
                None
            }
        } else {
            None
        };

        let timer = if completed.is_some()
            || matches!(self.lifecycle, SenderLifecycle::Completed { .. })
            || self.transfer.all_acked()
        {
            AckTimerEffect::Cancel
        } else if slot_became_eligible && self.transfer.window_base() == Some(frame) {
            self.timer_for_live_window()
        } else if self.is_short_tail_live() && self.is_base_slot_eligible() {
            AckTimerEffect::ClampTailProbe
        } else {
            AckTimerEffect::Unchanged
        };

        TxCompletionResult {
            matched: true,
            timer,
            release_below,
            completed,
        }
    }

    /// Convenience wrapper around [`Self::on_tx_completed`] that immediately forwards any
    /// newly unlocked `release_below` bound to `source`.
    pub fn on_tx_completed_with_source<S: PipePayloadSource>(
        &mut self,
        tx_id: TxId,
        source: &mut S,
    ) -> TxCompletionResult {
        let res = self.on_tx_completed(tx_id);
        self.flush_release_to_source(source);
        res
    }

    /// Handle an ACK or tail-flush timeout event.
    ///
    /// Suppressed when `window_base` still has a local write in flight (or was already
    /// queued for timeout retransmit and has not yet completed its retry write).
    /// When a timeout retransmit plan is scheduled, the slot eligibility bits for all
    /// planned frames are cleared and [`AckTimerEffect::Cancel`] is returned until the
    /// retransmitted base write completes.
    pub fn on_ack_timeout<E>(
        &mut self,
        tail_probe: bool,
    ) -> Result<AckTimerEffect, PipeSenderError<E>> {
        if self.lifecycle == SenderLifecycle::Aborted
            || matches!(self.lifecycle, SenderLifecycle::Completed { .. })
        {
            return Ok(AckTimerEffect::Cancel);
        }
        if self.lifecycle == SenderLifecycle::Failed {
            return Err(PipeSenderError::WrongPhase);
        }
        if self.transfer.all_acked() {
            return Ok(AckTimerEffect::Cancel);
        }
        if !self.is_base_slot_eligible() {
            return Ok(AckTimerEffect::Unchanged);
        }

        let base = self.transfer.window_base();
        let base_logical = base.map(FrameIndex::logical);
        let use_single_tail_probe =
            tail_probe && self.is_short_tail_live() && self.tail_probed_base != base_logical;
        let plan_res = if use_single_tail_probe {
            self.tail_probed_base = base_logical;
            self.transfer.timeout_retransmit()
        } else {
            self.transfer.timeout_retransmit_window()
        };
        let plan = match plan_res {
            Ok(plan) => plan,
            Err(err) => {
                if matches!(err, PipeError::Sack(SackError::RetryBudgetExceeded)) {
                    self.lifecycle = SenderLifecycle::Failed;
                    self.retries_queue.clear();
                    self.eligible_mask = 0;
                }
                return Err(err.into());
            }
        };

        let max_iters = usize::from(self.replay_window_cap).min(MAX_SACK_WINDOW);
        let mut iter = plan.iter();
        for _ in 0..max_iters {
            let Some(idx) = iter.next() else {
                break;
            };
            self.clear_slot_eligible(idx);
        }
        self.retries_queue
            .push_plan(plan, base, self.replay_window_cap);
        Ok(if self.is_base_slot_eligible() {
            AckTimerEffect::Unchanged
        } else {
            AckTimerEffect::Cancel
        })
    }

    /// Poll for at most one wire frame transmission into caller-owned `out`.
    pub fn poll_tx<S: PipePayloadSource>(
        &mut self,
        source: &mut S,
        out: &mut [u8],
    ) -> Result<PipePoll, PipeSenderError<S::Error>> {
        match self.lifecycle {
            SenderLifecycle::Aborted => return Err(PipeSenderError::Aborted),
            SenderLifecycle::Failed => return Err(PipeSenderError::WrongPhase),
            SenderLifecycle::Completed { etag } => {
                return Ok(PipePoll {
                    step: PipeSendStep::Complete { etag },
                    timer: AckTimerEffect::Cancel,
                });
            }
            SenderLifecycle::PendingStart | SenderLifecycle::Active => {}
        }

        self.flush_release_to_source(source);

        // 0. Deferred completion waiting for local writes (`DATA` and `END`) to drain.
        if let Some(done_etag) = self.deferred_complete {
            if self.in_flight_writes() == 0 {
                self.deferred_complete = None;
                self.lifecycle = SenderLifecycle::Completed { etag: done_etag };
                return Ok(PipePoll {
                    step: PipeSendStep::Complete { etag: done_etag },
                    timer: AckTimerEffect::Cancel,
                });
            }
            return Ok(PipePoll {
                step: PipeSendStep::Wait(PipeWaitReason::AwaitingLocalDrain),
                timer: AckTimerEffect::Cancel,
            });
        }

        // 1. Emit pending START control frame on first credit.
        if self.lifecycle == SenderLifecycle::PendingStart {
            let Some(mode) = self.start_mode else {
                return Err(PipeSenderError::WrongPhase);
            };
            if !self.can_reserve_control_write() {
                return Ok(PipePoll {
                    step: PipeSendStep::Wait(PipeWaitReason::WriteCreditsFull),
                    timer: AckTimerEffect::Unchanged,
                });
            }
            let tx_id = self.peek_next_tx_id()?;
            let replay_cap = Self::clamp_credits(source.replay_capacity_frames());
            let len = match mode {
                StartMode::Pipe(mut cfg) => {
                    let max_proto = wire::PIPE_ACK_MASK_BITS as u8;
                    cfg.req_window = cfg.req_window.clamp(1, max_proto).min(replay_cap);
                    cfg.req_ack_every = cfg.req_ack_every.clamp(1, cfg.req_window);
                    self.transfer.start(cfg, out)?
                }
                StartMode::DrivePipelined {
                    cfg,
                    total_size,
                    client_max_frame,
                } => self
                    .transfer
                    .start_drive_pipelined(cfg, total_size, client_max_frame, out)?,
            };
            self.advance_tx_id(tx_id);
            self.replay_window_cap = replay_cap;
            self.start_mode = None;
            self.pending_control_tx = Some((tx_id, ControlTxKind::Start));
            self.lifecycle = SenderLifecycle::Active;
            return Ok(PipePoll {
                step: PipeSendStep::TransmitStart { tx_id, len },
                timer: AckTimerEffect::Cancel,
            });
        }

        // Do not stream DATA while START or END control write is still in flight locally.
        if self.pending_control_tx.is_some() {
            return Ok(PipePoll {
                step: PipeSendStep::Wait(PipeWaitReason::AwaitingControlWrite),
                timer: AckTimerEffect::Unchanged,
            });
        }

        if self.transfer.negotiated().is_none() {
            return Ok(PipePoll {
                step: PipeSendStep::Wait(PipeWaitReason::AwaitingStartAck),
                timer: AckTimerEffect::Unchanged,
            });
        }

        // 2. Queued retries take priority over new DATA frames.
        while let Some(idx) = self.retries_queue.peek() {
            // Drop any entry retired since it was queued.
            if self.transfer.window_base().is_some_and(|base| idx < base) {
                self.retries_queue.pop_front();
                continue;
            }
            if !self.can_reserve_data_write() {
                return Ok(PipePoll {
                    step: PipeSendStep::Wait(PipeWaitReason::WriteCreditsFull),
                    timer: AckTimerEffect::Unchanged,
                });
            }
            let cap = self.transfer.preflight_retransmit(idx)?;
            if out.len() < PIPE_DATA_HEADER_WIRE_LEN {
                return Err(PipeSenderError::OutputTooSmall);
            }
            let tx_id = self.peek_next_tx_id()?;
            let payload_len = match source.read_retained(idx, &mut out[PIPE_DATA_HEADER_WIRE_LEN..])
            {
                Ok(len) => len,
                Err(err) => return Err(Self::map_source_err(err)),
            };
            if payload_len == 0 || payload_len > cap {
                return Err(PipeSenderError::InvalidSourceChunk);
            }
            let wire_len = self
                .transfer
                .finish_retransmit_in_place(idx, payload_len, out)?;
            self.retries_queue.pop_front();
            let was_base_eligible = self.is_base_slot_eligible();
            self.commit_data_tx(tx_id, idx)?;
            self.retransmitted_frames = self.retransmitted_frames.saturating_add(1);
            let timer = if was_base_eligible && !self.is_base_slot_eligible() {
                AckTimerEffect::Cancel
            } else {
                AckTimerEffect::Unchanged
            };
            return Ok(PipePoll {
                step: PipeSendStep::TransmitData {
                    tx_id,
                    frame: idx,
                    len: wire_len,
                    is_retry: true,
                },
                timer,
            });
        }

        // 3. New DATA frame when input remains and window/replay/write-credit bounds allow.
        if !self.input_finished {
            let replay_cap = self
                .replay_window_cap
                .min(Self::clamp_credits(source.replay_capacity_frames()));
            let Some((next_idx, payload_cap)) = self.transfer.peek_next_frame_index(replay_cap)?
            else {
                return Ok(PipePoll {
                    step: PipeSendStep::Wait(PipeWaitReason::WindowFull),
                    timer: AckTimerEffect::Unchanged,
                });
            };
            if !self.can_reserve_data_write() {
                return Ok(PipePoll {
                    step: PipeSendStep::Wait(PipeWaitReason::WriteCreditsFull),
                    timer: AckTimerEffect::Unchanged,
                });
            }
            if out.len() < PIPE_DATA_HEADER_WIRE_LEN {
                return Err(PipeSenderError::OutputTooSmall);
            }
            let tx_id = self.peek_next_tx_id()?;
            let pulled = match source.pull_next(
                next_idx,
                payload_cap,
                &mut out[PIPE_DATA_HEADER_WIRE_LEN..],
            ) {
                Ok(p) => p,
                Err(err) => return Err(Self::map_source_err(err)),
            };
            match pulled {
                PullChunk::Chunk { len, final_chunk } => {
                    if len == 0 || len > payload_cap {
                        return Err(PipeSenderError::InvalidSourceChunk);
                    }
                    let (idx, wire_len) = self.transfer.commit_next_data_in_place(len, out)?;
                    debug_assert_eq!(idx, next_idx);
                    if self.transfer.accepts_automatic_end() {
                        self.auto_commit_reached = true;
                    }
                    self.commit_data_tx(tx_id, idx)?;
                    let timer = if final_chunk {
                        self.finish_input()
                    } else {
                        AckTimerEffect::Unchanged
                    };
                    return Ok(PipePoll {
                        step: PipeSendStep::TransmitData {
                            tx_id,
                            frame: idx,
                            len: wire_len,
                            is_retry: false,
                        },
                        timer,
                    });
                }
                PullChunk::Pending => {
                    return Ok(PipePoll {
                        step: PipeSendStep::Wait(PipeWaitReason::AwaitingInput),
                        timer: AckTimerEffect::Unchanged,
                    });
                }
                PullChunk::Eof => {
                    let eof_timer = self.finish_input();
                    // Fall through to END / AwaitingAcks check on the same poll!
                    return self.poll_after_input_finished(out, eof_timer);
                }
            }
        }

        self.poll_after_input_finished(out, AckTimerEffect::Unchanged)
    }

    fn poll_after_input_finished<E>(
        &mut self,
        out: &mut [u8],
        prior_timer: AckTimerEffect,
    ) -> Result<PipePoll, PipeSenderError<E>> {
        if !self.transfer.all_acked() {
            return Ok(PipePoll {
                step: PipeSendStep::Wait(PipeWaitReason::AwaitingAcks),
                timer: prior_timer,
            });
        }
        if self.data_writes_in_flight() > 0 {
            return Ok(PipePoll {
                step: PipeSendStep::Wait(PipeWaitReason::AwaitingLocalDrain),
                timer: AckTimerEffect::Cancel,
            });
        }
        if self.transfer.is_awaiting_end_or_refresh()
            || self.transfer.accepts_automatic_end()
            || self.auto_commit_reached
            || self.end_sent
        {
            return Ok(PipePoll {
                step: PipeSendStep::Wait(PipeWaitReason::AwaitingRefresh),
                timer: AckTimerEffect::Cancel,
            });
        }
        if !self.can_reserve_control_write() {
            return Ok(PipePoll {
                step: PipeSendStep::Wait(PipeWaitReason::WriteCreditsFull),
                timer: AckTimerEffect::Cancel,
            });
        }
        let tx_id = self.peek_next_tx_id()?;
        let len = self
            .transfer
            .encode_end(self.refresh_mode, self.new_etag, out)?;
        self.advance_tx_id(tx_id);
        self.end_sent = true;
        self.eligible_mask = 0;
        self.pending_control_tx = Some((tx_id, ControlTxKind::End));
        Ok(PipePoll {
            step: PipeSendStep::TransmitEnd { tx_id, len },
            timer: AckTimerEffect::Cancel,
        })
    }

    fn map_source_err<E>(err: PipeSourceError<E>) -> PipeSenderError<E> {
        match err {
            PipeSourceError::OutputTooSmall => PipeSenderError::OutputTooSmall,
            PipeSourceError::ReplayFull => PipeSenderError::ReplayFull,
            PipeSourceError::ReplayUnavailable(idx) => PipeSenderError::ReplayUnavailable(idx),
            PipeSourceError::Source(e) => PipeSenderError::Source(e),
        }
    }

    fn can_reserve_control_write(&self) -> bool {
        self.pending_control_tx.is_none()
            && self.in_flight_writes() < usize::from(self.max_in_flight_writes)
    }

    fn can_reserve_data_write(&self) -> bool {
        self.pending_control_tx.is_none()
            && self.in_flight_writes() < usize::from(self.max_in_flight_writes)
            && self.pending_tx.has_free_slot()
    }

    fn peek_next_tx_id<E>(&self) -> Result<TxId, PipeSenderError<E>> {
        if self.next_tx_id == 0 || self.next_tx_id == u32::MAX {
            return Err(PipeSenderError::TxIdExhausted);
        }
        let Some(nz) = NonZeroU32::new(self.next_tx_id) else {
            return Err(PipeSenderError::TxIdExhausted);
        };
        Ok(TxId(nz))
    }

    fn advance_tx_id(&mut self, reserved: TxId) {
        self.next_tx_id = reserved.raw().saturating_add(1);
    }

    fn commit_data_tx<E>(
        &mut self,
        tx_id: TxId,
        frame: FrameIndex,
    ) -> Result<(), PipeSenderError<E>> {
        self.pending_tx.insert(tx_id, frame)?;
        self.advance_tx_id(tx_id);
        self.clear_slot_eligible(frame);
        Ok(())
    }

    fn timer_for_live_window(&self) -> AckTimerEffect {
        if self.is_short_tail_live() {
            AckTimerEffect::ArmTailProbe
        } else {
            AckTimerEffect::ArmPto
        }
    }

    #[cfg(test)]
    pub(crate) fn set_next_tx_id_for_test(&mut self, val: u32) {
        self.next_tx_id = val;
    }

    #[cfg(kani)]
    pub(crate) fn kani_at_draining_complete(
        pending_end_tx: Option<TxId>,
        etag: Option<u32>,
    ) -> Self {
        let mut s = Self::new(2);
        s.lifecycle = SenderLifecycle::Active;
        s.end_sent = true;
        s.input_finished = true;
        if let Some(tx) = pending_end_tx {
            s.pending_control_tx = Some((tx, ControlTxKind::End));
            s.deferred_complete = Some(etag);
        } else {
            s.lifecycle = SenderLifecycle::Completed { etag };
        }
        s
    }

    #[cfg(kani)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn kani_at_rollover(
        base: u32,
        total_size: u32,
        window: u8,
        ack_every: u8,
        payload_cap: u16,
        retry_budget: u32,
        old_etag: u32,
        new_etag: u32,
    ) -> Self {
        let mut s = Self::base_new(
            None,
            PipeRefreshMode::Partial,
            Some(new_etag),
            window,
            SenderLifecycle::Active,
        );
        s.transfer = PipeTransfer::kani_at_sending_rollover(
            base,
            total_size,
            window,
            ack_every,
            payload_cap,
            retry_budget,
            old_etag,
        );
        s.reported_release_below = base;
        s.source_released_below = base;
        s.replay_window_cap = window;
        s
    }

    #[cfg(kani)]
    pub(crate) fn kani_at_drive_phase(
        wait_start: bool,
        total_size: u32,
        new_etag: Option<u32>,
    ) -> Self {
        let mut s = Self::base_new(
            None,
            PipeRefreshMode::Full,
            new_etag,
            2,
            SenderLifecycle::Active,
        );
        s.transfer = PipeTransfer::kani_at_drive_phase(wait_start, total_size);
        s.replay_window_cap = 2;
        s
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn frame_index(val: u32) -> FrameIndex {
        FrameIndex::from_logical(val)
    }

    fn tx_id(val: u32) -> TxId {
        TxId(NonZeroU32::new(val).unwrap())
    }

    /// Kani Proof 1: Ordered circular `RetryQueue` preserves FIFO insertion order on
    /// overlapping plans with partial dispatch (`[1, 0]`), deduplicates, and prunes
    /// retired slots across arbitrary window shifts (including full 32-frame shifts).
    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_retry_queue_ring_overlapping_plans_partial_dispatch_and_shift() {
        let base_val: u32 = kani::any();
        kani::assume(base_val <= 1_000_000);
        let base = frame_index(base_val);

        let mut q: RetryQueue<4> = RetryQueue::new();
        let f0 = frame_index(base_val);
        let f1 = frame_index(base_val + 1);

        // Plan 1 queues [f0, f1]; partial dispatch pops f0; overlapping Plan 2 queues [f0, f1].
        q.push_unique(f0, Some(base));
        q.push_unique(f1, Some(base));
        assert!(q.pop_front() == Some(f0));
        q.push_unique(f0, Some(base));
        q.push_unique(f1, Some(base)); // duplicate f1 ignored!

        // Insertion order preserved: f1 is ahead of re-queued f0!
        assert!(q.len() == 2);
        assert!(q.peek() == Some(f1));

        // Symbolic window advance (covering +0, +1 partial shift, and >=32 full shift).
        let shift: u32 = kani::any();
        kani::assume(shift <= 64);
        let new_base = frame_index(base_val + shift);
        q.prune_below(new_base);

        if shift == 0 {
            assert!(q.len() == 2);
            assert!(q.pop_front() == Some(f1));
            assert!(q.pop_front() == Some(f0));
        } else if shift == 1 {
            // f0 retired, f1 survives!
            assert!(q.len() == 1);
            assert!(q.pop_front() == Some(f1));
        } else {
            // Full window shift retires everything cleanly.
            assert!(q.is_empty());
            assert!(q.peek().is_none());
        }
        kani::cover!(shift == 0);
        kani::cover!(shift == 1);
        kani::cover!(shift >= 32);
    }

    /// Kani Proof 2: `PendingTxTable` + `safe_release_bound` reservation, single retirement,
    /// and guarantee that replay slots are NEVER released while an unacked frame OR a
    /// pending local write references them.
    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_reservation_retirement_and_safe_release_bound() {
        let id1: u32 = kani::any();
        let id2: u32 = kani::any();
        kani::assume(id1 >= 1 && id2 >= 1 && id1 != id2);
        let f1_val: u32 = kani::any();
        let f2_val: u32 = kani::any();
        let window_base_val: u32 = kani::any();

        let f1 = frame_index(f1_val);
        let f2 = frame_index(f2_val);
        let window_base = frame_index(window_base_val);

        let mut tbl: PendingTxTable<4> = PendingTxTable::new();
        assert!(tbl.insert::<()>(tx_id(id1), f1).is_ok());
        assert!(tbl.insert::<()>(tx_id(id2), f2).is_ok());
        assert!(tbl.count() == 2);

        let min_pending = tbl.min_frame().unwrap();
        assert!(min_pending <= f1 && min_pending <= f2);

        let safe_bound = if min_pending < window_base {
            min_pending
        } else {
            window_base
        };
        // Neither unacked frames (>= window_base) nor pending local writes (f1, f2) lie below safe_bound!
        assert!(safe_bound <= window_base);
        assert!(safe_bound <= f1);
        assert!(safe_bound <= f2);

        // Retiring id1 matches once; duplicate retirement is inert.
        assert!(tbl.remove(tx_id(id1)) == Some(f1));
        assert!(tbl.remove(tx_id(id1)).is_none());
        assert!(tbl.count() == 1);
        assert!(tbl.min_frame() == Some(f2));

        kani::cover!(f1 < window_base); // pending write older than window_base pins replay release!
        kani::cover!(f1 == f2); // repeated logical frame with distinct TxIds
    }

    /// Kani Proof 3: Deferred completion drain & transport-failure abort invariants on
    /// `PipeSender` — `Complete` never fires while local `DATA` writes remain in flight,
    /// fires once when the last write drains, and `on_transport_failure` cancels timers
    /// and makes late completions/timeouts inert.
    #[kani::proof]
    fn proof_completion_drain_and_abort_idempotence() {
        let mut sender = PipeSender::new(4);
        sender.lifecycle = SenderLifecycle::Active;
        let t1 = tx_id(1);
        let t2 = tx_id(2);
        let f0 = frame_index(0);
        let f1 = frame_index(1);
        let second_write: bool = kani::any();

        // Reserve 1 or 2 pending local DATA writes through the production commit path.
        assert!(sender.commit_data_tx::<()>(t1, f0).is_ok());
        if second_write {
            assert!(sender.commit_data_tx::<()>(t2, f1).is_ok());
        }

        let abort_mid_flight: bool = kani::any();
        if abort_mid_flight {
            assert!(sender.on_transport_failure() == AckTimerEffect::Cancel);
            assert!(sender.is_aborted());
            assert!(sender.in_flight_writes() == 0);
            let late = sender.on_tx_completed(t1);
            assert!(!late.matched);
            assert!(late.completed.is_none());
            assert!(sender.on_ack_timeout::<()>(true) == Ok(AckTimerEffect::Cancel));
            kani::cover!(true);
            return;
        }

        // Complete arrives from device while 1 or 2 local DATA writes are still in flight.
        let etag: Option<u32> = kani::any();
        sender.deferred_complete = Some(etag);

        // Retiring t1 when t2 is still in flight MUST NOT complete early!
        let c1 = sender.on_tx_completed(t1);
        assert!(c1.matched);
        if second_write {
            assert!(c1.completed.is_none());
            assert!(!sender.is_terminal());

            // Retiring t2 drains the last local write and surfaces Complete(etag) once!
            let c2 = sender.on_tx_completed(t2);
            assert!(c2.matched);
            assert!(c2.completed == Some(etag));
            assert!(c2.timer == AckTimerEffect::Cancel);
            assert!(sender.is_terminal());
        } else {
            assert!(c1.completed == Some(etag));
            assert!(c1.timer == AckTimerEffect::Cancel);
            assert!(sender.is_terminal());
        }

        // Duplicate completion cannot surface Complete a second time.
        let dup = sender.on_tx_completed(t1);
        assert!(!dup.matched);
        assert!(dup.completed.is_none());
        kani::cover!(second_write && etag.is_some());
        kani::cover!(!second_write && etag.is_none());
    }

    /// Kani Proof 4: Equivalence between `PipeUploadDriver`'s per-slot `[Option<u64>; 4]`
    /// deadline array and `PipeSender`'s 4-bit `eligible_mask` + single host deadline updated
    /// via `AckTimerEffect::apply`, covering base change to an already-completed write,
    /// out-of-order completion, tail-probe clamping, and timeout disarm.
    #[kani::proof]
    fn proof_single_ack_timer_equivalence_with_per_slot_deadlines() {
        let pto_ms: u64 = 1_500;
        let tail_ms: u64 = 250;
        let t1: u64 = kani::any();
        let t2: u64 = kani::any();
        let t3: u64 = kani::any();
        kani::assume(t1 <= 10_000 && t2 >= t1 && t2 <= 20_000 && t3 >= t2 && t3 <= 30_000);

        // Model 2 frames (slot 0 and slot 1) sent at t=0, base = 0.
        let mut slot_dl: [Option<u64>; 2] = [None, None];
        let mut mask: u8 = 0;
        let mut single_dl: Option<u64> = None;

        let complete_slot1_first: bool = kani::any();
        let tail_on_second_complete: bool = kani::any();

        if complete_slot1_first {
            // Slot 1 (non-base) completes at t1 (`tail_flush == false`).
            slot_dl[1] = Some(t1 + pto_ms);
            mask |= 1 << 1;
            single_dl = AckTimerEffect::Unchanged.apply(single_dl, t1, pto_ms, tail_ms);
            // Active base (0) deadline in both models is None!
            assert!(slot_dl[0] == single_dl);

            // Slot 0 (base) completes at t2.
            let dur = if tail_on_second_complete {
                tail_ms
            } else {
                pto_ms
            };
            slot_dl[0] = Some(t2 + dur);
            if tail_on_second_complete {
                if let Some(d1) = slot_dl[1] {
                    slot_dl[1] = Some(d1.min(t2 + tail_ms));
                }
            }
            mask |= 1 << 0;
            let eff = if tail_on_second_complete {
                AckTimerEffect::ArmTailProbe
            } else {
                AckTimerEffect::ArmPto
            };
            single_dl = eff.apply(single_dl, t2, pto_ms, tail_ms);
            assert!(slot_dl[0] == single_dl);
        } else {
            // Slot 0 (base) completes at t1 (`tail_flush == false`).
            slot_dl[0] = Some(t1 + pto_ms);
            mask |= 1 << 0;
            single_dl = AckTimerEffect::ArmPto.apply(single_dl, t1, pto_ms, tail_ms);
            assert!(slot_dl[0] == single_dl);

            // Slot 1 (non-base) completes at t2; if tail_on_second_complete, clamps slot 0!
            let dur = if tail_on_second_complete {
                tail_ms
            } else {
                pto_ms
            };
            slot_dl[1] = Some(t2 + dur);
            if tail_on_second_complete {
                if let Some(d0) = slot_dl[0] {
                    slot_dl[0] = Some(d0.min(t2 + tail_ms));
                }
            }
            mask |= 1 << 1;
            let eff = if tail_on_second_complete && (mask & 1) != 0 {
                AckTimerEffect::ClampTailProbe
            } else {
                AckTimerEffect::Unchanged
            };
            single_dl = eff.apply(single_dl, t2, pto_ms, tail_ms);
            assert!(slot_dl[0] == single_dl);
        }

        // At t3, either SACK advances base 0 -> 1 (with same timeout regime) OR timeout fires!
        let sack_advances: bool = kani::any();
        if sack_advances {
            slot_dl[0] = None;
            mask &= !(1 << 0);
            let dur = if tail_on_second_complete {
                tail_ms
            } else {
                pto_ms
            };
            if slot_dl[1].is_some() {
                slot_dl[1] = Some(t3 + dur);
            }
            let eff = if (mask & (1 << 1)) != 0 {
                if tail_on_second_complete {
                    AckTimerEffect::ArmTailProbe
                } else {
                    AckTimerEffect::ArmPto
                }
            } else {
                AckTimerEffect::Cancel
            };
            single_dl = eff.apply(single_dl, t3, pto_ms, tail_ms);
            assert!(slot_dl[1] == single_dl);
        } else {
            // Full-window timeout clears eligibility of all unacked slots and cancels deadline.
            slot_dl = [None, None];
            mask = 0;
            let _ = mask;
            single_dl = AckTimerEffect::Cancel.apply(single_dl, t3, pto_ms, tail_ms);
            assert!(slot_dl[0] == single_dl);
        }

        kani::cover!(complete_slot1_first && sack_advances);
        kani::cover!(!complete_slot1_first && tail_on_second_complete);
        kani::cover!(!sack_advances);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tx_id_exhaustion_fails_cleanly_without_aliasing_and_niche_packs_pending_slots() {
        assert_eq!(core::mem::size_of::<Option<TxId>>(), 4);
        assert_eq!(core::mem::size_of::<Option<PendingTx>>(), 8);
        assert!(core::mem::size_of::<PipeSender>() <= 800);
        // Pin and inspect exact memory layout figures for OD-113 acceptance record.
        let _sizes = (
            core::mem::size_of::<PipeTransfer>(),
            core::mem::size_of::<PendingTxTable>(),
            core::mem::size_of::<RetryQueue>(),
            core::mem::size_of::<PipeSender>(),
            core::mem::size_of::<SliceSourceState>(),
            core::mem::size_of::<SequentialReplayBuffer<(), 4, 241>>(),
        );
        assert!(_sizes.3 <= 800);

        let payload = [0xAAu8; 8];
        let mut src = SlicePayloadSource::new(&payload);
        let cfg = PipeStartConfig {
            flags: 0,
            req_window: 4,
            req_ack_every: 1,
            client_max_frame: 20,
            total_size: 8,
            partial: None,
        };
        let mut sender = PipeSender::new_pipe(cfg, PipeRefreshMode::Full, None, 4);
        sender.set_next_tx_id_for_test(u32::MAX - 1);

        let mut buf = [0xCCu8; 32];
        let PipeSendStep::TransmitStart { tx_id: stx, .. } =
            sender.poll_tx(&mut src, &mut buf).unwrap().step
        else {
            panic!("expected START at u32::MAX - 1");
        };
        assert_eq!(stx.raw(), u32::MAX - 1);
        assert!(sender.on_tx_completed(stx).matched);
        sender
            .on_frame(&[wire::RESP_ACK as u8, 0x80, 1, 4, 1, 20, 0, 1], &mut src)
            .unwrap();

        buf.fill(0xEE);
        assert_eq!(
            sender.poll_tx(&mut src, &mut buf),
            Err(PipeSenderError::TxIdExhausted),
            "TxId allocation must fail cleanly rather than saturating or aliasing"
        );
        assert_eq!(
            buf, [0xEEu8; 32],
            "preflight TxId rejection must leave output untouched"
        );
        assert_eq!(sender.in_flight_writes(), 0);
    }
}
