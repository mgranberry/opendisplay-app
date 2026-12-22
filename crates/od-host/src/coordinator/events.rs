//! Transport and authentication event dispatch plus unified link-cleanup completion.

use od_proto::drive_modes::InvalidationReason;

use super::driver::{DriverDeadlineKind, DriverStep, ReadIdentDriver};
use super::ports::{AuthOutcome, Authenticator, Storage};
use super::retirement::{
    decide_cleanup_completion, decide_disconnect, CleanupCompletionAction, CleanupPhaseKind,
    DisconnectAction,
};
use super::routing::{select_eligible_route, AdmissionRequirements};
use super::state::{ActivePhase, AuthSlot, LinkState, RunningStepKind};
use super::types::{
    AuthRequestId, ConnectFailureKind, ConnectionGeneration, ConnectionHandle, DeviceId,
    DrainToken, FailureReason, RouteId, RouteSelection, StepResult, TerminalOutcome, WriteId,
};
use super::{Coordinator, CoordinatorEffect, CoordinatorEvent};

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
        let Some(dev) = self.devices.get_mut(&device_id) else {
            return false;
        };
        match dev.link {
            LinkState::Connecting {
                route_id: r_id,
                generation: g,
            } if r_id == route_id && g == generation => {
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
            LinkState::CleaningUp {
                route_id: r_id,
                handle: None,
                generation: g,
                deadline_ms,
                ordered_drain,
                ref mut permit,
            } if g == generation => {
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
                false
            }
            LinkState::Connected {
                route_id: r_id,
                handle: h,
                generation: g,
                ..
            } if r_id == route_id && h == handle && g == generation => false,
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
        let cleaning_match = self.devices.get(&device_id).is_some_and(|dev| {
            matches!(
                dev.link,
                LinkState::CleaningUp { handle: None, generation: g, .. } if g == generation
            )
        });
        if cleaning_match {
            return self.complete_link_cleanup(
                device_id,
                now_ms,
                LinkState::Disconnected,
                true,
                effects,
            );
        }

        let Some(dev) = self.devices.get_mut(&device_id) else {
            return false;
        };
        let matches = matches!(
            dev.link,
            LinkState::Connecting { route_id: r, generation: g } if r == route_id && g == generation
        );
        if !matches {
            return false;
        }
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
        let progress = {
            let Some(dev) = self.devices.get_mut(&device_id) else {
                return false;
            };
            if !matches!(
                dev.link,
                LinkState::Connected { handle: h, generation: g, .. } if h == handle && g == generation
            ) {
                return false;
            }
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
        let uncertain = {
            let Some(dev) = self.devices.get(&device_id) else {
                return false;
            };
            if !matches!(
                dev.link,
                LinkState::Connected { handle: h, generation: g, .. } if h == handle && g == generation
            ) {
                return false;
            }
            let Some(active) = dev.active.as_ref() else {
                return false;
            };
            let ActivePhase::RunningDriver {
                in_flight_writes, ..
            } = &active.phase
            else {
                return false;
            };
            if !in_flight_writes.iter().any(|w| w.id == write_id) {
                return false;
            }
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
        let progress = {
            let Some(dev) = self.devices.get_mut(&device_id) else {
                return false;
            };
            if !matches!(
                dev.link,
                LinkState::Connected { handle: h, generation: g, .. } if h == handle && g == generation
            ) {
                return false;
            }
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
        let link_kind = self.devices.get(&device_id).and_then(|dev| match dev.link {
            LinkState::CleaningUp {
                handle: Some(h),
                generation: g,
                ..
            } if h == handle && g == generation => Some(true),
            LinkState::Connected {
                handle: h,
                generation: g,
                ..
            } if h == handle && g == generation => Some(false),
            _ => None,
        });
        let Some(was_cleaning_up) = link_kind else {
            return false;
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
        let reuse_route = self.devices.get(&device_id).and_then(|dev| {
            let LinkState::CleaningUp {
                route_id,
                handle: Some(h),
                generation: g,
                ordered_drain: Some(expected_token),
                ..
            } = dev.link
            else {
                return None;
            };
            let supports_drain = dev
                .routes
                .iter()
                .find(|r| r.route_id == route_id)
                .is_some_and(|r| r.capabilities.supports_ordered_drain);
            let is_cleaning_job = dev
                .active
                .as_ref()
                .is_some_and(|a| matches!(a.phase, ActivePhase::CleaningUp(_)));
            // OrderedDrainCompleted reuses the existing link only when retiring a
            // completed/cancelled job with an exact matching DrainToken.
            (h == handle
                && g == generation
                && expected_token == drain_token
                && supports_drain
                && is_cleaning_job)
                .then_some(route_id)
        });
        let Some(route_id) = reuse_route else {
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
        let matches = self.devices.get(&device_id).is_some_and(|dev| {
            matches!(
                dev.link,
                LinkState::CleaningUp { handle: Some(h), generation: g, .. }
                    if h == handle && g == generation
            )
        });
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
        let valid_request = self.devices.get(&device_id).is_some_and(|dev| {
            matches!(
                dev.link,
                LinkState::Connected {
                    generation: g,
                    auth: AuthSlot::Authenticating { request_id: r },
                    ..
                } if g == generation && r == request_id
            )
        });
        if !valid_request {
            return false;
        }
        self.apply_auth_outcome(device_id, now_ms, outcome, effects)
    }
}
