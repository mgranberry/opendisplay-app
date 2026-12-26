//! Job admission, submission, compound-step resumption, cancellation, and dequeuing.

use super::cache::CacheLookup;
use super::ports::Storage;
use super::retirement;
use super::routing::{validate_admission, AdmissionRequirements};
use super::state::{ActiveJob, ActivePhase, CleanupOutcome, DeviceState, QueuedJob};
use super::turn::EffectBatch;
use super::types::{
    CallerId, CallerPermissions, CancelError, CompoundStep, CoordinatorConfig, CoordinatorEffect,
    DeviceId, JobId, JobSpec, RejectReason, ResumeStepError, RouteSelection, TerminalOutcome,
};
use super::Coordinator;

fn validate_compound_step(
    config: &CoordinatorConfig,
    step: &CompoundStep,
) -> Result<(), RejectReason> {
    if let CompoundStep::UploadImage(upload) = step {
        upload.validate()?;
    }
    if let CompoundStep::VerifyOrRecover { label } = step {
        if label.len() > config.max_metadata_string_bytes {
            return Err(RejectReason::InvalidSpec);
        }
    }
    if let CompoundStep::PlannedReconnect {
        new_route: Some(rk),
        ..
    } = step
    {
        if rk.metadata_bytes() > config.max_metadata_string_bytes {
            return Err(RejectReason::InvalidSpec);
        }
    }
    if matches!(
        step,
        CompoundStep::PlannedReconnect {
            new_route: Some(_),
            verify_identity: false
        }
    ) {
        return Err(RejectReason::InvalidSpec);
    }
    Ok(())
}

fn validate_resume_replacement(
    config: &CoordinatorConfig,
    dev: &DeviceState,
    active: &ActiveJob,
    global_retained_bytes: usize,
    step: &CompoundStep,
) -> Result<usize, ResumeStepError> {
    if matches!(step, CompoundStep::AwaitNextStep) {
        return Err(ResumeStepError::Rejected(RejectReason::InvalidSpec));
    }
    validate_compound_step(config, step).map_err(ResumeStepError::Rejected)?;

    let tail = active.steps.get(active.step_index + 1..).unwrap_or(&[]);
    let req = AdmissionRequirements::from_replacement_and_tail(step, tail);
    validate_admission(
        dev,
        active.permissions,
        active.effective_route_selection(),
        req,
    )
    .map_err(ResumeStepError::Rejected)?;

    let old_bytes = active
        .steps
        .get(active.step_index)
        .map_or(0, CompoundStep::retained_bytes);
    let new_active = active
        .retained_bytes
        .saturating_sub(old_bytes)
        .checked_add(step.retained_bytes())
        .ok_or(ResumeStepError::Rejected(RejectReason::InvalidSpec))?;
    let new_dev = dev
        .retained_bytes()
        .saturating_sub(active.retained_bytes)
        .checked_add(new_active)
        .ok_or(ResumeStepError::Rejected(RejectReason::InvalidSpec))?;
    if new_dev > config.max_retained_bytes_per_device {
        return Err(ResumeStepError::Rejected(RejectReason::DeviceBytesExceeded));
    }
    let new_global = global_retained_bytes
        .saturating_sub(active.retained_bytes)
        .checked_add(new_active)
        .ok_or(ResumeStepError::Rejected(RejectReason::InvalidSpec))?;
    if new_global > config.max_global_retained_bytes {
        return Err(ResumeStepError::Rejected(RejectReason::GlobalBytesExceeded));
    }
    Ok(new_active)
}

impl<S: Storage> Coordinator<S> {
    /// Resume a compound job paused at [`CompoundStep::AwaitNextStep`], enforcing the same
    /// admission, route-capability, and byte-limit invariants as [`Self::submit_job`].
    pub fn resume_compound_step(
        &mut self,
        now_ms: u64,
        caller: &CallerId,
        job_id: JobId,
        next_step: Option<CompoundStep>,
    ) -> Result<(), ResumeStepError> {
        let now_ms = self.observe_now(now_ms);
        let dev_id = self.locate_resumable_device(now_ms, caller, job_id)?;

        let expired_awaiting = {
            let Some(active) = self.devices.get(&dev_id).and_then(|d| d.active.as_ref()) else {
                return Err(ResumeStepError::NotFound);
            };
            if &active.caller != caller {
                return Err(ResumeStepError::Unauthorized);
            }
            match active.phase {
                ActivePhase::AwaitingNextStep { idle_deadline } => now_ms >= idle_deadline,
                _ => return Err(ResumeStepError::NotAwaitingStep),
            }
        };

        if expired_awaiting {
            let mut batch = EffectBatch::empty();
            let _ = self.poll_timers_internal(now_ms, batch.as_mut_vec());
            self.housekeeping_effects.extend(batch.into_vec());
            self.check_invariants_if_debug();
            return Err(ResumeStepError::Expired);
        }

        let validated_bytes = if let Some(ref step) = next_step {
            let global_bytes = self.global_retained_bytes();
            let Some(dev) = self.devices.get(&dev_id) else {
                return Err(ResumeStepError::NotFound);
            };
            let Some(active) = dev.active.as_ref() else {
                return Err(ResumeStepError::NotFound);
            };
            Some(validate_resume_replacement(
                &self.config,
                dev,
                active,
                global_bytes,
                step,
            )?)
        } else {
            None
        };

        if let Some(active) = self
            .devices
            .get_mut(&dev_id)
            .and_then(|d| d.active.as_mut())
        {
            match next_step {
                Some(step) => {
                    if let Some(slot) = active.steps.get_mut(active.step_index) {
                        *slot = step;
                    }
                    if let Some(new_active) = validated_bytes {
                        active.retained_bytes = new_active;
                    }
                }
                None => {
                    active
                        .step_results
                        .push(super::types::StepResult::Verified {
                            label: "await_next_step".into(),
                        });
                    active.step_index += 1;
                }
            }
            active.phase = ActivePhase::Ready {
                idle_deadline: Some(now_ms.saturating_add(self.config.reservation_idle_timeout_ms)),
            };
        }

        self.bump_revision();
        self.check_invariants_if_debug();
        Ok(())
    }

