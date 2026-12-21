//! Pure, allocation-free `no_std` discovery publication state machine shared
//! by Wi-Fi mDNS (`xteink-x4`) and Thread SRP (`nrf52`/`xiao-nrf52`).
//!
//! Captures the exact invariants from `R4`, `R5`, `R7`, `R8`, `T4`, and `T7`:
//! - Unbound sockets disarm all deadlines (`next_deadline_ms() == None`, `R7`).
//! - Binding immediately marks the service dirty for prompt publication (`R5`).
//! - Failed encodes/sends NEVER discard pending `dirty` telemetry (`R8`) and
//!   apply bounded exponential backoff without spinning (`T4`).

/// Timing policy for a [`DiscoveryPublisherState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiscoveryPolicy {
    /// Minimum spacing between telemetry-driven publications (rate limit).
    pub min_interval_ms: u64,
    /// Periodic refresh interval when steady-state.
    pub refresh_interval_ms: u64,
    /// Initial retry backoff after an encode/send failure.
    pub initial_backoff_ms: u64,
    /// Maximum retry backoff ceiling.
    pub max_backoff_ms: u64,
}

impl Default for DiscoveryPolicy {
    fn default() -> Self {
        Self {
            min_interval_ms: 2_000,
            refresh_interval_ms: 240_000,
            initial_backoff_ms: 5_000,
            max_backoff_ms: 60_000,
        }
    }
}

/// Pure discovery/announcement scheduler with zero I/O or platform dependencies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiscoveryPublisherState {
    policy: DiscoveryPolicy,
    bound: bool,
    dirty: bool,
    last_sent_ms: Option<u64>,
    retry_after_ms: Option<u64>,
    backoff_ms: u64,
}

impl DiscoveryPublisherState {
    pub const fn new(policy: DiscoveryPolicy) -> Self {
        Self {
            policy,
            bound: false,
            dirty: false,
            last_sent_ms: None,
            retry_after_ms: None,
            backoff_ms: policy.initial_backoff_ms,
        }
    }

    pub const fn is_bound(&self) -> bool {
        self.bound
    }

    pub const fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Updates whether the underlying discovery transport/socket is bound.
    /// Disarms all timers when unbound (`R7`) and marks dirty on transition to bound (`R5`).
    pub fn on_bind_state(&mut self, bound: bool) {
        if bound == self.bound {
            return;
        }
        self.bound = bound;
        if bound {
            self.dirty = true;
            self.retry_after_ms = None;
            self.backoff_ms = self.policy.initial_backoff_ms;
        } else {
            self.retry_after_ms = None;
        }
    }

    /// Marks telemetry, address, or service-capability metadata dirty for republication.
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Returns the next monotonic millisecond deadline when a publish attempt should run,
    /// or `None` when unbound (`R7`).
    pub fn next_deadline_ms(&self) -> Option<u64> {
        if !self.bound {
            return None;
        }
        if let Some(retry_at) = self.retry_after_ms {
            return Some(retry_at);
        }
        match self.last_sent_ms {
            None => Some(0),
            Some(last) => {
                if self.dirty {
                    Some(last.saturating_add(self.policy.min_interval_ms))
                } else {
                    Some(last.saturating_add(self.policy.refresh_interval_ms))
                }
            }
        }
    }

    /// Returns `true` when the caller should attempt to encode and send a publication at `now_ms`.
    pub fn should_publish(&self, now_ms: u64) -> bool {
        self.next_deadline_ms().is_some_and(|due| now_ms >= due)
    }

    /// Records a successful encode and send at `now_ms`.
    pub fn on_publish_ok(&mut self, now_ms: u64) {
        self.dirty = false;
        self.last_sent_ms = Some(now_ms);
        self.retry_after_ms = None;
        self.backoff_ms = self.policy.initial_backoff_ms;
    }

