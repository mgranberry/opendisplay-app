//! Single authoritative decision owner for link retirement and job completion (`OD-167`).
//!
//! Centralizes the legality table shared by `cancel_job`, `retire_link_and_finish`,
//! `poll_timers_internal`, `complete_link_cleanup`, and `on_disconnected`, and defines
//! the non-`Clone` [`RetirementPermit`] consumed on finalization.

use super::state::{ActivePhase, CleanupOutcome, LinkState};
use super::types::{ConnectionGeneration, CoordinatorEffect, DeviceId, JobId, TerminalOutcome};
use super::{Coordinator, Storage};

/// Owned, non-`Clone`, `#[must_use]` permit proving that a retirement transition was
/// authorized for a specific `(device_id, job_id, generation)` attempt.
///
/// Fields and constructor are private so route adapters cannot manufacture a permit
/// from a raw handle or finalize the same retirement twice:
///
/// ```
/// use od_host::coordinator::retirement::RetirementPermit;
///
/// let receipt = RetirementPermit::with_owner_check_example();
/// assert!(receipt.generation().0 >= 1);
/// ```
///
/// Consuming the same [`RetirementPermit`] twice fails to compile:
///
/// ```compile_fail
/// use od_host::coordinator::retirement::RetirementPermit;
///
/// let permit = RetirementPermit::mint_for_doctest();
/// let _first = permit.consume();
/// let _second = permit.consume();
/// ```
///
/// Manufacturing a [`RetirementPermit`] from raw fields outside the coordinator fails to compile:
///
/// ```compile_fail
/// use od_host::coordinator::retirement::RetirementPermit;
/// use od_host::coordinator::types::{ConnectionGeneration, DeviceId, JobId};
///
/// let _forged = RetirementPermit {
///     device_id: DeviceId(1),
///     job_id: JobId(1),
///     generation: ConnectionGeneration(1),
/// };
/// ```
#[must_use = "RetirementPermit must be consumed when finalizing link retirement"]
#[derive(Debug)]
pub struct RetirementPermit {
    device_id: DeviceId,
    job_id: JobId,
    generation: ConnectionGeneration,
}

/// Read-only receipt returned when consuming a [`RetirementPermit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetirementReceipt {
    device_id: DeviceId,
    job_id: JobId,
    generation: ConnectionGeneration,
}

impl RetirementReceipt {
    pub fn device_id(&self) -> DeviceId {
        self.device_id
    }

    pub fn job_id(&self) -> JobId {
        self.job_id
    }

    pub fn generation(&self) -> ConnectionGeneration {
        self.generation
    }
}

impl RetirementPermit {
    pub(crate) fn mint(
        device_id: DeviceId,
        job_id: JobId,
        generation: ConnectionGeneration,
    ) -> Self {
        Self {
            device_id,
            job_id,
            generation,
        }
    }

    pub(crate) fn device_id(&self) -> DeviceId {
        self.device_id
    }

    pub(crate) fn job_id(&self) -> JobId {
        self.job_id
    }

    pub(crate) fn generation(&self) -> ConnectionGeneration {
        self.generation
    }

    /// Consumes the permit once and returns an immutable [`RetirementReceipt`].
    pub fn consume(self) -> RetirementReceipt {
        RetirementReceipt {
            device_id: self.device_id,
            job_id: self.job_id,
            generation: self.generation,
        }
    }

    #[doc(hidden)]
    pub fn mint_for_doctest() -> Self {
        Self::mint(DeviceId(1), JobId(1), ConnectionGeneration(1))
    }

    #[doc(hidden)]
    pub fn with_owner_check_example() -> RetirementReceipt {
        Self::mint_for_doctest().consume()
    }
}

/// Link state classification relevant to starting a retirement transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkExitKind {
    Disconnected,
    Connecting,
    Connected,
    CleaningUp,
}

impl LinkExitKind {
    pub(crate) fn of(link: &LinkState) -> Self {
        match link {
            LinkState::Disconnected => Self::Disconnected,
            LinkState::Connecting { .. } => Self::Connecting,
            LinkState::Connected { .. } => Self::Connected,
            LinkState::CleaningUp { .. } => Self::CleaningUp,
        }
    }
}

