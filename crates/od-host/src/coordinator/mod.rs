//! Portable, executor-independent session multiplexer for `od-host`.
//!
//! ## Architecture
//! - **Synchronous core** ([`Coordinator`]): owns device identity/aliases, per-tag
//!   bounded FIFO queues, single-active-job reservations, route selection/pinning,
//!   connection generations, authorization slot lifecycle, `PartialState`, and
//!   `od-proto` session drivers, split across `submit`, `link_events`, `step_exec`,
//!   `recovery`, `events`, `retirement`, `step_plan`, `turn`, and `discovery`.
//! - **Thin async adapters** ([`async_adapter`]): [`async_adapter::LocalCoordinatorDriver`]
//!   (`!Send`, WASM-compatible) and [`async_adapter::NativeCoordinatorDriver`] (`Send + Sync`)
//!   wrap the exact same `Coordinator` core.
//! - **Deadline tie policy**: `now >= deadline` is expired. `handle_event(now, ...)`
//!   applies expired timers at `now` before processing late events.

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]

pub mod async_adapter;
mod cache;
mod config_meta;
mod discovery;
mod driver;
pub mod events;
pub mod identity;
mod invariants;
mod link_events;
pub mod ports;
mod recovery;
pub mod retirement;
mod routing;
mod state;
mod step_exec;
pub mod step_plan;
mod submit;
mod turn;
pub mod types;

use std::collections::BTreeMap;

