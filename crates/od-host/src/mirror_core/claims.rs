//! Claim admission, fencing validation, and terminal checkpoint transitions.

use crate::mirror_kernel::{
    resolved_heartbeat_anchor_on_unchanged, should_clear_pending_on_complete_seq,
    ClaimFenceMismatch, ClaimFenceTuple,
};

use super::types::{claim_key, MirrorClaim, MirrorError, MirrorRuleKind, MirrorState};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ClaimAdmissionMode {
    Scheduled,
    Forced,
}

impl MirrorState {
    fn resolve_layout_board_for_claim(
        &self,
        rule_kind: MirrorRuleKind,
        source_id: &str,
    ) -> Result<(u64, Option<serde_json::Value>), MirrorError> {
        match rule_kind {
            MirrorRuleKind::Notification | MirrorRuleKind::Widget => Ok((0, None)),
            MirrorRuleKind::Layout => {
                let Some(board_rec) = self.boards.get(source_id) else {
                    return Err(MirrorError::StaleClaim(format!(
                        "layout board '{source_id}' missing"
                    )));
                };
                let cur_gen = self.board_generations.get(source_id).copied().unwrap_or(0);
                if board_rec.generation != cur_gen || cur_gen == 0 {
                    return Err(MirrorError::StaleClaim(format!(
                        "layout board '{source_id}' generation mismatch ({} != {cur_gen})",
                        board_rec.generation
                    )));
                }
                Ok((cur_gen, Some(board_rec.board_json.clone())))
            }
        }
    }

    /// Atomically claims one `(rule_id, target_key)` delivery attempt under the
    /// single-writer lock.
    pub fn claim_attempt(
        &mut self,
        rule_id: &str,
        target_key: &str,
        now_ms: i64,
        claim_ttl_ms: i64,
        force: bool,
        expected_checkpoint_version: Option<u64>,
    ) -> Result<MirrorClaim, MirrorError> {
        let mode = if force {
            ClaimAdmissionMode::Forced
        } else {
            ClaimAdmissionMode::Scheduled
        };
        let Some(rule) = self.rules.get(rule_id) else {
            return Err(MirrorError::RuleNotFound(rule_id.to_owned()));
        };
        if !rule.enabled || !rule.target_device_keys.iter().any(|k| k == target_key) {
            return Err(MirrorError::StaleClaim(
                "rule disabled or target removed".to_owned(),
            ));
        }
        if !self.rule_allowed_by_policy(rule) {
            return Err(MirrorError::PolicyClosed(
                "policy disallows rule kind".to_owned(),
            ));
        }
        let key = claim_key(rule_id, target_key);
        if let Some(existing) = self.active_claims.get(&key) {
            if existing.expires_at_ms > now_ms {
                return Err(MirrorError::AlreadyClaimed(format!(
                    "attempt {} active until {}",
                    existing.attempt_id, existing.expires_at_ms
                )));
            }
        }
        let checkpoint_ver = rule
            .checkpoint_version_by_target
            .get(target_key)
            .copied()
            .unwrap_or(0);
        if let Some(exp_cp) = expected_checkpoint_version {
            if checkpoint_ver != exp_cp {
                return Err(MirrorError::StaleClaim(format!(
                    "checkpoint version changed ({exp_cp} -> {checkpoint_ver})"
                )));
            }
        }
        match mode {
            ClaimAdmissionMode::Forced => {}
            ClaimAdmissionMode::Scheduled => {
                let eligible_at = rule.admission_eligible_at_ms(target_key);
                if now_ms < eligible_at {
                    return Err(MirrorError::Deferred {
                        eligible_at_ms: eligible_at,
                        reason: format!(
                            "target '{target_key}' ineligible until {eligible_at} (now={now_ms})"
                        ),
                    });
                }
            }
        }
        let (board_gen, board_json) =
            self.resolve_layout_board_for_claim(rule.kind, &rule.source_id)?;
        let source_seq = self.rule_source_seq(rule);
        let next_heartbeat_at_ms = rule.next_heartbeat_at_ms(target_key);
        let heartbeat_due = next_heartbeat_at_ms.is_some_and(|hb| now_ms >= hb);
        let attempt_id = self.next_attempt_id.max(1);
        self.next_attempt_id = attempt_id.saturating_add(1);
        let claim = MirrorClaim {
            attempt_id,
            rule_id: rule.id.clone(),
            target_key: target_key.to_owned(),
            rule_revision: rule.revision,
            policy_generation: self.policy.policy_generation,
            board_generation: board_gen,
            source_seq,
            checkpoint_version: checkpoint_ver,
            claimed_at_ms: now_ms,
            expires_at_ms: now_ms.saturating_add(claim_ttl_ms.max(1_000)),
            heartbeat_due,
            next_heartbeat_at_ms,
            board_json,
        };
        self.active_claims.insert(key, claim.clone());
        self.bump_state_generation();
        Ok(claim)
    }

