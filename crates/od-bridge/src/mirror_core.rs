//! Pure, clock-injected mirror policy, rule, claim, checkpoint, and wake-plan
//! transition engine (`OD-145`).
//!
//! Zero filesystem I/O, zero wall-clock reads, and zero Android/Flutter
//! dependencies. All scheduling and authorization decisions live here so
//! foreground Flutter, headless Android background runs, and Kotlin wake
//! projection share one single source of truth.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// Current on-disk document schema version.
pub const MIRROR_SCHEMA_VERSION: u32 = 1;

/// Default lease lifetime for an in-flight delivery claim if an engine crashes.
pub const DEFAULT_CLAIM_TTL_MS: i64 = 120_000;

/// Minimum allowed rule interval in seconds.
pub const MIN_INTERVAL_SECONDS_FLOOR: i64 = 10;
/// Maximum allowed rule interval in seconds (24 hours).
pub const MAX_INTERVAL_SECONDS_CEIL: i64 = 86_400;
/// Minimum allowed heartbeat interval in seconds.
pub const MIN_HEARTBEAT_SECONDS_FLOOR: i64 = 30;

/// Privacy level ordered from least to most restrictive (`full < sender < icon`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MirrorPrivacy {
    Full,
    Sender,
    Icon,
}

impl MirrorPrivacy {
    pub fn rank(self) -> u8 {
        match self {
            Self::Full => 0,
            Self::Sender => 1,
            Self::Icon => 2,
        }
    }

    pub fn most_restrictive(self, other: Self) -> Self {
        if self.rank() >= other.rank() {
            self
        } else {
            other
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MirrorRuleKind {
    Notification,
    Widget,
    Layout,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WatchRegion {
    pub left: f64,
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
}

impl WatchRegion {
    pub fn normalized(self) -> Self {
        let l = self.left.clamp(0.0, 0.95);
        let t = self.top.clamp(0.0, 0.95);
        let r = self.right.clamp(l + 0.05, 1.0);
        let b = self.bottom.clamp(t + 0.05, 1.0);
        Self {
            left: l,
            top: t,
            right: r,
            bottom: b,
        }
    }
}

/// Global mirroring policy with monotonic generation and explicit fail-closed flag.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MirrorPolicy {
    pub notifications_enabled: bool,
    pub widgets_enabled: bool,
    pub privacy_filter: MirrorPrivacy,
    #[serde(default = "default_policy_gen")]
    pub policy_generation: u64,
    #[serde(default)]
    pub fail_closed: bool,
}

fn default_policy_gen() -> u64 {
    1
}

impl Default for MirrorPolicy {
    fn default() -> Self {
        Self {
            notifications_enabled: true,
            widgets_enabled: true,
            privacy_filter: MirrorPrivacy::Full,
            policy_generation: 1,
            fail_closed: false,
        }
    }
}

impl MirrorPolicy {
    pub fn closed(policy_generation: u64) -> Self {
        Self {
            notifications_enabled: false,
            widgets_enabled: false,
            privacy_filter: MirrorPrivacy::Icon,
            policy_generation,
            fail_closed: true,
        }
    }
}

/// Persisted auto-mirror rule with non-reused `config_generation` and per-target
/// delivery checkpoints, failure backoff, and bounded retry floors.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MirrorRule {
    pub id: String,
    pub kind: MirrorRuleKind,
    pub source_id: String,
    pub label: String,
    pub target_device_keys: Vec<String>,
    pub enabled: bool,
    pub min_interval_seconds: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_interval_seconds: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_region: Option<WatchRegion>,
    pub privacy_filter: MirrorPrivacy,
    #[serde(default)]
    pub auto_contrast: bool,
    #[serde(default = "default_algorithm")]
    pub algorithm: String,
    #[serde(default = "default_refresh_mode")]
    pub refresh_mode: String,
    #[serde(default)]
    pub full_refresh_every: u32,
    #[serde(default = "default_true")]
    pub only_on_update: bool,
    #[serde(default)]
    pub last_sent_by_target_ms: BTreeMap<String, i64>,
    #[serde(default)]
    pub last_content_key_by_target: BTreeMap<String, String>,
    #[serde(default)]
    pub partial_count_by_target: BTreeMap<String, u32>,
    #[serde(default)]
    pub last_failed_by_target_ms: BTreeMap<String, i64>,
    #[serde(default)]
    pub failure_count_by_target: BTreeMap<String, u32>,
    #[serde(default)]
    pub pending_targets: BTreeSet<String>,
    #[serde(default)]
    pub retry_after_by_target_ms: BTreeMap<String, i64>,
    #[serde(default)]
    pub checkpoint_version_by_target: BTreeMap<String, u64>,
    #[serde(default)]
    pub revision: u64,
}

fn default_algorithm() -> String {
    "floyd_steinberg".to_owned()
}

fn default_refresh_mode() -> String {
    "full".to_owned()
}

fn default_true() -> bool {
    true
}

/// Configuration patch submitted by UI / upsert callers (contains no runtime
/// checkpoint fields so stale edits can never wipe live delivery state).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MirrorRuleUpsert {
    pub id: String,
    pub kind: MirrorRuleKind,
    pub source_id: String,
    pub label: String,
    pub target_device_keys: Vec<String>,
    pub enabled: bool,
    pub min_interval_seconds: i64,
    #[serde(default)]
    pub max_interval_seconds: Option<i64>,
    #[serde(default)]
    pub watch_region: Option<WatchRegion>,
    pub privacy_filter: MirrorPrivacy,
    #[serde(default)]
    pub auto_contrast: bool,
    #[serde(default = "default_algorithm")]
    pub algorithm: String,
    #[serde(default = "default_refresh_mode")]
    pub refresh_mode: String,
    #[serde(default)]
    pub full_refresh_every: u32,
    #[serde(default = "default_true")]
    pub only_on_update: bool,
    /// Revision the editor originally opened; if `< existing.revision`,
    /// `enabled` is preserved from the newer committed state.
    #[serde(default)]
    pub base_revision: Option<u64>,
}

/// Failure backoff duration in milliseconds (`0 -> 0`, `1 -> 2m`, `2 -> 5m`, `3+ -> 15m`).
pub fn backoff_duration_ms(failure_count: u32) -> i64 {
    match failure_count {
        0 => 0,
        1 => 120_000,
        2 => 300_000,
        _ => 900_000,
    }
}

impl MirrorRule {
    pub fn normalized_min_ms(&self) -> i64 {
        self.min_interval_seconds
            .clamp(MIN_INTERVAL_SECONDS_FLOOR, MAX_INTERVAL_SECONDS_CEIL)
            * 1_000
    }

