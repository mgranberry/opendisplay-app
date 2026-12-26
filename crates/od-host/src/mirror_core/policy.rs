//! Policy authorization FSM, migration lifecycle, rule/board CRUD, and legacy import.

use std::collections::{BTreeMap, BTreeSet};

use crate::mirror_kernel::{
    compute_repaired_next_event_seq, MAX_INTERVAL_SECONDS_CEIL, MIN_HEARTBEAT_SECONDS_FLOOR,
    MIN_INTERVAL_SECONDS_FLOOR,
};

use super::types::{
    dedup_non_empty, CommittedMirrorDocument, MirrorBoardRecord, MirrorError, MirrorPolicy,
    MirrorPrivacy, MirrorRule, MirrorRuleKind, MirrorRuleUpsert, MirrorState, WatchRegion,
    MIRROR_SCHEMA_VERSION,
};

/// Internal sum-type projection of [`MirrorPolicy`]'s fail-closed + channel flags.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PolicyAccess {
    FailClosed,
    Open { notifications: bool, widgets: bool },
}

/// Internal sum-type projection of [`MirrorState`]'s legacy/layouts migration flags.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum MigrationPhase {
    Unmigrated,
    LegacyRulesImportedLayoutsPending,
    LayoutsImportedLegacyPending,
    FullyMigrated,
}

impl MirrorPolicy {
    pub(super) fn access(&self) -> PolicyAccess {
        if self.fail_closed {
            PolicyAccess::FailClosed
        } else {
            PolicyAccess::Open {
                notifications: self.notifications_enabled,
                widgets: self.widgets_enabled,
            }
        }
    }
}

impl MirrorState {
    pub(super) fn migration_phase(&self) -> MigrationPhase {
        match (self.legacy_migrated, self.layouts_migrated) {
            (false, false) => MigrationPhase::Unmigrated,
            (true, false) => MigrationPhase::LegacyRulesImportedLayoutsPending,
            (false, true) => MigrationPhase::LayoutsImportedLegacyPending,
            (true, true) => MigrationPhase::FullyMigrated,
        }
    }

    pub(super) fn rule_allowed_by_policy(&self, rule: &MirrorRule) -> bool {
        match (self.policy.access(), rule.kind) {
            (PolicyAccess::FailClosed, _) => false,
            (PolicyAccess::Open { notifications, .. }, MirrorRuleKind::Notification) => {
                notifications
            }
            (
                PolicyAccess::Open { widgets, .. },
                MirrorRuleKind::Widget | MirrorRuleKind::Layout,
            ) => widgets,
        }
    }

    /// Repairs `next_event_seq` so it strictly exceeds every stored
    /// `package_sequences` entry and retained `active_claims` `source_seq`
    /// (explicitly rejecting `u64::MAX` exhaustion).
    pub fn repair_event_sequence(&mut self) -> Result<bool, MirrorError> {
        let max_pkg_seq = self.package_sequences.values().copied().max().unwrap_or(0);
        let max_claim_seq = self
            .active_claims
            .values()
            .map(|c| c.source_seq)
            .max()
            .unwrap_or(0);
        let (repaired_next, changed) =
            compute_repaired_next_event_seq(self.next_event_seq, max_pkg_seq, max_claim_seq)
                .ok_or_else(|| {
                    MirrorError::CorruptDocument(
                        "event sequence counter exhausted (u64::MAX)".to_owned(),
                    )
                })?;
        if changed {
            self.next_event_seq = repaired_next;
            self.bump_state_generation();
        }
        Ok(changed)
    }

