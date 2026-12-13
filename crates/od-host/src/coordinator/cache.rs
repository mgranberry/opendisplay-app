//! Bounded completed-job result cache and coalescing progress subscription broker.

use std::collections::{HashMap, HashSet, VecDeque};

use super::types::{CallerId, JobId, JobProgress, SubscribeError, SubscriptionId, TerminalOutcome};

#[derive(Clone, Debug)]
struct CompletedEntry {
    job_id: JobId,
    caller: CallerId,
    outcome: TerminalOutcome,
    completed_at_ms: u64,
}

pub(crate) enum CacheLookup {
    Hit(TerminalOutcome),
    Unauthorized,
    Miss,
}

/// Bounded FIFO cache of terminal job outcomes with count and TTL eviction.
#[derive(Debug)]
pub(crate) struct ResultCache {
    entries: VecDeque<CompletedEntry>,
    max_entries: usize,
    ttl_ms: u64,
}

impl ResultCache {
    pub(crate) fn new(max_entries: usize, ttl_ms: u64) -> Self {
        Self {
            entries: VecDeque::new(),
            max_entries,
            ttl_ms,
        }
    }

    pub(crate) fn next_expiry(&self) -> Option<u64> {
        self.entries
            .front()
            .map(|oldest| oldest.completed_at_ms.saturating_add(self.ttl_ms))
    }

    pub(crate) fn record(
        &mut self,
        now_ms: u64,
        job_id: JobId,
        caller: CallerId,
        outcome: TerminalOutcome,
    ) {
        self.entries.push_back(CompletedEntry {
            job_id,
            caller,
            outcome,
            completed_at_ms: now_ms,
        });
        while self.entries.len() > self.max_entries {
            let _ = self.entries.pop_front();
        }
    }

    pub(crate) fn evict_expired(&mut self, now_ms: u64) {
        while let Some(front) = self.entries.front() {
            if now_ms >= front.completed_at_ms.saturating_add(self.ttl_ms) {
                let _ = self.entries.pop_front();
            } else {
                break;
            }
        }
    }

    pub(crate) fn get_for_caller(
        &mut self,
        now_ms: u64,
        caller: &CallerId,
        job_id: JobId,
    ) -> CacheLookup {
        self.evict_expired(now_ms);
        match self.entries.iter().find(|e| e.job_id == job_id) {
            Some(e) if &e.caller == caller => CacheLookup::Hit(e.outcome.clone()),
            Some(_) => CacheLookup::Unauthorized,
            None => CacheLookup::Miss,
        }
    }

    pub(crate) fn debug_check_invariants(&self, live_job_ids: &HashSet<JobId>) {
        assert!(
            self.entries.len() <= self.max_entries,
            "completed len {} exceeds max_completed_results {}",
            self.entries.len(),
            self.max_entries
        );
        let mut completed_ids = HashSet::new();
        for entry in &self.entries {
            assert!(
                completed_ids.insert(entry.job_id),
                "duplicate completed JobId {:?}",
                entry.job_id
            );
            assert!(
                !live_job_ids.contains(&entry.job_id),
                "JobId {:?} is both live and completed",
                entry.job_id
            );
        }
    }
}

#[derive(Debug)]
struct ProgressSub {
    job_id: JobId,
    latest: Option<JobProgress>,
    terminal: bool,
}

/// Coalescing latest-value progress broker for slow observers.
#[derive(Debug)]
pub(crate) struct ProgressBroker {
    next_sub_id: u64,
    max_subscriptions: usize,
    subscriptions: HashMap<SubscriptionId, ProgressSub>,
}

impl ProgressBroker {
    pub(crate) fn new(max_subscriptions: usize) -> Self {
        Self {
            next_sub_id: 1,
            max_subscriptions,
            subscriptions: HashMap::new(),
        }
    }

    pub(crate) fn subscribe(&mut self, job_id: JobId) -> Result<SubscriptionId, SubscribeError> {
        if self.subscriptions.len() >= self.max_subscriptions {
            self.subscriptions.retain(|_, sub| !sub.terminal);
        }
        if self.subscriptions.len() >= self.max_subscriptions {
            return Err(SubscribeError::TooManySubscriptions);
        }
        let id = SubscriptionId(self.next_sub_id);
        self.next_sub_id = self
            .next_sub_id
            .checked_add(1)
            .ok_or(SubscribeError::TooManySubscriptions)?;
        self.subscriptions.insert(
            id,
            ProgressSub {
                job_id,
                latest: None,
                terminal: false,
            },
        );
        Ok(id)
    }

    pub(crate) fn unsubscribe(&mut self, sub_id: SubscriptionId) {
        self.subscriptions.remove(&sub_id);
    }

    pub(crate) fn evict_job(&mut self, job_id: JobId) {
        self.subscriptions.retain(|_, sub| {
            if sub.job_id == job_id {
                if sub.latest.is_some() {
                    sub.terminal = true;
                    true
                } else {
                    false
                }
            } else {
                true
            }
        });
    }

    pub(crate) fn drain(&mut self, sub_id: SubscriptionId) -> Option<JobProgress> {
        let out = self.subscriptions.get_mut(&sub_id)?.latest.take();
        if self.subscriptions.get(&sub_id).is_some_and(|s| s.terminal) {
            self.subscriptions.remove(&sub_id);
        }
        out
    }

    pub(crate) fn publish(&mut self, progress: JobProgress) {
        for sub in self.subscriptions.values_mut() {
            if sub.job_id == progress.job_id {
                sub.latest = Some(progress.clone());
            }
        }
    }
}
