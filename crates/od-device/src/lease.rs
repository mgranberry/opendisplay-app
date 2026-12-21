//! Lightweight, zero-allocation RAII ownership leases for resources shared
//! across concurrent transports (e.g., BLE + Thread sharing one physical
//! display sink or scratch buffer).

#[cfg(target_has_atomic = "8")]
use core::sync::atomic::{AtomicU8, Ordering};

/// Single-owner atomic reservation guard for a shared hardware or RAM resource.
///
/// Transport tags are `1..=255` (`0` means unowned). Ownership is only handed
/// out as an [`OwnerLease`], whose [`Drop`] releases the reservation
/// automatically on early returns, `?`, or cancelled `select!` futures.
#[cfg(target_has_atomic = "8")]
pub struct ExclusiveOwner {
    owner: AtomicU8,
}

#[cfg(target_has_atomic = "8")]
impl ExclusiveOwner {
    pub const fn new() -> Self {
        Self {
            owner: AtomicU8::new(0),
        }
    }

    /// Try to acquire exclusive ownership for `tag` (`1..=255`).
    ///
    /// Returns `None` if `tag == 0` or another lease is currently active.
    pub fn try_acquire(&self, tag: u8) -> Option<OwnerLease<'_>> {
        if tag == 0 {
            return None;
        }
        self.owner
            .compare_exchange(0, tag, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(OwnerLease { guard: self, tag })
    }

    /// Returns `true` when the resource is unowned or currently owned by `tag`.
    pub fn is_available_for(&self, tag: u8) -> bool {
        if tag == 0 {
            return false;
        }
        let cur = self.owner.load(Ordering::Acquire);
        cur == 0 || cur == tag
    }

    /// Returns the active owner tag, or `0` if unowned.
    pub fn current_owner(&self) -> u8 {
        self.owner.load(Ordering::Acquire)
    }
}

#[cfg(target_has_atomic = "8")]
impl Default for ExclusiveOwner {
    fn default() -> Self {
        Self::new()
    }
}

/// RAII proof of exclusive ownership over an [`ExclusiveOwner`].
///
/// Dropping the lease releases ownership automatically via compare-exchange,
/// preventing leaked reservations on error returns or future cancellation.
#[cfg(target_has_atomic = "8")]
#[must_use = "dropping an OwnerLease immediately releases exclusive ownership"]
pub struct OwnerLease<'a> {
    guard: &'a ExclusiveOwner,
    tag: u8,
}

#[cfg(target_has_atomic = "8")]
impl OwnerLease<'_> {
    /// Transport tag that holds this lease.
    pub const fn tag(&self) -> u8 {
        self.tag
    }

    /// Explicitly release ownership (equivalent to `drop(self)`).
    pub fn release(self) {}
}

#[cfg(target_has_atomic = "8")]
impl Drop for OwnerLease<'_> {
    fn drop(&mut self) {
        let _ = self
            .guard
            .owner
            .compare_exchange(self.tag, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}

/// Single-core cooperative RAII reservation guard backed by [`core::cell::Cell`].
///
/// Works on targets without hardware atomics (such as `riscv32imc` / ESP32-C3)
/// when all concurrent tasks run on one cooperative executor.
pub struct LocalExclusiveOwner {
    owner: core::cell::Cell<u8>,
}

impl LocalExclusiveOwner {
    pub const fn new() -> Self {
        Self {
            owner: core::cell::Cell::new(0),
        }
    }

    pub fn try_acquire(&self, tag: u8) -> Option<LocalOwnerLease<'_>> {
        if tag == 0 || self.owner.get() != 0 {
            return None;
        }
        self.owner.set(tag);
        Some(LocalOwnerLease { guard: self, tag })
    }

    pub fn is_available_for(&self, tag: u8) -> bool {
        if tag == 0 {
            return false;
        }
        let cur = self.owner.get();
        cur == 0 || cur == tag
    }

    pub fn current_owner(&self) -> u8 {
        self.owner.get()
    }
}

impl Default for LocalExclusiveOwner {
    fn default() -> Self {
        Self::new()
    }
}

/// RAII proof of exclusive ownership over a [`LocalExclusiveOwner`].
#[must_use = "dropping a LocalOwnerLease immediately releases exclusive ownership"]
pub struct LocalOwnerLease<'a> {
    guard: &'a LocalExclusiveOwner,
    tag: u8,
}

impl LocalOwnerLease<'_> {
    pub const fn tag(&self) -> u8 {
        self.tag
    }

    pub fn release(self) {}
}

impl Drop for LocalOwnerLease<'_> {
    fn drop(&mut self) {
        if self.guard.owner.get() == self.tag {
            self.guard.owner.set(0);
        }
    }
}

#[cfg(all(test, target_has_atomic = "8"))]
mod tests {
    use super::*;

    #[test]
    fn lease_enforces_mutual_exclusion_and_auto_releases_on_drop() {
        let owner = ExclusiveOwner::new();
        assert_eq!(owner.current_owner(), 0);
        assert!(owner.try_acquire(0).is_none());
        assert!(!owner.is_available_for(0));

        {
            let lease = owner.try_acquire(1).expect("first acquire succeeds");
            assert_eq!(lease.tag(), 1);
            assert_eq!(owner.current_owner(), 1);
            assert!(owner.is_available_for(1));
            assert!(!owner.is_available_for(2));
            assert!(owner.try_acquire(1).is_none());
            assert!(owner.try_acquire(2).is_none());
            // `lease` drops here without calling `.release()`
        }

        assert_eq!(owner.current_owner(), 0);
        let lease2 = owner
            .try_acquire(2)
            .expect("second transport acquires after drop");
        assert_eq!(lease2.tag(), 2);
        lease2.release();
        assert_eq!(owner.current_owner(), 0);
    }
}

#[cfg(all(kani, target_has_atomic = "8"))]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn proof_exclusive_owner_lease_mutual_exclusion_and_drop() {
        let tag_a: u8 = kani::any();
        let tag_b: u8 = kani::any();
        let early_drop: bool = kani::any();
        kani::assume(tag_a != 0 && tag_b != 0 && tag_a != tag_b);

        let owner = ExclusiveOwner::new();
        assert!(owner.try_acquire(0).is_none());

        {
            let lease_a = owner.try_acquire(tag_a).expect("initial acquire succeeds");
            assert!(lease_a.tag() == tag_a);
            assert!(owner.current_owner() == tag_a);
            assert!(owner.is_available_for(tag_a));
            assert!(!owner.is_available_for(tag_b));
            // Competing and duplicate acquires fail while lease is live.
            assert!(owner.try_acquire(tag_b).is_none());
            assert!(owner.try_acquire(tag_a).is_none());
            if early_drop {
                drop(lease_a);
            } else {
                lease_a.release();
            }
        }

        assert!(owner.current_owner() == 0);
        let lease_b = owner
            .try_acquire(tag_b)
            .expect("rival transport acquires after release");
        assert!(owner.current_owner() == tag_b);
        drop(lease_b);
        assert!(owner.current_owner() == 0);
        kani::cover!(early_drop);
        kani::cover!(!early_drop);
    }
}