    /// Validates an active claim right before transport admission.
    pub fn validate_claim(&self, attempt_id: u64, now_ms: i64) -> Result<MirrorClaim, MirrorError> {
        let Some(claim) = self
            .active_claims
            .values()
            .find(|c| c.attempt_id == attempt_id)
            .cloned()
        else {
            return Err(MirrorError::StaleClaim(format!(
                "attempt {attempt_id} not active"
            )));
        };
        if claim.expires_at_ms <= now_ms {
            return Err(MirrorError::StaleClaim(format!(
                "attempt {attempt_id} expired"
            )));
        }
        let Some(rule) = self.rules.get(&claim.rule_id) else {
            return Err(MirrorError::StaleClaim("rule deleted".to_owned()));
        };
        if !rule.enabled || !rule.target_device_keys.contains(&claim.target_key) {
            return Err(MirrorError::StaleClaim(
                "rule disabled or target removed".to_owned(),
            ));
        }
        if !self.rule_allowed_by_policy(rule) {
            return Err(MirrorError::PolicyClosed(
                "policy disallows rule kind".to_owned(),
            ));
        }
        let is_layout = rule.kind == MirrorRuleKind::Layout;
        if is_layout && !self.boards.contains_key(&rule.source_id) {
            return Err(MirrorError::StaleClaim(format!(
                "layout board '{}' deleted",
                rule.source_id
            )));
        }
        let cur_board_gen = if is_layout {
            self.board_generations
                .get(&rule.source_id)
                .copied()
                .unwrap_or(0)
        } else {
            0
        };
        let cur_cp = rule
            .checkpoint_version_by_target
            .get(&claim.target_key)
            .copied()
            .unwrap_or(0);
        let claim_fence = ClaimFenceTuple {
            policy_gen: claim.policy_generation,
            rule_rev: claim.rule_revision,
            board_gen: claim.board_generation,
            checkpoint_ver: claim.checkpoint_version,
            is_layout,
        };
        let live_fence = ClaimFenceTuple {
            policy_gen: self.policy.policy_generation,
            rule_rev: rule.revision,
            board_gen: cur_board_gen,
            checkpoint_ver: cur_cp,
            is_layout,
        };
        if let Err(mismatch) = claim_fence.check_live(live_fence) {
            return Err(match mismatch {
                ClaimFenceMismatch::RuleRevision => MirrorError::StaleClaim(format!(
                    "rule revision changed ({} -> {})",
                    claim.rule_revision, rule.revision
                )),
                ClaimFenceMismatch::PolicyGeneration => MirrorError::StaleClaim(format!(
                    "policy generation changed ({} -> {})",
                    claim.policy_generation, self.policy.policy_generation
                )),
                ClaimFenceMismatch::BoardGeneration => MirrorError::StaleClaim(format!(
                    "board generation changed ({} -> {})",
                    claim.board_generation, cur_board_gen
                )),
                ClaimFenceMismatch::CheckpointVersion => MirrorError::StaleClaim(format!(
                    "checkpoint version changed ({} -> {})",
                    claim.checkpoint_version, cur_cp
                )),
            });
        }
        Ok(claim)
    }

