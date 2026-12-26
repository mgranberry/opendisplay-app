//! Poll scheduling, timer sweeps, link establishment, and auth slot transitions.

use super::driver::{DriverDeadlineKind, DriverProgress};
use super::ports::{AuthOutcome, Authenticator, Storage};
use super::routing::{select_eligible_route, AdmissionRequirements};
use super::state::{ActivePhase, AuthSlot, DeviceState, LinkState};
use super::turn::EffectBatch;
use super::types::{
    CoordinatorEffect, DeviceId, FailureReason, JobResult, RejectReason, RouteId, RouteKind,
    TerminalOutcome,
};
use super::{Coordinator, StageOutcome};

struct SelectedConnection {
    route_id: RouteId,
    route_kind: RouteKind,
    reconnect_state: Option<(u64, bool, Option<RouteId>)>,
}

enum ConnectionResolution {
    Yield,
    Unavailable { uncertain: bool },
    Connect(SelectedConnection),
}

fn select_route_for_connection(
    dev: &DeviceState,
    req: AdmissionRequirements,
    now_ms: u64,
) -> ConnectionResolution {
    let Some(active) = dev.active.as_ref() else {
        return ConnectionResolution::Yield;
    };
    let reconnect_state = match active.phase {
        ActivePhase::ReconnectConnecting {
            reboot_deadline,
            verify_identity,
            staged_route_id,
            retry_at,
            ..
        } => {
            if retry_at.is_some_and(|t| now_ms < t) {
                return ConnectionResolution::Yield;
            }
            Some((reboot_deadline, verify_identity, staged_route_id))
        }
        _ => None,
    };
    let chosen_sel = active.effective_route_selection();
    let effective_req = if reconnect_state.is_some() {
        AdmissionRequirements {
            is_mutating: false,
            is_partial_mutation: false,
            requires_encryption: req.requires_encryption,
        }
    } else {
        req
    };
    let resolved = select_eligible_route(dev, active.permissions, chosen_sel, None, effective_req)
        .or_else(|| {
            if active.chosen_route.is_some()
                && !active.route_pinned
                && !active.fallback_used
                && reconnect_state.is_none()
            {
                select_eligible_route(dev, active.permissions, active.route_selection, None, req)
            } else {
                None
            }
        })
        .and_then(|rid| {
            dev.routes
                .iter()
                .find(|r| r.route_id == rid)
                .map(|r| (r.route_id, r.kind.clone()))
        });

    match resolved {
        Some((route_id, route_kind)) => ConnectionResolution::Connect(SelectedConnection {
            route_id,
            route_kind,
            reconnect_state,
        }),
        None => ConnectionResolution::Unavailable {
            uncertain: active.phase.requires_reconciliation_on_abort(),
        },
    }
}

impl<S: Storage> Coordinator<S> {
    pub(crate) fn poll(
        &mut self,
        now_ms: u64,
        auth: &mut impl Authenticator,
    ) -> Vec<CoordinatorEffect> {
        let now_ms = self.observe_now(now_ms);
        let mut batch = EffectBatch::empty();
        let _ = self.poll_timers_internal(now_ms, batch.as_mut_vec());
        let device_ids: Vec<DeviceId> = self.devices.keys().copied().collect();
        for dev_id in device_ids {
            self.advance_device(dev_id, now_ms, auth, batch.as_mut_vec());
        }
        self.check_invariants_if_debug();
        batch.into_vec()
    }

    pub fn poll_timers(&mut self, now_ms: u64) -> Vec<CoordinatorEffect> {
        self.observe_now(now_ms);
        let mut batch = EffectBatch::empty();
        let _ = self.poll_timers_internal(now_ms, batch.as_mut_vec());
        self.check_invariants_if_debug();
        batch.into_vec()
    }

    /// Universal post-event sweep: guarantees no exit path can leave queued work stranded
    /// on an idle, non-cleaning device.
    pub(super) fn sweep_ready_queues(
        &mut self,
        now_ms: u64,
        auth: &mut impl Authenticator,
        effects: &mut Vec<CoordinatorEffect>,
    ) {
        let ready: Vec<DeviceId> = self
            .devices
            .iter()
            .filter_map(|(id, d)| {
                (d.active.is_none()
                    && !d.queue.is_empty()
                    && !matches!(d.link, LinkState::CleaningUp { .. }))
                .then_some(*id)
            })
            .collect();
        for dev_id in ready {
            self.advance_device(dev_id, now_ms, auth, effects);
        }
    }

