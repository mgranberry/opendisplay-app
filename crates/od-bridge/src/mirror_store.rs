//! Single-writer durable commit store for [`MirrorState`] + [`WakeupPlan`]
//! (`OD-145`).
//!
//! Guarantees:
//! - One process-wide `Mutex` per storage path serializes initialization,
//!   reads, validation, atomic file replacement (`.tmp` -> `sync_all` ->
//!   `rename`), and publication of committed memory.
//! - On any write failure, the previously committed in-memory snapshot remains
//!   intact and an error is returned.
//! - Unsupported future schemas and corrupt on-disk documents fail closed
//!   without overwriting recoverable files.
//! - Lazy: zero disk I/O occurs until an explicit `store_path` is initialized.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde::{Deserialize, Serialize};

use od_host::mirror_core::{
    CommittedMirrorDocument, DemandInboxEntry, MirrorClaim, MirrorError, MirrorPrivacy,
    MirrorRuleUpsert, MirrorState, WakeupPlan, DEFAULT_CLAIM_TTL_MS,
};

/// Tagged mutation command executed atomically under the single writer lock.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum MirrorOp {
    UpsertRule {
        rule: MirrorRuleUpsert,
    },
    SetRuleEnabled {
        id: String,
        enabled: bool,
        #[serde(default)]
        expected_revision: Option<u64>,
    },
    RemoveRule {
        id: String,
        #[serde(default)]
        expected_revision: Option<u64>,
    },
    SetPolicy {
        notifications_enabled: bool,
        widgets_enabled: bool,
        privacy_filter: MirrorPrivacy,
        #[serde(default)]
        expected_policy_generation: Option<u64>,
    },
    SaveBoard {
        board_id: String,
        board_json: serde_json::Value,
        #[serde(default)]
        expected_board_generation: Option<u64>,
    },
    RemoveBoard {
        board_id: String,
        #[serde(default)]
        expected_board_generation: Option<u64>,
    },
    UpdateBoardMetadata {
        board_id: String,
        notification_packages: Vec<String>,
        #[serde(default)]
        expected_board_generation: Option<u64>,
    },
    RecordPackageEvent {
        package_name: String,
    },
    ImportDemandInbox {
        epoch: String,
        #[serde(default)]
        rescan_required: bool,
        #[serde(default)]
        rescan_event_number: u64,
        #[serde(default)]
        entries: Vec<DemandInboxEntry>,
    },
    MarkPending {
        id: String,
        target_keys: Vec<String>,
    },
    ClearPending {
        id: String,
        target_key: String,
        #[serde(default)]
        expected_revision: Option<u64>,
        #[serde(default)]
        expected_source_seq: Option<u64>,
    },
    ClaimAttempt {
        rule_id: String,
        target_key: String,
        #[serde(default)]
        claim_ttl_ms: Option<i64>,
        #[serde(default)]
        force: bool,
        #[serde(default)]
        expected_checkpoint_version: Option<u64>,
    },
    ValidateClaim {
        attempt_id: u64,
    },
    CompleteClaimSent {
        attempt_id: u64,
        #[serde(default)]
        content_key: Option<String>,
        used_full_refresh: bool,
    },
    CompleteClaimUnchanged {
        attempt_id: u64,
    },
    CompleteClaimFailed {
        attempt_id: u64,
    },
    CompleteClaimDeferred {
        attempt_id: u64,
        retry_delay_ms: i64,
    },
    ReleaseClaim {
        attempt_id: u64,
    },
    RecordSentDirect {
        id: String,
        target_key: String,
        #[serde(default)]
        content_key: Option<String>,
        used_full_refresh: bool,
        #[serde(default)]
        expected_revision: Option<u64>,
    },
    RecordFailedDirect {
        id: String,
        target_key: String,
        #[serde(default)]
        expected_revision: Option<u64>,
    },
}

/// Output of a committed store read or mutation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MirrorStoreResult {
    pub document: CommittedMirrorDocument,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<MirrorClaim>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred_until_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejection_reason: Option<String>,
}

struct StoreSlot {
    committed: Option<MirrorState>,
    load_error: Option<String>,
}

fn store_registry() -> &'static Mutex<HashMap<PathBuf, Arc<Mutex<StoreSlot>>>> {
    static REG: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<StoreSlot>>>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

fn slot_for_path(path: &Path) -> Arc<Mutex<StoreSlot>> {
    let mut reg = store_registry().lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(reg.entry(path.to_path_buf()).or_insert_with(|| {
        Arc::new(Mutex::new(StoreSlot {
            committed: None,
            load_error: None,
        }))
    }))
}