    /// Effective heartbeat interval in ms, guaranteed `>= normalized_min_ms()`.
    pub fn effective_heartbeat_ms(&self) -> Option<i64> {
        let max_sec = self.max_interval_seconds?;
        if max_sec < MIN_HEARTBEAT_SECONDS_FLOOR {
            return None;
        }
        let max_ms = max_sec.clamp(MIN_HEARTBEAT_SECONDS_FLOOR, MAX_INTERVAL_SECONDS_CEIL) * 1_000;
        Some(max_ms.max(self.normalized_min_ms()))
    }

    /// Timestamp when failure backoff expires for `target_key` (0 if none).
    pub fn backoff_ready_at_ms(&self, target_key: &str) -> i64 {
        let count = self
            .failure_count_by_target
            .get(target_key)
            .copied()
            .unwrap_or(0);
        let Some(last_fail) = self.last_failed_by_target_ms.get(target_key).copied() else {
            return 0;
        };
        if count == 0 || last_fail < 0 {
            return 0;
        }
        last_fail.saturating_add(backoff_duration_ms(count))
    }

    /// Timestamp when minimum cooldown expires for `target_key` (0 if never sent).
    pub fn cooldown_ready_at_ms(&self, target_key: &str) -> i64 {
        match self.last_sent_by_target_ms.get(target_key).copied() {
            Some(last) if last >= 0 => last.saturating_add(self.normalized_min_ms()),
            _ => 0,
        }
    }

    /// Earliest timestamp when `target_key` is eligible to admit a *new* event:
    /// `max(cooldown_ready_at, backoff_ready_at, retry_after)`.
    pub fn admission_eligible_at_ms(&self, target_key: &str) -> i64 {
        let cool = self.cooldown_ready_at_ms(target_key);
        let backoff = self.backoff_ready_at_ms(target_key);
        let retry = self
            .retry_after_by_target_ms
            .get(target_key)
            .copied()
            .unwrap_or(0);
        cool.max(backoff).max(retry)
    }

    /// Effective refresh mode: promotes first send (`last_sent == None`) and
    /// every `(full_refresh_every + 1)`-th send to `"full"`.
    pub fn effective_refresh_mode(&self, target_key: &str) -> &str {
        if self.refresh_mode == "full" {
            return "full";
        }
        if !self.last_sent_by_target_ms.contains_key(target_key) {
            return "full";
        }
        if self.full_refresh_every == 0 {
            return &self.refresh_mode;
        }
        let count = self
            .partial_count_by_target
            .get(target_key)
            .copied()
            .unwrap_or(0);
        if count >= self.full_refresh_every {
            "full"
        } else {
            &self.refresh_mode
        }
    }