    fn locate_resumable_device(
        &mut self,
        now_ms: u64,
        caller: &CallerId,
        job_id: JobId,
    ) -> Result<DeviceId, ResumeStepError> {
        if let Some(dev_id) = self.find_active_device(job_id) {
            return Ok(dev_id);
        }
        let queued_wrong_caller = self.devices.values().any(|d| {
            d.queue
                .iter()
                .any(|q| q.job_id == job_id && &q.caller != caller)
        });
        if queued_wrong_caller {
            return Err(ResumeStepError::Unauthorized);
        }
        if matches!(
            self.results.get_for_caller(now_ms, caller, job_id),
            CacheLookup::Unauthorized
        ) {
            return Err(ResumeStepError::Unauthorized);
        }
        Err(ResumeStepError::NotFound)
    }

    pub(crate) fn validate_submit_request(
        &self,
        permissions: CallerPermissions,
        device_id: DeviceId,
        route: RouteSelection,
        spec: &JobSpec,
    ) -> Result<usize, RejectReason> {
        let dev = self
            .devices
            .get(&device_id)
            .ok_or(RejectReason::UnknownDevice)?;

        match spec {
            JobSpec::UploadImage(upload) => upload.validate()?,
            JobSpec::Compound { steps } => {
                if steps.is_empty() || steps.len() > self.config.max_compound_steps {
                    return Err(RejectReason::InvalidSpec);
                }
                for step in steps {
                    validate_compound_step(&self.config, step)?;
                }
            }
            JobSpec::WriteConfig(config) => {
                od_proto::config::ConfigWriter::new(config)
                    .map_err(|_| RejectReason::InvalidSpec)?;
            }
            JobSpec::ReadConfig | JobSpec::ReadIdent | JobSpec::ReconcileState => {}
        }

        validate_admission(
            dev,
            permissions,
            route,
            AdmissionRequirements::from_spec(spec),
        )?;

        let retained = spec.retained_bytes().ok_or(RejectReason::InvalidSpec)?;
        if dev.job_count() >= self.config.max_queued_jobs_per_device {
            return Err(RejectReason::DeviceQueueFull);
        }
        if self.global_jobs() >= self.config.max_global_jobs {
            return Err(RejectReason::GlobalQueueFull);
        }
        let next_dev_bytes = dev
            .retained_bytes()
            .checked_add(retained)
            .ok_or(RejectReason::InvalidSpec)?;
        if next_dev_bytes > self.config.max_retained_bytes_per_device {
            return Err(RejectReason::DeviceBytesExceeded);
        }
        let next_global_bytes = self
            .global_retained_bytes()
            .checked_add(retained)
            .ok_or(RejectReason::InvalidSpec)?;
        if next_global_bytes > self.config.max_global_retained_bytes {
            return Err(RejectReason::GlobalBytesExceeded);
        }
        Ok(retained)
    }

    pub fn submit_job(
        &mut self,
        now_ms: u64,
        caller: CallerId,
        permissions: CallerPermissions,
        device_id: DeviceId,
        route: RouteSelection,
        spec: JobSpec,
    ) -> Result<JobId, RejectReason> {
        let _now_ms = self.observe_now(now_ms);
        let retained = self.validate_submit_request(permissions, device_id, route, &spec)?;

        let job_id = JobId(self.next_job_id);
        self.next_job_id = self
            .next_job_id
            .checked_add(1)
            .ok_or(RejectReason::GenerationExhausted)?;

        if let Some(dev_mut) = self.devices.get_mut(&device_id) {
            dev_mut.queue.push_back(QueuedJob {
                job_id,
                caller,
                permissions,
                route,
                spec,
                retained_bytes: retained,
            });
        }
        self.bump_revision();
        self.check_invariants_if_debug();
        Ok(job_id)
    }

