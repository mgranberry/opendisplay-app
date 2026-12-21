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
    pub fn matches_live(self, live: Self) -> bool {
        self.policy_gen == live.policy_gen
            && self.rule_rev == live.rule_rev
            && self.checkpoint_ver == live.checkpoint_ver
            && (!self.is_layout || self.board_gen == live.board_gen)
    }
}

/// Scalar decision for whether completing a claim with `claim_source_seq` clears
/// `pending_targets` given live mixed-layout package sequences.
pub fn should_clear_pending_on_complete(
    claim_source_seq: u64,
    pkg_a_seq: u64,
    pkg_b_seq: u64,
) -> bool {
    let current_seq = pkg_a_seq.max(pkg_b_seq);
    current_seq == claim_source_seq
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
        if entry_ev > self.imported_pkg_ev {
            self.imported_pkg_ev = entry_ev;
            let next_seq = self.next_event_seq.max(1);
            self.next_event_seq = next_seq.saturating_add(1);
            self.pkg_seq = next_seq;
            self.state_gen = self.state_gen.saturating_add(1);
            accepted = accepted.saturating_add(1);
        }
        if rescan_required && rescan_ev > self.imported_rescan_ev {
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

/// Scalar single-slot target lease model matching `TargetLeaseRegistry` (`OD-149`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TargetLeaseSlot {
    pub owner_id: u64,
    pub attempt_id: u64,
    pub job_id: u64,
    pub connection_generation: u64,
    pub route_is_lan: bool,
    pub retiring: bool,
}

pub fn lease_try_acquire(
    slot: &mut Option<TargetLeaseSlot>,
    next_gen: u64,
    owner_id: u64,
    attempt_id: u64,
    job_id: u64,
    route_is_lan: bool,
) -> Option<u64> {
    if slot.is_some() {
        return None;
    }
    *slot = Some(TargetLeaseSlot {
        owner_id,
        attempt_id,
        job_id,
        connection_generation: next_gen,
        route_is_lan,
        retiring: false,
    });
    Some(next_gen)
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

pub fn lease_retire_owner(slot: &mut Option<TargetLeaseSlot>, owner_id: u64) -> bool {
    if matches!(*slot, Some(e) if e.owner_id == owner_id) {
        *slot = None;
        true
    } else {
        false
    }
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

        if let Some(hb_ms) = effective_heartbeat_ms_for(min_s, max_s) {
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
                }
            }
        }
    }

    #[kani::proof]
    fn proof_mirror_claim_fencing_and_mixed_layout_retention() {
        let claim = ClaimFenceTuple {
            policy_gen: kani::any(),
            rule_rev: kani::any(),
            board_gen: kani::any(),
            checkpoint_ver: kani::any(),
            is_layout: kani::any(),
        };
        let live = ClaimFenceTuple {
            policy_gen: kani::any(),
            rule_rev: kani::any(),
            board_gen: kani::any(),
            checkpoint_ver: kani::any(),
            is_layout: claim.is_layout,
        };

        if claim.matches_live(live) {
            assert!(claim.policy_gen == live.policy_gen);
            assert!(claim.rule_rev == live.rule_rev);
            assert!(claim.checkpoint_ver == live.checkpoint_ver);
            if claim.is_layout {
                assert!(claim.board_gen == live.board_gen);
            }
        } else {
            assert!(
                claim.policy_gen != live.policy_gen
                    || claim.rule_rev != live.rule_rev
                    || claim.checkpoint_ver != live.checkpoint_ver
                    || (claim.is_layout && claim.board_gen != live.board_gen)
            );
        }

        let claim_seq: u64 = kani::any();
        let pkg_a_seq: u64 = kani::any();
        let pkg_b_seq: u64 = kani::any();
        if pkg_a_seq > claim_seq || pkg_b_seq > claim_seq {
            assert!(!should_clear_pending_on_complete(
                claim_seq, pkg_a_seq, pkg_b_seq
            ));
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

        let (once, _accepted_once) =
            initial.apply_batch(incoming_epoch, entry_ev, rescan_required, rescan_ev);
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
    fn proof_target_lease_mutual_exclusion_and_owner_fencing() {
        let mut slot: Option<TargetLeaseSlot> = if kani::any() {
            Some(TargetLeaseSlot {
                owner_id: kani::any(),
                attempt_id: kani::any(),
                job_id: kani::any(),
                connection_generation: kani::any(),
                route_is_lan: kani::any(),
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
        let route_lan: bool = kani::any();

        if slot.is_some() {
            let saved = slot;
            assert!(
                lease_try_acquire(&mut slot, next_gen, owner_a, attempt_a, job_a, route_lan)
                    .is_none()
            );
            assert!(slot == saved);

            let holder_owner = saved.unwrap().owner_id;
            if owner_b != holder_owner {
                assert!(!lease_retire_owner(&mut slot, owner_b));
                assert!(slot == saved);
            }

            let gen_a: u64 = kani::any();
            let e = saved.unwrap();
            if owner_a != e.owner_id
                || attempt_a != e.attempt_id
                || gen_a != e.connection_generation
            {
                assert!(!lease_release(&mut slot, owner_a, attempt_a, gen_a));
                assert!(slot == saved);
            }
        } else {
            assert!(
                lease_try_acquire(&mut slot, next_gen, owner_a, attempt_a, job_a, route_lan)
                    == Some(next_gen)
            );
            assert!(lease_try_acquire(
                &mut slot,
                next_gen.wrapping_add(1),
                owner_b,
                attempt_a,
                job_a,
                !route_lan,
            )
            .is_none());
        }
    }
}