    /// Earliest timestamp of *outstanding* work for `target_key` (pending
    /// demand, retry floor, backoff retry, or scheduled heartbeat), or `None`
    /// if `target_key` is idle with no scheduled work.
    ///
    /// Overdue timestamps (`<= now_ms`) are only returned when explicit pending
    /// work or an unblocked retry exists; overdue heartbeats when nothing is
    /// pending do not spin-loop once suppressed.
    pub fn outstanding_deadline_at_ms(&self, target_key: &str, now_ms: i64) -> Option<i64> {
        let backoff_at = self.backoff_ready_at_ms(target_key);
        let retry_at = self
            .retry_after_by_target_ms
            .get(target_key)
            .copied()
            .unwrap_or(0);
        let floor_at = backoff_at.max(retry_at);

        let mut soonest: Option<i64> = None;
        let mut consider = |ts: i64| {
            soonest = Some(match soonest {
                Some(prev) => prev.min(ts),
                None => ts,
            });
        };

        if self.pending_targets.contains(target_key) {
            consider(self.cooldown_ready_at_ms(target_key).max(floor_at));
        } else if floor_at > now_ms {
            // Backoff or bounded invalid-frame retry still in the future.
            consider(floor_at);
        } else if retry_at > 0 && retry_at <= now_ms {
            // Explicit deferred retry is now due.
            consider(retry_at);
        }

        if let Some(hb_ms) = self.effective_heartbeat_ms() {
            if let Some(last_sent) = self.last_sent_by_target_ms.get(target_key).copied() {
                if last_sent >= 0 {
                    let hb_at = last_sent.saturating_add(hb_ms).max(floor_at);
                    // Only schedule future heartbeats or heartbeats gated by future backoff.
                    if hb_at > now_ms {
                        consider(hb_at);
                    }
                }
            }
        }

        soonest
    }
}

/// Active delivery claim authorizing one `(rule_id, target_key)` attempt.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MirrorClaim {
    pub attempt_id: u64,
    pub rule_id: String,
    pub target_key: String,
    pub rule_revision: u64,
    pub policy_generation: u64,
    pub board_generation: u64,
    pub source_seq: u64,
    pub checkpoint_version: u64,
    pub claimed_at_ms: i64,
    pub expires_at_ms: i64,
}

/// Compact wake projection written at the top of the single versioned commit
/// document so Kotlin `NotificationMirrorService` and `MirrorJobScheduler` can
/// stream just this header without parsing or duplicating rule math.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WakeupPlan {
    pub schema_version: u32,
    pub state_generation: u64,
    pub has_enabled_rules: bool,
    pub notifications_enabled: bool,
    pub widgets_enabled: bool,
    /// Earliest timestamp (`epoch ms`) of **outstanding work** (pending target,
    /// future backoff/retry, or future heartbeat), or `None` when idle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_global_wake_at_ms: Option<i64>,
    /// Earliest timestamp (`epoch ms`) when a **new notification event** for
    /// each interested package (direct notification rules + layout rules) is
    /// eligible for admission (`0` or `<= now_ms` means admit immediately!).
    #[serde(default)]
    pub package_eligibility_at_ms: BTreeMap<String, i64>,
}

/// Authoritative mirror state persisted alongside its projected [`WakeupPlan`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MirrorState {
    pub state_generation: u64,
    pub next_config_generation: u64,
    pub next_attempt_id: u64,
    pub policy: MirrorPolicy,
    #[serde(default)]
    pub board_generations: BTreeMap<String, u64>,
    #[serde(default)]
    pub board_notification_packages: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub package_sequences: BTreeMap<String, u64>,
    #[serde(default)]
    pub rules: BTreeMap<String, MirrorRule>,
    #[serde(default)]
    pub active_claims: BTreeMap<String, MirrorClaim>,
    #[serde(default)]
    pub legacy_migrated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair_status: Option<String>,
}

impl Default for MirrorState {
    fn default() -> Self {
        Self {
            state_generation: 0,
            next_config_generation: 1,
            next_attempt_id: 1,
            policy: MirrorPolicy::default(),
            board_generations: BTreeMap::new(),
            board_notification_packages: BTreeMap::new(),
            package_sequences: BTreeMap::new(),
            rules: BTreeMap::new(),
            active_claims: BTreeMap::new(),
            legacy_migrated: false,
            repair_status: None,
        }
    }
}

/// Single versioned on-disk document combining the streaming-readable
/// [`WakeupPlan`] header with the authoritative [`MirrorState`].
///
/// Field ordering is intentional: `schemaVersion`, `stateGeneration`, and
/// `wakePlan` appear BEFORE `state` so Kotlin's streaming `JsonReader` can read
/// the plan and skip `state` in O(plan size).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommittedMirrorDocument {
    pub schema_version: u32,
    pub state_generation: u64,
    pub wake_plan: WakeupPlan,
    pub state: MirrorState,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MirrorError {
    UnsupportedSchema(u32),
    CorruptDocument(String),
    PolicyClosed(String),
    RuleNotFound(String),
    StaleClaim(String),
    AlreadyClaimed(String),
    InvalidArgument(String),
}

impl std::fmt::Display for MirrorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedSchema(v) => write!(f, "unsupported mirror schema version {v}"),
            Self::CorruptDocument(msg) => write!(f, "corrupt mirror document: {msg}"),
            Self::PolicyClosed(msg) => write!(f, "mirror policy closed: {msg}"),
            Self::RuleNotFound(id) => write!(f, "mirror rule not found: {id}"),
            Self::StaleClaim(msg) => write!(f, "stale mirror claim: {msg}"),
            Self::AlreadyClaimed(msg) => write!(f, "mirror target already claimed: {msg}"),
            Self::InvalidArgument(msg) => write!(f, "invalid argument: {msg}"),
        }
    }
}

impl std::error::Error for MirrorError {}

fn claim_key(rule_id: &str, target_key: &str) -> String {
    format!("{rule_id}\u{0}{target_key}")
}

fn dedup_non_empty(keys: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(keys.len());
    for k in keys {
        if !k.is_empty() && seen.insert(k.clone()) {
            out.push(k.clone());
        }
    }
    out
}

impl MirrorState {
    fn bump_state_generation(&mut self) {
        self.state_generation = self.state_generation.saturating_add(1);
    }

