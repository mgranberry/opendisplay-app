//! Discovery ingestion, provisional-to-canonical alias migration, and conflict clearing.

use std::collections::VecDeque;

use od_proto::drive_modes::InvalidationReason;
use od_proto::identity::IdentityError;

use super::identity::{parse_discovery_payload, DiscoveryObservation, HardwareKey};
use super::ports::{RecoveryObligation, Storage, StorageKey};
use super::state::{ActivePhase, DeviceState, LinkState};
use super::types::{
    DeviceId, RejectReason, RouteId, RouteKind, RouteSelection, RouteSnapshot, TerminalOutcome,
};
use super::Coordinator;

impl<S: Storage> Coordinator<S> {
    pub(super) fn storage_key_for(&self, device_id: DeviceId) -> StorageKey {
        if let Some(hw) = self.registry.hardware_for_device(device_id) {
            StorageKey::Hardware(hw.clone())
        } else {
            StorageKey::Provisional(device_id)
        }
    }

    /// Migrate any persisted state/recovery records from `Provisional(prov_id)` into
    /// `Hardware(hw_key)` and synchronize `target_id`'s in-memory `partial_state` and
    /// `needs_reconciliation` with the merged durable state.
    fn migrate_provisional_storage(
        &mut self,
        prov_id: DeviceId,
        target_id: DeviceId,
        hw_key: &StorageKey,
    ) {
        let prov_key = StorageKey::Provisional(prov_id);
        if self.storage.load_partial_state(hw_key).is_none() {
            if let Some(ps) = self.storage.load_partial_state(&prov_key) {
                self.storage.save_partial_state(hw_key, ps);
            }
        }
        let prov_records = self.storage.load_recovery_records(&prov_key);
        if !prov_records.is_empty() {
            for mut rec in prov_records {
                rec.key = hw_key.clone();
                self.storage.save_recovery_record(rec);
            }
            self.storage.clear_recovery_records(&prov_key);
        }
        let hw_partial = self.storage.load_partial_state(hw_key);
        let hw_records = self.storage.load_recovery_records(hw_key);
        let hw_needs_cfg = hw_records
            .iter()
            .any(|r| r.obligation == RecoveryObligation::ValidateConfiguration);
        let hw_needs_disp = hw_records
            .iter()
            .any(|r| r.obligation == RecoveryObligation::ConfirmDisplayBaseline);
        if let Some(dev) = self.devices.get_mut(&target_id) {
            if let Some(ps) = hw_partial {
                dev.partial_state = ps;
            }
            if hw_needs_cfg {
                dev.needs_config_reconciliation = true;
            }
            if hw_needs_disp {
                dev.needs_display_baseline = true;
            }
        }
    }

    /// Ingest a discovery observation using the coordinator's latest observed monotonic clock.
    /// Prefer [`Self::ingest_discovery_at`] when an explicit timestamp is available.
    pub fn ingest_discovery(
        &mut self,
        obs: DiscoveryObservation<'_>,
    ) -> Result<DeviceId, IdentityError> {
        let now_ms = self.last_now_ms;
        self.ingest_discovery_at(now_ms, obs)
    }

