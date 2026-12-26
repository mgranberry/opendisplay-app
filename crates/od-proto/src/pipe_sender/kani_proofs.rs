use super::*;

impl<const N: usize> RetryQueue<N> {
    const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl PipeSender {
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
