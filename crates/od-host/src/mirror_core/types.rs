//! Public serde DTOs, errors, and kernel-backed query methods for `mirror_core`.
//!
//! All serde field names, defaults, and wire-JSON encodings remain strictly
//! compatible with persisted `mirror_state_v1.json` and Kotlin `JsonReader`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::mirror_kernel::{
    admission_eligible_at_ms_for, backoff_ready_at_ms_for, cooldown_ready_at_ms_for,
    effective_heartbeat_ms_for, is_heartbeat_due_for, next_heartbeat_at_ms_for,
    normalized_min_ms_for, outstanding_deadline_at_ms_for,
};

/// Current on-disk document schema version.
pub const MIRROR_SCHEMA_VERSION: u32 = 1;

/// Default lease lifetime for an in-flight delivery claim if an engine crashes.
pub const DEFAULT_CLAIM_TTL_MS: i64 = 120_000;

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
        if self.refresh_mode == "full" || !self.last_sent_by_target_ms.contains_key(target_key) {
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_global_wake_at_ms: Option<i64>,
    #[serde(default)]
    pub package_eligibility_at_ms: BTreeMap<String, i64>,
    #[serde(default)]
    pub enabled_target_keys: Vec<String>,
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

pub(super) fn claim_key(rule_id: &str, target_key: &str) -> String {
    format!("{rule_id}\u{0}{target_key}")
}

pub(super) fn dedup_non_empty(keys: &[String]) -> Vec<String> {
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
    pub(super) fn bump_state_generation(&mut self) {
        self.state_generation = self.state_generation.saturating_add(1);
    }

    pub(super) fn alloc_config_generation(&mut self) -> u64 {
        let rev = self.next_config_generation.max(1);
        self.next_config_generation = rev.saturating_add(1);
        rev
    }
}
