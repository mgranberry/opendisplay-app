//! Process-agnostic canonical target-lease table (`OD-149`).
//!
//! Enforces ONE active operation per canonical target across BLE and LAN routes
//! and across competing engines/owners. All slot transitions delegate directly
//! to the Kani-verified scalar kernels in [`crate::mirror_kernel`].

use std::collections::HashMap;

use crate::mirror_kernel::{
    lease_check_or_acquire_route, lease_mark_retiring, lease_release, lease_retire_owner,
    lease_try_acquire, RouteLeaseDecision, TargetLeaseSlot,
};

/// Result of attempting to acquire an exclusive target lease.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TargetLeaseOutcome {
    pub acquired: bool,
    pub canonical_target_id: String,
    pub owner_id: u64,
    pub attempt_id: u64,
    pub connection_generation: u64,
    pub holder_owner_id: Option<u64>,
    pub holder_route: Option<String>,
    pub holder_retiring: bool,
}

#[derive(Clone, Debug)]
struct TargetLeaseEntry {
    slot: TargetLeaseSlot,
    route_kind: String,
}

/// Pure, in-memory map of canonical target IDs to exclusive [`TargetLeaseSlot`]s.
///
/// Reusable across `od-bridge`, `od-host` CLI/daemons, and WASM without global
/// state or transport-specific handles.
#[derive(Clone, Debug, Default)]
pub struct TargetLeaseTable {
    leases: HashMap<String, TargetLeaseEntry>,
}

impl TargetLeaseTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn try_acquire<F: FnOnce() -> u64>(
        &mut self,
        canonical_target_id: String,
        owner_id: u64,
        attempt_id: u64,
        job_id: u64,
        route_kind: String,
        next_gen: F,
    ) -> TargetLeaseOutcome {
        let mut slot = self.leases.get(&canonical_target_id).map(|e| e.slot);
        if let Some(connection_generation) =
            lease_try_acquire(&mut slot, next_gen, owner_id, attempt_id, job_id)
        {
            if let Some(acquired_slot) = slot {
                self.leases.insert(
                    canonical_target_id.clone(),
                    TargetLeaseEntry {
                        slot: acquired_slot,
                        route_kind,
                    },
                );
            }
            TargetLeaseOutcome {
                acquired: true,
                canonical_target_id,
                owner_id,
                attempt_id,
                connection_generation,
                holder_owner_id: Some(owner_id),
                holder_route: None,
                holder_retiring: false,
            }
        } else {
            let existing = self.leases.get(&canonical_target_id);
            TargetLeaseOutcome {
                acquired: false,
                canonical_target_id,
                owner_id,
                attempt_id,
                connection_generation: 0,
                holder_owner_id: existing.map(|e| e.slot.owner_id),
                holder_route: existing.map(|e| e.route_kind.clone()),
                holder_retiring: existing.is_some_and(|e| e.slot.retiring),
            }
        }
    }

    pub fn mark_retiring(
        &mut self,
        canonical_target_id: &str,
        owner_id: u64,
        attempt_id: u64,
        connection_generation: u64,
    ) -> bool {
        let Some(entry) = self.leases.get_mut(canonical_target_id) else {
            return false;
        };
        let mut slot = Some(entry.slot);
        let updated = lease_mark_retiring(&mut slot, owner_id, attempt_id, connection_generation);
        if updated {
            if let Some(updated_slot) = slot {
                entry.slot = updated_slot;
            }
        }
        updated
    }

    /// Releases the lease iff `(owner_id, attempt_id, connection_generation)` all match,
    /// returning the removed [`TargetLeaseSlot`] on success.
    pub fn release(
        &mut self,
        canonical_target_id: &str,
        owner_id: u64,
        attempt_id: u64,
        connection_generation: u64,
    ) -> Option<TargetLeaseSlot> {
        let mut slot = self.leases.get(canonical_target_id).map(|e| e.slot);
        if lease_release(&mut slot, owner_id, attempt_id, connection_generation) {
            self.leases.remove(canonical_target_id).map(|e| e.slot)
        } else {
            None
        }
    }

    /// Releases the lease iff `(owner_id, job_id)` match (compatibility helper for
    /// legacy BLE-only callers).
    pub fn release_by_owner_job(
        &mut self,
        canonical_target_id: &str,
        owner_id: u64,
        job_id: u64,
    ) -> bool {
        let matches = self
            .leases
            .get(canonical_target_id)
            .is_some_and(|e| e.slot.owner_id == owner_id && e.slot.job_id == job_id);
        if matches {
            self.leases.remove(canonical_target_id);
            true
        } else {
            false
        }
    }

    /// Retires all leases held by `owner_id`, returning their `job_id`s.
    pub fn retire_owner(&mut self, owner_id: u64) -> Vec<u64> {
        let mut jobs = Vec::new();
        self.leases.retain(|_, entry| {
            let mut slot = Some(entry.slot);
            if let Some(job_id) = lease_retire_owner(&mut slot, owner_id) {
                jobs.push(job_id);
                false
            } else {
                true
            }
        });
        jobs
    }

    /// Re-entrant check or scoped acquire for direct route entrypoints.
    pub fn check_or_acquire_route<F: FnOnce() -> u64>(
        &mut self,
        canonical_target_id: &str,
        job_id: u64,
        route_kind: &str,
        next_gen: F,
    ) -> Result<Option<u64>, String> {
        let mut slot = self.leases.get(canonical_target_id).map(|e| e.slot);
        match lease_check_or_acquire_route(&mut slot, next_gen, job_id) {
            RouteLeaseDecision::AlreadyHeldBySameJob => Ok(None),
            RouteLeaseDecision::Busy => {
                let (holder_owner, holder_route) = self
                    .leases
                    .get(canonical_target_id)
                    .map(|e| (e.slot.owner_id, e.route_kind.as_str()))
                    .unwrap_or((0, "unknown"));
                Err(format!(
                    "device busy: target '{}' is leased by owner {} on route '{}'",
                    canonical_target_id, holder_owner, holder_route
                ))
            }
            RouteLeaseDecision::AcquiredScoped(connection_generation) => {
                if let Some(acquired_slot) = slot {
                    self.leases.insert(
                        canonical_target_id.to_owned(),
                        TargetLeaseEntry {
                            slot: acquired_slot,
                            route_kind: route_kind.to_owned(),
                        },
                    );
                }
                Ok(Some(connection_generation))
            }
        }
    }

    pub fn len(&self) -> usize {
        self.leases.len()
    }

    pub fn is_empty(&self) -> bool {
        self.leases.is_empty()
    }

    pub fn is_leased(&self, canonical_target_id: &str) -> bool {
        self.leases.contains_key(canonical_target_id)
    }
}
