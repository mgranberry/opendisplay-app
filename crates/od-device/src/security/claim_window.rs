//! Bounded, locally-authorized SEC2 physical claim window (`OD-29` / `A14`).
//!
//! Backed by a single `AtomicU32` deadline in monotonic seconds so it works
//! lock-free across concurrent BLE and IP tasks on both 32-bit ARM (`nRF52840`)
//! and 32-bit RISC-V (`ESP32-C3`) without `AtomicU64`.

use core::sync::atomic::{AtomicU32, Ordering};

/// Default duration of a locally-authorized physical claim window (2 minutes).
pub const DEFAULT_CLAIM_WINDOW_SECS: u16 = 120;

/// Single authoritative owner of the board's bounded SEC2 claim-mode window.
///
/// Defaults to closed (`0`). Opening sets an explicit deadline; reading past the
/// deadline lazily closes the window; durable claim completion calls
/// [`Self::consume`] to immediately revoke authorization.
pub struct ClaimWindow {
    deadline_secs: AtomicU32,
}

impl ClaimWindow {
    /// Creates a closed claim window.
    pub const fn new() -> Self {
        Self {
            deadline_secs: AtomicU32::new(0),
        }
    }

    /// Opens (or refreshes) the claim window for `duration_secs` starting at `now_secs`.
    /// Passing `duration_secs == 0` closes the window.
    pub fn open(&self, now_secs: u32, duration_secs: u16) {
        if duration_secs == 0 {
            self.consume();
            return;
        }
        let deadline = now_secs.saturating_add(u32::from(duration_secs)).max(1);
        self.deadline_secs.store(deadline, Ordering::Release);
    }

    /// Immediately closes/consumes claim authorization (e.g. after durable claim commit).
    pub fn consume(&self) {
        self.deadline_secs.store(0, Ordering::Release);
    }

    /// Returns remaining claim-window seconds at `now_secs` (`0` when closed or expired).
    pub fn remaining_seconds(&self, now_secs: u32) -> u16 {
        let deadline = self.deadline_secs.load(Ordering::Acquire);
        if deadline == 0 || now_secs >= deadline {
            return 0;
        }
        (deadline - now_secs).min(u32::from(u16::MAX)) as u16
    }

    /// Returns `true` iff the claim window is currently open at `now_secs`.
    pub fn is_active(&self, now_secs: u32) -> bool {
        self.remaining_seconds(now_secs) > 0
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
    fn claim_window_defaults_closed_counts_down_expires_and_consumes() {
        let w = ClaimWindow::new();
        assert!(!w.is_active(0));
        assert_eq!(w.remaining_seconds(0), 0);

        w.open(100, 120);
        assert!(w.is_active(100));
        assert_eq!(w.remaining_seconds(100), 120);
        assert_eq!(w.remaining_seconds(219), 1);
        assert!(w.is_active(219));

        // Exact deadline expires.
        assert!(!w.is_active(220));
        assert_eq!(w.remaining_seconds(220), 0);
        assert_eq!(w.remaining_seconds(221), 0);

        // Reopen and consume immediately on durable claim.
        w.open(300, DEFAULT_CLAIM_WINDOW_SECS);
        assert!(w.is_active(310));
        assert_eq!(w.remaining_seconds(310), 110);
        w.consume();
        assert!(!w.is_active(310));
        assert_eq!(w.remaining_seconds(310), 0);
    }
}
