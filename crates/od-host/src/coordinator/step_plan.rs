//! Pure completed-step outcome classification extracted from
//! [`Coordinator::complete_driver_step`] (`OD-162` item 13).
//!
//! Functions in this module perform no state mutation, I/O, or queue access.

use super::state::RunningStepKind;
use super::types::{RouteId, StepResult};

/// Maps a completed driver step's raw [`StepResult`] into the recorded
/// step-result variant corresponding to its [`RunningStepKind`].
pub(super) fn classify_completed_step_result(
    kind: &RunningStepKind,
    chosen_route: Option<RouteId>,
    step_res: StepResult,
) -> Option<StepResult> {
    match kind {
        RunningStepKind::ReconnectIdentityVerify { .. } => {
            chosen_route.map(|route_id| StepResult::Reconnected { route_id })
        }
        RunningStepKind::VerifyOrRecover { label } => Some(StepResult::Verified {
            label: label.clone(),
        }),
        RunningStepKind::Reconcile => match step_res {
            StepResult::ConfigRead { capabilities, .. } => {
                Some(StepResult::Reconciled { capabilities })
            }
            other => Some(other),
        },
        RunningStepKind::Normal => Some(step_res),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use od_proto::identity::FirmwareTarget;

    #[test]
    fn classify_completed_step_result_maps_every_running_step_kind() {
        let route_id = RouteId(7);
        assert_eq!(
            classify_completed_step_result(
                &RunningStepKind::ReconnectIdentityVerify {
                    staged_route_id: None,
                    reboot_deadline: 100,
                },
                Some(route_id),
                StepResult::IdentRead {
                    target: FirmwareTarget::Nrf52840,
                    panel: Some((800, 480)),
                    protocol_minor: 0,
                },
            ),
            Some(StepResult::Reconnected { route_id })
        );
        assert_eq!(
            classify_completed_step_result(
                &RunningStepKind::ReconnectIdentityVerify {
                    staged_route_id: None,
                    reboot_deadline: 100,
                },
                None,
                StepResult::IdentRead {
                    target: FirmwareTarget::Nrf52840,
                    panel: None,
                    protocol_minor: 0,
                },
            ),
            None
        );
        assert_eq!(
            classify_completed_step_result(
                &RunningStepKind::VerifyOrRecover {
                    label: "post-write".to_string(),
                },
                Some(route_id),
                StepResult::ConfigRead {
                    raw_config: Vec::new(),
                    capabilities: None,
                },
            ),
            Some(StepResult::Verified {
                label: "post-write".to_string(),
            })
        );
        assert_eq!(
            classify_completed_step_result(
                &RunningStepKind::Reconcile,
                Some(route_id),
                StepResult::ConfigRead {
                    raw_config: vec![1, 2],
                    capabilities: None,
                },
            ),
            Some(StepResult::Reconciled { capabilities: None })
        );
        let ident = StepResult::IdentRead {
            target: FirmwareTarget::Esp32,
            panel: None,
            protocol_minor: 1,
        };
        assert_eq!(
            classify_completed_step_result(&RunningStepKind::Normal, Some(route_id), ident.clone()),
            Some(ident)
        );
    }
}
