//! Deterministic [`WakeupPlan`] and committed document projection.

use std::collections::{BTreeMap, BTreeSet};

use super::policy::PolicyAccess;
use super::types::{
    CommittedMirrorDocument, MirrorRuleKind, MirrorState, WakeupPlan, WatchRegion,
    MIRROR_SCHEMA_VERSION,
};

#[derive(Clone, Copy, Debug)]
enum PackageWatchCoverage {
    Bounded(WatchRegion),
    Unbounded,
}

impl PackageWatchCoverage {
    fn merge(self, next: Self) -> Self {
        match (self, next) {
            (Self::Unbounded, _) | (_, Self::Unbounded) => Self::Unbounded,
            (Self::Bounded(a), Self::Bounded(b)) => Self::Bounded(WatchRegion {
                left: a.left.min(b.left),
                top: a.top.min(b.top),
                right: a.right.max(b.right),
                bottom: a.bottom.max(b.bottom),
            }),
        }
    }
}

impl MirrorState {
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
        let mut watch_coverage: BTreeMap<String, PackageWatchCoverage> = BTreeMap::new();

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
            match rule.kind {
                MirrorRuleKind::Notification => {
                    let coverage = match rule.watch_region {
                        Some(wr) => PackageWatchCoverage::Bounded(wr.normalized()),
                        None => PackageWatchCoverage::Unbounded,
                    };
                    watch_coverage
                        .entry(rule.source_id.clone())
                        .and_modify(|cur| *cur = cur.merge(coverage))
                        .or_insert(coverage);
                }
                MirrorRuleKind::Layout | MirrorRuleKind::Widget => {
                    for pkg in &pkgs {
                        watch_coverage.insert(pkg.clone(), PackageWatchCoverage::Unbounded);
                    }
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

        let package_watch_regions = watch_coverage
            .into_iter()
            .filter_map(|(pkg, cov)| match cov {
                PackageWatchCoverage::Bounded(region) => Some((pkg, region)),
                PackageWatchCoverage::Unbounded => None,
            })
            .collect();

        let (notifications_enabled, widgets_enabled) = match self.policy.access() {
            PolicyAccess::FailClosed => (false, false),
            PolicyAccess::Open {
                notifications,
                widgets,
            } => (notifications, widgets),
        };

        WakeupPlan {
            schema_version: MIRROR_SCHEMA_VERSION,
            state_generation: self.state_generation,
            has_enabled_rules,
            notifications_enabled,
            widgets_enabled,
            next_global_wake_at_ms: next_global,
            package_eligibility_at_ms: pkg_elig,
            enabled_target_keys: enabled_targets.into_iter().collect(),
            package_watch_regions,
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
}