    /// Reconciles orphan `board_notification_packages` entries and clears stale
    /// pending/retry state on layout rules whose board is genuinely missing.
    ///
    /// MUST ONLY run once layouts are migrated (`OD-145` #8).
    pub fn reconcile_orphan_boards(&mut self) -> bool {
        match self.migration_phase() {
            MigrationPhase::Unmigrated | MigrationPhase::LegacyRulesImportedLayoutsPending => {
                return false;
            }
            MigrationPhase::LayoutsImportedLegacyPending | MigrationPhase::FullyMigrated => {}
        }
        let mut repaired = false;

        let orphan_boards: Vec<String> = self
            .board_notification_packages
            .keys()
            .filter(|id| !self.boards.contains_key(*id))
            .cloned()
            .collect();
        for id in orphan_boards {
            self.board_notification_packages.remove(&id);
            repaired = true;
        }

        for rule in self.rules.values_mut() {
            if rule.kind == MirrorRuleKind::Layout
                && !self.boards.contains_key(&rule.source_id)
                && (!rule.pending_targets.is_empty() || !rule.retry_after_by_target_ms.is_empty())
            {
                rule.pending_targets.clear();
                rule.retry_after_by_target_ms.clear();
                repaired = true;
            }
        }

        if repaired {
            self.bump_state_generation();
        }
        repaired
    }

    /// Parses and validates a committed on-disk document, repairing
    /// `next_event_seq` unconditionally and reconciling orphan boards ONLY when
    /// `layouts_migrated` is already `true`.
    pub fn from_committed_json(raw: &str) -> Result<CommittedMirrorDocument, MirrorError> {
        let v: serde_json::Value =
            serde_json::from_str(raw).map_err(|e| MirrorError::CorruptDocument(e.to_string()))?;
        let schema_u64 = v
            .get("schemaVersion")
            .and_then(|x| x.as_u64())
            .ok_or_else(|| MirrorError::CorruptDocument("missing schemaVersion".to_owned()))?;
        let schema = u32::try_from(schema_u64).unwrap_or(u32::MAX);
        if schema != MIRROR_SCHEMA_VERSION {
            return Err(MirrorError::UnsupportedSchema(schema));
        }
        let mut doc: CommittedMirrorDocument =
            serde_json::from_value(v).map_err(|e| MirrorError::CorruptDocument(e.to_string()))?;
        if doc.state.next_config_generation == 0 {
            return Err(MirrorError::CorruptDocument(
                "invalid nextConfigGeneration 0".to_owned(),
            ));
        }
        let seq_repaired = doc.state.repair_event_sequence()?;
        let orphans_repaired = match doc.state.migration_phase() {
            MigrationPhase::LayoutsImportedLegacyPending | MigrationPhase::FullyMigrated => {
                doc.state.reconcile_orphan_boards()
            }
            MigrationPhase::Unmigrated | MigrationPhase::LegacyRulesImportedLayoutsPending => false,
        };
        if seq_repaired || orphans_repaired {
            doc.state_generation = doc.state.state_generation;
            doc.wake_plan = doc.state.project_wake_plan(0);
        }
        Ok(doc)
    }

    /// Imports legacy `SharedPreferences` rules, policy, and layout boards **once**.
    pub fn import_legacy_once(
        &mut self,
        legacy_rules_json: Option<&str>,
        legacy_policy_json: Option<&str>,
        legacy_layouts_json: Option<&str>,
    ) {
        match self.migration_phase() {
            MigrationPhase::LegacyRulesImportedLayoutsPending | MigrationPhase::FullyMigrated => {
                return;
            }
            MigrationPhase::Unmigrated | MigrationPhase::LayoutsImportedLegacyPending => {}
        }
        let mut repair_notes: Vec<String> = Vec::new();

        match legacy_policy_json.map(str::trim) {
            None | Some("") => {
                self.policy = MirrorPolicy::default();
            }
            Some(raw) => match parse_legacy_policy_strict(raw) {
                Ok(p) => self.policy = p,
                Err(reason) => {
                    self.policy = MirrorPolicy::closed(self.policy.policy_generation.max(1));
                    repair_notes.push(format!("policy_fail_closed: {reason}"));
                }
            },
        }

        if let Some(raw_rules) = legacy_rules_json.map(str::trim).filter(|s| !s.is_empty()) {
            match parse_legacy_rules(raw_rules, &mut self.next_config_generation) {
                Ok(imported) => {
                    for rule in imported {
                        self.rules.insert(rule.id.clone(), rule);
                    }
                }
                Err(reason) => {
                    self.policy = MirrorPolicy::closed(self.policy.policy_generation.max(1));
                    repair_notes.push(format!("rules_corrupt: {reason}"));
                }
            }
        }

        self.legacy_migrated = true;
        self.repair_status = if repair_notes.is_empty() {
            None
        } else {
            Some(repair_notes.join("; "))
        };
        if !self.import_legacy_layouts_once(legacy_layouts_json) {
            self.bump_state_generation();
        }
    }

