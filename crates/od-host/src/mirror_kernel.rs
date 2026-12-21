//! Pure, dependency-free `Copy` scalar transition kernels for mirror deadline
//! scheduling, claim authorization, demand-inbox watermark idempotence, and
//! target-lease mutual exclusion (`OD-145`, `OD-146`, `OD-149`).
//!
//! Shared as a single source of truth between `od-bridge`'s `MirrorState` /
//! `TargetLeaseRegistry` and the Kani formal verification harnesses below (since
//! `od-bridge` links `flutter_rust_bridge` / `backtrace`, which does not build
//! under Kani 0.68).

/// Minimum allowed rule interval in seconds.
pub const MIN_INTERVAL_SECONDS_FLOOR: i64 = 10;
/// Maximum allowed rule interval in seconds (24 hours).
pub const MAX_INTERVAL_SECONDS_CEIL: i64 = 86_400;
/// Minimum allowed heartbeat interval in seconds.
pub const MIN_HEARTBEAT_SECONDS_FLOOR: i64 = 30;

/// Failure backoff duration in milliseconds (`0 -> 0`, `1 -> 2m`, `2 -> 5m`, `3+ -> 15m`).
pub fn backoff_duration_ms(failure_count: u32) -> i64 {
    match failure_count {
        0 => 0,
        1 => 120_000,
        2 => 300_000,
        _ => 900_000,
    }
}

/// Normalized minimum cooldown interval in milliseconds.
pub fn normalized_min_ms_for(min_interval_seconds: i64) -> i64 {
    let secs =
        min_interval_seconds.clamp(MIN_INTERVAL_SECONDS_FLOOR, MAX_INTERVAL_SECONDS_CEIL) as u32;
    i64::from(secs * 1_000)
}

/// Effective heartbeat interval in ms, guaranteed `>= normalized_min_ms_for(min_interval_seconds)`.
pub fn effective_heartbeat_ms_for(
    min_interval_seconds: i64,
    max_interval_seconds: Option<i64>,
) -> Option<i64> {
    let max_sec = max_interval_seconds?;
    if max_sec < MIN_HEARTBEAT_SECONDS_FLOOR {
        return None;
    }
    let clamped = max_sec.clamp(MIN_HEARTBEAT_SECONDS_FLOOR, MAX_INTERVAL_SECONDS_CEIL) as u32;
    let max_ms = i64::from(clamped * 1_000);
    Some(max_ms.max(normalized_min_ms_for(min_interval_seconds)))
}

/// Cooldown-ready timestamp in ms for a single target (`0` if never sent).
pub fn cooldown_ready_at_ms_for(min_interval_seconds: i64, last_sent_ms: Option<i64>) -> i64 {
    match last_sent_ms {
        Some(last) if last >= 0 => last.saturating_add(normalized_min_ms_for(min_interval_seconds)),
        _ => 0,
    }
}

/// Backoff-ready timestamp in ms for a single target (`0` if no active backoff).
pub fn backoff_ready_at_ms_for(failure_count: u32, last_failed_ms: Option<i64>) -> i64 {
    let Some(last_fail) = last_failed_ms else {
        return 0;
    };
    if failure_count == 0 || last_fail < 0 {
        return 0;
    }
    last_fail.saturating_add(backoff_duration_ms(failure_count))
}

/// Earliest admission timestamp in ms: `max(cooldown, backoff, retry_after)`.
pub fn admission_eligible_at_ms_for(
    min_interval_seconds: i64,
    last_sent_ms: Option<i64>,
    failure_count: u32,
    last_failed_ms: Option<i64>,
    retry_after_ms: i64,
) -> i64 {
    let cool = cooldown_ready_at_ms_for(min_interval_seconds, last_sent_ms);
    let backoff = backoff_ready_at_ms_for(failure_count, last_failed_ms);
    cool.max(backoff).max(retry_after_ms)
}

