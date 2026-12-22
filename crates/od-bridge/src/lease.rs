//! Process-wide transport-neutral target lease registry shared by BLE, LAN/TCP,
//! and future OpenDisplay routes (`OD-149` / `OD-162` Item 12).
//!
//! Holds no transport-specific link types; transports register an optional
//! disconnect hook keyed by `(owner_id, job_id)` so forced engine retirement
//! can disconnect active links outside the lease lock.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub(crate) fn next_connection_generation() -> u64 {
    static NEXT_GEN: AtomicU64 = AtomicU64::new(1);
    NEXT_GEN.fetch_add(1, Ordering::Relaxed)
}

/// Allocates a unique process-wide owner ID for a transport controller / engine.
pub fn ble_allocate_owner_id() -> u64 {
    static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);
    NEXT_OWNER.fetch_add(1, Ordering::Relaxed)
}

/// Result of attempting to acquire the process-wide exclusive target lease (`OD-149`).
///
/// Enforces ONE active operation per canonical target across BLE, LAN, and future
/// routes as well as across competing Flutter engines.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TargetLeaseGrant {
    pub acquired: bool,
    pub canonical_target_id: String,
    pub owner_id: u64,
    pub attempt_id: u64,
    pub connection_generation: u64,
    pub holder_owner_id: Option<u64>,
    pub holder_route: Option<String>,
    pub holder_retiring: bool,
}

impl From<od_host::target_lease::TargetLeaseOutcome> for TargetLeaseGrant {
    fn from(o: od_host::target_lease::TargetLeaseOutcome) -> Self {
        Self {
            acquired: o.acquired,
            canonical_target_id: o.canonical_target_id,
            owner_id: o.owner_id,
            attempt_id: o.attempt_id,
            connection_generation: o.connection_generation,
            holder_owner_id: o.holder_owner_id,
            holder_route: o.holder_route,
            holder_retiring: o.holder_retiring,
        }
    }
}

/// Transport-neutral callback invoked outside the lease lock when an owner's
/// active leases are forcibly retired (e.g., headless Flutter engine destroyed).
pub(crate) type DisconnectHook = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Default)]
struct TargetLeaseRegistry {
    leases: od_host::target_lease::TargetLeaseTable,
    disconnect_hooks: HashMap<(u64, u64), DisconnectHook>,
}

fn target_lease_registry() -> &'static Mutex<TargetLeaseRegistry> {
    static REGISTRY: OnceLock<Mutex<TargetLeaseRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(TargetLeaseRegistry::default()))
}

/// Registers a transport-neutral disconnect hook for `(owner_id, job_id)`.
pub(crate) fn register_disconnect_hook(owner_id: u64, job_id: u64, hook: DisconnectHook) {
    let mut reg = target_lease_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    reg.disconnect_hooks.insert((owner_id, job_id), hook);
}

/// Acquires the process-wide exclusive lease for `canonical_target_id` across all
/// routes. Distinct canonical targets never block each other.
pub fn transport_try_acquire_target_lease(
    canonical_target_id: String,
    owner_id: u64,
    attempt_id: u64,
    job_id: u64,
    route_kind: String,
) -> TargetLeaseGrant {
    let mut reg = target_lease_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    reg.leases
        .try_acquire(
            canonical_target_id,
            owner_id,
            attempt_id,
            job_id,
            route_kind,
            next_connection_generation,
        )
        .into()
}

/// Marks an active lease as retiring while keeping the target reservation HELD
/// until cleanup/disconnect completes (`OD-149`).
pub fn transport_mark_lease_retiring(
    canonical_target_id: String,
    owner_id: u64,
    attempt_id: u64,
    connection_generation: u64,
) -> bool {
    let mut reg = target_lease_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    reg.leases.mark_retiring(
        &canonical_target_id,
        owner_id,
        attempt_id,
        connection_generation,
    )
}