    /// Commits a successful delivery for `attempt_id`.
    pub fn complete_claim_sent(
        &mut self,
        attempt_id: u64,
        now_ms: i64,
        content_key: Option<String>,
        used_full_refresh: bool,
    ) -> Result<(), MirrorError> {
        let claim = self.validate_claim(attempt_id, now_ms)?;
        let current_seq = self
            .rules
            .get(&claim.rule_id)
            .map(|r| self.rule_source_seq(r))
            .unwrap_or(0);
        let key = claim_key(&claim.rule_id, &claim.target_key);
        self.active_claims.remove(&key);

        if let Some(rule) = self.rules.get_mut(&claim.rule_id) {
            let prev_ts = rule.last_sent_by_target_ms.get(&claim.target_key).copied();
            if prev_ts.is_none_or(|prev| now_ms > prev) {
                rule.last_sent_by_target_ms
                    .insert(claim.target_key.clone(), now_ms);
            }
            if let Some(ck) = content_key.filter(|s| !s.is_empty()) {
                rule.last_content_key_by_target
                    .insert(claim.target_key.clone(), ck);
            }
            let next_partial = if used_full_refresh {
                0
            } else {
                rule.partial_count_by_target
                    .get(&claim.target_key)
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(1)
            };
            rule.partial_count_by_target
                .insert(claim.target_key.clone(), next_partial);
            rule.last_failed_by_target_ms.remove(&claim.target_key);
            rule.failure_count_by_target.remove(&claim.target_key);
            rule.retry_after_by_target_ms.remove(&claim.target_key);
            rule.heartbeat_resolved_at_by_target_ms
                .remove(&claim.target_key);
            let next_cp = claim.checkpoint_version.saturating_add(1);
            rule.checkpoint_version_by_target
                .insert(claim.target_key.clone(), next_cp);
            if should_clear_pending_on_complete_seq(claim.source_seq, current_seq) {
                rule.pending_targets.remove(&claim.target_key);
            }
        }
        self.bump_state_generation();
        Ok(())
    }

    /// Single claim-checked terminal resolution for unchanged content, missing
    /// source, or empty layout.
    pub fn complete_claim_unchanged(
        &mut self,
        attempt_id: u64,
        now_ms: i64,
    ) -> Result<(), MirrorError> {
        let claim = self.validate_claim(attempt_id, now_ms)?;
        let current_seq = self
            .rules
            .get(&claim.rule_id)
            .map(|r| self.rule_source_seq(r))
            .unwrap_or(0);
        let key = claim_key(&claim.rule_id, &claim.target_key);
        self.active_claims.remove(&key);

        if let Some(rule) = self.rules.get_mut(&claim.rule_id) {
            rule.retry_after_by_target_ms.remove(&claim.target_key);
            rule.last_failed_by_target_ms.remove(&claim.target_key);
            rule.failure_count_by_target.remove(&claim.target_key);
            if let Some(resolved_at) = resolved_heartbeat_anchor_on_unchanged(
                rule.min_interval_seconds,
                rule.max_interval_seconds,
                rule.last_sent_by_target_ms.get(&claim.target_key).copied(),
                rule.heartbeat_resolved_at_by_target_ms
                    .get(&claim.target_key)
                    .copied(),
                now_ms,
            ) {
                rule.heartbeat_resolved_at_by_target_ms
                    .insert(claim.target_key.clone(), resolved_at);
            }
            if should_clear_pending_on_complete_seq(claim.source_seq, current_seq) {
                rule.pending_targets.remove(&claim.target_key);
            }
        }
        self.bump_state_generation();
        Ok(())
    }

    /// Records a transport failure for `attempt_id`, advancing backoff
    /// (`2m -> 5m -> 15m`) and releasing the claim.
    pub fn complete_claim_failed(
        &mut self,
        attempt_id: u64,
        now_ms: i64,
    ) -> Result<(), MirrorError> {
        let claim = self.validate_claim(attempt_id, now_ms)?;
        let key = claim_key(&claim.rule_id, &claim.target_key);
        self.active_claims.remove(&key);
        if let Some(rule) = self.rules.get_mut(&claim.rule_id) {
            rule.last_failed_by_target_ms
                .insert(claim.target_key.clone(), now_ms);
            let next_count = rule
                .failure_count_by_target
                .get(&claim.target_key)
                .copied()
                .unwrap_or(0)
                .saturating_add(1)
                .clamp(1, 10);
            rule.failure_count_by_target
                .insert(claim.target_key.clone(), next_count);
            rule.retry_after_by_target_ms.remove(&claim.target_key);
            rule.pending_targets.insert(claim.target_key.clone());
        }
        self.bump_state_generation();
        Ok(())
    }