/// Next heartbeat deadline anchored at `max(last_sent, last_heartbeat_resolved)`.
pub fn next_heartbeat_at_ms_for(
    min_interval_seconds: i64,
    max_interval_seconds: Option<i64>,
    last_sent_ms: Option<i64>,
    last_heartbeat_resolved_ms: Option<i64>,
) -> Option<i64> {
    let hb_ms = effective_heartbeat_ms_for(min_interval_seconds, max_interval_seconds)?;
    let last_sent = last_sent_ms.filter(|&t| t >= 0)?;
    let last_resolved = last_heartbeat_resolved_ms.unwrap_or(i64::MIN);
    let anchor = last_sent.max(last_resolved);
    Some(anchor.saturating_add(hb_ms))
}

/// Whether a target's periodic heartbeat is currently due at `now_ms`.
pub fn is_heartbeat_due_for(
    min_interval_seconds: i64,
    max_interval_seconds: Option<i64>,
    last_sent_ms: Option<i64>,
    last_heartbeat_resolved_ms: Option<i64>,
    now_ms: i64,
) -> bool {
    next_heartbeat_at_ms_for(
        min_interval_seconds,
        max_interval_seconds,
        last_sent_ms,
        last_heartbeat_resolved_ms,
    )
    .is_some_and(|hb_at| now_ms >= hb_at)
}

/// Updated `heartbeat_resolved_at_ms` anchor when resolving a claim as unchanged/missing:
/// advances to `Some(now_ms)` iff a heartbeat was already due, preserving any future
/// non-overdue heartbeat untouched.
pub fn resolved_heartbeat_anchor_on_unchanged(
    min_interval_seconds: i64,
    max_interval_seconds: Option<i64>,
    last_sent_ms: Option<i64>,
    last_heartbeat_resolved_ms: Option<i64>,
    now_ms: i64,
) -> Option<i64> {
    if is_heartbeat_due_for(
        min_interval_seconds,
        max_interval_seconds,
        last_sent_ms,
        last_heartbeat_resolved_ms,
        now_ms,
    ) {
        Some(now_ms)
    } else {
        last_heartbeat_resolved_ms
    }
}

/// Earliest timestamp of outstanding work for a single target (pending demand,
/// retry floor, backoff retry, or scheduled/due heartbeat), or `None` if idle.
#[allow(clippy::too_many_arguments)]
pub fn outstanding_deadline_at_ms_for(
    min_interval_seconds: i64,
    max_interval_seconds: Option<i64>,
    last_sent_ms: Option<i64>,
    last_heartbeat_resolved_ms: Option<i64>,
    failure_count: u32,
    last_failed_ms: Option<i64>,
    retry_after_ms: i64,
    is_pending: bool,
    now_ms: i64,
) -> Option<i64> {
    let backoff_at = backoff_ready_at_ms_for(failure_count, last_failed_ms);
    let floor_at = backoff_at.max(retry_after_ms);

    let mut soonest: Option<i64> = None;
    let mut consider = |ts: i64| {
        soonest = Some(match soonest {
            Some(prev) => prev.min(ts),
            None => ts,
        });
    };

    if is_pending {
        consider(cooldown_ready_at_ms_for(min_interval_seconds, last_sent_ms).max(floor_at));
    } else if floor_at > now_ms {
        consider(floor_at);
    } else if retry_after_ms > 0 && retry_after_ms <= now_ms {
        consider(retry_after_ms);
    }

    if let Some(hb_at) = next_heartbeat_at_ms_for(
        min_interval_seconds,
        max_interval_seconds,
        last_sent_ms,
        last_heartbeat_resolved_ms,
    ) {
        consider(hb_at.max(floor_at));
    }

    soonest
}

/// Specific generation mismatch detected when validating an active delivery claim.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClaimFenceMismatch {
    RuleRevision,
    PolicyGeneration,
    BoardGeneration,
    CheckpointVersion,
}

/// Scalar transition kernel for `claim_attempt` / `validate_claim` generation fencing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClaimFenceTuple {
    pub policy_gen: u64,
    pub rule_rev: u64,
    pub board_gen: u64,
    pub checkpoint_ver: u64,
    pub is_layout: bool,
}