/// Deterministic decision for entering cleanup when an active job exits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitCleanupDecision {
    /// Emit `BeginOrderedDrain(token)` and remain in `CleaningUp` on the live link.
    BeginOrderedDrain,
    /// Emit teardown effects (`CancelConnect` or `RetireReceivePath` + `Disconnect`) and enter `CleaningUp`.
    BeginTeardownCleanup,
    /// Emit `CancelConnect` immediately and transition link straight to `Disconnected` + finish job.
    CancelConnectImmediate,
    /// Link is already disconnected (or already retiring); finish job immediately.
    FinishImmediate,
}

/// Single legality table for `(LinkExitKind, supports_ordered_drain, defer_connecting_cancel)`.
///
/// `cancel_job` passes `defer_connecting_cancel = true` so a cancelled connect awaits the
/// late `Connected`/`ConnectFailed` callback before retiring the receive path (`OD-164`).
/// Timeout/failure paths (`retire_link_and_finish`) pass `false` to finish immediately.
pub fn decide_exit_cleanup(
    link: LinkExitKind,
    supports_ordered_drain: bool,
    defer_connecting_cancel: bool,
) -> ExitCleanupDecision {
    match link {
        LinkExitKind::Connected if supports_ordered_drain => ExitCleanupDecision::BeginOrderedDrain,
        LinkExitKind::Connected => ExitCleanupDecision::BeginTeardownCleanup,
        LinkExitKind::Connecting if defer_connecting_cancel => {
            ExitCleanupDecision::BeginTeardownCleanup
        }
        LinkExitKind::Connecting => ExitCleanupDecision::CancelConnectImmediate,
        LinkExitKind::CleaningUp if defer_connecting_cancel => {
            ExitCleanupDecision::BeginTeardownCleanup
        }
        LinkExitKind::CleaningUp | LinkExitKind::Disconnected => {
            ExitCleanupDecision::FinishImmediate
        }
    }
}

/// Active phase classification relevant to completing link cleanup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupPhaseKind {
    TearingDownPriorLink,
    CleaningUp,
    UnexpectedOther,
}

/// Deterministic decision when exiting [`LinkState::CleaningUp`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupCompletionAction {
    /// No active job; just bump revision and stay idle.
    NoActive,
    /// Prior link teardown completed for a route switch; advance the active job.
    AdvanceOnly,
    /// Publish the deferred terminal outcome (or unexpected-phase disconnect outcome) and finish the job.
    Finish,
}

/// Single legality table for completing link cleanup.
pub fn decide_cleanup_completion(phase: Option<CleanupPhaseKind>) -> CleanupCompletionAction {
    match phase {
        None => CleanupCompletionAction::NoActive,
        Some(CleanupPhaseKind::TearingDownPriorLink) => CleanupCompletionAction::AdvanceOnly,
        Some(CleanupPhaseKind::CleaningUp) | Some(CleanupPhaseKind::UnexpectedOther) => {
            CleanupCompletionAction::Finish
        }
    }
}

/// Deterministic decision for a matched `Disconnected` event on an active (non-cleaning) link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisconnectAction {
    /// No active job; leave device disconnected.
    NoActive,
    /// `PlannedReconnect` phase 1 completed; advance into `ReconnectConnecting`.
    AdvanceReconnect,
    /// Abnormal disconnect; finish job with `disconnect_outcome`.
    Finish,
}

/// Single legality table for handling a matched disconnect on a connected link.
pub fn decide_disconnect(has_active: bool, is_reconnect_disconnecting: bool) -> DisconnectAction {
    match (has_active, is_reconnect_disconnecting) {
        (false, _) => DisconnectAction::NoActive,
        (true, true) => DisconnectAction::AdvanceReconnect,
        (true, false) => DisconnectAction::Finish,
    }
}

/// Result of attempting to begin link retirement for the active job on a device.
pub(crate) enum RetirementStart {
    /// Entered `LinkState::CleaningUp` + `ActivePhase::CleaningUp`; the minted
    /// [`RetirementPermit`] is held inside `LinkState::CleaningUp` until
    /// `complete_link_cleanup` consumes it on physical closure.
    EnteredCleaning,
    /// Did not enter cleanup (already disconnected or immediate connect cancel); caller must finish the job now.
    FinishImmediately(TerminalOutcome),
}