/// Evicts the in-memory slot for `path` (used in restart tests to simulate
/// fresh process boot against the same on-disk file).
pub fn reset_in_memory_slot(path: &Path) {
    let mut reg = store_registry().lock().unwrap_or_else(|e| e.into_inner());
    reg.remove(path);
}

#[cfg(not(target_arch = "wasm32"))]
fn write_document_atomic(path: &Path, doc: &CommittedMirrorDocument) -> Result<(), String> {
    use std::fs::{self, OpenOptions};
    use std::io::Write;

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("create_dir_all failed: {e}"))?;
        }
    }
    let json = serde_json::to_vec(doc).map_err(|e| format!("serialize failed: {e}"))?;
    let tmp_name = format!(
        ".{}.tmp.{}.{}",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("mirror_state"),
        std::process::id(),
        doc.state_generation
    );
    let tmp_path = path.with_file_name(tmp_name);
    let write_res = (|| -> Result<(), String> {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp_path)
            .map_err(|e| format!("open tmp failed: {e}"))?;
        f.write_all(&json)
            .map_err(|e| format!("write tmp failed: {e}"))?;
        f.sync_all().map_err(|e| format!("sync tmp failed: {e}"))?;
        drop(f);
        fs::rename(&tmp_path, path).map_err(|e| format!("atomic rename failed: {e}"))?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

#[cfg(target_arch = "wasm32")]
fn write_document_atomic(_path: &Path, _doc: &CommittedMirrorDocument) -> Result<(), String> {
    Err("filesystem mirror store is unsupported on wasm32".to_owned())
}

#[cfg(not(target_arch = "wasm32"))]
fn read_existing_file(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("read failed: {e}")),
    }
}

#[cfg(target_arch = "wasm32")]
fn read_existing_file(_path: &Path) -> Result<Option<String>, String> {
    Err("filesystem mirror store is unsupported on wasm32".to_owned())
}

/// Initializes (or returns the already-initialized) single-writer mirror store
/// at `path`. Safe under simultaneous startup from multiple engines/threads.
pub fn mirror_store_init(
    path: &Path,
    legacy_rules_json: Option<&str>,
    legacy_policy_json: Option<&str>,
    legacy_layouts_json: Option<&str>,
    now_ms: i64,
) -> Result<CommittedMirrorDocument, String> {
    let slot = slot_for_path(path);
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref st) = guard.committed {
        return Ok(st.to_committed_document(now_ms));
    }
    if let Some(ref err) = guard.load_error {
        return Err(err.clone());
    }

    match read_existing_file(path)? {
        Some(raw) => match MirrorState::from_committed_json(&raw) {
            Ok(doc) => {
                // Detect if from_committed_json repaired upgraded invariants
                // (e.g. next_event_seq or orphan board subscriptions) so we
                // persist the repair atomically even if layouts_migrated is
                // already true!
                let raw_gen = serde_json::from_str::<serde_json::Value>(&raw)
                    .ok()
                    .and_then(|v| v.get("stateGeneration").and_then(|g| g.as_u64()))
                    .unwrap_or(doc.state_generation);
                let mut needs_commit = doc.state_generation != raw_gen;
                let mut st = doc.state;
                if !st.layouts_migrated {
                    let mut candidate = st.clone();
                    if candidate.import_legacy_layouts_once(legacy_layouts_json) {
                        st = candidate;
                        needs_commit = true;
                    }
                }
                if needs_commit {
                    let upgraded = st.to_committed_document(now_ms);
                    write_document_atomic(path, &upgraded)?;
                }
                let refreshed = st.to_committed_document(now_ms);
                guard.committed = Some(st);
                Ok(refreshed)
            }
            Err(err) => {
                // Fail closed without overwriting the on-disk file!
                let msg = err.to_string();
                guard.load_error = Some(msg.clone());
                Err(msg)
            }
        },
        None => {
            let mut st = MirrorState::default();
            st.import_legacy_once(legacy_rules_json, legacy_policy_json, legacy_layouts_json);
            let doc = st.to_committed_document(now_ms);
            write_document_atomic(path, &doc)?;
            guard.committed = Some(st);
            Ok(doc)
        }
    }
}

