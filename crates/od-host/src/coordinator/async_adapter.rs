//! Thin local (`!Send`, WASM-compatible) and native (`Send + Sync`) async
//! adapters over [`Coordinator`].
//!
//! Both adapters delegate all state, housekeeping drains, cancellation queuing,
//! and waker collection to [`AdapterCore`]:
//! - Dropping a `JobHandle` future cancels the job and queues all cleanup effects
//!   (`RetireReceivePath`, `Disconnect`, `CancelConnect`, `JobTerminal`) for the
//!   driver so cleanup proceeds even if the caller never polls again.
//! - Dropping a `ProgressStream` only unsubscribes and never cancels the job.
//! - Wakers are always invoked *after* releasing the `RefCell` borrow or `Mutex`
//!   lock so reentrant wakers cannot panic or deadlock.

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use od_proto::identity::IdentityError;

use super::identity::DiscoveryObservation;
use super::ports::{Authenticator, Clock, SharedFakeClock, Storage};
use super::types::{
    AccessError, CallerId, CallerPermissions, CancelError, CompoundStep, CoordinatorConfig,
    CoordinatorSnapshot, DeviceId, JobId, JobProgress, JobSpec, RejectReason, ResultLookup,
    ResumeStepError, RouteSelection, StepResult, SubscribeError, SubscriptionId, TerminalOutcome,
};
use super::{Coordinator, CoordinatorEffect, CoordinatorEvent};

/// Ordered drain, followed on failure by retirement, disconnect and a terminal result.
pub const MAX_TEARDOWN_EFFECTS_PER_JOB: usize = 4;

/// On backpressure, drain the driver and retry this observation before routing more work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiscoveryError {
    Identity(IdentityError),
    DriverBackpressure,
}

#[derive(Default)]
struct JobSlot {
    outcome: Option<TerminalOutcome>,
    waker: Option<Waker>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HandleState {
    Active,
    Completed,
    PreCancelled,
}

#[derive(Default)]
struct WakeList {
    driver: Option<Waker>,
    jobs: Vec<Waker>,
}

impl WakeList {
    fn wake_all(self) {
        if let Some(w) = self.driver {
            w.wake();
        }
        for w in self.jobs {
            w.wake();
        }
    }
}

struct AdapterCore<S: Storage, A: Authenticator, C: Clock = SharedFakeClock> {
    coordinator: Coordinator<S>,
    auth: A,
    clock: C,
    slots: HashMap<JobId, JobSlot>,
    pending_effects: Vec<CoordinatorEffect>,
    driver_waker: Option<Waker>,
}

impl<S: Storage, A: Authenticator, C: Clock> AdapterCore<S, A, C> {
    fn new(config: CoordinatorConfig, storage: S, auth: A, clock: C) -> Self {
        Self {
            coordinator: Coordinator::new(config, storage),
            auth,
            clock,
            slots: HashMap::new(),
            pending_effects: Vec::new(),
            driver_waker: None,
        }
    }

    fn register_driver_waker(&mut self, waker: Waker) {
        self.driver_waker = Some(waker);
    }

    fn enqueue_effects(&mut self, effects: Vec<CoordinatorEffect>) -> WakeList {
        if effects.is_empty() {
            return WakeList::default();
        }
        let jobs = collect_terminal_wakers(&mut self.slots, &effects);
        self.pending_effects.extend(effects);
        WakeList {
            driver: self.driver_waker.clone(),
            jobs,
        }
    }

    fn drive_coordinator(
        &mut self,
        produce: impl FnOnce(&mut Coordinator<S>, &mut A) -> Vec<CoordinatorEffect>,
    ) -> (Vec<CoordinatorEffect>, WakeList) {
        let mut effects = core::mem::take(&mut self.pending_effects);
        let fresh = produce(&mut self.coordinator, &mut self.auth);
        let jobs = collect_terminal_wakers(&mut self.slots, &fresh);
        if effects.is_empty() {
            effects = fresh;
        } else {
            effects.extend(fresh);
        }
        (effects, WakeList { driver: None, jobs })
    }