    /// One-shot upgrade path for already-migrated v1 stores that predate
    /// embedded `boards`: imports legacy `widget_layouts_json` FIRST and only
    /// reconciles orphan boards once legacy layouts have been validly imported.
    pub fn import_legacy_layouts_once(&mut self, legacy_layouts_json: Option<&str>) -> bool {
        match self.migration_phase() {
            MigrationPhase::LayoutsImportedLegacyPending | MigrationPhase::FullyMigrated => {
                return false;
            }
            MigrationPhase::Unmigrated | MigrationPhase::LegacyRulesImportedLayoutsPending => {}
        }
        let other_notes = self
            .repair_status
            .as_deref()
            .unwrap_or_default()
            .split("; ")
            .filter(|note| !note.is_empty() && !note.starts_with("layouts_corrupt:"))
            .collect::<Vec<_>>()
            .join("; ");
        self.repair_status = (!other_notes.is_empty()).then_some(other_notes);

        if let Some(raw_layouts) = legacy_layouts_json.map(str::trim).filter(|s| !s.is_empty()) {
            match parse_legacy_boards(raw_layouts) {
                Ok(boards) => self.insert_missing_legacy_boards(boards),
                Err(reason) => {
                    let note = format!("layouts_corrupt: {reason}");
                    self.repair_status = Some(match self.repair_status.take() {
                        Some(prev) => format!("{prev}; {note}"),
                        None => note,
                    });
                    self.bump_state_generation();
                    return true;
                }
            }
        }
        self.layouts_migrated = true;
        self.reconcile_orphan_boards();
        self.bump_state_generation();
        true
    }

    fn insert_missing_legacy_boards(&mut self, boards: Vec<(String, serde_json::Value)>) {
        for (board_id, board_json) in boards {
            if self.boards.contains_key(&board_id) {
                continue;
            }
            let pkgs = extract_board_notification_packages(&board_json);
            let gen = self
                .board_generations
                .get(&board_id)
                .copied()
                .unwrap_or(0)
                .saturating_add(1);
            self.board_generations.insert(board_id.clone(), gen);
            if pkgs.is_empty() {
                self.board_notification_packages.remove(&board_id);
            } else {
                self.board_notification_packages
                    .insert(board_id.clone(), pkgs.clone());
            }
            self.boards.insert(
                board_id,
                MirrorBoardRecord {
                    generation: gen,
                    board_json,
                    notification_packages: pkgs,
                },
            );
        }
    }

