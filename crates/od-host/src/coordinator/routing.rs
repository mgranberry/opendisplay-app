//! Pure route-selection and job-admission policy.

use super::state::{DeviceState, LinkState};
use super::types::{
    CallerPermissions, CompoundStep, JobSpec, RejectReason, RouteId, RouteSelection, RouteSnapshot,
};

/// Zero-allocation admission summary derived from a [`JobSpec`] or step slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AdmissionRequirements {
    pub is_mutating: bool,
    pub is_partial_mutation: bool,
    pub requires_encryption: bool,
}

impl AdmissionRequirements {
    pub(crate) fn from_spec(spec: &JobSpec) -> Self {
        Self {
            is_mutating: spec.is_mutating(),
            is_partial_mutation: spec.is_partial_mutation(),
            requires_encryption: spec.requires_encryption(),
        }
    }

    pub(crate) fn from_steps(steps: &[CompoundStep]) -> Self {
        Self {
            is_mutating: steps.iter().any(CompoundStep::is_mutating),
            is_partial_mutation: steps.iter().any(CompoundStep::is_partial_mutation),
            requires_encryption: steps.iter().any(CompoundStep::requires_encryption),
        }
    }

    /// Compute combined requirements if the current step is replaced with `replacement`,
    /// followed by `tail_steps`, without cloning any step payloads.
    pub(crate) fn from_replacement_and_tail(
        replacement: &CompoundStep,
        tail_steps: &[CompoundStep],
    ) -> Self {
        let mut is_mutating = replacement.is_mutating();
        let mut is_partial_mutation = replacement.is_partial_mutation();
        let mut requires_encryption = replacement.requires_encryption();
        for step in tail_steps {
            is_mutating |= step.is_mutating();
            is_partial_mutation |= step.is_partial_mutation();
            requires_encryption |= step.requires_encryption();
        }
        Self {
            is_mutating,
            is_partial_mutation,
            requires_encryption,
        }
    }
}

pub(crate) fn validate_admission(
    dev: &DeviceState,
    permissions: CallerPermissions,
    route: RouteSelection,
    req: AdmissionRequirements,
) -> Result<(), RejectReason> {
    if req.is_mutating && !permissions.allow_mutate {
        return Err(RejectReason::PermissionDenied);
    }
    if req.is_mutating && !dev.provisional_conflicts.is_empty() {
        return Err(RejectReason::ProvisionalConflict);
    }
    if req.is_mutating && dev.needs_config_reconciliation {
        return Err(RejectReason::NeedsReconciliation);
    }
    if req.is_partial_mutation && dev.needs_display_baseline {
        return Err(RejectReason::NeedsReconciliation);
    }
    select_eligible_route(dev, permissions, route, None, req)
        .map(|_| ())
        .ok_or(match route {
            RouteSelection::Explicit(_) => RejectReason::RouteUnavailable,
            RouteSelection::Automatic => {
                if dev.routes.is_empty() {
                    RejectReason::RouteUnavailable
                } else {
                    RejectReason::PermissionDenied
                }
            }
        })
}

pub(crate) fn route_permitted(
    r: &RouteSnapshot,
    permissions: CallerPermissions,
    req: AdmissionRequirements,
) -> bool {
    if !r.capabilities.is_viable_for_kind(&r.kind) {
        return false;
    }
    if req.is_mutating && !r.verified {
        return false;
    }
    if r.kind.is_ble() && !permissions.allow_ble {
        return false;
    }
    if r.kind.is_lan_like() && !permissions.allow_lan {
        return false;
    }
    if req.requires_encryption && !r.capabilities.supports_encryption {
        return false;
    }
    true
}

pub(crate) fn select_eligible_route(
    dev: &DeviceState,
    permissions: CallerPermissions,
    selection: RouteSelection,
    exclude: Option<RouteId>,
    req: AdmissionRequirements,
) -> Option<RouteId> {
    let is_ok = |r: &RouteSnapshot| -> bool {
        Some(r.route_id) != exclude && route_permitted(r, permissions, req)
    };

    match selection {
        RouteSelection::Explicit(id) => dev
            .routes
            .iter()
            .find(|r| r.route_id == id && is_ok(r))
            .map(|r| r.route_id),
        RouteSelection::Automatic => {
            if let LinkState::Connected { route_id, .. } = dev.link {
                if dev
                    .routes
                    .iter()
                    .any(|r| r.route_id == route_id && is_ok(r))
                {
                    return Some(route_id);
                }
            }
            dev.routes
                .iter()
                .filter(|r| is_ok(r) && r.verified && r.kind.is_lan_like())
                .map(|r| r.route_id)
                .next()
                .or_else(|| {
                    dev.routes
                        .iter()
                        .filter(|r| is_ok(r) && r.verified)
                        .map(|r| r.route_id)
                        .next()
                })
                .or_else(|| {
                    dev.routes
                        .iter()
                        .filter(|r| is_ok(r) && r.kind.is_lan_like())
                        .map(|r| r.route_id)
                        .next()
                })
                .or_else(|| {
                    dev.routes
                        .iter()
                        .filter(|r| is_ok(r))
                        .map(|r| r.route_id)
                        .next()
                })
        }
    }
}
