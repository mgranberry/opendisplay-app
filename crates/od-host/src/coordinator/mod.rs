//! Portable, executor-independent session multiplexer for `od-host`.
//!
//! ## Architecture
//! - **Synchronous core** ([`Coordinator`]): owns device identity/aliases, per-tag
//!   bounded FIFO queues, single-active-job reservations, route selection/pinning,
//!   connection generations, authorization slot lifecycle, `PartialState`, and
//!   `od-proto` session drivers.
//! - **Thin async adapters** ([`async_adapter`]): [`async_adapter::LocalCoordinatorDriver`]
//!   (`!Send`, WASM-compatible) and [`async_adapter::NativeCoordinatorDriver`] (`Send + Sync`)
//!   wrap the exact same `Coordinator` core.
//! - **Deadline tie policy**: `now >= deadline` is expired. `handle_event(now, ...)`
//!   applies expired timers at `now` before processing late events.
//! - **Deferred to platform adapters**: real BLE GATT discovery/flow-control (OD-31),
//!   LAN mDNS/TCP framing (OD-32), SQLite vault persistence (OD-33), Flutter FFI (OD-42),
//!   and WebBluetooth/WebSocket bridge (OD-45).

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]

pub mod async_adapter;
mod cache;
mod discovery;
mod driver;
pub mod events;
pub mod identity;
mod invariants;
pub mod ports;
pub mod retirement;
mod routing;
mod state;
pub mod step_plan;
mod turn;
pub mod types;

use std::collections::BTreeMap;

use self::types::DriveModeSummary;
use cache::{CacheLookup, ProgressBroker, ResultCache};
use driver::{
    ConfigWriteDriver, DriverDeadlineKind, DriverProgress, DriverStep, ReadIdentDriver,
    UploadPreparedPayload,
};
use identity::IdentityRegistry;
use od_proto::direct::TransferCapabilities;
use od_proto::drive_modes::InvalidationReason;
use ports::{AuthOutcome, Authenticator, RecoveryObligation, RecoveryRecord, Storage};
use routing::{select_eligible_route, validate_admission, AdmissionRequirements};
use state::{
    ActiveJob, ActivePhase, AuthSlot, CleanupOutcome, DeviceState, IdentityConflict, InFlightWrite,
    LinkState, QueuedJob, RunningStepKind,
};
pub use turn::{
    classify_wake_plan, min_live_deadline, resolve_deadline_tie, DeadlineTieOutcome, EffectBatch,
    TurnOutput, WakePlan,
};
use types::{
    AccessError, AuthRequestId, CallerId, CallerPermissions, CancelError, CompoundStep,
    ConnectionGeneration, ConnectionHandle, CoordinatorConfig, CoordinatorSnapshot, DeviceId,
    DeviceSnapshot, DrainToken, FailureReason, JobId, JobProgress, JobResult, JobSpec,
    ProgressUnits, RejectReason, ResultLookup, ResumeStepError, RouteId, RouteKind, RouteSelection,
    RouteSnapshot, SnapshotRevision, StepResult, SubscribeError, SubscriptionId, TerminalOutcome,
    WriteId, DEFAULT_ROUTE_MAX_PAYLOAD,
};
pub use types::{CoordinatorEffect, CoordinatorEvent};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StageOutcome {
    Proceed,
    Yield,
    JobFinished,
}

pub struct Coordinator<S: Storage> {
    config: CoordinatorConfig,
    storage: S,
    registry: IdentityRegistry,
    devices: BTreeMap<DeviceId, DeviceState>,
    next_generation: u64,
    next_job_id: u64,
    next_write_id: u64,
    next_auth_req_id: u64,
    next_drain_token: u64,
    revision: SnapshotRevision,
    results: ResultCache,
    progress: ProgressBroker,
    housekeeping_effects: Vec<CoordinatorEffect>,
    last_now_ms: u64,
}

impl<S: Storage> Coordinator<S> {
    pub fn new(config: CoordinatorConfig, storage: S) -> Self {
        let results =
            ResultCache::new(config.max_completed_results, config.completed_result_ttl_ms);
        let progress = ProgressBroker::new(config.max_progress_subscriptions);
        Self {
            config,
            storage,
            registry: IdentityRegistry::new(),
            devices: BTreeMap::new(),
            next_generation: 1,
            next_job_id: 1,
            next_write_id: 1,
            next_auth_req_id: 1,
            next_drain_token: 1,
            revision: SnapshotRevision(1),
            results,
            progress,
            housekeeping_effects: Vec::new(),
            last_now_ms: 0,
        }
    }

    pub fn with_initial_generation(mut self, initial: u64) -> Self {
        self.next_generation = initial;
        self
    }

    pub fn with_initial_write_id(mut self, initial: u64) -> Self {
        self.next_write_id = initial;
        self
    }

    pub fn with_initial_auth_req_id(mut self, initial: u64) -> Self {
        self.next_auth_req_id = initial;
        self
    }

    pub fn with_initial_drain_token(mut self, initial: u64) -> Self {
        self.next_drain_token = initial;
        self
    }

    pub fn with_initial_registry_ids(mut self, next_device_id: u64, next_route_id: u64) -> Self {
        self.registry = self
            .registry
            .with_initial_ids(next_device_id, next_route_id);
        self
    }

    pub fn storage(&self) -> &S {
        &self.storage
    }

    pub fn storage_mut(&mut self) -> &mut S {
        &mut self.storage
    }

    /// Drain any immediate housekeeping effects queued by synchronous operations
    /// such as [`Self::ingest_discovery`] alias migration. Also drained automatically
    /// on the next [`Self::poll`], [`Self::poll_timers`], or [`Self::handle_event`].
    pub fn drain_housekeeping_effects(&mut self) -> Vec<CoordinatorEffect> {
        core::mem::take(&mut self.housekeeping_effects)
    }

    pub(crate) fn config(&self) -> &CoordinatorConfig {
        &self.config
    }

    fn last_now_ms(&self) -> u64 {
        self.last_now_ms
    }

    fn observe_now(&mut self, now_ms: u64) -> u64 {
        self.last_now_ms = self.last_now_ms.max(now_ms);
        self.last_now_ms
    }

    fn global_jobs(&self) -> usize {
        self.devices.values().map(DeviceState::job_count).sum()
    }

    fn global_retained_bytes(&self) -> usize {
        self.devices
            .values()
            .fold(0usize, |acc, d| acc.saturating_add(d.retained_bytes()))
    }

    fn bump_revision(&mut self) {
        self.revision.0 = self.revision.0.saturating_add(1);
    }

    fn check_invariants_if_debug(&self) {
        #[cfg(debug_assertions)]
        self.debug_check_invariants();
    }

    fn record_job_terminal(
        &mut self,
        now_ms: u64,
        job_id: JobId,
        caller: CallerId,
        outcome: TerminalOutcome,
        effects: &mut Vec<CoordinatorEffect>,
    ) {
        self.progress.evict_job(job_id);
        self.results.record(now_ms, job_id, caller, outcome.clone());
        effects.push(CoordinatorEffect::JobTerminal { job_id, outcome });
    }

    fn find_active_device(&self, job_id: JobId) -> Option<DeviceId> {
        self.devices.iter().find_map(|(dev_id, dev)| {
            dev.active
                .as_ref()
                .is_some_and(|a| a.job_id == job_id)
                .then_some(*dev_id)
        })
    }

    fn alloc_generation(&mut self) -> Result<ConnectionGeneration, RejectReason> {
        let gen = self.next_generation;
        self.next_generation = self
            .next_generation
            .checked_add(1)
            .ok_or(RejectReason::GenerationExhausted)?;
        Ok(ConnectionGeneration(gen))
    }