    fn with_coordinator<R>(&mut self, f: impl FnOnce(&mut Coordinator<S>) -> R) -> (R, WakeList) {
        let res = f(&mut self.coordinator);
        let hk = self.coordinator.drain_housekeeping_effects();
        let mut wakes = self.enqueue_effects(hk);
        if wakes.driver.is_none() && self.coordinator.has_ready_work() {
            wakes.driver = self.driver_waker.clone();
        }
        (res, wakes)
    }

    fn check_driver_backpressure(&self) -> Result<(), RejectReason> {
        if self.pending_effects.len() >= self.coordinator.config().max_pending_driver_effects {
            return Err(RejectReason::DriverBackpressure);
        }
        Ok(())
    }

    fn validate_pre_cancelled(
        &self,
        permissions: CallerPermissions,
        device_id: DeviceId,
        route: RouteSelection,
        spec: &JobSpec,
    ) -> Result<(), RejectReason> {
        self.check_driver_backpressure()?;
        self.coordinator
            .validate_submit_request(permissions, device_id, route, spec)?;
        Ok(())
    }

    fn submit_job(
        &mut self,
        now_ms: u64,
        caller: CallerId,
        permissions: CallerPermissions,
        device_id: DeviceId,
        route: RouteSelection,
        spec: JobSpec,
    ) -> Result<(JobId, WakeList), RejectReason> {
        self.check_driver_backpressure()?;
        let job_id =
            self.coordinator
                .submit_job(now_ms, caller, permissions, device_id, route, spec)?;
        self.slots.insert(job_id, JobSlot::default());
        Ok((
            job_id,
            WakeList {
                driver: self.driver_waker.clone(),
                jobs: Vec::new(),
            },
        ))
    }

    fn subscribe_progress(
        &mut self,
        caller: &CallerId,
        job_id: JobId,
    ) -> Result<SubscriptionId, SubscribeError> {
        self.coordinator.subscribe_progress(caller, job_id)
    }

    fn drain_progress(&mut self, sub_id: SubscriptionId) -> Option<JobProgress> {
        self.coordinator.drain_progress(sub_id)
    }

    fn unsubscribe_progress(&mut self, sub_id: SubscriptionId) {
        self.coordinator.unsubscribe_progress(sub_id);
    }

    fn drain_pending_effects(&mut self) -> Vec<CoordinatorEffect> {
        core::mem::take(&mut self.pending_effects)
    }

    fn poll_driver(&mut self, now_ms: u64) -> (Vec<CoordinatorEffect>, WakeList) {
        self.drive_coordinator(|coord, auth| coord.step_turn(now_ms, None, auth).effects.into_vec())
    }

    fn handle_event(
        &mut self,
        now_ms: u64,
        event: CoordinatorEvent,
    ) -> (Vec<CoordinatorEffect>, WakeList) {
        self.drive_coordinator(|coord, auth| {
            coord
                .step_turn(now_ms, Some(event), auth)
                .effects
                .into_vec()
        })
    }

    fn cancel_job(
        &mut self,
        now_ms: u64,
        caller: &CallerId,
        job_id: JobId,
    ) -> Result<WakeList, CancelError> {
        if self
            .slots
            .get(&job_id)
            .is_some_and(|slot| slot.outcome.is_some())
        {
            return Err(CancelError::AlreadyTerminal);
        }
        let effects = self.coordinator.cancel_job(now_ms, caller, job_id)?;
        Ok(self.enqueue_effects(effects))
    }

    fn poll_job(&mut self, job_id: JobId, waker: &Waker) -> Option<TerminalOutcome> {
        if let Some(slot) = self.slots.get_mut(&job_id) {
            if let Some(outcome) = slot.outcome.take() {
                self.slots.remove(&job_id);
                return Some(outcome);
            }
            slot.waker = Some(waker.clone());
        }
        None
    }

