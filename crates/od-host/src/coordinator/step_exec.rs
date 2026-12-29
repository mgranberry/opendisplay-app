//! Protocol step startup, driver polling, Pipe->Direct fallback, and step completion.

use od_proto::direct::TransferCapabilities;
use od_proto::drive_modes::InvalidationReason;
use od_proto::generated::wire_constants as wire;
use sha2::{Digest, Sha256};

use super::config_meta::{
    parse_calibration_summaries, parse_config_device_metadata, parse_drive_mode_summaries,
    parse_gray4_code_map,
};
use super::driver::{
    ConfigWriteDriver, DriverDeadlineKind, DriverProgress, DriverStep, ReadIdentDriver,
    UploadPreparedPayload,
};
use super::ports::{RecoveryObligation, Storage, StorageKey};
use super::routing::AdmissionRequirements;
use super::state::{
    ActivePhase, AuthSlot, DeviceState, IdentityConflict, InFlightWrite, LinkState, RunningStepKind,
};
use super::step_plan;
use super::types::{
    CompoundStep, ConnectionGeneration, ConnectionHandle, CoordinatorConfig, CoordinatorEffect,
    DeviceId, FailureReason, JobProgress, RouteId, RouteKind, RouteSnapshot, StepResult,
    TerminalOutcome, DEFAULT_ROUTE_MAX_PAYLOAD,
};
use super::{Coordinator, StageOutcome};

enum StepStartAction {
    AlreadyRunning,
    StartedDriver,
    PauseForNextStep,
    DisconnectForReconnect(ConnectionHandle, ConnectionGeneration),
    Fail(FailureReason, bool),
    NotConnected,
}

fn is_destructive_image_start(frame: &[u8]) -> bool {
    if frame.len() < 2 {
        return false;
    }
    let opcode = u32::from(u16::from_be_bytes([frame[0], frame[1]]));
    matches!(
        opcode,
        wire::CMD_DIRECT_WRITE_START
            | wire::CMD_PARTIAL_WRITE_START
            | wire::CMD_PIPE_WRITE_START
            | wire::CMD_DRIVE_WRITE_START
    )
}

