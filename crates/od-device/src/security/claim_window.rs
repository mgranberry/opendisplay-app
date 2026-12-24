//! Bounded, generation-tracked, token-fenced SEC2 physical claim window
//! (`OD-29` / `A14`, hardened in `OD-194`).
//!
//! Pure `no_std`, zero-dependency state machine using `Cell<u32>` so boards wrap
//! it in a `CriticalSectionRawMutex` blocking mutex (works identically on 32-bit
//! ARM `nRF52840`, 32-bit RISC-V `ESP32-C3`, and `std` host tests without needing
//! hardware CAS / `AtomicU64`).

use core::cell::Cell;
use core::num::NonZeroU32;

/// Default duration of a locally-authorized physical claim window (2 minutes).
pub const DEFAULT_CLAIM_WINDOW_SECS: u16 = 120;

/// Non-zero physical claim-window generation identifier (`OD-194`).
///
/// Distinct from [`ClaimToken`] so callers cannot accidentally pass a window
/// generation to `release_reservation` / `consume_reservation` or pass a
/// reservation token to `try_reserve`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ClaimGeneration(NonZeroU32);

impl ClaimGeneration {
    /// Wraps a raw non-zero generation counter (`None` for `0`).
    pub const fn new(raw: u32) -> Option<Self> {
        match NonZeroU32::new(raw) {
            Some(nz) => Some(Self(nz)),
            None => None,
        }
    }

    /// Returns the underlying non-zero generation value.
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

/// Move-only, unforgable reservation token returned by [`ClaimWindow::try_reserve`] (`OD-194`).
///
/// Must be consumed once by passing it by value to either
/// [`ClaimWindow::release_reservation`] (on failed commit) or
/// [`ClaimWindow::consume_reservation`] (on successful commit).
///
/// Cannot pass a [`ClaimGeneration`] where a [`ClaimToken`] is required:
/// ```compile_fail
/// use od_device::security::ClaimWindow;
/// let w = ClaimWindow::new();
/// let gen = w.open(100, 120).unwrap();
/// w.release_reservation(gen);
/// ```
///
/// Cannot duplicate or double-consume a [`ClaimToken`]:
/// ```compile_fail
/// use od_device::security::ClaimWindow;
/// let w = ClaimWindow::new();
/// let gen = w.open(100, 120).unwrap();
/// let tok = w.try_reserve(101, gen).unwrap();
/// w.release_reservation(tok);
/// w.consume_reservation(tok);
/// ```
///
/// Cannot forge a [`ClaimToken`] outside `od_device::security::claim_window`:
/// ```compile_fail
/// use core::num::NonZeroU32;
/// use od_device::security::ClaimToken;
/// let _forged = ClaimToken(NonZeroU32::new(1).unwrap());
/// ```
///
/// Valid linear lifecycle (open -> reserve -> release -> re-reserve -> consume):
/// ```
/// use od_device::security::ClaimWindow;
/// let w = ClaimWindow::new();
/// let gen = w.open(100, 120).unwrap();
/// let tok1 = w.try_reserve(101, gen).unwrap();
/// w.release_reservation(tok1);
/// let tok2 = w.try_reserve(102, gen).unwrap();
/// assert_eq!(tok2.get(), 2);
/// w.consume_reservation(tok2);
/// assert!(!w.is_active(103));
/// ```
#[must_use = "ClaimToken must be passed to release_reservation or consume_reservation"]
#[derive(Debug, PartialEq, Eq)]
pub struct ClaimToken(NonZeroU32);

impl ClaimToken {
    /// Internal constructor for crate-internal fallbacks and unit/Kani proofs.
    pub(crate) const fn from_non_zero(raw: NonZeroU32) -> Self {
        Self(raw)
    }

