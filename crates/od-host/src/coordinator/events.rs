//! Transport and authentication event dispatch plus unified link-cleanup completion.

use od_proto::drive_modes::InvalidationReason;

use super::driver::{DriverDeadlineKind, DriverStep, ReadIdentDriver};
use super::ports::{AuthOutcome, Authenticator, Storage};
use super::retirement::{
    decide_cleanup_completion, decide_disconnect, CleanupCompletionAction, CleanupPhaseKind,
    DisconnectAction,
};
use super::routing::{select_eligible_route, AdmissionRequirements};
use super::state::{ActivePhase, AuthSlot, DeviceState, LinkState, RunningStepKind};
use super::types::{
    AuthRequestId, ConnectFailureKind, ConnectionGeneration, ConnectionHandle, DeviceId,
    DrainToken, FailureReason, RouteId, RouteSelection, StepResult, TerminalOutcome, WriteId,
};
use super::{Coordinator, CoordinatorEffect, CoordinatorEvent};

/// Pure `Copy` identity projection of a device's [`LinkState`] for event admission (`OD-164`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkIdentity {
    Disconnected,
    Connecting {
        route_id: RouteId,
        generation: ConnectionGeneration,
    },
    Connected {
        route_id: RouteId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
        authenticating_req: Option<AuthRequestId>,
    },
    CleaningUp {
        route_id: RouteId,
        handle: Option<ConnectionHandle>,
        generation: ConnectionGeneration,
        ordered_drain: Option<DrainToken>,
    },
}

/// Pure `Copy` snapshot of the owner's admission gate for an incoming [`CoordinatorEvent`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceEventGate {
    pub link: LinkIdentity,
    pub running_driver: bool,
    pub has_matching_in_flight_write: bool,
    pub route_supports_ordered_drain: bool,
    pub active_is_cleaning_job: bool,
}

impl DeviceEventGate {
    pub(crate) fn from_device(dev: &DeviceState, expected_write_id: Option<WriteId>) -> Self {
        let link = match dev.link {
            LinkState::Disconnected => LinkIdentity::Disconnected,
            LinkState::Connecting {
                route_id,
                generation,
            } => LinkIdentity::Connecting {
                route_id,
                generation,
            },
            LinkState::Connected {
                route_id,
                handle,
                generation,
                auth,
            } => LinkIdentity::Connected {
                route_id,
                handle,
                generation,
                authenticating_req: match auth {
                    AuthSlot::Authenticating { request_id } => Some(request_id),
                    AuthSlot::Unauthenticated | AuthSlot::Authenticated { .. } => None,
                },
            },
            LinkState::CleaningUp {
                route_id,
                handle,
                generation,
                ordered_drain,
                ..
            } => LinkIdentity::CleaningUp {
                route_id,
                handle,
                generation,
                ordered_drain,
            },
        };

        let (running_driver, has_matching_in_flight_write, active_is_cleaning_job) =
            match dev.active.as_ref().map(|a| &a.phase) {
                Some(ActivePhase::RunningDriver {
                    in_flight_writes, ..
                }) => {
                    let has_write = expected_write_id
                        .is_some_and(|wid| in_flight_writes.iter().any(|w| w.id == wid));
                    (true, has_write, false)
                }
                Some(ActivePhase::CleaningUp(_)) => (false, false, true),
                _ => (false, false, false),
            };

        let route_supports_ordered_drain = match dev.link {
            LinkState::CleaningUp { route_id, .. } => dev
                .routes
                .iter()
                .find(|r| r.route_id == route_id)
                .is_some_and(|r| r.capabilities.supports_ordered_drain),
            _ => false,
        };

        Self {
            link,
            running_driver,
            has_matching_in_flight_write,
            route_supports_ordered_drain,
            active_is_cleaning_job,
        }
    }
}

/// Pure `Copy` identity fields carried by a transport or authentication callback (`OD-164`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventIdentity {
    Connected {
        route_id: RouteId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
    },
    ConnectFailed {
        route_id: RouteId,
        generation: ConnectionGeneration,
    },
    WriteCallback {
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
        write_id: WriteId,
    },
    Notification {
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
    },
    Disconnected {
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
    },
    OrderedDrainCompleted {
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
        drain_token: DrainToken,
    },
    ReceivePathRetired {
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
    },
    AuthCompleted {
        generation: ConnectionGeneration,
        request_id: AuthRequestId,
    },
}

/// Deterministic event-admission decision shared across all `Coordinator::on_*` handlers (`OD-164`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventAdmission {
    /// Callback is ignored completely; owner state and emitted effects remain unchanged.
    RejectedUnchanged,
    /// Unsolicited `Connected` for a known device whose `LinkState` does not match:
    /// owner state remains unchanged and a defensive `Disconnect` closes the orphan handle.
    RejectConnectedOrphanDisconnect,
    /// `Connected` matched `LinkState::Connecting { route_id, generation }`.
    AcceptConnected,
    /// `Connected` arrived for a cancelled `LinkState::CleaningUp { handle: None, generation }`.
    AcceptLateCancelledConnect,
    /// `ConnectFailed` matched `LinkState::CleaningUp { handle: None, generation }`.
    AcceptCancelledConnectFailed,
    /// `ConnectFailed` matched `LinkState::Connecting { route_id, generation }`.
    AcceptConnectFailed,
    /// `WriteCompleted` / `WriteFailed` matched `(handle, generation, in-flight write_id)` on `RunningDriver`.
    AcceptWriteCallback,
    /// `Notification` matched `(handle, generation)` on `RunningDriver`.
    AcceptNotification,
    /// `Disconnected` matched `LinkState::CleaningUp { handle: Some(h), generation }`.
    AcceptDisconnectCleanup,
    /// `Disconnected` matched `LinkState::Connected { handle, generation }`.
    AcceptDisconnectActive,
    /// `OrderedDrainCompleted` matched `(handle, generation, drain_token)` on a drain-capable `CleaningUp` job.
    AcceptOrderedDrain { route_id: RouteId },
    /// `ReceivePathRetired` matched `LinkState::CleaningUp { handle: Some(h), generation }`.
    AcceptReceivePathRetired,
    /// `AuthCompleted` matched `LinkState::Connected { generation, auth: Authenticating { request_id } }`.
    AcceptAuthCompleted,
}

