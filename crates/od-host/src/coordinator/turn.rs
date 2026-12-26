//! Single deterministic turn API for driving [`Coordinator`] (`OD-166`).
//!
//! Callers advance time and deliver at most one [`CoordinatorEvent`] per call to
//! [`Coordinator::step_turn`], receiving a non-`Clone`, `#[must_use]` [`EffectBatch`]
//! together with an exhaustive [`WakePlan`]. Socket waits, abort handles, and async
//! executor choices remain outside this module.

use super::ports::{Authenticator, Storage};
use super::{Coordinator, CoordinatorEffect, CoordinatorEvent};

/// Exhaustive scheduler wake decision returned by [`Coordinator::step_turn`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakePlan {
    /// Runnable work or a due timer exists at `now_ms`; poll again immediately.
    Ready,
    /// No work is immediately runnable, but a live deadline exists strictly after `now_ms`.
    WaitUntil(u64),
    /// No runnable work and no live deadlines exist; the adapter may park until an external event arrives.
    Parked,
}

/// Owned, non-`Clone`, `#[must_use]` batch of effects produced by a single coordinator turn.
///
/// Consuming the batch with [`Self::into_vec`] prevents a caller from accidentally
/// dispatching the same batch twice or silently discarding it:
///
/// ```
/// use od_host::coordinator::ports::{FakeAuthenticator, MemoryStorage};
/// use od_host::coordinator::types::CoordinatorConfig;
/// use od_host::coordinator::{Coordinator, WakePlan};
///
/// let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
/// let mut auth = FakeAuthenticator::always_succeed(None);
/// let turn = coord.step_turn(0, None, &mut auth);
/// let effects = turn.effects.into_vec();
/// assert!(effects.is_empty());
/// assert_eq!(turn.next_wake, WakePlan::Parked);
/// ```
///
/// Dispatching the same owned [`EffectBatch`] twice fails to compile:
///
/// ```compile_fail
/// use od_host::coordinator::ports::{FakeAuthenticator, MemoryStorage};
/// use od_host::coordinator::types::CoordinatorConfig;
/// use od_host::coordinator::Coordinator;
///
/// let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
/// let mut auth = FakeAuthenticator::always_succeed(None);
/// let turn = coord.step_turn(0, None, &mut auth);
/// let _first = turn.effects.into_vec();
/// let _second = turn.effects.into_vec();
/// ```
#[must_use = "EffectBatch must be dispatched with into_vec() so coordinator effects are not silently dropped"]
#[derive(Debug)]
pub struct EffectBatch(Vec<CoordinatorEffect>);

impl EffectBatch {
    pub(crate) fn new(effects: Vec<CoordinatorEffect>) -> Self {
        Self(effects)
    }

    pub(crate) fn empty() -> Self {
        Self(Vec::new())
    }

    pub(crate) fn as_mut_vec(&mut self) -> &mut Vec<CoordinatorEffect> {
        &mut self.0
    }

    /// Returns `true` when this turn emitted no effects.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the number of effects in this batch.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Consumes the batch and yields its ordered [`CoordinatorEffect`] list for dispatch.
    pub fn into_vec(self) -> Vec<CoordinatorEffect> {
        self.0
    }
}

/// Complete output of a single [`Coordinator::step_turn`] invocation.
#[must_use = "TurnOutput contains EffectBatch and WakePlan that must be handled by the driver"]
#[derive(Debug)]
pub struct TurnOutput {
    pub effects: EffectBatch,
    pub next_wake: WakePlan,
}

/// Outcome of the coordinator's timer-first deadline tie policy at `now_ms`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeadlineTieOutcome {
    /// `now_ms >= deadline`: timer expiration runs first; the competing event cannot complete the expired op.
    TimerExpiredFirst,
    /// Timer is absent or strictly in the future: the event runs normally.
    EventRuns,
    /// No event supplied and no timer is due.
    Idle,
}

/// Pure wake-plan classification shared by [`Coordinator::wake_plan`] and formal proofs.
pub fn classify_wake_plan(
    now_ms: u64,
    has_ready_work: bool,
    next_deadline: Option<u64>,
) -> WakePlan {
    if has_ready_work {
        return WakePlan::Ready;
    }
    match next_deadline {
        Some(deadline) if deadline <= now_ms => WakePlan::Ready,
        Some(deadline) => WakePlan::WaitUntil(deadline),
        None => WakePlan::Parked,
    }
}

/// Fold a single live slot deadline into the running minimum (`None` means no deadline yet).
pub(crate) fn fold_min_deadline(current: Option<u64>, candidate: u64) -> Option<u64> {
    Some(match current {
        Some(m) if m <= candidate => m,
        _ => candidate,
    })
}

/// Pure minimum-deadline fold over optional slot deadlines.
pub fn min_live_deadline(deadlines: [Option<u64>; 4]) -> Option<u64> {
    let mut min: Option<u64> = None;
    let mut i = 0;
    while i < deadlines.len() {
        if let Some(d) = deadlines[i] {
            min = fold_min_deadline(min, d);
        }
        i += 1;
    }
    min
}

