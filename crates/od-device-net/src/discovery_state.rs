//! Pure, allocation-free `no_std` discovery publication state machine shared by
//! Wi-Fi mDNS (`xteink-x4`) and Thread SRP (`nrf52` / `xiao-nrf52`) (`OD-160`).
//!
//! Captures the exact invariants from `R4`, `R5`, `R7`, `R8`, `T4`, `T7`, `D1`, and `D2`:
//! - Unbound sockets/missing addresses disarm all deadlines (`next_deadline_ms() == None`, `R7`).
//! - Genuine rebinds or endpoint/service changes clear `last_sent_ms` and mark dirty for
//!   immediate publication (`R5`, `D1`), while duplicate `on_bind_state(true)` calls are
//!   idempotent and cannot bypass retry backoff.
//! - In-flight publications are fenced by a move-only, `#[must_use]` [`PublishToken`]
//!   carrying `(attempt_gen, dirty_gen)`: the Rust type system prevents double-completing
//!   a token at compile time, and the generation fence rejects superseded completions at
//!   runtime. A `mark_dirty()` during an in-flight send survives `on_publish_ok` (`D2`).
//! - Failed encodes/sends NEVER discard pending `dirty` telemetry (`R8`) and
//!   apply bounded exponential backoff without spinning (`T4`).

use crate::discovery::{DISCOVERY_MIN_REPUBLISH_MS, DISCOVERY_REFRESH_SECS};

/// Thread SRP steady-state periodic refresh interval (8 minutes).
///
/// Stays safely inside Home Assistant's 10-minute (600 s) freshness budget
/// (leaving 2 minutes of headroom for 30 s retries if a refresh packet drops)
/// while halving steady-state SRP radio wakeups compared to 240 s Wi-Fi mDNS.
pub const THREAD_SRP_REFRESH_SECS: u32 = 480;

/// Thread SRP registration failure retry floor (`T4` / `OD-160`).
pub const THREAD_SRP_RETRY_MS: u32 = 30_000;

/// Timing policy for a [`DiscoveryPublisherState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiscoveryPolicy {
    /// Minimum spacing between telemetry-driven publications (rate limit).
    pub min_interval_ms: u32,
    /// Periodic refresh interval when steady-state.
    pub refresh_interval_ms: u32,
    /// Initial retry backoff after an encode/send failure (clamped to `>= 1`).
    pub initial_backoff_ms: u32,
    /// Maximum retry backoff ceiling (clamped to `>= initial_backoff_ms`).
    pub max_backoff_ms: u32,
}

impl DiscoveryPolicy {
    /// Default Wi-Fi mDNS policy (`2s` min republish, `240s` refresh, `2s..60s` backoff).
    pub const fn mdns_default() -> Self {
        Self {
            min_interval_ms: DISCOVERY_MIN_REPUBLISH_MS,
            refresh_interval_ms: DISCOVERY_REFRESH_SECS * 1_000,
            initial_backoff_ms: DISCOVERY_MIN_REPUBLISH_MS,
            max_backoff_ms: 60_000,
        }
    }

    /// Default Thread SRP policy (`8m` steady refresh, fixed `30s` retry floor `T4`).
    pub const fn thread_srp_default() -> Self {
        Self {
            min_interval_ms: DISCOVERY_MIN_REPUBLISH_MS,
            refresh_interval_ms: THREAD_SRP_REFRESH_SECS * 1_000,
            initial_backoff_ms: THREAD_SRP_RETRY_MS,
            max_backoff_ms: THREAD_SRP_RETRY_MS,
        }
    }
}

impl Default for DiscoveryPolicy {
    fn default() -> Self {
        Self {
            min_interval_ms: DISCOVERY_MIN_REPUBLISH_MS,
            refresh_interval_ms: DISCOVERY_REFRESH_SECS * 1_000,
            initial_backoff_ms: 5_000,
            max_backoff_ms: 60_000,
        }
    }
}