    /// Defers `attempt_id` with a bounded retry floor while preserving the last
    /// good checkpoint.
    pub fn complete_claim_deferred(
        &mut self,
        attempt_id: u64,
        now_ms: i64,
        retry_delay_ms: i64,
    ) -> Result<(), MirrorError> {
        let claim = self.validate_claim(attempt_id, now_ms)?;
        let key = claim_key(&claim.rule_id, &claim.target_key);
        self.active_claims.remove(&key);
        if let Some(rule) = self.rules.get_mut(&claim.rule_id) {
            let retry_at = now_ms.saturating_add(retry_delay_ms.max(1_000));
            rule.retry_after_by_target_ms
                .insert(claim.target_key.clone(), retry_at);
        }
        self.bump_state_generation();
        Ok(())
    }

    /// Releases an active claim without changing checkpoints.
    pub fn release_claim(&mut self, attempt_id: u64) -> bool {
        let before = self.active_claims.len();
        self.active_claims.retain(|_, c| c.attempt_id != attempt_id);
        let removed = self.active_claims.len() != before;
        if removed {
            self.bump_state_generation();
        }
        removed
    }

    /// Compatibility checkpoint recorder for callers without a claim.
    pub fn record_sent_direct(
        &mut self,
        id: &str,
        target_key: &str,
        now_ms: i64,
        content_key: Option<String>,
        used_full_refresh: bool,
        expected_revision: Option<u64>,
    ) {
        let Some(rule) = self.rules.get_mut(id) else {
            return;
        };
        if !rule.target_device_keys.iter().any(|k| k == target_key) {
            return;
        }
        if expected_revision.is_some_and(|exp| rule.revision != exp) {
            return;
        }
        let prev_ts = rule.last_sent_by_target_ms.get(target_key).copied();
        if prev_ts.is_some_and(|prev| prev >= now_ms) {
            return;
        }
        rule.last_sent_by_target_ms
            .insert(target_key.to_owned(), now_ms);
        if let Some(ck) = content_key.filter(|s| !s.is_empty()) {
            rule.last_content_key_by_target
                .insert(target_key.to_owned(), ck);
        }
        let next_partial = if used_full_refresh {
            0
        } else {
            rule.partial_count_by_target
                .get(target_key)
                .copied()
                .unwrap_or(0)
                .saturating_add(1)
        };
        rule.partial_count_by_target
            .insert(target_key.to_owned(), next_partial);
        rule.last_failed_by_target_ms.remove(target_key);
        rule.failure_count_by_target.remove(target_key);
        rule.retry_after_by_target_ms.remove(target_key);
        rule.pending_targets.remove(target_key);
        let next_cp = rule
            .checkpoint_version_by_target
            .get(target_key)
            .copied()
            .unwrap_or(0)
            .saturating_add(1);
        rule.checkpoint_version_by_target
            .insert(target_key.to_owned(), next_cp);
        self.bump_state_generation();
    }

    pub fn record_failed_direct(
        &mut self,
        id: &str,
        target_key: &str,
        now_ms: i64,
        expected_revision: Option<u64>,
    ) {
        let Some(rule) = self.rules.get_mut(id) else {
            return;
        };
        if !rule.target_device_keys.iter().any(|k| k == target_key) {
            return;
        }
        if expected_revision.is_some_and(|exp| rule.revision != exp) {
            return;
        }
        rule.last_failed_by_target_ms
            .insert(target_key.to_owned(), now_ms);
        let next_count = rule
            .failure_count_by_target
            .get(target_key)
            .copied()
            .unwrap_or(0)
            .saturating_add(1)
            .clamp(1, 10);
        rule.failure_count_by_target
            .insert(target_key.to_owned(), next_count);
        rule.retry_after_by_target_ms.remove(target_key);
        self.bump_state_generation();
    }
}
