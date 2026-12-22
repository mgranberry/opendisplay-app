//! Bounded, generation-tracked, token-fenced SEC2 physical claim window
//! (`OD-29` / `A14`).
//!
//! Pure `no_std`, zero-dependency state machine using `Cell<u32>` so boards wrap
//! it in a `CriticalSectionRawMutex` blocking mutex (works identically on 32-bit
//! ARM `nRF52840`, 32-bit RISC-V `ESP32-C3`, and `std` host tests without needing
//! hardware CAS / `AtomicU64`).

use core::cell::Cell;

/// Default duration of a locally-authorized physical claim window (2 minutes).
pub const DEFAULT_CLAIM_WINDOW_SECS: u16 = 120;

/// Single authoritative owner of a board's bounded SEC2 claim-mode window.
///
/// - Defaults to closed (`deadline_secs = 0`).
/// - Each physical opening increments `generation` (never 0) and clears any
///   stale reservation from a superseded generation.
/// - Before starting durable persistence, a transport must reserve the exact
///   generation bound to its pending claim (`try_reserve`), obtaining a unique
///   nonzero attempt `token`.
/// - On commit failure, `release_reservation(token)` frees the reservation only
///   if `token` is still the active reservation (a duplicate release from an
///   earlier attempt cannot release a retry in the same window).
/// - On commit success, `consume_reservation(token)` closes the window ONLY if
///   `token` is still the active reservation (a released or superseded attempt
///   can never close a still-valid or newer window).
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
    /// Passing `duration_secs == 0` closes the window and returns `0`.
    pub fn open(&self, now_secs: u32, duration_secs: u16) -> u32 {
        if duration_secs == 0 {
            self.deadline_secs.set(0);
            self.reserved_token.set(0);
            return 0;
        }
        let next_gen = self.generation.get().wrapping_add(1).max(1);
        let deadline = now_secs.saturating_add(u32::from(duration_secs)).max(1);
        self.generation.set(next_gen);
        self.deadline_secs.set(deadline);
        self.reserved_token.set(0);
        next_gen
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
    pub fn active_generation(&self, now_secs: u32) -> Option<u32> {
        if self.remaining_seconds(now_secs) > 0 {
            let g = self.generation.get();
            (g != 0).then_some(g)
        } else {
            None
        }
    }

    /// Returns `true` iff the claim window is currently open at `now_secs`.
    pub fn is_active(&self, now_secs: u32) -> bool {
        self.active_generation(now_secs).is_some()
    }

    /// Reserves `expected_gen` exclusively before starting durable persistence,
    /// returning a unique nonzero attempt token on success.
    ///
    /// Returns `None` if expired, replaced by a newer generation, or already reserved.
    pub fn try_reserve(&self, now_secs: u32, expected_gen: u32) -> Option<u32> {
        if expected_gen == 0 || self.active_generation(now_secs) != Some(expected_gen) {
            return None;
        }
        if self.reserved_token.get() != 0 {
            return None;
        }
        let tok = self.next_token.get().wrapping_add(1).max(1);
        self.next_token.set(tok);
        self.reserved_token.set(tok);
        Some(tok)
    }

    /// Releases a reservation after a failed commit, only if `token` is still
    /// the current active reservation (never disturbs a retry or newer opening).
    pub fn release_reservation(&self, token: u32) {
        if token != 0 && self.reserved_token.get() == token {
            self.reserved_token.set(0);
        }
    }

    /// Consumes a reservation after durable commit succeeds, closing the window
    /// ONLY if `token` is still the active reservation (never clears a released
    /// window or a newer physical opening made while persistence was suspended).
    pub fn consume_reservation(&self, token: u32) {
        if token != 0 && self.reserved_token.get() == token {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claim_window_defaults_closed_counts_down_expires_reserves_and_fences_tokens() {
        let w = ClaimWindow::new();
        assert!(!w.is_active(0));
        assert_eq!(w.remaining_seconds(0), 0);
        assert_eq!(w.active_generation(0), None);
        assert_eq!(w.try_reserve(0, 1), None);

        let g1 = w.open(100, 120);
        assert_eq!(g1, 1);
        assert!(w.is_active(100));
        assert_eq!(w.active_generation(100), Some(g1));
        assert_eq!(w.remaining_seconds(100), 120);
        assert_eq!(w.remaining_seconds(219), 1);

        // Competing reservation for g1 fails while reserved; release restores eligibility
        // and a duplicate release from attempt 1 cannot release attempt 2's retry.
        let tok1 = w.try_reserve(150, g1).expect("first reserve");
        assert_eq!(w.try_reserve(150, g1), None);
        w.release_reservation(tok1);
        // Stale consume after release cannot close the still-valid window.
        w.consume_reservation(tok1);
        assert!(w.is_active(150));

        let tok2 = w.try_reserve(151, g1).expect("retry reserve");
        assert_ne!(tok1, tok2);
        w.release_reservation(tok1); // duplicate stale release
        assert_eq!(w.try_reserve(152, g1), None, "retry still owns reservation");

        // New physical opening during a suspended write supersedes g1 -> old consume does NOT clear g2!
        let g2 = w.open(160, 120);
        assert_eq!(g2, 2);
        w.consume_reservation(tok2);
        assert_eq!(w.active_generation(160), Some(g2));
        assert_eq!(w.remaining_seconds(160), 120);

        // Exact deadline expires g2.
        assert!(!w.is_active(280));
        assert_eq!(w.remaining_seconds(280), 0);
        assert_eq!(w.try_reserve(280, g2), None);

        // Reopen, reserve, and consume matching token closes immediately.
        let g3 = w.open(300, DEFAULT_CLAIM_WINDOW_SECS);
        let tok3 = w.try_reserve(310, g3).expect("g3 reserve");
        w.consume_reservation(tok3);
        assert!(!w.is_active(310));
        assert_eq!(w.remaining_seconds(310), 0);
    }
}

#[cfg(kani)]
mod proofs;