/// Authoritative production event-admission predicate for [`Coordinator::handle_event`] (`OD-164`).
///
/// Any mismatch in `device_id` (`gate == None`), `route_id`, `handle`, `generation`,
/// in-flight `write_id`, `drain_token`, or `request_id` rejects the callback before mutating
/// owner state.
pub const fn admit_coordinator_event(
    gate: Option<DeviceEventGate>,
    event: EventIdentity,
) -> EventAdmission {
    let Some(g) = gate else {
        return EventAdmission::RejectedUnchanged;
    };
    match event {
        EventIdentity::Connected {
            route_id,
            handle,
            generation,
        } => match g.link {
            LinkIdentity::Connecting {
                route_id: r,
                generation: gen,
            } if r.0 == route_id.0 && gen.0 == generation.0 => EventAdmission::AcceptConnected,
            LinkIdentity::CleaningUp {
                handle: None,
                generation: gen,
                ..
            } if gen.0 == generation.0 => EventAdmission::AcceptLateCancelledConnect,
            LinkIdentity::Connected {
                route_id: r,
                handle: h,
                generation: gen,
                ..
            } if r.0 == route_id.0 && h.0 == handle.0 && gen.0 == generation.0 => {
                EventAdmission::RejectedUnchanged
            }
            _ => EventAdmission::RejectConnectedOrphanDisconnect,
        },
        EventIdentity::ConnectFailed {
            route_id,
            generation,
        } => match g.link {
            LinkIdentity::CleaningUp {
                handle: None,
                generation: gen,
                ..
            } if gen.0 == generation.0 => EventAdmission::AcceptCancelledConnectFailed,
            LinkIdentity::Connecting {
                route_id: r,
                generation: gen,
            } if r.0 == route_id.0 && gen.0 == generation.0 => EventAdmission::AcceptConnectFailed,
            _ => EventAdmission::RejectedUnchanged,
        },
        EventIdentity::WriteCallback {
            handle,
            generation,
            write_id: _,
        } => match g.link {
            LinkIdentity::Connected {
                handle: h,
                generation: gen,
                ..
            } if h.0 == handle.0
                && gen.0 == generation.0
                && g.running_driver
                && g.has_matching_in_flight_write =>
            {
                EventAdmission::AcceptWriteCallback
            }
            _ => EventAdmission::RejectedUnchanged,
        },
        EventIdentity::Notification { handle, generation } => match g.link {
            LinkIdentity::Connected {
                handle: h,
                generation: gen,
                ..
            } if h.0 == handle.0 && gen.0 == generation.0 && g.running_driver => {
                EventAdmission::AcceptNotification
            }
            _ => EventAdmission::RejectedUnchanged,
        },
        EventIdentity::Disconnected { handle, generation } => match g.link {
            LinkIdentity::CleaningUp {
                handle: Some(h),
                generation: gen,
                ..
            } if h.0 == handle.0 && gen.0 == generation.0 => {
                EventAdmission::AcceptDisconnectCleanup
            }
            LinkIdentity::Connected {
                handle: h,
                generation: gen,
                ..
            } if h.0 == handle.0 && gen.0 == generation.0 => EventAdmission::AcceptDisconnectActive,
            _ => EventAdmission::RejectedUnchanged,
        },
        EventIdentity::OrderedDrainCompleted {
            handle,
            generation,
            drain_token,
        } => match g.link {
            LinkIdentity::CleaningUp {
                route_id,
                handle: Some(h),
                generation: gen,
                ordered_drain: Some(expected_tok),
            } if h.0 == handle.0
                && gen.0 == generation.0
                && expected_tok.0 == drain_token.0
                && g.route_supports_ordered_drain
                && g.active_is_cleaning_job =>
            {
                EventAdmission::AcceptOrderedDrain { route_id }
            }
            _ => EventAdmission::RejectedUnchanged,
        },
        EventIdentity::ReceivePathRetired { handle, generation } => match g.link {
            LinkIdentity::CleaningUp {
                handle: Some(h),
                generation: gen,
                ..
            } if h.0 == handle.0 && gen.0 == generation.0 => {
                EventAdmission::AcceptReceivePathRetired
            }
            _ => EventAdmission::RejectedUnchanged,
        },
        EventIdentity::AuthCompleted {
            generation,
            request_id,
        } => match g.link {
            LinkIdentity::Connected {
                generation: gen,
                authenticating_req: Some(expected_req),
                ..
            } if gen.0 == generation.0 && expected_req.0 == request_id.0 => {
                EventAdmission::AcceptAuthCompleted
            }
            _ => EventAdmission::RejectedUnchanged,
        },
    }
}