/// Linear, move-only generation-fenced token returned by
/// [`DiscoveryPublisherState::begin_publish`] and consumed by
/// [`DiscoveryPublisherState::on_publish_ok`] or `on_publish_err` (`D2`, `OD-160`).
///
/// Intentionally neither `Copy` nor `Clone` with private fields so callers
/// outside `discovery_state` cannot forge a token or double-complete an attempt:
///
/// ```compile_fail
/// use od_device_net::discovery_state::PublishToken;
///
/// let _forged = PublishToken {
///     attempt_gen: 1,
///     dirty_gen: 1,
/// };
/// ```
///
/// ```compile_fail
/// use od_device_net::discovery_state::{DiscoveryPolicy, DiscoveryPublisherState};
///
/// let mut state = DiscoveryPublisherState::new(DiscoveryPolicy::mdns_default());
/// state.on_bind_state(true);
/// let token = state.begin_publish().unwrap();
/// state.on_publish_ok(token, 1_000);
/// state.on_publish_err(token, 1_000);
/// ```
///
/// Compiling twin (single move-only completion of an active attempt):
///
/// ```
/// use od_device_net::discovery_state::{DiscoveryPolicy, DiscoveryPublisherState};
///
/// let mut state = DiscoveryPublisherState::new(DiscoveryPolicy::mdns_default());
/// state.on_bind_state(true);
/// let token = state.begin_publish().expect("bound and dirty");
/// state.on_publish_ok(token, 1_000);
/// assert!(!state.is_dirty());
/// ```
#[must_use = "complete every publish attempt with on_publish_ok or on_publish_err"]
#[derive(Debug, PartialEq, Eq)]
pub struct PublishToken {
    attempt_gen: u32,
    dirty_gen: u32,
}

