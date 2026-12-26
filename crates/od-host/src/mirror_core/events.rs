//! Notification event sequencing, demand inbox import, target appearance, and pending flags.

use std::collections::BTreeSet;

use crate::mirror_kernel::{inbox_entry_should_accept, inbox_rescan_should_accept};

use super::types::{DemandInboxEntry, MirrorRule, MirrorRuleKind, MirrorState};

fn normalize_mac_key(raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix("ble:")
        .or_else(|| trimmed.strip_prefix("BLE:"))
        .unwrap_or(trimmed)
        .to_ascii_uppercase()
}

impl MirrorState {
    pub(super) fn rule_interested_packages(&self, rule: &MirrorRule) -> Vec<String> {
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

    pub(super) fn rule_source_seq(&self, rule: &MirrorRule) -> u64 {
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

    /// Records a new notification event for `package_name` using a single
    /// globally monotonic event sequence and marks all targets of interested
    /// enabled rules pending.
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
            self.bump_state_generation();
            accepted = accepted.saturating_add(1);
        } else if epoch_changed && accepted == 0 {
            self.bump_state_generation();
        }

        accepted
    }

    /// Clears failure backoff and retry floor for any enabled, policy-allowed
    /// rule targeting `target_mac` and marks the target pending for immediate
    /// catch-up flush (`OD-142`).
    pub fn record_target_appeared(&mut self, target_mac: &str) -> bool {
        let needle = normalize_mac_key(target_mac);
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
            let Some(rule) = self.rules.get_mut(&id) else {
                continue;
            };
            let matching: Vec<String> = rule
                .target_device_keys
                .iter()
                .filter(|k| normalize_mac_key(k) == needle)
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
}