    /// Ingest a discovery observation at monotonic timestamp `now_ms`, returning `Err` on
    /// malformed wire payload.
    pub fn ingest_discovery_at(
        &mut self,
        now_ms: u64,
        obs: DiscoveryObservation<'_>,
    ) -> Result<DeviceId, IdentityError> {
        let now_ms = self.observe_now(now_ms);
        if obs.route_kind.metadata_bytes() > self.config.max_metadata_string_bytes
            || obs
                .display_name
                .as_ref()
                .is_some_and(|n| n.len() > self.config.max_metadata_string_bytes)
        {
            return Err(IdentityError::InvalidLength);
        }
        let parsed = parse_discovery_payload(obs.payload)?;
        let observed_target = parsed.target.or(obs.target_hint);
        let observed_panel = parsed.panel.or(obs.panel_hint);

        let hw_device = obs
            .hardware_key
            .as_ref()
            .and_then(|k| self.registry.lookup_by_hardware(k));
        let route_device = self.registry.lookup_by_route(&obs.route_kind);

        // True alias reconciliation (C3): if route was provisional on old_id and hardware_key
        // resolves to canonical_id, migrate the route (preserving its RouteId when canonical_id
        // does not already have that RouteKind), cleanly terminate any active job bound to that
        // route, and migrate queued jobs without rewriting Explicit routes to Automatic.
        // If old_id already owns a distinct HardwareKey (e.g. DHCP IP reuse), only detach the
        // reassigned route without migrating unrelated jobs or storage onto canonical_id.
        let mut reused_route_id = None;
        let mut route_device = route_device;
        if let (Some(old_id), Some(hw)) = (route_device, obs.hardware_key.as_ref()) {
            match hw_device {
                Some(canonical_id) if canonical_id != old_id => {
                    if self.registry.hardware_for_device(old_id).is_none() {
                        reused_route_id = self.reconcile_provisional_device_into_canonical(
                            now_ms,
                            old_id,
                            canonical_id,
                            &obs.route_kind,
                            hw,
                        );
                    } else {
                        self.detach_reassigned_route(now_ms, old_id, &obs.route_kind);
                    }
                    route_device = None;
                }
                None => {
                    if let Some(old_hw) = self.registry.hardware_for_device(old_id) {
                        if old_hw != hw {
                            // DHCP IP reuse onto a brand-new hardware key: detach from old_id
                            // and allocate a fresh device for the new hardware key.
                            self.detach_reassigned_route(now_ms, old_id, &obs.route_kind);
                            route_device = None;
                        }
                    }
                }
                _ => {}
            }
        }

        // A reassigned endpoint must stay detached even if allocation fails.
        // Check capacity before publishing a new device, hardware key or alias.
        if route_device.is_none()
            && reused_route_id.is_none()
            && !self.registry.has_route_id_capacity()
        {
            return Err(IdentityError::InvalidLength);
        }

        let device_id = match hw_device.or(route_device) {
            Some(id) => id,
            None => {
                let id = self
                    .registry
                    .alloc_device_id()
                    .ok_or(IdentityError::InvalidLength)?;
                let sk = obs
                    .hardware_key
                    .as_ref()
                    .map_or(StorageKey::Provisional(id), |hw| {
                        StorageKey::Hardware(hw.clone())
                    });
                let partial = self.storage.load_partial_state(&sk).unwrap_or_default();
                let records = self.storage.load_recovery_records(&sk);
                let needs_cfg = records
                    .iter()
                    .any(|r| r.obligation == RecoveryObligation::ValidateConfiguration);
                let needs_disp = records
                    .iter()
                    .any(|r| r.obligation == RecoveryObligation::ConfirmDisplayBaseline);
                self.devices
                    .insert(id, DeviceState::new(id, partial, needs_cfg, needs_disp));
                id
            }
        };

        let mut has_matching_hw = false;
        if let Some(hw) = obs.hardware_key {
            if let Some(existing_hw) = self.registry.hardware_for_device(device_id) {
                if existing_hw == &hw {
                    has_matching_hw = true;
                } else if let Some(dev) = self.devices.get_mut(&device_id) {
                    dev.provisional_conflicts
                        .push("hardware key mismatch on existing route".into());
                }
            } else {
                let hw_key = StorageKey::Hardware(hw.clone());
                self.registry.bind_hardware(hw, device_id);
                self.migrate_provisional_storage(device_id, device_id, &hw_key);
                has_matching_hw = true;
            }
        }
        self.registry.bind_route(obs.route_kind.clone(), device_id);

        let storage_key = self.storage_key_for(device_id);
        let mut newly_verified_alias: Option<(RouteId, RouteKind)> = None;
        if let Some(dev) = self.devices.get_mut(&device_id) {
            if let Some(name) = obs.display_name {
                if dev.display_name.is_none() {
                    dev.display_name = Some(name);
                }
            }
            let mut reboot_invalidated = false;
            if let Some(msd) = parsed.msd {
                dev.last_msd = Some(msd);
                if matches!(
                    msd.format,
                    od_proto::identity::MsdFormat::V1 { flags, .. } if flags.reboot_flag()
                ) {
                    dev.partial_state.invalidate(InvalidationReason::Reboot);
                    reboot_invalidated = true;
                }
            }
            let _ = dev.apply_identity_observation(observed_target, observed_panel);

            let conflicted = !dev.provisional_conflicts.is_empty();
            if conflicted {
                for r in &mut dev.routes {
                    r.verified = false;
                }
            }

            let updated_route_id;
            if let Some(pos) = dev.routes.iter().position(|r| r.kind == obs.route_kind) {
                updated_route_id = dev.routes[pos].route_id;
                let staged = dev.is_route_staged(updated_route_id);
                let route_mut = &mut dev.routes[pos];
                let was_verified = route_mut.verified;
                route_mut.capabilities = obs.route_caps;
                // While a candidate route is staged for post-reconnect verification,
                // discovery records hardware evidence only and never promotes or persists
                // the alias prematurely.
                let now_verified = if conflicted || staged {
                    false
                } else if has_matching_hw {
                    true
                } else {
                    was_verified
                };
                route_mut.verified = now_verified;
                if !was_verified && now_verified {
                    newly_verified_alias = Some((updated_route_id, obs.route_kind));
                }
            } else {
                let now_verified = has_matching_hw && !conflicted;
                let route_id = match reused_route_id {
                    Some(id) => id,
                    None => self
                        .registry
                        .alloc_route_id()
                        .ok_or(IdentityError::InvalidLength)?,
                };
                updated_route_id = route_id;
                dev.routes.push(RouteSnapshot {
                    route_id,
                    kind: obs.route_kind.clone(),
                    capabilities: obs.route_caps,
                    verified: now_verified,
                });
                if now_verified {
                    newly_verified_alias = Some((route_id, obs.route_kind));
                }
            }
            if has_matching_hw {
                dev.hw_confirmed_routes.insert(updated_route_id);
            }
            if reboot_invalidated {
                self.storage
                    .save_partial_state(&storage_key, dev.partial_state);
            }
        }

        if let Some((route_id, kind)) = newly_verified_alias {
            self.storage
                .save_verified_alias(&storage_key, route_id, kind);
        }

        self.bump_revision();
        self.check_invariants_if_debug();
        Ok(device_id)
    }