    /// Returns the underlying non-zero token value (for diagnostics/logging).
    pub const fn get(&self) -> u32 {
        self.0.get()
    }
}

/// Single authoritative owner of a board's bounded SEC2 claim-mode window.
///
/// - Defaults to closed (`deadline_secs = 0`).
/// - Each physical opening increments `generation` (never 0) and clears any
///   stale reservation from a superseded generation.
/// - Before starting durable persistence, a transport must reserve the exact
///   [`ClaimGeneration`] bound to its pending claim (`try_reserve`), obtaining
///   a move-only [`ClaimToken`].
/// - On commit failure, `release_reservation(token)` frees the reservation only
///   if `token` is still the active reservation.
/// - On commit success, `consume_reservation(token)` closes the window ONLY if
///   `token` is still the active reservation (a superseded attempt can never
///   close a newer physical opening).
pub struct ClaimWindow {
    generation: Cell<u32>,
    deadline_secs: Cell<u32>,
    reserved_token: Cell<u32>,
    next_token: Cell<u32>,
}

impl ClaimWindow {
    /// Creates a closed claim window.
    pub const fn new() -> Self {
        Self {
            generation: Cell::new(0),
            deadline_secs: Cell::new(0),
            reserved_token: Cell::new(0),
            next_token: Cell::new(0),
        }
    }

    /// Opens (or replaces) the claim window for `duration_secs` starting at `now_secs`.
    /// Passing `duration_secs == 0` closes the window and returns `None`.
    pub fn open(&self, now_secs: u32, duration_secs: u16) -> Option<ClaimGeneration> {
        if duration_secs == 0 {
            self.deadline_secs.set(0);
            self.reserved_token.set(0);
            return None;
        }
        let next_gen = self.generation.get().wrapping_add(1).max(1);
        let deadline = now_secs.saturating_add(u32::from(duration_secs)).max(1);
        self.generation.set(next_gen);
        self.deadline_secs.set(deadline);
        self.reserved_token.set(0);
        ClaimGeneration::new(next_gen)
    }

    /// Returns remaining claim-window seconds at `now_secs` (`0` when closed or expired).
    pub fn remaining_seconds(&self, now_secs: u32) -> u16 {
        let deadline = self.deadline_secs.get();
        if deadline == 0 || now_secs >= deadline {
            return 0;
        }
        (deadline - now_secs).min(u32::from(u16::MAX)) as u16
    }

    /// Returns the active window generation iff the window is currently open at `now_secs`.
    pub fn active_generation(&self, now_secs: u32) -> Option<ClaimGeneration> {
        if self.remaining_seconds(now_secs) > 0 {
            ClaimGeneration::new(self.generation.get())
        } else {
            None
        }
    }

    /// Returns `true` iff the claim window is currently open at `now_secs`.
    pub fn is_active(&self, now_secs: u32) -> bool {
        self.active_generation(now_secs).is_some()
    }

    /// Reserves `expected_gen` exclusively before starting durable persistence,
    /// returning a move-only [`ClaimToken`] on success.
    ///
    /// Returns `None` if expired, replaced by a newer generation, or already reserved.
    pub fn try_reserve(&self, now_secs: u32, expected_gen: ClaimGeneration) -> Option<ClaimToken> {
        if self.active_generation(now_secs) != Some(expected_gen) {
            return None;
        }
        if self.reserved_token.get() != 0 {
            return None;
        }
        let tok = self.next_token.get().wrapping_add(1).max(1);
        self.next_token.set(tok);
        self.reserved_token.set(tok);
        NonZeroU32::new(tok).map(ClaimToken)
    }

    /// Releases a reservation after a failed commit, only if `token` is still
    /// the current active reservation (never disturbs a retry or newer opening).
    pub fn release_reservation(&self, token: ClaimToken) {
        if self.reserved_token.get() == token.0.get() {
            self.reserved_token.set(0);
        }
    }