    /// Creates a new rule. Rejects duplicate IDs with [`MirrorError::Conflict`].
    pub fn create_rule(&mut self, input: MirrorRuleUpsert) -> Result<MirrorRule, MirrorError> {
        if input.id.is_empty() || input.source_id.is_empty() {
            return Err(MirrorError::InvalidArgument(
                "rule id and sourceId must be non-empty".to_owned(),
            ));
        }
        if self.rules.contains_key(&input.id) {
            return Err(MirrorError::Conflict(format!(
                "rule '{}' already exists",
                input.id
            )));
        }
        let (targets, min_sec, max_sec, watch) = normalize_rule_upsert(&input);
        let new_rev = self.alloc_config_generation();
        let next = MirrorRule {
            id: input.id.clone(),
            kind: input.kind,
            source_id: input.source_id,
            label: input.label,
            target_device_keys: targets.clone(),
            enabled: input.enabled,
            min_interval_seconds: min_sec,
            max_interval_seconds: max_sec,
            watch_region: watch,
            privacy_filter: input.privacy_filter,
            auto_contrast: input.auto_contrast,
            algorithm: input.algorithm,
            refresh_mode: input.refresh_mode,
            full_refresh_every: input.full_refresh_every.min(100),
            only_on_update: input.only_on_update,
            last_sent_by_target_ms: BTreeMap::new(),
            last_content_key_by_target: BTreeMap::new(),
            partial_count_by_target: BTreeMap::new(),
            last_failed_by_target_ms: BTreeMap::new(),
            failure_count_by_target: BTreeMap::new(),
            pending_targets: BTreeSet::new(),
            retry_after_by_target_ms: BTreeMap::new(),
            heartbeat_resolved_at_by_target_ms: BTreeMap::new(),
            checkpoint_version_by_target: BTreeMap::new(),
            revision: new_rev,
        };
        self.rules.insert(next.id.clone(), next.clone());
        self.bump_state_generation();
        Ok(next)
    }

    /// Updates an existing rule with strict optimistic concurrency (`expected_revision`).
    pub fn update_rule(
        &mut self,
        input: MirrorRuleUpsert,
        expected_revision: u64,
    ) -> Result<MirrorRule, MirrorError> {
        if input.id.is_empty() || input.source_id.is_empty() {
            return Err(MirrorError::InvalidArgument(
                "rule id and sourceId must be non-empty".to_owned(),
            ));
        }
        let Some(prev) = self.rules.get(&input.id).cloned() else {
            return Err(MirrorError::Conflict(format!(
                "rule '{}' no longer exists (expected revision {expected_revision})",
                input.id
            )));
        };
        if prev.revision != expected_revision {
            return Err(MirrorError::Conflict(format!(
                "stale rule '{}' edit: expected revision {expected_revision}, current is {}",
                input.id, prev.revision
            )));
        }
        let (targets, min_sec, max_sec, watch) = normalize_rule_upsert(&input);
        let new_rev = self.alloc_config_generation();
        let valid: BTreeSet<&str> = targets.iter().map(String::as_str).collect();
        let next = MirrorRule {
            id: prev.id.clone(),
            kind: input.kind,
            source_id: input.source_id,
            label: input.label,
            target_device_keys: targets.clone(),
            enabled: input.enabled,
            min_interval_seconds: min_sec,
            max_interval_seconds: max_sec,
            watch_region: watch,
            privacy_filter: input.privacy_filter,
            auto_contrast: input.auto_contrast,
            algorithm: input.algorithm,
            refresh_mode: input.refresh_mode,
            full_refresh_every: input.full_refresh_every.min(100),
            only_on_update: input.only_on_update,
            last_sent_by_target_ms: filter_map_targets(&prev.last_sent_by_target_ms, &valid),
            last_content_key_by_target: filter_map_targets(
                &prev.last_content_key_by_target,
                &valid,
            ),
            partial_count_by_target: filter_map_targets(&prev.partial_count_by_target, &valid),
            last_failed_by_target_ms: filter_map_targets(&prev.last_failed_by_target_ms, &valid),
            failure_count_by_target: filter_map_targets(&prev.failure_count_by_target, &valid),
            pending_targets: prev
                .pending_targets
                .iter()
                .filter(|k| valid.contains(k.as_str()))
                .cloned()
                .collect(),
            retry_after_by_target_ms: filter_map_targets(&prev.retry_after_by_target_ms, &valid),
            heartbeat_resolved_at_by_target_ms: filter_map_targets(
                &prev.heartbeat_resolved_at_by_target_ms,
                &valid,
            ),
            checkpoint_version_by_target: filter_map_targets(
                &prev.checkpoint_version_by_target,
                &valid,
            ),
            revision: new_rev,
        };
        self.rules.insert(next.id.clone(), next.clone());
        self.bump_state_generation();
        Ok(next)
    }