    /// Safely remove `detached_kind` from `old_id`, tearing down any live link using that route
    /// (without re-emitting teardown if already `CleaningUp`), aborting any active job bound to
    /// the route (or left without routes), and returning `(removed_route_ids, extracted_queue)`.
    fn detach_route_from_device(
        &mut self,
        now_ms: u64,
        old_id: DeviceId,
        detached_kind: &RouteKind,
        abort_reason: &str,
    ) -> (Vec<RouteId>, VecDeque<super::state::QueuedJob>) {
        let mut active_to_abort = false;
        let mut extracted_queue = VecDeque::new();
        let mut removed_ids = Vec::new();

        if let Some(old_dev) = self.devices.get_mut(&old_id) {
            removed_ids = old_dev
                .routes
                .iter()
                .filter(|r| &r.kind == detached_kind)
                .map(|r| r.route_id)
                .collect();
            old_dev.routes.retain(|r| &r.kind != detached_kind);
            for rid in &removed_ids {
                old_dev.hw_confirmed_routes.remove(rid);
            }

            let link_uses_detached = match old_dev.link {
                LinkState::Connecting { route_id, .. }
                | LinkState::Connected { route_id, .. }
                | LinkState::CleaningUp { route_id, .. } => removed_ids.contains(&route_id),
                LinkState::Disconnected => false,
            };
            if link_uses_detached {
                if !matches!(
                    old_dev.link,
                    LinkState::CleaningUp {
                        ordered_drain: None,
                        ..
                    }
                ) {
                    old_dev
                        .link
                        .push_teardown_effects(old_id, &mut self.housekeeping_effects);
                }
                old_dev.link = LinkState::Disconnected;
            }

            if let Some(active) = old_dev.active.as_ref() {
                let uses_removed = active
                    .chosen_route
                    .is_some_and(|rid| removed_ids.contains(&rid));
                if link_uses_detached || uses_removed || old_dev.routes.is_empty() {
                    active_to_abort = true;
                }
            }

            if active_to_abort {
                match old_dev.link {
                    LinkState::Connecting { .. } | LinkState::Connected { .. } => {
                        old_dev
                            .link
                            .push_teardown_effects(old_id, &mut self.housekeeping_effects);
                        old_dev.link = LinkState::Disconnected;
                    }
                    LinkState::CleaningUp {
                        ordered_drain: Some(_),
                        ..
                    } => {
                        old_dev
                            .link
                            .push_teardown_effects(old_id, &mut self.housekeeping_effects);
                        old_dev.link = LinkState::Disconnected;
                    }
                    LinkState::CleaningUp {
                        ordered_drain: None,
                        ..
                    } => {
                        old_dev.link = LinkState::Disconnected;
                    }
                    LinkState::Disconnected => {}
                }
            }

            if old_dev.routes.is_empty() {
                extracted_queue = core::mem::take(&mut old_dev.queue);
            } else {
                let mut remaining = VecDeque::new();
                for q in old_dev.queue.drain(..) {
                    if let RouteSelection::Explicit(rid) = q.route {
                        if removed_ids.contains(&rid) {
                            extracted_queue.push_back(q);
                            continue;
                        }
                    }
                    remaining.push_back(q);
                }
                old_dev.queue = remaining;
            }
        }

        if active_to_abort {
            let outcome = self
                .devices
                .get(&old_id)
                .and_then(|d| d.active.as_ref())
                .map_or(
                    TerminalOutcome::Disconnected {
                        outcome_uncertain: false,
                        chosen_route: None,
                        attempted_routes: Vec::new(),
                    },
                    |a| match &a.phase {
                        ActivePhase::CleaningUp(cleanup) => cleanup.clone().resolve(false),
                        other => other.disconnect_outcome(abort_reason),
                    },
                );
            let mut eff = Vec::new();
            self.finish_active_job(old_id, now_ms, outcome, &mut eff);
            self.housekeeping_effects.extend(eff);
        }

        (removed_ids, extracted_queue)
    }

