//! Clockless, allocation-free `no_std` pipelined Pipe sender (`OD-113`).
//!
//! Composes directly with [`PipeTransfer`] so there is a single authoritative owner for
//! phase, ACK window, pending local write counts, and retry budget. Socket waits, clocks,
//! and wakeup scheduling stay outside `od-proto`.

use crate::pipe::{
    PipeError, PipeEvent, PipeNegotiated, PipeRefreshMode, PipeStartConfig, PipeTransfer,
};
use crate::sack::{FrameIndex, RetransmitPlan, MAX_SACK_WINDOW};

/// Distinct monotonic transport write identity assigned by [`PipeSender`] for each
/// emitted frame (including retransmissions of the same logical [`FrameIndex`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxId(u64);

impl TxId {
    pub const fn raw(self) -> u64 {
        self.0
    }
}

/// Errors returned by [`PipeSender`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeSenderError {
    Pipe(PipeError),
    ReplayUnavailable(FrameIndex),
    ReplayFull,
    OutputTooSmall,
    TxIdExhausted,
    WriteTableFull,
    WrongPhase,
}

impl From<PipeError> for PipeSenderError {
    fn from(err: PipeError) -> Self {
        Self::Pipe(err)
    }
}

/// Pure clockless timer instruction returned to the host adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AckTimerEffect {
    /// Leave the host's current timer untouched.
    Unchanged,
    /// Arm the standard PTO timer (`ack_retry_timeout_ms`).
    ArmPto,
    /// Arm the shorter tail-flush probe timer (`tail_flush_timeout_ms`, e.g. 250 ms).
    ArmTailProbe,
    /// Cancel any currently armed ACK timer (window empty / completed / failed).
    Cancel,
}

/// Reason [`PipeSender::poll_tx`] did not emit a frame on this turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeWaitReason {
    AwaitingStartAck,
    WindowFull,
    WriteCreditsFull,
    AwaitingInput,
    AwaitingAcks,
    AwaitingLocalDrain,
    AwaitingRefresh,
}

/// Outcome of polling [`PipeSender`] for at most one frame transmission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeSendStep {
    /// A DATA frame (new or retry) was written into `out[..len]`.
    TransmitData {
        tx_id: TxId,
        frame: FrameIndex,
        len: usize,
        is_retry: bool,
        timer: AckTimerEffect,
    },
    /// An explicit `CMD_PIPE_WRITE_END` frame was written into `out[..len]`.
    TransmitEnd { tx_id: TxId, len: usize },
    /// No frame can be sent right now.
    Wait(PipeWaitReason),
    /// Transfer finished cleanly (all ACKs received and all local writes drained).
    Complete { etag: Option<u32> },
}

/// Outcome of reporting a local transport write completion to [`PipeSender`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxCompletionResult {
    /// `true` if `tx_id` matched a live pending write and was retired now.
    pub matched: bool,
    /// Timer effect after retiring this write.
    pub timer: AckTimerEffect,
    /// `Some(etag)` if a deferred `PipeEvent::Complete` just drained with the final local write.
    pub completed: Option<Option<u32>>,
}

/// Caller-owned replay buffer for encoded Pipe DATA payloads.
///
/// The caller must retain payloads for every frame index at or above `window_base`
/// (including selectively acknowledged frames needed for GBN rewind recovery) until
/// [`Self::release_below`] permits reclaiming them.
pub trait ReplayStore {
    /// Preflight check: returns `false` if the replay store cannot accept a new frame
    /// of `payload_len` bytes. Checked before mutating `PipeTransfer` window state.
    fn can_store(&self, _payload_len: usize) -> bool {
        true
    }

    /// Record the encoded payload bytes for newly assigned `idx`.
    /// On error, the sender leaves its state unchanged.
    fn store(&mut self, idx: FrameIndex, payload: &[u8]) -> Result<(), PipeSenderError>;

    /// Return the exact previously stored payload bytes for `idx`.
    fn payload(&self, idx: FrameIndex) -> Option<&[u8]>;

    /// Hint that frames strictly below `new_window_base` are no longer needed for retry.
    fn release_below(&mut self, _new_window_base: FrameIndex) {}
}

/// Bounded, ordered, allocation-free retry queue (FIFO without duplicates).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RetryQueue<const N: usize = MAX_SACK_WINDOW> {
    entries: [Option<FrameIndex>; N],
    len: usize,
}