    pub(super) fn poll_timers_internal(
        &mut self,
        now_ms: u64,
        effects: &mut Vec<CoordinatorEffect>,
    ) -> Vec<DeviceId> {
        if !self.housekeeping_effects.is_empty() {
            effects.append(&mut self.housekeeping_effects);
        }
        let mut devices_to_advance = Vec::new();
        let device_ids: Vec<DeviceId> = self.devices.keys().copied().collect();

        for dev_id in device_ids {
            if self.poll_device_cleanup_timer(dev_id, now_ms, effects, &mut devices_to_advance) {
                continue;
            }
            if self.poll_device_auth_expiry(dev_id, now_ms, effects, &mut devices_to_advance) {
                continue;
            }
            if self.poll_device_terminal_deadline(dev_id, now_ms, effects, &mut devices_to_advance)
            {
                continue;
            }
            self.poll_device_pipe_retry(dev_id, now_ms, effects, &mut devices_to_advance);
        }

        self.results.evict_expired(now_ms);
        devices_to_advance
    }

    fn poll_device_cleanup_timer(
        &mut self,
        dev_id: DeviceId,
        now_ms: u64,
        effects: &mut Vec<CoordinatorEffect>,
        devices_to_advance: &mut Vec<DeviceId>,
    ) -> bool {
        let cleanup_expired = self.devices.get(&dev_id).and_then(|d| match d.link {
            LinkState::CleaningUp {
                deadline_ms,
                ordered_drain,
                ..
            } if now_ms >= deadline_ms => Some(ordered_drain.is_some()),
            _ => None,
        });
        let Some(was_ordered_drain) = cleanup_expired else {
            return false;
        };
        if was_ordered_drain {
            if let Some(dev) = self.devices.get(&dev_id) {
                dev.link.push_teardown_effects(dev_id, effects);
            }
        }
        if self.complete_link_cleanup(dev_id, now_ms, LinkState::Disconnected, false, effects) {
            devices_to_advance.push(dev_id);
        }
        true
    }

    fn poll_device_auth_expiry(
        &mut self,
        dev_id: DeviceId,
        now_ms: u64,
        effects: &mut Vec<CoordinatorEffect>,
        devices_to_advance: &mut Vec<DeviceId>,
    ) -> bool {
        let mut auth_expired_active = None;
        let mut auth_bumped = false;
        if let Some(dev) = self.devices.get_mut(&dev_id) {
            if let LinkState::Connected {
                auth:
                    AuthSlot::Authenticated {
                        expires_at: Some(exp),
                        ..
                    },
                ..
            } = dev.link
            {
                if now_ms >= exp {
                    if let LinkState::Connected { auth, .. } = &mut dev.link {
                        *auth = AuthSlot::Unauthenticated;
                    }
                    if let Some(active) = dev.active.as_ref() {
                        if !matches!(active.phase, ActivePhase::CleaningUp(_))
                            && active.current_step_requires_auth()
                        {
                            auth_expired_active =
                                Some(active.phase.requires_reconciliation_on_abort());
                        }
                    }
                    auth_bumped = true;
                }
            }
        }
        if auth_bumped {
            self.bump_revision();
        }
        let Some(uncertain) = auth_expired_active else {
            return false;
        };
        if !self.retire_link_and_finish(
            dev_id,
            now_ms,
            TerminalOutcome::Failed {
                reason: FailureReason::AuthFailed(
                    "authentication expired during active operation".into(),
                ),
                outcome_uncertain: uncertain,
                chosen_route: None,
                attempted_routes: Vec::new(),
            },
            effects,
        ) {
            devices_to_advance.push(dev_id);
        }
        true
    }

    fn poll_device_terminal_deadline(
        &mut self,
        dev_id: DeviceId,
        now_ms: u64,
        effects: &mut Vec<CoordinatorEffect>,
        devices_to_advance: &mut Vec<DeviceId>,
    ) -> bool {
        let Some(outcome) = self
            .devices
            .get(&dev_id)
            .and_then(|d| d.active.as_ref())
            .and_then(|a| a.phase.expired_terminal_outcome(now_ms))
        else {
            return false;
        };
        if !self.retire_link_and_finish(dev_id, now_ms, outcome, effects) {
            devices_to_advance.push(dev_id);
        }
        true
    }