/// Pure timer-first deadline tie rule enforced by [`Coordinator::step_turn`].
pub fn resolve_deadline_tie(
    now_ms: u64,
    deadline: Option<u64>,
    has_event: bool,
) -> DeadlineTieOutcome {
    if let Some(d) = deadline {
        if now_ms >= d {
            return DeadlineTieOutcome::TimerExpiredFirst;
        }
    }
    if has_event {
        DeadlineTieOutcome::EventRuns
    } else {
        DeadlineTieOutcome::Idle
    }
}

impl<S: Storage> Coordinator<S> {
    /// Advance the coordinator by one deterministic turn at `now_ms`.
    ///
    /// When `event` is `Some(ev)`, expired timers at `now_ms` are evaluated first
    /// (preserving the timer-first deadline tie policy) before applying `ev`.
    /// When `event` is `None`, due timers and ready work are polled.
    ///
    /// External callers must drive [`Coordinator`] through `step_turn` rather than
    /// raw internal reducers:
    ///
    /// ```
    /// use od_host::coordinator::ports::{FakeAuthenticator, MemoryStorage};
    /// use od_host::coordinator::types::{
    ///     ConnectionGeneration, ConnectionHandle, CoordinatorConfig, DeviceId,
    /// };
    /// use od_host::coordinator::{Coordinator, CoordinatorEvent, WakePlan};
    ///
    /// let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    /// let mut auth = FakeAuthenticator::always_succeed(None);
    /// let poll_turn = coord.step_turn(0, None, &mut auth);
    /// assert!(poll_turn.effects.into_vec().is_empty());
    /// assert_eq!(poll_turn.next_wake, WakePlan::Parked);
    ///
    /// let ev_turn = coord.step_turn(
    ///     1,
    ///     Some(CoordinatorEvent::Disconnected {
    ///         device_id: DeviceId(1),
    ///         handle: ConnectionHandle(1),
    ///         generation: ConnectionGeneration(1),
    ///     }),
    ///     &mut auth,
    /// );
    /// assert!(ev_turn.effects.into_vec().is_empty());
    /// ```
    ///
    /// Calling `Coordinator::poll` directly from outside `od-host` fails to compile:
    ///
    /// ```compile_fail
    /// use od_host::coordinator::ports::{FakeAuthenticator, MemoryStorage};
    /// use od_host::coordinator::types::CoordinatorConfig;
    /// use od_host::coordinator::Coordinator;
    ///
    /// let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    /// let mut auth = FakeAuthenticator::always_succeed(None);
    /// let _ = coord.poll(0, &mut auth);
    /// ```
    ///
    /// Calling `Coordinator::handle_event` directly from outside `od-host` also fails to compile:
    ///
    /// ```compile_fail
    /// use od_host::coordinator::ports::{FakeAuthenticator, MemoryStorage};
    /// use od_host::coordinator::types::{
    ///     ConnectionGeneration, ConnectionHandle, CoordinatorConfig, DeviceId,
    /// };
    /// use od_host::coordinator::{Coordinator, CoordinatorEvent};
    ///
    /// let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    /// let mut auth = FakeAuthenticator::always_succeed(None);
    /// let _ = coord.handle_event(
    ///     1,
    ///     CoordinatorEvent::Disconnected {
    ///         device_id: DeviceId(1),
    ///         handle: ConnectionHandle(1),
    ///         generation: ConnectionGeneration(1),
    ///     },
    ///     &mut auth,
    /// );
    /// ```
    pub fn step_turn(
        &mut self,
        now_ms: u64,
        event: Option<CoordinatorEvent>,
        auth: &mut impl Authenticator,
    ) -> TurnOutput {
        let effects = match event {
            Some(ev) => self.handle_event(now_ms, ev, auth),
            None => self.poll(now_ms, auth),
        };
        let observed_now = self.last_now_ms();
        let next_wake = self.wake_plan(observed_now);
        TurnOutput {
            effects: EffectBatch::new(effects),
            next_wake,
        }
    }