    fn alloc_write_id(&mut self) -> Result<WriteId, FailureReason> {
        let id = WriteId(self.next_write_id);
        let next = self
            .next_write_id
            .checked_add(1)
            .ok_or_else(|| FailureReason::Transport("write id counter exhausted".into()))?;
        self.next_write_id = next;
        Ok(id)
    }

    fn alloc_auth_req_id(&mut self) -> Result<AuthRequestId, FailureReason> {
        let id = AuthRequestId(self.next_auth_req_id);
        let next = self
            .next_auth_req_id
            .checked_add(1)
            .ok_or_else(|| FailureReason::AuthFailed("auth request id counter exhausted".into()))?;
        self.next_auth_req_id = next;
        Ok(id)
    }

    fn alloc_drain_token(&mut self) -> Option<DrainToken> {
        let token = DrainToken(self.next_drain_token);
        let next = self.next_drain_token.checked_add(1)?;
        self.next_drain_token = next;
        Some(token)
    }

    pub(crate) fn has_ready_work(&self) -> bool {
        if !self.housekeeping_effects.is_empty() {
            return true;
        }
        self.devices.values().any(|d| {
            (d.active.is_none()
                && !d.queue.is_empty()
                && !matches!(d.link, LinkState::CleaningUp { .. }))
                || d.active
                    .as_ref()
                    .is_some_and(|a| matches!(a.phase, ActivePhase::Ready { .. }))
        })
    }

    pub fn set_transfer_capabilities(&mut self, device_id: DeviceId, caps: TransferCapabilities) {
        if let Some(dev) = self.devices.get_mut(&device_id) {
            dev.transfer_caps = caps;
            self.bump_revision();
        }
        self.check_invariants_if_debug();
    }

    pub fn set_fast_refresh_supported(&mut self, device_id: DeviceId, supported: bool) {
        if let Some(dev) = self.devices.get_mut(&device_id) {
            dev.supports_fast_refresh = Some(supported);
            self.bump_revision();
        }
        self.check_invariants_if_debug();
    }

    pub fn supports_fast_refresh(&self, device_id: DeviceId) -> bool {
        self.devices
            .get(&device_id)
            .is_some_and(DeviceState::supports_fast_refresh_effective)
    }

    pub fn partial_requires_full_frame(&self, device_id: DeviceId) -> bool {
        self.devices
            .get(&device_id)
            .is_some_and(DeviceState::partial_requires_full_frame_effective)
    }

    pub fn effective_upload_capabilities(
        &self,
        device_id: DeviceId,
        drive_mode: Option<u8>,
    ) -> Option<(TransferCapabilities, bool, bool)> {
        self.devices
            .get(&device_id)
            .map(|dev| dev.effective_upload_capabilities(drive_mode))
    }

    pub fn transfer_capabilities(&self, device_id: DeviceId) -> Option<TransferCapabilities> {
        self.devices.get(&device_id).map(|dev| dev.transfer_caps)
    }

    pub fn partial_state(
        &self,
        device_id: DeviceId,
    ) -> Option<od_proto::drive_modes::PartialState> {
        self.devices.get(&device_id).map(|dev| dev.partial_state)
    }

    /// Seeds a previously committed ETag into a device's `PartialState` so a
    /// subsequent session can resume verified partial updates across reconnects.
    pub fn seed_verified_etag(&mut self, device_id: DeviceId, etag: u32) {
        if let Some(dev) = self.devices.get_mut(&device_id) {
            dev.partial_state.record_full_refresh(Some(etag));
            self.bump_revision();
        }
        self.check_invariants_if_debug();
    }

    /// Seeds previously probed device metadata and capabilities from a cached
    /// [`DeviceSnapshot`] so a fresh session can upload directly without
    /// repeating `ReadIdent` or `ReadConfig` over BLE (`OD-154`).
    pub fn seed_cached_snapshot(&mut self, device_id: DeviceId, snap: &DeviceSnapshot) {
        if let Some(dev) = self.devices.get_mut(&device_id) {
            if dev.display_name.is_none() {
                dev.display_name = snap.display_name.clone();
            }
            if snap.target.is_some() {
                dev.target = snap.target;
            }
            if snap.panel.is_some() {
                dev.panel = snap.panel;
            }
            dev.transfer_caps = snap.transfer_capabilities;
            dev.drive_caps = snap.drive_capabilities;
            dev.drive_modes = snap.drive_modes.clone();
            dev.calibrations = snap.calibrations.clone();
            dev.gray4_code_map = snap.gray4_code_map;
            dev.config_metadata = snap.config_metadata.clone();
            self.bump_revision();
        }
        self.check_invariants_if_debug();
    }

    /// Returns the active authenticated session tag for `device_id`, if any.
    pub fn active_auth_session_tag(&self, device_id: DeviceId) -> Option<u64> {
        match self.devices.get(&device_id)?.link {
            LinkState::Connected {
                auth: AuthSlot::Authenticated { session_tag, .. },
                ..
            } => Some(session_tag),
            _ => None,
        }
    }

    /// Returns the active authenticated session expiry timestamp (`expires_at`),
    /// if the device is currently authenticated with a bounded TTL.
    pub fn active_auth_expires_at(&self, device_id: DeviceId) -> Option<u64> {
        match self.devices.get(&device_id)?.link {
            LinkState::Connected {
                auth: AuthSlot::Authenticated { expires_at, .. },
                ..
            } => expires_at,
            _ => None,
        }
    }

    /// Updates the maximum route payload budget across routes owned by `device_id`
    /// after session protection negotiation (e.g., when a configured key connects
    /// to an unclaimed/open peer and negotiates `Plain` instead of `Sec2H2d`, `OD-165`).
    pub fn update_device_max_payload(&mut self, device_id: DeviceId, max_payload: usize) -> bool {
        if max_payload < types::MIN_VIABLE_ROUTE_PAYLOAD {
            return false;
        }
        let mut updated = false;
        if let Some(dev) = self.devices.get_mut(&device_id) {
            for route in &mut dev.routes {
                if route.capabilities.max_payload != max_payload {
                    route.capabilities.max_payload = max_payload;
                    updated = true;
                }
            }
        }
        if updated {
            self.bump_revision();
        }
        self.check_invariants_if_debug();
        updated
    }

    pub fn max_route_payload(&self, device_id: DeviceId) -> Option<usize> {
        self.selected_route_payload(device_id)
    }

    pub fn selected_route_payload(&self, device_id: DeviceId) -> Option<usize> {
        self.devices.get(&device_id).map(|dev| {
            let active_route = match dev.link {
                LinkState::Connecting { route_id, .. }
                | LinkState::Connected { route_id, .. }
                | LinkState::CleaningUp { route_id, .. } => Some(route_id),
                LinkState::Disconnected => None,
            };
            active_route
                .and_then(|rid| dev.routes.iter().find(|r| r.route_id == rid))
                .or_else(|| dev.routes.iter().find(|r| r.verified))
                .or_else(|| dev.routes.first())
                .map_or(DEFAULT_ROUTE_MAX_PAYLOAD, |r| r.capabilities.max_payload)
        })
    }

    pub fn subscribe_progress(
        &mut self,
        caller: &CallerId,
        job_id: JobId,
    ) -> Result<SubscriptionId, SubscribeError> {
        let live_owner = self.devices.values().find_map(|dev| {
            if let Some(active) = dev.active.as_ref() {
                if active.job_id == job_id {
                    return Some(&active.caller);
                }
            }
            dev.queue
                .iter()
                .find(|q| q.job_id == job_id)
                .map(|q| &q.caller)
        });
        match live_owner {
            Some(owner) if owner == caller => self.progress.subscribe(job_id),
            Some(_) => Err(SubscribeError::Unauthorized),
            None => Err(SubscribeError::NotFound),
        }
    }