    fn poll_device_pipe_retry(
        &mut self,
        dev_id: DeviceId,
        now_ms: u64,
        effects: &mut Vec<CoordinatorEffect>,
        devices_to_advance: &mut Vec<DeviceId>,
    ) {
        let pipe_retry_due = self.devices.get(&dev_id).is_some_and(|d| {
            matches!(
                d.active.as_ref().map(|a| &a.phase),
                Some(ActivePhase::RunningDriver {
                    driver_deadline: Some((dl, DriverDeadlineKind::PipeAckRetry)),
                    ..
                }) if now_ms >= *dl
            )
        });
        if !pipe_retry_due {
            return;
        }
        let mut fail_out = None;
        if let Some(dev) = self.devices.get_mut(&dev_id) {
            if let Some(ActivePhase::RunningDriver {
                driver,
                driver_deadline,
                ..
            }) = dev.active.as_mut().map(|a| &mut a.phase)
            {
                let (prog, next_dl) = driver.on_ack_retry_timeout(now_ms);
                *driver_deadline = next_dl;
                if let DriverProgress::Failed {
                    reason,
                    outcome_uncertain,
                } = prog
                {
                    fail_out = Some((reason, outcome_uncertain));
                }
            }
        }
        if let Some((reason, outcome_uncertain)) = fail_out {
            if !self.retire_link_and_finish(
                dev_id,
                now_ms,
                TerminalOutcome::Failed {
                    reason,
                    outcome_uncertain,
                    chosen_route: None,
                    attempted_routes: Vec::new(),
                },
                effects,
            ) {
                devices_to_advance.push(dev_id);
            }
        } else {
            let _ = self.poll_active_driver(dev_id, now_ms, effects);
        }
    }

    pub(super) fn advance_device(
        &mut self,
        device_id: DeviceId,
        now_ms: u64,
        auth: &mut impl Authenticator,
        effects: &mut Vec<CoordinatorEffect>,
    ) {
        let max_iters = self
            .config
            .max_compound_steps
            .saturating_add(self.config.max_queued_jobs_per_device)
            .saturating_add(2);
        for _ in 0..max_iters {
            self.dequeue_next_job(device_id, now_ms, effects);

            let completed_result = {
                let Some(active) = self.devices.get(&device_id).and_then(|d| d.active.as_ref())
                else {
                    return;
                };
                match active.phase {
                    ActivePhase::CleaningUp(_)
                    | ActivePhase::TearingDownPriorLink
                    | ActivePhase::Connecting { .. }
                    | ActivePhase::Authenticating { .. }
                    | ActivePhase::AwaitingNextStep { .. }
                    | ActivePhase::ReconnectDisconnecting { .. }
                    | ActivePhase::ReconnectConnecting {
                        connect_in_flight: true,
                        ..
                    } => return,
                    ActivePhase::Ready { .. } if active.step_index >= active.steps.len() => {
                        Some(JobResult {
                            chosen_route: active.chosen_route,
                            attempted_routes: active.attempted_routes.clone(),
                            steps: active.step_results.clone(),
                        })
                    }
                    ActivePhase::Ready { .. }
                    | ActivePhase::ReconnectConnecting {
                        connect_in_flight: false,
                        ..
                    }
                    | ActivePhase::RunningDriver { .. } => None,
                }
            };
            if let Some(result) = completed_result {
                self.finish_active_job(
                    device_id,
                    now_ms,
                    TerminalOutcome::Completed(result),
                    effects,
                );
                continue;
            }

            match self.ensure_eligible_connection(device_id, now_ms, effects) {
                StageOutcome::Proceed => {}
                StageOutcome::Yield => return,
                StageOutcome::JobFinished => continue,
            }
            match self.ensure_auth(device_id, now_ms, auth, effects) {
                StageOutcome::Proceed => {}
                StageOutcome::Yield => return,
                StageOutcome::JobFinished => continue,
            }
            match self.start_current_step(device_id, now_ms, effects) {
                StageOutcome::Proceed => {}
                StageOutcome::Yield => return,
                StageOutcome::JobFinished => continue,
            }
            if !self.poll_active_driver(device_id, now_ms, effects) {
                return;
            }
        }
    }

