use super::*;
use loom::sync::atomic::{AtomicU32, AtomicUsize, Ordering as LoomOrdering};
use loom::sync::Arc;
use loom::thread;

#[test]
fn loom_ota_slot_lease_concurrent_acquire_mutual_exclusion_and_monotonic_generations() {
    loom::model(|| {
        let guard = Arc::new(OtaSlotGuard::new());
        let active_holders = Arc::new(AtomicUsize::new(0));
        let gen1 = Arc::new(AtomicU32::new(0));
        let gen2 = Arc::new(AtomicU32::new(0));

        let g1 = Arc::clone(&guard);
        let h1 = Arc::clone(&active_holders);
        let out1 = Arc::clone(&gen1);
        let t1 = thread::spawn(move || {
            if let Some(lease) = g1.try_acquire_lease(1) {
                let prev = h1.fetch_add(1, LoomOrdering::SeqCst);
                assert_eq!(prev, 0, "two transports held OtaSlotGuard simultaneously");
                let g = lease.generation();
                assert!(g >= 1);
                assert!(g1.is_owned_by(1, g));
                out1.store(g, LoomOrdering::SeqCst);
                h1.fetch_sub(1, LoomOrdering::SeqCst);
                drop(lease);
            }
        });

        let g2 = Arc::clone(&guard);
        let h2 = Arc::clone(&active_holders);
        let out2 = Arc::clone(&gen2);
        let t2 = thread::spawn(move || {
            if let Some(lease) = g2.try_acquire_lease(2) {
                let prev = h2.fetch_add(1, LoomOrdering::SeqCst);
                assert_eq!(prev, 0, "two transports held OtaSlotGuard simultaneously");
                let g = lease.generation();
                assert!(g >= 1);
                assert!(g2.is_owned_by(2, g));
                out2.store(g, LoomOrdering::SeqCst);
                h2.fetch_sub(1, LoomOrdering::SeqCst);
                drop(lease);
            }
        });

        t1.join().unwrap();
        t2.join().unwrap();

        let v1 = gen1.load(LoomOrdering::SeqCst);
        let v2 = gen2.load(LoomOrdering::SeqCst);
        assert!(
            v1 > 0 || v2 > 0,
            "at least one transport must acquire the OTA slot"
        );
        if v1 > 0 && v2 > 0 {
            assert_ne!(
                v1, v2,
                "sequential OTA leases must receive distinct generations"
            );
        }
        assert_eq!(active_holders.load(LoomOrdering::SeqCst), 0);
        let final_lease = guard
            .try_acquire_lease(3)
            .expect("OTA slot must be released after both threads exit");
        assert!(final_lease.generation() > v1 && final_lease.generation() > v2);
    });
}

#[test]
fn loom_ota_slot_lease_generation_fencing_and_cancellation_drop() {
    loom::model(|| {
        let guard = Arc::new(OtaSlotGuard::new());

        // Main thread acquires the initial OTA lease before rival thread starts.
        let initial_lease = guard
            .try_acquire_lease(1)
            .expect("initial OTA acquire succeeds");
        let old_gen = initial_lease.generation();
        assert_eq!(old_gen, 1);

        // Rival thread races to acquire the slot as main thread cancels (drops lease)
        // and later attempts a stale manual release with `old_gen`.
        let g2 = Arc::clone(&guard);
        let t2 = thread::spawn(move || {
            if let Some(lease) = g2.try_acquire_lease(2) {
                assert!(
                    lease.generation() > old_gen,
                    "re-acquired OTA lease must bump generation past stale owner"
                );
                // Stale erase response from the cancelled generation must be rejected.
                let stale_resp = OtaEraseResponse {
                    generation: old_gen,
                    offset: 0,
                    result: Ok(()),
                };
                assert_eq!(lease.match_erase_response(stale_resp, 0), None);
                // Matching generation + offset is accepted.
                let fresh_resp = OtaEraseResponse {
                    generation: lease.generation(),
                    offset: 0,
                    result: Ok(()),
                };
                assert_eq!(lease.match_erase_response(fresh_resp, 0), Some(Ok(())));
                assert!(g2.is_owned_by(2, lease.generation()));
                drop(lease);
            }
        });

        // Drop simulates cancelled begin()/abort() freeing the slot.
        drop(initial_lease);
        // Late/stale release attempt for the already-dropped generation must fail
        // and MUST NOT evict Thread 2 if it already re-acquired.
        assert!(!guard.release(1, old_gen));

        t2.join().unwrap();

        // Slot is cleanly released after both threads complete.
        let check = guard
            .try_acquire_lease(1)
            .expect("slot must be free after generation-fenced teardown");
        assert!(check.generation() >= 2);
    });
}