use cache::{CacheLookup, ProgressBroker, ResultCache};
#[cfg(test)]
pub(crate) use config_meta::parse_config_device_metadata;
use identity::IdentityRegistry;
use od_proto::direct::TransferCapabilities;
use ports::Storage;
use state::{ActivePhase, AuthSlot, DeviceState, LinkState};
pub use turn::{
    classify_wake_plan, min_live_deadline, resolve_deadline_tie, DeadlineTieOutcome, EffectBatch,
    TurnOutput, WakePlan,
};
use types::{
    AccessError, AuthRequestId, CallerId, ConnectionGeneration, CoordinatorConfig,
    CoordinatorSnapshot, DeviceId, DeviceSnapshot, DrainToken, FailureReason, JobId, JobProgress,
    ProgressUnits, RejectReason, ResultLookup, SnapshotRevision, StepResult, SubscribeError,
    SubscriptionId, WriteId, DEFAULT_ROUTE_MAX_PAYLOAD,
};
pub use types::{CoordinatorEffect, CoordinatorEvent};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StageOutcome {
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
    /// such as [`Self::ingest_discovery`] alias migration.
    pub fn drain_housekeeping_effects(&mut self) -> Vec<CoordinatorEffect> {
        core::mem::take(&mut self.housekeeping_effects)
    }

    pub(crate) fn config(&self) -> &CoordinatorConfig {
        &self.config
    }

    pub(super) fn last_now_ms(&self) -> u64 {
        self.last_now_ms
    }

    pub(super) fn observe_now(&mut self, now_ms: u64) -> u64 {
        self.last_now_ms = self.last_now_ms.max(now_ms);
        self.last_now_ms
    }

    pub(super) fn global_jobs(&self) -> usize {
        self.devices.values().map(DeviceState::job_count).sum()
    }

    pub(super) fn global_retained_bytes(&self) -> usize {
        self.devices
            .values()
            .fold(0usize, |acc, d| acc.saturating_add(d.retained_bytes()))
    }

    pub(super) fn bump_revision(&mut self) {
        self.revision.0 = self.revision.0.saturating_add(1);
    }

    pub(super) fn check_invariants_if_debug(&self) {
        #[cfg(debug_assertions)]
        self.debug_check_invariants();
    }

    pub(super) fn find_active_device(&self, job_id: JobId) -> Option<DeviceId> {
        self.devices.iter().find_map(|(dev_id, dev)| {
            dev.active
                .as_ref()
                .is_some_and(|a| a.job_id == job_id)
                .then_some(*dev_id)
        })
    }

    pub(super) fn alloc_generation(&mut self) -> Result<ConnectionGeneration, RejectReason> {
        let gen = self.next_generation;
        self.next_generation = self
            .next_generation
            .checked_add(1)
            .ok_or(RejectReason::GenerationExhausted)?;
        Ok(ConnectionGeneration(gen))
    }

    pub(super) fn alloc_write_id(&mut self) -> Result<WriteId, FailureReason> {
        let id = WriteId(self.next_write_id);
        let next = self
            .next_write_id
            .checked_add(1)
            .ok_or_else(|| FailureReason::Transport("write id counter exhausted".into()))?;
        self.next_write_id = next;
        Ok(id)
    }

    pub(super) fn alloc_auth_req_id(&mut self) -> Result<AuthRequestId, FailureReason> {
        let id = AuthRequestId(self.next_auth_req_id);
        let next = self
            .next_auth_req_id
            .checked_add(1)
            .ok_or_else(|| FailureReason::AuthFailed("auth request id counter exhausted".into()))?;
        self.next_auth_req_id = next;
        Ok(id)
    }

    pub(super) fn alloc_drain_token(&mut self) -> Option<DrainToken> {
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
    ) -> Option<types::EffectiveUploadCapabilities> {
        self.devices
            .get(&device_id)
            .map(|dev| dev.effective_upload_capabilities(drive_mode))
    }

    pub fn drive_mode_summary(
        &self,
        device_id: DeviceId,
        mode_index: u8,
    ) -> Option<&types::DriveModeSummary> {
        self.devices
            .get(&device_id)?
            .drive_modes
            .iter()
            .find(|m| m.mode_index == mode_index)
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

    /// Returns the `(target, panel, config_hash)` context bound to a device's
    /// displayed baseline (`OD-203` §5.1).
    pub fn device_baseline_context(
        &self,
        device_id: DeviceId,
    ) -> Option<types::DeviceBaselineContext> {
        let dev = self.devices.get(&device_id)?;
        Some(types::DeviceBaselineContext {
            target: dev.target,
            panel: dev.panel,
            config_hash: dev.config_hash,
        })
    }

    /// Seeds a previously committed ETag into a device's `PartialState`.
    pub fn seed_verified_etag(&mut self, device_id: DeviceId, etag: u32) {
        if let Some(dev) = self.devices.get_mut(&device_id) {
            dev.partial_state.record_full_refresh(Some(etag));
            self.bump_revision();
        }
        self.check_invariants_if_debug();
    }

    /// Invalidates a device's cached `PartialState` and persists the invalidation.
    pub fn invalidate_partial_state(
        &mut self,
        device_id: DeviceId,
        reason: od_proto::drive_modes::InvalidationReason,
    ) {
        let storage_key = self.storage_key_for(device_id);
        if let Some(dev) = self.devices.get_mut(&device_id) {
            dev.partial_state.invalidate(reason);
            self.storage
                .save_partial_state(&storage_key, dev.partial_state);
            self.bump_revision();
        }
        self.check_invariants_if_debug();
    }

    /// Positively confirms (or revokes) peer compatibility with pipelined
    /// configured-drive (`0x0085` + `DRIVE_WRITE_FLAG_PIPELINED`) transfers (`OD-203` `R12`).
    ///
    /// Devices default to `false` (Direct `0x0085`) so stock firmware targets that
    /// reject pipelined `0x0085` are never sent unconfirmed pipelined drive starts.
    pub fn set_drive_pipe_confirmed(&mut self, device_id: DeviceId, confirmed: bool) {
        if let Some(dev) = self.devices.get_mut(&device_id) {
            dev.drive_pipe_confirmed = confirmed;
            self.bump_revision();
        }
        self.check_invariants_if_debug();
    }

    /// Seeds previously probed device metadata and capabilities from a cached
    /// [`DeviceSnapshot`] (`OD-154`).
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

    pub fn active_auth_session_tag(&self, device_id: DeviceId) -> Option<u64> {
        match self.devices.get(&device_id)?.link {
            LinkState::Connected {
                auth: AuthSlot::Authenticated { session_tag, .. },
                ..
            } => Some(session_tag),
            _ => None,
        }
    }

    pub fn active_auth_expires_at(&self, device_id: DeviceId) -> Option<u64> {
        match self.devices.get(&device_id)?.link {
            LinkState::Connected {
                auth: AuthSlot::Authenticated { expires_at, .. },
                ..
            } => expires_at,
            _ => None,
        }
    }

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

    pub(super) fn publish_stage(&mut self, device_id: DeviceId) {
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
}

#[cfg(test)]
mod metadata_tests;