/// Releases the target lease iff `(owner_id, attempt_id, connection_generation)`
/// all match. Must only be called AFTER disconnect/cleanup completes (`OD-149`).
pub fn transport_release_target_lease(
    canonical_target_id: String,
    owner_id: u64,
    attempt_id: u64,
    connection_generation: u64,
) -> bool {
    let mut reg = target_lease_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(removed) = reg.leases.release(
        &canonical_target_id,
        owner_id,
        attempt_id,
        connection_generation,
    ) {
        reg.disconnect_hooks
            .remove(&(removed.owner_id, removed.job_id));
        true
    } else {
        false
    }
}

/// Releases the target lease iff currently held by `(owner_id, job_id)`.
pub(crate) fn release_by_owner_job(device_key: &str, owner_id: u64, job_id: u64) -> bool {
    let mut reg = target_lease_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if reg
        .leases
        .release_by_owner_job(device_key, owner_id, job_id)
    {
        reg.disconnect_hooks.remove(&(owner_id, job_id));
        true
    } else {
        false
    }
}

/// Forcibly retires all target leases owned by `owner_id`. Cancels active jobs
/// and invokes registered transport disconnect hooks outside the lease lock
/// before returning the number of retired leases.
pub fn transport_retire_owner_leases(owner_id: u64) -> u32 {
    let (retired_jobs, hooks_to_invoke) = {
        let mut reg = target_lease_registry()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let jobs = reg.leases.retire_owner(owner_id);
        let mut hooks = Vec::new();
        reg.disconnect_hooks.retain(|(link_owner, _), hook| {
            if *link_owner == owner_id {
                hooks.push(Arc::clone(hook));
                false
            } else {
                true
            }
        });
        (jobs, hooks)
    };

    for job_id in &retired_jobs {
        if *job_id > 0 {
            let _ = crate::api::cancel_upload(*job_id);
        }
    }
    for hook in hooks_to_invoke {
        hook("owner_engine_destroyed");
    }
    u32::try_from(retired_jobs.len()).unwrap_or(u32::MAX)
}

/// Returns the number of currently active process-wide target leases.
pub fn transport_active_lease_count() -> u32 {
    let reg = target_lease_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    u32::try_from(reg.leases.len()).unwrap_or(u32::MAX)
}

/// Returns `true` if `canonical_target_id` currently has an active or retiring lease.
pub fn transport_is_target_leased(canonical_target_id: String) -> bool {
    let reg = target_lease_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    reg.leases.is_leased(&canonical_target_id)
}

/// RAII lease guard used by direct Rust route entrypoints when no outer caller
/// lease is already held for `(canonical_target_id, job_id)`.
pub(crate) struct ScopedTargetLease {
    canonical_target_id: String,
    owner_id: u64,
    attempt_id: u64,
    connection_generation: u64,
}

impl Drop for ScopedTargetLease {
    fn drop(&mut self) {
        let _ = transport_release_target_lease(
            self.canonical_target_id.clone(),
            self.owner_id,
            self.attempt_id,
            self.connection_generation,
        );
    }
}

/// Ensures `canonical_target_id` is either already leased by `job_id` (from an outer
/// `TransportRunner` admission) or acquires a scoped RAII lease for direct Rust callers.
/// Rejects immediately if another job holds the target.
pub(crate) fn check_or_acquire_route_lease(
    canonical_target_id: &str,
    job_id: u64,
    route_kind: &str,
) -> Result<Option<ScopedTargetLease>, String> {
    let mut reg = target_lease_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match reg.leases.check_or_acquire_route(
        canonical_target_id,
        job_id,
        route_kind,
        next_connection_generation,
    )? {
        None => Ok(None),
        Some(connection_generation) => Ok(Some(ScopedTargetLease {
            canonical_target_id: canonical_target_id.to_owned(),
            owner_id: 0,
            attempt_id: job_id,
            connection_generation,
        })),
    }
}