    fn try_cancel_queued_job(
        &mut self,
        now_ms: u64,
        caller: &CallerId,
        job_id: JobId,
        batch: &mut EffectBatch,
    ) -> Result<bool, CancelError> {
        let queued = self.devices.iter().find_map(|(&dev_id, dev)| {
            dev.queue
                .iter()
                .position(|q| q.job_id == job_id)
                .map(|pos| (dev_id, pos, &dev.queue[pos].caller == caller))
        });
        let Some((dev_id, pos, authorized)) = queued else {
            return Ok(false);
        };
        if !authorized {
            return Err(CancelError::Unauthorized);
        }
        let removed_caller = self
            .devices
            .get_mut(&dev_id)
            .and_then(|dev_mut| dev_mut.queue.remove(pos))
            .map_or_else(|| caller.clone(), |q| q.caller);
        self.record_job_terminal(
            now_ms,
            job_id,
            removed_caller,
            TerminalOutcome::Cancelled {
                cleanup_completed: true,
                outcome_uncertain: false,
                chosen_route: None,
                attempted_routes: Vec::new(),
            },
            batch.as_mut_vec(),
        );
        self.bump_revision();
        self.check_invariants_if_debug();
        Ok(true)
    }

    pub fn cancel_job(
        &mut self,
        now_ms: u64,
        caller: &CallerId,
        job_id: JobId,
    ) -> Result<Vec<CoordinatorEffect>, CancelError> {
        let now_ms = self.observe_now(now_ms);
        let mut batch = EffectBatch::empty();

        if self.try_cancel_queued_job(now_ms, caller, job_id, &mut batch)? {
            return Ok(batch.into_vec());
        }

        let Some(dev_id) = self.find_active_device(job_id) else {
            return match self.results.get_for_caller(now_ms, caller, job_id) {
                CacheLookup::Hit(_) => Err(CancelError::AlreadyTerminal),
                CacheLookup::Unauthorized => Err(CancelError::Unauthorized),
                CacheLookup::Miss => Err(CancelError::NotFound),
            };
        };

        let uncertain = {
            let Some(active) = self.devices.get(&dev_id).and_then(|d| d.active.as_ref()) else {
                return Err(CancelError::NotFound);
            };
            if &active.caller != caller {
                return Err(CancelError::Unauthorized);
            }
            if matches!(active.phase, ActivePhase::CleaningUp(_)) {
                return Err(CancelError::AlreadyTerminal);
            }
            active.phase.requires_reconciliation_on_abort()
        };

        match self.begin_job_retirement(
            dev_id,
            now_ms,
            CleanupOutcome::Cancelled {
                outcome_uncertain: uncertain,
            },
            true,
            batch.as_mut_vec(),
        ) {
            retirement::RetirementStart::EnteredCleaning => {
                self.publish_stage(dev_id);
            }
            retirement::RetirementStart::FinishImmediately(outcome) => {
                self.finish_active_job(dev_id, now_ms, outcome, batch.as_mut_vec());
            }
        }

        self.bump_revision();
        self.check_invariants_if_debug();
        Ok(batch.into_vec())
    }

    pub(super) fn dequeue_next_job(
        &mut self,
        device_id: DeviceId,
        now_ms: u64,
        effects: &mut Vec<CoordinatorEffect>,
    ) {
        loop {
            let can_pop = self
                .devices
                .get(&device_id)
                .is_some_and(|d| d.active.is_none() && !d.queue.is_empty());
            if !can_pop {
                return;
            }
            let Some(q) = self
                .devices
                .get_mut(&device_id)
                .and_then(|d| d.queue.pop_front())
            else {
                return;
            };

            let req = AdmissionRequirements::from_spec(&q.spec);
            let admission = self
                .devices
                .get(&device_id)
                .ok_or(RejectReason::UnknownDevice)
                .and_then(|dev| validate_admission(dev, q.permissions, q.route, req));
            if let Err(reason) = admission {
                self.record_job_terminal(
                    now_ms,
                    q.job_id,
                    q.caller,
                    TerminalOutcome::Rejected(reason),
                    effects,
                );
                self.bump_revision();
                continue;
            }

            let super::types::DecomposedJob {
                steps,
                is_reconcile,
            } = q.spec.into_steps();
            if let Some(dev) = self.devices.get_mut(&device_id) {
                dev.active = Some(ActiveJob {
                    job_id: q.job_id,
                    caller: q.caller,
                    permissions: q.permissions,
                    route_selection: q.route,
                    chosen_route: None,
                    staged_route_id: None,
                    attempted_routes: Vec::new(),
                    route_pinned: false,
                    fallback_used: false,
                    is_reconcile,
                    steps,
                    step_index: 0,
                    step_results: Vec::new(),
                    retained_bytes: q.retained_bytes,
                    phase: ActivePhase::Ready {
                        idle_deadline: None,
                    },
                });
            }
            self.bump_revision();
            return;
        }
    }
}