    /// Records a failed encode or send at `now_ms`, preserving `dirty` (`R8`) and
    /// arming bounded exponential backoff (`T4`).
    pub fn on_publish_err(&mut self, now_ms: u64) {
        self.dirty = true;
        if self.bound {
            let wait = self.backoff_ms.min(self.policy.max_backoff_ms);
            self.retry_after_ms = Some(now_ms.saturating_add(wait));
            self.backoff_ms = wait.saturating_mul(2).min(self.policy.max_backoff_ms);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_state_enforces_r5_r7_r8_and_t4_backoff() {
        let mut st = DiscoveryPublisherState::new(DiscoveryPolicy::default());
        assert_eq!(st.next_deadline_ms(), None);
        assert!(!st.should_publish(1_000_000));

        // R5: binding marks dirty and schedules immediate publication.
        st.on_bind_state(true);
        assert!(st.is_dirty());
        assert!(st.should_publish(100));

        // R8 + T4: encode/send error preserves dirty and backs off exponentially.
        st.on_publish_err(100);
        assert!(st.is_dirty());
        assert_eq!(st.next_deadline_ms(), Some(5_100));
        assert!(!st.should_publish(5_099));
        assert!(st.should_publish(5_100));

        st.on_publish_err(5_100);
        assert!(st.is_dirty());
        assert_eq!(st.next_deadline_ms(), Some(15_100));

        // Success clears dirty and resets backoff.
        st.on_publish_ok(15_100);
        assert!(!st.is_dirty());
        assert_eq!(st.next_deadline_ms(), Some(15_100 + 240_000));

        // R7: unbinding disarms all timers so no wakeups fire while unbound.
        st.on_bind_state(false);
        assert_eq!(st.next_deadline_ms(), None);
        assert!(!st.should_publish(u64::MAX));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn proof_discovery_publisher_state_invariants() {
        let min_iv: u64 = kani::any();
        let ref_iv: u64 = kani::any();
        let init_bo: u64 = kani::any();
        let max_bo: u64 = kani::any();
        kani::assume(min_iv <= 60_000);
        kani::assume(ref_iv >= min_iv && ref_iv <= 600_000);
        kani::assume(init_bo >= 1 && init_bo <= max_bo && max_bo <= 120_000);

        let policy = DiscoveryPolicy {
            min_interval_ms: min_iv,
            refresh_interval_ms: ref_iv,
            initial_backoff_ms: init_bo,
            max_backoff_ms: max_bo,
        };
        let mut st = DiscoveryPublisherState::new(policy);

        // R7: unbound state never publishes and has no deadline.
        let t0: u64 = kani::any();
        kani::assume(t0 <= u64::MAX - 1_000_000);
        assert!(st.next_deadline_ms().is_none());
        assert!(!st.should_publish(t0));

        // R5: binding marks dirty and makes publish immediately due.
        st.on_bind_state(true);
        assert!(st.is_bound());
        assert!(st.is_dirty());
        assert!(st.should_publish(t0));

        // R8 + T4: failed publish preserves dirty and schedules bounded backoff.
        st.on_publish_err(t0);
        assert!(st.is_dirty());
        let due1 = st.next_deadline_ms().expect("bound retry has deadline");
        assert!(due1 == t0 + init_bo);
        assert!(st.should_publish(due1));
        if init_bo > 0 {
            assert!(!st.should_publish(due1 - 1));
        }

        // Second failure doubles backoff, clamped to max_bo.
        st.on_publish_err(due1);
        assert!(st.is_dirty());
        let due2 = st.next_deadline_ms().expect("second retry has deadline");
        let expected_wait2 = init_bo.saturating_mul(2).min(max_bo);
        assert!(due2 == due1 + expected_wait2);

        // Success clears dirty and schedules refresh_interval_ms.
        st.on_publish_ok(due2);
        assert!(!st.is_dirty());
        assert!(st.next_deadline_ms() == Some(due2 + ref_iv));

        // Unbinding disarms timers completely (R7).
        st.on_bind_state(false);
        assert!(st.next_deadline_ms().is_none());
        assert!(!st.should_publish(u64::MAX));
        kani::cover!(expected_wait2 == max_bo);
        kani::cover!(expected_wait2 < max_bo);
    }
}
