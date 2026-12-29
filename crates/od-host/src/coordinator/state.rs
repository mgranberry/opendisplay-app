//! Per-device state machine types: [`QueuedJob`], [`ActivePhase`], [`ActiveJob`],
//! [`LinkState`], [`AuthSlot`], and [`DeviceState`].

use std::collections::{HashSet, VecDeque};

use od_proto::direct::TransferCapabilities;
use od_proto::drive_modes::{DriveModeCapabilities, PartialState};
use od_proto::identity::{FirmwareTarget, ManufacturerData};

use super::driver::{DriverDeadlineKind, DriverStep};
use super::types::{
    AuthRequestId, CalibrationSummary, CallerId, CallerPermissions, CompoundStep,
    ConfigDeviceMetadata, ConnectFailureKind, ConnectionGeneration, ConnectionHandle,
    ConnectionStateSnapshot, CoordinatorEffect, DeviceId, DeviceSnapshot, DrainToken,
    DriveModeSummary, JobId, JobSpec, JobStage, RouteId, RouteSelection, RouteSnapshot, StepResult,
    TerminalOutcome, TimeoutPhase, WriteId,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WriteKind {
    Control,
    UploadTx(od_proto::image_upload::UploadWriteToken),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct InFlightWrite {
    pub id: WriteId,
    pub deadline_ms: u64,
    pub kind: WriteKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IdentityConflict {
    pub target_differs: bool,
    pub panel_differs: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AuthSlot {
    Unauthenticated,
    Authenticating {
        request_id: AuthRequestId,
    },
    Authenticated {
        expires_at: Option<u64>,
        session_tag: u64,
    },
}

#[derive(Debug)]
pub(crate) struct QueuedJob {
    pub job_id: JobId,
    pub caller: CallerId,
    pub permissions: CallerPermissions,
    pub route: RouteSelection,
    pub spec: JobSpec,
    pub retained_bytes: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RunningStepKind {
    Normal,
    Reconcile,
    VerifyOrRecover {
        label: String,
    },
    ReconnectIdentityVerify {
        reboot_deadline: u64,
        staged_route_id: Option<RouteId>,
    },
}

/// Terminal outcome deferred while retiring the active link in [`ActivePhase::CleaningUp`].
#[derive(Clone, Debug)]
pub(crate) enum CleanupOutcome {
    Cancelled { outcome_uncertain: bool },
    Pending(TerminalOutcome),
}

impl CleanupOutcome {
    pub(crate) fn is_uncertain(&self) -> bool {
        match self {
            Self::Cancelled { outcome_uncertain } => *outcome_uncertain,
            Self::Pending(outcome) => outcome.is_uncertain(),
        }
    }

    pub(crate) fn resolve(self, cleanup_completed: bool) -> TerminalOutcome {
        match self {
            Self::Cancelled { outcome_uncertain } => TerminalOutcome::Cancelled {
                cleanup_completed,
                outcome_uncertain,
                chosen_route: None,
                attempted_routes: Vec::new(),
            },
            Self::Pending(outcome) => outcome,
        }
    }
}

pub(crate) enum ActivePhase {
    /// Dequeued or between steps; ready to connect, authenticate, or start the next step.
    Ready { idle_deadline: Option<u64> },
    /// Tearing down an existing ineligible connection before connecting on an eligible route.
    /// Deadline lives solely on [`LinkState::CleaningUp`].
    TearingDownPriorLink,
    /// Establishing a normal (non-reconnect) transport connection.
    Connecting { connect_deadline: u64 },
    /// Waiting for asynchronous authentication on a connected link.
    Authenticating { auth_deadline: u64 },
    /// Driving one protocol step (`ConfigRead`, `ConfigWrite`, `ReadIdent`, `ImageUpload`).
    RunningDriver {
        kind: RunningStepKind,
        driver: DriverStep,
        in_flight_writes: VecDeque<InFlightWrite>,
        driver_deadline: Option<(u64, DriverDeadlineKind)>,
        awaiting_refresh: bool,
        fallback_permit: Option<super::step_plan::FallbackPermit>,
    },
    /// Paused at [`CompoundStep::AwaitNextStep`] waiting for [`super::Coordinator::resume_compound_step`].
    AwaitingNextStep { idle_deadline: u64 },
    /// `PlannedReconnect` phase 1: waiting for the pre-reboot link to disconnect.
    ReconnectDisconnecting {
        reboot_deadline: u64,
        verify_identity: bool,
        staged_route_id: Option<RouteId>,
    },
    /// `PlannedReconnect` phase 2: reconnecting on the planned route until `reboot_deadline`.
    ReconnectConnecting {
        reboot_deadline: u64,
        verify_identity: bool,
        connect_in_flight: bool,
        staged_route_id: Option<RouteId>,
        retry_at: Option<u64>,
    },
    /// Retiring the active link before publishing a terminal outcome (or cancellation).
    /// Deadline lives solely on [`LinkState::CleaningUp`].
    CleaningUp(CleanupOutcome),
}

impl ActivePhase {
    pub(crate) fn running_driver(kind: RunningStepKind, driver: DriverStep) -> Self {
        Self::running_driver_with_fallback(kind, driver, None)
    }

    pub(crate) fn running_driver_with_fallback(
        kind: RunningStepKind,
        driver: DriverStep,
        fallback_permit: Option<super::step_plan::FallbackPermit>,
    ) -> Self {
        Self::RunningDriver {
            kind,
            driver,
            in_flight_writes: VecDeque::new(),
            driver_deadline: None,
            awaiting_refresh: false,
            fallback_permit,
        }
    }

    pub(crate) fn stage(&self) -> JobStage {
        match self {
            Self::Ready { .. } | Self::TearingDownPriorLink | Self::Connecting { .. } => {
                JobStage::Connecting
            }
            Self::Authenticating { .. } => JobStage::Authenticating,
            Self::RunningDriver {
                kind,
                driver,
                awaiting_refresh,
                ..
            } => {
                if *awaiting_refresh {
                    JobStage::AwaitingRefresh
                } else {
                    match kind {
                        RunningStepKind::VerifyOrRecover { .. } => JobStage::Recovering,
                        RunningStepKind::ReconnectIdentityVerify { .. } => JobStage::ReadingIdent,
                        RunningStepKind::Normal | RunningStepKind::Reconcile => driver.stage(),
                    }
                }
            }
            Self::AwaitingNextStep { .. } => JobStage::AwaitingStep,
            Self::ReconnectDisconnecting { .. } | Self::ReconnectConnecting { .. } => {
                JobStage::WaitingReconnect
            }
            Self::CleaningUp(_) => JobStage::CleaningUp,
        }
    }

    /// True if an upload commit (`END` or uncompressed final Pipe frame) may already have taken effect.
    pub(crate) fn commit_uncertain(&self) -> bool {
        match self {
            Self::RunningDriver { driver, .. } => driver.is_outcome_uncertain(),
            Self::CleaningUp(outcome) => outcome.is_uncertain(),
            _ => false,
        }
    }

    /// True if abnormal termination in this phase requires device reconciliation before
    /// admitting further unsafe mutations (uncertain upload commit, reboot/reconnect failure,
    /// or recovery step failure).
    pub(crate) fn requires_reconciliation_on_abort(&self) -> bool {
        match self {
            Self::ReconnectDisconnecting { .. } | Self::ReconnectConnecting { .. } => true,
            Self::RunningDriver {
                kind:
                    RunningStepKind::VerifyOrRecover { .. }
                    | RunningStepKind::ReconnectIdentityVerify { .. },
                ..
            } => true,
            Self::RunningDriver { driver, .. } => driver.is_outcome_uncertain(),
            Self::CleaningUp(outcome) => outcome.is_uncertain(),
            _ => false,
        }
    }

    pub(crate) fn staged_route_id(&self) -> Option<RouteId> {
        match self {
            Self::ReconnectDisconnecting {
                staged_route_id, ..
            }
            | Self::ReconnectConnecting {
                staged_route_id, ..
            }
            | Self::RunningDriver {
                kind:
                    RunningStepKind::ReconnectIdentityVerify {
                        staged_route_id, ..
                    },
                ..
            } => *staged_route_id,
            _ => None,
        }
    }

    pub(crate) fn disconnect_outcome(&self, uncertain_reason: &str) -> TerminalOutcome {
        if self.commit_uncertain() {
            TerminalOutcome::UnknownDeviceOutcome {
                reason: uncertain_reason.into(),
                chosen_route: None,
                attempted_routes: Vec::new(),
            }
        } else {
            TerminalOutcome::Disconnected {
                outcome_uncertain: self.requires_reconciliation_on_abort(),
                chosen_route: None,
                attempted_routes: Vec::new(),
            }
        }
    }

    pub(crate) fn timeout_outcome(
        &self,
        phase: TimeoutPhase,
        driver_commit_uncertain: bool,
    ) -> TerminalOutcome {
        if driver_commit_uncertain || self.commit_uncertain() {
            TerminalOutcome::UnknownDeviceOutcome {
                reason: format!("timeout in {phase:?} after possible commit"),
                chosen_route: None,
                attempted_routes: Vec::new(),
            }
        } else {
            TerminalOutcome::TimedOut {
                phase,
                outcome_uncertain: self.requires_reconciliation_on_abort(),
                chosen_route: None,
                attempted_routes: Vec::new(),
            }
        }
    }

    pub(crate) fn min_deadline(&self) -> Option<u64> {
        match self {
            Self::Ready { idle_deadline } => *idle_deadline,
            Self::TearingDownPriorLink | Self::CleaningUp(_) => None,
            Self::Connecting { connect_deadline } => Some(*connect_deadline),
            Self::Authenticating { auth_deadline } => Some(*auth_deadline),
            Self::AwaitingNextStep { idle_deadline } => Some(*idle_deadline),
            Self::ReconnectDisconnecting {
                reboot_deadline, ..
            } => Some(*reboot_deadline),
            Self::ReconnectConnecting {
                reboot_deadline,
                retry_at,
                ..
            } => Some(retry_at.map_or(*reboot_deadline, |r| r.min(*reboot_deadline))),
            Self::RunningDriver {
                kind,
                in_flight_writes,
                driver_deadline,
                ..
            } => {
                let mut min = match kind {
                    RunningStepKind::ReconnectIdentityVerify {
                        reboot_deadline, ..
                    } => Some(*reboot_deadline),
                    _ => None,
                };
                if let Some((dl, _)) = *driver_deadline {
                    min = Some(min.map_or(dl, |m| m.min(dl)));
                }
                for w in in_flight_writes {
                    min = Some(min.map_or(w.deadline_ms, |m| m.min(w.deadline_ms)));
                }
                min
            }
        }
    }

    /// Returns the terminal timeout outcome if an active-job deadline has expired at `now_ms`.
    /// Non-terminal `DriverDeadlineKind::PipeAckRetry` deadlines are ignored here.
    pub(crate) fn expired_terminal_outcome(&self, now_ms: u64) -> Option<TerminalOutcome> {
        let phase = match self {
            Self::Ready {
                idle_deadline: Some(dl),
            } if now_ms >= *dl => TimeoutPhase::ReservationIdle,
            Self::AwaitingNextStep { idle_deadline } if now_ms >= *idle_deadline => {
                TimeoutPhase::ReservationIdle
            }
            Self::Connecting { connect_deadline } if now_ms >= *connect_deadline => {
                TimeoutPhase::Connect
            }
            Self::Authenticating { auth_deadline } if now_ms >= *auth_deadline => {
                TimeoutPhase::Auth
            }
            Self::ReconnectDisconnecting {
                reboot_deadline, ..
            }
            | Self::ReconnectConnecting {
                reboot_deadline, ..
            } if now_ms >= *reboot_deadline => TimeoutPhase::Reboot,
            Self::RunningDriver {
                kind,
                in_flight_writes,
                driver_deadline,
                ..
            } => {
                if let RunningStepKind::ReconnectIdentityVerify {
                    reboot_deadline, ..
                } = kind
                {
                    if now_ms >= *reboot_deadline {
                        return Some(self.timeout_outcome(TimeoutPhase::Reboot, false));
                    }
                }
                if in_flight_writes.iter().any(|w| now_ms >= w.deadline_ms) {
                    return Some(self.timeout_outcome(TimeoutPhase::Write, false));
                }
                if let Some((dl, dkind)) = *driver_deadline {
                    if now_ms >= dl {
                        if let Some(phase) = dkind.terminal_timeout_phase() {
                            return Some(self.timeout_outcome(phase, false));
                        }
                    }
                }
                return None;
            }
            _ => return None,
        };
        Some(self.timeout_outcome(phase, false))
    }
}

pub(crate) struct ActiveJob {
    pub job_id: JobId,
    pub caller: CallerId,
    pub permissions: CallerPermissions,
    pub route_selection: RouteSelection,
    pub chosen_route: Option<RouteId>,
    pub staged_route_id: Option<RouteId>,
    pub attempted_routes: Vec<(RouteId, ConnectFailureKind)>,
    pub route_pinned: bool,
    pub fallback_used: bool,
    pub is_reconcile: bool,
    pub steps: Vec<CompoundStep>,
    pub step_index: usize,
    pub step_results: Vec<StepResult>,
    pub retained_bytes: usize,
    pub phase: ActivePhase,
}

impl ActiveJob {
    pub(crate) fn effective_route_selection(&self) -> RouteSelection {
        self.chosen_route
            .map_or(self.route_selection, RouteSelection::Explicit)
    }

    pub(crate) fn remaining_steps(&self) -> &[CompoundStep] {
        self.steps.get(self.step_index..).unwrap_or(&[])
    }

    pub(crate) fn current_step_requires_auth(&self) -> bool {
        if self.step_index >= self.steps.len() {
            return false;
        }
        if matches!(
            self.phase,
            ActivePhase::RunningDriver {
                kind: RunningStepKind::ReconnectIdentityVerify { .. },
                ..
            }
        ) {
            // Post-reboot READ_IDENT verifies device identity in plaintext before re-authenticating.
            return false;
        }
        self.permissions.require_auth
            || self
                .steps
                .get(self.step_index)
                .is_some_and(CompoundStep::requires_auth)
    }
}

#[derive(Debug)]
pub(crate) enum LinkState {
    Disconnected,
    Connecting {
        route_id: RouteId,
        generation: ConnectionGeneration,
    },
    Connected {
        route_id: RouteId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
        auth: AuthSlot,
    },
    CleaningUp {
        route_id: RouteId,
        handle: Option<ConnectionHandle>,
        generation: ConnectionGeneration,
        deadline_ms: u64,
        ordered_drain: Option<DrainToken>,
        permit: Option<super::retirement::RetirementPermit>,
    },
}

impl LinkState {
    pub(crate) fn push_teardown_effects(
        &self,
        device_id: DeviceId,
        effects: &mut Vec<CoordinatorEffect>,
    ) {
        match *self {
            Self::Connecting { generation, .. }
            | Self::CleaningUp {
                handle: None,
                generation,
                ..
            } => {
                effects.push(CoordinatorEffect::CancelConnect {
                    device_id,
                    generation,
                });
            }
            Self::Connected {
                handle, generation, ..
            }
            | Self::CleaningUp {
                handle: Some(handle),
                generation,
                ..
            } => {
                effects.push(CoordinatorEffect::RetireReceivePath {
                    device_id,
                    handle,
                    generation,
                });
                effects.push(CoordinatorEffect::Disconnect {
                    device_id,
                    handle,
                    generation,
                });
            }
            Self::Disconnected => {}
        }
    }

    /// Transition a live link (`Connecting` or `Connected`) into [`LinkState::CleaningUp`]
    /// while emitting its teardown effects atomically. Returns `true` if the link is now in
    /// `CleaningUp` (including if it was already cleaning up), or `false` if `Disconnected`.
    pub(crate) fn begin_cleanup(
        &mut self,
        device_id: DeviceId,
        deadline_ms: u64,
        permit: Option<super::retirement::RetirementPermit>,
        effects: &mut Vec<CoordinatorEffect>,
    ) -> bool {
        match *self {
            Self::Disconnected => false,
            Self::CleaningUp { .. } => true,
            Self::Connecting {
                route_id,
                generation,
            } => {
                self.push_teardown_effects(device_id, effects);
                *self = Self::CleaningUp {
                    route_id,
                    handle: None,
                    generation,
                    deadline_ms,
                    ordered_drain: None,
                    permit,
                };
                true
            }
            Self::Connected {
                route_id,
                handle,
                generation,
                ..
            } => {
                self.push_teardown_effects(device_id, effects);
                *self = Self::CleaningUp {
                    route_id,
                    handle: Some(handle),
                    generation,
                    deadline_ms,
                    ordered_drain: None,
                    permit,
                };
                true
            }
        }
    }

    /// Transition a connected link into [`LinkState::CleaningUp`] with an ordered-drain
    /// barrier, emitting ONLY [`CoordinatorEffect::BeginOrderedDrain`].
    pub(crate) fn begin_ordered_drain(
        &mut self,
        device_id: DeviceId,
        deadline_ms: u64,
        drain_token: DrainToken,
        permit: Option<super::retirement::RetirementPermit>,
        effects: &mut Vec<CoordinatorEffect>,
    ) -> bool {
        match *self {
            Self::Connected {
                route_id,
                handle,
                generation,
                ..
            } => {
                effects.push(CoordinatorEffect::BeginOrderedDrain {
                    device_id,
                    handle,
                    generation,
                    drain_token,
                });
                *self = Self::CleaningUp {
                    route_id,
                    handle: Some(handle),
                    generation,
                    deadline_ms,
                    ordered_drain: Some(drain_token),
                    permit,
                };
                true
            }
            _ => false,
        }
    }
}

pub(crate) const DEFAULT_TRANSFER_CAPS: TransferCapabilities = TransferCapabilities {
    supports_pipe: true,
    supports_compression: true,
    supports_partial: false,
    is_1bpp: false,
};

pub(crate) struct DeviceState {
    pub device_id: DeviceId,
    pub display_name: Option<String>,
    pub target: Option<FirmwareTarget>,
    pub panel: Option<(u16, u16)>,
    pub last_msd: Option<ManufacturerData>,
    pub routes: Vec<RouteSnapshot>,
    /// Routes that have received independent hardware-key confirmation via discovery.
    pub hw_confirmed_routes: HashSet<RouteId>,
    pub transfer_caps: TransferCapabilities,
    pub drive_caps: Option<DriveModeCapabilities>,
    pub drive_modes: Vec<DriveModeSummary>,
    pub calibrations: Vec<CalibrationSummary>,
    pub gray4_code_map: Option<[u8; 4]>,
    pub config_metadata: Option<ConfigDeviceMetadata>,
    pub config_hash: Option<[u8; 32]>,
    pub supports_fast_refresh: Option<bool>,
    pub partial_state: PartialState,
    /// Positively confirmed peer support for pipelined configured-drive (`0x0085` + `PIPELINED`).
    /// Defaults to `false` (`OD-203` `R12`) so stock firmware targets receive Direct `0x0085`.
    pub drive_pipe_confirmed: bool,
    pub needs_config_reconciliation: bool,
    pub needs_display_baseline: bool,
    pub provisional_conflicts: Vec<String>,
    pub link: LinkState,
    pub active: Option<ActiveJob>,
    pub queue: VecDeque<QueuedJob>,
}

impl DeviceState {
    pub(crate) fn new(
        device_id: DeviceId,
        partial_state: PartialState,
        needs_config_reconciliation: bool,
        needs_display_baseline: bool,
    ) -> Self {
        Self {
            device_id,
            display_name: None,
            target: None,
            panel: None,
            last_msd: None,
            routes: Vec::new(),
            hw_confirmed_routes: HashSet::new(),
            transfer_caps: DEFAULT_TRANSFER_CAPS,
            drive_caps: None,
            drive_modes: Vec::new(),
            calibrations: Vec::new(),
            gray4_code_map: None,
            config_metadata: None,
            config_hash: None,
            supports_fast_refresh: None,
            partial_state,
            drive_pipe_confirmed: false,
            needs_config_reconciliation,
            needs_display_baseline,
            provisional_conflicts: Vec::new(),
            link: LinkState::Disconnected,
            active: None,
            queue: VecDeque::new(),
        }
    }

    pub(crate) fn supports_fast_refresh_effective(&self) -> bool {
        self.supports_fast_refresh.unwrap_or_else(|| {
            self.drive_caps.as_ref().map_or(
                self.transfer_caps.supports_partial && self.transfer_caps.is_1bpp,
                |dc| dc.supports_mode(od_proto::drive_modes::DriveModeKind::FastMono),
            )
        })
    }

    pub(crate) fn partial_requires_full_frame_effective(&self) -> bool {
        self.drive_caps
            .as_ref()
            .is_some_and(DriveModeCapabilities::partial_requires_full_frame)
    }

    /// Resolves effective upload capabilities, partial wire density, and rectangle
    /// alignment for an upload, overriding primary display `is_1bpp` / `supports_partial`
    /// with the selected FW 3.x `drive_mode`'s own capabilities when `drive_mode` is
    /// `Some(mode_idx)` (e.g., 1-bpp mono partial mode or 4-bpp Gray16 RECT mode).
    pub(crate) fn effective_upload_capabilities(
        &self,
        drive_mode: Option<u8>,
    ) -> super::types::EffectiveUploadCapabilities {
        use od_proto::direct::PARTIAL_PIXEL_ALIGNMENT;
        use od_proto::drive_modes::PartialWireLayout;
        let default_caps = super::types::EffectiveUploadCapabilities {
            transfer_caps: self.transfer_caps,
            partial_requires_full_frame: self.partial_requires_full_frame_effective(),
            drive_mode_supports_rect: true,
            drive_expected_passes: 1,
            partial_wire_layout: PartialWireLayout::LEGACY_TWO_PLANE_1BPP,
            partial_rect_alignment: PARTIAL_PIXEL_ALIGNMENT,
        };
        let Some(mode_idx) = drive_mode else {
            return default_caps;
        };
        let Some(mode) = self.drive_modes.iter().find(|m| m.mode_index == mode_idx) else {
            return default_caps;
        };
        let mode_is_1bpp =
            mode.color_scheme == od_proto::generated::wire_constants::ColorScheme::Mono as u8;
        let mode_supports_partial = mode.supports_rectangle
            || mode.hold_spec().is_some()
            || (mode_is_1bpp && mode.requires_old_and_new_planes);
        let mode_requires_full_frame =
            mode.rectangle_requires_full_frame || !mode.supports_rectangle;
        let partial_wire_layout = PartialWireLayout::from_wire_scheme(
            mode.color_scheme,
            mode.requires_old_and_new_planes,
        )
        .unwrap_or(PartialWireLayout::LEGACY_TWO_PLANE_1BPP);
        let partial_rect_alignment = if mode.rectangle_alignment > 0 {
            u16::from(mode.rectangle_alignment)
        } else {
            PARTIAL_PIXEL_ALIGNMENT
        };
        super::types::EffectiveUploadCapabilities {
            transfer_caps: TransferCapabilities {
                supports_pipe: self.transfer_caps.supports_pipe,
                supports_compression: self.transfer_caps.supports_compression,
                supports_partial: mode_supports_partial,
                // Configured FW 3.x drive modes with validated RECT or single-pass hold support
                // are eligible for partial updates even on multi-bit (2bpp/4bpp) color schemes.
                is_1bpp: mode_is_1bpp || mode.supports_rectangle || mode.hold_spec().is_some(),
            },
            partial_requires_full_frame: mode_requires_full_frame,
            drive_mode_supports_rect: mode.supports_rectangle
                && !mode.rectangle_requires_full_frame,
            drive_expected_passes: mode.passes.max(1),
            partial_wire_layout,
            partial_rect_alignment,
        }
    }

    pub(crate) fn is_route_staged(&self, route_id: RouteId) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| a.staged_route_id == Some(route_id))
    }

    pub(crate) fn job_count(&self) -> usize {
        self.queue.len() + usize::from(self.active.is_some())
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        let active_bytes = self.active.as_ref().map_or(0, |a| a.retained_bytes);
        self.queue
            .iter()
            .fold(active_bytes, |acc, q| acc.saturating_add(q.retained_bytes))
    }

    pub(crate) fn is_empty_ghost(&self) -> bool {
        self.routes.is_empty()
            && self.active.is_none()
            && self.queue.is_empty()
            && matches!(self.link, LinkState::Disconnected)
    }

    pub(crate) fn identity_conflicts(
        &self,
        target: Option<FirmwareTarget>,
        panel: Option<(u16, u16)>,
    ) -> IdentityConflict {
        let target_differs = target.is_some_and(|t| self.target.is_some_and(|e| e != t));
        let panel_differs = panel.is_some_and(|p| self.panel.is_some_and(|e| e != p));
        IdentityConflict {
            target_differs,
            panel_differs,
        }
    }

    /// Record observed target/panel identity, returning `true` if either conflicted with
    /// previously established device metadata.
    pub(crate) fn apply_identity_observation(
        &mut self,
        target: Option<FirmwareTarget>,
        panel: Option<(u16, u16)>,
    ) -> bool {
        let IdentityConflict {
            target_differs,
            panel_differs,
        } = self.identity_conflicts(target, panel);
        if target_differs {
            if let (Some(existing), Some(observed)) = (self.target, target) {
                self.provisional_conflicts.push(format!(
                    "target mismatch: existing {existing:?} vs observed {observed:?}"
                ));
            }
        } else if self.target.is_none() {
            self.target = target;
        }
        if panel_differs {
            if let (Some(existing), Some(observed)) = (self.panel, panel) {
                self.provisional_conflicts.push(format!(
                    "panel mismatch: existing {existing:?} vs observed {observed:?}"
                ));
            }
        } else if self.panel.is_none() {
            self.panel = panel;
        }
        target_differs || panel_differs
    }

    pub(crate) fn to_snapshot(&self) -> DeviceSnapshot {
        let connection = match &self.link {
            LinkState::Disconnected => ConnectionStateSnapshot::Disconnected,
            LinkState::Connecting { .. } => ConnectionStateSnapshot::Connecting,
            LinkState::Connected {
                handle,
                generation,
                auth,
                ..
            } => ConnectionStateSnapshot::Connected {
                handle: *handle,
                generation: *generation,
                authenticated: matches!(auth, AuthSlot::Authenticated { .. }),
            },
            LinkState::CleaningUp { .. } => ConnectionStateSnapshot::CleaningUp,
        };
        DeviceSnapshot {
            device_id: self.device_id,
            display_name: self.display_name.clone(),
            target: self.target,
            panel: self.panel,
            last_msd: self.last_msd,
            connection,
            routes: self.routes.clone(),
            transfer_capabilities: self.transfer_caps,
            drive_capabilities: self.drive_caps,
            drive_modes: self.drive_modes.clone(),
            calibrations: self.calibrations.clone(),
            gray4_code_map: self.gray4_code_map,
            config_metadata: self.config_metadata.clone(),
            partial_state: self.partial_state,
            needs_reconciliation: self.needs_config_reconciliation,
            needs_display_baseline: self.needs_display_baseline,
            provisional_conflicts: self.provisional_conflicts.clone(),
            active_job: self.active.as_ref().map(|a| a.job_id),
            queued_jobs: self.queue.len(),
        }
    }
}
