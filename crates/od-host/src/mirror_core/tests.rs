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