impl<S: Storage> Coordinator<S> {
    pub(crate) fn handle_event(
        &mut self,
        now_ms: u64,
        event: CoordinatorEvent,
        auth: &mut impl Authenticator,
    ) -> Vec<CoordinatorEffect> {
        let now_ms = self.observe_now(now_ms);
        // Deterministic deadline tie policy: expire due timers at `now_ms` first.
        let mut effects = Vec::new();
        let to_advance = self.poll_timers_internal(now_ms, &mut effects);
        for dev_id in to_advance {
            self.advance_device(dev_id, now_ms, auth, &mut effects);
        }

        let advance_dev = match event {
            CoordinatorEvent::Connected {
                device_id,
                route_id,
                handle,
                generation,
            } => self
                .on_connected(
                    now_ms,
                    device_id,
                    route_id,
                    handle,
                    generation,
                    &mut effects,
                )
                .then_some(device_id),
            CoordinatorEvent::ConnectFailed {
                device_id,
                route_id,
                generation,
                kind,
                reason,
            } => self
                .on_connect_failed(
                    now_ms,
                    device_id,
                    route_id,
                    generation,
                    kind,
                    reason,
                    &mut effects,
                )
                .then_some(device_id),
            CoordinatorEvent::WriteCompleted {
                device_id,
                handle,
                generation,
                write_id,
            } => self
                .on_write_completed(
                    now_ms,
                    device_id,
                    handle,
                    generation,
                    write_id,
                    &mut effects,
                )
                .then_some(device_id),
            CoordinatorEvent::WriteFailed {
                device_id,
                handle,
                generation,
                write_id,
                reason,
            } => self
                .on_write_failed(
                    now_ms,
                    device_id,
                    handle,
                    generation,
                    write_id,
                    reason,
                    &mut effects,
                )
                .then_some(device_id),
            CoordinatorEvent::Notification {
                device_id,
                handle,
                generation,
                frame,
            } => self
                .on_notification(now_ms, device_id, handle, generation, &frame, &mut effects)
                .then_some(device_id),
            CoordinatorEvent::Disconnected {
                device_id,
                handle,
                generation,
            } => self
                .on_disconnected(now_ms, device_id, handle, generation, &mut effects)
                .then_some(device_id),
            CoordinatorEvent::OrderedDrainCompleted {
                device_id,
                handle,
                generation,
                drain_token,
            } => self
                .on_ordered_drain_completed(
                    now_ms,
                    device_id,
                    handle,
                    generation,
                    drain_token,
                    &mut effects,
                )
                .then_some(device_id),
            CoordinatorEvent::ReceivePathRetired {
                device_id,
                handle,
                generation,
            } => self
                .on_receive_path_retired(now_ms, device_id, handle, generation, &mut effects)
                .then_some(device_id),
            CoordinatorEvent::AuthCompleted {
                device_id,
                generation,
                request_id,
                outcome,
            } => self
                .on_auth_completed(
                    now_ms,
                    device_id,
                    generation,
                    request_id,
                    outcome,
                    &mut effects,
                )
                .then_some(device_id),
        };

        if let Some(dev_id) = advance_dev {
            self.advance_device(dev_id, now_ms, auth, &mut effects);
        }
        self.sweep_ready_queues(now_ms, auth, &mut effects);
        self.check_invariants_if_debug();
        effects
    }

    /// Single source of truth for transitioning out of [`LinkState::CleaningUp`] when
    /// teardown succeeds (disconnect, receive-path retirement, ordered drain, or cancelled
    /// connect failure) or expires (`cleanup_completed == false`).
    ///
    /// Returns `true` if `device_id` should be advanced afterward.
    pub(super) fn complete_link_cleanup(
        &mut self,
        device_id: DeviceId,
        now_ms: u64,
        next_link: LinkState,
        cleanup_completed: bool,
        effects: &mut Vec<CoordinatorEffect>,
    ) -> bool {
        let (action, outcome, retired_permit) = {
            let Some(dev) = self.devices.get_mut(&device_id) else {
                return false;
            };
            let prev_link = core::mem::replace(&mut dev.link, next_link);
            let permit = match prev_link {
                LinkState::CleaningUp { permit, .. } => permit,
                _ => None,
            };
            if let Some(active) = dev.active.as_mut() {
                let prev = core::mem::replace(
                    &mut active.phase,
                    ActivePhase::Ready {
                        idle_deadline: None,
                    },
                );
                let (kind, out) = match prev {
                    ActivePhase::TearingDownPriorLink => {
                        (CleanupPhaseKind::TearingDownPriorLink, None)
                    }
                    ActivePhase::CleaningUp(outcome) => (
                        CleanupPhaseKind::CleaningUp,
                        Some(outcome.resolve(cleanup_completed)),
                    ),
                    other => {
                        debug_assert!(
                            false,
                            "unexpected phase during link cleanup: {:?}",
                            other.stage()
                        );
                        (
                            CleanupPhaseKind::UnexpectedOther,
                            Some(other.disconnect_outcome("unexpected phase during link cleanup")),
                        )
                    }
                };
                (decide_cleanup_completion(Some(kind)), out, permit)
            } else {
                (decide_cleanup_completion(None), None, permit)
            }
        };

        // Consume the RetirementPermit only now that physical closure / drain completed.
        if let Some(permit) = retired_permit {
            let _receipt = permit.consume();
        }

        match action {
            CleanupCompletionAction::AdvanceOnly => {
                self.bump_revision();
                true
            }
            CleanupCompletionAction::Finish => {
                if let Some(out) = outcome {
                    self.finish_active_job(device_id, now_ms, out, effects);
                }
                true
            }
            CleanupCompletionAction::NoActive => {
                self.bump_revision();
                false
            }
        }
    }