    fn alloc_config_generation(&mut self) -> u64 {
        let rev = self.next_config_generation.max(1);
        self.next_config_generation = rev.saturating_add(1);
        rev
    }

    fn rule_interested_packages(&self, rule: &MirrorRule) -> Vec<String> {
        match rule.kind {
            MirrorRuleKind::Notification => {
                if self.policy.notifications_enabled && !rule.source_id.is_empty() {
                    vec![rule.source_id.clone()]
                } else {
                    Vec::new()
                }
            }
            MirrorRuleKind::Layout => {
                if self.policy.widgets_enabled && self.policy.notifications_enabled {
                    self.board_notification_packages
                        .get(&rule.source_id)
                        .cloned()
                        .unwrap_or_default()
                } else {
                    Vec::new()
                }
            }
            MirrorRuleKind::Widget => Vec::new(),
        }
    }

    fn rule_allowed_by_policy(&self, rule: &MirrorRule) -> bool {
        if self.policy.fail_closed {
            return false;
        }
        match rule.kind {
            MirrorRuleKind::Notification => self.policy.notifications_enabled,
            MirrorRuleKind::Widget | MirrorRuleKind::Layout => self.policy.widgets_enabled,
        }
    }

    fn rule_source_seq(&self, rule: &MirrorRule) -> u64 {
        match rule.kind {
            MirrorRuleKind::Notification => self
                .package_sequences
                .get(&rule.source_id)
                .copied()
                .unwrap_or(0),
            MirrorRuleKind::Layout => self
                .board_notification_packages
                .get(&rule.source_id)
                .map(|pkgs| {
                    pkgs.iter()
                        .filter_map(|p| self.package_sequences.get(p).copied())
                        .max()
                        .unwrap_or(0)
                })
                .unwrap_or(0),
            MirrorRuleKind::Widget => 0,
        }
    }

    /// Projects the deterministic [`WakeupPlan`] at `now_ms`.
    ///
    /// Strictly separates:
    /// - `package_eligibility_at_ms`: earliest admission time for a *new* event
    ///   across each package's enabled targets.
    /// - `next_global_wake_at_ms`: earliest *outstanding* deadline (pending
    ///   work, future backoff/retry, or future heartbeat).
    pub fn project_wake_plan(&self, now_ms: i64) -> WakeupPlan {
        let mut has_enabled_rules = false;
        let mut next_global: Option<i64> = None;
        let mut pkg_elig: BTreeMap<String, i64> = BTreeMap::new();

        for rule in self.rules.values() {
            if !rule.enabled || rule.target_device_keys.is_empty() {
                continue;
            }
            if !self.rule_allowed_by_policy(rule) {
                continue;
            }
            has_enabled_rules = true;

            let pkgs = self.rule_interested_packages(rule);
            for target in &rule.target_device_keys {
                if !pkgs.is_empty() {
                    let elig = rule.admission_eligible_at_ms(target);
                    for pkg in &pkgs {
                        pkg_elig
                            .entry(pkg.clone())
                            .and_modify(|cur| {
                                if elig < *cur {
                                    *cur = elig;
                                }
                            })
                            .or_insert(elig);
                    }
                }
                if let Some(deadline) = rule.outstanding_deadline_at_ms(target, now_ms) {
                    next_global = Some(match next_global {
                        Some(cur) => cur.min(deadline),
                        None => deadline,
                    });
                }
            }
        }

        WakeupPlan {
            schema_version: MIRROR_SCHEMA_VERSION,
            state_generation: self.state_generation,
            has_enabled_rules,
            notifications_enabled: !self.policy.fail_closed && self.policy.notifications_enabled,
            widgets_enabled: !self.policy.fail_closed && self.policy.widgets_enabled,
            next_global_wake_at_ms: next_global,
            package_eligibility_at_ms: pkg_elig,
        }
    }

    /// Builds a [`CommittedMirrorDocument`] snapshot at `now_ms`.
    pub fn to_committed_document(&self, now_ms: i64) -> CommittedMirrorDocument {
        CommittedMirrorDocument {
            schema_version: MIRROR_SCHEMA_VERSION,
            state_generation: self.state_generation,
            wake_plan: self.project_wake_plan(now_ms),
            state: self.clone(),
        }
    }

