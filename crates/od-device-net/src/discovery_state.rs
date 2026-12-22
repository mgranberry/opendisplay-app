//! Pure, allocation-free `no_std` discovery publication state machine (proposed
//! shared scheduler for Wi-Fi mDNS and Thread SRP).
//!
//! Captures the exact invariants from `R4`, `R5`, `R7`, `R8`, `T4`, `T7`, `D1`, and `D2`:
//! - Unbound sockets disarm all deadlines (`next_deadline_ms() == None`, `R7`).
//! - Genuine transitions to bound clear `last_sent_ms` and mark dirty for immediate
//!   publication (`R5`, `D1`), while duplicate `on_bind_state(true)` calls are idempotent.
//! - In-flight publications are fenced by `(bind_gen, dirty_gen)` via [`PublishToken`]:
//!   completions from an old binding are ignored, and a `mark_dirty()` during an
//!   in-flight send survives `on_publish_ok` (`D2`).
//! - Failed encodes/sends NEVER discard pending `dirty` telemetry (`R8`) and
//!   apply bounded exponential backoff without spinning (`T4`).

/// Timing policy for a [`DiscoveryPublisherState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiscoveryPolicy {
    /// Minimum spacing between telemetry-driven publications (rate limit).
    pub min_interval_ms: u64,
    /// Periodic refresh interval when steady-state.
    pub refresh_interval_ms: u64,
    /// Initial retry backoff after an encode/send failure (clamped to `>= 1`).
    pub initial_backoff_ms: u64,
    /// Maximum retry backoff ceiling (clamped to `>= initial_backoff_ms`).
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

/// Generation-fenced token returned by [`DiscoveryPublisherState::begin_publish`]
/// and passed to [`DiscoveryPublisherState::on_publish_ok`] / `on_publish_err` (`D2`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublishToken {
    bind_gen: u32,
    dirty_gen: u32,
}

/// Pure discovery/announcement scheduler with zero I/O or platform dependencies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiscoveryPublisherState {
    policy: DiscoveryPolicy,
    bound: bool,
    dirty: bool,
    bind_gen: u32,
    dirty_gen: u32,
    last_sent_ms: Option<u64>,
    retry_after_ms: Option<u64>,
    backoff_ms: u64,
}