    fn drop_active_job(&mut self, caller: &CallerId, job_id: JobId) -> WakeList {
        // Remove the dropped handle's own slot first so cancelling it cannot spuriously wake it.
        self.slots.remove(&job_id);
        let now_ms = self.clock.now_ms().max(self.coordinator.last_now_ms());
        match self.coordinator.cancel_job(now_ms, caller, job_id) {
            Ok(effects) => self.enqueue_effects(effects),
            Err(_) => WakeList::default(),
        }
    }
}

fn collect_terminal_wakers(
    slots: &mut HashMap<JobId, JobSlot>,
    effects: &[CoordinatorEffect],
) -> Vec<Waker> {
    let mut wakers = Vec::new();
    for eff in effects {
        if let CoordinatorEffect::JobTerminal { job_id, outcome } = eff {
            if let Some(slot) = slots.get_mut(job_id) {
                slot.outcome = Some(outcome.clone());
                if let Some(w) = slot.waker.take() {
                    wakers.push(w);
                }
            }
        }
    }
    wakers
}

macro_rules! define_async_adapter {
    (
        driver_doc: $driver_doc:literal,
        handle_doc: $handle_doc:literal,
        progress_doc: $progress_doc:literal,
        driver: $driver:ident,
        handle: $handle:ident,
        progress: $progress:ident,
        shared: $shared:ident,
        cell: $cell:ident,
        bounds: [$($extra:tt)*],
        lock_fn: |$self_ident:ident| $lock_expr:expr
    ) => {
        #[doc = $driver_doc]
        pub struct $driver<
            S: Storage $($extra)*,
            A: Authenticator $($extra)*,
            C: Clock $($extra)* = SharedFakeClock,
        > {
            inner: $shared<$cell<AdapterCore<S, A, C>>>,
        }

        impl<S: Storage $($extra)*, A: Authenticator $($extra)*, C: Clock $($extra)*> Clone
            for $driver<S, A, C>
        {
            fn clone(&self) -> Self {
                Self {
                    inner: $shared::clone(&self.inner),
                }
            }
        }

        impl<S: Storage $($extra)*, A: Authenticator $($extra)*> $driver<S, A, SharedFakeClock> {
            pub fn new(config: CoordinatorConfig, storage: S, auth: A) -> Self {
                Self::new_with_clock(config, storage, auth, SharedFakeClock::default())
            }
        }

        impl<S: Storage $($extra)*, A: Authenticator $($extra)*, C: Clock $($extra)*>
            $driver<S, A, C>
        {
            pub fn new_with_clock(
                config: CoordinatorConfig,
                storage: S,
                auth: A,
                clock: C,
            ) -> Self {
                Self {
                    inner: $shared::new($cell::new(AdapterCore::new(
                        config, storage, auth, clock,
                    ))),
                }
            }

            pub fn clock(&self) -> C
            where
                C: Clone,
            {
                self.with_core(|c| c.clock.clone())
            }

            fn with_core<R>(&self, f: impl FnOnce(&mut AdapterCore<S, A, C>) -> R) -> R {
                let $self_ident = self;
                let mut guard = $lock_expr;
                f(&mut guard)
            }

            pub fn register_driver_waker(&self, waker: Waker) {
                self.with_core(|c| c.register_driver_waker(waker));
            }

            /// Trusted setup and diagnostics only. Direct mutations bypass adapter admission
            /// and job delivery. Use the driver methods for transport and caller events.
            pub fn with_coordinator<R>(&self, f: impl FnOnce(&mut Coordinator<S>) -> R) -> R {
                let (res, wakes) = self.with_core(|c| c.with_coordinator(f));
                wakes.wake_all();
                res
            }

            pub fn ingest_discovery(
                &self,
                obs: DiscoveryObservation<'_>,
            ) -> Result<DeviceId, DiscoveryError> {
                self.accept_discovery(None, obs)
            }

            pub fn ingest_discovery_at(
                &self,
                now_ms: u64,
                obs: DiscoveryObservation<'_>,
            ) -> Result<DeviceId, DiscoveryError> {
                self.accept_discovery(Some(now_ms), obs)
            }

            fn accept_discovery(
                &self,
                now_ms: Option<u64>,
                obs: DiscoveryObservation<'_>,
            ) -> Result<DeviceId, DiscoveryError> {
                // Reassigning an idle endpoint can enqueue teardown even with no live jobs.
                let (result, wakes) = self.with_core(|core| {
                    if core.check_driver_backpressure().is_err() {
                        return (Err(DiscoveryError::DriverBackpressure), WakeList::default());
                    }
                    core.with_coordinator(|coord| {
                        coord.ingest_discovery_at(now_ms.unwrap_or(coord.last_now_ms()), obs)
                            .map_err(DiscoveryError::Identity)
                    })
                });
                wakes.wake_all();
                result
            }

            pub fn clear_provisional_conflicts(&self, device_id: DeviceId) {
                self.with_coordinator(|c| c.clear_provisional_conflicts(device_id));
            }

            pub fn pending_effect_count(&self) -> usize {
                self.with_core(|c| c.pending_effects.len())
            }

            pub fn resume_compound_step(
                &self,
                now_ms: u64,
                caller: &CallerId,
                job_id: JobId,
                next_step: Option<CompoundStep>,
            ) -> Result<(), ResumeStepError> {
                self.with_coordinator(|c| c.resume_compound_step(now_ms, caller, job_id, next_step))
            }

            pub fn lookup_result(
                &self,
                now_ms: u64,
                caller: &CallerId,
                job_id: JobId,
            ) -> ResultLookup {
                self.with_coordinator(|c| c.lookup_result(now_ms, caller, job_id))
            }

            pub fn active_step_results(
                &self,
                caller: &CallerId,
                job_id: JobId,
            ) -> Result<Vec<StepResult>, AccessError> {
                self.with_core(|c| {
                    c.coordinator
                        .active_step_results(caller, job_id)
                        .map(<[StepResult]>::to_vec)
                })
            }

            pub fn snapshot(&self) -> CoordinatorSnapshot {
                self.with_core(|c| c.coordinator.snapshot())
            }

            pub fn next_deadline(&self) -> Option<u64> {
                self.with_core(|c| c.coordinator.next_deadline())
            }

            pub fn submit(
                &self,
                now_ms: u64,
                caller: CallerId,
                permissions: CallerPermissions,
                device_id: DeviceId,
                route: RouteSelection,
                spec: JobSpec,
            ) -> Result<$handle<S, A, C>, RejectReason> {
                self.submit_with_cancel_flag(
                    now_ms,
                    caller,
                    permissions,
                    device_id,
                    route,
                    spec,
                    false,
                )
            }

            #[allow(clippy::too_many_arguments)]
            pub fn submit_with_cancel_flag(
                &self,
                now_ms: u64,
                caller: CallerId,
                permissions: CallerPermissions,
                device_id: DeviceId,
                route: RouteSelection,
                spec: JobSpec,
                cancelled_before_submit: bool,
            ) -> Result<$handle<S, A, C>, RejectReason> {
                if cancelled_before_submit {
                    self.with_core(|c| {
                        c.validate_pre_cancelled(permissions, device_id, route, &spec)
                    })?;
                    return Ok($handle {
                        driver: self.clone(),
                        job_id: JobId(0),
                        caller,
                        state: HandleState::PreCancelled,
                    });
                }
                let (job_id, wakes) = self.with_core(|c| {
                    c.submit_job(now_ms, caller.clone(), permissions, device_id, route, spec)
                })?;
                wakes.wake_all();
                Ok($handle {
                    driver: self.clone(),
                    job_id,
                    caller,
                    state: HandleState::Active,
                })
            }

            pub fn subscribe_progress(
                &self,
                caller: &CallerId,
                job_id: JobId,
            ) -> Result<$progress<S, A, C>, SubscribeError> {
                let sub_id = self.with_core(|c| c.subscribe_progress(caller, job_id))?;
                Ok($progress {
                    driver: self.clone(),
                    sub_id,
                })
            }

            pub fn drain_pending_effects(&self) -> Vec<CoordinatorEffect> {
                self.with_core(AdapterCore::drain_pending_effects)
            }

            pub fn poll_driver(&self, now_ms: u64) -> Vec<CoordinatorEffect> {
                let (effects, wakes) = self.with_core(|c| c.poll_driver(now_ms));
                wakes.wake_all();
                effects
            }

            pub fn handle_event(
                &self,
                now_ms: u64,
                event: CoordinatorEvent,
            ) -> Vec<CoordinatorEffect> {
                let (effects, wakes) = self.with_core(|c| c.handle_event(now_ms, event));
                wakes.wake_all();
                effects
            }
        }

        #[doc = $handle_doc]
        pub struct $handle<
            S: Storage $($extra)*,
            A: Authenticator $($extra)*,
            C: Clock $($extra)* = SharedFakeClock,
        > {
            driver: $driver<S, A, C>,
            job_id: JobId,
            caller: CallerId,
            state: HandleState,
        }

        impl<S: Storage $($extra)*, A: Authenticator $($extra)*, C: Clock $($extra)*>
            $handle<S, A, C>
        {
            pub fn job_id(&self) -> JobId {
                self.job_id
            }

            pub fn cancel(&self, now_ms: u64) -> Result<(), CancelError> {
                if self.state != HandleState::Active {
                    return Err(CancelError::AlreadyTerminal);
                }
                let wakes = self
                    .driver
                    .with_core(|c| c.cancel_job(now_ms, &self.caller, self.job_id))?;
                wakes.wake_all();
                Ok(())
            }
        }

        impl<S: Storage $($extra)*, A: Authenticator $($extra)*, C: Clock $($extra)*> Future
            for $handle<S, A, C>
        {
            type Output = TerminalOutcome;

            fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
                assert!(
                    self.state != HandleState::Completed,
                    "job future polled after completion"
                );
                if self.state == HandleState::PreCancelled {
                    self.state = HandleState::Completed;
                    return Poll::Ready(TerminalOutcome::CancelledBeforeSubmission);
                }
                let ready = self
                    .driver
                    .with_core(|c| c.poll_job(self.job_id, cx.waker()));
                if let Some(outcome) = ready {
                    self.state = HandleState::Completed;
                    Poll::Ready(outcome)
                } else {
                    Poll::Pending
                }
            }
        }

        impl<S: Storage $($extra)*, A: Authenticator $($extra)*, C: Clock $($extra)*> Drop
            for $handle<S, A, C>
        {
            fn drop(&mut self) {
                if self.state != HandleState::Active {
                    return;
                }
                let wakes = self
                    .driver
                    .with_core(|c| c.drop_active_job(&self.caller, self.job_id));
                wakes.wake_all();
            }
        }

        #[doc = $progress_doc]
        pub struct $progress<
            S: Storage $($extra)*,
            A: Authenticator $($extra)*,
            C: Clock $($extra)* = SharedFakeClock,
        > {
            driver: $driver<S, A, C>,
            sub_id: SubscriptionId,
        }

        impl<S: Storage $($extra)*, A: Authenticator $($extra)*, C: Clock $($extra)*>
            $progress<S, A, C>
        {
            pub fn drain(&self) -> Option<JobProgress> {
                self.driver.with_core(|c| c.drain_progress(self.sub_id))
            }
        }

        impl<S: Storage $($extra)*, A: Authenticator $($extra)*, C: Clock $($extra)*> Drop
            for $progress<S, A, C>
        {
            fn drop(&mut self) {
                self.driver
                    .with_core(|c| c.unsubscribe_progress(self.sub_id));
            }
        }
    };
}

define_async_adapter!(
    driver_doc: "Single-threaded, `!Send` async coordinator driver for WASM and local runtimes.",
    handle_doc: "`!Send` job future; dropping it before completion cancels the job.",
    progress_doc: "Dropping a progress stream only unsubscribes and never cancels the job.",
    driver: LocalCoordinatorDriver,
    handle: LocalJobHandle,
    progress: LocalProgressStream,
    shared: Rc,
    cell: RefCell,
    bounds: [],
    lock_fn: |this| this.inner.borrow_mut()
);

define_async_adapter!(
    driver_doc: "Multi-threaded, `Send + Sync` async coordinator driver for native runtimes.",
    handle_doc: "`Send` job future; dropping it before completion cancels the job.",
    progress_doc: "`Send` progress stream; dropping it only unsubscribes and never cancels the job.",
    driver: NativeCoordinatorDriver,
    handle: NativeJobHandle,
    progress: NativeProgressStream,
    shared: Arc,
    cell: Mutex,
    bounds: [+ Send],
    lock_fn: |this| this
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
);