    /// Consumes a reservation after durable commit succeeds, closing the window
    /// ONLY if `token` is still the active reservation (never clears a released
    /// window or a newer physical opening made while persistence was suspended).
    pub fn consume_reservation(&self, token: ClaimToken) {
        if self.reserved_token.get() == token.0.get() {
            self.deadline_secs.set(0);
            self.reserved_token.set(0);
        }
    }
}

impl Default for ClaimWindow {
    fn default() -> Self {
        Self::new()
    }
}

/// Lock callback type used by [`BoardClaimWindow`] to visit a board's shared [`ClaimWindow`].
pub type ClaimWindowLockFn = fn(&mut dyn FnMut(&ClaimWindow));

/// Board-level handle binding a shared [`ClaimWindow`] lock and monotonic second
/// clock into one reusable owner (`OD-181`).
///
/// Boards instantiate one `static CLAIM_WINDOW: BoardClaimWindow` and return it
/// from [`crate::control::BoardCrypto::claim_window`], eliminating duplicated
/// per-board claim-window free functions and trait boilerplate while keeping
/// `od-device` free of runtime/mutex dependencies.
#[derive(Clone, Copy)]
pub struct BoardClaimWindow {
    with_window: ClaimWindowLockFn,
    now_secs: fn() -> u32,
}

impl BoardClaimWindow {
    /// Creates a board claim-window handle from a mutex lock closure and monotonic
    /// second clock.
    pub const fn new(with_window: ClaimWindowLockFn, now_secs: fn() -> u32) -> Self {
        Self {
            with_window,
            now_secs,
        }
    }

    fn access<R>(&self, f: impl FnOnce(&ClaimWindow) -> R) -> R {
        let mut f = Some(f);
        let mut out = None;
        let mut runner = |window: &ClaimWindow| {
            if let Some(func) = f.take() {
                out = Some(func(window));
            }
        };
        (self.with_window)(&mut runner);
        out.expect("BoardClaimWindow lock callback must invoke closure once")
    }

    /// Opens the physical claim window for [`DEFAULT_CLAIM_WINDOW_SECS`].
    pub fn open(&self) -> Option<ClaimGeneration> {
        self.open_for(DEFAULT_CLAIM_WINDOW_SECS)
    }

    /// Opens (or replaces) the physical claim window for `duration_secs`.
    pub fn open_for(&self, duration_secs: u16) -> Option<ClaimGeneration> {
        let now = (self.now_secs)();
        self.access(|w| w.open(now, duration_secs))
    }

    /// Remaining seconds in the active physical claim window (`0` when closed/expired).
    pub fn remaining_s(&self) -> u16 {
        let now = (self.now_secs)();
        self.access(|w| w.remaining_seconds(now))
    }

    /// Active physical claim window generation (`None` when closed/expired).
    pub fn active_generation(&self) -> Option<ClaimGeneration> {
        let now = (self.now_secs)();
        self.access(|w| w.active_generation(now))
    }

    /// Reserves `generation` exclusively before durable claim persistence.
    pub fn try_reserve(&self, generation: ClaimGeneration) -> Option<ClaimToken> {
        let now = (self.now_secs)();
        self.access(|w| w.try_reserve(now, generation))
    }

    /// Releases `token` reservation on failed claim persistence.
    pub fn release_reservation(&self, token: ClaimToken) {
        self.access(|w| w.release_reservation(token));
    }

