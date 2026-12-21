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

use crate::mirror_kernel::{
    admission_eligible_at_ms_for, backoff_ready_at_ms_for, compute_repaired_next_event_seq,
    cooldown_ready_at_ms_for, effective_heartbeat_ms_for, inbox_entry_should_accept,
    inbox_rescan_should_accept, is_heartbeat_due_for, next_heartbeat_at_ms_for,
    normalized_min_ms_for, outstanding_deadline_at_ms_for, resolved_heartbeat_anchor_on_unchanged,
    should_clear_pending_on_complete_seq, ClaimFenceMismatch, ClaimFenceTuple,
    MAX_INTERVAL_SECONDS_CEIL, MIN_HEARTBEAT_SECONDS_FLOOR, MIN_INTERVAL_SECONDS_FLOOR,
};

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
    pub heartbeat_resolved_at_by_target_ms: BTreeMap<String, i64>,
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
    /// Expected current revision when updating an existing rule, or `None` when
    /// creating a new rule. Mismatches (stale edits, concurrent creates, or
    /// updates targeting a deleted rule) are rejected with [`MirrorError::Conflict`].
    #[serde(default)]
    pub base_revision: Option<u64>,
}

impl MirrorRule {
    pub fn normalized_min_ms(&self) -> i64 {
        normalized_min_ms_for(self.min_interval_seconds)
    }

    /// Effective heartbeat interval in ms, guaranteed `>= normalized_min_ms()`.
    pub fn effective_heartbeat_ms(&self) -> Option<i64> {
        effective_heartbeat_ms_for(self.min_interval_seconds, self.max_interval_seconds)
    }

    /// Timestamp when failure backoff expires for `target_key` (0 if none).
    pub fn backoff_ready_at_ms(&self, target_key: &str) -> i64 {
        let count = self
            .failure_count_by_target
            .get(target_key)
            .copied()
            .unwrap_or(0);
        let last_fail = self.last_failed_by_target_ms.get(target_key).copied();
        backoff_ready_at_ms_for(count, last_fail)
    }

    /// Timestamp when minimum cooldown expires for `target_key` (0 if never sent).
    pub fn cooldown_ready_at_ms(&self, target_key: &str) -> i64 {
        cooldown_ready_at_ms_for(
            self.min_interval_seconds,
            self.last_sent_by_target_ms.get(target_key).copied(),
        )
    }

    /// Earliest timestamp when `target_key` is eligible to admit a *new* event:
    /// `max(cooldown_ready_at, backoff_ready_at, retry_after)`.
    pub fn admission_eligible_at_ms(&self, target_key: &str) -> i64 {
        let retry = self
            .retry_after_by_target_ms
            .get(target_key)
            .copied()
            .unwrap_or(0);
        admission_eligible_at_ms_for(
            self.min_interval_seconds,
            self.last_sent_by_target_ms.get(target_key).copied(),
            self.failure_count_by_target
                .get(target_key)
                .copied()
                .unwrap_or(0),
            self.last_failed_by_target_ms.get(target_key).copied(),
            retry,
        )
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

    /// Timestamp when the next heartbeat is due for `target_key`, anchored at
    /// `max(last_sent, last_heartbeat_resolved)` once the target has sent at
    /// least once.
    pub fn next_heartbeat_at_ms(&self, target_key: &str) -> Option<i64> {
        next_heartbeat_at_ms_for(
            self.min_interval_seconds,
            self.max_interval_seconds,
            self.last_sent_by_target_ms.get(target_key).copied(),
            self.heartbeat_resolved_at_by_target_ms
                .get(target_key)
                .copied(),
        )
    }

    pub fn is_heartbeat_due(&self, target_key: &str, now_ms: i64) -> bool {
        is_heartbeat_due_for(
            self.min_interval_seconds,
            self.max_interval_seconds,
            self.last_sent_by_target_ms.get(target_key).copied(),
            self.heartbeat_resolved_at_by_target_ms
                .get(target_key)
                .copied(),
            now_ms,
        )
    }

    /// Earliest timestamp of *outstanding* work for `target_key` (pending
    /// demand, retry floor, backoff retry, or scheduled/due heartbeat), or
    /// `None` if `target_key` is idle with no scheduled work.
    ///
    /// Due heartbeats (`hb_at <= now_ms`) stay outstanding until acknowledged
    /// via send, failure backoff, explicit deferral, or claim-checked
    /// unchanged/missing-source resolution.
    pub fn outstanding_deadline_at_ms(&self, target_key: &str, now_ms: i64) -> Option<i64> {
        outstanding_deadline_at_ms_for(
            self.min_interval_seconds,
            self.max_interval_seconds,
            self.last_sent_by_target_ms.get(target_key).copied(),
            self.heartbeat_resolved_at_by_target_ms
                .get(target_key)
                .copied(),
            self.failure_count_by_target
                .get(target_key)
                .copied()
                .unwrap_or(0),
            self.last_failed_by_target_ms.get(target_key).copied(),
            self.retry_after_by_target_ms
                .get(target_key)
                .copied()
                .unwrap_or(0),
            self.pending_targets.contains(target_key),
            now_ms,
        )
    }
}

/// Atomically persisted layout board definition + derived metadata.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MirrorBoardRecord {
    pub generation: u64,
    pub board_json: serde_json::Value,
    #[serde(default)]
    pub notification_packages: Vec<String>,
}

/// Active delivery claim authorizing one `(rule_id, target_key)` attempt.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
    #[serde(default)]
    pub heartbeat_due: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_heartbeat_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_json: Option<serde_json::Value>,
}

/// Compact wake projection written at the top of the single versioned commit
/// document so Kotlin `NotificationMirrorService` and `MirrorJobScheduler` can
/// stream just this header without parsing or duplicating rule math.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
    /// Deduplicated, sorted target device keys referenced by currently enabled,
    /// policy-allowed rules (`OD-142` CDM standby-notification evaluation).
    #[serde(default)]
    pub enabled_target_keys: Vec<String>,
    /// Normalized watch-region bounding rect per package ONLY when every
    /// enabled, policy-allowed rule interested in that package is a direct
    /// notification rule with an explicit `watch_region`. Omitted (fail-open)
    /// whenever any layout rule or full-frame notification rule also watches
    /// the package, so Kotlin's pre-filter can never suppress a needed wake.
    #[serde(default)]
    pub package_watch_regions: BTreeMap<String, WatchRegion>,
}