impl ClaimFenceTuple {
    /// Checks all claim fencing generations against `live` in canonical order.
    pub fn check_live(self, live: Self) -> Result<(), ClaimFenceMismatch> {
        if self.rule_rev != live.rule_rev {
            return Err(ClaimFenceMismatch::RuleRevision);
        }
        if self.policy_gen != live.policy_gen {
            return Err(ClaimFenceMismatch::PolicyGeneration);
        }
        if self.is_layout && self.board_gen != live.board_gen {
            return Err(ClaimFenceMismatch::BoardGeneration);
        }
        if self.checkpoint_ver != live.checkpoint_ver {
            return Err(ClaimFenceMismatch::CheckpointVersion);
        }
        Ok(())
    }

    pub fn matches_live(self, live: Self) -> bool {
        self.check_live(live).is_ok()
    }
}

/// Scalar decision for whether completing a claim with `claim_source_seq` clears
/// `pending_targets` given the rule's current `current_source_seq`.
pub fn should_clear_pending_on_complete_seq(
    claim_source_seq: u64,
    current_source_seq: u64,
) -> bool {
    current_source_seq == claim_source_seq
}

/// Convenience helper for mixed-layout rules with two source packages.
pub fn should_clear_pending_on_complete(
    claim_source_seq: u64,
    pkg_a_seq: u64,
    pkg_b_seq: u64,
) -> bool {
    should_clear_pending_on_complete_seq(claim_source_seq, pkg_a_seq.max(pkg_b_seq))
}

/// Computes the repaired `next_event_seq` strictly above `max(max_pkg_seq, max_claim_seq)`.
///
/// Returns `None` iff `max(max_pkg_seq, max_claim_seq) == u64::MAX` (counter exhaustion).
/// Otherwise returns `Some((repaired_next_event_seq, changed))`.
pub fn compute_repaired_next_event_seq(
    current_next_event_seq: u64,
    max_pkg_seq: u64,
    max_claim_seq: u64,
) -> Option<(u64, bool)> {
    let max_seen = max_pkg_seq.max(max_claim_seq);
    let required_next = max_seen.checked_add(1)?;
    if current_next_event_seq < required_next {
        Some((required_next, true))
    } else {
        Some((current_next_event_seq, false))
    }
}

/// Whether a demand-inbox package entry should be accepted given the last imported
/// watermark for that package (`OD-146`).
pub fn inbox_entry_should_accept(prev_imported_ev: u64, incoming_ev: u64) -> bool {
    incoming_ev > 0 && incoming_ev > prev_imported_ev
}

/// Whether a demand-inbox rescan marker should be accepted given the last imported
/// rescan watermark (`OD-146`).
pub fn inbox_rescan_should_accept(
    rescan_required: bool,
    prev_imported_rescan_ev: u64,
    incoming_rescan_ev: u64,
) -> bool {
    rescan_required && incoming_rescan_ev > prev_imported_rescan_ev
}

/// Scalar state for single-package + rescan demand inbox watermark tracking (`OD-146`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InboxWatermarkState {
    pub epoch_id: u8,
    pub has_epoch: bool,
    pub imported_pkg_ev: u64,
    pub imported_rescan_ev: u64,
    pub next_event_seq: u64,
    pub pkg_seq: u64,
    pub state_gen: u64,
}

impl InboxWatermarkState {
    pub fn apply_batch(
        mut self,
        incoming_epoch: u8,
        entry_ev: u64,
        rescan_required: bool,
        rescan_ev: u64,
    ) -> (Self, u64) {
        let mut accepted = 0u64;
        let epoch_changed = !self.has_epoch || self.epoch_id != incoming_epoch;
        if epoch_changed {
            self.has_epoch = true;
            self.epoch_id = incoming_epoch;
            self.imported_pkg_ev = 0;
            self.imported_rescan_ev = 0;
        }
        if inbox_entry_should_accept(self.imported_pkg_ev, entry_ev) {
            self.imported_pkg_ev = entry_ev;
            let next_seq = self.next_event_seq.max(1);
            self.next_event_seq = next_seq.saturating_add(1);
            self.pkg_seq = next_seq;
            self.state_gen = self.state_gen.saturating_add(1);
            accepted = accepted.saturating_add(1);
        }
        if inbox_rescan_should_accept(rescan_required, self.imported_rescan_ev, rescan_ev) {
            self.imported_rescan_ev = rescan_ev;
            let next_seq = self.next_event_seq.max(1);
            self.next_event_seq = next_seq.saturating_add(1);
            self.pkg_seq = next_seq;
            self.state_gen = self.state_gen.saturating_add(1);
            accepted = accepted.saturating_add(1);
        } else if epoch_changed && accepted == 0 {
            self.state_gen = self.state_gen.saturating_add(1);
        }
        (self, accepted)
    }
}