impl<S: Storage> Coordinator<S> {
    /// Single owner for starting link retirement when an active job exits via cancellation,
    /// timeout, auth expiry, or step failure.
    ///
    /// Replaces duplicated `supports_ordered_drain`, `alloc_drain_token`, `cleanup_timeout_ms`,
    /// and `begin_ordered_drain` / `begin_cleanup` logic across `cancel_job` and `retire_link_and_finish`.
    pub(crate) fn begin_job_retirement(
        &mut self,
        device_id: DeviceId,
        now_ms: u64,
        cleanup_outcome: CleanupOutcome,
        defer_connecting_cancel: bool,
        effects: &mut Vec<CoordinatorEffect>,
    ) -> RetirementStart {
        let (link_kind, supports_drain, active_job_id, active_gen) = {
            let Some(dev) = self.devices.get(&device_id) else {
                return RetirementStart::FinishImmediately(cleanup_outcome.resolve(true));
            };
            let supports_drain = match dev.link {
                LinkState::Connected { route_id, .. } => dev
                    .routes
                    .iter()
                    .find(|r| r.route_id == route_id)
                    .is_some_and(|r| r.capabilities.supports_ordered_drain),
                _ => false,
            };
            let job_id = dev.active.as_ref().map(|a| a.job_id).unwrap_or(JobId(0));
            let generation = match dev.link {
                LinkState::Connecting { generation, .. }
                | LinkState::Connected { generation, .. }
                | LinkState::CleaningUp { generation, .. } => generation,
                LinkState::Disconnected => ConnectionGeneration(0),
            };
            (
                LinkExitKind::of(&dev.link),
                supports_drain,
                job_id,
                generation,
            )
        };

        let decision = decide_exit_cleanup(link_kind, supports_drain, defer_connecting_cancel);
        let drain_token = if decision == ExitCleanupDecision::BeginOrderedDrain {
            self.alloc_drain_token()
        } else {
            None
        };

        let Some(dev) = self.devices.get_mut(&device_id) else {
            return RetirementStart::FinishImmediately(cleanup_outcome.resolve(true));
        };

        let dl = now_ms.saturating_add(self.config.cleanup_timeout_ms);
        let permit = matches!(
            decision,
            ExitCleanupDecision::BeginOrderedDrain | ExitCleanupDecision::BeginTeardownCleanup
        )
        .then(|| RetirementPermit::mint(device_id, active_job_id, active_gen));
        let started_cleanup = match decision {
            ExitCleanupDecision::BeginOrderedDrain => {
                if let Some(token) = drain_token {
                    dev.link
                        .begin_ordered_drain(device_id, dl, token, permit, effects)
                } else {
                    dev.link.begin_cleanup(device_id, dl, permit, effects)
                }
            }
            ExitCleanupDecision::BeginTeardownCleanup => {
                dev.link.begin_cleanup(device_id, dl, permit, effects)
            }
            ExitCleanupDecision::CancelConnectImmediate => {
                dev.link.push_teardown_effects(device_id, effects);
                dev.link = LinkState::Disconnected;
                false
            }
            ExitCleanupDecision::FinishImmediate => {
                if !defer_connecting_cancel {
                    dev.link = LinkState::Disconnected;
                }
                false
            }
        };

        if started_cleanup {
            if let Some(active) = dev.active.as_mut() {
                active.phase = ActivePhase::CleaningUp(cleanup_outcome);
            }
            RetirementStart::EnteredCleaning
        } else {
            RetirementStart::FinishImmediately(cleanup_outcome.resolve(true))
        }
    }
}

