//! Job terminalization and recovery-obligation persistence (`OD-203` `R16`).

use od_proto::drive_modes::InvalidationReason;

use super::ports::{RecoveryObligation, RecoveryRecord, Storage};
use super::retirement;
use super::state::CleanupOutcome;
use super::types::{CallerId, CoordinatorEffect, DeviceId, JobId, TerminalOutcome};
use super::Coordinator;

impl<S: Storage> Coordinator<S> {
    pub(super) fn record_job_terminal(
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

    /// Retires the active link (if connected) before publishing `outcome`, or finishes
    /// immediately if disconnected/connecting.
    pub(super) fn retire_link_and_finish(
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

    pub(super) fn finish_active_job(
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