    /// Strict create-or-update entrypoint driven by `base_revision`.
    pub fn upsert_rule(&mut self, input: MirrorRuleUpsert) -> Result<MirrorRule, MirrorError> {
        match input.base_revision {
            None => self.create_rule(input),
            Some(expected) => self.update_rule(input, expected),
        }
    }

    pub fn set_rule_enabled(
        &mut self,
        id: &str,
        enabled: bool,
        expected_revision: Option<u64>,
    ) -> Result<(), MirrorError> {
        let Some(prev_rev) = self.rules.get(id).map(|r| r.revision) else {
            return Err(MirrorError::RuleNotFound(id.to_owned()));
        };
        if let Some(exp) = expected_revision {
            if prev_rev != exp {
                return Err(MirrorError::Conflict(format!(
                    "stale toggle on rule '{id}': expected revision {exp}, current is {prev_rev}"
                )));
            }
        }
        let new_rev = self.alloc_config_generation();
        if let Some(rule) = self.rules.get_mut(id) {
            rule.enabled = enabled;
            rule.revision = new_rev;
        }
        self.bump_state_generation();
        Ok(())
    }

    pub fn remove_rule(
        &mut self,
        id: &str,
        expected_revision: Option<u64>,
    ) -> Result<(), MirrorError> {
        if let Some(exp) = expected_revision {
            let Some(prev_rev) = self.rules.get(id).map(|r| r.revision) else {
                return Err(MirrorError::Conflict(format!(
                    "rule '{id}' already removed (expected revision {exp})"
                )));
            };
            if prev_rev != exp {
                return Err(MirrorError::Conflict(format!(
                    "stale remove on rule '{id}': expected revision {exp}, current is {prev_rev}"
                )));
            }
        }
        if self.rules.remove(id).is_some() {
            self.active_claims.retain(|_, c| c.rule_id != id);
            self.bump_state_generation();
        }
        Ok(())
    }

    pub fn set_policy(
        &mut self,
        notifications_enabled: bool,
        widgets_enabled: bool,
        privacy_filter: MirrorPrivacy,
        expected_policy_generation: Option<u64>,
    ) -> Result<MirrorPolicy, MirrorError> {
        if let Some(exp) = expected_policy_generation {
            if self.policy.policy_generation != exp {
                return Err(MirrorError::Conflict(format!(
                    "stale policy edit: expected generation {exp}, current is {}",
                    self.policy.policy_generation
                )));
            }
        }
        let next_gen = self.policy.policy_generation.saturating_add(1).max(1);
        self.policy = MirrorPolicy {
            notifications_enabled,
            widgets_enabled,
            privacy_filter,
            policy_generation: next_gen,
            fail_closed: false,
        };
        self.repair_status = None;
        self.bump_state_generation();
        Ok(self.policy.clone())
    }

    /// Atomically persists a layout board's full definition, derives its
    /// referenced notification packages, and advances its monotonic
    /// `board_generation`.
    pub fn save_board(
        &mut self,
        board_id: &str,
        board_json: serde_json::Value,
        expected_board_generation: Option<u64>,
    ) -> Result<MirrorBoardRecord, MirrorError> {
        if board_id.is_empty() {
            return Err(MirrorError::InvalidArgument(
                "board_id must be non-empty".to_owned(),
            ));
        }
        let cur_gen = self.board_generations.get(board_id).copied().unwrap_or(0);
        if let Some(exp) = expected_board_generation {
            if cur_gen != exp {
                return Err(MirrorError::Conflict(format!(
                    "stale board '{board_id}' edit: expected generation {exp}, current is {cur_gen}"
                )));
            }
        }
        let next_gen = cur_gen.saturating_add(1);
        let pkgs = extract_board_notification_packages(&board_json);
        self.board_generations.insert(board_id.to_owned(), next_gen);
        if pkgs.is_empty() {
            self.board_notification_packages.remove(board_id);
        } else {
            self.board_notification_packages
                .insert(board_id.to_owned(), pkgs.clone());
        }
        let rec = MirrorBoardRecord {
            generation: next_gen,
            board_json,
            notification_packages: pkgs,
        };
        self.boards.insert(board_id.to_owned(), rec.clone());
        self.bump_state_generation();
        Ok(rec)
    }