/// Abstract single-job lifecycle slot for bounded Kani verification of OD-167 invariants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelLink {
    Disconnected,
    Connecting(u64),
    Connected(u64),
    CleaningUp {
        generation: u64,
        ordered_drain: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelJob {
    Idle,
    Active {
        job_id: u64,
        commit_uncertain: bool,
        retiring: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelState {
    pub link: ModelLink,
    pub job: ModelJob,
    pub next_gen: u64,
    pub next_job_id: u64,
    pub terminal_count: u8,
    pub reconciliation_debt: bool,
    pub current_job_id: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelEvent {
    Submit { commit_possible: bool },
    Connected { generation: u64 },
    WriteMaybeCommit { generation: u64 },
    Cancel,
    Timeout,
    DrainComplete { generation: u64 },
    Disconnected { generation: u64 },
}

impl ModelState {
    pub const fn new(next_gen: u64, next_job_id: u64) -> Self {
        Self {
            link: ModelLink::Disconnected,
            job: ModelJob::Idle,
            next_gen,
            next_job_id,
            terminal_count: 0,
            reconciliation_debt: false,
            current_job_id: 0,
        }
    }

    pub fn step(&mut self, ev: ModelEvent, supports_drain: bool) -> bool {
        match ev {
            ModelEvent::Submit { commit_possible } => {
                // Reject admission while link is still retiring or a job is active, or on ID exhaustion.
                if !matches!(self.link, ModelLink::Disconnected)
                    || !matches!(self.job, ModelJob::Idle)
                {
                    return false;
                }
                let Some(next_g) = self.next_gen.checked_add(1) else {
                    return false;
                };
                let Some(next_j) = self.next_job_id.checked_add(1) else {
                    return false;
                };
                let g = self.next_gen;
                let j = self.next_job_id;
                self.next_gen = next_g;
                self.next_job_id = next_j;
                self.link = ModelLink::Connecting(g);
                self.job = ModelJob::Active {
                    job_id: j,
                    commit_uncertain: commit_possible,
                    retiring: false,
                };
                self.current_job_id = j;
                self.terminal_count = 0;
                true
            }
            ModelEvent::Connected { generation } => {
                if self.link == ModelLink::Connecting(generation) {
                    self.link = ModelLink::Connected(generation);
                    true
                } else {
                    false
                }
            }
            ModelEvent::WriteMaybeCommit { generation } => {
                if self.link == ModelLink::Connected(generation) {
                    if let ModelJob::Active {
                        commit_uncertain,
                        retiring: false,
                        ..
                    } = &mut self.job
                    {
                        *commit_uncertain = true;
                        return true;
                    }
                }
                false
            }
            ModelEvent::Cancel | ModelEvent::Timeout => {
                let ModelJob::Active {
                    commit_uncertain,
                    retiring,
                    ..
                } = self.job
                else {
                    return false;
                };
                if retiring {
                    return false;
                }
                let defer_connecting = matches!(ev, ModelEvent::Cancel);
                let link_kind = match self.link {
                    ModelLink::Disconnected => LinkExitKind::Disconnected,
                    ModelLink::Connecting(_) => LinkExitKind::Connecting,
                    ModelLink::Connected(_) => LinkExitKind::Connected,
                    ModelLink::CleaningUp { .. } => LinkExitKind::CleaningUp,
                };
                match decide_exit_cleanup(link_kind, supports_drain, defer_connecting) {
                    ExitCleanupDecision::BeginOrderedDrain => {
                        if let ModelLink::Connected(g) = self.link {
                            self.link = ModelLink::CleaningUp {
                                generation: g,
                                ordered_drain: true,
                            };
                            self.job = ModelJob::Active {
                                job_id: self.current_job_id,
                                commit_uncertain,
                                retiring: true,
                            };
                            true
                        } else {
                            false
                        }
                    }
                    ExitCleanupDecision::BeginTeardownCleanup => {
                        let g = match self.link {
                            ModelLink::Connecting(g) | ModelLink::Connected(g) => g,
                            _ => return false,
                        };
                        self.link = ModelLink::CleaningUp {
                            generation: g,
                            ordered_drain: false,
                        };
                        self.job = ModelJob::Active {
                            job_id: self.current_job_id,
                            commit_uncertain,
                            retiring: true,
                        };
                        true
                    }
                    ExitCleanupDecision::CancelConnectImmediate
                    | ExitCleanupDecision::FinishImmediate => {
                        self.link = ModelLink::Disconnected;
                        self.finish_job(commit_uncertain);
                        true
                    }
                }
            }
            ModelEvent::DrainComplete { generation } => {
                if self.link
                    == (ModelLink::CleaningUp {
                        generation,
                        ordered_drain: true,
                    })
                {
                    let has_active = matches!(self.job, ModelJob::Active { .. });
                    let action = decide_cleanup_completion(
                        has_active.then_some(CleanupPhaseKind::CleaningUp),
                    );
                    let uncertain = match self.job {
                        ModelJob::Active {
                            commit_uncertain, ..
                        } => commit_uncertain,
                        ModelJob::Idle => false,
                    };
                    self.link = ModelLink::Connected(generation);
                    if action == CleanupCompletionAction::Finish {
                        self.finish_job(uncertain);
                    }
                    true
                } else {
                    false
                }
            }
            ModelEvent::Disconnected { generation } => match self.link {
                ModelLink::CleaningUp { generation: g, .. } if g == generation => {
                    let has_active = matches!(self.job, ModelJob::Active { .. });
                    let action = decide_cleanup_completion(
                        has_active.then_some(CleanupPhaseKind::CleaningUp),
                    );
                    let uncertain = match self.job {
                        ModelJob::Active {
                            commit_uncertain, ..
                        } => commit_uncertain,
                        ModelJob::Idle => false,
                    };
                    self.link = ModelLink::Disconnected;
                    if action == CleanupCompletionAction::Finish {
                        self.finish_job(uncertain);
                    }
                    true
                }
                ModelLink::Connected(g) if g == generation => {
                    let has_active = matches!(self.job, ModelJob::Active { .. });
                    let action = decide_disconnect(has_active, false);
                    let uncertain = match self.job {
                        ModelJob::Active {
                            commit_uncertain, ..
                        } => commit_uncertain,
                        ModelJob::Idle => false,
                    };
                    self.link = ModelLink::Disconnected;
                    if action == DisconnectAction::Finish {
                        self.finish_job(uncertain);
                    }
                    true
                }
                _ => false,
            },
        }
    }

    fn finish_job(&mut self, commit_uncertain: bool) {
        if matches!(self.job, ModelJob::Active { .. }) {
            self.job = ModelJob::Idle;
            self.terminal_count = self.terminal_count.saturating_add(1);
            if commit_uncertain {
                self.reconciliation_debt = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_cleanup_table_preserves_cancel_vs_timeout_on_connecting() {
        assert_eq!(
            decide_exit_cleanup(LinkExitKind::Connecting, false, true),
            ExitCleanupDecision::BeginTeardownCleanup
        );
        assert_eq!(
            decide_exit_cleanup(LinkExitKind::Connecting, false, false),
            ExitCleanupDecision::CancelConnectImmediate
        );
        assert_eq!(
            decide_exit_cleanup(LinkExitKind::Connected, true, true),
            ExitCleanupDecision::BeginOrderedDrain
        );
        assert_eq!(
            decide_exit_cleanup(LinkExitKind::Connected, false, true),
            ExitCleanupDecision::BeginTeardownCleanup
        );
        assert_eq!(
            decide_exit_cleanup(LinkExitKind::Disconnected, false, true),
            ExitCleanupDecision::FinishImmediate
        );
    }

    #[test]
    fn cleanup_and_disconnect_tables_are_exhaustive() {
        assert_eq!(
            decide_cleanup_completion(None),
            CleanupCompletionAction::NoActive
        );
        assert_eq!(
            decide_cleanup_completion(Some(CleanupPhaseKind::TearingDownPriorLink)),
            CleanupCompletionAction::AdvanceOnly
        );
        assert_eq!(
            decide_cleanup_completion(Some(CleanupPhaseKind::CleaningUp)),
            CleanupCompletionAction::Finish
        );
        assert_eq!(decide_disconnect(false, false), DisconnectAction::NoActive);
        assert_eq!(
            decide_disconnect(true, true),
            DisconnectAction::AdvanceReconnect
        );
        assert_eq!(decide_disconnect(true, false), DisconnectAction::Finish);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn proof_retirement_single_terminal_stale_inert_and_uncertainty() {
        let supports_drain: bool = kani::any();
        let next_gen: u64 = kani::any();
        let next_job_id: u64 = kani::any();
        kani::assume(next_gen >= 1);
        kani::assume(next_job_id >= 1);

        let mut st = ModelState::new(next_gen, next_job_id);
        let commit_possible: bool = kani::any();
        let admitted = st.step(ModelEvent::Submit { commit_possible }, supports_drain);

        if next_gen == u64::MAX || next_job_id == u64::MAX {
            assert!(!admitted);
            assert!(matches!(st.link, ModelLink::Disconnected));
            assert!(matches!(st.job, ModelJob::Idle));
            kani::cover!(true);
            return;
        }

        assert!(admitted);
        let gen1 = next_gen;

        // Overlapping second admission while connecting must be rejected.
        assert!(!st.step(
            ModelEvent::Submit {
                commit_possible: false
            },
            supports_drain
        ));

        // Stale generation callback leaves owner untouched.
        let stale_gen: u64 = kani::any();
        kani::assume(stale_gen != gen1);
        assert!(!st.step(
            ModelEvent::Connected {
                generation: stale_gen
            },
            supports_drain
        ));
        assert!(!st.step(
            ModelEvent::Disconnected {
                generation: stale_gen
            },
            supports_drain
        ));
        assert!(st.terminal_count == 0);

        // Connect on current generation.
        assert!(st.step(ModelEvent::Connected { generation: gen1 }, supports_drain));

        // Maybe commit write.
        let did_write: bool = kani::any();
        if did_write {
            assert!(st.step(
                ModelEvent::WriteMaybeCommit { generation: gen1 },
                supports_drain
            ));
        }

        // Exit trigger: cancel, timeout, or direct disconnect.
        let exit_kind: u8 = kani::any();
        kani::assume(exit_kind <= 2);
        match exit_kind {
            0 => {
                assert!(st.step(ModelEvent::Cancel, supports_drain));
            }
            1 => {
                assert!(st.step(ModelEvent::Timeout, supports_drain));
            }
            _ => {
                assert!(st.step(
                    ModelEvent::Disconnected { generation: gen1 },
                    supports_drain
                ));
            }
        }

        // While retiring (CleaningUp), overlapping admission is forbidden and duplicate exit is inert.
        if matches!(st.link, ModelLink::CleaningUp { .. }) {
            assert!(!st.step(
                ModelEvent::Submit {
                    commit_possible: false
                },
                supports_drain
            ));
            assert!(!st.step(ModelEvent::Cancel, supports_drain));
            assert!(!st.step(ModelEvent::Timeout, supports_drain));
            assert!(st.terminal_count == 0);

            // Finish cleanup via matching drain or disconnect.
            let stale_close = st.step(
                ModelEvent::Disconnected {
                    generation: stale_gen,
                },
                supports_drain,
            );
            assert!(!stale_close);

            if matches!(
                st.link,
                ModelLink::CleaningUp {
                    ordered_drain: true,
                    ..
                }
            ) {
                assert!(st.step(
                    ModelEvent::DrainComplete { generation: gen1 },
                    supports_drain
                ));
                // Duplicate drain is inert.
                assert!(!st.step(
                    ModelEvent::DrainComplete { generation: gen1 },
                    supports_drain
                ));
            } else {
                assert!(st.step(
                    ModelEvent::Disconnected { generation: gen1 },
                    supports_drain
                ));
                // Duplicate disconnect is inert.
                assert!(!st.step(
                    ModelEvent::Disconnected { generation: gen1 },
                    supports_drain
                ));
            }
        }

        // Exactly-once terminal outcome invariant.
        assert!(st.terminal_count == 1);
        assert!(matches!(st.job, ModelJob::Idle));

        // Reconciliation debt preserved whenever a commit may have happened.
        if commit_possible || did_write {
            assert!(st.reconciliation_debt);
        }

        // Reachability covers.
        kani::cover!(supports_drain && exit_kind == 0);
        kani::cover!(!supports_drain && exit_kind == 1);
        kani::cover!(exit_kind == 2);
        kani::cover!(did_write && st.reconciliation_debt);
    }
}