    pub fn unsubscribe_progress(&mut self, sub_id: SubscriptionId) {
        self.progress.unsubscribe(sub_id);
    }

    pub fn drain_progress(&mut self, sub_id: SubscriptionId) -> Option<JobProgress> {
        self.progress.drain(sub_id)
    }

    fn publish_stage(&mut self, device_id: DeviceId) {
        let Some((job_id, stage, chosen_route)) = self
            .devices
            .get(&device_id)
            .and_then(|d| d.active.as_ref())
            .map(|a| (a.job_id, a.phase.stage(), a.chosen_route))
        else {
            return;
        };
        self.progress.publish(JobProgress {
            job_id,
            stage,
            sent: 0,
            acknowledged: 0,
            total: None,
            units: ProgressUnits::Bytes,
            retries: 0,
            chosen_route,
        });
    }

    /// Return completed step results for an active job owned by `caller`.
    pub fn active_step_results(
        &self,
        caller: &CallerId,
        job_id: JobId,
    ) -> Result<&[StepResult], AccessError> {
        let Some(dev_id) = self.find_active_device(job_id) else {
            return Err(AccessError::NotFound);
        };
        let Some(active) = self.devices.get(&dev_id).and_then(|d| d.active.as_ref()) else {
            return Err(AccessError::NotFound);
        };
        if &active.caller != caller {
            return Err(AccessError::Unauthorized);
        }
        Ok(active.step_results.as_slice())
    }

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

        // Check caller ownership BEFORE expiring or mutating anything.
        let Some(dev_id) = self.find_active_device(job_id) else {
            // If queued or cached for another caller, report Unauthorized; otherwise NotFound.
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
            return Err(ResumeStepError::NotFound);
        };