fn perform_direct_fallback(
    dev: &mut DeviceState,
    config: &CoordinatorConfig,
    now_ms: u64,
) -> Result<(), (FailureReason, bool)> {
    let partial_state = dev.partial_state;
    let supports_fast_refresh = dev.supports_fast_refresh_effective();
    let active_drive_mode = dev
        .active
        .as_ref()
        .and_then(|a| a.steps.get(a.step_index))
        .and_then(|s| match s {
            CompoundStep::UploadImage(spec) => spec.drive_mode,
            _ => None,
        });
    let effective_caps = dev.effective_upload_capabilities(active_drive_mode);
    let active = dev.active.as_mut().ok_or_else(|| {
        (
            FailureReason::Protocol("missing active job for direct fallback".into()),
            false,
        )
    })?;
    let max_payload = active
        .chosen_route
        .and_then(|rid| dev.routes.iter().find(|r| r.route_id == rid))
        .map_or(DEFAULT_ROUTE_MAX_PAYLOAD, |r| r.capabilities.max_payload);
    let prev_phase = core::mem::replace(
        &mut active.phase,
        ActivePhase::Ready {
            idle_deadline: None,
        },
    );
    let ActivePhase::RunningDriver {
        kind: step_kind,
        driver: old_driver,
        fallback_permit,
        ..
    } = prev_phase
    else {
        active.phase = prev_phase;
        return Err((
            FailureReason::Protocol("direct fallback outside RunningDriver phase".into()),
            false,
        ));
    };
    let outcome_uncertain = old_driver.is_outcome_uncertain();
    let Some(permit) = fallback_permit else {
        return Err((
            FailureReason::Protocol("fallback permit already consumed or unavailable".into()),
            outcome_uncertain,
        ));
    };
    let receipt = permit
        .consume(
            step_plan::FallbackTrigger::DrivePipeUnsupported,
            outcome_uncertain,
        )
        .map_err(|rej| {
            let uncertain = matches!(rej, step_plan::FallbackRejected::OutcomeUncertain);
            (
                FailureReason::Protocol(format!("direct fallback rejected: {rej:?}")),
                uncertain,
            )
        })?;
    let Some(payload) = old_driver.into_upload_fallback_payload() else {
        return Err((
            FailureReason::Protocol("direct fallback on non-upload driver".into()),
            false,
        ));
    };
    let uncompressed_size = match &payload {
        UploadPreparedPayload::Fallback {
            raw_bytes: Some(raw),
            ..
        } => u32::try_from(raw.len())
            .map_err(|_| (FailureReason::Protocol("image exceeds u32".into()), false))?,
        _ => {
            return Err((
                FailureReason::Protocol("missing raw payload for direct fallback".into()),
                false,
            ));
        }
    };
    let Some(CompoundStep::UploadImage(spec)) = active.steps.get(active.step_index) else {
        return Err((
            FailureReason::Protocol("direct fallback on non-upload step".into()),
            false,
        ));
    };
    dev.drive_pipe_confirmed = false;
    let input = step_plan::upload_plan_input_from_spec(
        active.job_id.0,
        now_ms,
        config,
        max_payload,
        effective_caps,
        supports_fast_refresh,
        true,
        partial_state,
        spec,
        uncompressed_size,
    );
    let fb_plan = step_plan::plan_fallback_upload(receipt, &input)
        .map_err(|e| (e.into_failure_reason(), false))?;
    let (drv, next_permit) =
        step_plan::prepare_upload_driver(fb_plan, payload, config).map_err(|r| (r, false))?;
    active.phase = ActivePhase::running_driver_with_fallback(step_kind, drv, next_permit);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_config_read_state<S: Storage>(
    dev: &mut DeviceState,
    storage: &mut S,
    storage_key: &StorageKey,
    raw_config: &[u8],
    capabilities: Option<od_proto::drive_modes::DriveModeCapabilities>,
    config_panel: Option<(u16, u16)>,
    config_transfer_caps: Option<TransferCapabilities>,
    is_reconcile_step: bool,
) {
    if raw_config.is_empty() {
        dev.drive_caps = None;
        dev.drive_modes.clear();
        dev.calibrations.clear();
        dev.gray4_code_map = None;
        dev.config_metadata = None;
        dev.config_hash = None;
        dev.drive_pipe_confirmed = false;
        dev.transfer_caps = super::state::DEFAULT_TRANSFER_CAPS;
        dev.partial_state
            .invalidate(InvalidationReason::DeviceChanged);
        storage.save_partial_state(storage_key, dev.partial_state);
        return;
    }

    let mut next_tc = config_transfer_caps.unwrap_or(super::state::DEFAULT_TRANSFER_CAPS);
    dev.config_metadata = parse_config_device_metadata(raw_config);
    dev.config_hash = Some(Sha256::digest(raw_config).into());
    if let Some(caps) = capabilities {
        dev.drive_caps = Some(caps);
        dev.drive_modes = parse_drive_mode_summaries(raw_config, caps.color_scheme());
        dev.calibrations = parse_calibration_summaries(raw_config);
        dev.gray4_code_map = parse_gray4_code_map(raw_config);
        dev.drive_pipe_confirmed = false;
    } else {
        dev.drive_caps = None;
        dev.drive_modes.clear();
        dev.calibrations.clear();
        dev.gray4_code_map = None;
        dev.drive_pipe_confirmed = false;
        next_tc.supports_partial = false;
        dev.partial_state
            .invalidate(InvalidationReason::DeviceChanged);
        storage.save_partial_state(storage_key, dev.partial_state);
    }
    dev.transfer_caps = next_tc;
    if config_panel.is_some() && dev.apply_identity_observation(None, config_panel) {
        for r in &mut dev.routes {
            r.verified = false;
        }
    }
    if is_reconcile_step && capabilities.is_some() {
        dev.needs_config_reconciliation = false;
        storage.clear_recovery_obligation(storage_key, RecoveryObligation::ValidateConfiguration);
    }
}

fn apply_ident_read_state<S: Storage>(
    dev: &mut DeviceState,
    storage: &mut S,
    storage_key: &StorageKey,
    target: od_proto::identity::FirmwareTarget,
    panel: Option<(u16, u16)>,
    verifying_reconnect: Option<Option<RouteId>>,
) -> (bool, Option<(RouteId, RouteKind)>) {
    let IdentityConflict {
        target_differs,
        panel_differs,
    } = dev.identity_conflicts(Some(target), panel);
    let Some(staged_rid) = verifying_reconnect else {
        if dev.apply_identity_observation(Some(target), panel) {
            for r in &mut dev.routes {
                r.verified = false;
            }
        }
        return (false, None);
    };

    if panel.is_none() || target_differs || panel_differs {
        return (true, None);
    }
    let _ = dev.apply_identity_observation(Some(target), panel);
    dev.partial_state.invalidate(InvalidationReason::Reboot);
    storage.save_partial_state(storage_key, dev.partial_state);

    let mut verified_alias_to_save = None;
    if let Some(rid) = staged_rid {
        let can_verify =
            dev.hw_confirmed_routes.contains(&rid) && dev.provisional_conflicts.is_empty();
        if can_verify {
            if let Some(r) = dev.routes.iter_mut().find(|r| r.route_id == rid) {
                r.verified = true;
                verified_alias_to_save = Some((rid, r.kind.clone()));
            }
        }
    }
    let chosen_verified = dev
        .active
        .as_ref()
        .and_then(|a| a.chosen_route)
        .and_then(|rid| dev.routes.iter().find(|r| r.route_id == rid))
        .is_some_and(|r| r.verified);
    let tail_mutates = dev.active.as_ref().is_some_and(|a| {
        a.steps
            .get(a.step_index + 1..)
            .unwrap_or(&[])
            .iter()
            .any(CompoundStep::is_mutating)
    });
    (!chosen_verified && tail_mutates, verified_alias_to_save)
}

impl<S: Storage> Coordinator<S> {
    pub(super) fn start_current_step(
        &mut self,
        device_id: DeviceId,
        now_ms: u64,
        effects: &mut Vec<CoordinatorEffect>,
    ) -> StageOutcome {
        let (action, route_added) = self.prepare_current_step_action(device_id, now_ms);
        if route_added {
            self.bump_revision();
        }
        match action {
            StepStartAction::AlreadyRunning => StageOutcome::Proceed,
            StepStartAction::NotConnected => StageOutcome::Yield,
            StepStartAction::StartedDriver => {
                self.publish_stage(device_id);
                StageOutcome::Proceed
            }
            StepStartAction::PauseForNextStep => {
                self.publish_stage(device_id);
                StageOutcome::Yield
            }
            StepStartAction::DisconnectForReconnect(handle, generation) => {
                self.publish_stage(device_id);
                effects.push(CoordinatorEffect::Disconnect {
                    device_id,
                    handle,
                    generation,
                });
                StageOutcome::Yield
            }
            StepStartAction::Fail(reason, uncertain) => {
                if self.retire_link_and_finish(
                    device_id,
                    now_ms,
                    TerminalOutcome::Failed {
                        reason,
                        outcome_uncertain: uncertain,
                        chosen_route: None,
                        attempted_routes: Vec::new(),
                    },
                    effects,
                ) {
                    StageOutcome::Yield
                } else {
                    StageOutcome::JobFinished
                }
            }
        }
    }

    fn prepare_current_step_action(
        &mut self,
        device_id: DeviceId,
        now_ms: u64,
    ) -> (StepStartAction, bool) {
        let Some(dev) = self.devices.get_mut(&device_id) else {
            return (StepStartAction::NotConnected, false);
        };
        let supports_fast_refresh = dev.supports_fast_refresh_effective();
        let active_drive_mode = dev
            .active
            .as_ref()
            .and_then(|a| a.steps.get(a.step_index))
            .and_then(|s| match s {
                CompoundStep::UploadImage(spec) => spec.drive_mode,
                _ => None,
            });
        let effective_caps = dev.effective_upload_capabilities(active_drive_mode);
        let Some(active) = dev.active.as_mut() else {
            return (StepStartAction::NotConnected, false);
        };
        if matches!(active.phase, ActivePhase::RunningDriver { .. }) {
            return (StepStartAction::AlreadyRunning, false);
        }
        if active.step_index >= active.steps.len() {
            return (StepStartAction::NotConnected, false);
        }

        let max_payload = active
            .chosen_route
            .and_then(|rid| dev.routes.iter().find(|r| r.route_id == rid))
            .map_or(DEFAULT_ROUTE_MAX_PAYLOAD, |r| r.capabilities.max_payload);
        let drive_pipe_unsupported = !dev.drive_pipe_confirmed;
        let partial_state = dev.partial_state;
        let LinkState::Connected {
            handle, generation, ..
        } = dev.link
        else {
            return (StepStartAction::NotConnected, false);
        };

        let uncertain_so_far = active.phase.requires_reconciliation_on_abort();
        let step_idx = active.step_index;
        let is_reconcile = active.is_reconcile;
        let remaining_req = AdmissionRequirements::from_steps(active.remaining_steps());
        let mut route_added = false;

        let action = match &mut active.steps[step_idx] {
            CompoundStep::ReadConfig => {
                let purpose = if is_reconcile {
                    step_plan::ConfigReadPurpose::Reconcile
                } else {
                    step_plan::ConfigReadPurpose::Normal
                };
                let plan = step_plan::plan_config_read(
                    purpose,
                    now_ms,
                    self.config.upload_inactivity_timeout_ms,
                    self.config.recovery_timeout_ms,
                    max_payload,
                );
                match step_plan::prepare_config_read(
                    &plan,
                    now_ms,
                    self.config.max_pending_early_notifications,
                ) {
                    Ok((kind, drv)) => {
                        active.phase = ActivePhase::running_driver(kind, drv);
                        StepStartAction::StartedDriver
                    }
                    Err(r) => StepStartAction::Fail(r, uncertain_so_far || plan.abort_uncertain),
                }
            }
            CompoundStep::WriteConfig(config) => match ConfigWriteDriver::start(
                now_ms,
                self.config.upload_inactivity_timeout_ms,
                max_payload,
                self.config.max_pending_early_notifications,
                DriverDeadlineKind::UploadInactivity,
                config.clone(),
            ) {
                Ok(drv) => {
                    active.phase = ActivePhase::running_driver(
                        RunningStepKind::Normal,
                        DriverStep::ConfigWrite(Box::new(drv)),
                    );
                    StepStartAction::StartedDriver
                }
                Err(r) => StepStartAction::Fail(r, uncertain_so_far),
            },
            CompoundStep::ReadIdent => match ReadIdentDriver::start(
                now_ms,
                self.config.upload_inactivity_timeout_ms,
                max_payload,
                self.config.max_pending_early_notifications,
                DriverDeadlineKind::UploadInactivity,
            ) {
                Ok(drv) => {
                    active.phase = ActivePhase::running_driver(
                        RunningStepKind::Normal,
                        DriverStep::ReadIdent(Box::new(drv)),
                    );
                    StepStartAction::StartedDriver
                }
                Err(r) => StepStartAction::Fail(r, uncertain_so_far),
            },
            CompoundStep::UploadImage(spec) => {
                let Ok(uncompressed_size) = u32::try_from(spec.frame_bytes.len()) else {
                    return (
                        StepStartAction::Fail(
                            FailureReason::Protocol("image exceeds u32".into()),
                            uncertain_so_far,
                        ),
                        false,
                    );
                };
                let input = step_plan::upload_plan_input_from_spec(
                    active.job_id.0,
                    now_ms,
                    &self.config,
                    max_payload,
                    effective_caps,
                    supports_fast_refresh,
                    drive_pipe_unsupported,
                    partial_state,
                    spec,
                    uncompressed_size,
                );
                let plan = match step_plan::plan_upload_attempt(&input) {
                    Ok(p) => p,
                    Err(err) => {
                        return (
                            StepStartAction::Fail(err.into_failure_reason(), uncertain_so_far),
                            false,
                        );
                    }
                };
                let payload = UploadPreparedPayload::Fresh(core::mem::take(&mut spec.frame_bytes));
                match step_plan::prepare_upload_driver(plan, payload, &self.config) {
                    Ok((drv, fallback_permit)) => {
                        active.phase = ActivePhase::running_driver_with_fallback(
                            RunningStepKind::Normal,
                            drv,
                            fallback_permit,
                        );
                        StepStartAction::StartedDriver
                    }
                    Err(r) => StepStartAction::Fail(r, uncertain_so_far),
                }
            }
            CompoundStep::AwaitNextStep => {
                active.phase = ActivePhase::AwaitingNextStep {
                    idle_deadline: now_ms.saturating_add(self.config.reservation_idle_timeout_ms),
                };
                StepStartAction::PauseForNextStep
            }
            CompoundStep::VerifyOrRecover { label } => {
                let plan = step_plan::plan_config_read(
                    step_plan::ConfigReadPurpose::VerifyOrRecover {
                        label: label.clone(),
                    },
                    now_ms,
                    self.config.upload_inactivity_timeout_ms,
                    self.config.recovery_timeout_ms,
                    max_payload,
                );
                match step_plan::prepare_config_read(
                    &plan,
                    now_ms,
                    self.config.max_pending_early_notifications,
                ) {
                    Ok((kind, drv)) => {
                        active.phase = ActivePhase::running_driver(kind, drv);
                        StepStartAction::StartedDriver
                    }
                    Err(r) => StepStartAction::Fail(r, uncertain_so_far || plan.abort_uncertain),
                }
            }
            CompoundStep::PlannedReconnect {
                new_route,
                verify_identity,
            } => {
                let route_owner = new_route
                    .as_ref()
                    .and_then(|kind| self.registry.lookup_by_route(kind));
                let existing_route = new_route
                    .as_ref()
                    .and_then(|kind| dev.routes.iter().find(|r| &r.kind == kind).cloned());
                let plan = match step_plan::plan_reconnect_step(
                    device_id,
                    new_route.clone(),
                    route_owner,
                    existing_route,
                    active.permissions,
                    remaining_req.requires_encryption,
                    *verify_identity,
                    now_ms,
                    self.config.reboot_timeout_ms,
                ) {
                    Ok(p) => p,
                    Err(err) => {
                        return (
                            StepStartAction::Fail(err.into_failure_reason(), uncertain_so_far),
                            false,
                        );
                    }
                };
                let mut staged_route_id = None;
                match plan.route_decision {
                    step_plan::ReconnectRouteDecision::KeepCurrent => {}
                    step_plan::ReconnectRouteDecision::UseExisting(route_id) => {
                        active.chosen_route = Some(route_id);
                    }
                    step_plan::ReconnectRouteDecision::StageNew(preview) => {
                        let Some(new_id) = self.registry.alloc_route_id() else {
                            return (
                                StepStartAction::Fail(
                                    FailureReason::Protocol("route id counter exhausted".into()),
                                    uncertain_so_far,
                                ),
                                false,
                            );
                        };
                        let entry = RouteSnapshot {
                            route_id: new_id,
                            ..preview
                        };
                        self.registry.bind_route(entry.kind.clone(), device_id);
                        dev.routes.push(entry);
                        route_added = true;
                        staged_route_id = Some(new_id);
                        active.chosen_route = Some(new_id);
                        active.staged_route_id = Some(new_id);
                    }
                }
                active.phase = ActivePhase::ReconnectDisconnecting {
                    reboot_deadline: plan.reboot_deadline_ms,
                    verify_identity: plan.verify_identity,
                    staged_route_id,
                };
                StepStartAction::DisconnectForReconnect(handle, generation)
            }
        };
        (action, route_added)
    }

    pub(super) fn poll_active_driver(
        &mut self,
        device_id: DeviceId,
        now_ms: u64,
        effects: &mut Vec<CoordinatorEffect>,
    ) -> bool {
        let Some((handle, generation)) = self.devices.get(&device_id).and_then(|d| match d.link {
            LinkState::Connected {
                handle, generation, ..
            } => Some((handle, generation)),
            _ => None,
        }) else {
            return false;
        };

        let poll = {
            let Some(active) = self
                .devices
                .get_mut(&device_id)
                .and_then(|d| d.active.as_mut())
            else {
                return false;
            };
            let ActivePhase::RunningDriver {
                driver,
                in_flight_writes,
                ..
            } = &mut active.phase
            else {
                return true;
            };
            let max_slots = driver.max_concurrent_writes(self.config.max_concurrent_pipe_writes);
            let available_slots = max_slots.saturating_sub(in_flight_writes.len());
            driver.poll(now_ms, available_slots)
        };

        let mut write_ids = Vec::with_capacity(poll.transmits.len());
        for _ in 0..poll.transmits.len() {
            match self.alloc_write_id() {
                Ok(id) => write_ids.push(id),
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
                    return false;
                }
            }
        }
        let write_dl = now_ms.saturating_add(self.config.write_timeout_ms);
        let mut emitted_image_start = false;
        if let Some(active) = self
            .devices
            .get_mut(&device_id)
            .and_then(|d| d.active.as_mut())
        {
            if !poll.transmits.is_empty() {
                active.route_pinned = true;
            }
            if let ActivePhase::RunningDriver {
                driver,
                in_flight_writes,
                driver_deadline,
                ..
            } = &mut active.phase
            {
                let is_image_upload = matches!(driver, DriverStep::ImageUpload(_));
                *driver_deadline = poll.next_deadline;
                for (write_id, tx) in write_ids.into_iter().zip(poll.transmits) {
                    if is_image_upload && is_destructive_image_start(&tx.frame) {
                        emitted_image_start = true;
                    }
                    in_flight_writes.push_back(InFlightWrite {
                        id: write_id,
                        deadline_ms: write_dl,
                        kind: tx.kind,
                    });
                    effects.push(CoordinatorEffect::Transmit {
                        device_id,
                        handle,
                        generation,
                        write_id,
                        frame: tx.frame,
                    });
                }
            }
        }
        if emitted_image_start {
            let storage_key = self.storage_key_for(device_id);
            if let Some(dev) = self.devices.get_mut(&device_id) {
                if dev.partial_state.displayed_etag().is_some() {
                    dev.partial_state
                        .invalidate(InvalidationReason::DeviceChanged);
                    self.storage
                        .save_partial_state(&storage_key, dev.partial_state);
                }
            }
        }

        self.apply_driver_progress(device_id, now_ms, poll.progress, effects)
    }

    pub(super) fn apply_driver_progress(
        &mut self,
        device_id: DeviceId,
        now_ms: u64,
        progress: DriverProgress,
        effects: &mut Vec<CoordinatorEffect>,
    ) -> bool {
        match progress {
            DriverProgress::None => false,
            DriverProgress::NeedsPoll => true,
            DriverProgress::FallbackToDirect => {
                let fallback_res = self
                    .devices
                    .get_mut(&device_id)
                    .map(|dev| perform_direct_fallback(dev, &self.config, now_ms));
                match fallback_res {
                    Some(Ok(())) => true,
                    Some(Err((reason, outcome_uncertain))) => {
                        let _ = self.retire_link_and_finish(
                            device_id,
                            now_ms,
                            TerminalOutcome::Failed {
                                reason,
                                outcome_uncertain,
                                chosen_route: None,
                                attempted_routes: Vec::new(),
                            },
                            effects,
                        );
                        false
                    }
                    None => false,
                }
            }
            DriverProgress::AcceptedProgress {
                sent,
                acknowledged,
                total,
                units,
                retries,
                awaiting_refresh,
                compression_downgraded,
            } => {
                let maybe_prog = self.devices.get_mut(&device_id).and_then(|dev| {
                    if compression_downgraded {
                        dev.transfer_caps.supports_compression = false;
                    }
                    let active = dev.active.as_mut()?;
                    if let ActivePhase::RunningDriver {
                        awaiting_refresh: ar,
                        ..
                    } = &mut active.phase
                    {
                        if awaiting_refresh {
                            *ar = true;
                        }
                    }
                    Some((active.job_id, active.phase.stage(), active.chosen_route))
                });
                if compression_downgraded {
                    self.bump_revision();
                }
                if let Some((job_id, stage, chosen_route)) = maybe_prog {
                    self.progress.publish(JobProgress {
                        job_id,
                        stage,
                        sent,
                        acknowledged,
                        total,
                        units,
                        retries,
                        chosen_route,
                    });
                }
                true
            }
            DriverProgress::Completed(step_res) => {
                self.complete_driver_step(device_id, now_ms, step_res, None, None, effects)
            }
            DriverProgress::CompletedConfig {
                result,
                panel,
                transfer_caps,
            } => {
                self.complete_driver_step(device_id, now_ms, result, panel, transfer_caps, effects)
            }
            DriverProgress::Failed {
                reason,
                outcome_uncertain,
            } => {
                let storage_key = self.storage_key_for(device_id);
                let active_rec_u = self
                    .devices
                    .get(&device_id)
                    .and_then(|d| d.active.as_ref())
                    .is_some_and(|a| a.phase.requires_reconciliation_on_abort());
                if let Some(dev) = self.devices.get_mut(&device_id) {
                    if matches!(reason, FailureReason::AuthFailed(_)) {
                        if let LinkState::Connected { auth, .. } = &mut dev.link {
                            *auth = AuthSlot::Unauthenticated;
                        }
                    }
                    if matches!(reason, FailureReason::StaleEtag) {
                        dev.partial_state.invalidate(InvalidationReason::StaleEtag);
                        self.storage
                            .save_partial_state(&storage_key, dev.partial_state);
                    }
                }
                let _ = self.retire_link_and_finish(
                    device_id,
                    now_ms,
                    TerminalOutcome::Failed {
                        reason,
                        outcome_uncertain: outcome_uncertain || active_rec_u,
                        chosen_route: None,
                        attempted_routes: Vec::new(),
                    },
                    effects,
                );
                false
            }
            DriverProgress::TimedOut {
                phase,
                outcome_uncertain,
            } => {
                let outcome = self
                    .devices
                    .get(&device_id)
                    .and_then(|d| d.active.as_ref())
                    .map_or(
                        TerminalOutcome::TimedOut {
                            phase,
                            outcome_uncertain,
                            chosen_route: None,
                            attempted_routes: Vec::new(),
                        },
                        |a| a.phase.timeout_outcome(phase, outcome_uncertain),
                    );
                let _ = self.retire_link_and_finish(device_id, now_ms, outcome, effects);
                false
            }
            DriverProgress::Disconnected { outcome_uncertain } => {
                let outcome = if outcome_uncertain {
                    TerminalOutcome::UnknownDeviceOutcome {
                        reason: "disconnected after END".into(),
                        chosen_route: None,
                        attempted_routes: Vec::new(),
                    }
                } else {
                    self.devices
                        .get(&device_id)
                        .and_then(|d| d.active.as_ref())
                        .map_or(
                            TerminalOutcome::Disconnected {
                                outcome_uncertain: false,
                                chosen_route: None,
                                attempted_routes: Vec::new(),
                            },
                            |a| a.phase.disconnect_outcome("disconnected after END"),
                        )
                };
                let _ = self.retire_link_and_finish(device_id, now_ms, outcome, effects);
                false
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn complete_driver_step(
        &mut self,
        device_id: DeviceId,
        now_ms: u64,
        step_res: StepResult,
        config_panel: Option<(u16, u16)>,
        config_transfer_caps: Option<TransferCapabilities>,
        effects: &mut Vec<CoordinatorEffect>,
    ) -> bool {
        match self.apply_completed_step_state(
            device_id,
            &step_res,
            config_panel,
            config_transfer_caps,
        ) {
            Ok(true) => {
                self.advance_completed_step(device_id, now_ms, step_res);
                true
            }
            Ok(false) => false,
            Err(reason) => {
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
                false
            }
        }
    }

    fn apply_completed_step_state(
        &mut self,
        device_id: DeviceId,
        step_res: &StepResult,
        config_panel: Option<(u16, u16)>,
        config_transfer_caps: Option<TransferCapabilities>,
    ) -> Result<bool, FailureReason> {
        let storage_key = self.storage_key_for(device_id);
        let mut reconnect_mismatch = false;
        let mut verified_alias_to_save: Option<(RouteId, RouteKind)> = None;
        {
            let Some(dev) = self.devices.get_mut(&device_id) else {
                return Ok(false);
            };
            let step_kind = dev.active.as_ref().and_then(|a| match &a.phase {
                ActivePhase::RunningDriver { kind, .. } => Some(kind.clone()),
                _ => None,
            });
            let verifying_reconnect = match &step_kind {
                Some(RunningStepKind::ReconnectIdentityVerify {
                    staged_route_id, ..
                }) => Some(*staged_route_id),
                _ => None,
            };
            let is_reconcile_step = matches!(step_kind, Some(RunningStepKind::Reconcile));
            match step_res {
                StepResult::ConfigRead {
                    raw_config,
                    capabilities,
                } => apply_config_read_state(
                    dev,
                    &mut self.storage,
                    &storage_key,
                    raw_config,
                    *capabilities,
                    config_panel,
                    config_transfer_caps,
                    is_reconcile_step,
                ),
                StepResult::IdentRead { target, panel, .. } => {
                    let (mismatch, alias) = apply_ident_read_state(
                        dev,
                        &mut self.storage,
                        &storage_key,
                        *target,
                        *panel,
                        verifying_reconnect,
                    );
                    reconnect_mismatch = mismatch;
                    verified_alias_to_save = alias;
                }
                StepResult::ImageUploaded {
                    etag, is_partial, ..
                } => {
                    if *is_partial {
                        if let Some(e) = *etag {
                            dev.partial_state.record_partial_commit(e);
                        }
                    } else {
                        dev.partial_state.record_full_refresh(*etag);
                        dev.needs_display_baseline = false;
                        self.storage.clear_recovery_obligation(
                            &storage_key,
                            RecoveryObligation::ConfirmDisplayBaseline,
                        );
                    }
                    self.storage
                        .save_partial_state(&storage_key, dev.partial_state);
                }
                _ => {}
            }
        }
        if let Some((rid, kind)) = verified_alias_to_save {
            self.storage.save_verified_alias(&storage_key, rid, kind);
        }
        if reconnect_mismatch {
            return Err(FailureReason::IdentityMismatch);
        }
        Ok(true)
    }

    fn advance_completed_step(&mut self, device_id: DeviceId, now_ms: u64, step_res: StepResult) {
        if let Some(active) = self
            .devices
            .get_mut(&device_id)
            .and_then(|d| d.active.as_mut())
        {
            let prev_phase = core::mem::replace(
                &mut active.phase,
                ActivePhase::Ready {
                    idle_deadline: Some(
                        now_ms.saturating_add(self.config.reservation_idle_timeout_ms),
                    ),
                },
            );
            let completed = match prev_phase {
                ActivePhase::RunningDriver { kind, .. } => {
                    if matches!(kind, RunningStepKind::ReconnectIdentityVerify { .. }) {
                        active.staged_route_id = None;
                    }
                    step_plan::classify_completed_step_result(&kind, active.chosen_route, step_res)
                }
                _ => Some(step_res),
            };
            if let Some(res) = completed {
                active.step_results.push(res);
            }
            active.step_index += 1;
        }
        self.bump_revision();
    }
}