    /// Parses and validates a committed on-disk document.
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
        let doc: CommittedMirrorDocument =
            serde_json::from_value(v).map_err(|e| MirrorError::CorruptDocument(e.to_string()))?;
        if doc.state.next_config_generation == 0 {
            return Err(MirrorError::CorruptDocument(
                "invalid nextConfigGeneration 0".to_owned(),
            ));
        }
        Ok(doc)
    }

    /// Imports legacy `SharedPreferences` rules and policy JSON **once**.
    ///
    /// - If already migrated (`self.legacy_migrated`), does nothing so deleted
    ///   rules are never resurrected.
    /// - Pristine install (`None`/empty legacy keys) uses default enabled/full
    ///   policy.
    /// - Malformed or ambiguous legacy policy (e.g., `{}` missing explicit
    ///   fields or invalid JSON) **fails closed** while preserving recoverable
    ///   rules and recording `repair_status`.
    pub fn import_legacy_once(
        &mut self,
        legacy_rules_json: Option<&str>,
        legacy_policy_json: Option<&str>,
    ) {
        if self.legacy_migrated {
            return;
        }
        let mut repair_notes: Vec<String> = Vec::new();

        // Parse legacy policy strictly: empty/None is pristine first-use;
        // present-but-malformed or missing required keys fails closed!
        match legacy_policy_json.map(str::trim) {
            None | Some("") => {
                self.policy = MirrorPolicy::default();
            }
            Some(raw) => match parse_legacy_policy_strict(raw) {
                Ok(p) => {
                    self.policy = p;
                }
                Err(reason) => {
                    self.policy = MirrorPolicy::closed(self.policy.policy_generation.max(1));
                    repair_notes.push(format!("policy_fail_closed: {reason}"));
                }
            },
        }

        // Parse legacy rules array (preserving per-target checkpoints).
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
        self.bump_state_generation();
    }

    /// Upserts configuration fields while preserving live runtime checkpoints
    /// and never reusing a previous `revision` across edits or delete/recreate.
    pub fn upsert_rule(&mut self, input: MirrorRuleUpsert) -> Result<MirrorRule, MirrorError> {
        if input.id.is_empty() || input.source_id.is_empty() {
            return Err(MirrorError::InvalidArgument(
                "rule id and sourceId must be non-empty".to_owned(),
            ));
        }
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
        let new_rev = self.alloc_config_generation();

        let next = if let Some(prev) = self.rules.get(&input.id) {
            let valid: BTreeSet<&str> = targets.iter().map(String::as_str).collect();
            let stale_edit = input.base_revision.is_some_and(|b| b < prev.revision);
            MirrorRule {
                id: prev.id.clone(),
                kind: input.kind,
                source_id: input.source_id,
                label: input.label,
                target_device_keys: targets.clone(),
                enabled: if stale_edit {
                    prev.enabled
                } else {
                    input.enabled
                },
                min_interval_seconds: min_sec,
                max_interval_seconds: max_sec,
                watch_region: watch,
                privacy_filter: input.privacy_filter,
                auto_contrast: input.auto_contrast,
                algorithm: input.algorithm,
                refresh_mode: input.refresh_mode,
                full_refresh_every: input.full_refresh_every.min(100),
                only_on_update: input.only_on_update,
                last_sent_by_target_ms: prev
                    .last_sent_by_target_ms
                    .iter()
                    .filter(|(k, _)| valid.contains(k.as_str()))
                    .map(|(k, &v)| (k.clone(), v))
                    .collect(),
                last_content_key_by_target: prev
                    .last_content_key_by_target
                    .iter()
                    .filter(|(k, _)| valid.contains(k.as_str()))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
                partial_count_by_target: prev
                    .partial_count_by_target
                    .iter()
                    .filter(|(k, _)| valid.contains(k.as_str()))
                    .map(|(k, &v)| (k.clone(), v))
                    .collect(),
                last_failed_by_target_ms: prev
                    .last_failed_by_target_ms
                    .iter()
                    .filter(|(k, _)| valid.contains(k.as_str()))
                    .map(|(k, &v)| (k.clone(), v))
                    .collect(),
                failure_count_by_target: prev
                    .failure_count_by_target
                    .iter()
                    .filter(|(k, _)| valid.contains(k.as_str()))
                    .map(|(k, &v)| (k.clone(), v))
                    .collect(),
                pending_targets: prev
                    .pending_targets
                    .iter()
                    .filter(|k| valid.contains(k.as_str()))
                    .cloned()
                    .collect(),
                retry_after_by_target_ms: prev
                    .retry_after_by_target_ms
                    .iter()
                    .filter(|(k, _)| valid.contains(k.as_str()))
                    .map(|(k, &v)| (k.clone(), v))
                    .collect(),
                checkpoint_version_by_target: prev
                    .checkpoint_version_by_target
                    .iter()
                    .filter(|(k, _)| valid.contains(k.as_str()))
                    .map(|(k, &v)| (k.clone(), v))
                    .collect(),
                revision: new_rev,
            }
        } else {
            MirrorRule {
                id: input.id.clone(),
                kind: input.kind,
                source_id: input.source_id,
                label: input.label,
                target_device_keys: targets,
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
                checkpoint_version_by_target: BTreeMap::new(),
                revision: new_rev,
            }
        };

        self.rules.insert(next.id.clone(), next.clone());
        self.bump_state_generation();
        Ok(next)
    }

    pub fn set_rule_enabled(&mut self, id: &str, enabled: bool) -> Result<(), MirrorError> {
        if !self.rules.contains_key(id) {
            return Err(MirrorError::RuleNotFound(id.to_owned()));
        }
        let new_rev = self.alloc_config_generation();
        if let Some(rule) = self.rules.get_mut(id) {
            rule.enabled = enabled;
            rule.revision = new_rev;
        }
        self.bump_state_generation();
        Ok(())
    }

    pub fn remove_rule(&mut self, id: &str) {
        if self.rules.remove(id).is_some() {
            self.active_claims.retain(|_, c| c.rule_id != id);
            self.bump_state_generation();
        }
    }

    pub fn set_policy(
        &mut self,
        notifications_enabled: bool,
        widgets_enabled: bool,
        privacy_filter: MirrorPrivacy,
    ) -> MirrorPolicy {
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
        self.policy.clone()
    }

    /// Updates a layout board's generation and its referenced notification
    /// packages (invalidating any in-flight claims for layouts on that board).
    pub fn update_board_metadata(
        &mut self,
        board_id: &str,
        notification_packages: Vec<String>,
    ) -> u64 {
        let next_gen = self
            .board_generations
            .get(board_id)
            .copied()
            .unwrap_or(0)
            .saturating_add(1);
        self.board_generations.insert(board_id.to_owned(), next_gen);
        let pkgs = dedup_non_empty(&notification_packages);
        if pkgs.is_empty() {
            self.board_notification_packages.remove(board_id);
        } else {
            self.board_notification_packages
                .insert(board_id.to_owned(), pkgs);
        }
        self.bump_state_generation();
        next_gen
    }

    /// Records a new notification event for `package_name` (idempotent sequence
    /// bump) and marks all targets of interested enabled rules pending so
    /// demand survives handoff, cooldowns, and in-flight sends.
    pub fn record_package_event(&mut self, package_name: &str) -> u64 {
        let next_seq = self
            .package_sequences
            .get(package_name)
            .copied()
            .unwrap_or(0)
            .saturating_add(1);
        self.package_sequences
            .insert(package_name.to_owned(), next_seq);

        let interested_ids: Vec<String> = self
            .rules
            .values()
            .filter(|r| {
                r.enabled
                    && self
                        .rule_interested_packages(r)
                        .iter()
                        .any(|p| p == package_name)
            })
            .map(|r| r.id.clone())
            .collect();

        for id in interested_ids {
            if let Some(rule) = self.rules.get_mut(&id) {
                for target in &rule.target_device_keys {
                    rule.pending_targets.insert(target.clone());
                }
            }
        }
        self.bump_state_generation();
        next_seq
    }

    pub fn mark_pending(&mut self, id: &str, targets: &[String]) {
        let mut changed = false;
        if let Some(rule) = self.rules.get_mut(id) {
            if rule.enabled {
                for t in targets {
                    if rule.target_device_keys.contains(t) && rule.pending_targets.insert(t.clone())
                    {
                        changed = true;
                    }
                }
            }
        }
        if changed {
            self.bump_state_generation();
        }
    }

    pub fn clear_pending(
        &mut self,
        id: &str,
        target_key: &str,
        expected_revision: Option<u64>,
        expected_source_seq: Option<u64>,
    ) {
        let current_seq = self
            .rules
            .get(id)
            .map(|r| self.rule_source_seq(r))
            .unwrap_or(0);
        let mut changed = false;
        if let Some(rule) = self.rules.get_mut(id) {
            if expected_revision.is_some_and(|exp| rule.revision != exp) {
                return;
            }
            if expected_source_seq.is_some_and(|exp| current_seq != exp) {
                return;
            }
            if rule.pending_targets.remove(target_key) {
                changed = true;
            }
        }
        if changed {
            self.bump_state_generation();
        }
    }

    /// Atomically claims one `(rule_id, target_key)` delivery attempt, capturing
    /// its current `(rule_revision, policy_generation, board_generation,
    /// source_seq, checkpoint_version)`.
    pub fn claim_attempt(
        &mut self,
        rule_id: &str,
        target_key: &str,
        now_ms: i64,
        claim_ttl_ms: i64,
    ) -> Result<MirrorClaim, MirrorError> {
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
        let board_gen = if rule.kind == MirrorRuleKind::Layout {
            self.board_generations
                .get(&rule.source_id)
                .copied()
                .unwrap_or(0)
        } else {
            0
        };
        let source_seq = self.rule_source_seq(rule);
        let checkpoint_ver = rule
            .checkpoint_version_by_target
            .get(target_key)
            .copied()
            .unwrap_or(0);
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
        };
        self.active_claims.insert(key, claim.clone());
        self.bump_state_generation();
        Ok(claim)
    }

    /// Validates an active claim right before transport admission.
    /// Rejects stale rule revisions (including delete+recreate), policy
    /// generations, board generations, or superseded checkpoints.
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
        if rule.revision != claim.rule_revision {
            return Err(MirrorError::StaleClaim(format!(
                "rule revision changed ({} -> {})",
                claim.rule_revision, rule.revision
            )));
        }
        if self.policy.policy_generation != claim.policy_generation {
            return Err(MirrorError::StaleClaim(format!(
                "policy generation changed ({} -> {})",
                claim.policy_generation, self.policy.policy_generation
            )));
        }
        if rule.kind == MirrorRuleKind::Layout {
            let cur_board_gen = self
                .board_generations
                .get(&rule.source_id)
                .copied()
                .unwrap_or(0);
            if cur_board_gen != claim.board_generation {
                return Err(MirrorError::StaleClaim(format!(
                    "board generation changed ({} -> {})",
                    claim.board_generation, cur_board_gen
                )));
            }
        }
        let cur_cp = rule
            .checkpoint_version_by_target
            .get(&claim.target_key)
            .copied()
            .unwrap_or(0);
        if cur_cp != claim.checkpoint_version {
            return Err(MirrorError::StaleClaim(format!(
                "checkpoint version changed ({} -> {})",
                claim.checkpoint_version, cur_cp
            )));
        }
        Ok(claim)
    }

    /// Commits a successful delivery for `attempt_id`.
    ///
    /// Rejects stale claims; clears `pending_targets` for the target ONLY when
    /// no newer `source_seq` arrived after the claim was captured (so a stale
    /// attempt can never acknowledge newer demand).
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
            let next_cp = claim.checkpoint_version.saturating_add(1);
            rule.checkpoint_version_by_target
                .insert(claim.target_key.clone(), next_cp);
            if current_seq == claim.source_seq {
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

    /// Defers `attempt_id` with a bounded retry floor (e.g., 5 s after an
    /// invalid/transparent frame), preserving the last good checkpoint.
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

    /// Releases an active claim without changing checkpoints (e.g., cancelled,
    /// busy, or skipped unchanged).
    pub fn release_claim(&mut self, attempt_id: u64) -> bool {
        let before = self.active_claims.len();
        self.active_claims.retain(|_, c| c.attempt_id != attempt_id);
        let removed = self.active_claims.len() != before;
        if removed {
            self.bump_state_generation();
        }
        removed
    }

    /// Compatibility checkpoint recorder for callers without a claim (still
    /// enforces `expected_revision` and monotonic timestamp, never re-enables).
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
        let Some(obj) = item.as_object() else {
            continue;
        };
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
            continue;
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

        out.push(MirrorRule {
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
            checkpoint_version_by_target: BTreeMap::new(),
            revision: rev,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_rule(id: &str, pkg: &str, targets: &[&str], min_sec: i64) -> MirrorRuleUpsert {
        MirrorRuleUpsert {
            id: id.to_owned(),
            kind: MirrorRuleKind::Notification,
            source_id: pkg.to_owned(),
            label: "Dexcom".to_owned(),
            target_device_keys: targets.iter().map(|s| (*s).to_owned()).collect(),
            enabled: true,
            min_interval_seconds: min_sec,
            max_interval_seconds: None,
            watch_region: None,
            privacy_filter: MirrorPrivacy::Full,
            auto_contrast: false,
            algorithm: "floyd_steinberg".to_owned(),
            refresh_mode: "fast".to_owned(),
            full_refresh_every: 5,
            only_on_update: true,
            base_revision: None,
        }
    }

    #[test]
    fn eligibility_and_global_deadline_stay_separate() {
        // OD-145 AC #3 exact timeline:
        // At t=0, A sends with 60s minimum; B is pending until t=300_000 (e.g.
        // backed off or cooling until 300s). Global deadline is 300_000, while
        // package admission eligibility is 60_000 so a new post at t=75_000
        // admits A immediately!
        let mut st = MirrorState::default();
        st.upsert_rule(sample_rule("r1", "com.dexcom.g7", &["A", "B"], 60))
            .unwrap();
        // Claimed send at t=0 -> cooldown_ready_at(A) = 60_000 (verifies t=0 is stored, not treated as absent).
        let c0 = st.claim_attempt("r1", "A", 0, 60_000).unwrap();
        st.complete_claim_sent(c0.attempt_id, 0, Some("s1".into()), true)
            .unwrap();
        assert_eq!(st.rules["r1"].last_sent_by_target_ms.get("A"), Some(&0));
        // B failed twice at t=0 -> backoff = 300_000, and B is pending.
        st.record_failed_direct("r1", "B", 0, None);
        st.record_failed_direct("r1", "B", 0, None);
        st.mark_pending("r1", &["B".to_owned()]);

        let plan_t10 = st.project_wake_plan(10_000);
        assert_eq!(plan_t10.next_global_wake_at_ms, Some(300_000));
        assert_eq!(
            plan_t10.package_eligibility_at_ms.get("com.dexcom.g7"),
            Some(&60_000)
        );
        // At t=30s a new post sees 60_000 > 30_000 -> delay 30s.
        let elig = plan_t10.package_eligibility_at_ms["com.dexcom.g7"];
        assert_eq!((elig - 30_000).max(0), 30_000);
        // At t=75s a new post sees 60_000 <= 75_000 -> delay 0 (admit A immediately!).
        assert_eq!((elig - 75_000).max(0), 0);
    }

    #[test]
    fn heartbeat_min_max_conflict_retry_floors_and_overdue_work() {
        let mut st = MirrorState::default();
        let mut up = sample_rule("r1", "com.dexcom.g7", &["A"], 900);
        up.max_interval_seconds = Some(300); // incompatible < min (900s)
        let r = st.upsert_rule(up).unwrap();
        assert_eq!(r.max_interval_seconds, Some(900));
        assert_eq!(r.effective_heartbeat_ms(), Some(900_000));

        // Send at t=1_000 -> heartbeat due at 901_000, NOT 301_000.
        st.record_sent_direct("r1", "A", 1_000, Some("s1".into()), true, None);
        let plan_301 = st.project_wake_plan(301_000);
        assert_eq!(plan_301.next_global_wake_at_ms, Some(901_000));

        // Overdue heartbeat at t=950_000 with no pending demand does NOT spin-loop.
        let plan_950 = st.project_wake_plan(950_000);
        assert_eq!(plan_950.next_global_wake_at_ms, None);

        // Overdue heartbeat blocked by failure backoff at t=950_000 waits for backoff (950_000 + 120_000).
        st.record_failed_direct("r1", "A", 950_000, None);
        let plan_backoff = st.project_wake_plan(950_000);
        assert_eq!(plan_backoff.next_global_wake_at_ms, Some(1_070_000));

        // Deferred 5s retry floor after invalid frame participates in WakeupPlan.
        let claim = st.claim_attempt("r1", "A", 1_080_000, 60_000).unwrap();
        st.complete_claim_deferred(claim.attempt_id, 1_080_000, 5_000)
            .unwrap();
        let plan_retry = st.project_wake_plan(1_080_000);
        assert_eq!(plan_retry.next_global_wake_at_ms, Some(1_085_000));
        // Overdue deferred retry at t=1_090_000 stays scheduled (never silently dropped).
        let plan_overdue_retry = st.project_wake_plan(1_090_000);
        assert_eq!(plan_overdue_retry.next_global_wake_at_ms, Some(1_085_000));
    }

    #[test]
    fn stale_claims_delete_recreate_board_policy_and_newer_demand() {
        let mut st = MirrorState::default();
        let r1 = st
            .upsert_rule(MirrorRuleUpsert {
                kind: MirrorRuleKind::Layout,
                source_id: "board-1".to_owned(),
                ..sample_rule("layout:board-1", "board-1", &["A"], 60)
            })
            .unwrap();
        st.update_board_metadata("board-1", vec!["com.dexcom.g7".to_owned()]);
        // Layout package is indexed in package_eligibility_at_ms!
        assert!(st
            .project_wake_plan(100)
            .package_eligibility_at_ms
            .contains_key("com.dexcom.g7"));

        let claim = st
            .claim_attempt("layout:board-1", "A", 1_000, 60_000)
            .unwrap();
        // Board edit invalidates active claim!
        st.update_board_metadata("board-1", vec![]);
        assert!(matches!(
            st.validate_claim(claim.attempt_id, 1_500),
            Err(MirrorError::StaleClaim(_))
        ));
        st.release_claim(claim.attempt_id);

        // Policy change invalidates active claim!
        let claim2 = st
            .claim_attempt("layout:board-1", "A", 2_000, 60_000)
            .unwrap();
        st.set_policy(true, true, MirrorPrivacy::Icon);
        assert!(matches!(
            st.validate_claim(claim2.attempt_id, 2_500),
            Err(MirrorError::StaleClaim(_))
        ));
        st.release_claim(claim2.attempt_id);

        // Delete & recreate with same ID NEVER reuses previous revision!
        let claim3 = st
            .claim_attempt("layout:board-1", "A", 3_000, 60_000)
            .unwrap();
        st.remove_rule("layout:board-1");
        let recreated = st
            .upsert_rule(MirrorRuleUpsert {
                kind: MirrorRuleKind::Layout,
                source_id: "board-1".to_owned(),
                ..sample_rule("layout:board-1", "board-1", &["A"], 60)
            })
            .unwrap();
        assert!(recreated.revision > r1.revision);
        assert!(matches!(
            st.validate_claim(claim3.attempt_id, 3_500),
            Err(MirrorError::StaleClaim(_))
        ));

        // Newer demand arriving during upload is NOT acknowledged by older attempt!
        st.upsert_rule(sample_rule("n1", "com.dexcom.g7", &["A"], 60))
            .unwrap();
        st.record_package_event("com.dexcom.g7");
        let c_upload = st.claim_attempt("n1", "A", 10_000, 60_000).unwrap();
        // Fresh event arrives mid-upload!
        st.record_package_event("com.dexcom.g7");
        st.complete_claim_sent(c_upload.attempt_id, 11_000, Some("sig1".into()), true)
            .unwrap();
        // Target A MUST remain pending for the newer sequence!
        assert!(st.rules["n1"].pending_targets.contains("A"));
    }

    #[test]
    fn legacy_import_fails_closed_on_ambiguous_policy_and_runs_once() {
        // Syntactically valid empty {} policy is ambiguous -> must fail closed!
        let mut st = MirrorState::default();
        st.import_legacy_once(
            Some(r#"[{"id":"n1","kind":"notification","sourceId":"com.dexcom.g7","targetDeviceKeys":["A"],"enabled":true}]"#),
            Some("{}"),
        );
        assert!(st.policy.fail_closed);
        assert!(!st.policy.notifications_enabled);
        assert!(!st.policy.widgets_enabled);
        assert_eq!(st.policy.privacy_filter, MirrorPrivacy::Icon);
        assert!(st.repair_status.is_some());
        // Recoverable rule preserved, but WakeupPlan admits nothing while closed.
        assert!(st.rules.contains_key("n1"));
        assert!(!st.project_wake_plan(1000).has_enabled_rules);

        // Delete rule and call import_legacy_once again -> NEVER resurrects legacy rule!
        st.remove_rule("n1");
        st.import_legacy_once(
            Some(r#"[{"id":"n1","kind":"notification","sourceId":"com.dexcom.g7","targetDeviceKeys":["A"],"enabled":true}]"#),
            Some(r#"{"notificationsEnabled":true,"widgetsEnabled":true,"privacyFilter":"full"}"#),
        );
        assert!(!st.rules.contains_key("n1"));
    }
}