/// Returns the latest committed snapshot and fresh [`WakeupPlan`] at `now_ms`.
pub fn mirror_store_snapshot(path: &Path, now_ms: i64) -> Result<CommittedMirrorDocument, String> {
    let slot = slot_for_path(path);
    let guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref err) = guard.load_error {
        return Err(err.clone());
    }
    let Some(ref st) = guard.committed else {
        return Err("mirror store not initialized".to_owned());
    };
    Ok(st.to_committed_document(now_ms))
}

/// Applies `op` atomically, commits the new versioned document to disk, and
/// publishes it to memory ONLY after atomic rename succeeds.
pub fn mirror_store_mutate(
    path: &Path,
    op: MirrorOp,
    now_ms: i64,
) -> Result<MirrorStoreResult, String> {
    let slot = slot_for_path(path);
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref err) = guard.load_error {
        return Err(err.clone());
    }
    let Some(ref committed) = guard.committed else {
        return Err("mirror store not initialized".to_owned());
    };

    // Pure validation-only path does not mutate disk.
    if let MirrorOp::ValidateClaim { attempt_id } = op {
        let claim = committed
            .validate_claim(attempt_id, now_ms)
            .map_err(|e| e.to_string())?;
        return Ok(MirrorStoreResult {
            document: committed.to_committed_document(now_ms),
            claim: Some(claim),
            deferred_until_ms: None,
            rejection_reason: None,
        });
    }

    let mut candidate = committed.clone();
    let prev_gen = candidate.state_generation;
    let mut out_claim: Option<MirrorClaim> = None;

    let transition_res: Result<(), MirrorError> = match op {
        MirrorOp::UpsertRule { rule } => candidate.upsert_rule(rule).map(|_| ()),
        MirrorOp::SetRuleEnabled {
            id,
            enabled,
            expected_revision,
        } => candidate.set_rule_enabled(&id, enabled, expected_revision),
        MirrorOp::RemoveRule {
            id,
            expected_revision,
        } => candidate.remove_rule(&id, expected_revision),
        MirrorOp::SetPolicy {
            notifications_enabled,
            widgets_enabled,
            privacy_filter,
            expected_policy_generation,
        } => candidate
            .set_policy(
                notifications_enabled,
                widgets_enabled,
                privacy_filter,
                expected_policy_generation,
            )
            .map(|_| ()),
        MirrorOp::SaveBoard {
            board_id,
            board_json,
            expected_board_generation,
        } => candidate
            .save_board(&board_id, board_json, expected_board_generation)
            .map(|_| ()),
        MirrorOp::RemoveBoard {
            board_id,
            expected_board_generation,
        } => candidate.remove_board(&board_id, expected_board_generation),
        MirrorOp::UpdateBoardMetadata {
            board_id,
            notification_packages,
            expected_board_generation,
        } => candidate
            .update_board_metadata(&board_id, notification_packages, expected_board_generation)
            .map(|_| ()),
        MirrorOp::RecordPackageEvent { package_name } => {
            candidate.record_package_event(&package_name);
            Ok(())
        }
        MirrorOp::ImportDemandInbox {
            epoch,
            rescan_required,
            rescan_event_number,
            entries,
        } => {
            candidate.import_demand_inbox(&epoch, rescan_required, rescan_event_number, &entries);
            Ok(())
        }
        MirrorOp::MarkPending { id, target_keys } => {
            candidate.mark_pending(&id, &target_keys);
            Ok(())
        }
        MirrorOp::ClearPending {
            id,
            target_key,
            expected_revision,
            expected_source_seq,
        } => {
            candidate.clear_pending(&id, &target_key, expected_revision, expected_source_seq);
            Ok(())
        }
        MirrorOp::ClaimAttempt {
            rule_id,
            target_key,
            claim_ttl_ms,
            force,
            expected_checkpoint_version,
        } => match candidate.claim_attempt(
            &rule_id,
            &target_key,
            now_ms,
            claim_ttl_ms.unwrap_or(DEFAULT_CLAIM_TTL_MS),
            force,
            expected_checkpoint_version,
        ) {
            Ok(c) => {
                out_claim = Some(c);
                Ok(())
            }
            Err(MirrorError::Deferred {
                eligible_at_ms,
                reason,
            }) => {
                return Ok(MirrorStoreResult {
                    document: committed.to_committed_document(now_ms),
                    claim: None,
                    deferred_until_ms: Some(eligible_at_ms),
                    rejection_reason: Some(reason),
                });
            }
            Err(e) => Err(e),
        },
        MirrorOp::ValidateClaim { .. } => unreachable!(),
        MirrorOp::CompleteClaimSent {
            attempt_id,
            content_key,
            used_full_refresh,
        } => candidate.complete_claim_sent(attempt_id, now_ms, content_key, used_full_refresh),
        MirrorOp::CompleteClaimUnchanged { attempt_id } => {
            candidate.complete_claim_unchanged(attempt_id, now_ms)
        }
        MirrorOp::CompleteClaimFailed { attempt_id } => {
            candidate.complete_claim_failed(attempt_id, now_ms)
        }
        MirrorOp::CompleteClaimDeferred {
            attempt_id,
            retry_delay_ms,
        } => candidate.complete_claim_deferred(attempt_id, now_ms, retry_delay_ms),
        MirrorOp::ReleaseClaim { attempt_id } => {
            candidate.release_claim(attempt_id);
            Ok(())
        }
        MirrorOp::RecordSentDirect {
            id,
            target_key,
            content_key,
            used_full_refresh,
            expected_revision,
        } => {
            candidate.record_sent_direct(
                &id,
                &target_key,
                now_ms,
                content_key,
                used_full_refresh,
                expected_revision,
            );
            Ok(())
        }
        MirrorOp::RecordFailedDirect {
            id,
            target_key,
            expected_revision,
        } => {
            candidate.record_failed_direct(&id, &target_key, now_ms, expected_revision);
            Ok(())
        }
    };

    transition_res.map_err(|e| e.to_string())?;

    let doc = candidate.to_committed_document(now_ms);
    if candidate.state_generation != prev_gen {
        // Atomic commit to disk BEFORE replacing committed memory!
        write_document_atomic(path, &doc)?;
        guard.committed = Some(candidate);
    }

    Ok(MirrorStoreResult {
        document: doc,
        claim: out_claim,
        deferred_until_ms: None,
        rejection_reason: None,
    })
}