/// Scalar single-slot target lease state embedded directly by `TargetLeaseRegistry` (`OD-149`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TargetLeaseSlot {
    pub owner_id: u64,
    pub attempt_id: u64,
    pub job_id: u64,
    pub connection_generation: u64,
    pub retiring: bool,
}

/// Decision returned by `lease_check_or_acquire_route`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RouteLeaseDecision {
    /// Already leased by this non-zero `job_id` (and not retiring); re-entrant
    /// access allowed without mutating the slot or burning a generation.
    AlreadyHeldBySameJob,
    /// Vacant slot acquired with a new scoped lease (`owner_id = 0`, `attempt_id = job_id`).
    AcquiredScoped(u64),
    /// Held by another job, retiring, or called with `job_id == 0`; rejected.
    Busy,
}

pub fn lease_try_acquire<F: FnOnce() -> u64>(
    slot: &mut Option<TargetLeaseSlot>,
    next_gen: F,
    owner_id: u64,
    attempt_id: u64,
    job_id: u64,
) -> Option<u64> {
    if slot.is_some() {
        return None;
    }
    let connection_generation = next_gen();
    *slot = Some(TargetLeaseSlot {
        owner_id,
        attempt_id,
        job_id,
        connection_generation,
        retiring: false,
    });
    Some(connection_generation)
}

pub fn lease_mark_retiring(
    slot: &mut Option<TargetLeaseSlot>,
    owner_id: u64,
    attempt_id: u64,
    connection_generation: u64,
) -> bool {
    if let Some(entry) = slot.as_mut() {
        if entry.owner_id == owner_id
            && entry.attempt_id == attempt_id
            && entry.connection_generation == connection_generation
        {
            entry.retiring = true;
            return true;
        }
    }
    false
}

pub fn lease_release(
    slot: &mut Option<TargetLeaseSlot>,
    owner_id: u64,
    attempt_id: u64,
    connection_generation: u64,
) -> bool {
    let matches = matches!(
        *slot,
        Some(e)
            if e.owner_id == owner_id
                && e.attempt_id == attempt_id
                && e.connection_generation == connection_generation
    );
    if matches {
        *slot = None;
        true
    } else {
        false
    }
}

/// Retires the slot iff held by `owner_id`, returning its `job_id`.
pub fn lease_retire_owner(slot: &mut Option<TargetLeaseSlot>, owner_id: u64) -> Option<u64> {
    if let Some(e) = *slot {
        if e.owner_id == owner_id {
            *slot = None;
            return Some(e.job_id);
        }
    }
    None
}

