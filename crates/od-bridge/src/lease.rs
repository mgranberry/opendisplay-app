//! Process-wide transport-neutral target lease registry shared by BLE, LAN/TCP,
//! and future OpenDisplay routes (`OD-149` / `OD-162` Item 12).
//!
//! Holds no transport-specific link types; transports register an optional
//! disconnect hook keyed by `(owner_id, job_id)` so forced engine retirement
//! can disconnect active links outside the lease lock.

#[cfg(all(test, loom))]
use loom::sync::{
    atomic::{AtomicU64, Ordering},
    Mutex,
};
use std::collections::HashMap;
#[cfg(not(all(test, loom)))]
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Mutex,
};
use std::sync::{Arc, OnceLock};

/// Allocates a unique process-wide owner ID for a transport controller / engine.
pub fn ble_allocate_owner_id() -> u64 {
    static NEXT_OWNER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT_OWNER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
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
struct TargetLeaseState {
    leases: od_host::target_lease::TargetLeaseTable,
    disconnect_hooks: HashMap<(u64, u64), DisconnectHook>,
}

/// Thread-safe target lease registry owning monotonic connection generations,
/// the canonical [`od_host::target_lease::TargetLeaseTable`], and per-owner
/// disconnect hooks.
pub(crate) struct TargetLeaseRegistry {
    next_gen: AtomicU64,
    state: Mutex<TargetLeaseState>,
}

impl TargetLeaseRegistry {
    pub(crate) fn new() -> Self {
        Self {
            next_gen: AtomicU64::new(1),
            state: Mutex::new(TargetLeaseState::default()),
        }
    }

    pub(crate) fn next_generation(&self) -> u64 {
        self.next_gen.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn register_disconnect_hook(
        &self,
        owner_id: u64,
        job_id: u64,
        hook: DisconnectHook,
    ) {
        let mut reg = self.state.lock().unwrap_or_else(|e| e.into_inner());
        reg.disconnect_hooks.insert((owner_id, job_id), hook);
    }

    pub(crate) fn try_acquire(
        &self,
        canonical_target_id: String,
        owner_id: u64,
        attempt_id: u64,
        job_id: u64,
        route_kind: String,
    ) -> TargetLeaseGrant {
        let mut reg = self.state.lock().unwrap_or_else(|e| e.into_inner());
        reg.leases
            .try_acquire(
                canonical_target_id,
                owner_id,
                attempt_id,
                job_id,
                route_kind,
                || self.next_generation(),
            )
            .into()
    }

    pub(crate) fn mark_retiring(
        &self,
        canonical_target_id: &str,
        owner_id: u64,
        attempt_id: u64,
        connection_generation: u64,
    ) -> bool {
        let mut reg = self.state.lock().unwrap_or_else(|e| e.into_inner());
        reg.leases.mark_retiring(
            canonical_target_id,
            owner_id,
            attempt_id,
            connection_generation,
        )
    }

    pub(crate) fn release(
        &self,
        canonical_target_id: &str,
        owner_id: u64,
        attempt_id: u64,
        connection_generation: u64,
    ) -> bool {
        let mut reg = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(removed) = reg.leases.release(
            canonical_target_id,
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

    pub(crate) fn release_by_owner_job(
        &self,
        device_key: &str,
        owner_id: u64,
        job_id: u64,
    ) -> bool {
        let mut reg = self.state.lock().unwrap_or_else(|e| e.into_inner());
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

    /// Retires all target leases owned by `owner_id`, invoking `on_cancel_job`
    /// and any registered disconnect hooks strictly outside the mutex.
    pub(crate) fn retire_owner_with<F: FnMut(u64)>(
        &self,
        owner_id: u64,
        mut on_cancel_job: F,
    ) -> u32 {
        let (retired_jobs, hooks_to_invoke) = {
            let mut reg = self.state.lock().unwrap_or_else(|e| e.into_inner());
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
                on_cancel_job(*job_id);
            }
        }
        for hook in hooks_to_invoke {
            hook("owner_engine_destroyed");
        }
        u32::try_from(retired_jobs.len()).unwrap_or(u32::MAX)
    }

    pub(crate) fn active_lease_count(&self) -> u32 {
        let reg = self.state.lock().unwrap_or_else(|e| e.into_inner());
        u32::try_from(reg.leases.len()).unwrap_or(u32::MAX)
    }

    pub(crate) fn is_target_leased(&self, canonical_target_id: &str) -> bool {
        let reg = self.state.lock().unwrap_or_else(|e| e.into_inner());
        reg.leases.is_leased(canonical_target_id)
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn check_or_acquire_route<'a>(
        &'a self,
        canonical_target_id: &str,
        job_id: u64,
        route_kind: &str,
    ) -> Result<Option<ScopedTargetLease<'a>>, String> {
        let mut reg = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match reg
            .leases
            .check_or_acquire_route(canonical_target_id, job_id, route_kind, || {
                self.next_generation()
            })? {
            None => Ok(None),
            Some(connection_generation) => Ok(Some(ScopedTargetLease {
                registry: self,
                canonical_target_id: canonical_target_id.to_owned(),
                owner_id: 0,
                attempt_id: job_id,
                connection_generation,
            })),
        }
    }
}

fn target_lease_registry() -> &'static TargetLeaseRegistry {
    static REGISTRY: OnceLock<TargetLeaseRegistry> = OnceLock::new();
    REGISTRY.get_or_init(TargetLeaseRegistry::new)
}

/// Registers a transport-neutral disconnect hook for `(owner_id, job_id)`.
pub(crate) fn register_disconnect_hook(owner_id: u64, job_id: u64, hook: DisconnectHook) {
    target_lease_registry().register_disconnect_hook(owner_id, job_id, hook);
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
    target_lease_registry().try_acquire(
        canonical_target_id,
        owner_id,
        attempt_id,
        job_id,
        route_kind,
    )
}

/// Marks an active lease as retiring while keeping the target reservation HELD
/// until cleanup/disconnect completes (`OD-149`).
pub fn transport_mark_lease_retiring(
    canonical_target_id: String,
    owner_id: u64,
    attempt_id: u64,
    connection_generation: u64,
) -> bool {
    target_lease_registry().mark_retiring(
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
    target_lease_registry().release(
        &canonical_target_id,
        owner_id,
        attempt_id,
        connection_generation,
    )
}

/// Releases the target lease iff currently held by `(owner_id, job_id)`.
pub(crate) fn release_by_owner_job(device_key: &str, owner_id: u64, job_id: u64) -> bool {
    target_lease_registry().release_by_owner_job(device_key, owner_id, job_id)
}

/// Forcibly retires all target leases owned by `owner_id`. Cancels active jobs
/// and invokes registered transport disconnect hooks outside the lease lock
/// before returning the number of retired leases.
pub fn transport_retire_owner_leases(owner_id: u64) -> u32 {
    target_lease_registry().retire_owner_with(owner_id, |job_id| {
        let _ = crate::api::cancel_upload(job_id);
    })
}

/// Returns the number of currently active process-wide target leases.
pub fn transport_active_lease_count() -> u32 {
    target_lease_registry().active_lease_count()
}

/// Returns `true` if `canonical_target_id` currently has an active or retiring lease.
pub fn transport_is_target_leased(canonical_target_id: String) -> bool {
    target_lease_registry().is_target_leased(&canonical_target_id)
}

/// RAII lease guard used by direct Rust route entrypoints when no outer caller
/// lease is already held for `(canonical_target_id, job_id)`.
#[must_use = "dropping ScopedTargetLease releases the target lease immediately"]
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) struct ScopedTargetLease<'a> {
    registry: &'a TargetLeaseRegistry,
    canonical_target_id: String,
    owner_id: u64,
    attempt_id: u64,
    connection_generation: u64,
}

impl Drop for ScopedTargetLease<'_> {
    fn drop(&mut self) {
        let _ = self.registry.release(
            &self.canonical_target_id,
            self.owner_id,
            self.attempt_id,
            self.connection_generation,
        );
    }
}