/// Pure discovery/announcement scheduler with zero I/O or platform dependencies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiscoveryPublisherState {
    last_sent_ms: Option<u64>,
    retry_after_ms: Option<u64>,
    policy: DiscoveryPolicy,
    attempt_gen: u32,
    dirty_gen: u32,
    backoff_ms: u32,
    bound: bool,
    was_bound: bool,
    dirty: bool,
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
            was_bound: false,
            dirty: false,
            attempt_gen: 0,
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

    /// Seeds the outcome of an initial boot-time registration performed before the
    /// transport/address became bound (e.g., OpenThread `srp_autostart` before IPv6
    /// assignment). Leaves the scheduler unbound (`next_deadline_ms() == None`) so
    /// no-address sleep is preserved, and carries the initial refresh/retry deadline
    /// into the first `on_bind_state(true)` without an extra wake.
    pub fn seed_initial_result(&mut self, ok: bool, now_ms: u64) {
        if self.bound || self.was_bound {
            return;
        }
        self.last_sent_ms = Some(now_ms);
        if ok {
            self.dirty = false;
            self.retry_after_ms = None;
            self.backoff_ms = self.policy.initial_backoff_ms;
        } else {
            self.dirty = true;
            let wait = self
                .policy
                .initial_backoff_ms
                .min(self.policy.max_backoff_ms);
            self.retry_after_ms = Some(now_ms.saturating_add(u64::from(wait)));
            self.backoff_ms = wait.saturating_mul(2).min(self.policy.max_backoff_ms);
        }
    }

    /// Updates whether the underlying discovery transport/socket/address is bound.
    /// Disarms all timers when unbound (`R7`). On a genuine transition to bound:
    /// - if this is a fresh unbound scheduler (`last_sent_ms == None`) or a rebind
    ///   after a prior bound phase (`was_bound == true`), clears `last_sent_ms` and
    ///   marks dirty for immediate publication (`R5`, `D1`);
    /// - if seeded via [`Self::seed_initial_result`] before the first bind, preserves
    ///   that initial refresh/retry schedule so boot registration does not cause an
    ///   extra wake.
    ///
    /// Repeated `on_bind_state(true)` calls are idempotent and cannot bypass backoff.
    pub fn on_bind_state(&mut self, bound: bool) {
        if bound == self.bound {
            return;
        }
        self.bound = bound;
        if bound {
            self.attempt_gen = self.attempt_gen.wrapping_add(1);
            if self.was_bound || self.last_sent_ms.is_none() {
                self.dirty_gen = self.dirty_gen.wrapping_add(1);
                self.dirty = true;
                self.last_sent_ms = None;
                self.retry_after_ms = None;
                self.backoff_ms = self.policy.initial_backoff_ms;
            }
            self.was_bound = true;
        } else {
            self.retry_after_ms = None;
        }
    }

    /// Records a transport endpoint or advertised-service change (e.g., new DHCPv4
    /// or Thread IPv6 address, `R5`): supersedes any
    /// in-flight attempt, marks dirty, and makes republication immediately due when
    /// bound without bypassing unbound sleep (`R7`).
    pub fn on_endpoint_changed(&mut self) {
        self.attempt_gen = self.attempt_gen.wrapping_add(1);
        self.dirty_gen = self.dirty_gen.wrapping_add(1);
        self.dirty = true;
        self.last_sent_ms = None;
        self.retry_after_ms = None;
        self.backoff_ms = self.policy.initial_backoff_ms;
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
                    Some(last.saturating_add(u64::from(self.policy.min_interval_ms)))
                } else {
                    Some(last.saturating_add(u64::from(self.policy.refresh_interval_ms)))
                }
            }
        }
    }

    /// Returns `true` when the caller should attempt to encode and send a publication at `now_ms`.
    pub fn should_publish(&self, now_ms: u64) -> bool {
        self.next_deadline_ms().is_some_and(|due| now_ms >= due)
    }

    /// Captures a linear snapshot token at the start of an encode/send attempt (`D2`).
    /// Returns `None` when unbound. Starting a send supersedes all earlier
    /// attempts, including retries of the same snapshot on the same binding.
    pub const fn begin_publish(&mut self) -> Option<PublishToken> {
        if !self.bound {
            return None;
        }
        self.attempt_gen = self.attempt_gen.wrapping_add(1);
        Some(PublishToken {
            attempt_gen: self.attempt_gen,
            dirty_gen: self.dirty_gen,
        })
    }

    fn accept_completion(&mut self, token: PublishToken) -> Option<u32> {
        if !self.bound || token.attempt_gen != self.attempt_gen {
            return None;
        }
        self.attempt_gen = self.attempt_gen.wrapping_add(1);
        Some(token.dirty_gen)
    }

    /// Records a successful encode and send at `now_ms`, consuming `token`.
    /// Ignores superseded completions, and preserves `dirty` if `mark_dirty()`
    /// occurred after `begin_publish()` (`D2`).
    pub fn on_publish_ok(&mut self, token: PublishToken, now_ms: u64) {
        let Some(token_dirty_gen) = self.accept_completion(token) else {
            return;
        };
        if token_dirty_gen == self.dirty_gen {
            self.dirty = false;
        }
        self.last_sent_ms = Some(now_ms);
        self.retry_after_ms = None;
        self.backoff_ms = self.policy.initial_backoff_ms;
    }

    /// Records a failed encode or send at `now_ms`, consuming `token`, preserving
    /// `dirty` (`R8`) and arming bounded exponential backoff (`T4`).
    pub fn on_publish_err(&mut self, token: PublishToken, now_ms: u64) {
        if self.accept_completion(token).is_none() {
            return;
        }
        self.dirty = true;
        let wait = self.backoff_ms.min(self.policy.max_backoff_ms);
        self.retry_after_ms = Some(now_ms.saturating_add(u64::from(wait)));
        self.backoff_ms = wait.saturating_mul(2).min(self.policy.max_backoff_ms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_success_cannot_shorten_newer_retry() {
        let mut state = DiscoveryPublisherState::new(DiscoveryPolicy::default());
        state.on_bind_state(true);
        let old = state.begin_publish().unwrap();
        state.mark_dirty();
        assert!(state.should_publish(10));
        let newer = state.begin_publish().unwrap();
        state.on_publish_err(newer, 10);
        state.on_publish_ok(old, 11);
        assert_eq!(state.next_deadline_ms(), Some(5_010));
        assert!(!state.should_publish(2_011));
        assert!(state.should_publish(5_010));
    }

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
        let tok_stale = st.begin_publish().unwrap();
        st.on_bind_state(false);
        assert_eq!(st.next_deadline_ms(), None);
        st.on_bind_state(true);
        assert!(st.should_publish(10_001));
        assert_eq!(st.next_deadline_ms(), Some(0));

        // Stale completion from old binding is ignored.
        st.on_publish_ok(tok_stale, 10_001);
        assert!(st.is_dirty());
        assert_eq!(st.next_deadline_ms(), Some(0));
    }

    #[test]
    fn thread_srp_seed_initial_preserves_sleep_and_30s_retry_floor() {
        let mut st = DiscoveryPublisherState::new(DiscoveryPolicy::thread_srp_default());
        st.seed_initial_result(true, 1_000);
        assert_eq!(st.next_deadline_ms(), None);
        st.on_bind_state(true);
        assert_eq!(st.next_deadline_ms(), Some(481_000));

        let mut fail_st = DiscoveryPublisherState::new(DiscoveryPolicy::thread_srp_default());
        fail_st.seed_initial_result(false, 1_000);
        assert_eq!(fail_st.next_deadline_ms(), None);
        fail_st.on_bind_state(true);
        assert_eq!(fail_st.next_deadline_ms(), Some(31_000));
        // Second failure keeps the fixed 30s Thread retry floor.
        let tok = fail_st.begin_publish().unwrap();
        fail_st.on_publish_err(tok, 31_000);
        assert_eq!(fail_st.next_deadline_ms(), Some(61_000));
    }

    #[test]
    fn deterministic_clock_traces_match_mdns_and_thread_srp_contracts() {
        // 1. Wi-Fi mDNS trace: first bind, telemetry throttle, failure backoff,
        //    address change, missing address sleep, and reconnect.
        let mut mdns = DiscoveryPublisherState::new(DiscoveryPolicy::mdns_default());
        assert_eq!(mdns.next_deadline_ms(), None); // unbound sleep (R7)

        mdns.on_bind_state(true);
        assert_eq!(mdns.next_deadline_ms(), Some(0)); // immediate initial publish
        let t = mdns.begin_publish().unwrap();
        mdns.on_publish_ok(t, 1_000);
        assert_eq!(mdns.next_deadline_ms(), Some(241_000)); // 240s steady refresh

        // Telemetry inside 2s throttle window wakes at t + 2_000.
        mdns.mark_dirty();
        assert!(!mdns.should_publish(2_999));
        assert_eq!(mdns.next_deadline_ms(), Some(3_000));

        // Send/encode failure preserves dirty and retries after 2s initial backoff (R8).
        let t = mdns.begin_publish().unwrap();
        mdns.on_publish_err(t, 3_000);
        assert!(mdns.is_dirty());
        assert_eq!(mdns.next_deadline_ms(), Some(5_000));

        // Address change forces immediate republish.
        mdns.on_endpoint_changed();
        assert_eq!(mdns.next_deadline_ms(), Some(0));
        let t = mdns.begin_publish().unwrap();
        mdns.on_publish_ok(t, 5_500);
        assert_eq!(mdns.next_deadline_ms(), Some(245_500));

        // Missing address disarms timer completely; reconnect publishes immediately.
        mdns.on_bind_state(false);
        assert_eq!(mdns.next_deadline_ms(), None);
        mdns.on_bind_state(true);
        assert_eq!(mdns.next_deadline_ms(), Some(0));

        // 2. Thread SRP trace: boot seed ok -> no-address sleep -> first IPv6 (no extra wake)
        //    -> endpoint change immediate -> telemetry throttle -> failure 30s floor -> IPv6 lost/regained.
        let mut srp = DiscoveryPublisherState::new(DiscoveryPolicy::thread_srp_default());
        srp.seed_initial_result(true, 500);
        assert_eq!(srp.next_deadline_ms(), None); // no-address sleep (T4)
        srp.on_bind_state(true);
        assert_eq!(srp.next_deadline_ms(), Some(480_500)); // zero extra wake on first IPv6

        // Endpoint/service change triggers immediate SRP republish (R5).
        srp.on_endpoint_changed();
        assert_eq!(srp.next_deadline_ms(), Some(0));
        let t = srp.begin_publish().unwrap();
        srp.on_publish_ok(t, 2_000);
        assert_eq!(srp.next_deadline_ms(), Some(482_000));

        // Telemetry dirty wakes at 2s min interval; failure enforces fixed 30s retry floor.
        srp.mark_dirty();
        assert_eq!(srp.next_deadline_ms(), Some(4_000));
        let t = srp.begin_publish().unwrap();
        srp.on_publish_err(t, 4_000);
        assert_eq!(srp.next_deadline_ms(), Some(34_000));
        // Telemetry arriving during 30s backoff cannot bypass retry floor.
        srp.mark_dirty();
        assert_eq!(srp.next_deadline_ms(), Some(34_000));

        // IPv6 lost sleeps; IPv6 regained publishes immediately.
        srp.on_bind_state(false);
        assert_eq!(srp.next_deadline_ms(), None);
        srp.on_bind_state(true);
        assert_eq!(srp.next_deadline_ms(), Some(0));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn bound() -> DiscoveryPublisherState {
        let mut s = DiscoveryPublisherState::new(DiscoveryPolicy::default());
        s.on_bind_state(true);
        s
    }

    #[kani::proof]
    fn proof_discovery_stale_binding_completion_is_inert() {
        let mut s = bound();
        let old = s.begin_publish().unwrap();
        s.on_bind_state(false);
        s.on_bind_state(true);
        let current = s.begin_publish().unwrap();
        if kani::any() {
            s.on_publish_err(current, 10);
        } else {
            s.on_publish_ok(current, 10);
        }
        let before = s;
        let failure: bool = kani::any();
        if failure {
            s.on_publish_err(old, 11);
        } else {
            s.on_publish_ok(old, 11);
        }
        assert!(s == before);
        kani::cover!(failure && before.is_dirty());
        kani::cover!(!failure && !before.is_dirty());
    }

    #[kani::proof]
    fn proof_discovery_malformed_backoff_policy_normalizes() {
        let mut s = DiscoveryPublisherState::new(DiscoveryPolicy {
            initial_backoff_ms: 0,
            max_backoff_ms: 0,
            ..DiscoveryPolicy::default()
        });
        s.on_bind_state(true);
        let token = s.begin_publish().unwrap();
        s.on_publish_err(token, 1);
        assert!(s.next_deadline_ms() == Some(2));
    }

    #[kani::proof]
    fn proof_discovery_latest_attempt_owns_completion() {
        let mut state = DiscoveryPublisherState::new(DiscoveryPolicy::default());
        state.on_bind_state(true);
        let old = state.begin_publish().unwrap();
        let changed: bool = kani::any();
        if changed {
            state.mark_dirty();
        }
        let newer = state.begin_publish().unwrap();
        let pending = state;
        let stale_success: bool = kani::any();
        if stale_success {
            state.on_publish_ok(old, 9);
        } else {
            state.on_publish_err(old, 9);
        }
        assert!(state == pending);
        let failed: bool = kani::any();
        if failed {
            state.on_publish_err(newer, 10);
            assert!(state.next_deadline_ms() == Some(5_010));
        } else {
            state.on_publish_ok(newer, 10);
            assert!(state.next_deadline_ms() == Some(240_010));
        }
        assert!(!state.should_publish(2_011));
        kani::cover!(changed && failed && stale_success);
        kani::cover!(!changed && !failed && !stale_success);
    }

    #[kani::proof]
    fn proof_discovery_seed_initial_and_endpoint_change_invariants() {
        let t0: u64 = kani::any();
        kani::assume(t0 <= u64::MAX - 1_000_000);
        let initial_ok: bool = kani::any();

        let mut st = DiscoveryPublisherState::new(DiscoveryPolicy::thread_srp_default());
        st.seed_initial_result(initial_ok, t0);
        // Unbound sleep preserved regardless of initial outcome (R7).
        assert!(st.next_deadline_ms().is_none());
        assert!(st.begin_publish().is_none());

        // First bind preserves initial schedule without extra wake.
        st.on_bind_state(true);
        if initial_ok {
            assert!(st.next_deadline_ms() == Some(t0 + 480_000));
            assert!(!st.is_dirty());
        } else {
            assert!(st.next_deadline_ms() == Some(t0 + 30_000));
            assert!(st.is_dirty());
        }

        // Endpoint/service change supersedes in-flight token and schedules immediate send.
        let stale = st.begin_publish().expect("bound");
        st.on_endpoint_changed();
        assert!(st.is_dirty());
        assert!(st.next_deadline_ms() == Some(0));
        let snapshot = st;
        st.on_publish_ok(stale, t0 + 1);
        assert!(st == snapshot);

        // Endpoint change while unbound preserves unbound sleep but marks dirty.
        st.on_bind_state(false);
        st.on_endpoint_changed();
        assert!(st.next_deadline_ms().is_none());
        assert!(st.is_dirty());

        // Subsequent rebind publishes immediately (D1).
        st.on_bind_state(true);
        assert!(st.next_deadline_ms() == Some(0));

        kani::cover!(initial_ok);
        kani::cover!(!initial_ok);
    }

    #[kani::proof]
    fn proof_discovery_publisher_state_invariants() {
        let min_iv: u32 = kani::any();
        let ref_iv: u32 = kani::any();
        let init_bo: u32 = kani::any();
        let max_bo: u32 = kani::any();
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
        assert!(due1 == t0 + u64::from(init_bo));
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
        assert!(due2 == due1 + u64::from(expected_wait2));

        // D2: symbolic newer change during in-flight publish survives on_publish_ok.
        let changed_in_flight: bool = kani::any();
        let tok3 = st.begin_publish().expect("bound token");
        if changed_in_flight {
            st.mark_dirty();
        }
        st.on_publish_ok(tok3, due2);
        if changed_in_flight {
            assert!(st.is_dirty());
            assert!(st.next_deadline_ms() == Some(due2 + u64::from(min_iv)));
        } else {
            assert!(!st.is_dirty());
            assert!(st.next_deadline_ms() == Some(due2 + u64::from(ref_iv)));
        }

        // D1: rapid unbind + rebind publishes immediately (even at delta 0..=2000ms),
        // and stale token from previous binding cannot clear dirty.
        let rebind_delay: u64 = kani::any();
        kani::assume(rebind_delay <= 2_000);
        let t_rebind = due2 + rebind_delay;
        let stale = st.begin_publish().expect("bound token");
        st.on_bind_state(false);
        assert!(st.next_deadline_ms().is_none());
        st.on_bind_state(true);
        assert!(st.is_dirty());
        assert!(st.should_publish(t_rebind));
        st.on_publish_ok(stale, t_rebind); // stale binding generation -> ignored
        assert!(st.is_dirty());
        assert!(st.should_publish(t_rebind));

        kani::cover!(changed_in_flight);
        kani::cover!(!changed_in_flight);
        kani::cover!(expected_wait2 == max_bo);
        kani::cover!(expected_wait2 < max_bo);
    }
}