/// Helper for tests and Kotlin-parity verification: parses ONLY the wake plan
/// from a committed document JSON string.
pub fn parse_wake_plan_only(raw: &str) -> Result<WakeupPlan, MirrorError> {
    MirrorState::from_committed_json(raw).map(|d| d.wake_plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use od_host::mirror_core::MirrorRuleKind;

    fn temp_store_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "od145_test_{}_{}_{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("mirror_state_v1.json")
    }

    #[test]
    fn simultaneous_startup_imports_legacy_once_and_restart_never_resurrects() {
        let path = temp_store_path("simul_init");
        let legacy_rules = r#"[{"id":"notif:com.dexcom.g7","kind":"notification","sourceId":"com.dexcom.g7","label":"Dexcom","targetDeviceKeys":["A"],"enabled":true,"minIntervalSeconds":60,"lastSentByTargetMs":{"A":5000}}]"#;
        let legacy_policy =
            r#"{"notificationsEnabled":true,"widgetsEnabled":false,"privacyFilter":"sender"}"#;

        let p1 = path.clone();
        let p2 = path.clone();
        let t1 = std::thread::spawn(move || {
            mirror_store_init(&p1, Some(legacy_rules), Some(legacy_policy), None, 10_000)
        });
        let t2 = std::thread::spawn(move || {
            mirror_store_init(&p2, Some(legacy_rules), Some(legacy_policy), None, 10_000)
        });
        let d1 = t1.join().unwrap().unwrap();
        let d2 = t2.join().unwrap().unwrap();
        assert_eq!(d1.state_generation, 1);
        assert_eq!(d2.state_generation, 1);
        assert_eq!(
            d1.state.rules["notif:com.dexcom.g7"].last_sent_by_target_ms["A"],
            5000
        );
        assert_eq!(d1.state.policy.privacy_filter, MirrorPrivacy::Sender);
        assert!(!d1.state.policy.widgets_enabled);

        // Delete the rule, then simulate full process restart with stale legacy keys still present.
        mirror_store_mutate(
            &path,
            MirrorOp::RemoveRule {
                id: "notif:com.dexcom.g7".to_owned(),
                expected_revision: None,
            },
            20_000,
        )
        .unwrap();
        reset_in_memory_slot(&path);

        let restarted =
            mirror_store_init(&path, Some(legacy_rules), Some(legacy_policy), None, 30_000)
                .unwrap();
        assert!(restarted.state.rules.is_empty());
        assert!(!restarted.wake_plan.has_enabled_rules);
        assert!(restarted.state.legacy_migrated);

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn unsupported_future_schema_fails_closed_without_overwriting_disk() {
        let path = temp_store_path("future_schema");
        let future_json = r#"{"schemaVersion":99,"stateGeneration":5,"wakePlan":{},"state":{}}"#;
        std::fs::write(&path, future_json).unwrap();

        let err = mirror_store_init(&path, None, None, None, 1_000).unwrap_err();
        assert!(err.contains("unsupported mirror schema version 99"));
        // File on disk must be untouched!
        assert_eq!(std::fs::read_to_string(&path).unwrap(), future_json);
        // Subsequent mutations fail closed too.
        assert!(mirror_store_snapshot(&path, 2_000).is_err());

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn write_failure_preserves_previous_committed_memory_snapshot() {
        let path = temp_store_path("write_fail");
        let init_doc = mirror_store_init(&path, None, None, None, 1_000).unwrap();
        assert_eq!(init_doc.state_generation, 1);

        // Make parent directory read-only so writing the temp file fails!
        let parent = path.parent().unwrap();
        let mut perms = std::fs::metadata(parent).unwrap().permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            perms.set_mode(0o555);
            std::fs::set_permissions(parent, perms).unwrap();

            let err = mirror_store_mutate(
                &path,
                MirrorOp::SetPolicy {
                    notifications_enabled: false,
                    widgets_enabled: false,
                    privacy_filter: MirrorPrivacy::Icon,
                    expected_policy_generation: None,
                },
                2_000,
            );
            assert!(err.is_err());

            // Restore permissions before checking / cleaning up.
            let mut rw = std::fs::metadata(parent).unwrap().permissions();
            rw.set_mode(0o755);
            std::fs::set_permissions(parent, rw).unwrap();

            // Committed memory MUST still reflect generation 1 (notificationsEnabled=true)!
            let snap = mirror_store_snapshot(&path, 3_000).unwrap();
            assert_eq!(snap.state_generation, 1);
            assert!(snap.state.policy.notifications_enabled);

            // Restart BEFORE initial commit boundary: failed initial write leaves no
            // committed file; after restart & writable dir, legacy still imports once.
            let fresh_dir = temp_store_path("before_commit")
                .parent()
                .unwrap()
                .to_path_buf();
            let fresh_path = fresh_dir.join("mirror_state_v1.json");
            let mut ro = std::fs::metadata(&fresh_dir).unwrap().permissions();
            ro.set_mode(0o555);
            std::fs::set_permissions(&fresh_dir, ro).unwrap();
            let legacy_rules = r#"[{"id":"n1","kind":"notification","sourceId":"com.dexcom.g7","targetDeviceKeys":["A"],"enabled":true}]"#;
            assert!(mirror_store_init(&fresh_path, Some(legacy_rules), None, None, 1_000).is_err());
            assert!(!fresh_path.exists());
            let mut rw2 = std::fs::metadata(&fresh_dir).unwrap().permissions();
            rw2.set_mode(0o755);
            std::fs::set_permissions(&fresh_dir, rw2).unwrap();
            reset_in_memory_slot(&fresh_path);
            let recovered =
                mirror_store_init(&fresh_path, Some(legacy_rules), None, None, 2_000).unwrap();
            assert!(recovered.state.rules.contains_key("n1"));
            assert!(recovered.state.legacy_migrated);
            let _ = std::fs::remove_dir_all(&fresh_dir);
        }

        let _ = std::fs::remove_dir_all(parent);
    }

    #[test]
    fn concurrent_disable_vs_checkpoint_and_wake_plan_header_order() {
        let path = temp_store_path("concurrent_disable");
        mirror_store_init(&path, None, None, None, 1_000).unwrap();
        let res = mirror_store_mutate(
            &path,
            MirrorOp::UpsertRule {
                rule: MirrorRuleUpsert {
                    id: "x".to_owned(),
                    kind: MirrorRuleKind::Notification,
                    source_id: "src".to_owned(),
                    label: "x".to_owned(),
                    target_device_keys: vec!["A".to_owned()],
                    enabled: true,
                    min_interval_seconds: 60,
                    max_interval_seconds: None,
                    watch_region: None,
                    privacy_filter: MirrorPrivacy::Full,
                    auto_contrast: false,
                    algorithm: "floyd_steinberg".to_owned(),
                    refresh_mode: "fast".to_owned(),
                    full_refresh_every: 5,
                    only_on_update: true,
                    base_revision: None,
                },
            },
            2_000,
        )
        .unwrap();
        let rev1 = res.document.state.rules["x"].revision;

        // Claim attempt under rev1, then UI disables x (bumping revision), then bg tries to complete.
        let claimed = mirror_store_mutate(
            &path,
            MirrorOp::ClaimAttempt {
                rule_id: "x".to_owned(),
                target_key: "A".to_owned(),
                claim_ttl_ms: Some(60_000),
                force: false,
                expected_checkpoint_version: Some(0),
            },
            3_000,
        )
        .unwrap();
        let attempt_id = claimed.claim.unwrap().attempt_id;

        mirror_store_mutate(
            &path,
            MirrorOp::SetRuleEnabled {
                id: "x".to_owned(),
                enabled: false,
                expected_revision: Some(rev1),
            },
            4_000,
        )
        .unwrap();

        let stale_complete = mirror_store_mutate(
            &path,
            MirrorOp::CompleteClaimSent {
                attempt_id,
                content_key: Some("sig".into()),
                used_full_refresh: true,
            },
            5_000,
        );
        assert!(stale_complete.is_err());

        // Direct record_sent with stale rev1 also rejected and leaves disabled!
        mirror_store_mutate(
            &path,
            MirrorOp::RecordSentDirect {
                id: "x".to_owned(),
                target_key: "A".to_owned(),
                content_key: Some("sig".into()),
                used_full_refresh: true,
                expected_revision: Some(rev1),
            },
            6_000,
        )
        .unwrap();
        let final_doc = mirror_store_snapshot(&path, 7_000).unwrap();
        assert!(!final_doc.state.rules["x"].enabled);
        assert!(final_doc.state.rules["x"].last_sent_by_target_ms.is_empty());

        // Verify wakePlan precedes state in the serialized JSON on disk (for streaming Kotlin reader).
        let disk = std::fs::read_to_string(&path).unwrap();
        let wake_pos = disk.find("\"wakePlan\"").unwrap();
        let state_pos = disk.find("\"state\"").unwrap();
        assert!(wake_pos < state_pos);

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn deferred_claim_returns_typed_deadline_and_persists_across_restart() {
        let path = temp_store_path("deferred_restart");
        let legacy_layouts = r#"[{"id":"b1","name":"Dash","items":[{"id":"i1","kind":"notification","sourceId":"com.dexcom.g7"}]}]"#;
        let init = mirror_store_init(&path, None, None, Some(legacy_layouts), 1_000).unwrap();
        assert!(init.state.boards.contains_key("b1"));

        mirror_store_mutate(
            &path,
            MirrorOp::UpsertRule {
                rule: MirrorRuleUpsert {
                    id: "r1".to_owned(),
                    kind: MirrorRuleKind::Notification,
                    source_id: "com.dexcom.g7".to_owned(),
                    label: "Dex".to_owned(),
                    target_device_keys: vec!["A".to_owned()],
                    enabled: true,
                    min_interval_seconds: 60,
                    max_interval_seconds: Some(120),
                    watch_region: None,
                    privacy_filter: MirrorPrivacy::Full,
                    auto_contrast: false,
                    algorithm: "floyd_steinberg".to_owned(),
                    refresh_mode: "fast".to_owned(),
                    full_refresh_every: 5,
                    only_on_update: true,
                    base_revision: None,
                },
            },
            1_000,
        )
        .unwrap();

        let c1 = mirror_store_mutate(
            &path,
            MirrorOp::ClaimAttempt {
                rule_id: "r1".to_owned(),
                target_key: "A".to_owned(),
                claim_ttl_ms: Some(60_000),
                force: false,
                expected_checkpoint_version: Some(0),
            },
            1_000,
        )
        .unwrap();
        mirror_store_mutate(
            &path,
            MirrorOp::CompleteClaimDeferred {
                attempt_id: c1.claim.unwrap().attempt_id,
                retry_delay_ms: 5_000,
            },
            1_000,
        )
        .unwrap();

        // Simulate full restart -> deferral & next deadline survive and block early claim!
        reset_in_memory_slot(&path);
        let booted = mirror_store_init(&path, None, None, None, 2_000).unwrap();
        assert_eq!(booted.wake_plan.next_global_wake_at_ms, Some(6_000));
        let early = mirror_store_mutate(
            &path,
            MirrorOp::ClaimAttempt {
                rule_id: "r1".to_owned(),
                target_key: "A".to_owned(),
                claim_ttl_ms: Some(60_000),
                force: false,
                expected_checkpoint_version: Some(0),
            },
            5_999,
        )
        .unwrap();
        assert!(early.claim.is_none());
        assert_eq!(early.deferred_until_ms, Some(6_000));

        // At 6_000 claim succeeds, unchanged resolution clears retry_after across restart!
        let ok = mirror_store_mutate(
            &path,
            MirrorOp::ClaimAttempt {
                rule_id: "r1".to_owned(),
                target_key: "A".to_owned(),
                claim_ttl_ms: Some(60_000),
                force: false,
                expected_checkpoint_version: Some(0),
            },
            6_000,
        )
        .unwrap();
        mirror_store_mutate(
            &path,
            MirrorOp::CompleteClaimUnchanged {
                attempt_id: ok.claim.unwrap().attempt_id,
            },
            6_000,
        )
        .unwrap();
        reset_in_memory_slot(&path);
        let after = mirror_store_init(&path, None, None, None, 7_000).unwrap();
        assert_eq!(after.wake_plan.next_global_wake_at_ms, None);

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn od146_import_demand_inbox_is_idempotent_across_restart_and_epoch_rotation() {
        let path = temp_store_path("od146_inbox_import");
        mirror_store_init(&path, None, None, None, 1_000).unwrap();

        // Create a notification rule with two targets A (60s) and B (60s), plus
        // a mixed layout board referencing com.dexcom.g7.
        mirror_store_mutate(
            &path,
            MirrorOp::SaveBoard {
                board_id: "b1".to_owned(),
                board_json: serde_json::json!({
                    "id": "b1",
                    "name": "Mix",
                    "items": [
                        {"id": "i1", "kind": "notification", "sourceId": "com.dexcom.g7"}
                    ]
                }),
                expected_board_generation: None,
            },
            1_000,
        )
        .unwrap();

        mirror_store_mutate(
            &path,
            MirrorOp::UpsertRule {
                rule: MirrorRuleUpsert {
                    id: "notif:com.dexcom.g7".to_owned(),
                    kind: MirrorRuleKind::Notification,
                    source_id: "com.dexcom.g7".to_owned(),
                    label: "Dex".to_owned(),
                    target_device_keys: vec!["A".to_owned(), "B".to_owned()],
                    enabled: true,
                    min_interval_seconds: 60,
                    max_interval_seconds: None,
                    watch_region: None,
                    privacy_filter: MirrorPrivacy::Full,
                    auto_contrast: false,
                    algorithm: "floyd_steinberg".to_owned(),
                    refresh_mode: "fast".to_owned(),
                    full_refresh_every: 5,
                    only_on_update: true,
                    base_revision: None,
                },
            },
            1_000,
        )
        .unwrap();

        // Baseline send on both A and B at t=1_000.
        for target in ["A", "B"] {
            let c = mirror_store_mutate(
                &path,
                MirrorOp::ClaimAttempt {
                    rule_id: "notif:com.dexcom.g7".to_owned(),
                    target_key: target.to_owned(),
                    claim_ttl_ms: Some(60_000),
                    force: false,
                    expected_checkpoint_version: Some(0),
                },
                1_000,
            )
            .unwrap();
            mirror_store_mutate(
                &path,
                MirrorOp::CompleteClaimSent {
                    attempt_id: c.claim.unwrap().attempt_id,
                    content_key: Some("sig-1".to_owned()),
                    used_full_refresh: true,
                },
                1_000,
            )
            .unwrap();
        }

        // First import of native inbox event #1 at t=10_000 marks both A & B pending
        // and schedules wake at t=61_000.
        let imp1 = mirror_store_mutate(
            &path,
            MirrorOp::ImportDemandInbox {
                epoch: "epoch-1".to_owned(),
                rescan_required: false,
                rescan_event_number: 0,
                entries: vec![DemandInboxEntry {
                    package_name: "com.dexcom.g7".to_owned(),
                    change_kind: "updated".to_owned(),
                    event_number: 1,
                }],
            },
            10_000,
        )
        .unwrap();
        let seq_after_imp1 = *imp1
            .document
            .state
            .package_sequences
            .get("com.dexcom.g7")
            .unwrap();
        assert_eq!(imp1.document.wake_plan.next_global_wake_at_ms, Some(61_000));
        let gen_after_imp1 = imp1.document.state_generation;

        // Simulate crash before native inbox ack -> restart and duplicate import of
        // the exact same (epoch-1, event #1) MUST be a strict no-op!
        reset_in_memory_slot(&path);
        mirror_store_init(&path, None, None, None, 11_000).unwrap();
        let imp_dup = mirror_store_mutate(
            &path,
            MirrorOp::ImportDemandInbox {
                epoch: "epoch-1".to_owned(),
                rescan_required: false,
                rescan_event_number: 0,
                entries: vec![DemandInboxEntry {
                    package_name: "com.dexcom.g7".to_owned(),
                    change_kind: "updated".to_owned(),
                    event_number: 1,
                }],
            },
            11_000,
        )
        .unwrap();
        assert_eq!(
            imp_dup
                .document
                .state
                .package_sequences
                .get("com.dexcom.g7"),
            Some(&seq_after_imp1)
        );
        assert_eq!(imp_dup.document.state_generation, gen_after_imp1);

        // Two engines racing to claim target A: first wins, second gets AlreadyClaimed,
        // while target B can still be claimed concurrently!
        let claim_a1 = mirror_store_mutate(
            &path,
            MirrorOp::ClaimAttempt {
                rule_id: "notif:com.dexcom.g7".to_owned(),
                target_key: "A".to_owned(),
                claim_ttl_ms: Some(60_000),
                force: false,
                expected_checkpoint_version: Some(1),
            },
            61_000,
        )
        .unwrap();
        assert!(claim_a1.claim.is_some());

        let claim_a2 = mirror_store_mutate(
            &path,
            MirrorOp::ClaimAttempt {
                rule_id: "notif:com.dexcom.g7".to_owned(),
                target_key: "A".to_owned(),
                claim_ttl_ms: Some(60_000),
                force: false,
                expected_checkpoint_version: Some(1),
            },
            61_000,
        );
        assert!(claim_a2.is_err());

        let claim_b1 = mirror_store_mutate(
            &path,
            MirrorOp::ClaimAttempt {
                rule_id: "notif:com.dexcom.g7".to_owned(),
                target_key: "B".to_owned(),
                claim_ttl_ms: Some(60_000),
                force: false,
                expected_checkpoint_version: Some(1),
            },
            61_000,
        )
        .unwrap();
        assert!(claim_b1.claim.is_some());

        // New event #2 arrives while A is mid-send -> completing A MUST keep A pending
        // for the newer event instead of clearing it!
        mirror_store_mutate(
            &path,
            MirrorOp::ImportDemandInbox {
                epoch: "epoch-1".to_owned(),
                rescan_required: false,
                rescan_event_number: 0,
                entries: vec![DemandInboxEntry {
                    package_name: "com.dexcom.g7".to_owned(),
                    change_kind: "updated".to_owned(),
                    event_number: 2,
                }],
            },
            62_000,
        )
        .unwrap();

        let done_a = mirror_store_mutate(
            &path,
            MirrorOp::CompleteClaimSent {
                attempt_id: claim_a1.claim.unwrap().attempt_id,
                content_key: Some("sig-2".to_owned()),
                used_full_refresh: false,
            },
            63_000,
        )
        .unwrap();
        let rule_after_a = done_a
            .document
            .state
            .rules
            .get("notif:com.dexcom.g7")
            .unwrap();
        assert!(rule_after_a.pending_targets.contains("A"));
        assert!(rule_after_a.pending_targets.contains("B"));

        let done_b = mirror_store_mutate(
            &path,
            MirrorOp::CompleteClaimSent {
                attempt_id: claim_b1.claim.unwrap().attempt_id,
                content_key: Some("sig-2".to_owned()),
                used_full_refresh: false,
            },
            63_000,
        )
        .unwrap();
        let rule_after = done_b
            .document
            .state
            .rules
            .get("notif:com.dexcom.g7")
            .unwrap();
        assert!(rule_after.pending_targets.contains("A"));
        assert!(rule_after.pending_targets.contains("B"));
        assert_eq!(
            done_b.document.wake_plan.next_global_wake_at_ms,
            Some(123_000)
        );

        // Fresh inbox epoch (e.g. corrupt-file recovery) with rescan_required marks
        // active rules pending again even with event_number == 1.
        let rescan = mirror_store_mutate(
            &path,
            MirrorOp::ImportDemandInbox {
                epoch: "epoch-2".to_owned(),
                rescan_required: true,
                rescan_event_number: 1,
                entries: vec![],
            },
            130_000,
        )
        .unwrap();
        assert_eq!(
            rescan.document.state.imported_inbox_epoch.as_deref(),
            Some("epoch-2")
        );
        assert_eq!(rescan.document.state.imported_rescan_event, 1);

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
