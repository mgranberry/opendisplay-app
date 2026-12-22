//! Pure step planning and completed-step outcome classification extracted from
//! [`Coordinator::start_current_step`] and [`Coordinator::complete_driver_step`]
//! (`OD-162` item 13).
//!
//! Functions in this module perform no state mutation, I/O, or queue access.

use od_proto::upload_policy::UploadPath;

use super::state::RunningStepKind;
use super::types::{RouteId, StepResult};

/// Selects the concrete upload transport path (`Pipe` vs `Direct`) for one
/// `UploadImage` step given the device's negotiated capabilities and any
/// caller-requested `drive_mode`.
pub(super) const fn select_upload_path(
    has_drive_mode: bool,
    want_partial: bool,
    supports_pipe: bool,
    drive_pipe_unsupported: bool,
    planned_path: UploadPath,
) -> UploadPath {
    if has_drive_mode {
        if supports_pipe && !want_partial && !drive_pipe_unsupported {
            UploadPath::Pipe
        } else {
            UploadPath::Direct
        }
    } else {
        planned_path
    }
}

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
    fn select_upload_path_respects_drive_mode_partial_and_pipe_support() {
        assert_eq!(
            select_upload_path(true, false, true, false, UploadPath::Direct),
            UploadPath::Pipe
        );
        assert_eq!(
            select_upload_path(true, true, true, false, UploadPath::Pipe),
            UploadPath::Direct
        );
        assert_eq!(
            select_upload_path(true, false, false, false, UploadPath::Pipe),
            UploadPath::Direct
        );
        assert_eq!(
            select_upload_path(true, false, true, true, UploadPath::Pipe),
            UploadPath::Direct
        );
        assert_eq!(
            select_upload_path(false, false, true, false, UploadPath::Direct),
            UploadPath::Direct
        );
        assert_eq!(
            select_upload_path(false, false, false, true, UploadPath::Pipe),
            UploadPath::Pipe
        );
    }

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