    fn ensure_eligible_connection(
        &mut self,
        device_id: DeviceId,
        now_ms: u64,
        effects: &mut Vec<CoordinatorEffect>,
    ) -> StageOutcome {
        let Some(dev) = self.devices.get(&device_id) else {
            return StageOutcome::Yield;
        };
        let Some(active) = dev.active.as_ref() else {
            return StageOutcome::Yield;
        };
        if matches!(active.phase, ActivePhase::RunningDriver { .. }) {
            return if matches!(dev.link, LinkState::Connected { .. }) {
                StageOutcome::Proceed
            } else {
                StageOutcome::Yield
            };
        }
        let req = AdmissionRequirements::from_steps(active.remaining_steps());

        match dev.link {
            LinkState::Connected { route_id, .. } => {
                let eligible = select_eligible_route(
                    dev,
                    active.permissions,
                    active.effective_route_selection(),
                    None,
                    req,
                ) == Some(route_id);
                if eligible {
                    if let Some(a) = self
                        .devices
                        .get_mut(&device_id)
                        .and_then(|d| d.active.as_mut())
                    {
                        a.chosen_route = Some(route_id);
                    }
                    return StageOutcome::Proceed;
                }
                let dl = now_ms.saturating_add(self.config.cleanup_timeout_ms);
                if let Some(d) = self.devices.get_mut(&device_id) {
                    let _ = d.link.begin_cleanup(device_id, dl, None, effects);
                    if let Some(a) = d.active.as_mut() {
                        a.phase = ActivePhase::TearingDownPriorLink;
                    }
                }
                self.bump_revision();
                return StageOutcome::Yield;
            }
            LinkState::Connecting { .. } | LinkState::CleaningUp { .. } => {
                return StageOutcome::Yield;
            }
            LinkState::Disconnected => {}
        }

        let resolution = self
            .devices
            .get(&device_id)
            .map_or(ConnectionResolution::Yield, |d| {
                select_route_for_connection(d, req, now_ms)
            });

        let selected = match resolution {
            ConnectionResolution::Yield => return StageOutcome::Yield,
            ConnectionResolution::Unavailable { uncertain } => {
                self.finish_active_job(
                    device_id,
                    now_ms,
                    TerminalOutcome::Failed {
                        reason: FailureReason::RouteUnavailable,
                        outcome_uncertain: uncertain,
                        chosen_route: None,
                        attempted_routes: Vec::new(),
                    },
                    effects,
                );
                return StageOutcome::JobFinished;
            }
            ConnectionResolution::Connect(sel) => sel,
        };
        let uncertain = self
            .devices
            .get(&device_id)
            .and_then(|d| d.active.as_ref())
            .is_some_and(|a| a.phase.requires_reconciliation_on_abort());
        let Ok(generation) = self.alloc_generation() else {
            let outcome = if uncertain {
                TerminalOutcome::Failed {
                    reason: FailureReason::Transport(
                        "connection generation counter exhausted".into(),
                    ),
                    outcome_uncertain: true,
                    chosen_route: None,
                    attempted_routes: Vec::new(),
                }
            } else {
                TerminalOutcome::Rejected(RejectReason::GenerationExhausted)
            };
            self.finish_active_job(device_id, now_ms, outcome, effects);
            return StageOutcome::JobFinished;
        };
        let connect_dl = now_ms.saturating_add(self.config.connect_timeout_ms);
        if let Some(dev) = self.devices.get_mut(&device_id) {
            dev.link = LinkState::Connecting {
                route_id: selected.route_id,
                generation,
            };
            if let Some(active) = dev.active.as_mut() {
                active.chosen_route = Some(selected.route_id);
                active.phase = match selected.reconnect_state {
                    Some((reboot_deadline, verify_identity, staged_route_id)) => {
                        ActivePhase::ReconnectConnecting {
                            reboot_deadline,
                            verify_identity,
                            connect_in_flight: true,
                            staged_route_id,
                            retry_at: None,
                        }
                    }
                    None => ActivePhase::Connecting {
                        connect_deadline: connect_dl,
                    },
                };
            }
        }
        self.bump_revision();
        self.publish_stage(device_id);
        effects.push(CoordinatorEffect::Connect {
            device_id,
            route_id: selected.route_id,
            route_kind: selected.route_kind,
            generation,
        });
        StageOutcome::Yield
    }