/// Ensures `canonical_target_id` is either already leased by `job_id` (from an outer
/// `TransportRunner` admission) or acquires a scoped RAII lease for direct Rust callers.
/// Rejects immediately if another job holds the target.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn check_or_acquire_route_lease(
    canonical_target_id: &str,
    job_id: u64,
    route_kind: &str,
) -> Result<Option<ScopedTargetLease<'static>>, String> {
    target_lease_registry().check_or_acquire_route(canonical_target_id, job_id, route_kind)
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use loom::sync::atomic::{AtomicU64, AtomicUsize, Ordering as LoomOrdering};
    use loom::sync::Arc as LoomArc;
    use loom::thread;

    #[test]
    fn loom_target_lease_concurrent_acquire_mutual_exclusion() {
        loom::model(|| {
            let registry = LoomArc::new(TargetLeaseRegistry::new());
            let active_holders = LoomArc::new(AtomicUsize::new(0));
            let wins = LoomArc::new(AtomicUsize::new(0));

            let r1 = LoomArc::clone(&registry);
            let h1 = LoomArc::clone(&active_holders);
            let w1 = LoomArc::clone(&wins);
            let t1 = thread::spawn(move || {
                let grant = r1.try_acquire("tag:AA:BB".to_owned(), 1, 10, 100, "ble".to_owned());
                if grant.acquired {
                    assert_eq!(h1.fetch_add(1, LoomOrdering::SeqCst), 0);
                    w1.fetch_add(1, LoomOrdering::SeqCst);
                    assert!(r1.is_target_leased("tag:AA:BB"));
                    h1.fetch_sub(1, LoomOrdering::SeqCst);
                    assert!(r1.release("tag:AA:BB", 1, 10, grant.connection_generation));
                } else {
                    assert_eq!(grant.holder_owner_id, Some(2));
                }
            });

            let r2 = LoomArc::clone(&registry);
            let h2 = LoomArc::clone(&active_holders);
            let w2 = LoomArc::clone(&wins);
            let t2 = thread::spawn(move || {
                let grant = r2.try_acquire("tag:AA:BB".to_owned(), 2, 20, 200, "lan".to_owned());
                if grant.acquired {
                    assert_eq!(h2.fetch_add(1, LoomOrdering::SeqCst), 0);
                    w2.fetch_add(1, LoomOrdering::SeqCst);
                    assert!(r2.is_target_leased("tag:AA:BB"));
                    h2.fetch_sub(1, LoomOrdering::SeqCst);
                    assert!(r2.release("tag:AA:BB", 2, 20, grant.connection_generation));
                } else {
                    assert_eq!(grant.holder_owner_id, Some(1));
                }
            });

            t1.join().unwrap();
            t2.join().unwrap();

            assert!(wins.load(LoomOrdering::SeqCst) >= 1);
            assert_eq!(active_holders.load(LoomOrdering::SeqCst), 0);
            assert!(!registry.is_target_leased("tag:AA:BB"));
            assert_eq!(registry.active_lease_count(), 0);
        });
    }

    #[test]
    fn loom_target_lease_retire_and_reacquire_generation_bump() {
        loom::model(|| {
            let registry = LoomArc::new(TargetLeaseRegistry::new());
            let initial = registry.try_acquire("tag:CC:DD".to_owned(), 1, 1, 10, "ble".to_owned());
            assert!(initial.acquired);
            let gen1 = initial.connection_generation;

            let hook_calls = LoomArc::new(AtomicUsize::new(0));
            let hc = LoomArc::clone(&hook_calls);
            registry.register_disconnect_hook(
                1,
                10,
                Arc::new(move |_| {
                    hc.fetch_add(1, LoomOrdering::SeqCst);
                }),
            );

            // Thread 1 marks retiring (holding reservation) then retires owner 1.
            let r1 = LoomArc::clone(&registry);
            let t1 = thread::spawn(move || {
                assert!(r1.mark_retiring("tag:CC:DD", 1, 1, gen1));
                let mut cancelled_jobs = 0usize;
                let retired = r1.retire_owner_with(1, |job_id| {
                    assert_eq!(job_id, 10);
                    cancelled_jobs += 1;
                });
                assert_eq!(retired, 1);
                assert_eq!(cancelled_jobs, 1);
                // Stale release after retirement must be rejected even if a rival acquired.
                assert!(!r1.release("tag:CC:DD", 1, 1, gen1));
            });

            // Thread 2 races to acquire the target for owner 2 while owner 1 retires.
            let r2 = LoomArc::clone(&registry);
            let gen2_out = LoomArc::new(AtomicU64::new(0));
            let g2 = LoomArc::clone(&gen2_out);
            let t2 = thread::spawn(move || {
                let grant = r2.try_acquire("tag:CC:DD".to_owned(), 2, 2, 20, "lan".to_owned());
                if grant.acquired {
                    assert!(
                        grant.connection_generation > gen1,
                        "re-acquired lease must have strictly higher connection_generation"
                    );
                    g2.store(grant.connection_generation, LoomOrdering::SeqCst);
                } else {
                    assert_eq!(grant.holder_owner_id, Some(1));
                }
            });

            t1.join().unwrap();
            t2.join().unwrap();

            assert_eq!(hook_calls.load(LoomOrdering::SeqCst), 1);
            let gen2 = gen2_out.load(LoomOrdering::SeqCst);
            if gen2 > 0 {
                // Owner 2 won after retirement; stale owner-1 release did not evict it.
                assert!(registry.is_target_leased("tag:CC:DD"));
                assert!(registry.release("tag:CC:DD", 2, 2, gen2));
            } else {
                // Owner 2 raced before retirement completed; now re-acquire must succeed with gen > gen1.
                let fresh =
                    registry.try_acquire("tag:CC:DD".to_owned(), 2, 3, 21, "lan".to_owned());
                assert!(fresh.acquired);
                assert!(fresh.connection_generation > gen1);
                assert!(registry.release("tag:CC:DD", 2, 3, fresh.connection_generation));
            }
            assert_eq!(registry.active_lease_count(), 0);
        });
    }

    #[test]
    fn loom_target_lease_scoped_cancellation_drop_releases_for_rival() {
        loom::model(|| {
            let registry = LoomArc::new(TargetLeaseRegistry::new());
            let in_critical = LoomArc::new(AtomicUsize::new(0));

            // Thread 1 acquires a ScopedTargetLease and drops it via early return (cancellation).
            let r1 = LoomArc::clone(&registry);
            let c1 = LoomArc::clone(&in_critical);
            let t1 = thread::spawn(move || {
                if let Ok(Some(_scoped)) = r1.check_or_acquire_route("tag:EE:FF", 42, "lan") {
                    assert_eq!(c1.fetch_add(1, LoomOrdering::SeqCst), 0);
                    c1.fetch_sub(1, LoomOrdering::SeqCst);
                    // Early return drops `_scoped`, releasing the lease automatically.
                }
            });

            // Thread 2 concurrently attempts to acquire the same target.
            let r2 = LoomArc::clone(&registry);
            let c2 = LoomArc::clone(&in_critical);
            let t2 = thread::spawn(move || {
                let grant = r2.try_acquire("tag:EE:FF".to_owned(), 7, 1, 77, "ble".to_owned());
                if grant.acquired {
                    assert_eq!(c2.fetch_add(1, LoomOrdering::SeqCst), 0);
                    c2.fetch_sub(1, LoomOrdering::SeqCst);
                    assert!(r2.release("tag:EE:FF", 7, 1, grant.connection_generation));
                }
            });

            t1.join().unwrap();
            t2.join().unwrap();

            assert_eq!(in_critical.load(LoomOrdering::SeqCst), 0);
            assert!(!registry.is_target_leased("tag:EE:FF"));
            assert_eq!(registry.active_lease_count(), 0);

            // Fresh acquire after cancellation drop succeeds with a bumped generation.
            let after = registry.try_acquire("tag:EE:FF".to_owned(), 8, 1, 88, "ble".to_owned());
            assert!(after.acquired);
            assert!(after.connection_generation >= 2);
            assert!(registry.release("tag:EE:FF", 8, 1, after.connection_generation));
        });
    }
}