impl<const N: usize> RetryQueue<N> {
    const fn new() -> Self {
        Self {
            entries: [None; N],
            len: 0,
        }
    }

    fn contains(&self, idx: FrameIndex) -> bool {
        let mut i = 0;
        while i < self.len {
            if self.entries[i] == Some(idx) {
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
        if self.contains(idx) || self.len >= N {
            return;
        }
        self.entries[self.len] = Some(idx);
        self.len += 1;
    }

    fn peek(&self) -> Option<FrameIndex> {
        if self.len == 0 {
            None
        } else {
            self.entries[0]
        }
    }

    fn pop_front(&mut self) -> Option<FrameIndex> {
        if self.len == 0 {
            return None;
        }
        let first = self.entries[0];
        let mut i = 1;
        while i < self.len {
            self.entries[i - 1] = self.entries[i];
            i += 1;
        }
        self.entries[self.len - 1] = None;
        self.len -= 1;
        first
    }

    fn prune_below(&mut self, base: FrameIndex) {
        let mut write = 0;
        let mut read = 0;
        while read < self.len {
            if let Some(entry) = self.entries[read] {
                if entry >= base {
                    self.entries[write] = Some(entry);
                    write += 1;
                }
            }
            read += 1;
        }
        let mut clear = write;
        while clear < self.len {
            self.entries[clear] = None;
            clear += 1;
        }
        self.len = write;
    }

    fn push_plan(&mut self, plan: RetransmitPlan, min_live: Option<FrameIndex>) {
        for idx in plan.iter() {
            self.push_unique(idx, min_live);
        }
    }

    fn clear(&mut self) {
        let mut i = 0;
        while i < self.len {
            self.entries[i] = None;
            i += 1;
        }
        self.len = 0;
    }

    const fn len(&self) -> usize {
        self.len
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingTx {
    tx_id: TxId,
    frame: FrameIndex,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingTxTable {
    slots: [Option<PendingTx>; MAX_SACK_WINDOW],
    count: usize,
}

impl PendingTxTable {
    const fn new() -> Self {
        Self {
            slots: [None; MAX_SACK_WINDOW],
            count: 0,
        }
    }

    fn has_free_slot(&self) -> bool {
        self.count < MAX_SACK_WINDOW
    }

    fn insert(&mut self, tx_id: TxId, frame: FrameIndex) -> Result<(), PipeSenderError> {
        let mut i = 0;
        while i < MAX_SACK_WINDOW {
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
        let mut i = 0;
        while i < MAX_SACK_WINDOW {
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

    const fn count(&self) -> usize {
        self.count
    }
}

/// Clockless pipelined Pipe sender composing directly with [`PipeTransfer`].
pub struct PipeSender {
    transfer: PipeTransfer,
    retries_queue: RetryQueue,
    pending_tx: PendingTxTable,
    next_tx_id: u64,
    max_in_flight_writes: u8,
    input_finished: bool,
    end_sent: bool,
    pending_end_tx: Option<TxId>,
    deferred_complete: Option<Option<u32>>,
    tail_probed_base: Option<u32>,
    retries_charged: u32,
}

impl PipeSender {
    /// Creates a new single-transfer sender. `max_in_flight_writes` is clamped to
    /// `1..=MAX_SACK_WINDOW`.
    pub const fn new(max_in_flight_writes: u8) -> Self {
        let clamped = if max_in_flight_writes == 0 {
            1
        } else if max_in_flight_writes as usize > MAX_SACK_WINDOW {
            MAX_SACK_WINDOW as u8
        } else {
            max_in_flight_writes
        };
        Self {
            transfer: PipeTransfer::new(),
            retries_queue: RetryQueue::new(),
            pending_tx: PendingTxTable::new(),
            next_tx_id: 1,
            max_in_flight_writes: clamped,
            input_finished: false,
            end_sent: false,
            pending_end_tx: None,
            deferred_complete: None,
            tail_probed_base: None,
            retries_charged: 0,
        }
    }

    /// Encode `CMD_PIPE_WRITE_START` into `out` and initialize transfer state.
    pub fn start(
        &mut self,
        config: PipeStartConfig,
        out: &mut [u8],
    ) -> Result<usize, PipeSenderError> {
        Ok(self.transfer.start(config, out)?)
    }

    pub const fn negotiated(&self) -> Option<PipeNegotiated> {
        self.transfer.negotiated()
    }

    pub const fn transfer(&self) -> &PipeTransfer {
        &self.transfer
    }

    pub const fn retries_charged(&self) -> u32 {
        self.retries_charged
    }

    pub const fn pending_retries(&self) -> usize {
        self.retries_queue.len()
    }

    pub const fn in_flight_writes(&self) -> usize {
        self.pending_tx.count()
    }

    pub const fn input_finished(&self) -> bool {
        self.input_finished
    }

    /// Signal that no more new payload chunks will be supplied.
    pub fn finish_input(&mut self) {
        self.input_finished = true;
    }

    /// Apply an incoming device notification frame and return the resulting event plus
    /// any clockless ACK timer update.
    pub fn on_frame<R: ReplayStore>(
        &mut self,
        frame: &[u8],
        replay: &mut R,
    ) -> Result<(PipeEvent, AckTimerEffect), PipeSenderError> {
        let prev_base = self.transfer.window_base();
        let ev = match self.transfer.handle_frame(frame) {
            Ok(ev) => ev,
            Err(err) => {
                if matches!(
                    err,
                    PipeError::Sack(crate::sack::SackError::RetryBudgetExceeded)
                ) {
                    self.retries_queue.clear();
                }
                return Err(err.into());
            }
        };
        let new_base = self.transfer.window_base();

        if let Some(base) = new_base {
            if prev_base != Some(base) {
                self.tail_probed_base = None;
                self.retries_queue.prune_below(base);
                replay.release_below(base);
            }
        }

        let timer = match ev {
            PipeEvent::Negotiated(_) => AckTimerEffect::Cancel,
            PipeEvent::Acked(update) => {
                let has_retransmits = !update.retransmit.is_empty();
                let made_progress = update.newly_acked > 0 || update.base_advanced > 0;
                if has_retransmits {
                    self.retries_queue.push_plan(update.retransmit, new_base);
                }
                self.compute_timer_after_ack(made_progress || has_retransmits)
            }
            PipeEvent::EndAcked => {
                self.retries_queue.clear();
                AckTimerEffect::Cancel
            }
            PipeEvent::Complete { new_etag } => {
                self.retries_queue.clear();
                if self.transfer.data_writes_in_flight() > 0 {
                    self.deferred_complete = Some(new_etag);
                }
                AckTimerEffect::Cancel
            }
        };

        Ok((ev, timer))
    }

    /// Handle a local transport write completion matched by its unique [`TxId`].
    pub fn on_tx_completed(&mut self, tx_id: TxId) -> TxCompletionResult {
        if self.pending_end_tx == Some(tx_id) {
            self.pending_end_tx = None;
            return TxCompletionResult {
                matched: true,
                timer: AckTimerEffect::Cancel,
                completed: None,
            };
        }
        let Some(frame) = self.pending_tx.remove(tx_id) else {
            return TxCompletionResult {
                matched: false,
                timer: AckTimerEffect::Unchanged,
                completed: None,
            };
        };

        let base_became_eligible = self.transfer.mark_data_write_completed(frame);

        let completed = if self.transfer.data_writes_in_flight() == 0 {
            self.deferred_complete.take()
        } else {
            None
        };

        let timer = if completed.is_some() || self.transfer.all_acked() {
            AckTimerEffect::Cancel
        } else if base_became_eligible && self.transfer.window_base() == Some(frame) {
            self.timer_for_live_window()
        } else {
            AckTimerEffect::Unchanged
        };

        TxCompletionResult {
            matched: true,
            timer,
            completed,
        }
    }

    /// Handle an ACK or tail-flush timeout event.
    ///
    /// Timeout-driven retransmission is suppressed when `window_base` still has a
    /// pending local write in flight, preventing premature retries on slow links.
    pub fn on_ack_timeout(&mut self, tail_probe: bool) -> Result<AckTimerEffect, PipeSenderError> {
        if self.transfer.all_acked() {
            return Ok(AckTimerEffect::Cancel);
        }
        if !self.transfer.is_base_retry_eligible() {
            return Ok(AckTimerEffect::Unchanged);
        }

        let base = self.transfer.window_base();
        let base_logical = base.map(FrameIndex::logical);
        let plan_res = if tail_probe
            && !self.transfer.accepts_automatic_end()
            && self.transfer.tail_probe_needed(self.input_finished)
            && self.tail_probed_base != base_logical
        {
            self.tail_probed_base = base_logical;
            self.transfer.timeout_retransmit()
        } else {
            self.transfer.timeout_retransmit_window()
        };
        let plan = match plan_res {
            Ok(plan) => plan,
            Err(err) => {
                if matches!(
                    err,
                    PipeError::Sack(crate::sack::SackError::RetryBudgetExceeded)
                ) {
                    self.retries_queue.clear();
                }
                return Err(err.into());
            }
        };

        self.retries_charged = self.retries_charged.saturating_add(1);
        self.retries_queue.push_plan(plan, base);
        Ok(AckTimerEffect::Unchanged)
    }

    /// Poll for at most one frame transmission into caller-owned `out`.
    ///
    /// Priority order:
    /// 1. Deferred completion once all local writes drained.
    /// 2. Queued retries (preserving insertion order, never double-charging).
    /// 3. New data payload (when `new_payload` is `Some(bytes)` and window permits).
    /// 4. Explicit `CMD_PIPE_WRITE_END` (when `input_finished`, all acked, local writes drained,
    ///    and automatic uncompressed end does not apply).
    pub fn poll_tx<R: ReplayStore>(
        &mut self,
        new_payload: Option<&[u8]>,
        replay: &mut R,
        refresh: PipeRefreshMode,
        etag: Option<u32>,
        out: &mut [u8],
    ) -> Result<PipeSendStep, PipeSenderError> {
        if let Some(done_etag) = self.deferred_complete {
            if self.transfer.data_writes_in_flight() == 0 {
                self.deferred_complete = None;
                return Ok(PipeSendStep::Complete { etag: done_etag });
            }
            return Ok(PipeSendStep::Wait(PipeWaitReason::AwaitingLocalDrain));
        }

        if self.transfer.negotiated().is_none() {
            return Ok(PipeSendStep::Wait(PipeWaitReason::AwaitingStartAck));
        }

        // 1. Queued retry takes priority over new data.
        if let Some(idx) = self.retries_queue.peek() {
            if !self.can_reserve_write() {
                return Ok(PipeSendStep::Wait(PipeWaitReason::WriteCreditsFull));
            }
            let payload = replay
                .payload(idx)
                .ok_or(PipeSenderError::ReplayUnavailable(idx))?;
            let tx_id = self.peek_next_tx_id()?;
            let len = self.transfer.retransmit_frame(idx, payload, out)?;
            self.retries_queue.pop_front();
            self.commit_data_tx(tx_id, idx)?;
            return Ok(PipeSendStep::TransmitData {
                tx_id,
                frame: idx,
                len,
                is_retry: true,
                timer: AckTimerEffect::Unchanged,
            });
        }

        // 2. New data frame when input remains and window has room.
        if !self.input_finished {
            let Some(payload) = new_payload else {
                return Ok(PipeSendStep::Wait(PipeWaitReason::AwaitingInput));
            };
            if !self.transfer.can_send_new() {
                return Ok(PipeSendStep::Wait(PipeWaitReason::WindowFull));
            }
            if !self.can_reserve_write() {
                return Ok(PipeSendStep::Wait(PipeWaitReason::WriteCreditsFull));
            }
            if !replay.can_store(payload.len()) {
                return Err(PipeSenderError::ReplayFull);
            }
            let tx_id = self.peek_next_tx_id()?;
            let (idx, len) = self.transfer.next_data_frame(payload, out)?;
            // Store payload for future retries.
            replay.store(idx, payload)?;
            self.commit_data_tx(tx_id, idx)?;
            return Ok(PipeSendStep::TransmitData {
                tx_id,
                frame: idx,
                len,
                is_retry: false,
                timer: AckTimerEffect::Unchanged,
            });
        }

        // 3. Input is finished: wait for ACKs and local write drain before END / Complete.
        if !self.transfer.all_acked() {
            return Ok(PipeSendStep::Wait(PipeWaitReason::AwaitingAcks));
        }
        if self.transfer.data_writes_in_flight() > 0 {
            return Ok(PipeSendStep::Wait(PipeWaitReason::AwaitingLocalDrain));
        }
        if self.transfer.accepts_automatic_end() || self.end_sent {
            return Ok(PipeSendStep::Wait(PipeWaitReason::AwaitingRefresh));
        }

        if !self.can_reserve_write() {
            return Ok(PipeSendStep::Wait(PipeWaitReason::WriteCreditsFull));
        }
        let tx_id = self.peek_next_tx_id()?;
        let len = self.transfer.encode_end(refresh, etag, out)?;
        self.next_tx_id = tx_id
            .0
            .checked_add(1)
            .ok_or(PipeSenderError::TxIdExhausted)?;
        self.end_sent = true;
        self.pending_end_tx = Some(tx_id);
        Ok(PipeSendStep::TransmitEnd { tx_id, len })
    }

    fn can_reserve_write(&self) -> bool {
        self.transfer.data_writes_in_flight() < usize::from(self.max_in_flight_writes)
            && self.pending_tx.has_free_slot()
    }

    fn peek_next_tx_id(&self) -> Result<TxId, PipeSenderError> {
        if self.next_tx_id == u64::MAX {
            return Err(PipeSenderError::TxIdExhausted);
        }
        Ok(TxId(self.next_tx_id))
    }

    fn commit_data_tx(&mut self, tx_id: TxId, frame: FrameIndex) -> Result<(), PipeSenderError> {
        self.pending_tx.insert(tx_id, frame)?;
        self.next_tx_id = tx_id
            .0
            .checked_add(1)
            .ok_or(PipeSenderError::TxIdExhausted)?;
        self.transfer.mark_data_write_submitted(frame);
        Ok(())
    }

    fn compute_timer_after_ack(&self, made_progress_or_retransmit: bool) -> AckTimerEffect {
        if self.transfer.all_acked() {
            return AckTimerEffect::Cancel;
        }
        if made_progress_or_retransmit && self.transfer.is_base_retry_eligible() {
            return self.timer_for_live_window();
        }
        AckTimerEffect::Unchanged
    }

    fn timer_for_live_window(&self) -> AckTimerEffect {
        if self.transfer.tail_probe_needed(self.input_finished) {
            AckTimerEffect::ArmTailProbe
        } else {
            AckTimerEffect::ArmPto
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn frame_index(val: u32) -> FrameIndex {
        FrameIndex::from_logical_for_kani(val)
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_retry_queue_unique_ordered_and_prunes_retired() {
        let base_val: u32 = kani::any();
        kani::assume(base_val <= 1024);
        let a: u32 = kani::any();
        let b: u32 = kani::any();
        kani::assume(a <= 1024 && b <= 1024);

        let base = frame_index(base_val);
        let fa = frame_index(a);
        let fb = frame_index(b);

        let mut q: RetryQueue<4> = RetryQueue::new();
        q.push_unique(fa, Some(base));
        q.push_unique(fa, Some(base)); // duplicate must not double-enqueue
        q.push_unique(fb, Some(base));

        let mut expected_len = 0usize;
        if fa >= base {
            expected_len += 1;
        }
        if fb >= base && fb != fa {
            expected_len += 1;
        }
        assert!(q.len() == expected_len);

        if fa >= base {
            assert!(q.peek() == Some(fa));
        } else if fb >= base {
            assert!(q.peek() == Some(fb));
        } else {
            assert!(q.peek().is_none());
        }

        let prune_val: u32 = kani::any();
        kani::assume(prune_val >= base_val && prune_val <= 1024);
        let prune_base = frame_index(prune_val);
        q.prune_below(prune_base);
        let mut i = 0;
        while i < q.len() {
            assert!(matches!(q.entries[i], Some(e) if e >= prune_base));
            i += 1;
        }
        kani::cover!(fa >= base && fb >= base && fa != fb);
        kani::cover!(fa < prune_base && fb >= prune_base);
    }

    #[kani::proof]
    fn proof_pending_tx_table_unique_match_and_no_double_retire() {
        let id1: u64 = kani::any();
        let id2: u64 = kani::any();
        kani::assume(id1 != id2 && id1 >= 1 && id2 >= 1);
        let f1 = frame_index(kani::any::<u16>() as u32);
        let f2 = frame_index(kani::any::<u16>() as u32);

        let mut tbl = PendingTxTable::new();
        assert!(tbl.insert(TxId(id1), f1).is_ok());
        assert!(tbl.insert(TxId(id2), f2).is_ok());
        assert!(tbl.count() == 2);

        assert!(tbl.remove(TxId(id1)) == Some(f1));
        assert!(tbl.remove(TxId(id1)).is_none());
        assert!(tbl.count() == 1);

        assert!(tbl.remove(TxId(id2)) == Some(f2));
        assert!(tbl.count() == 0);
        kani::cover!(f1 == f2);
        kani::cover!(f1 != f2);
    }
}
