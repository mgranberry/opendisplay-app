//! Zero-release-cost domain newtypes and linear obligation guards (`OD-198`).
//!
//! These primitives close three recurring embedded protocol bug classes:
//! 1. Raw-integer ID confusion (`SessionId` vs. `TransferGen`) via `#[repr(transparent)]` newtypes.
//! 2. Silent affine drops of live leases (`*slot = None`) via private-field [`LeaseSlot`].
//! 3. Uncancelled or forgotten backstop timers via linear [`ArmedTimerGuard`].
//!
//! Under `#[cfg(any(test, debug_assertions, kani))]`, both [`LeaseSlot`] and
//! [`ArmedTimerGuard`] enforce linear drop-bombs so silent drops fail tests and
//! Kani immediately, while release firmware builds incur `0 B` extra SRAM/Flash
//! overhead and zero drop-bomb panic branches.

/// Zero-cost `#[repr(transparent)]` session identifier.
///
/// Distinct from [`TransferGen`] at compile time so session IDs and transfer
/// generations cannot be swapped at call sites.
///
/// ```compile_fail
/// use od_proto::obligations::{SessionId, TransferGen};
///
/// fn takes_gen(_g: TransferGen) {}
/// takes_gen(SessionId::new(1));
/// ```
///
/// ```
/// use od_proto::obligations::{SessionId, TransferGen};
///
/// let sid = SessionId::new(41);
/// assert_eq!(sid.wrapping_next().get(), 42);
/// let gen = TransferGen::new(7);
/// assert_eq!(gen.get(), 7);
/// ```
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(u32);

impl SessionId {
    /// Construct a `SessionId` from its raw `u32` representation.
    #[inline]
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    /// Return the underlying `u32` value.
    #[inline]
    pub const fn get(self) -> u32 {
        self.0
    }

    /// Advance to the next `SessionId` using wrapping arithmetic.
    #[inline]
    pub const fn wrapping_next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}

/// Zero-cost `#[repr(transparent)]` transfer generation token.
///
/// Distinct from [`SessionId`] at compile time so transfer generations and
/// session IDs cannot be swapped at call sites.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TransferGen(u32);

impl TransferGen {
    /// Construct a `TransferGen` from its raw `u32` representation.
    #[inline]
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    /// Return the underlying `u32` value.
    #[inline]
    pub const fn get(self) -> u32 {
        self.0
    }

    /// Advance to the next `TransferGen` using wrapping arithmetic.
    #[inline]
    pub const fn wrapping_next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}

/// Private-field slot for an active lease or obligation token.
///
/// Prevents callers from silently dropping a live lease via `*slot = None`.
/// Callers must explicitly [`take`](Self::take) and discharge the lease before
/// the slot is dropped; in test, debug, and Kani builds, dropping an occupied
/// `LeaseSlot` triggers a linear drop-bomb panic.
///
/// ```compile_fail
/// use od_proto::obligations::LeaseSlot;
///
/// let mut slot = LeaseSlot::empty();
/// slot.inner = None;
/// ```
///
/// ```
/// use od_proto::obligations::LeaseSlot;
///
/// let mut slot: LeaseSlot<u8> = LeaseSlot::empty();
/// assert!(!slot.is_occupied());
/// assert_eq!(slot.install(9), Ok(()));
/// assert!(slot.is_occupied());
/// assert_eq!(slot.take(), Some(9));
/// ```
#[derive(Debug)]
pub struct LeaseSlot<L> {
    inner: Option<L>,
}

impl<L> LeaseSlot<L> {
    /// Create an empty lease slot.
    #[inline]
    pub const fn empty() -> Self {
        Self { inner: None }
    }

    /// Return `true` if a lease is currently installed in this slot.
    #[inline]
    pub const fn is_occupied(&self) -> bool {
        self.inner.is_some()
    }

    /// Borrow the installed lease, if any.
    #[inline]
    pub const fn as_ref(&self) -> Option<&L> {
        self.inner.as_ref()
    }

    /// Mutably borrow the installed lease, if any.
    #[inline]
    pub fn as_mut(&mut self) -> Option<&mut L> {
        self.inner.as_mut()
    }

    /// Install `lease` into an empty slot.
    ///
    /// Returns `Err(lease)` without overwriting or dropping the existing lease
    /// if the slot is already occupied.
    #[inline]
    pub fn install(&mut self, lease: L) -> Result<(), L> {
        if self.inner.is_some() {
            return Err(lease);
        }
        self.inner = Some(lease);
        Ok(())
    }

    /// Remove and return the installed lease, leaving the slot empty.
    #[inline]
    pub fn take(&mut self) -> Option<L> {
        self.inner.take()
    }
}

impl<L> Default for LeaseSlot<L> {
    #[inline]
    fn default() -> Self {
        Self::empty()
    }
}

#[cfg(any(test, debug_assertions, kani))]
impl<L> Drop for LeaseSlot<L> {
    fn drop(&mut self) {
        assert!(
            self.inner.is_none(),
            "LeaseSlot dropped while still occupied; explicitly take() and release the lease first"
        );
    }
}