    /// Consumes `token` reservation after durable claim commit succeeds.
    pub fn consume_reservation(&self, token: ClaimToken) {
        self.access(|w| w.consume_reservation(token));
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use core::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Mutex;

    #[test]
    fn board_claim_window_delegates_open_reserve_release_consume_and_expiry() {
        static WINDOW: Mutex<ClaimWindow> = Mutex::new(ClaimWindow::new());
        static NOW_SECS: AtomicU32 = AtomicU32::new(50);

        fn with_window(f: &mut dyn FnMut(&ClaimWindow)) {
            let guard = WINDOW.lock().expect("lock claim window");
            f(&guard);
        }
        fn now_secs() -> u32 {
            NOW_SECS.load(Ordering::Relaxed)
        }

        let handle = BoardClaimWindow::new(with_window, now_secs);
        let g_one = ClaimGeneration::new(1).unwrap();
        assert_eq!(handle.remaining_s(), 0);
        assert_eq!(handle.active_generation(), None);
        assert_eq!(handle.try_reserve(g_one), None);

        let g1 = handle.open().expect("open g1");
        assert_eq!(g1.get(), 1);
        assert_eq!(handle.remaining_s(), DEFAULT_CLAIM_WINDOW_SECS);
        assert_eq!(handle.active_generation(), Some(g1));

        let tok1 = handle.try_reserve(g1).expect("reserve g1");
        let tok1_id = tok1.get();
        assert_eq!(handle.try_reserve(g1), None);
        handle.release_reservation(tok1);

        let tok2 = handle.try_reserve(g1).expect("re-reserve g1");
        assert_ne!(tok1_id, tok2.get());
        handle.consume_reservation(tok2);
        assert_eq!(handle.remaining_s(), 0);
        assert_eq!(handle.active_generation(), None);

        let g2 = handle.open_for(10).expect("open g2");
        assert_eq!(g2.get(), 2);
        NOW_SECS.store(60, Ordering::Relaxed);
        assert_eq!(handle.remaining_s(), 0);
        assert_eq!(handle.active_generation(), None);
        assert_eq!(handle.try_reserve(g2), None);
    }

    #[test]
    fn claim_window_open_reserve_expire_and_supersede_semantics() {
        let w = ClaimWindow::new();
        let g_one = ClaimGeneration::new(1).unwrap();
        assert!(!w.is_active(0));
        assert_eq!(w.remaining_seconds(0), 0);
        assert_eq!(w.active_generation(0), None);
        assert_eq!(w.try_reserve(0, g_one), None);

        let g1 = w.open(100, DEFAULT_CLAIM_WINDOW_SECS).expect("open g1");
        assert_eq!(g1.get(), 1);
        assert!(w.is_active(100));
        assert_eq!(w.remaining_seconds(100), DEFAULT_CLAIM_WINDOW_SECS);
        assert_eq!(w.active_generation(100), Some(g1));

        // Exact boundary expiration at now == deadline (220).
        assert_eq!(w.remaining_seconds(219), 1);
        assert_eq!(w.remaining_seconds(220), 0);
        assert!(!w.is_active(220));

        // Exclusive reservation, failed commit release, retry with new token, and superseded reopen.
        let tok1 = w.try_reserve(150, g1).expect("first reserve");
        let tok1_raw = tok1.0;
        assert_eq!(w.try_reserve(150, g1), None);
        w.release_reservation(tok1);
        // Runtime defense-in-depth: a reconstructed stale token cannot consume after release.
        w.consume_reservation(ClaimToken(tok1_raw));
        assert!(w.is_active(151), "released window must stay open");

        let tok2 = w.try_reserve(151, g1).expect("retry reserve");
        assert_ne!(tok1_raw, tok2.0);
        w.release_reservation(ClaimToken(tok1_raw)); // duplicate stale release
        assert_eq!(w.try_reserve(152, g1), None, "retry still owns reservation");

        // Reopening supersedes g1; consuming tok2 must not close g2.
        let g2 = w.open(160, DEFAULT_CLAIM_WINDOW_SECS).expect("open g2");
        assert_ne!(g2, g1);
        w.consume_reservation(tok2);
        assert_eq!(w.active_generation(160), Some(g2));

        // Expired g2 cannot be reserved.
        assert_eq!(w.try_reserve(280, g2), None);

        // Fresh open + reserve + consume closes the window.
        let g3 = w.open(300, 60).expect("open g3");
        let tok3 = w.try_reserve(310, g3).expect("g3 reserve");
        w.consume_reservation(tok3);
        assert!(!w.is_active(310));
        assert_eq!(w.remaining_seconds(310), 0);
    }
}

#[cfg(kani)]
mod proofs;