    /// Compute the exhaustive [`WakePlan`] at `now_ms` without mutating state.
    pub fn wake_plan(&self, now_ms: u64) -> WakePlan {
        classify_wake_plan(now_ms, self.has_ready_work(), self.next_deadline())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinator::identity::{DiscoveryObservation, DiscoveryPayload};
    use crate::coordinator::ports::{FakeAuthenticator, MemoryStorage};
    use crate::coordinator::types::{
        CallerId, CallerPermissions, CoordinatorConfig, JobSpec, RouteCapabilities, RouteKind,
        RouteSelection,
    };

    #[test]
    fn empty_coordinator_parks() {
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let mut auth = FakeAuthenticator::always_succeed(None);
        let turn = coord.step_turn(100, None, &mut auth);
        assert!(turn.effects.is_empty());
        assert_eq!(turn.next_wake, WakePlan::Parked);
    }

    #[test]
    fn submitted_job_emits_connect_and_waits_for_deadline() {
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let mut auth = FakeAuthenticator::always_succeed(None);
        let Ok(dev) = coord.ingest_discovery_at(
            100,
            DiscoveryObservation {
                route_kind: RouteKind::Lan {
                    host: "127.0.0.1".into(),
                    port: 1234,
                },
                route_caps: RouteCapabilities::default(),
                display_name: Some("Test-LAN".into()),
                hardware_key: None,
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        ) else {
            panic!("ingest_discovery_at should succeed");
        };
        let res = coord.submit_job(
            100,
            CallerId("test".into()),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadIdent,
        );
        assert!(res.is_ok(), "submit ReadIdent failed: {res:?}");

        let turn = coord.step_turn(100, None, &mut auth);
        let effects = turn.effects.into_vec();
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, CoordinatorEffect::Connect { .. })),
            "expected Connect effect, got {effects:?}"
        );
        match turn.next_wake {
            WakePlan::WaitUntil(deadline) => assert!(deadline > 100),
            other => panic!("expected WaitUntil after Connect, got {other:?}"),
        }
    }

    #[test]
    fn classify_wake_plan_covers_ready_wait_and_parked() {
        assert_eq!(classify_wake_plan(50, true, None), WakePlan::Ready);
        assert_eq!(classify_wake_plan(50, true, Some(200)), WakePlan::Ready);
        assert_eq!(classify_wake_plan(50, false, Some(50)), WakePlan::Ready);
        assert_eq!(classify_wake_plan(50, false, Some(49)), WakePlan::Ready);
        assert_eq!(
            classify_wake_plan(50, false, Some(51)),
            WakePlan::WaitUntil(51)
        );
        assert_eq!(classify_wake_plan(50, false, None), WakePlan::Parked);
    }

    #[test]
    fn resolve_deadline_tie_prefers_timer_at_equality() {
        assert_eq!(
            resolve_deadline_tie(100, Some(100), true),
            DeadlineTieOutcome::TimerExpiredFirst
        );
        assert_eq!(
            resolve_deadline_tie(101, Some(100), true),
            DeadlineTieOutcome::TimerExpiredFirst
        );
        assert_eq!(
            resolve_deadline_tie(99, Some(100), true),
            DeadlineTieOutcome::EventRuns
        );
        assert_eq!(
            resolve_deadline_tie(100, None, true),
            DeadlineTieOutcome::EventRuns
        );
        assert_eq!(
            resolve_deadline_tie(100, None, false),
            DeadlineTieOutcome::Idle
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn proof_step_turn_wake_plan_and_timer_precedence() {
        let now_ms: u64 = kani::any();
        let has_ready_work: bool = kani::any();
        let has_event: bool = kani::any();
        let slots: [Option<u64>; 4] = [kani::any(), kani::any(), kani::any(), kani::any()];

        let min_deadline = min_live_deadline(slots);

        // Minimum-deadline soundness: returned deadline is <= every live slot and equals at least one live slot.
        match min_deadline {
            Some(m) => {
                let mut found_exact = false;
                for slot in slots {
                    if let Some(d) = slot {
                        assert!(m <= d);
                        if m == d {
                            found_exact = true;
                        }
                    }
                }
                assert!(found_exact);
            }
            None => {
                for slot in slots {
                    assert!(slot.is_none());
                }
            }
        }

        // WakePlan soundness and exhaustiveness.
        let wake = classify_wake_plan(now_ms, has_ready_work, min_deadline);
        match wake {
            WakePlan::Ready => {
                let due_timer = matches!(min_deadline, Some(d) if d <= now_ms);
                assert!(has_ready_work || due_timer);
            }
            WakePlan::WaitUntil(w) => {
                assert!(!has_ready_work);
                assert!(min_deadline == Some(w));
                assert!(w > now_ms);
            }
            WakePlan::Parked => {
                assert!(!has_ready_work);
                assert!(min_deadline.is_none());
            }
        }

        // Empty state parks when no ready work and no live deadlines exist.
        if !has_ready_work && min_deadline.is_none() {
            assert!(wake == WakePlan::Parked);
        }

        // Ready work stays runnable regardless of future deadlines.
        if has_ready_work {
            assert!(wake == WakePlan::Ready);
        }

        // Timer-first precedence at now >= deadline: expired op cannot also take EventRuns.
        let tie = resolve_deadline_tie(now_ms, min_deadline, has_event);
        if let Some(d) = min_deadline {
            if now_ms >= d {
                assert!(tie == DeadlineTieOutcome::TimerExpiredFirst);
                assert!(tie != DeadlineTieOutcome::EventRuns);
            } else if has_event {
                assert!(tie == DeadlineTieOutcome::EventRuns);
            } else {
                assert!(tie == DeadlineTieOutcome::Idle);
            }
        } else if has_event {
            assert!(tie == DeadlineTieOutcome::EventRuns);
        } else {
            assert!(tie == DeadlineTieOutcome::Idle);
        }

        // Reachability covers required by OD-166: no timer, due timer, future timer, event-only.
        kani::cover!(min_deadline.is_none() && !has_event && !has_ready_work);
        kani::cover!(matches!(min_deadline, Some(d) if d == now_ms) && has_event);
        kani::cover!(matches!(min_deadline, Some(d) if d > now_ms) && !has_ready_work);
        kani::cover!(min_deadline.is_none() && has_event);
    }
}