/// Linear witness token proving a backstop timer was armed for a timed session
/// or burst, and enforcing that the caller explicitly disarms, fires, or
/// cancels it before drop.
///
/// `!Clone` and `!Copy`; in test, debug, and Kani builds, silently dropping an
/// `ArmedTimerGuard` panics. In release builds, the drop-bomb compiles away
/// completely (`0 B` extra overhead).
///
/// ```compile_fail
/// use od_proto::obligations::ArmedTimerGuard;
///
/// let guard = ArmedTimerGuard::arm_backstop(1_000);
/// let _dup = guard.clone();
/// ```
///
/// ```compile_fail
/// use od_proto::obligations::ArmedTimerGuard;
///
/// let guard = ArmedTimerGuard::arm_backstop(1_000);
/// let _a = guard;
/// let _b = guard;
/// ```
///
/// ```compile_fail
/// use od_proto::obligations::ArmedTimerGuard;
///
/// let _forged = ArmedTimerGuard { deadline_ms: 1_000 };
/// ```
///
/// ```
/// use od_proto::obligations::ArmedTimerGuard;
///
/// let g1 = ArmedTimerGuard::arm_backstop(1_000);
/// assert_eq!(g1.deadline_ms(), 1_000);
/// g1.disarm();
///
/// let g2 = ArmedTimerGuard::arm_backstop(2_000);
/// g2.on_fired();
///
/// let g3 = ArmedTimerGuard::arm_backstop(3_000);
/// g3.cancel();
/// ```
#[must_use = "ArmedTimerGuard must be explicitly consumed via disarm(), on_fired(), or cancel()"]
#[derive(Debug)]
pub struct ArmedTimerGuard {
    deadline_ms: u64,
    #[cfg(any(test, debug_assertions, kani))]
    disarmed: bool,
}

impl ArmedTimerGuard {
    /// Mint a linear guard when arming a backstop timer at `deadline_ms`.
    #[inline]
    pub const fn arm_backstop(deadline_ms: u64) -> Self {
        Self {
            deadline_ms,
            #[cfg(any(test, debug_assertions, kani))]
            disarmed: false,
        }
    }

    /// Return the backstop deadline in milliseconds.
    #[inline]
    pub const fn deadline_ms(&self) -> u64 {
        self.deadline_ms
    }

    /// Explicitly disarm the backstop timer on normal completion.
    #[inline]
    pub fn disarm(mut self) {
        #[cfg(any(test, debug_assertions, kani))]
        {
            self.disarmed = true;
        }
        let _ = &mut self;
    }

    /// Explicitly consume the guard when the backstop timer fires.
    #[inline]
    pub fn on_fired(self) {
        self.disarm();
    }

    /// Explicitly consume the guard when cancelling the timed operation.
    #[inline]
    pub fn cancel(self) {
        self.disarm();
    }
}

#[cfg(any(test, debug_assertions, kani))]
impl Drop for ArmedTimerGuard {
    fn drop(&mut self) {
        assert!(
            self.disarmed,
            "ArmedTimerGuard dropped without disarm/fire/cancel"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domain_newtypes_wrap_and_have_zero_overhead() {
        assert_eq!(
            core::mem::size_of::<SessionId>(),
            core::mem::size_of::<u32>()
        );
        assert_eq!(
            core::mem::size_of::<TransferGen>(),
            core::mem::size_of::<u32>()
        );

        let s = SessionId::new(u32::MAX);
        assert_eq!(s.get(), u32::MAX);
        assert_eq!(s.wrapping_next(), SessionId::new(0));

        let g = TransferGen::new(u32::MAX);
        assert_eq!(g.get(), u32::MAX);
        assert_eq!(g.wrapping_next(), TransferGen::new(0));
    }

    #[test]
    fn lease_slot_install_borrow_and_take_lifecycle() {
        let mut slot: LeaseSlot<u32> = LeaseSlot::empty();
        assert!(!slot.is_occupied());
        assert_eq!(slot.as_ref(), None);
        assert_eq!(slot.as_mut(), None);

        assert_eq!(slot.install(10), Ok(()));
        assert!(slot.is_occupied());
        assert_eq!(slot.as_ref(), Some(&10));
        assert_eq!(slot.install(20), Err(20));

        if let Some(v) = slot.as_mut() {
            *v = 11;
        }
        assert_eq!(slot.take(), Some(11));
        assert!(!slot.is_occupied());
        assert_eq!(slot.take(), None);
    }

    #[test]
    #[should_panic(expected = "LeaseSlot dropped while still occupied")]
    fn lease_slot_drop_bomb_panics_when_occupied() {
        let mut slot = LeaseSlot::empty();
        let _ = slot.install(42u8);
        drop(slot);
    }

    #[test]
    fn armed_timer_guard_explicit_disarm_fire_cancel() {
        let g1 = ArmedTimerGuard::arm_backstop(100);
        assert_eq!(g1.deadline_ms(), 100);
        g1.disarm();

        let g2 = ArmedTimerGuard::arm_backstop(200);
        assert_eq!(g2.deadline_ms(), 200);
        g2.on_fired();

        let g3 = ArmedTimerGuard::arm_backstop(300);
        assert_eq!(g3.deadline_ms(), 300);
        g3.cancel();
    }

    #[test]
    #[should_panic(expected = "ArmedTimerGuard dropped without disarm/fire/cancel")]
    fn armed_timer_guard_drop_bomb_panics_on_silent_drop() {
        let guard = ArmedTimerGuard::arm_backstop(500);
        drop(guard);
    }
}