        let expired_awaiting = {
            let Some(dev) = self.devices.get(&dev_id) else {
                return Err(ResumeStepError::NotFound);
            };
            let Some(active) = dev.active.as_ref() else {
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
            let mut eff = Vec::new();
            let _ = self.poll_timers_internal(now_ms, &mut eff);
            self.housekeeping_effects.extend(eff);
            self.check_invariants_if_debug();
            return Err(ResumeStepError::Expired);
        }

        let validated_bytes = {
            let Some(dev) = self.devices.get(&dev_id) else {
                return Err(ResumeStepError::NotFound);
            };
            let Some(active) = dev.active.as_ref() else {
                return Err(ResumeStepError::NotFound);
            };
            if let Some(ref step) = next_step {
                if matches!(
                    step,
                    CompoundStep::AwaitNextStep
                        | CompoundStep::PlannedReconnect {
                            new_route: Some(_),
                            verify_identity: false
                        }
                ) {
                    return Err(ResumeStepError::Rejected(RejectReason::InvalidSpec));
                }
                if let CompoundStep::UploadImage(spec) = step {
                    spec.validate().map_err(ResumeStepError::Rejected)?;
                }
                if let CompoundStep::VerifyOrRecover { label } = step {
                    if label.len() > self.config.max_metadata_string_bytes {
                        return Err(ResumeStepError::Rejected(RejectReason::InvalidSpec));
                    }
                }
                if let CompoundStep::PlannedReconnect {
                    new_route: Some(rk),
                    ..
                } = step
                {
                    if rk.metadata_bytes() > self.config.max_metadata_string_bytes {
                        return Err(ResumeStepError::Rejected(RejectReason::InvalidSpec));
                    }
                }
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
                if new_dev > self.config.max_retained_bytes_per_device {
                    return Err(ResumeStepError::Rejected(RejectReason::DeviceBytesExceeded));
                }
                let new_global = self
                    .global_retained_bytes()
                    .saturating_sub(active.retained_bytes)
                    .checked_add(new_active)
                    .ok_or(ResumeStepError::Rejected(RejectReason::InvalidSpec))?;
                if new_global > self.config.max_global_retained_bytes {
                    return Err(ResumeStepError::Rejected(RejectReason::GlobalBytesExceeded));
                }
                Some(new_active)
            } else {
                None
            }
        };

        if let Some(dev) = self.devices.get_mut(&dev_id) {
            if let Some(active) = dev.active.as_mut() {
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
                        active.step_results.push(StepResult::Verified {
                            label: "await_next_step".into(),
                        });
                        active.step_index += 1;
                    }
                }
                active.phase = ActivePhase::Ready {
                    idle_deadline: Some(
                        now_ms.saturating_add(self.config.reservation_idle_timeout_ms),
                    ),
                };
            }
        }

        self.bump_revision();
        self.check_invariants_if_debug();
        Ok(())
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
                for s in steps {
                    if let CompoundStep::UploadImage(upload) = s {
                        upload.validate()?;
                    }
                    if let CompoundStep::VerifyOrRecover { label } = s {
                        if label.len() > self.config.max_metadata_string_bytes {
                            return Err(RejectReason::InvalidSpec);
                        }
                    }
                    if let CompoundStep::PlannedReconnect {
                        new_route: Some(rk),
                        ..
                    } = s
                    {
                        if rk.metadata_bytes() > self.config.max_metadata_string_bytes {
                            return Err(RejectReason::InvalidSpec);
                        }
                    }
                    if matches!(
                        s,
                        CompoundStep::PlannedReconnect {
                            new_route: Some(_),
                            verify_identity: false
                        }
                    ) {
                        return Err(RejectReason::InvalidSpec);
                    }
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

    pub fn cancel_job(
        &mut self,
        now_ms: u64,
        caller: &CallerId,
        job_id: JobId,
    ) -> Result<Vec<CoordinatorEffect>, CancelError> {
        let now_ms = self.observe_now(now_ms);
        let mut effects = Vec::new();

        for (&dev_id, dev) in &self.devices {
            if let Some(pos) = dev.queue.iter().position(|q| q.job_id == job_id) {
                if &dev.queue[pos].caller != caller {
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
                    &mut effects,
                );
                self.bump_revision();
                self.check_invariants_if_debug();
                return Ok(effects);
            }
        }

        let Some(dev_id) = self.find_active_device(job_id) else {
            return match self.results.get_for_caller(now_ms, caller, job_id) {
                CacheLookup::Hit(_) => Err(CancelError::AlreadyTerminal),
                CacheLookup::Unauthorized => Err(CancelError::Unauthorized),
                CacheLookup::Miss => Err(CancelError::NotFound),
            };
        };

        let uncertain = {
            let Some(dev) = self.devices.get(&dev_id) else {
                return Err(CancelError::NotFound);
            };
            let Some(active) = dev.active.as_ref() else {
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
            &mut effects,
        ) {
            retirement::RetirementStart::EnteredCleaning => {
                self.publish_stage(dev_id);
            }
            retirement::RetirementStart::FinishImmediately(outcome) => {
                self.finish_active_job(dev_id, now_ms, outcome, &mut effects);
            }
        }

        self.bump_revision();
        self.check_invariants_if_debug();
        Ok(effects)
    }

    pub fn lookup_result(&mut self, now_ms: u64, caller: &CallerId, job_id: JobId) -> ResultLookup {
        let now_ms = self.observe_now(now_ms);
        if job_id.0 == 0 || job_id.0 >= self.next_job_id {
            return ResultLookup::Unknown;
        }
        let res = match self.results.get_for_caller(now_ms, caller, job_id) {
            CacheLookup::Hit(outcome) => ResultLookup::Completed(outcome),
            CacheLookup::Unauthorized => ResultLookup::Unauthorized,
            CacheLookup::Miss => {
                let live_owner = self.devices.values().find_map(|dev| {
                    if let Some(a) = dev.active.as_ref() {
                        if a.job_id == job_id {
                            return Some(&a.caller);
                        }
                    }
                    dev.queue
                        .iter()
                        .find(|q| q.job_id == job_id)
                        .map(|q| &q.caller)
                });
                match live_owner {
                    Some(owner) if owner == caller => ResultLookup::Pending,
                    Some(_) => ResultLookup::Unauthorized,
                    None => ResultLookup::Expired,
                }
            }
        };
        self.check_invariants_if_debug();
        res
    }

    pub fn snapshot(&self) -> CoordinatorSnapshot {
        CoordinatorSnapshot {
            revision: self.revision,
            devices: self
                .devices
                .values()
                .map(DeviceState::to_snapshot)
                .collect(),
        }
    }

    pub fn next_deadline(&self) -> Option<u64> {
        let mut min: Option<u64> = self.results.next_expiry();
        if !self.housekeeping_effects.is_empty() {
            min = turn::fold_min_deadline(min, self.last_now_ms);
        }
        for dev in self.devices.values() {
            if dev.active.is_none()
                && !dev.queue.is_empty()
                && !matches!(dev.link, LinkState::CleaningUp { .. })
            {
                min = turn::fold_min_deadline(min, self.last_now_ms);
            }
            if let LinkState::CleaningUp { deadline_ms, .. } = dev.link {
                min = turn::fold_min_deadline(min, deadline_ms);
            }
            if let LinkState::Connected {
                auth:
                    AuthSlot::Authenticated {
                        expires_at: Some(exp),
                        ..
                    },
                ..
            } = dev.link
            {
                min = turn::fold_min_deadline(min, exp);
            }
            if let Some(active) = &dev.active {
                if matches!(
                    active.phase,
                    ActivePhase::Ready {
                        idle_deadline: None
                    }
                ) {
                    min = turn::fold_min_deadline(min, self.last_now_ms);
                }
                if let Some(d) = active.phase.min_deadline() {
                    min = turn::fold_min_deadline(min, d);
                }
            }
        }
        min
    }

    pub(crate) fn poll(
        &mut self,
        now_ms: u64,
        auth: &mut impl Authenticator,
    ) -> Vec<CoordinatorEffect> {
        let now_ms = self.observe_now(now_ms);
        let mut effects = Vec::new();
        let _ = self.poll_timers_internal(now_ms, &mut effects);
        let device_ids: Vec<DeviceId> = self.devices.keys().copied().collect();
        for dev_id in device_ids {
            self.advance_device(dev_id, now_ms, auth, &mut effects);
        }
        self.check_invariants_if_debug();
        effects
    }

    pub fn poll_timers(&mut self, now_ms: u64) -> Vec<CoordinatorEffect> {
        self.observe_now(now_ms);
        let mut effects = Vec::new();
        let _ = self.poll_timers_internal(now_ms, &mut effects);
        self.check_invariants_if_debug();
        effects
    }

    /// Universal post-event sweep: guarantees no exit path can leave queued work stranded
    /// on an idle, non-cleaning device.
    fn sweep_ready_queues(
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

    fn poll_timers_internal(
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
            // 1. Cleanup / retirement deadlines
            let cleanup_expired = self.devices.get(&dev_id).and_then(|d| match d.link {
                LinkState::CleaningUp {
                    deadline_ms,
                    ordered_drain,
                    ..
                } if now_ms >= deadline_ms => Some(ordered_drain.is_some()),
                _ => None,
            });
            if let Some(was_ordered_drain) = cleanup_expired {
                if was_ordered_drain {
                    if let Some(dev) = self.devices.get(&dev_id) {
                        dev.link.push_teardown_effects(dev_id, effects);
                    }
                }
                if self.complete_link_cleanup(
                    dev_id,
                    now_ms,
                    LinkState::Disconnected,
                    false,
                    effects,
                ) {
                    devices_to_advance.push(dev_id);
                }
                continue;
            }

            // 2. Auth expiry (also retire any active protected operation immediately)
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
            if let Some(uncertain) = auth_expired_active {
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
                continue;
            }

            // 3. Terminal active operation deadlines (evaluated BEFORE non-terminal PipeAckRetry
            //    so an expired Write/UploadInactivity/Refresh/Recovery/Reboot deadline is never
            //    swallowed by a simultaneous PipeAckRetry).
            // During PlannedReconnect, reboot_deadline bounds the reconnect + identity verify
            // window and emits TimedOut { phase: Reboot, outcome_uncertain: true } so the
            // reconciliation barrier and recovery record are preserved.
            let expired_outcome = self
                .devices
                .get(&dev_id)
                .and_then(|d| d.active.as_ref())
                .and_then(|a| a.phase.expired_terminal_outcome(now_ms));

            if let Some(outcome) = expired_outcome {
                if !self.retire_link_and_finish(dev_id, now_ms, outcome, effects) {
                    devices_to_advance.push(dev_id);
                }
                continue;
            }

            // 4. Pipe ACK retry deadline (non-terminal if retransmit succeeds)
            let pipe_retry_due = self.devices.get(&dev_id).is_some_and(|d| {
                matches!(
                    d.active.as_ref().map(|a| &a.phase),
                    Some(ActivePhase::RunningDriver {
                        driver_deadline: Some((dl, DriverDeadlineKind::PipeAckRetry)),
                        ..
                    }) if now_ms >= *dl
                )
            });
            if pipe_retry_due {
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
        }

        // 5. Completed result cache TTL eviction
        self.results.evict_expired(now_ms);
        devices_to_advance
    }

    fn advance_device(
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
                let Some(dev) = self.devices.get(&device_id) else {
                    return;
                };
                let Some(active) = dev.active.as_ref() else {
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

    fn dequeue_next_job(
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

            let types::DecomposedJob {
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
                    if let Some(d) = self.devices.get_mut(&device_id) {
                        if let Some(a) = d.active.as_mut() {
                            a.chosen_route = Some(route_id);
                        }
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

        let (chosen_pair, uncertain, reconnect_state) = {
            let Some(dev) = self.devices.get(&device_id) else {
                return StageOutcome::Yield;
            };
            let Some(active) = dev.active.as_ref() else {
                return StageOutcome::Yield;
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
                        return StageOutcome::Yield;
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
            let resolved =
                select_eligible_route(dev, active.permissions, chosen_sel, None, effective_req)
                    .or_else(|| {
                        if active.chosen_route.is_some()
                            && !active.route_pinned
                            && !active.fallback_used
                            && reconnect_state.is_none()
                        {
                            select_eligible_route(
                                dev,
                                active.permissions,
                                active.route_selection,
                                None,
                                req,
                            )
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
            (
                resolved,
                active.phase.requires_reconciliation_on_abort(),
                reconnect_state,
            )
        };

        let Some((route_id, route_kind)) = chosen_pair else {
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
        };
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
        // During PlannedReconnect, reboot_deadline bounds the reconnect attempt so we don't
        // prematurely abort a rebooting tag at connect_timeout_ms.
        let connect_dl = now_ms.saturating_add(self.config.connect_timeout_ms);
        if let Some(dev) = self.devices.get_mut(&device_id) {
            dev.link = LinkState::Connecting {
                route_id,
                generation,
            };
            if let Some(active) = dev.active.as_mut() {
                active.chosen_route = Some(route_id);
                active.phase = match reconnect_state {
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
            route_id,
            route_kind,
            generation,
        });
        StageOutcome::Yield
    }

    /// Single source of truth for applying an [`AuthOutcome`] (used by both synchronous
    /// `ensure_auth` and asynchronous `on_auth_completed`). Returns `true` if authentication
    /// succeeded and the device can proceed immediately.
    fn apply_auth_outcome(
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

    fn start_current_step(
        &mut self,
        device_id: DeviceId,
        now_ms: u64,
        effects: &mut Vec<CoordinatorEffect>,
    ) -> StageOutcome {
        enum Action {
            AlreadyRunning,
            StartedDriver,
            PauseForNextStep,
            DisconnectForReconnect(ConnectionHandle, ConnectionGeneration),
            Fail(FailureReason, bool),
            NotConnected,
        }

        let mut route_added = false;

        let action = 'step: {
            let Some(dev) = self.devices.get_mut(&device_id) else {
                break 'step Action::NotConnected;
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
            let (transfer_caps, partial_requires_full_frame, drive_mode_supports_rect) =
                dev.effective_upload_capabilities(active_drive_mode);
            let Some(active) = dev.active.as_mut() else {
                break 'step Action::NotConnected;
            };
            if matches!(active.phase, ActivePhase::RunningDriver { .. }) {
                break 'step Action::AlreadyRunning;
            }
            if active.step_index >= active.steps.len() {
                break 'step Action::NotConnected;
            }

            let max_payload = active
                .chosen_route
                .and_then(|rid| dev.routes.iter().find(|r| r.route_id == rid))
                .map_or(DEFAULT_ROUTE_MAX_PAYLOAD, |r| r.capabilities.max_payload);
            let drive_pipe_unsupported = dev.drive_pipe_unsupported;
            let partial_state = dev.partial_state;
            let LinkState::Connected {
                handle, generation, ..
            } = dev.link
            else {
                break 'step Action::NotConnected;
            };

            let uncertain_so_far = active.phase.requires_reconciliation_on_abort();
            let step_idx = active.step_index;
            let is_reconcile = active.is_reconcile;
            let remaining_req = AdmissionRequirements::from_steps(active.remaining_steps());

            match &mut active.steps[step_idx] {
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
                            Action::StartedDriver
                        }
                        Err(r) => Action::Fail(r, uncertain_so_far || plan.abort_uncertain),
                    }
                }
                CompoundStep::WriteConfig(config) => {
                    match ConfigWriteDriver::start(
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
                            Action::StartedDriver
                        }
                        Err(r) => Action::Fail(r, uncertain_so_far),
                    }
                }
                CompoundStep::ReadIdent => {
                    match ReadIdentDriver::start(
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
                            Action::StartedDriver
                        }
                        Err(r) => Action::Fail(r, uncertain_so_far),
                    }
                }
                CompoundStep::UploadImage(spec) => {
                    let uncompressed_size = match u32::try_from(spec.frame_bytes.len()) {
                        Ok(n) => n,
                        Err(_) => {
                            break 'step Action::Fail(
                                FailureReason::Protocol("image exceeds u32".into()),
                                uncertain_so_far,
                            );
                        }
                    };
                    let input = step_plan::upload_plan_input_from_spec(
                        active.job_id.0,
                        now_ms,
                        &self.config,
                        max_payload,
                        transfer_caps,
                        supports_fast_refresh,
                        partial_requires_full_frame,
                        drive_mode_supports_rect,
                        drive_pipe_unsupported,
                        partial_state,
                        spec,
                        uncompressed_size,
                    );
                    let plan = match step_plan::plan_upload_attempt(&input) {
                        Ok(p) => p,
                        Err(err) => {
                            break 'step Action::Fail(err.into_failure_reason(), uncertain_so_far);
                        }
                    };
                    let payload =
                        UploadPreparedPayload::Fresh(core::mem::take(&mut spec.frame_bytes));
                    match step_plan::prepare_upload_driver(plan, payload, &self.config) {
                        Ok((drv, fallback_permit)) => {
                            active.phase = ActivePhase::running_driver_with_fallback(
                                RunningStepKind::Normal,
                                drv,
                                fallback_permit,
                            );
                            Action::StartedDriver
                        }
                        Err(r) => Action::Fail(r, uncertain_so_far),
                    }
                }
                CompoundStep::AwaitNextStep => {
                    active.phase = ActivePhase::AwaitingNextStep {
                        idle_deadline: now_ms
                            .saturating_add(self.config.reservation_idle_timeout_ms),
                    };
                    Action::PauseForNextStep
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
                            Action::StartedDriver
                        }
                        Err(r) => Action::Fail(r, uncertain_so_far || plan.abort_uncertain),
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
                            break 'step Action::Fail(err.into_failure_reason(), uncertain_so_far);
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
                                break 'step Action::Fail(
                                    FailureReason::Protocol("route id counter exhausted".into()),
                                    uncertain_so_far,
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
                    Action::DisconnectForReconnect(handle, generation)
                }
            }
        };

        if route_added {
            self.bump_revision();
        }

        match action {
            Action::AlreadyRunning => StageOutcome::Proceed,
            Action::NotConnected => StageOutcome::Yield,
            Action::StartedDriver => {
                self.publish_stage(device_id);
                StageOutcome::Proceed
            }
            Action::PauseForNextStep => {
                self.publish_stage(device_id);
                StageOutcome::Yield
            }
            Action::DisconnectForReconnect(handle, generation) => {
                self.publish_stage(device_id);
                effects.push(CoordinatorEffect::Disconnect {
                    device_id,
                    handle,
                    generation,
                });
                StageOutcome::Yield
            }
            Action::Fail(reason, uncertain) => {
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

    fn poll_active_driver(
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
        if let Some(dev) = self.devices.get_mut(&device_id) {
            if let Some(active) = dev.active.as_mut() {
                if !poll.transmits.is_empty() {
                    active.route_pinned = true;
                }
                if let ActivePhase::RunningDriver {
                    in_flight_writes,
                    driver_deadline,
                    ..
                } = &mut active.phase
                {
                    *driver_deadline = poll.next_deadline;
                    for (write_id, tx) in write_ids.into_iter().zip(poll.transmits) {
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
        }

        self.apply_driver_progress(device_id, now_ms, poll.progress, effects)
    }

    fn apply_driver_progress(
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
                let fallback_res: Option<Result<(), (FailureReason, bool)>> =
                    self.devices.get_mut(&device_id).map(|dev| {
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
                        let (transfer_caps, partial_requires_full_frame, drive_mode_supports_rect) =
                            dev.effective_upload_capabilities(active_drive_mode);
                        let active = dev.active.as_mut().ok_or_else(|| {
                            (
                                FailureReason::Protocol(
                                    "missing active job for direct fallback".into(),
                                ),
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
                                FailureReason::Protocol(
                                    "direct fallback outside RunningDriver phase".into(),
                                ),
                                false,
                            ));
                        };
                        let outcome_uncertain = old_driver.is_outcome_uncertain();
                        let Some(permit) = fallback_permit else {
                            return Err((
                                FailureReason::Protocol(
                                    "fallback permit already consumed or unavailable".into(),
                                ),
                                outcome_uncertain,
                            ));
                        };
                        let receipt = permit
                            .consume(
                                step_plan::FallbackTrigger::DrivePipeUnsupported,
                                outcome_uncertain,
                            )
                            .map_err(|rej| {
                                let uncertain =
                                    matches!(rej, step_plan::FallbackRejected::OutcomeUncertain);
                                (
                                    FailureReason::Protocol(format!(
                                        "direct fallback rejected: {rej:?}"
                                    )),
                                    uncertain,
                                )
                            })?;
                        let Some(payload) = old_driver.into_upload_fallback_payload() else {
                            return Err((
                                FailureReason::Protocol(
                                    "direct fallback on non-upload driver".into(),
                                ),
                                false,
                            ));
                        };
                        let uncompressed_size = match &payload {
                            UploadPreparedPayload::Fallback {
                                raw_bytes: Some(raw),
                                ..
                            } => u32::try_from(raw.len()).map_err(|_| {
                                (FailureReason::Protocol("image exceeds u32".into()), false)
                            })?,
                            _ => {
                                return Err((
                                    FailureReason::Protocol(
                                        "missing raw payload for direct fallback".into(),
                                    ),
                                    false,
                                ));
                            }
                        };
                        let Some(CompoundStep::UploadImage(spec)) =
                            active.steps.get(active.step_index)
                        else {
                            return Err((
                                FailureReason::Protocol(
                                    "direct fallback on non-upload step".into(),
                                ),
                                false,
                            ));
                        };
                        dev.drive_pipe_unsupported = true;
                        let input = step_plan::upload_plan_input_from_spec(
                            active.job_id.0,
                            now_ms,
                            &self.config,
                            max_payload,
                            transfer_caps,
                            supports_fast_refresh,
                            partial_requires_full_frame,
                            drive_mode_supports_rect,
                            true,
                            partial_state,
                            spec,
                            uncompressed_size,
                        );
                        let fb_plan = step_plan::plan_fallback_upload(receipt, &input)
                            .map_err(|e| (e.into_failure_reason(), false))?;
                        let (drv, next_permit) =
                            step_plan::prepare_upload_driver(fb_plan, payload, &self.config)
                                .map_err(|r| (r, false))?;
                        active.phase =
                            ActivePhase::running_driver_with_fallback(step_kind, drv, next_permit);
                        Ok(())
                    });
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

    /// Applies device-level state updates (capabilities, identity verification, alias
    /// persistence, partial ETag commits, recovery obligations) for a completed driver step.
    /// Returns `Ok(true)` when the step may advance, `Ok(false)` if the device disappeared,
    /// or `Err(FailureReason)` when post-reconnect identity verification failed.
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
                } => {
                    if raw_config.is_empty() {
                        dev.drive_caps = None;
                        dev.drive_modes.clear();
                        dev.calibrations.clear();
                        dev.gray4_code_map = None;
                        dev.config_metadata = None;
                        dev.drive_pipe_unsupported = false;
                        dev.transfer_caps = state::DEFAULT_TRANSFER_CAPS;
                        dev.partial_state
                            .invalidate(InvalidationReason::DeviceChanged);
                        self.storage
                            .save_partial_state(&storage_key, dev.partial_state);
                    } else {
                        let mut next_tc =
                            config_transfer_caps.unwrap_or(state::DEFAULT_TRANSFER_CAPS);
                        dev.config_metadata = parse_config_device_metadata(raw_config);
                        if let Some(caps) = capabilities {
                            dev.drive_caps = Some(*caps);
                            dev.drive_modes =
                                parse_drive_mode_summaries(raw_config, caps.color_scheme());
                            dev.calibrations = parse_calibration_summaries(raw_config);
                            dev.gray4_code_map = parse_gray4_code_map(raw_config);
                            dev.drive_pipe_unsupported = false;
                        } else {
                            // Non-empty config without drive-mode capabilities invalidates stale
                            // cached capabilities so they cannot authorize future uploads (R6).
                            dev.drive_caps = None;
                            dev.drive_modes.clear();
                            dev.calibrations.clear();
                            dev.gray4_code_map = None;
                            next_tc.supports_partial = false;
                            dev.partial_state
                                .invalidate(InvalidationReason::DeviceChanged);
                            self.storage
                                .save_partial_state(&storage_key, dev.partial_state);
                        }
                        dev.transfer_caps = next_tc;
                        if config_panel.is_some()
                            && dev.apply_identity_observation(None, config_panel)
                        {
                            for r in &mut dev.routes {
                                r.verified = false;
                            }
                        }
                        if is_reconcile_step && capabilities.is_some() {
                            dev.needs_config_reconciliation = false;
                            self.storage.clear_recovery_obligation(
                                &storage_key,
                                RecoveryObligation::ValidateConfiguration,
                            );
                        }
                    }
                }
                StepResult::IdentRead { target, panel, .. } => {
                    let IdentityConflict {
                        target_differs,
                        panel_differs,
                    } = dev.identity_conflicts(Some(*target), *panel);
                    if let Some(staged_rid) = verifying_reconnect {
                        if panel.is_none() || target_differs || panel_differs {
                            reconnect_mismatch = true;
                        } else {
                            let _ = dev.apply_identity_observation(Some(*target), *panel);
                            dev.partial_state.invalidate(InvalidationReason::Reboot);
                            self.storage
                                .save_partial_state(&storage_key, dev.partial_state);
                            if let Some(rid) = staged_rid {
                                let can_verify = dev.hw_confirmed_routes.contains(&rid)
                                    && dev.provisional_conflicts.is_empty();
                                if can_verify {
                                    if let Some(r) =
                                        dev.routes.iter_mut().find(|r| r.route_id == rid)
                                    {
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
                            if !chosen_verified && tail_mutates {
                                reconnect_mismatch = true;
                            }
                        }
                    } else if dev.apply_identity_observation(Some(*target), *panel) {
                        for r in &mut dev.routes {
                            r.verified = false;
                        }
                    }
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

    /// Publishes the classified step result and advances the active compound pipeline
    /// back to [`ActivePhase::Ready`] for the next step.
    fn advance_completed_step(&mut self, device_id: DeviceId, now_ms: u64, step_res: StepResult) {
        if let Some(dev) = self.devices.get_mut(&device_id) {
            if let Some(active) = dev.active.as_mut() {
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
                        step_plan::classify_completed_step_result(
                            &kind,
                            active.chosen_route,
                            step_res,
                        )
                    }
                    _ => Some(step_res),
                };
                if let Some(res) = completed {
                    active.step_results.push(res);
                }
                active.step_index += 1;
            }
        }
        self.bump_revision();
    }

    /// Retires the active link (if connected) before publishing `outcome`, or finishes
    /// immediately if disconnected/connecting. Returns `true` if the device entered
    /// [`LinkState::CleaningUp`] (job still active awaiting teardown), or `false` if
    /// the job has already finished.
    fn retire_link_and_finish(
        &mut self,
        device_id: DeviceId,
        now_ms: u64,
        outcome: TerminalOutcome,
        effects: &mut Vec<CoordinatorEffect>,
    ) -> bool {
        if !self.devices.contains_key(&device_id) {
            return false;
        }
        match self.begin_job_retirement(
            device_id,
            now_ms,
            CleanupOutcome::Pending(outcome),
            false,
            effects,
        ) {
            retirement::RetirementStart::EnteredCleaning => {
                self.publish_stage(device_id);
                self.bump_revision();
                true
            }
            retirement::RetirementStart::FinishImmediately(outcome) => {
                self.finish_active_job(device_id, now_ms, outcome, effects);
                false
            }
        }
    }

    fn finish_active_job(
        &mut self,
        device_id: DeviceId,
        now_ms: u64,
        outcome: TerminalOutcome,
        effects: &mut Vec<CoordinatorEffect>,
    ) {
        let storage_key = self.storage_key_for(device_id);
        let Some(dev) = self.devices.get_mut(&device_id) else {
            return;
        };
        let Some(active) = dev.active.take() else {
            return;
        };

        // Detach any staged reconnect route on abnormal termination.
        if !matches!(outcome, TerminalOutcome::Completed(_)) {
            if let Some(staged_rid) = active
                .staged_route_id
                .or_else(|| active.phase.staged_route_id())
            {
                if let Some(pos) = dev.routes.iter().position(|r| r.route_id == staged_rid) {
                    let removed = dev.routes.remove(pos);
                    dev.hw_confirmed_routes.remove(&staged_rid);
                    self.registry.unbind_route(&removed.kind);
                }
            }
        }

        let outcome = outcome.with_route_diagnostics(active.chosen_route, active.attempted_routes);

        if outcome.is_uncertain() {
            dev.needs_config_reconciliation = true;
            dev.partial_state.invalidate(InvalidationReason::Reconnect);
            self.storage
                .save_partial_state(&storage_key, dev.partial_state);
            self.storage.save_recovery_record(RecoveryRecord {
                job_id: active.job_id,
                key: storage_key.clone(),
                step_index: active.step_index,
                obligation: RecoveryObligation::ValidateConfiguration,
                reason: "uncertain terminal outcome".into(),
                recorded_at_ms: now_ms,
            });
            if active.phase.commit_uncertain()
                || matches!(outcome, TerminalOutcome::UnknownDeviceOutcome { .. })
            {
                dev.needs_display_baseline = true;
                self.storage.save_recovery_record(RecoveryRecord {
                    job_id: active.job_id,
                    key: storage_key,
                    step_index: active.step_index,
                    obligation: RecoveryObligation::ConfirmDisplayBaseline,
                    reason: "uncertain display commit".into(),
                    recorded_at_ms: now_ms,
                });
            }
        }

        self.record_job_terminal(now_ms, active.job_id, active.caller, outcome, effects);
        self.bump_revision();
    }
}

fn parse_drive_mode_summaries(raw_config: &[u8], default_scheme: u8) -> Vec<DriveModeSummary> {
    let Ok(env) = od_proto::config::FlexEnvelope::parse(raw_config) else {
        return Vec::new();
    };
    let mut decoder = crate::raw_deflate::ZlibRsRawDeflateDecoder;
    let mut scratch = [0u8; od_proto::drive_modes::MODE_SEQUENCE_OUTPUT_MAX];
    let mut modes = Vec::new();
    for item in env
        .tlvs()
        .iter_of::<od_proto::generated::tlv_schema::DisplayMode<'_>>()
    {
        let Ok((_, mode)) = item else { continue };
        if mode.instance_number() != 0 {
            continue;
        }
        let raw_name = mode.mode_name();
        let name_len = raw_name
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(raw_name.len());
        let name = String::from_utf8_lossy(&raw_name[..name_len]).into_owned();
        let color_scheme = if mode.color_scheme() == 0xff {
            default_scheme
        } else {
            mode.color_scheme()
        };
        let configured = od_proto::drive_modes::ConfiguredDriveMode::from_flex_with_decoder(
            &env,
            0,
            mode.mode_index(),
            &mut decoder,
            Some(&mut scratch),
        )
        .ok()
        .flatten();
        let requires_old_and_new_planes =
            configured.is_some_and(|m| m.requires_old_and_new_planes());
        let supports_rectangle = configured.is_some_and(|m| m.supports_rectangle());
        let rectangle_requires_full_frame = configured.is_some_and(|m| {
            matches!(
                m.rectangle_support(),
                od_proto::drive_modes::RectangleModeSupport::FullFrameOnly
            )
        });
        modes.push(DriveModeSummary {
            mode_index: mode.mode_index(),
            name,
            color_scheme,
            passes: mode.passes().max(1),
            requires_old_and_new_planes,
            supports_rectangle,
            rectangle_requires_full_frame,
        });
    }
    modes
}

fn parse_calibration_summaries(raw_config: &[u8]) -> Vec<types::CalibrationSummary> {
    const CAL_FLAG_MEASURED: u8 = 0x01;
    const CAL_FLAG_CODE_WIDTH_MASK: u8 = 0x06;

    let Ok(env) = od_proto::config::FlexEnvelope::parse(raw_config) else {
        return Vec::new();
    };
    let mut calibrations = Vec::new();
    for item in env
        .tlvs()
        .iter_of::<od_proto::generated::tlv_schema::DisplayCalibration<'_>>()
    {
        let Ok((_, cal)) = item else { continue };
        if cal.instance_number() != 0 {
            continue;
        }
        // Per opendisplay_structs.h 2.10, CODES_3BIT | CODES_4BIT together are invalid.
        if (cal.cal_flags() & CAL_FLAG_CODE_WIDTH_MASK) == CAL_FLAG_CODE_WIDTH_MASK {
            continue;
        }
        let entries = (0..cal.entry_count())
            .filter_map(|i| cal.entry(i))
            .map(|e| types::CalibrationEntrySummary {
                code: e.codes,
                lab_x100: e.lab_x100,
            })
            .collect();
        calibrations.push(types::CalibrationSummary {
            mode_index: cal.mode_index(),
            cal_flags: cal.cal_flags(),
            measured: (cal.cal_flags() & CAL_FLAG_MEASURED) != 0,
            entries,
        });
    }
    calibrations
}

fn parse_gray4_code_map(raw_config: &[u8]) -> Option<[u8; 4]> {
    let env = od_proto::config::FlexEnvelope::parse(raw_config).ok()?;
    for item in env
        .tlvs()
        .iter_of::<od_proto::generated::tlv_schema::DisplayPanel<'_>>()
    {
        let Ok((_, panel)) = item else { continue };
        if panel.instance_number() != 0 {
            continue;
        }
        if u32::from(panel.panel_flags())
            & od_proto::generated::wire_constants::OD_PANEL_FLAG_GRAY4_MAP
            != 0
        {
            let map = *panel.code_map();
            let mut seen = [false; 4];
            let valid = map.iter().all(|&c| {
                let idx = usize::from(c);
                idx < 4 && !core::mem::replace(&mut seen[idx], true)
            });
            if valid {
                return Some(map);
            }
        }
        break;
    }
    for item in env
        .tlvs()
        .iter_of::<od_proto::generated::tlv_schema::DisplayConfigRef<'_>>()
    {
        let Ok((_, display)) = item else { continue };
        if display.instance_number() != 0 {
            continue;
        }
        if matches!(
            od_proto::generated::wire_constants::PanelIC::from_wire(u32::from(
                display.panel_ic_type()
            )),
            Some(
                od_proto::generated::wire_constants::PanelIC::Ep426800x4804gray
                    | od_proto::generated::wire_constants::PanelIC::Ep368792x5284gray
            )
        ) {
            return Some([3, 2, 1, 0]);
        }
        break;
    }
    None
}

fn decode_nul_trimmed_utf8(bytes: &[u8]) -> Option<String> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let s = core::str::from_utf8(&bytes[..end]).ok()?.trim();
    if s.is_empty() {
        None
    } else {
        Some(s.to_owned())
    }
}

fn manufacturer_id_display_name(id: u16) -> Option<&'static str> {
    use od_proto::generated::wire_constants::ManufacturerId;
    match ManufacturerId::from_wire(u32::from(id))? {
        ManufacturerId::Diy => Some("DIY"),
        ManufacturerId::Seeed => Some("Seeed Studio"),
        ManufacturerId::Waveshare => Some("Waveshare"),
        ManufacturerId::Sol => Some("Sol"),
        ManufacturerId::Opendisplay => Some("OpenDisplay"),
        ManufacturerId::Soldered => Some("Soldered"),
        ManufacturerId::GoodDisplay => Some("Good Display"),
        ManufacturerId::Rockbase => Some("Rockbase"),
        ManufacturerId::Paperlesspaper => Some("paperlesspaper"),
    }
}

fn compute_diagonal_tenths_inch(width_mm: u16, height_mm: u16) -> u16 {
    if width_mm == 0 || height_mm == 0 {
        return 0;
    }
    let diag_mm_sq =
        u64::from(width_mm) * u64::from(width_mm) + u64::from(height_mm) * u64::from(height_mm);
    // Compute hundredths of an inch via integer sqrt, then round to nearest tenth.
    let hundredths_sq = (diag_mm_sq.saturating_mul(1_000_000) + 32_258) / 64_516;
    let hundredths = hundredths_sq.isqrt();
    let tenths = (hundredths + 5) / 10;
    u16::try_from(tenths).unwrap_or(u16::MAX)
}

pub(crate) fn parse_config_device_metadata(
    raw_config: &[u8],
) -> Option<types::ConfigDeviceMetadata> {
    use od_proto::generated::tlv_schema::{
        DataExtendedRef, DisplayConfigRef, ManufacturerDataRef, PowerOptionRef,
    };

    let Ok(env) = od_proto::config::FlexEnvelope::parse(raw_config) else {
        return None;
    };

    let mut meta = types::ConfigDeviceMetadata::default();

    for item in env.tlvs().iter_of::<DataExtendedRef<'_>>() {
        let Ok((_, ext)) = item else { continue };
        meta.manufacturer_name = decode_nul_trimmed_utf8(ext.manufacturer_name());
        meta.model_name = decode_nul_trimmed_utf8(ext.model_name());
        meta.friendly_name = decode_nul_trimmed_utf8(ext.friendly_name());
        meta.device_location = decode_nul_trimmed_utf8(ext.device_location());
        break;
    }

    if meta.manufacturer_name.is_none() {
        for item in env.tlvs().iter_of::<ManufacturerDataRef<'_>>() {
            let Ok((_, mfr)) = item else { continue };
            if let Some(name) = manufacturer_id_display_name(mfr.manufacturer_id()) {
                meta.manufacturer_name = Some(name.to_owned());
            }
            break;
        }
    }

    let mut primary_dims: Option<(u16, u16)> = None;
    let mut first_dims: Option<(u16, u16)> = None;
    let mut display_count: u8 = 0;

    for item in env.tlvs().iter_of::<DisplayConfigRef<'_>>() {
        let Ok((_, display)) = item else { continue };
        display_count = display_count.saturating_add(1);
        let dims = (display.active_width_mm(), display.active_height_mm());
        if first_dims.is_none() {
            first_dims = Some(dims);
        }
        if display.instance_number() == 0 && primary_dims.is_none() {
            primary_dims = Some(dims);
        }
    }

    meta.display_count = display_count;
    if let Some((w_mm, h_mm)) = primary_dims.or(first_dims) {
        meta.active_width_mm = w_mm;
        meta.active_height_mm = h_mm;
        meta.screen_diagonal_tenths_inch = compute_diagonal_tenths_inch(w_mm, h_mm);
    }

    for item in env.tlvs().iter_of::<PowerOptionRef<'_>>() {
        let Ok((_, power)) = item else { continue };
        meta.power_mode_wire = Some(power.power_mode());
        meta.capacity_estimator_wire = Some(power.capacity_estimator());
        break;
    }

    let has_any = meta.friendly_name.is_some()
        || meta.model_name.is_some()
        || meta.manufacturer_name.is_some()
        || meta.device_location.is_some()
        || meta.active_width_mm > 0
        || meta.active_height_mm > 0
        || meta.display_count > 0
        || meta.capacity_estimator_wire.is_some()
        || meta.power_mode_wire.is_some();
    if has_any {
        Some(meta)
    } else {
        None
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod metadata_tests {
    use super::parse_config_device_metadata;
    use od_proto::config::FlexBuilder;
    use od_proto::generated::tlv_schema::{
        DataExtended, DisplayConfig, ManufacturerData, PowerOption, SystemConfig,
    };

    #[test]
    fn parse_config_device_metadata_extracts_names_mfr_diagonal_and_display_count() {
        let mut buf = [0u8; 512];
        let mut builder = FlexBuilder::new(&mut buf).expect("builder");
        builder.push(&SystemConfig::zeroed()).expect("system");

        let mut mfr = ManufacturerData::zeroed();
        mfr.set_manufacturer_id(2); // Waveshare
        builder.push(&mfr).expect("mfr");

        let mut disp0 = DisplayConfig::zeroed();
        disp0.set_instance_number(0);
        disp0.set_active_width_mm(163);
        disp0.set_active_height_mm(98);
        builder.push(&disp0).expect("disp0");

        let mut disp1 = DisplayConfig::zeroed();
        disp1.set_instance_number(1);
        builder.push(&disp1).expect("disp1");

        let mut ext = DataExtended::zeroed();
        let mut friendly = [0u8; 32];
        friendly[..10].copy_from_slice(b"LivingTag\0");
        ext.set_friendly_name(&friendly);
        let mut loc = [0u8; 32];
        loc[..4].copy_from_slice(b"Desk");
        ext.set_device_location(&loc);
        builder.push(&ext).expect("ext");

        let mut power = PowerOption::zeroed();
        power.set_power_mode(1); // Battery
        power.set_capacity_estimator(4); // LithiumPrimary
        builder.push(&power).expect("power");

        let raw = builder.finish().expect("finish");
        let meta = parse_config_device_metadata(raw).expect("metadata");
        assert_eq!(meta.friendly_name.as_deref(), Some("LivingTag"));
        assert_eq!(meta.device_location.as_deref(), Some("Desk"));
        assert_eq!(meta.manufacturer_name.as_deref(), Some("Waveshare"));
        assert_eq!(meta.model_name, None);
        assert_eq!(meta.active_width_mm, 163);
        assert_eq!(meta.active_height_mm, 98);
        assert_eq!(meta.screen_diagonal_tenths_inch, 75);
        assert_eq!(meta.display_count, 2);
        assert_eq!(meta.power_mode_wire, Some(1));
        assert_eq!(meta.capacity_estimator_wire, Some(4));
    }

    #[test]
    fn seed_cached_snapshot_populates_capabilities_without_probe() {
        use super::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
        use super::ports::MemoryStorage;
        use super::types::{
            ConnectionStateSnapshot, CoordinatorConfig, DeviceSnapshot, RouteCapabilities,
            RouteKind,
        };
        use super::Coordinator;
        use od_proto::direct::TransferCapabilities;
        use od_proto::drive_modes::PartialState;

        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let dev = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: RouteKind::Ble {
                        peripheral_id: "AA:BB:CC:DD:EE:01".to_owned(),
                        address: None,
                    },
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(HardwareKey::Serial("AA:BB:CC:DD:EE:01".to_owned())),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .expect("discovery");

        let cached = DeviceSnapshot {
            device_id: dev,
            display_name: Some("DeskTag".to_owned()),
            target: None,
            panel: Some((800, 480)),
            last_msd: None,
            connection: ConnectionStateSnapshot::Disconnected,
            routes: Vec::new(),
            transfer_capabilities: TransferCapabilities {
                supports_pipe: true,
                supports_compression: true,
                supports_partial: true,
                is_1bpp: true,
            },
            drive_capabilities: None,
            drive_modes: Vec::new(),
            calibrations: Vec::new(),
            gray4_code_map: Some([0, 1, 2, 3]),
            config_metadata: None,
            partial_state: PartialState::default(),
            needs_reconciliation: false,
            needs_display_baseline: false,
            provisional_conflicts: Vec::new(),
            active_job: None,
            queued_jobs: 0,
        };

        coord.seed_cached_snapshot(dev, &cached);
        let snap = coord
            .snapshot()
            .devices
            .into_iter()
            .find(|d| d.device_id == dev)
            .expect("device snapshot");
        assert_eq!(snap.display_name.as_deref(), Some("DeskTag"));
        assert_eq!(snap.panel, Some((800, 480)));
        assert!(snap.transfer_capabilities.supports_partial);
        assert!(snap.transfer_capabilities.is_1bpp);
        assert_eq!(snap.gray4_code_map, Some([0, 1, 2, 3]));
    }
}