    fn detach_reassigned_route(
        &mut self,
        now_ms: u64,
        old_id: DeviceId,
        reassigned_kind: &RouteKind,
    ) {
        let (_removed_ids, affected_queue) = self.detach_route_from_device(
            now_ms,
            old_id,
            reassigned_kind,
            "route reassigned to another hardware device during active operation",
        );
        for q in affected_queue {
            let mut eff = Vec::new();
            self.record_job_terminal(
                now_ms,
                q.job_id,
                q.caller,
                TerminalOutcome::Rejected(RejectReason::RouteUnavailable),
                &mut eff,
            );
            self.housekeeping_effects.extend(eff);
        }
        if self
            .devices
            .get(&old_id)
            .is_some_and(DeviceState::is_empty_ghost)
        {
            self.devices.remove(&old_id);
            self.registry.unbind_device(old_id);
        }
    }

    fn reconcile_provisional_device_into_canonical(
        &mut self,
        now_ms: u64,
        old_id: DeviceId,
        canonical_id: DeviceId,
        migrated_kind: &RouteKind,
        hw: &HardwareKey,
    ) -> Option<RouteId> {
        let existing_canonical_route_id = self
            .devices
            .get(&canonical_id)
            .and_then(|cdev| cdev.routes.iter().find(|r| &r.kind == migrated_kind))
            .map(|r| r.route_id);

        let (removed_ids, migrated_queue) = self.detach_route_from_device(
            now_ms,
            old_id,
            migrated_kind,
            "provisional route migrated during active operation",
        );

        // Preserve the migrated RouteId when canonical_id does not already have this RouteKind;
        // otherwise remap Explicit(old_rid) onto canonical_id's existing RouteId for this RouteKind.
        let reused_route_id = if existing_canonical_route_id.is_none() {
            removed_ids.first().copied()
        } else {
            None
        };
        let target_route_id = existing_canonical_route_id.or(reused_route_id);

        // Transfer or reject queued jobs from an emptied provisional device onto canonical_id,
        // preserving RouteSelection::Explicit pins onto the migrated route rather than silently
        // rewriting them to Automatic.
        for mut q in migrated_queue {
            if let RouteSelection::Explicit(rid) = q.route {
                if removed_ids.contains(&rid) {
                    if let Some(mapped) = target_route_id {
                        q.route = RouteSelection::Explicit(mapped);
                    }
                }
            }
            let can_accept = self
                .devices
                .get(&canonical_id)
                .ok_or(RejectReason::UnknownDevice)
                .and_then(|cdev| {
                    if cdev.job_count() >= self.config.max_queued_jobs_per_device {
                        return Err(RejectReason::DeviceQueueFull);
                    }
                    if cdev.retained_bytes().saturating_add(q.retained_bytes)
                        > self.config.max_retained_bytes_per_device
                    {
                        return Err(RejectReason::DeviceBytesExceeded);
                    }
                    Ok(())
                });
            match can_accept {
                Ok(()) => {
                    if let Some(cdev) = self.devices.get_mut(&canonical_id) {
                        cdev.queue.push_back(q);
                    }
                }
                Err(reason) => {
                    let mut eff = Vec::new();
                    self.record_job_terminal(
                        now_ms,
                        q.job_id,
                        q.caller,
                        TerminalOutcome::Rejected(reason),
                        &mut eff,
                    );
                    self.housekeeping_effects.extend(eff);
                }
            }
        }

        // Carry over identity metadata & provisional conflicts from old_id onto canonical_id
        // before removing old_id.
        let carried_identity = self.devices.get(&old_id).map(|old_dev| {
            (
                old_dev.target,
                old_dev.panel,
                old_dev.provisional_conflicts.clone(),
            )
        });
        if let Some((old_target, old_panel, old_conflicts)) = carried_identity {
            if let Some(cdev) = self.devices.get_mut(&canonical_id) {
                let conflicted = cdev.apply_identity_observation(old_target, old_panel);
                for c in old_conflicts {
                    if !cdev.provisional_conflicts.contains(&c) {
                        cdev.provisional_conflicts.push(c);
                    }
                }
                if conflicted || !cdev.provisional_conflicts.is_empty() {
                    for r in &mut cdev.routes {
                        r.verified = false;
                    }
                }
            }
        }

        if self
            .devices
            .get(&old_id)
            .is_some_and(DeviceState::is_empty_ghost)
        {
            self.devices.remove(&old_id);
            self.registry.unbind_device(old_id);
        }
        let hw_key = StorageKey::Hardware(hw.clone());
        self.migrate_provisional_storage(old_id, canonical_id, &hw_key);
        reused_route_id
    }

    /// Clear provisional conflicts and mark routes verified only when a hardware key is bound
    /// and the route itself has received independent hardware-key confirmation.
    pub fn clear_provisional_conflicts(&mut self, device_id: DeviceId) {
        if self.registry.hardware_for_device(device_id).is_none() {
            return;
        }
        let storage_key = self.storage_key_for(device_id);
        let mut newly_verified = Vec::new();
        if let Some(dev) = self.devices.get_mut(&device_id) {
            dev.provisional_conflicts.clear();
            let staged_rid = dev.active.as_ref().and_then(|a| a.staged_route_id);
            for r in &mut dev.routes {
                if Some(r.route_id) == staged_rid {
                    continue;
                }
                if !r.verified && dev.hw_confirmed_routes.contains(&r.route_id) {
                    r.verified = true;
                    newly_verified.push((r.route_id, r.kind.clone()));
                }
            }
            self.bump_revision();
        }
        for (rid, kind) in newly_verified {
            self.storage.save_verified_alias(&storage_key, rid, kind);
        }
        self.check_invariants_if_debug();
    }
}