/// Authoritative mirror state persisted alongside its projected [`WakeupPlan`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MirrorState {
    pub state_generation: u64,
    pub next_config_generation: u64,
    pub next_attempt_id: u64,
    #[serde(default = "default_event_seq")]
    pub next_event_seq: u64,
    pub policy: MirrorPolicy,
    #[serde(default)]
    pub boards: BTreeMap<String, MirrorBoardRecord>,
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
    #[serde(default)]
    pub layouts_migrated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported_inbox_epoch: Option<String>,
    #[serde(default)]
    pub imported_package_events: BTreeMap<String, u64>,
    #[serde(default)]
    pub imported_rescan_event: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair_status: Option<String>,
}

/// One package change entry read from the native Android durable demand inbox
/// (`OD-146`). Contains only identifiers and monotonic event numbers.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DemandInboxEntry {
    pub package_name: String,
    #[serde(default = "default_change_kind")]
    pub change_kind: String,
    pub event_number: u64,
}

fn default_change_kind() -> String {
    "updated".to_owned()
}

fn default_event_seq() -> u64 {
    1
}

impl Default for MirrorState {
    fn default() -> Self {
        Self {
            state_generation: 0,
            next_config_generation: 1,
            next_attempt_id: 1,
            next_event_seq: 1,
            policy: MirrorPolicy::default(),
            boards: BTreeMap::new(),
            board_generations: BTreeMap::new(),
            board_notification_packages: BTreeMap::new(),
            package_sequences: BTreeMap::new(),
            rules: BTreeMap::new(),
            active_claims: BTreeMap::new(),
            legacy_migrated: false,
            layouts_migrated: false,
            imported_inbox_epoch: None,
            imported_package_events: BTreeMap::new(),
            imported_rescan_event: 0,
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
    Conflict(String),
    Deferred { eligible_at_ms: i64, reason: String },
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
            Self::Conflict(msg) => write!(f, "conflict: {msg}"),
            Self::Deferred {
                eligible_at_ms,
                reason,
            } => write!(f, "deferred until {eligible_at_ms}: {reason}"),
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
                if self.policy.widgets_enabled
                    && self.policy.notifications_enabled
                    && self.boards.contains_key(&rule.source_id)
                {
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
        let mut enabled_targets: BTreeSet<String> = BTreeSet::new();
        let mut pkg_watch: BTreeMap<String, WatchRegion> = BTreeMap::new();
        let mut unbounded_watch_pkgs: BTreeSet<String> = BTreeSet::new();

        for rule in self.rules.values() {
            if !rule.enabled || rule.target_device_keys.is_empty() {
                continue;
            }
            if !self.rule_allowed_by_policy(rule) {
                continue;
            }
            if rule.kind == MirrorRuleKind::Layout && !self.boards.contains_key(&rule.source_id) {
                continue;
            }
            has_enabled_rules = true;

            let pkgs = self.rule_interested_packages(rule);
            if rule.kind == MirrorRuleKind::Notification {
                if let Some(wr) = rule.watch_region {
                    let norm = wr.normalized();
                    pkg_watch
                        .entry(rule.source_id.clone())
                        .and_modify(|cur| {
                            cur.left = cur.left.min(norm.left);
                            cur.top = cur.top.min(norm.top);
                            cur.right = cur.right.max(norm.right);
                            cur.bottom = cur.bottom.max(norm.bottom);
                        })
                        .or_insert(norm);
                } else {
                    unbounded_watch_pkgs.insert(rule.source_id.clone());
                }
            } else {
                for pkg in &pkgs {
                    unbounded_watch_pkgs.insert(pkg.clone());
                }
            }
            for target in &rule.target_device_keys {
                enabled_targets.insert(target.clone());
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

        for pkg in &unbounded_watch_pkgs {
            pkg_watch.remove(pkg);
        }

        WakeupPlan {
            schema_version: MIRROR_SCHEMA_VERSION,
            state_generation: self.state_generation,
            has_enabled_rules,
            notifications_enabled: !self.policy.fail_closed && self.policy.notifications_enabled,
            widgets_enabled: !self.policy.fail_closed && self.policy.widgets_enabled,
            next_global_wake_at_ms: next_global,
            package_eligibility_at_ms: pkg_elig,
            enabled_target_keys: enabled_targets.into_iter().collect(),
            package_watch_regions: pkg_watch,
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

    /// Repairs `next_event_seq` so it strictly exceeds every stored
    /// `package_sequences` entry and retained `active_claims` `source_seq`
    /// (explicitly rejecting `u64::MAX` exhaustion).
    ///
    /// Safe to run unconditionally on document load, BEFORE legacy board
    /// migration (`OD-145` #3/#8).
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
    /// MUST ONLY be called once `self.layouts_migrated` is `true` so pre-board
    /// upgrade paths never discard pending work before legacy boards are
    /// imported (`OD-145` #8).
    pub fn reconcile_orphan_boards(&mut self) -> bool {
        if !self.layouts_migrated {
            return false;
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
        let orphans_repaired = if doc.state.layouts_migrated {
            doc.state.reconcile_orphan_boards()
        } else {
            false
        };
        if seq_repaired || orphans_repaired {
            doc.state_generation = doc.state.state_generation;
            doc.wake_plan = doc.state.project_wake_plan(0);
        }
        Ok(doc)
    }

    /// Imports legacy `SharedPreferences` rules, policy, and layout boards **once**.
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
        legacy_layouts_json: Option<&str>,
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
        // First install and schema upgrades must agree about incomplete imports.
        if !self.import_legacy_layouts_once(legacy_layouts_json) {
            self.bump_state_generation();
        }
    }

    /// One-shot upgrade path for already-migrated v1 stores that predate
    /// embedded `boards`: imports legacy `widget_layouts_json` FIRST (preserving
    /// pending targets and retry floors), and only reconciles orphan boards
    /// once legacy layouts have been validly imported (distinguishing malformed
    /// layout input from confirmed deletion).
    pub fn import_legacy_layouts_once(&mut self, legacy_layouts_json: Option<&str>) -> bool {
        if self.layouts_migrated {
            return false;
        }
        // Keep unrelated repair diagnostics across failed retries and recovery.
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
                Ok(boards) => {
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
                Err(reason) => {
                    // Malformed legacy layouts JSON: record repair status without
                    // classifying unimported boards as deleted!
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

    /// Creates a new rule. Rejects duplicate IDs with [`MirrorError::Conflict`]
    /// so concurrent first creates cannot silently overwrite each other.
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

    /// Updates an existing rule with strict optimistic concurrency (`base_revision`
    /// MUST match `prev.revision`). Rejects stale edits (preventing privacy or
    /// target reversals) and rejects updates targeting deleted rules.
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
            heartbeat_resolved_at_by_target_ms: prev
                .heartbeat_resolved_at_by_target_ms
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
        };
        self.rules.insert(next.id.clone(), next.clone());
        self.bump_state_generation();
        Ok(next)
    }

    /// Strict create-or-update entrypoint:
    /// - `base_revision == None` creates a new rule (conflicts if ID exists).
    /// - `base_revision == Some(rev)` updates an existing rule (conflicts if
    ///   deleted or if current revision differs).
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
    /// `board_generation` (invalidating any in-flight layout claims).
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

    /// Atomically removes a layout board, unconditionally removes its package
    /// subscriptions, clears stale pending/retry state on dependent layout
    /// rules, and advances its generation so any in-flight claims become stale.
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
        let mut cleared_rules = false;
        let dependent_rule_ids: BTreeSet<String> = self
            .rules
            .values()
            .filter(|r| r.kind == MirrorRuleKind::Layout && r.source_id == board_id)
            .map(|r| r.id.clone())
            .collect();
        for rule_id in &dependent_rule_ids {
            if let Some(rule) = self.rules.get_mut(rule_id) {
                if !rule.pending_targets.is_empty() || !rule.retry_after_by_target_ms.is_empty() {
                    rule.pending_targets.clear();
                    rule.retry_after_by_target_ms.clear();
                    cleared_rules = true;
                }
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

    /// Records a new notification event for `package_name` using a single
    /// globally monotonic event sequence (so mixed-package layouts always
    /// advance their `rule_source_seq` regardless of which package fired) and
    /// marks all targets of interested enabled rules pending.
    pub fn record_package_event(&mut self, package_name: &str) -> u64 {
        let next_seq = self.next_event_seq.max(1);
        self.next_event_seq = next_seq.saturating_add(1);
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

    /// Idempotently imports a batch of native demand inbox entries + optional
    /// rescan marker in ONE atomic transaction (`OD-146`).
    ///
    /// - Re-importing the exact same `(epoch, event_number)` from a second
    ///   engine or after a crash before Kotlin acknowledgement is a harmless
    ///   no-op.
    /// - A new `epoch` resets per-package imported watermarks so a recreated
    ///   native inbox never gets stuck behind stale counters.
    /// - Returns the number of newly accepted package/rescan events.
    pub fn import_demand_inbox(
        &mut self,
        epoch: &str,
        rescan_required: bool,
        rescan_event_number: u64,
        entries: &[DemandInboxEntry],
    ) -> u64 {
        if epoch.is_empty() {
            return 0;
        }
        let mut accepted: u64 = 0;
        let epoch_changed = self.imported_inbox_epoch.as_deref() != Some(epoch);
        if epoch_changed {
            self.imported_inbox_epoch = Some(epoch.to_owned());
            self.imported_package_events.clear();
            self.imported_rescan_event = 0;
        }

        for entry in entries {
            if entry.package_name.is_empty() {
                continue;
            }
            let prev = self
                .imported_package_events
                .get(&entry.package_name)
                .copied()
                .unwrap_or(0);
            if !inbox_entry_should_accept(prev, entry.event_number) {
                continue;
            }
            self.imported_package_events
                .insert(entry.package_name.clone(), entry.event_number);
            if entry.change_kind == "appeared" {
                if let Some(target_mac) = entry.package_name.strip_prefix("target:") {
                    self.record_target_appeared(target_mac);
                }
            } else {
                self.record_package_event(&entry.package_name);
            }
            accepted = accepted.saturating_add(1);
        }

        if inbox_rescan_should_accept(
            rescan_required,
            self.imported_rescan_event,
            rescan_event_number,
        ) {
            self.imported_rescan_event = rescan_event_number;
            // Collect all interested packages across enabled rules and bump
            // demand once for each so in-flight claims cannot swallow the rescan.
            let mut interested_pkgs: BTreeSet<String> = BTreeSet::new();
            for rule in self.rules.values() {
                if !rule.enabled || rule.target_device_keys.is_empty() {
                    continue;
                }
                if !self.rule_allowed_by_policy(rule) {
                    continue;
                }
                for pkg in self.rule_interested_packages(rule) {
                    interested_pkgs.insert(pkg);
                }
            }
            for pkg in interested_pkgs {
                self.record_package_event(&pkg);
            }
            // Even if no interested packages exist yet, persist the imported
            // rescan watermark so re-importing is idempotent.
            self.bump_state_generation();
            accepted = accepted.saturating_add(1);
        } else if epoch_changed && accepted == 0 {
            self.bump_state_generation();
        }

        accepted
    }

    /// Clears failure backoff and retry floor for any enabled, policy-allowed
    /// rule targeting `target_mac` (matching raw MAC or `ble:<MAC>`, case-insensitive)
    /// and marks the target pending for an immediate catch-up flush (`OD-142`).
    pub fn record_target_appeared(&mut self, target_mac: &str) -> bool {
        let needle = target_mac
            .trim()
            .strip_prefix("ble:")
            .or_else(|| target_mac.trim().strip_prefix("BLE:"))
            .unwrap_or(target_mac.trim())
            .to_ascii_uppercase();
        if needle.is_empty() {
            return false;
        }
        let mut changed = false;
        let allowed_rule_ids: Vec<String> = self
            .rules
            .iter()
            .filter(|(_, rule)| {
                rule.enabled
                    && !rule.target_device_keys.is_empty()
                    && self.rule_allowed_by_policy(rule)
                    && (rule.kind != MirrorRuleKind::Layout
                        || self.boards.contains_key(&rule.source_id))
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in allowed_rule_ids {
            if let Some(rule) = self.rules.get_mut(&id) {
                let matching: Vec<String> = rule
                    .target_device_keys
                    .iter()
                    .filter(|k| {
                        let norm = k
                            .trim()
                            .strip_prefix("ble:")
                            .or_else(|| k.trim().strip_prefix("BLE:"))
                            .unwrap_or(k.trim())
                            .to_ascii_uppercase();
                        norm == needle
                    })
                    .cloned()
                    .collect();
                for target in matching {
                    rule.failure_count_by_target.remove(&target);
                    rule.last_failed_by_target_ms.remove(&target);
                    rule.retry_after_by_target_ms.remove(&target);
                    rule.pending_targets.insert(target);
                    changed = true;
                }
            }
        }
        if changed {
            self.bump_state_generation();
        }
        changed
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

    /// Atomically claims one `(rule_id, target_key)` delivery attempt under the
    /// single-writer lock.
    ///
    /// Enforces:
    /// - Policy and rule/target liveness
    /// - Single active lease per `(rule_id, target_key)`
    /// - Optional `expected_checkpoint_version` (preventing dual-engine duplicate
    ///   sends when both preselected before either completed)
    /// - Automatic eligibility gate (`now_ms >= admission_eligible_at_ms`)
    ///   unless explicit manual `force == true`
    /// - For layout rules, binds the exact committed board JSON + generation to
    ///   the claim (rejecting absent or mismatched boards).
    pub fn claim_attempt(
        &mut self,
        rule_id: &str,
        target_key: &str,
        now_ms: i64,
        claim_ttl_ms: i64,
        force: bool,
        expected_checkpoint_version: Option<u64>,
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
        if !force {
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
        let (board_gen, board_json) = if rule.kind == MirrorRuleKind::Layout {
            let Some(board_rec) = self.boards.get(&rule.source_id) else {
                return Err(MirrorError::StaleClaim(format!(
                    "layout board '{}' missing",
                    rule.source_id
                )));
            };
            let cur_gen = self
                .board_generations
                .get(&rule.source_id)
                .copied()
                .unwrap_or(0);
            if board_rec.generation != cur_gen || cur_gen == 0 {
                return Err(MirrorError::StaleClaim(format!(
                    "layout board '{}' generation mismatch ({} != {})",
                    rule.source_id, board_rec.generation, cur_gen
                )));
            }
            (cur_gen, Some(board_rec.board_json.clone()))
        } else {
            (0, None)
        };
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
    ///
    /// - Rejects stale claims (`validate_claim`).
    /// - Clears consumed retry floor (`retry_after_by_target_ms`) and prior
    ///   backoff state so resolved retries never spin-loop.
    /// - Preserves `pending_targets` if a newer `source_seq` arrived after the
    ///   claim was captured.
    /// - If a heartbeat was already due (`hb_at <= now_ms`), advances the
    ///   heartbeat anchor so a dismissed/missing source schedules the next
    ///   heartbeat interval instead of spinning every 1.5 s.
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
            heartbeat_resolved_at_by_target_ms: BTreeMap::new(),
            checkpoint_version_by_target: BTreeMap::new(),
            revision: rev,
        });
    }
    Ok(out)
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

    fn sample_board_json(id: &str, pkgs: &[&str]) -> serde_json::Value {
        let items: Vec<serde_json::Value> = pkgs
            .iter()
            .enumerate()
            .map(|(i, p)| {
                serde_json::json!({
                    "id": format!("item-{i}"),
                    "kind": "notification",
                    "sourceId": p,
                    "label": p,
                    "x": 0.0,
                    "y": 0.0,
                    "w": 0.5,
                    "h": 0.5,
                    "privacyFilter": "full",
                })
            })
            .collect();
        serde_json::json!({
            "id": id,
            "name": "Board",
            "items": items,
        })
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
        let c0 = st
            .claim_attempt("r1", "A", 0, 60_000, false, Some(0))
            .unwrap();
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

        // Finding #5: Due/overdue heartbeat stays outstanding at t=901_000 and
        // t=950_000 (even across unrelated mutations!) until acknowledged or deferred.
        assert_eq!(
            st.project_wake_plan(901_000).next_global_wake_at_ms,
            Some(901_000)
        );
        assert_eq!(
            st.project_wake_plan(950_000).next_global_wake_at_ms,
            Some(901_000)
        );

        // Overdue heartbeat blocked by failure backoff at t=950_000 waits for backoff (950_000 + 120_000).
        st.record_failed_direct("r1", "A", 950_000, None);
        let plan_backoff = st.project_wake_plan(950_000);
        assert_eq!(plan_backoff.next_global_wake_at_ms, Some(1_070_000));

        // Deferred 5s retry floor after invalid frame participates in WakeupPlan.
        let claim = st
            .claim_attempt("r1", "A", 1_080_000, 60_000, false, None)
            .unwrap();
        st.complete_claim_deferred(claim.attempt_id, 1_080_000, 5_000)
            .unwrap();
        let plan_retry = st.project_wake_plan(1_080_000);
        assert_eq!(plan_retry.next_global_wake_at_ms, Some(1_085_000));
        // Overdue deferred retry at t=1_090_000 stays scheduled (never silently dropped).
        let plan_overdue_retry = st.project_wake_plan(1_090_000);
        assert_eq!(plan_overdue_retry.next_global_wake_at_ms, Some(1_085_000));

        // Finding #5: Resolving the due retry via complete_claim_unchanged clears
        // retry_after_by_target_ms AND advances the overdue heartbeat anchor so
        // there is no 1.5s spin-loop!
        let claim_due = st
            .claim_attempt("r1", "A", 1_090_000, 60_000, false, None)
            .unwrap();
        st.complete_claim_unchanged(claim_due.attempt_id, 1_090_000)
            .unwrap();
        assert_eq!(
            st.project_wake_plan(1_091_000).next_global_wake_at_ms,
            Some(1_090_000 + 900_000)
        );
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
        // Claiming a layout before its board exists fails closed!
        assert!(matches!(
            st.claim_attempt("layout:board-1", "A", 50, 60_000, false, None),
            Err(MirrorError::StaleClaim(_))
        ));

        st.save_board(
            "board-1",
            sample_board_json("board-1", &["com.dexcom.g7"]),
            None,
        )
        .unwrap();
        // Layout package is indexed in package_eligibility_at_ms!
        assert!(st
            .project_wake_plan(100)
            .package_eligibility_at_ms
            .contains_key("com.dexcom.g7"));

        let claim = st
            .claim_attempt("layout:board-1", "A", 1_000, 60_000, false, None)
            .unwrap();
        assert!(claim.board_json.is_some());
        // Board edit invalidates active claim!
        st.save_board("board-1", sample_board_json("board-1", &[]), Some(1))
            .unwrap();
        assert!(matches!(
            st.validate_claim(claim.attempt_id, 1_500),
            Err(MirrorError::StaleClaim(_))
        ));
        st.release_claim(claim.attempt_id);

        // Policy change invalidates active claim!
        let claim2 = st
            .claim_attempt("layout:board-1", "A", 2_000, 60_000, false, None)
            .unwrap();
        st.set_policy(true, true, MirrorPrivacy::Icon, Some(1))
            .unwrap();
        assert!(matches!(
            st.validate_claim(claim2.attempt_id, 2_500),
            Err(MirrorError::StaleClaim(_))
        ));
        st.release_claim(claim2.attempt_id);

        // Delete & recreate with same ID NEVER reuses previous revision!
        let claim3 = st
            .claim_attempt("layout:board-1", "A", 3_000, 60_000, false, None)
            .unwrap();
        st.remove_rule("layout:board-1", None).unwrap();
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
        let c_upload = st
            .claim_attempt("n1", "A", 10_000, 60_000, false, None)
            .unwrap();
        // Fresh event arrives mid-upload!
        st.record_package_event("com.dexcom.g7");
        st.complete_claim_sent(c_upload.attempt_id, 11_000, Some("sig1".into()), true)
            .unwrap();
        // Target A MUST remain pending for the newer sequence!
        assert!(st.rules["n1"].pending_targets.contains("A"));
    }

    #[test]
    fn finding1_stale_edit_cannot_reverse_privacy_or_resurrect_deleted_rule() {
        let mut st = MirrorState::default();
        let mut base = sample_rule("r1", "com.dexcom.g7", &["A", "B"], 60);
        base.privacy_filter = MirrorPrivacy::Full;
        let created = st.create_rule(base.clone()).unwrap();

        // Concurrent second create with same ID must conflict!
        assert!(matches!(
            st.create_rule(base.clone()),
            Err(MirrorError::Conflict(_))
        ));

        // Two editors copy rule at rev1; editor 1 restricts to Icon & removes B.
        let mut editor1 = base.clone();
        editor1.base_revision = Some(created.revision);
        editor1.privacy_filter = MirrorPrivacy::Icon;
        editor1.target_device_keys = vec!["A".to_owned()];
        let restricted = st.upsert_rule(editor1).unwrap();
        assert_eq!(restricted.privacy_filter, MirrorPrivacy::Icon);

        // Editor 2 submits stale Full copy with old base_revision -> MUST conflict!
        let mut editor2 = base.clone();
        editor2.base_revision = Some(created.revision);
        editor2.privacy_filter = MirrorPrivacy::Full;
        assert!(matches!(
            st.upsert_rule(editor2.clone()),
            Err(MirrorError::Conflict(_))
        ));
        assert_eq!(st.rules["r1"].privacy_filter, MirrorPrivacy::Icon);
        assert_eq!(st.rules["r1"].target_device_keys, vec!["A".to_owned()]);

        // Delete rule -> stale update MUST conflict and NOT resurrect it!
        st.remove_rule("r1", Some(restricted.revision)).unwrap();
        let mut stale_after_delete = base.clone();
        stale_after_delete.base_revision = Some(restricted.revision);
        assert!(matches!(
            st.upsert_rule(stale_after_delete),
            Err(MirrorError::Conflict(_))
        ));
        assert!(!st.rules.contains_key("r1"));

        // Recreate rule -> stale toggle/remove with old revision MUST conflict!
        let r_recreated = st.create_rule(base.clone()).unwrap();
        assert!(matches!(
            st.set_rule_enabled("r1", false, Some(restricted.revision)),
            Err(MirrorError::Conflict(_))
        ));
        assert!(matches!(
            st.remove_rule("r1", Some(restricted.revision)),
            Err(MirrorError::Conflict(_))
        ));
        // Matching revision succeeds!
        st.set_rule_enabled("r1", false, Some(r_recreated.revision))
            .unwrap();
        assert!(!st.rules["r1"].enabled);

        // Policy & board optimistic concurrency conflicts too!
        let p2 = st
            .set_policy(true, true, MirrorPrivacy::Icon, Some(1))
            .unwrap();
        assert_eq!(p2.policy_generation, 2);
        assert!(matches!(
            st.set_policy(true, true, MirrorPrivacy::Full, Some(1)),
            Err(MirrorError::Conflict(_))
        ));
        assert_eq!(st.policy.privacy_filter, MirrorPrivacy::Icon);

        let b1 = st
            .save_board("b1", sample_board_json("b1", &["a"]), Some(0))
            .unwrap();
        assert_eq!(b1.generation, 1);
        assert!(matches!(
            st.save_board("b1", sample_board_json("b1", &["b"]), Some(0)),
            Err(MirrorError::Conflict(_))
        ));
    }

    #[test]
    fn finding3_mixed_layout_retains_newer_package_event_in_all_orders() {
        // Case 1: A=2/B=0 -> claim -> B=1 (Astra exact probe!)
        let mut s = MirrorState::default();
        let mut r = sample_rule("r", "board", &["t"], 60);
        r.kind = MirrorRuleKind::Layout;
        s.upsert_rule(r).unwrap();
        s.save_board("board", sample_board_json("board", &["a", "b"]), None)
            .unwrap();
        s.record_package_event("a");
        s.record_package_event("a");
        let c = s.claim_attempt("r", "t", 0, 60_000, false, None).unwrap();
        s.record_package_event("b");
        s.complete_claim_sent(c.attempt_id, 1, None, true).unwrap();
        assert!(s.rules["r"].pending_targets.contains("t"));

        // Case 2: Reverse order (B twice -> claim -> A once -> unchanged completion preserves pending!)
        let c2 = s
            .claim_attempt("r", "t", 60_001, 60_000, false, None)
            .unwrap();
        s.record_package_event("b");
        s.complete_claim_unchanged(c2.attempt_id, 60_002).unwrap();
        assert!(s.rules["r"].pending_targets.contains("t"));

        let c3 = s
            .claim_attempt("r", "t", 60_003, 60_000, false, None)
            .unwrap();
        s.record_package_event("a");
        s.complete_claim_unchanged(c3.attempt_id, 60_004).unwrap();
        assert!(s.rules["r"].pending_targets.contains("t"));

        // Case 3: Unrelated package C does NOT falsely preserve pending!
        let c4 = s
            .claim_attempt("r", "t", 60_005, 60_000, false, None)
            .unwrap();
        s.record_package_event("unrelated.pkg");
        s.complete_claim_unchanged(c4.attempt_id, 60_006).unwrap();
        assert!(!s.rules["r"].pending_targets.contains("t"));
    }

    #[test]
    fn finding4_and_5_claim_admission_boundaries_and_retry_and_heartbeat_lifecycle() {
        let mut s = MirrorState::default();
        let mut r = sample_rule("r", "a", &["t"], 60);
        r.max_interval_seconds = Some(120);
        s.upsert_rule(r).unwrap();

        // 1) Deferred retry floor boundary: deferred at t=1 for 5_000ms -> eligible at 5_001.
        s.record_package_event("a");
        let c = s
            .claim_attempt("r", "t", 0, 60_000, false, Some(0))
            .unwrap();
        s.complete_claim_deferred(c.attempt_id, 1, 5_000).unwrap();
        // 1 ms before boundary (5_000) -> Deferred { eligible_at_ms: 5_001 }!
        assert_eq!(
            s.claim_attempt("r", "t", 5_000, 60_000, false, Some(0)),
            Err(MirrorError::Deferred {
                eligible_at_ms: 5_001,
                reason: "target 't' ineligible until 5001 (now=5000)".to_owned(),
            })
        );
        // Manual force bypasses deferral explicitly.
        let forced = s.claim_attempt("r", "t", 2, 60_000, true, Some(0)).unwrap();
        s.release_claim(forced.attempt_id);

        // Exactly at boundary (5_001) -> admitted! Unchanged resolution clears retry_after!
        let due = s
            .claim_attempt("r", "t", 5_001, 60_000, false, Some(0))
            .unwrap();
        s.complete_claim_unchanged(due.attempt_id, 5_001).unwrap();
        // No 1.5s retry spin-loop at t=6_000!
        assert_eq!(s.project_wake_plan(6_000).next_global_wake_at_ms, None);

        // 2) Send at t=1 (on fresh rule) with 60s min & 120s heartbeat:
        let mut s2 = MirrorState::default();
        let mut r2 = sample_rule("r", "a", &["t"], 60);
        r2.max_interval_seconds = Some(120);
        s2.upsert_rule(r2).unwrap();
        let c_a = s2
            .claim_attempt("r", "t", 0, 60_000, false, Some(0))
            .unwrap();
        s2.complete_claim_sent(c_a.attempt_id, 1, None, true)
            .unwrap();

        // Two engines both preselected at checkpoint 0: engine B tries to claim with expected_cp=0 -> StaleClaim!
        assert!(matches!(
            s2.claim_attempt("r", "t", 60_001, 60_000, false, Some(0)),
            Err(MirrorError::StaleClaim(_))
        ));
        // Cooldown boundary: at t=60_000 (1ms before 60_001) -> Deferred!
        assert!(matches!(
            s2.claim_attempt("r", "t", 60_000, 60_000, false, Some(1)),
            Err(MirrorError::Deferred {
                eligible_at_ms: 60_001,
                ..
            })
        ));
        // Heartbeat stays scheduled at t=120_000 AND t=120_001 AND after an unrelated mutation!
        assert_eq!(
            s2.project_wake_plan(120_000).next_global_wake_at_ms,
            Some(120_001)
        );
        assert_eq!(
            s2.project_wake_plan(120_001).next_global_wake_at_ms,
            Some(120_001)
        );
        s2.record_package_event("unrelated.app");
        assert_eq!(
            s2.project_wake_plan(120_001).next_global_wake_at_ms,
            Some(120_001)
        );
    }

    #[test]
    fn legacy_import_fails_closed_on_ambiguous_policy_and_runs_once() {
        // Syntactically valid empty {} policy is ambiguous -> must fail closed!
        let mut st = MirrorState::default();
        let legacy_layouts = r#"[{"id":"default","name":"Dash","items":[{"id":"i1","kind":"notification","sourceId":"com.dexcom.g7"}]}]"#;
        st.import_legacy_once(
            Some(r#"[{"id":"n1","kind":"notification","sourceId":"com.dexcom.g7","targetDeviceKeys":["A"],"enabled":true}]"#),
            Some("{}"),
            Some(legacy_layouts),
        );
        assert!(st.policy.fail_closed);
        assert!(!st.policy.notifications_enabled);
        assert!(!st.policy.widgets_enabled);
        assert_eq!(st.policy.privacy_filter, MirrorPrivacy::Icon);
        assert!(st.repair_status.is_some());
        // Recoverable rule & board preserved, but WakeupPlan admits nothing while closed.
        assert!(st.rules.contains_key("n1"));
        assert!(st.boards.contains_key("default"));
        assert_eq!(
            st.board_notification_packages.get("default"),
            Some(&vec!["com.dexcom.g7".to_owned()])
        );
        assert!(!st.project_wake_plan(1000).has_enabled_rules);

        // Delete rule and call import_legacy_once again -> NEVER resurrects legacy rule!
        st.remove_rule("n1", None).unwrap();
        st.import_legacy_once(
            Some(r#"[{"id":"n1","kind":"notification","sourceId":"com.dexcom.g7","targetDeviceKeys":["A"],"enabled":true}]"#),
            Some(r#"{"notificationsEnabled":true,"widgetsEnabled":true,"privacyFilter":"full"}"#),
            Some(legacy_layouts),
        );
        assert!(!st.rules.contains_key("n1"));
    }

    #[test]
    fn re_review_finding3_and_7_upgraded_seq_repair_and_deleted_board_cleanup() {
        // Exact reproduction of Astra's upgrade_probe (docs/OD-145-probes-abb2fb6.md):
        // Load a schema-1 doc with packageSequences={"a":10} and missing
        // nextEventSeq/boards/layoutsMigrated, import board with [a, b],
        // claim at 1ms, post b, complete at 2ms -> b event MUST exceed 10 and
        // pending MUST retain t!
        let mut s = MirrorState::default();
        let mut r = sample_rule("r", "board", &["t"], 60);
        r.kind = MirrorRuleKind::Layout;
        s.upsert_rule(r).unwrap();
        s.package_sequences.insert("a".into(), 10);
        let mut doc = serde_json::to_value(s.to_committed_document(0)).unwrap();
        for key in ["boards", "nextEventSeq", "layoutsMigrated"] {
            doc["state"].as_object_mut().unwrap().remove(key);
        }
        let mut s = MirrorState::from_committed_json(&doc.to_string())
            .unwrap()
            .state;
        assert!(s.next_event_seq > 10);
        s.import_legacy_layouts_once(Some(
            &serde_json::json!([sample_board_json("board", &["a", "b"])]).to_string(),
        ));
        let c = s
            .claim_attempt("r", "t", 1, 60_000, false, Some(0))
            .unwrap();
        assert_eq!(c.source_seq, 10);
        let b_seq = s.record_package_event("b");
        assert!(b_seq > 10);
        s.complete_claim_sent(c.attempt_id, 2, None, true).unwrap();
        assert!(s.rules["r"].pending_targets.contains("t"));

        // Unrelated package does not interfere with unchanged resolution:
        let c_unrel = s
            .claim_attempt("r", "t", 60_002, 60_000, false, Some(1))
            .unwrap();
        s.record_package_event("unrelated.pkg");
        s.complete_claim_unchanged(c_unrel.attempt_id, 60_002)
            .unwrap();
        assert!(!s.rules["r"].pending_targets.contains("t"));

        // Finding #7: Delete board -> BOTH boards AND board_notification_packages
        // are removed unconditionally, pending cleared, WakeupPlan drops board!
        s.record_package_event("a");
        assert!(s.rules["r"].pending_targets.contains("t"));
        s.remove_board("board", Some(1)).unwrap();
        assert!(!s.boards.contains_key("board"));
        assert!(!s.board_notification_packages.contains_key("board"));
        assert!(s.rules["r"].pending_targets.is_empty());

        s.record_package_event("a");
        let plan = s.project_wake_plan(120_003);
        assert!(!plan.has_enabled_rules);
        assert!(plan.package_eligibility_at_ms.is_empty());
        assert_eq!(plan.next_global_wake_at_ms, None);
        assert!(matches!(
            s.claim_attempt("r", "t", 120_003, 60_000, false, None),
            Err(MirrorError::StaleClaim(_))
        ));

        // Deliberate recreation restores board cleanly without resurrecting old pending!
        let b_recreated = s
            .save_board("board", sample_board_json("board", &["a", "b"]), Some(2))
            .unwrap();
        assert_eq!(b_recreated.generation, 3);
        assert!(s
            .project_wake_plan(120_004)
            .package_eligibility_at_ms
            .contains_key("a"));

        // Exhaustion check: u64::MAX in package_sequences fails closed on load!
        let mut s_max = MirrorState::default();
        s_max.package_sequences.insert("a".into(), u64::MAX);
        let raw_max = serde_json::to_string(&s_max.to_committed_document(0)).unwrap();
        assert!(matches!(
            MirrorState::from_committed_json(&raw_max),
            Err(MirrorError::CorruptDocument(_))
        ));
    }

    #[test]
    fn re_review_finding8_upgrade_preserves_pending_and_retry_until_board_imported() {
        // Exact reproduction of Astra's upgrade_pending probe (docs/OD-145-probes-79cc373.md):
        let mut s = MirrorState::default();
        let mut r = sample_rule("r", "board", &["t"], 60);
        r.kind = MirrorRuleKind::Layout;
        s.upsert_rule(r).unwrap();
        s.board_notification_packages
            .insert("board".into(), vec!["a".into()]);
        let rule = s.rules.get_mut("r").unwrap();
        rule.pending_targets.insert("t".into());
        rule.retry_after_by_target_ms.insert("t".into(), 5001);
        let mut doc = serde_json::to_value(s.to_committed_document(0)).unwrap();
        for key in ["boards", "nextEventSeq", "layoutsMigrated"] {
            doc["state"].as_object_mut().unwrap().remove(key);
        }

        // Loading the pre-board document MUST NOT discard pending/retry before import!
        let mut loaded = MirrorState::from_committed_json(&doc.to_string())
            .unwrap()
            .state;
        assert!(loaded.rules["r"].pending_targets.contains("t"));
        assert_eq!(
            loaded.rules["r"].retry_after_by_target_ms.get("t"),
            Some(&5001)
        );

        // Malformed legacy layouts JSON must NOT classify unimported board as deleted!
        let mut malformed = loaded.clone();
        malformed.import_legacy_layouts_once(Some("{not valid"));
        assert!(!malformed.layouts_migrated);
        assert!(malformed.repair_status.is_some());
        assert!(malformed.rules["r"].pending_targets.contains("t"));

        // Valid legacy board import preserves pending target, retry deadline, and wake plan!
        loaded.import_legacy_layouts_once(Some(
            &serde_json::json!([sample_board_json("board", &["a"])]).to_string(),
        ));
        assert!(loaded.layouts_migrated);
        assert!(loaded.boards.contains_key("board"));
        assert!(loaded.rules["r"].pending_targets.contains("t"));
        assert_eq!(
            loaded.rules["r"].retry_after_by_target_ms.get("t"),
            Some(&5001)
        );
        assert_eq!(
            loaded.project_wake_plan(1).next_global_wake_at_ms,
            Some(5001)
        );
    }

    #[test]
    fn od142_target_appeared_in_demand_inbox_clears_backoff_and_admits_immediately() {
        let mut st = MirrorState::default();
        st.upsert_rule(sample_rule(
            "notif:dexcom",
            "com.dexcom.g7",
            &["ble:AA:BB:CC:DD:EE:01"],
            60,
        ))
        .unwrap();
        st.record_package_event("com.dexcom.g7");

        // Initial attempt at t=10_000 fails (tag out of range -> 2-minute backoff until t=130_000).
        let claim1 = st
            .claim_attempt(
                "notif:dexcom",
                "ble:AA:BB:CC:DD:EE:01",
                10_000,
                DEFAULT_CLAIM_TTL_MS,
                false,
                None,
            )
            .expect("initial claim");
        st.complete_claim_failed(claim1.attempt_id, 10_000).unwrap();

        // At t=30_000, still in backoff -> claim_attempt must defer.
        assert!(matches!(
            st.claim_attempt(
                "notif:dexcom",
                "ble:AA:BB:CC:DD:EE:01",
                30_000,
                DEFAULT_CLAIM_TTL_MS,
                false,
                None,
            ),
            Err(MirrorError::Deferred { .. })
        ));

        // Tag walks back into range at t=30_000 -> CDM onDeviceAppeared imports target:MAC.
        let accepted = st.import_demand_inbox(
            "epoch-cdm",
            false,
            0,
            &[DemandInboxEntry {
                package_name: "target:aa:bb:cc:dd:ee:01".to_owned(),
                change_kind: "appeared".to_owned(),
                event_number: 1,
            }],
        );
        assert_eq!(accepted, 1);

        // Backoff is cleared -> claim_attempt succeeds immediately at t=30_000!
        let claim2 = st
            .claim_attempt(
                "notif:dexcom",
                "ble:AA:BB:CC:DD:EE:01",
                30_000,
                DEFAULT_CLAIM_TTL_MS,
                false,
                None,
            )
            .expect("immediate catch-up claim after onDeviceAppeared");
        assert_eq!(claim2.target_key, "ble:AA:BB:CC:DD:EE:01");
    }

    #[test]
    fn wake_plan_projects_watch_region_union_and_omits_unbounded_packages() {
        let mut st = MirrorState::default();
        let mut r1 = sample_rule("notif:dex1", "com.dexcom.g7", &["t1"], 60);
        r1.watch_region = Some(WatchRegion {
            left: 0.1,
            top: 0.2,
            right: 0.5,
            bottom: 0.6,
        });
        st.upsert_rule(r1).unwrap();

        let mut r2 = sample_rule("notif:dex2", "com.dexcom.g7", &["t2"], 60);
        r2.watch_region = Some(WatchRegion {
            left: 0.3,
            top: 0.1,
            right: 0.8,
            bottom: 0.5,
        });
        st.upsert_rule(r2).unwrap();

        // Union of two watch-region rules on the same package.
        let plan1 = st.project_wake_plan(1000);
        let wr = plan1
            .package_watch_regions
            .get("com.dexcom.g7")
            .expect("watch region projected");
        assert!((wr.left - 0.1).abs() < 1e-9);
        assert!((wr.top - 0.1).abs() < 1e-9);
        assert!((wr.right - 0.8).abs() < 1e-9);
        assert!((wr.bottom - 0.6).abs() < 1e-9);

        // Adding a full-frame rule (watch_region = None) for the same package removes it (fail-open).
        let r3 = sample_rule("notif:dex3", "com.dexcom.g7", &["t3"], 60);
        st.upsert_rule(r3).unwrap();
        let plan2 = st.project_wake_plan(1000);
        assert!(!plan2.package_watch_regions.contains_key("com.dexcom.g7"));
    }

    #[test]
    fn first_import_retries_invalid_layouts_without_losing_demand() {
        for malformed in [
            "{bad",
            "[null]",
            "[{}]",
            r#"[{"id":"board","items":false}]"#,
        ] {
            let mut state = MirrorState::default();
            let mut r = sample_rule("r", "board", &["t"], 60);
            r.kind = MirrorRuleKind::Layout;
            state.upsert_rule(r).unwrap();
            state.mark_pending("r", &["t".to_owned()]);
            state.import_legacy_once(None, Some("{}"), Some(malformed));
            assert!(!state.layouts_migrated);
            assert!(state.legacy_migrated);
            let raw = serde_json::to_string(&state.to_committed_document(0)).unwrap();
            let mut loaded = MirrorState::from_committed_json(&raw).unwrap().state;
            assert!(loaded.rules["r"].pending_targets.contains("t"));
            let valid = serde_json::json!([sample_board_json("board", &["a"])]).to_string();
            assert!(loaded.import_legacy_layouts_once(Some(&valid)));
            assert!(loaded.layouts_migrated);
            assert!(loaded.boards.contains_key("board"));
            assert!(loaded.rules["r"].pending_targets.contains("t"));
            assert!(loaded.policy.fail_closed);
            assert!(loaded
                .repair_status
                .as_ref()
                .unwrap()
                .contains("policy_fail_closed"));
            assert!(!loaded
                .repair_status
                .as_ref()
                .unwrap()
                .contains("layouts_corrupt"));
        }
    }
}