    /// Single source of truth for applying an [`AuthOutcome`].
    pub(super) fn apply_auth_outcome(
        &mut self,
        device_id: DeviceId,
        now_ms: u64,
        outcome: AuthOutcome,
        effects: &mut Vec<CoordinatorEffect>,
    ) -> bool {
        let uncertain = self
            .devices
            .get(&device_id)
            .and_then(|d| d.active.as_ref())
            .is_some_and(|a| a.phase.requires_reconciliation_on_abort());

        let fail_reason = match outcome {
            AuthOutcome::Authenticated {
                expires_at,
                session_tag,
            } => {
                if expires_at.is_some_and(|exp| exp <= now_ms) {
                    Some("auth already expired".to_string())
                } else {
                    if let Some(dev) = self.devices.get_mut(&device_id) {
                        if let LinkState::Connected { auth: slot, .. } = &mut dev.link {
                            *slot = AuthSlot::Authenticated {
                                expires_at,
                                session_tag,
                            };
                        }
                        if let Some(active) = dev.active.as_mut() {
                            if matches!(active.phase, ActivePhase::Authenticating { .. }) {
                                active.phase = ActivePhase::Ready {
                                    idle_deadline: None,
                                };
                            }
                        }
                    }
                    self.bump_revision();
                    return true;
                }
            }
            AuthOutcome::Failed(reason) => Some(reason),
        };

        if let Some(reason) = fail_reason {
            if let Some(dev) = self.devices.get_mut(&device_id) {
                if let LinkState::Connected { auth: slot, .. } = &mut dev.link {
                    *slot = AuthSlot::Unauthenticated;
                }
            }
            let _ = self.retire_link_and_finish(
                device_id,
                now_ms,
                TerminalOutcome::Failed {
                    reason: FailureReason::AuthFailed(reason),
                    outcome_uncertain: uncertain,
                    chosen_route: None,
                    attempted_routes: Vec::new(),
                },
                effects,
            );
        }
        false
    }

    fn ensure_auth(
        &mut self,
        device_id: DeviceId,
        now_ms: u64,
        auth: &mut impl Authenticator,
        effects: &mut Vec<CoordinatorEffect>,
    ) -> StageOutcome {
        let (generation, slot, needs_auth) = {
            let Some(dev) = self.devices.get(&device_id) else {
                return StageOutcome::Yield;
            };
            let Some(active) = dev.active.as_ref() else {
                return StageOutcome::Yield;
            };
            let LinkState::Connected {
                generation,
                auth: slot,
                ..
            } = dev.link
            else {
                return StageOutcome::Yield;
            };
            (generation, slot, active.current_step_requires_auth())
        };
        if !needs_auth {
            return StageOutcome::Proceed;
        }
        match slot {
            AuthSlot::Authenticated { .. } => StageOutcome::Proceed,
            AuthSlot::Authenticating { .. } => StageOutcome::Yield,
            AuthSlot::Unauthenticated => {
                let req_id = match self.alloc_auth_req_id() {
                    Ok(id) => id,
                    Err(reason) => {
                        let uncertain = self
                            .devices
                            .get(&device_id)
                            .and_then(|d| d.active.as_ref())
                            .is_some_and(|a| a.phase.requires_reconciliation_on_abort());
                        let _ = self.retire_link_and_finish(
                            device_id,
                            now_ms,
                            TerminalOutcome::Failed {
                                reason,
                                outcome_uncertain: uncertain,
                                chosen_route: None,
                                attempted_routes: Vec::new(),
                            },
                            effects,
                        );
                        return StageOutcome::JobFinished;
                    }
                };
                if let Some(outcome) = auth.begin_auth(device_id, generation, req_id, now_ms) {
                    if self.apply_auth_outcome(device_id, now_ms, outcome, effects) {
                        StageOutcome::Proceed
                    } else if self
                        .devices
                        .get(&device_id)
                        .is_some_and(|d| d.active.is_none())
                    {
                        StageOutcome::JobFinished
                    } else {
                        StageOutcome::Yield
                    }
                } else {
                    let dl = now_ms.saturating_add(self.config.auth_timeout_ms);
                    if let Some(dev) = self.devices.get_mut(&device_id) {
                        if let LinkState::Connected { auth: s, .. } = &mut dev.link {
                            *s = AuthSlot::Authenticating { request_id: req_id };
                        }
                        if let Some(active) = dev.active.as_mut() {
                            active.phase = ActivePhase::Authenticating { auth_deadline: dl };
                        }
                    }
                    self.bump_revision();
                    self.publish_stage(device_id);
                    effects.push(CoordinatorEffect::StartAuth {
                        device_id,
                        generation,
                        request_id: req_id,
                    });
                    StageOutcome::Yield
                }
            }
        }
    }
}