/// Re-entrant check or scoped acquire used by direct Rust route entrypoints (`OD-149`).
pub fn lease_check_or_acquire_route<F: FnOnce() -> u64>(
    slot: &mut Option<TargetLeaseSlot>,
    next_gen: F,
    job_id: u64,
) -> RouteLeaseDecision {
    if let Some(existing) = *slot {
        if !existing.retiring && existing.job_id == job_id && job_id != 0 {
            return RouteLeaseDecision::AlreadyHeldBySameJob;
        }
        return RouteLeaseDecision::Busy;
    }
    let connection_generation = next_gen();
    *slot = Some(TargetLeaseSlot {
        owner_id: 0,
        attempt_id: job_id,
        job_id,
        connection_generation,
        retiring: false,
    });
    RouteLeaseDecision::AcquiredScoped(connection_generation)
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn proof_mirror_deadline_and_heartbeat_invariants() {
        let min_s: i64 = kani::any();
        let max_s: Option<i64> = kani::any();
        let last_sent_ms: Option<i64> = kani::any();
        let last_fail_ms: Option<i64> = kani::any();
        let fail_count: u32 = kani::any();
        let retry_after_ms: i64 = kani::any();
        let hb_resolved_ms: Option<i64> = kani::any();

        let min_ms = normalized_min_ms_for(min_s);
        assert!(min_ms >= MIN_INTERVAL_SECONDS_FLOOR * 1_000);
        assert!(min_ms <= MAX_INTERVAL_SECONDS_CEIL * 1_000);

        let hb_opt = effective_heartbeat_ms_for(min_s, max_s);
        kani::cover!(hb_opt.is_some());
        kani::cover!(hb_opt.is_none());
        if let Some(hb_ms) = hb_opt {
            assert!(hb_ms >= min_ms);
            assert!(hb_ms >= MIN_HEARTBEAT_SECONDS_FLOOR * 1_000);
            assert!(hb_ms <= MAX_INTERVAL_SECONDS_CEIL * 1_000);
        }

        let cool = cooldown_ready_at_ms_for(min_s, last_sent_ms);
        let backoff = backoff_ready_at_ms_for(fail_count, last_fail_ms);
        let elig = admission_eligible_at_ms_for(
            min_s,
            last_sent_ms,
            fail_count,
            last_fail_ms,
            retry_after_ms,
        );
        assert!(elig >= cool);
        assert!(elig >= backoff);
        assert!(elig >= retry_after_ms);

        // Next heartbeat is never earlier than cooldown, and a newer resolved anchor wins.
        if let (Some(ls), Some(hb_at)) = (
            last_sent_ms.filter(|&t| t >= 0),
            next_heartbeat_at_ms_for(min_s, max_s, last_sent_ms, hb_resolved_ms),
        ) {
            assert!(hb_at >= cool);
            if let Some(lr) = hb_resolved_ms {
                if lr > ls {
                    let hb_ms = effective_heartbeat_ms_for(min_s, max_s).unwrap();
                    assert!(hb_at == lr.saturating_add(hb_ms));
                    kani::cover!(true);
                }
            }
        }
    }

    #[kani::proof]
    fn proof_outstanding_deadline_and_unchanged_resolution() {
        let min_s: i64 = kani::any();
        let max_s: Option<i64> = kani::any();
        let last_sent_ms: Option<i64> = kani::any();
        let hb_resolved_ms: Option<i64> = kani::any();
        let now_ms: i64 = kani::any();
        // Exclude timestamps within one max-interval of i64::MAX where saturating_add
        // would cap at i64::MAX == now_ms.
        kani::assume(now_ms >= 0 && now_ms <= i64::MAX - MAX_INTERVAL_SECONDS_CEIL * 1_000);

        let hb_before = next_heartbeat_at_ms_for(min_s, max_s, last_sent_ms, hb_resolved_ms);
        let was_due = hb_before.is_some_and(|hb_at| now_ms >= hb_at);
        kani::cover!(was_due);
        kani::cover!(hb_before.is_some() && !was_due);
        kani::cover!(hb_before.is_none());

        let new_resolved = resolved_heartbeat_anchor_on_unchanged(
            min_s,
            max_s,
            last_sent_ms,
            hb_resolved_ms,
            now_ms,
        );

        // A future (non-overdue) heartbeat anchor is never clobbered.
        if !was_due {
            assert!(new_resolved == hb_resolved_ms);
        }

        // After complete_claim_unchanged clears pending, retry_after, and backoff,
        // no immediately-due deadline (<= now_ms) can remain — preventing tight wake loops.
        let after_deadline = outstanding_deadline_at_ms_for(
            min_s,
            max_s,
            last_sent_ms,
            new_resolved,
            0,
            None,
            0,
            false,
            now_ms,
        );
        kani::cover!(after_deadline.is_some());
        kani::cover!(after_deadline.is_none());
        if let Some(dl) = after_deadline {
            assert!(dl > now_ms);
        }
    }

    #[kani::proof]
    fn proof_mirror_claim_fencing_and_mixed_layout_retention() {
        let base = ClaimFenceTuple {
            policy_gen: kani::any(),
            rule_rev: kani::any(),
            board_gen: kani::any(),
            checkpoint_ver: kani::any(),
            is_layout: kani::any(),
        };
        // Unmutated live state accepts the claim.
        assert!(base.check_live(base).is_ok());

        let delta: u64 = kani::any();
        kani::assume(delta != 0);

        // Mutating rule revision rejects with RuleRevision.
        let mut live_rule = base;
        live_rule.rule_rev = live_rule.rule_rev.wrapping_add(delta);
        assert!(base.check_live(live_rule) == Err(ClaimFenceMismatch::RuleRevision));

        // Mutating policy generation rejects with PolicyGeneration.
        let mut live_policy = base;
        live_policy.policy_gen = live_policy.policy_gen.wrapping_add(delta);
        assert!(base.check_live(live_policy) == Err(ClaimFenceMismatch::PolicyGeneration));

        // Mutating checkpoint version rejects with CheckpointVersion.
        let mut live_cp = base;
        live_cp.checkpoint_ver = live_cp.checkpoint_ver.wrapping_add(delta);
        assert!(base.check_live(live_cp) == Err(ClaimFenceMismatch::CheckpointVersion));

        // Mutating board generation rejects iff is_layout == true.
        let mut live_board = base;
        live_board.board_gen = live_board.board_gen.wrapping_add(delta);
        if base.is_layout {
            assert!(base.check_live(live_board) == Err(ClaimFenceMismatch::BoardGeneration));
            kani::cover!(true);
        } else {
            assert!(base.check_live(live_board).is_ok());
            kani::cover!(true);
        }

        // Mixed-layout completion never clears pending_targets if either package advanced.
        let claim_seq: u64 = kani::any();
        let pkg_a_seq: u64 = kani::any();
        let pkg_b_seq: u64 = kani::any();
        let cleared = should_clear_pending_on_complete(claim_seq, pkg_a_seq, pkg_b_seq);
        kani::cover!(cleared);
        kani::cover!(!cleared);
        if pkg_a_seq > claim_seq || pkg_b_seq > claim_seq {
            assert!(!cleared);
        }
    }

    #[kani::proof]
    fn proof_repair_event_sequence_bounds_and_idempotence() {
        let current_next: u64 = kani::any();
        let max_pkg_seq: u64 = kani::any();
        let max_claim_seq: u64 = kani::any();

        let res = compute_repaired_next_event_seq(current_next, max_pkg_seq, max_claim_seq);
        kani::cover!(res.is_none());
        kani::cover!(matches!(res, Some((_, true))));
        kani::cover!(matches!(res, Some((_, false))));

        if max_pkg_seq == u64::MAX || max_claim_seq == u64::MAX {
            assert!(res.is_none());
        } else {
            let (repaired, changed) = res.unwrap();
            assert!(repaired > max_pkg_seq);
            assert!(repaired > max_claim_seq);
            assert!(repaired >= current_next);
            if !changed {
                assert!(repaired == current_next);
            }
            // Running repair a second time is strictly idempotent.
            let (again, changed_again) =
                compute_repaired_next_event_seq(repaired, max_pkg_seq, max_claim_seq).unwrap();
            assert!(again == repaired);
            assert!(!changed_again);
        }
    }

    #[kani::proof]
    fn proof_demand_inbox_idempotence_and_epoch_rotation() {
        let initial = InboxWatermarkState {
            epoch_id: kani::any(),
            has_epoch: kani::any(),
            imported_pkg_ev: kani::any(),
            imported_rescan_ev: kani::any(),
            next_event_seq: kani::any(),
            pkg_seq: kani::any(),
            state_gen: kani::any(),
        };
        let incoming_epoch: u8 = kani::any();
        let entry_ev: u64 = kani::any();
        let rescan_required: bool = kani::any();
        let rescan_ev: u64 = kani::any();

        // Event number 0 is never accepted regardless of watermark.
        assert!(!inbox_entry_should_accept(initial.imported_pkg_ev, 0));

        let (once, accepted_once) =
            initial.apply_batch(incoming_epoch, entry_ev, rescan_required, rescan_ev);
        kani::cover!(accepted_once == 0);
        kani::cover!(accepted_once > 0);

        let (twice, accepted_twice) =
            once.apply_batch(incoming_epoch, entry_ev, rescan_required, rescan_ev);

        // Re-importing the exact same batch is strictly idempotent.
        assert!(accepted_twice == 0);
        assert!(twice == once);

        // Rotating epoch resets watermarks so a fresh event #1 is accepted.
        let new_epoch = incoming_epoch.wrapping_add(1);
        let (rotated, accepted_rotated) = once.apply_batch(new_epoch, 1, false, 0);
        assert!(accepted_rotated == 1);
        assert!(rotated.imported_pkg_ev == 1);
        assert!(rotated.imported_rescan_ev == 0);
    }

    #[kani::proof]
    fn proof_target_lease_mutual_exclusion_retiring_and_reentrancy() {
        let mut slot: Option<TargetLeaseSlot> = if kani::any() {
            Some(TargetLeaseSlot {
                owner_id: kani::any(),
                attempt_id: kani::any(),
                job_id: kani::any(),
                connection_generation: kani::any(),
                retiring: kani::any(),
            })
        } else {
            None
        };

        let next_gen: u64 = kani::any();
        let owner_a: u64 = kani::any();
        let owner_b: u64 = kani::any();
        let attempt_a: u64 = kani::any();
        let job_a: u64 = kani::any();

        if let Some(e) = slot {
            let saved = slot;
            // Occupied slot rejects all competing try_acquire calls (active or retiring).
            assert!(lease_try_acquire(&mut slot, || next_gen, owner_a, attempt_a, job_a).is_none());
            assert!(slot == saved);

            // Re-entrant route check succeeds iff non-retiring, job_a != 0, and job_a == e.job_id,
            // and never mutates the slot.
            let route_decision = lease_check_or_acquire_route(&mut slot, || next_gen, job_a);
            if !e.retiring && job_a != 0 && job_a == e.job_id {
                assert!(route_decision == RouteLeaseDecision::AlreadyHeldBySameJob);
                kani::cover!(true);
            } else {
                assert!(route_decision == RouteLeaseDecision::Busy);
                kani::cover!(true);
            }
            assert!(slot == saved);

            // Retiring an unrelated owner never mutates the slot.
            if owner_b != e.owner_id {
                assert!(lease_retire_owner(&mut slot, owner_b).is_none());
                assert!(slot == saved);
            }

            // Mismatched (owner, attempt, gen) can neither mark_retiring nor release.
            let gen_a: u64 = kani::any();
            if owner_a != e.owner_id
                || attempt_a != e.attempt_id
                || gen_a != e.connection_generation
            {
                assert!(!lease_mark_retiring(&mut slot, owner_a, attempt_a, gen_a));
                assert!(!lease_release(&mut slot, owner_a, attempt_a, gen_a));
                assert!(slot == saved);
            }

            // Matching mark_retiring sets retiring=true while keeping the slot occupied and blocking.
            assert!(lease_mark_retiring(
                &mut slot,
                e.owner_id,
                e.attempt_id,
                e.connection_generation
            ));
            assert!(slot.unwrap().retiring);
            assert!(lease_try_acquire(&mut slot, || next_gen, owner_b, attempt_a, job_a).is_none());
            assert!(
                lease_check_or_acquire_route(&mut slot, || next_gen, e.job_id)
                    == RouteLeaseDecision::Busy
            );

            // Matching owner retirement clears the slot and returns its job_id.
            assert!(lease_retire_owner(&mut slot, e.owner_id) == Some(e.job_id));
            assert!(slot.is_none());
        } else {
            // Vacant slot grants exclusive lease, then blocks competing acquires.
            assert!(
                lease_try_acquire(&mut slot, || next_gen, owner_a, attempt_a, job_a)
                    == Some(next_gen)
            );
            assert!(lease_try_acquire(
                &mut slot,
                || next_gen.wrapping_add(1),
                owner_b,
                attempt_a,
                job_a,
            )
            .is_none());
            assert!(lease_release(&mut slot, owner_a, attempt_a, next_gen));
            assert!(slot.is_none());

            // Vacant slot also supports scoped route acquire.
            assert!(
                lease_check_or_acquire_route(&mut slot, || next_gen, job_a)
                    == RouteLeaseDecision::AcquiredScoped(next_gen)
            );
            assert!(slot.is_some());
            kani::cover!(true);
        }
    }
}