impl DiscoveryPublisherState {
    pub const fn new(mut policy: DiscoveryPolicy) -> Self {
        if policy.initial_backoff_ms == 0 {
            policy.initial_backoff_ms = 1;
        }
        if policy.max_backoff_ms < policy.initial_backoff_ms {
            policy.max_backoff_ms = policy.initial_backoff_ms;
        }
        Self {
            policy,
            bound: false,
            dirty: false,
            bind_gen: 0,
            dirty_gen: 0,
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
    /// Disarms all timers when unbound (`R7`) and resets `last_sent_ms` + bumps
    /// `bind_gen`/`dirty_gen` on a genuine transition to bound (`R5`, `D1`).
    /// Repeated `on_bind_state(true)` calls are idempotent and cannot bypass backoff.
    pub fn on_bind_state(&mut self, bound: bool) {
        if bound == self.bound {
            return;
        }
        self.bound = bound;
        if bound {
            self.bind_gen = self.bind_gen.wrapping_add(1);
            self.dirty_gen = self.dirty_gen.wrapping_add(1);
            self.dirty = true;
            self.last_sent_ms = None;
            self.retry_after_ms = None;
            self.backoff_ms = self.policy.initial_backoff_ms;
        } else {
            self.retry_after_ms = None;
        }
    }

    /// Marks telemetry, address, or service-capability metadata dirty for republication.
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
        self.dirty_gen = self.dirty_gen.wrapping_add(1);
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

    /// Captures a snapshot token at the start of an encode/send attempt (`D2`).
    /// Returns `None` when unbound.
    pub const fn begin_publish(&self) -> Option<PublishToken> {
        if !self.bound {
            return None;
        }
        Some(PublishToken {
            bind_gen: self.bind_gen,
            dirty_gen: self.dirty_gen,
        })
    }

    /// Records a successful encode and send at `now_ms` for `token`.
    /// Ignores stale completions from an older binding, and preserves `dirty` if
    /// `mark_dirty()` occurred after `begin_publish()` (`D2`).
    pub fn on_publish_ok(&mut self, token: PublishToken, now_ms: u64) {
        if !self.bound || token.bind_gen != self.bind_gen {
            return;
        }
        if token.dirty_gen == self.dirty_gen {
            self.dirty = false;
        }
        self.last_sent_ms = Some(now_ms);
        self.retry_after_ms = None;
        self.backoff_ms = self.policy.initial_backoff_ms;
    }

    /// Records a failed encode or send at `now_ms` for `token`, preserving `dirty` (`R8`)
    /// and arming bounded exponential backoff (`T4`). Ignores stale failures from an old binding.
    pub fn on_publish_err(&mut self, token: PublishToken, now_ms: u64) {
        if !self.bound || token.bind_gen != self.bind_gen {
            return;
        }
        self.dirty = true;
        let wait = self.backoff_ms.min(self.policy.max_backoff_ms);
        self.retry_after_ms = Some(now_ms.saturating_add(wait));
        self.backoff_ms = wait.saturating_mul(2).min(self.policy.max_backoff_ms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_state_enforces_r5_r7_r8_t4_d1_and_d2() {
        let mut st = DiscoveryPublisherState::new(DiscoveryPolicy::default());
        assert_eq!(st.next_deadline_ms(), None);
        assert!(st.begin_publish().is_none());

        // R5: binding marks dirty and schedules immediate publication.
        st.on_bind_state(true);
        assert!(st.is_dirty());
        assert!(st.should_publish(100));

        // R8 + T4: encode/send error preserves dirty and backs off exponentially.
        let tok1 = st.begin_publish().unwrap();
        st.on_publish_err(tok1, 100);
        assert!(st.is_dirty());
        assert_eq!(st.next_deadline_ms(), Some(5_100));
        // Duplicate bind(true) is idempotent and cannot bypass retry backoff.
        st.on_bind_state(true);
        assert_eq!(st.next_deadline_ms(), Some(5_100));

        // D2: newer change marked while send is in flight survives on_publish_ok.
        let tok2 = st.begin_publish().unwrap();
        st.mark_dirty();
        st.on_publish_ok(tok2, 5_100);
        assert!(st.is_dirty(), "newer change must survive in-flight ok (D2)");
        assert_eq!(st.next_deadline_ms(), Some(5_100 + 2_000));

        // Clean completion clears dirty.
        let tok3 = st.begin_publish().unwrap();
        st.on_publish_ok(tok3, 10_000);
        assert!(!st.is_dirty());
        assert_eq!(st.next_deadline_ms(), Some(10_000 + 240_000));

        // D1: rapid unbind -> rebind at 10_001 publishes immediately, not at 12_000.
        st.on_bind_state(false);
        assert_eq!(st.next_deadline_ms(), None);
        st.on_bind_state(true);
        assert!(st.should_publish(10_001));
        assert_eq!(st.next_deadline_ms(), Some(0));

        // Stale completion from old binding is ignored.
        st.on_publish_ok(tok3, 10_001);
        assert!(st.is_dirty());
        assert_eq!(st.next_deadline_ms(), Some(0));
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
        kani::assume(t0 <= u64::MAX - 2_000_000);
        assert!(st.next_deadline_ms().is_none());
        assert!(!st.should_publish(t0));

        // R5: binding marks dirty and makes publish immediately due.
        st.on_bind_state(true);
        assert!(st.is_bound());
        assert!(st.is_dirty());
        assert!(st.should_publish(t0));

        // R8 + T4: failed publish preserves dirty and schedules bounded backoff.
        let tok1 = st.begin_publish().expect("bound token");
        st.on_publish_err(tok1, t0);
        assert!(st.is_dirty());
        let due1 = st.next_deadline_ms().expect("bound retry has deadline");
        assert!(due1 == t0 + init_bo);
        assert!(st.should_publish(due1));
        assert!(!st.should_publish(due1 - 1));

        // Duplicate bind(true) cannot bypass retry backoff.
        st.on_bind_state(true);
        assert!(st.next_deadline_ms() == Some(due1));

        // Second failure doubles backoff, clamped to max_bo.
        let tok2 = st.begin_publish().expect("bound token");
        st.on_publish_err(tok2, due1);
        assert!(st.is_dirty());
        let due2 = st.next_deadline_ms().expect("second retry has deadline");
        let expected_wait2 = init_bo.saturating_mul(2).min(max_bo);
        assert!(due2 == due1 + expected_wait2);

        // D2: symbolic newer change during in-flight publish survives on_publish_ok.
        let changed_in_flight: bool = kani::any();
        let tok3 = st.begin_publish().expect("bound token");
        if changed_in_flight {
            st.mark_dirty();
        }
        st.on_publish_ok(tok3, due2);
        if changed_in_flight {
            assert!(st.is_dirty());
            assert!(st.next_deadline_ms() == Some(due2 + min_iv));
        } else {
            assert!(!st.is_dirty());
            assert!(st.next_deadline_ms() == Some(due2 + ref_iv));
        }

        // D1: rapid unbind + rebind publishes immediately (even at delta 0..=2000ms),
        // and stale token from previous binding cannot clear dirty.
        let rebind_delay: u64 = kani::any();
        kani::assume(rebind_delay <= 2_000);
        let t_rebind = due2 + rebind_delay;
        st.on_bind_state(false);
        assert!(st.next_deadline_ms().is_none());
        st.on_bind_state(true);
        assert!(st.is_dirty());
        assert!(st.should_publish(t_rebind));
        st.on_publish_ok(tok3, t_rebind); // stale binding generation -> ignored
        assert!(st.is_dirty());
        assert!(st.should_publish(t_rebind));

        kani::cover!(changed_in_flight);
        kani::cover!(!changed_in_flight);
        kani::cover!(expected_wait2 == max_bo);
        kani::cover!(expected_wait2 < max_bo);
    }
}
