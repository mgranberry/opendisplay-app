//! Executable runtime invariant oracle for [`Coordinator`].

use std::collections::HashSet;

use super::ports::Storage;
use super::state::{ActivePhase, AuthSlot, LinkState};
use super::types::CompoundStep;
use super::Coordinator;

impl<S: Storage> Coordinator<S> {
    /// Executable invariant oracle verifying conservation of jobs/bytes, route ownership,
    /// verification gating, active-job permissions, `ActivePhase` ↔ `LinkState` consistency,
    /// and absence of ghost devices.
    pub fn debug_check_invariants(&self) {
        assert!(
            self.global_jobs() <= self.config.max_global_jobs,
            "global_jobs {} exceeds max_global_jobs {}",
            self.global_jobs(),
            self.config.max_global_jobs
        );
        assert!(
            self.global_retained_bytes() <= self.config.max_global_retained_bytes,
            "global_retained_bytes {} exceeds max_global_retained_bytes {}",
            self.global_retained_bytes(),
            self.config.max_global_retained_bytes
        );

        let mut seen_route_ids = HashSet::new();
        let mut live_job_ids = HashSet::new();

        for (dev_id, dev) in &self.devices {
            assert_eq!(dev.device_id, *dev_id, "DeviceId key mismatch");
            assert!(
                dev.job_count() <= self.config.max_queued_jobs_per_device,
                "device {:?} job_count {} exceeds max {}",
                dev_id,
                dev.job_count(),
                self.config.max_queued_jobs_per_device
            );
            assert!(
                dev.retained_bytes() <= self.config.max_retained_bytes_per_device,
                "device {:?} retained_bytes {} exceeds max {}",
                dev_id,
                dev.retained_bytes(),
                self.config.max_retained_bytes_per_device
            );
            assert!(
                !dev.is_empty_ghost(),
                "empty ghost device {:?} remained in devices map",
                dev_id
            );

            let has_hw = self.registry.hardware_for_device(*dev_id).is_some();
            for r in &dev.routes {
                assert!(
                    seen_route_ids.insert(r.route_id),
                    "duplicate RouteId {:?}",
                    r.route_id
                );
                assert_eq!(
                    self.registry.lookup_by_route(&r.kind),
                    Some(*dev_id),
                    "registry route lookup mismatch for {:?}",
                    r.kind
                );
                if !has_hw || !dev.provisional_conflicts.is_empty() {
                    assert!(
                        !r.verified,
                        "unkeyed or conflicted device {:?} cannot own verified route {:?}",
                        dev_id, r.route_id
                    );
                }
                if r.verified {
                    assert!(
                        dev.hw_confirmed_routes.contains(&r.route_id),
                        "verified route {:?} on {:?} lacks hw_confirmed_routes entry",
                        r.route_id,
                        dev_id
                    );
                }
            }
            for rid in &dev.hw_confirmed_routes {
                assert!(
                    dev.routes.iter().any(|r| r.route_id == *rid),
                    "hw_confirmed_routes entry {:?} on {:?} missing from routes",
                    rid,
                    dev_id
                );
            }

            match dev.link {
                LinkState::Connecting { route_id, .. } | LinkState::Connected { route_id, .. } => {
                    assert!(
                        dev.routes.iter().any(|r| r.route_id == route_id),
                        "live link on {:?} references missing route {:?}",
                        dev_id,
                        route_id
                    );
                }
                LinkState::Disconnected | LinkState::CleaningUp { .. } => {}
            }

            if let Some(active) = &dev.active {
                assert!(
                    live_job_ids.insert(active.job_id),
                    "duplicate active JobId {:?}",
                    active.job_id
                );
                match &active.phase {
                    ActivePhase::Ready { .. } => {
                        assert!(
                            matches!(
                                dev.link,
                                LinkState::Disconnected | LinkState::Connected { .. }
                            ),
                            "Ready phase on {:?} incompatible with link {:?}",
                            dev_id,
                            dev.link
                        );
                    }
                    ActivePhase::TearingDownPriorLink => {
                        assert!(
                            matches!(
                                dev.link,
                                LinkState::CleaningUp {
                                    handle: Some(_),
                                    permit: None,
                                    ..
                                }
                            ),
                            "TearingDownPriorLink on {:?} requires CleaningUp(Some(handle), permit: None), got {:?}",
                            dev_id,
                            dev.link
                        );
                    }
                    ActivePhase::Connecting { .. }
                    | ActivePhase::ReconnectConnecting {
                        connect_in_flight: true,
                        ..
                    } => {
                        assert!(
                            matches!(dev.link, LinkState::Connecting { .. }),
                            "Connecting phase on {:?} requires LinkState::Connecting, got {:?}",
                            dev_id,
                            dev.link
                        );
                    }
                    ActivePhase::ReconnectConnecting {
                        connect_in_flight: false,
                        ..
                    } => {
                        assert!(
                            matches!(dev.link, LinkState::Disconnected),
                            "ReconnectConnecting(idle) on {:?} requires Disconnected, got {:?}",
                            dev_id,
                            dev.link
                        );
                    }
                    ActivePhase::Authenticating { .. } => {
                        assert!(
                            matches!(
                                dev.link,
                                LinkState::Connected {
                                    auth: AuthSlot::Authenticating { .. },
                                    ..
                                }
                            ),
                            "Authenticating phase on {:?} requires Connected+Authenticating, got {:?}",
                            dev_id,
                            dev.link
                        );
                    }
                    ActivePhase::RunningDriver {
                        in_flight_writes, ..
                    } => {
                        assert!(
                            matches!(dev.link, LinkState::Connected { .. }),
                            "RunningDriver phase on {:?} requires Connected, got {:?}",
                            dev_id,
                            dev.link
                        );
                        assert!(
                            in_flight_writes.len() <= self.config.max_concurrent_pipe_writes.max(1),
                            "in_flight_writes {} exceeds max_concurrent_pipe_writes",
                            in_flight_writes.len()
                        );
                    }
                    ActivePhase::AwaitingNextStep { .. }
                    | ActivePhase::ReconnectDisconnecting { .. } => {
                        assert!(
                            matches!(dev.link, LinkState::Connected { .. }),
                            "phase {:?} on {:?} requires Connected, got {:?}",
                            active.phase.stage(),
                            dev_id,
                            dev.link
                        );
                    }
                    ActivePhase::CleaningUp(_) => {
                        match &dev.link {
                            LinkState::CleaningUp {
                                generation,
                                permit: Some(p),
                                ..
                            } => {
                                assert_eq!(
                                    p.device_id(),
                                    *dev_id,
                                    "RetirementPermit device_id mismatch on {:?}",
                                    dev_id
                                );
                                assert_eq!(
                                    p.job_id(),
                                    active.job_id,
                                    "RetirementPermit job_id mismatch on {:?}",
                                    dev_id
                                );
                                assert_eq!(
                                    p.generation(),
                                    *generation,
                                    "RetirementPermit generation mismatch on {:?}",
                                    dev_id
                                );
                            }
                            other => panic!(
                                "CleaningUp phase on {:?} requires LinkState::CleaningUp with RetirementPermit, got {:?}",
                                dev_id, other
                            ),
                        }
                    }
                }
                if !matches!(active.phase, ActivePhase::CleaningUp(_)) {
                    if active.steps.iter().any(CompoundStep::is_mutating) {
                        assert!(
                            active.permissions.allow_mutate,
                            "active mutating job {:?} lacks allow_mutate",
                            active.job_id
                        );
                    }
                    if let Some(rid) = active.chosen_route {
                        assert!(
                            dev.routes.iter().any(|r| r.route_id == rid),
                            "active job {:?} chosen_route {:?} missing from device {:?}",
                            active.job_id,
                            rid,
                            dev_id
                        );
                    }
                }
            } else {
                assert!(
                    matches!(
                        dev.link,
                        LinkState::Disconnected | LinkState::Connected { .. }
                    ),
                    "idle device {:?} cannot be in transitional link state {:?}",
                    dev_id,
                    dev.link
                );
            }

            for q in &dev.queue {
                assert!(
                    live_job_ids.insert(q.job_id),
                    "duplicate queued JobId {:?}",
                    q.job_id
                );
                if q.spec.is_mutating() {
                    assert!(
                        q.permissions.allow_mutate,
                        "queued mutating job {:?} lacks allow_mutate",
                        q.job_id
                    );
                }
            }
        }

        for (hw, dev_id) in self.registry.iter_hardware() {
            assert!(
                self.devices.contains_key(&dev_id),
                "dangling hardware_to_device entry ({:?} -> {:?}) not in devices map",
                hw,
                dev_id
            );
            assert_eq!(
                self.registry.hardware_for_device(dev_id),
                Some(hw),
                "hardware_to_device / device_to_hardware bijection mismatch for {:?}",
                dev_id
            );
        }
        for (dev_id, hw) in self.registry.iter_device_hardware() {
            assert!(
                self.devices.contains_key(&dev_id),
                "dangling device_to_hardware entry ({:?} -> {:?}) not in devices map",
                dev_id,
                hw
            );
            assert_eq!(
                self.registry.lookup_by_hardware(hw),
                Some(dev_id),
                "device_to_hardware / hardware_to_device bijection mismatch for {:?}",
                hw
            );
        }
        for (route_kind, dev_id) in self.registry.iter_routes() {
            let dev = self.devices.get(&dev_id).unwrap_or_else(|| {
                panic!(
                    "dangling route_key_to_device entry ({:?} -> {:?}) not in devices map",
                    route_kind, dev_id
                )
            });
            assert!(
                dev.routes.iter().any(|r| &r.kind == route_kind),
                "registry route {:?} -> {:?} missing from device routes",
                route_kind,
                dev_id
            );
        }

        self.results.debug_check_invariants(&live_job_ids);
    }
}