    /// Atomically removes a layout board, removes its package subscriptions,
    /// clears stale pending/retry state on dependent layout rules, and advances
    /// its generation so any in-flight claims become stale.
    pub fn remove_board(
        &mut self,
        board_id: &str,
        expected_board_generation: Option<u64>,
    ) -> Result<(), MirrorError> {
        let cur_gen = self.board_generations.get(board_id).copied().unwrap_or(0);
        if let Some(exp) = expected_board_generation {
            if cur_gen != exp {
                return Err(MirrorError::Conflict(format!(
                    "stale board '{board_id}' remove: expected generation {exp}, current is {cur_gen}"
                )));
            }
        }
        let removed_board = self.boards.remove(board_id).is_some();
        let removed_pkgs = self.board_notification_packages.remove(board_id).is_some();
        let dependent_rule_ids: BTreeSet<String> = self
            .rules
            .values()
            .filter(|r| r.kind == MirrorRuleKind::Layout && r.source_id == board_id)
            .map(|r| r.id.clone())
            .collect();
        let mut cleared_rules = false;
        for rule_id in &dependent_rule_ids {
            let Some(rule) = self.rules.get_mut(rule_id) else {
                continue;
            };
            if !rule.pending_targets.is_empty() || !rule.retry_after_by_target_ms.is_empty() {
                rule.pending_targets.clear();
                rule.retry_after_by_target_ms.clear();
                cleared_rules = true;
            }
        }
        let before_claims = self.active_claims.len();
        self.active_claims
            .retain(|_, c| !dependent_rule_ids.contains(&c.rule_id));
        let cleared_claims = self.active_claims.len() != before_claims;

        if removed_board || removed_pkgs || cleared_rules || cleared_claims {
            self.board_generations
                .insert(board_id.to_owned(), cur_gen.saturating_add(1));
            self.bump_state_generation();
        }
        Ok(())
    }

    /// Updates a layout board's generation and its referenced notification
    /// packages (invalidating any in-flight claims for layouts on that board).
    pub fn update_board_metadata(
        &mut self,
        board_id: &str,
        notification_packages: Vec<String>,
        expected_board_generation: Option<u64>,
    ) -> Result<u64, MirrorError> {
        let cur_gen = self.board_generations.get(board_id).copied().unwrap_or(0);
        if let Some(exp) = expected_board_generation {
            if cur_gen != exp {
                return Err(MirrorError::Conflict(format!(
                    "stale board '{board_id}' metadata: expected generation {exp}, current is {cur_gen}"
                )));
            }
        }
        let next_gen = cur_gen.saturating_add(1);
        self.board_generations.insert(board_id.to_owned(), next_gen);
        let pkgs = dedup_non_empty(&notification_packages);
        if pkgs.is_empty() {
            self.board_notification_packages.remove(board_id);
        } else {
            self.board_notification_packages
                .insert(board_id.to_owned(), pkgs.clone());
        }
        if let Some(rec) = self.boards.get_mut(board_id) {
            rec.generation = next_gen;
            rec.notification_packages = pkgs;
        }
        self.bump_state_generation();
        Ok(next_gen)
    }
}