    fn on_connected(
        &mut self,
        now_ms: u64,
        device_id: DeviceId,
        route_id: RouteId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
        effects: &mut Vec<CoordinatorEffect>,
    ) -> bool {
        let admission = admit_coordinator_event(
            self.devices
                .get(&device_id)
                .map(|d| DeviceEventGate::from_device(d, None)),
            EventIdentity::Connected {
                route_id,
                handle,
                generation,
            },
        );
        let Some(dev) = self.devices.get_mut(&device_id) else {
            return false;
        };
        match admission {
            EventAdmission::AcceptConnected => {
                dev.link = LinkState::Connected {
                    route_id,
                    handle,
                    generation,
                    auth: AuthSlot::Unauthenticated,
                };
                let mut fail_start = None;
                let mut entered_reconnect_verify = false;
                let mut reboot_invalidated = false;
                if let Some(active) = dev.active.as_mut() {
                    match active.phase {
                        ActivePhase::ReconnectConnecting {
                            reboot_deadline,
                            verify_identity: true,
                            staged_route_id,
                            ..
                        } => {
                            let max_payload = dev
                                .routes
                                .iter()
                                .find(|r| r.route_id == route_id)
                                .map_or(super::types::DEFAULT_ROUTE_MAX_PAYLOAD, |r| {
                                    r.capabilities.max_payload
                                });
                            match ReadIdentDriver::start(
                                now_ms,
                                self.config.recovery_timeout_ms,
                                max_payload,
                                self.config.max_pending_early_notifications,
                                DriverDeadlineKind::Recovery,
                            ) {
                                Ok(drv) => {
                                    active.phase = ActivePhase::running_driver(
                                        RunningStepKind::ReconnectIdentityVerify {
                                            reboot_deadline,
                                            staged_route_id,
                                        },
                                        DriverStep::ReadIdent(Box::new(drv)),
                                    );
                                    entered_reconnect_verify = true;
                                }
                                Err(reason) => {
                                    active.phase = ActivePhase::Ready {
                                        idle_deadline: None,
                                    };
                                    fail_start = Some(reason);
                                }
                            }
                        }
                        ActivePhase::ReconnectConnecting {
                            verify_identity: false,
                            ..
                        } => {
                            dev.partial_state.invalidate(InvalidationReason::Reboot);
                            reboot_invalidated = true;
                            active
                                .step_results
                                .push(StepResult::Reconnected { route_id });
                            active.step_index += 1;
                            active.phase = ActivePhase::Ready {
                                idle_deadline: Some(
                                    now_ms.saturating_add(self.config.reservation_idle_timeout_ms),
                                ),
                            };
                        }
                        ActivePhase::Connecting { .. } => {
                            active.phase = ActivePhase::Ready {
                                idle_deadline: None,
                            };
                        }
                        _ => {}
                    }
                }
                let saved_partial = reboot_invalidated.then_some(dev.partial_state);
                if let Some(ps) = saved_partial {
                    let sk = self.storage_key_for(device_id);
                    self.storage.save_partial_state(&sk, ps);
                }
                self.bump_revision();
                if entered_reconnect_verify {
                    self.publish_stage(device_id);
                }
                if let Some(reason) = fail_start {
                    let _ = self.retire_link_and_finish(
                        device_id,
                        now_ms,
                        TerminalOutcome::Failed {
                            reason,
                            outcome_uncertain: true,
                            chosen_route: None,
                            attempted_routes: Vec::new(),
                        },
                        effects,
                    );
                }
                true
            }
            EventAdmission::AcceptLateCancelledConnect => {
                if let LinkState::CleaningUp {
                    route_id: r_id,
                    deadline_ms,
                    ordered_drain,
                    ref mut permit,
                    ..
                } = dev.link
                {
                    let kept_permit = permit.take();
                    dev.link = LinkState::CleaningUp {
                        route_id: r_id,
                        handle: Some(handle),
                        generation,
                        deadline_ms,
                        ordered_drain,
                        permit: kept_permit,
                    };
                    dev.link.push_teardown_effects(device_id, effects);
                }
                false
            }
            EventAdmission::RejectedUnchanged => false,
            _ => {
                effects.push(CoordinatorEffect::Disconnect {
                    device_id,
                    handle,
                    generation,
                });
                false
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_connect_failed(
        &mut self,
        now_ms: u64,
        device_id: DeviceId,
        route_id: RouteId,
        generation: ConnectionGeneration,
        kind: ConnectFailureKind,
        reason: String,
        effects: &mut Vec<CoordinatorEffect>,
    ) -> bool {
        let admission = admit_coordinator_event(
            self.devices
                .get(&device_id)
                .map(|d| DeviceEventGate::from_device(d, None)),
            EventIdentity::ConnectFailed {
                route_id,
                generation,
            },
        );
        match admission {
            EventAdmission::AcceptCancelledConnectFailed => {
                return self.complete_link_cleanup(
                    device_id,
                    now_ms,
                    LinkState::Disconnected,
                    true,
                    effects,
                );
            }
            EventAdmission::AcceptConnectFailed => {}
            _ => return false,
        }

        let Some(dev) = self.devices.get_mut(&device_id) else {
            return false;
        };
        dev.link = LinkState::Disconnected;

        let is_transient = matches!(
            kind,
            ConnectFailureKind::Transport | ConnectFailureKind::Subscription
        );

        // During PlannedReconnect, transient Transport/Subscription failures (e.g.
        // connection refused while the tag is still rebooting) stay on the planned
        // route and retry on subsequent polls until reboot_deadline expires.
        if let Some(active) = dev.active.as_mut() {
            if active.attempted_routes.last() != Some(&(route_id, kind)) {
                active.attempted_routes.push((route_id, kind));
            }
            if let ActivePhase::ReconnectConnecting {
                reboot_deadline,
                verify_identity,
                staged_route_id,
                ..
            } = active.phase
            {
                if is_transient && now_ms < reboot_deadline {
                    active.phase = ActivePhase::ReconnectConnecting {
                        reboot_deadline,
                        verify_identity,
                        connect_in_flight: false,
                        staged_route_id,
                        retry_at: Some(
                            now_ms
                                .saturating_add(self.config.reconnect_retry_backoff_ms)
                                .min(reboot_deadline),
                        ),
                    };
                    self.bump_revision();
                    return false;
                }
            }
        }

        let fallback_route = if is_transient {
            dev.active.as_ref().and_then(|a| {
                if !matches!(a.phase, ActivePhase::Connecting { .. })
                    || a.route_pinned
                    || a.fallback_used
                    || !matches!(a.route_selection, RouteSelection::Automatic)
                {
                    return None;
                }
                let req = AdmissionRequirements::from_steps(a.remaining_steps());
                select_eligible_route(
                    dev,
                    a.permissions,
                    RouteSelection::Automatic,
                    Some(route_id),
                    req,
                )
            })
        } else {
            None
        };

        if let Some(alt_route) = fallback_route {
            if let Some(active) = dev.active.as_mut() {
                active.fallback_used = true;
                active.chosen_route = Some(alt_route);
                active.phase = ActivePhase::Ready {
                    idle_deadline: None,
                };
            }
            self.bump_revision();
            return true;
        }

        let uncertain = dev
            .active
            .as_ref()
            .is_some_and(|a| a.phase.requires_reconciliation_on_abort());
        let mapped_reason = match kind {
            ConnectFailureKind::PermissionDenied => FailureReason::PermissionDenied(reason),
            ConnectFailureKind::AuthFailed => FailureReason::AuthFailed(reason),
            ConnectFailureKind::IdentityMismatch => FailureReason::IdentityMismatch,
            ConnectFailureKind::Transport | ConnectFailureKind::Subscription => {
                FailureReason::Transport(reason)
            }
        };
        self.finish_active_job(
            device_id,
            now_ms,
            TerminalOutcome::Failed {
                reason: mapped_reason,
                outcome_uncertain: uncertain,
                chosen_route: None,
                attempted_routes: Vec::new(),
            },
            effects,
        );
        true
    }

    fn on_write_completed(
        &mut self,
        now_ms: u64,
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
        write_id: WriteId,
        effects: &mut Vec<CoordinatorEffect>,
    ) -> bool {
        if admit_coordinator_event(
            self.devices
                .get(&device_id)
                .map(|d| DeviceEventGate::from_device(d, Some(write_id))),
            EventIdentity::WriteCallback {
                handle,
                generation,
                write_id,
            },
        ) != EventAdmission::AcceptWriteCallback
        {
            return false;
        }
        let progress = {
            let Some(dev) = self.devices.get_mut(&device_id) else {
                return false;
            };
            let Some(active) = dev.active.as_mut() else {
                return false;
            };
            let ActivePhase::RunningDriver {
                driver,
                in_flight_writes,
                ..
            } = &mut active.phase
            else {
                return false;
            };
            let Some(pos) = in_flight_writes.iter().position(|w| w.id == write_id) else {
                return false;
            };
            let Some(removed) = in_flight_writes.remove(pos) else {
                return false;
            };
            driver.on_write_completed(now_ms, removed.kind)
        };
        let _ = self.apply_driver_progress(device_id, now_ms, progress, effects);
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn on_write_failed(
        &mut self,
        now_ms: u64,
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
        write_id: WriteId,
        reason: String,
        effects: &mut Vec<CoordinatorEffect>,
    ) -> bool {
        if admit_coordinator_event(
            self.devices
                .get(&device_id)
                .map(|d| DeviceEventGate::from_device(d, Some(write_id))),
            EventIdentity::WriteCallback {
                handle,
                generation,
                write_id,
            },
        ) != EventAdmission::AcceptWriteCallback
        {
            return false;
        }
        let uncertain = {
            let Some(dev) = self.devices.get(&device_id) else {
                return false;
            };
            let Some(active) = dev.active.as_ref() else {
                return false;
            };
            active.phase.requires_reconciliation_on_abort()
        };
        !self.retire_link_and_finish(
            device_id,
            now_ms,
            TerminalOutcome::Failed {
                reason: FailureReason::Transport(reason),
                outcome_uncertain: uncertain,
                chosen_route: None,
                attempted_routes: Vec::new(),
            },
            effects,
        )
    }

    fn on_notification(
        &mut self,
        now_ms: u64,
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
        frame: &[u8],
        effects: &mut Vec<CoordinatorEffect>,
    ) -> bool {
        if admit_coordinator_event(
            self.devices
                .get(&device_id)
                .map(|d| DeviceEventGate::from_device(d, None)),
            EventIdentity::Notification { handle, generation },
        ) != EventAdmission::AcceptNotification
        {
            return false;
        }
        let progress = {
            let Some(dev) = self.devices.get_mut(&device_id) else {
                return false;
            };
            let Some(active) = dev.active.as_mut() else {
                return false;
            };
            let ActivePhase::RunningDriver { driver, .. } = &mut active.phase else {
                return false;
            };
            driver.on_notification(now_ms, frame)
        };
        self.apply_driver_progress(device_id, now_ms, progress, effects)
    }

    fn on_disconnected(
        &mut self,
        now_ms: u64,
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
        effects: &mut Vec<CoordinatorEffect>,
    ) -> bool {
        let admission = admit_coordinator_event(
            self.devices
                .get(&device_id)
                .map(|d| DeviceEventGate::from_device(d, None)),
            EventIdentity::Disconnected { handle, generation },
        );
        let was_cleaning_up = match admission {
            EventAdmission::AcceptDisconnectCleanup => true,
            EventAdmission::AcceptDisconnectActive => false,
            _ => return false,
        };

        if was_cleaning_up {
            return self.complete_link_cleanup(
                device_id,
                now_ms,
                LinkState::Disconnected,
                true,
                effects,
            );
        }

        let (disc_action, finish_outcome) = {
            let Some(dev) = self.devices.get_mut(&device_id) else {
                return false;
            };
            dev.link = LinkState::Disconnected;
            if let Some(active) = dev.active.as_mut() {
                if let ActivePhase::ReconnectDisconnecting {
                    reboot_deadline,
                    verify_identity,
                    staged_route_id,
                } = active.phase
                {
                    active.phase = ActivePhase::ReconnectConnecting {
                        reboot_deadline,
                        verify_identity,
                        connect_in_flight: false,
                        staged_route_id,
                        retry_at: None,
                    };
                    (decide_disconnect(true, true), None)
                } else {
                    (
                        decide_disconnect(true, false),
                        Some(
                            active
                                .phase
                                .disconnect_outcome("disconnected after END may have committed"),
                        ),
                    )
                }
            } else {
                (decide_disconnect(false, false), None)
            }
        };
        self.bump_revision();
        match disc_action {
            DisconnectAction::AdvanceReconnect => true,
            DisconnectAction::Finish => {
                if let Some(out) = finish_outcome {
                    self.finish_active_job(device_id, now_ms, out, effects);
                }
                true
            }
            DisconnectAction::NoActive => false,
        }
    }

    fn on_ordered_drain_completed(
        &mut self,
        now_ms: u64,
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
        drain_token: DrainToken,
        effects: &mut Vec<CoordinatorEffect>,
    ) -> bool {
        let EventAdmission::AcceptOrderedDrain { route_id } = admit_coordinator_event(
            self.devices
                .get(&device_id)
                .map(|d| DeviceEventGate::from_device(d, None)),
            EventIdentity::OrderedDrainCompleted {
                handle,
                generation,
                drain_token,
            },
        ) else {
            return false;
        };
        self.complete_link_cleanup(
            device_id,
            now_ms,
            LinkState::Connected {
                route_id,
                handle,
                generation,
                auth: AuthSlot::Unauthenticated,
            },
            true,
            effects,
        )
    }

    fn on_receive_path_retired(
        &mut self,
        now_ms: u64,
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
        effects: &mut Vec<CoordinatorEffect>,
    ) -> bool {
        let matches = admit_coordinator_event(
            self.devices
                .get(&device_id)
                .map(|d| DeviceEventGate::from_device(d, None)),
            EventIdentity::ReceivePathRetired { handle, generation },
        ) == EventAdmission::AcceptReceivePathRetired;
        matches
            && self.complete_link_cleanup(device_id, now_ms, LinkState::Disconnected, true, effects)
    }

    fn on_auth_completed(
        &mut self,
        now_ms: u64,
        device_id: DeviceId,
        generation: ConnectionGeneration,
        request_id: AuthRequestId,
        outcome: AuthOutcome,
        effects: &mut Vec<CoordinatorEffect>,
    ) -> bool {
        if admit_coordinator_event(
            self.devices
                .get(&device_id)
                .map(|d| DeviceEventGate::from_device(d, None)),
            EventIdentity::AuthCompleted {
                generation,
                request_id,
            },
        ) != EventAdmission::AcceptAuthCompleted
        {
            return false;
        }
        self.apply_auth_outcome(device_id, now_ms, outcome, effects)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admit_event_rejects_stale_generation_after_handle_reuse() {
        let reused_handle = ConnectionHandle(42);
        let old_gen = ConnectionGeneration(7);
        let new_gen = ConnectionGeneration(8);
        let gate = Some(DeviceEventGate {
            link: LinkIdentity::Connected {
                route_id: RouteId(1),
                handle: reused_handle,
                generation: new_gen,
                authenticating_req: None,
            },
            running_driver: true,
            has_matching_in_flight_write: true,
            route_supports_ordered_drain: false,
            active_is_cleaning_job: false,
        });

        assert_eq!(
            admit_coordinator_event(
                gate,
                EventIdentity::Disconnected {
                    handle: reused_handle,
                    generation: old_gen,
                },
            ),
            EventAdmission::RejectedUnchanged
        );
        assert_eq!(
            admit_coordinator_event(
                gate,
                EventIdentity::Notification {
                    handle: reused_handle,
                    generation: old_gen,
                },
            ),
            EventAdmission::RejectedUnchanged
        );
        assert_eq!(
            admit_coordinator_event(
                gate,
                EventIdentity::WriteCallback {
                    handle: reused_handle,
                    generation: old_gen,
                    write_id: WriteId(1),
                },
            ),
            EventAdmission::RejectedUnchanged
        );
        assert_eq!(
            admit_coordinator_event(
                gate,
                EventIdentity::Disconnected {
                    handle: reused_handle,
                    generation: new_gen,
                },
            ),
            EventAdmission::AcceptDisconnectActive
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn arbitrary_link_identity() -> LinkIdentity {
        let tag: u8 = kani::any();
        kani::assume(tag < 4);
        match tag {
            0 => LinkIdentity::Disconnected,
            1 => LinkIdentity::Connecting {
                route_id: RouteId(kani::any()),
                generation: ConnectionGeneration(kani::any()),
            },
            2 => LinkIdentity::Connected {
                route_id: RouteId(kani::any()),
                handle: ConnectionHandle(kani::any()),
                generation: ConnectionGeneration(kani::any()),
                authenticating_req: if kani::any() {
                    Some(AuthRequestId(kani::any()))
                } else {
                    None
                },
            },
            _ => LinkIdentity::CleaningUp {
                route_id: RouteId(kani::any()),
                handle: if kani::any() {
                    Some(ConnectionHandle(kani::any()))
                } else {
                    None
                },
                generation: ConnectionGeneration(kani::any()),
                ordered_drain: if kani::any() {
                    Some(DrainToken(kani::any()))
                } else {
                    None
                },
            },
        }
    }

    fn arbitrary_event_identity() -> EventIdentity {
        let tag: u8 = kani::any();
        kani::assume(tag < 8);
        match tag {
            0 => EventIdentity::Connected {
                route_id: RouteId(kani::any()),
                handle: ConnectionHandle(kani::any()),
                generation: ConnectionGeneration(kani::any()),
            },
            1 => EventIdentity::ConnectFailed {
                route_id: RouteId(kani::any()),
                generation: ConnectionGeneration(kani::any()),
            },
            2 => EventIdentity::WriteCallback {
                handle: ConnectionHandle(kani::any()),
                generation: ConnectionGeneration(kani::any()),
                write_id: WriteId(kani::any()),
            },
            3 => EventIdentity::Notification {
                handle: ConnectionHandle(kani::any()),
                generation: ConnectionGeneration(kani::any()),
            },
            4 => EventIdentity::Disconnected {
                handle: ConnectionHandle(kani::any()),
                generation: ConnectionGeneration(kani::any()),
            },
            5 => EventIdentity::OrderedDrainCompleted {
                handle: ConnectionHandle(kani::any()),
                generation: ConnectionGeneration(kani::any()),
                drain_token: DrainToken(kani::any()),
            },
            6 => EventIdentity::ReceivePathRetired {
                handle: ConnectionHandle(kani::any()),
                generation: ConnectionGeneration(kani::any()),
            },
            _ => EventIdentity::AuthCompleted {
                generation: ConnectionGeneration(kani::any()),
                request_id: AuthRequestId(kani::any()),
            },
        }
    }

    /// Proves `admit_coordinator_event` (`OD-164`) against an independent specification:
    /// 1. Any unknown/mismatched `device_id` (`gate == None`) leaves owner state & effects unchanged.
    /// 2. Any mismatch in required `route_id`, `handle`, `generation`, in-flight `write_id`,
    ///    `drain_token`, or `request_id` rejects admission without mutating owner state.
    /// 3. Reusing the exact same `ConnectionHandle` with a newer `ConnectionGeneration` rejects
    ///    all stale callbacks from the older generation while admitting matching newer callbacks.
    #[kani::proof]
    fn proof_event_admission_identity_mismatch_unchanged_and_handle_reuse() {
        let device_known: bool = kani::any();
        let raw_gate = DeviceEventGate {
            link: arbitrary_link_identity(),
            running_driver: kani::any(),
            has_matching_in_flight_write: kani::any(),
            route_supports_ordered_drain: kani::any(),
            active_is_cleaning_job: kani::any(),
        };
        let gate = if device_known { Some(raw_gate) } else { None };
        let ev = arbitrary_event_identity();

        let decision = admit_coordinator_event(gate, ev);

        if !device_known {
            assert!(decision == EventAdmission::RejectedUnchanged);
            kani::cover!(true, "unknown_device_rejected_unchanged");
            return;
        }

        // Independent relational specification per event variant.
        match ev {
            EventIdentity::Connected {
                route_id,
                handle,
                generation,
            } => {
                let expect_promote = matches!(
                    raw_gate.link,
                    LinkIdentity::Connecting {
                        route_id: r,
                        generation: g,
                    } if r.0 == route_id.0 && g.0 == generation.0
                );
                let expect_cancelled_late = matches!(
                    raw_gate.link,
                    LinkIdentity::CleaningUp {
                        handle: None,
                        generation: g,
                        ..
                    } if g.0 == generation.0
                );
                let expect_dup_noop = matches!(
                    raw_gate.link,
                    LinkIdentity::Connected {
                        route_id: r,
                        handle: h,
                        generation: g,
                        ..
                    } if r.0 == route_id.0 && h.0 == handle.0 && g.0 == generation.0
                );
                if expect_promote {
                    assert!(decision == EventAdmission::AcceptConnected);
                    kani::cover!(true, "connected_matching_promoted");
                } else if expect_cancelled_late {
                    assert!(decision == EventAdmission::AcceptLateCancelledConnect);
                    kani::cover!(true, "connected_late_cancelled_teardown");
                } else if expect_dup_noop {
                    assert!(decision == EventAdmission::RejectedUnchanged);
                } else {
                    assert!(decision == EventAdmission::RejectConnectedOrphanDisconnect);
                }
            }
            EventIdentity::ConnectFailed {
                route_id,
                generation,
            } => {
                let expect_cancelled = matches!(
                    raw_gate.link,
                    LinkIdentity::CleaningUp {
                        handle: None,
                        generation: g,
                        ..
                    } if g.0 == generation.0
                );
                let expect_fail = matches!(
                    raw_gate.link,
                    LinkIdentity::Connecting {
                        route_id: r,
                        generation: g,
                    } if r.0 == route_id.0 && g.0 == generation.0
                );
                if expect_cancelled {
                    assert!(decision == EventAdmission::AcceptCancelledConnectFailed);
                } else if expect_fail {
                    assert!(decision == EventAdmission::AcceptConnectFailed);
                } else {
                    assert!(decision == EventAdmission::RejectedUnchanged);
                }
            }
            EventIdentity::WriteCallback {
                handle,
                generation,
                write_id: _,
            } => {
                let ok = raw_gate.running_driver
                    && raw_gate.has_matching_in_flight_write
                    && matches!(
                        raw_gate.link,
                        LinkIdentity::Connected {
                            handle: h,
                            generation: g,
                            ..
                        } if h.0 == handle.0 && g.0 == generation.0
                    );
                if ok {
                    assert!(decision == EventAdmission::AcceptWriteCallback);
                    kani::cover!(true, "write_callback_admitted");
                } else {
                    assert!(decision == EventAdmission::RejectedUnchanged);
                }
            }
            EventIdentity::Notification { handle, generation } => {
                let ok = raw_gate.running_driver
                    && matches!(
                        raw_gate.link,
                        LinkIdentity::Connected {
                            handle: h,
                            generation: g,
                            ..
                        } if h.0 == handle.0 && g.0 == generation.0
                    );
                if ok {
                    assert!(decision == EventAdmission::AcceptNotification);
                    kani::cover!(true, "notification_admitted");
                } else {
                    assert!(decision == EventAdmission::RejectedUnchanged);
                }
            }
            EventIdentity::Disconnected { handle, generation } => {
                let ok_clean = matches!(
                    raw_gate.link,
                    LinkIdentity::CleaningUp {
                        handle: Some(h),
                        generation: g,
                        ..
                    } if h.0 == handle.0 && g.0 == generation.0
                );
                let ok_active = matches!(
                    raw_gate.link,
                    LinkIdentity::Connected {
                        handle: h,
                        generation: g,
                        ..
                    } if h.0 == handle.0 && g.0 == generation.0
                );
                if ok_clean {
                    assert!(decision == EventAdmission::AcceptDisconnectCleanup);
                } else if ok_active {
                    assert!(decision == EventAdmission::AcceptDisconnectActive);
                    kani::cover!(true, "disconnect_active_admitted");
                } else {
                    assert!(decision == EventAdmission::RejectedUnchanged);
                }
            }
            EventIdentity::OrderedDrainCompleted {
                handle,
                generation,
                drain_token,
            } => {
                let matched_route = match raw_gate.link {
                    LinkIdentity::CleaningUp {
                        route_id,
                        handle: Some(h),
                        generation: g,
                        ordered_drain: Some(tok),
                    } if h.0 == handle.0
                        && g.0 == generation.0
                        && tok.0 == drain_token.0
                        && raw_gate.route_supports_ordered_drain
                        && raw_gate.active_is_cleaning_job =>
                    {
                        Some(route_id)
                    }
                    _ => None,
                };
                match matched_route {
                    Some(rid) => {
                        assert!(decision == EventAdmission::AcceptOrderedDrain { route_id: rid });
                        kani::cover!(true, "ordered_drain_admitted");
                    }
                    None => {
                        assert!(decision == EventAdmission::RejectedUnchanged);
                    }
                }
            }
            EventIdentity::ReceivePathRetired { handle, generation } => {
                let ok = matches!(
                    raw_gate.link,
                    LinkIdentity::CleaningUp {
                        handle: Some(h),
                        generation: g,
                        ..
                    } if h.0 == handle.0 && g.0 == generation.0
                );
                if ok {
                    assert!(decision == EventAdmission::AcceptReceivePathRetired);
                } else {
                    assert!(decision == EventAdmission::RejectedUnchanged);
                }
            }
            EventIdentity::AuthCompleted {
                generation,
                request_id,
            } => {
                let ok = matches!(
                    raw_gate.link,
                    LinkIdentity::Connected {
                        generation: g,
                        authenticating_req: Some(req),
                        ..
                    } if g.0 == generation.0 && req.0 == request_id.0
                );
                if ok {
                    assert!(decision == EventAdmission::AcceptAuthCompleted);
                    kani::cover!(true, "auth_completed_admitted");
                } else {
                    assert!(decision == EventAdmission::RejectedUnchanged);
                }
            }
        }

        // Explicit handle-reuse proof: same ConnectionHandle reused under newer generation
        // rejects every older-generation callback while admitting the newer generation.
        let reused_handle = ConnectionHandle(kani::any());
        let old_gen_raw: u64 = kani::any();
        let new_gen_raw: u64 = kani::any();
        kani::assume(new_gen_raw > old_gen_raw);
        let old_gen = ConnectionGeneration(old_gen_raw);
        let new_gen = ConnectionGeneration(new_gen_raw);
        let live_gate = Some(DeviceEventGate {
            link: LinkIdentity::Connected {
                route_id: RouteId(1),
                handle: reused_handle,
                generation: new_gen,
                authenticating_req: None,
            },
            running_driver: true,
            has_matching_in_flight_write: true,
            route_supports_ordered_drain: false,
            active_is_cleaning_job: false,
        });
        assert!(
            admit_coordinator_event(
                live_gate,
                EventIdentity::Disconnected {
                    handle: reused_handle,
                    generation: old_gen,
                },
            ) == EventAdmission::RejectedUnchanged
        );
        assert!(
            admit_coordinator_event(
                live_gate,
                EventIdentity::Notification {
                    handle: reused_handle,
                    generation: old_gen,
                },
            ) == EventAdmission::RejectedUnchanged
        );
        assert!(
            admit_coordinator_event(
                live_gate,
                EventIdentity::WriteCallback {
                    handle: reused_handle,
                    generation: old_gen,
                    write_id: WriteId(1),
                },
            ) == EventAdmission::RejectedUnchanged
        );
        assert!(
            admit_coordinator_event(
                live_gate,
                EventIdentity::Disconnected {
                    handle: reused_handle,
                    generation: new_gen,
                },
            ) == EventAdmission::AcceptDisconnectActive
        );
        kani::cover!(true, "handle_reused_with_newer_generation_fenced");
    }
}