fn normalize_rule_upsert(
    input: &MirrorRuleUpsert,
) -> (Vec<String>, i64, Option<i64>, Option<WatchRegion>) {
    let targets = dedup_non_empty(&input.target_device_keys);
    let min_sec = input
        .min_interval_seconds
        .clamp(MIN_INTERVAL_SECONDS_FLOOR, MAX_INTERVAL_SECONDS_CEIL);
    let max_sec = input
        .max_interval_seconds
        .filter(|&m| m >= MIN_HEARTBEAT_SECONDS_FLOOR)
        .map(|m| {
            m.clamp(MIN_HEARTBEAT_SECONDS_FLOOR, MAX_INTERVAL_SECONDS_CEIL)
                .max(min_sec)
        });
    let watch = input.watch_region.map(WatchRegion::normalized);
    (targets, min_sec, max_sec, watch)
}

fn filter_map_targets<V: Clone>(
    map: &BTreeMap<String, V>,
    valid: &BTreeSet<&str>,
) -> BTreeMap<String, V> {
    map.iter()
        .filter(|(k, _)| valid.contains(k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn parse_legacy_policy_strict(raw: &str) -> Result<MirrorPolicy, String> {
    let val: serde_json::Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    let obj = val
        .as_object()
        .ok_or_else(|| "policy JSON is not an object".to_owned())?;
    let notif = obj
        .get("notificationsEnabled")
        .and_then(|v| v.as_bool())
        .ok_or_else(|| "missing notificationsEnabled".to_owned())?;
    let widgets = obj
        .get("widgetsEnabled")
        .and_then(|v| v.as_bool())
        .ok_or_else(|| "missing widgetsEnabled".to_owned())?;
    let priv_str = obj
        .get("privacyFilter")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing privacyFilter".to_owned())?;
    let privacy = match priv_str {
        "full" => MirrorPrivacy::Full,
        "sender" => MirrorPrivacy::Sender,
        "icon" => MirrorPrivacy::Icon,
        other => return Err(format!("unknown privacyFilter '{other}'")),
    };
    Ok(MirrorPolicy {
        notifications_enabled: notif,
        widgets_enabled: widgets,
        privacy_filter: privacy,
        policy_generation: 1,
        fail_closed: false,
    })
}

fn parse_legacy_rules(raw: &str, next_gen: &mut u64) -> Result<Vec<MirrorRule>, String> {
    let val: serde_json::Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    let arr = val
        .as_array()
        .ok_or_else(|| "legacy rules JSON is not an array".to_owned())?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(rule) = parse_legacy_rule_entry(item, next_gen) {
            out.push(rule);
        }
    }
    Ok(out)
}

fn parse_legacy_rule_entry(item: &serde_json::Value, next_gen: &mut u64) -> Option<MirrorRule> {
    let obj = item.as_object()?;
    let id = obj
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    let source_id = obj
        .get("sourceId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    if id.is_empty() || source_id.is_empty() {
        return None;
    }
    let kind = match obj.get("kind").and_then(|v| v.as_str()) {
        Some("widget") => MirrorRuleKind::Widget,
        Some("layout") => MirrorRuleKind::Layout,
        _ => MirrorRuleKind::Notification,
    };
    let mut targets: Vec<String> = obj
        .get("targetDeviceKeys")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if targets.is_empty() {
        if let Some(legacy_single) = obj.get("targetDeviceKey").and_then(|v| v.as_str()) {
            if !legacy_single.is_empty() {
                targets.push(legacy_single.to_owned());
            }
        }
    }
    targets = dedup_non_empty(&targets);
    let min_sec = obj
        .get("minIntervalSeconds")
        .and_then(|v| v.as_i64())
        .unwrap_or(300)
        .clamp(MIN_INTERVAL_SECONDS_FLOOR, MAX_INTERVAL_SECONDS_CEIL);
    let max_sec = obj
        .get("maxIntervalSeconds")
        .and_then(|v| v.as_i64())
        .filter(|&m| m >= MIN_HEARTBEAT_SECONDS_FLOOR)
        .map(|m| {
            m.clamp(MIN_HEARTBEAT_SECONDS_FLOOR, MAX_INTERVAL_SECONDS_CEIL)
                .max(min_sec)
        });
    let privacy = match obj.get("privacyFilter").and_then(|v| v.as_str()) {
        Some("full") => MirrorPrivacy::Full,
        Some("sender") => MirrorPrivacy::Sender,
        _ => MirrorPrivacy::Icon,
    };
    let watch_region = obj
        .get("watchRegion")
        .and_then(|v| serde_json::from_value::<WatchRegion>(v.clone()).ok())
        .map(WatchRegion::normalized);
    let mut sent_map: BTreeMap<String, i64> = obj
        .get("lastSentByTargetMs")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    if sent_map.is_empty() && !targets.is_empty() {
        if let Some(ts) = obj.get("lastSentAtMs").and_then(|v| v.as_i64()) {
            sent_map.insert(targets[0].clone(), ts);
        }
    }
    let rev = obj
        .get("revision")
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
        .max(1);
    *next_gen = (*next_gen).max(rev.saturating_add(1));

    Some(MirrorRule {
        id,
        kind,
        source_id,
        label: obj
            .get("label")
            .and_then(|v| v.as_str())
            .unwrap_or("Rule")
            .to_owned(),
        target_device_keys: targets,
        enabled: obj.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true),
        min_interval_seconds: min_sec,
        max_interval_seconds: max_sec,
        watch_region,
        privacy_filter: privacy,
        auto_contrast: obj
            .get("autoContrast")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        algorithm: obj
            .get("algorithm")
            .and_then(|v| v.as_str())
            .unwrap_or("floyd_steinberg")
            .to_owned(),
        refresh_mode: obj
            .get("refreshMode")
            .and_then(|v| v.as_str())
            .unwrap_or("full")
            .to_owned(),
        full_refresh_every: obj
            .get("fullRefreshEvery")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            .min(100) as u32,
        only_on_update: obj
            .get("onlyOnUpdate")
            .and_then(|v| v.as_bool())
            .unwrap_or(true),
        last_sent_by_target_ms: sent_map,
        last_content_key_by_target: obj
            .get("lastContentKeyByTarget")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default(),
        partial_count_by_target: obj
            .get("partialCountByTarget")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default(),
        last_failed_by_target_ms: obj
            .get("lastFailedByTargetMs")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default(),
        failure_count_by_target: obj
            .get("failureCountByTarget")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default(),
        pending_targets: obj
            .get("pendingTargets")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default(),
        retry_after_by_target_ms: BTreeMap::new(),
        heartbeat_resolved_at_by_target_ms: BTreeMap::new(),
        checkpoint_version_by_target: BTreeMap::new(),
        revision: rev,
    })
}

fn extract_board_notification_packages(board_json: &serde_json::Value) -> Vec<String> {
    let Some(items) = board_json.get("items").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut raw = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if obj.get("kind").and_then(|v| v.as_str()) == Some("notification") {
            if let Some(src) = obj.get("sourceId").and_then(|v| v.as_str()) {
                if !src.is_empty() {
                    raw.push(src.to_owned());
                }
            }
        }
    }
    dedup_non_empty(&raw)
}

fn parse_legacy_boards(raw: &str) -> Result<Vec<(String, serde_json::Value)>, String> {
    let val: serde_json::Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    let arr = val
        .as_array()
        .ok_or_else(|| "legacy layouts JSON is not an array".to_owned())?;
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        let id = entry
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|id| !id.is_empty())
            .ok_or("missing layout board id")?;
        if !entry.get("items").is_some_and(serde_json::Value::is_array) {
            return Err("missing or malformed layout items".into());
        }
        out.push((id.to_owned(), entry.clone()));
    }
    Ok(out)
}
