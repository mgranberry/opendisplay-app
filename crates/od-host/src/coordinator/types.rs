//! Core types, configuration defaults, progress/outcome contracts, and snapshots
//! for `od-host`'s portable session multiplexer.

use od_proto::direct::{DirectSecurity, TransferCapabilities, TransferRoute};
use od_proto::drive_modes::{
    DriveModeCapabilities, DriveModeError, HoldCodeSpec, PanelCode, PartialRect, PartialState,
    PartialWireLayout, ValidatedConfiguredPartial,
};
use od_proto::generated::wire_constants as wire;
use od_proto::identity::{FirmwareTarget, ManufacturerData};
use serde::{Deserialize, Serialize};

macro_rules! id_type {
    ($name:ident) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(pub u64);
    };
}

id_type!(DeviceId);
id_type!(RouteId);
id_type!(ConnectionHandle);
id_type!(ConnectionGeneration);
id_type!(JobId);
id_type!(WriteId);
id_type!(AuthRequestId);
id_type!(SnapshotRevision);
id_type!(SubscriptionId);
id_type!(DrainToken);

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CallerId(pub String);

impl CallerId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }
}

/// Configurable bounds and deadlines for [`crate::coordinator::Coordinator`].
///
/// ```
/// use od_host::coordinator::types::CoordinatorConfig;
///
/// let cfg = CoordinatorConfig::default();
/// assert_eq!(cfg.max_queued_jobs_per_device, 16);
/// assert_eq!(cfg.max_global_jobs, 128);
/// assert_eq!(cfg.max_retained_bytes_per_device, 2 * 1024 * 1024);
/// assert_eq!(cfg.max_global_retained_bytes, 16 * 1024 * 1024);
/// assert_eq!(cfg.max_completed_results, 256);
/// assert_eq!(cfg.completed_result_ttl_ms, 300_000);
/// assert_eq!(cfg.connect_timeout_ms, 10_000);
/// assert_eq!(cfg.auth_timeout_ms, 10_000);
/// assert_eq!(cfg.write_timeout_ms, 5_000);
/// assert_eq!(cfg.upload_inactivity_timeout_ms, 30_000);
/// assert_eq!(cfg.refresh_timeout_ms, 30_000);
/// assert_eq!(cfg.reservation_idle_timeout_ms, 15_000);
/// assert_eq!(cfg.reboot_timeout_ms, 45_000);
/// assert_eq!(cfg.recovery_timeout_ms, 30_000);
/// assert_eq!(cfg.cleanup_timeout_ms, 5_000);
/// assert_eq!(cfg.pipe_ack_retry_timeout_ms, 1_500);
/// assert_eq!(cfg.max_pending_early_notifications, 16);
/// assert_eq!(cfg.max_compound_steps, 16);
/// assert_eq!(cfg.max_concurrent_pipe_writes, 4);
/// assert_eq!(cfg.pipe_req_window, 32);
/// assert_eq!(cfg.pipe_req_ack_every, 4);
/// assert_eq!(cfg.max_pending_driver_effects, 256);
/// assert_eq!(cfg.max_progress_subscriptions, 256);
/// assert_eq!(cfg.max_metadata_string_bytes, 256);
/// assert_eq!(cfg.reconnect_retry_backoff_ms, 250);
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoordinatorConfig {
    pub max_queued_jobs_per_device: usize,
    pub max_global_jobs: usize,
    pub max_retained_bytes_per_device: usize,
    pub max_global_retained_bytes: usize,
    pub max_completed_results: usize,
    pub completed_result_ttl_ms: u64,
    pub connect_timeout_ms: u64,
    pub auth_timeout_ms: u64,
    pub write_timeout_ms: u64,
    pub upload_inactivity_timeout_ms: u64,
    pub refresh_timeout_ms: u64,
    pub reservation_idle_timeout_ms: u64,
    pub reboot_timeout_ms: u64,
    pub recovery_timeout_ms: u64,
    pub cleanup_timeout_ms: u64,
    pub pipe_ack_retry_timeout_ms: u64,
    /// Shorter PTO used for an explicit-END tail smaller than `effective_ack_every`.
    pub pipe_tail_flush_timeout_ms: u64,
    pub max_pending_early_notifications: usize,
    pub max_compound_steps: usize,
    pub max_concurrent_pipe_writes: usize,
    /// Requested Pipe SACK window (`1..=32`, clamped by tag's `max_window` in START ACK).
    pub pipe_req_window: u8,
    /// Requested Pipe ACK cadence (`1..=pipe_req_window`, clamped by tag's `max_ack_every`).
    pub pipe_req_ack_every: u8,
    pub max_pending_driver_effects: usize,
    pub max_progress_subscriptions: usize,
    pub max_metadata_string_bytes: usize,
    pub reconnect_retry_backoff_ms: u64,
}

impl Default for CoordinatorConfig {
    fn default() -> Self {
        Self {
            max_queued_jobs_per_device: 16,
            max_global_jobs: 128,
            max_retained_bytes_per_device: 2 * 1024 * 1024,
            max_global_retained_bytes: 16 * 1024 * 1024,
            max_completed_results: 256,
            completed_result_ttl_ms: 300_000,
            connect_timeout_ms: 10_000,
            auth_timeout_ms: 10_000,
            write_timeout_ms: 5_000,
            upload_inactivity_timeout_ms: 30_000,
            refresh_timeout_ms: 30_000,
            reservation_idle_timeout_ms: 15_000,
            reboot_timeout_ms: 45_000,
            recovery_timeout_ms: 30_000,
            cleanup_timeout_ms: 5_000,
            pipe_ack_retry_timeout_ms: 1_500,
            pipe_tail_flush_timeout_ms: 250,
            max_pending_early_notifications: 16,
            max_compound_steps: 16,
            max_concurrent_pipe_writes: 4,
            pipe_req_window: 32,
            pipe_req_ack_every: 4,
            max_pending_driver_effects: 256,
            max_progress_subscriptions: 256,
            max_metadata_string_bytes: 256,
            reconnect_retry_backoff_ms: 250,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RouteKind {
    Ble {
        address: Option<[u8; 6]>,
        peripheral_id: String,
    },
    Lan {
        host: String,
        port: u16,
    },
    WebBridge {
        endpoint: String,
    },
}

impl RouteKind {
    pub fn is_lan_like(&self) -> bool {
        matches!(self, Self::Lan { .. } | Self::WebBridge { .. })
    }

    pub fn is_ble(&self) -> bool {
        matches!(self, Self::Ble { .. })
    }

    pub fn is_web_bridge(&self) -> bool {
        matches!(self, Self::WebBridge { .. })
    }

    pub fn metadata_bytes(&self) -> usize {
        match self {
            Self::Ble { peripheral_id, .. } => peripheral_id.len(),
            Self::Lan { host, .. } => host.len(),
            Self::WebBridge { endpoint } => endpoint.len(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteMode {
    WithResponse,
    WithoutResponse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BrowserCapabilities {
    pub web_bluetooth: bool,
    pub secure_context: bool,
    pub lan_bridge_available: bool,
}

/// Minimum payload needed to carry basic protocol command/start frames.
pub const MIN_VIABLE_ROUTE_PAYLOAD: usize = (wire::PIPE_FRAME_OVERHEAD as usize) + 1;
/// Default route payload size when no route-specific MTU override is provided.
pub const DEFAULT_ROUTE_MAX_PAYLOAD: usize = 244;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RouteCapabilities {
    pub max_payload: usize,
    pub write_mode: WriteMode,
    pub supports_ordered_drain: bool,
    pub supports_encryption: bool,
    pub browser_caps: Option<BrowserCapabilities>,
}

impl RouteCapabilities {
    pub fn is_viable_for_kind(&self, kind: &RouteKind) -> bool {
        if self.max_payload < MIN_VIABLE_ROUTE_PAYLOAD {
            return false;
        }
        if let Some(bc) = self.browser_caps {
            if kind.is_ble() && (!bc.web_bluetooth || !bc.secure_context) {
                return false;
            }
            if kind.is_web_bridge() && !bc.lan_bridge_available {
                return false;
            }
        }
        true
    }
}

impl Default for RouteCapabilities {
    fn default() -> Self {
        Self {
            max_payload: DEFAULT_ROUTE_MAX_PAYLOAD,
            write_mode: WriteMode::WithResponse,
            supports_ordered_drain: false,
            supports_encryption: true,
            browser_caps: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteSelection {
    Automatic,
    Explicit(RouteId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CallerPermissions {
    pub allow_ble: bool,
    pub allow_lan: bool,
    pub allow_mutate: bool,
    pub require_auth: bool,
}

impl Default for CallerPermissions {
    fn default() -> Self {
        Self {
            allow_ble: true,
            allow_lan: true,
            allow_mutate: true,
            require_auth: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadRefreshMode {
    Full,
    Fast,
    Partial,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadImageSpec {
    pub frame_bytes: Vec<u8>,
    pub width: u16,
    pub height: u16,
    pub want_partial: bool,
    pub partial_rect: Option<PartialRect>,
    pub new_etag: Option<u32>,
    pub refresh_mode: UploadRefreshMode,
    pub prefer_compression: bool,
    pub require_auth: bool,
    pub security: DirectSecurity,
    pub drive_mode: Option<u8>,
}

impl UploadImageSpec {
    pub fn retained_bytes(&self) -> usize {
        self.frame_bytes.len()
    }

    /// Pre-validate upload parameters at admission time so malformed specs are
    /// rejected synchronously rather than failing after queueing/connecting.
    pub fn validate(&self) -> Result<(), RejectReason> {
        if self.frame_bytes.is_empty() || self.width == 0 || self.height == 0 {
            return Err(RejectReason::InvalidSpec);
        }
        if self.want_partial
            && (self.partial_rect.is_none() || !self.new_etag.is_some_and(|e| e != 0))
        {
            return Err(RejectReason::InvalidSpec);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompoundStep {
    ReadConfig,
    /// Replace the persisted device config (`CMD_CONFIG_WRITE`/`CMD_CONFIG_CHUNK`). The bytes are
    /// a complete, CRC-valid outer config frame; the device resets after the final ACK.
    WriteConfig(Vec<u8>),
    ReadIdent,
    UploadImage(UploadImageSpec),
    /// Pause between steps until the caller supplies the next step or advances
    /// (exercising `reservation_idle_timeout_ms`).
    AwaitNextStep,
    PlannedReconnect {
        new_route: Option<RouteKind>,
        verify_identity: bool,
    },
    /// Protocol-backed recovery/verification step bounded by `recovery_timeout_ms`.
    VerifyOrRecover {
        label: String,
    },
}

impl CompoundStep {
    /// Single source of truth for per-step retained input bytes.
    pub fn retained_bytes(&self) -> usize {
        match self {
            Self::UploadImage(spec) => spec.retained_bytes(),
            Self::WriteConfig(config) => config.len(),
            Self::VerifyOrRecover { label } => label.len(),
            Self::PlannedReconnect {
                new_route: Some(rk),
                ..
            } => rk.metadata_bytes(),
            Self::ReadConfig
            | Self::ReadIdent
            | Self::AwaitNextStep
            | Self::PlannedReconnect {
                new_route: None, ..
            } => 0,
        }
    }

    /// Single source of truth for whether a step mutates device state or endpoint binding.
    pub fn is_mutating(&self) -> bool {
        matches!(
            self,
            Self::UploadImage(_) | Self::WriteConfig(_) | Self::PlannedReconnect { .. }
        )
    }

    /// True if this step requests a partial-display mutation (blocked until display baseline is confirmed).
    pub fn is_partial_mutation(&self) -> bool {
        matches!(self, Self::UploadImage(spec) if spec.want_partial)
    }

    /// Single source of truth for whether a step requires link/protocol authentication.
    pub fn requires_auth(&self) -> bool {
        matches!(self, Self::UploadImage(spec) if spec.require_auth)
    }

    /// Single source of truth for whether a step requires encrypted direct transport.
    pub fn requires_encryption(&self) -> bool {
        matches!(self, Self::UploadImage(spec) if spec.security == DirectSecurity::Encrypted)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobSpec {
    ReadConfig,
    WriteConfig(Vec<u8>),
    ReadIdent,
    UploadImage(UploadImageSpec),
    ReconcileState,
    Compound { steps: Vec<CompoundStep> },
}

impl JobSpec {
    pub fn retained_bytes(&self) -> Option<usize> {
        match self {
            Self::ReadConfig | Self::ReadIdent | Self::ReconcileState => Some(0),
            Self::UploadImage(spec) => Some(spec.retained_bytes()),
            Self::WriteConfig(config) => Some(config.len()),
            Self::Compound { steps } => {
                let mut total = 0usize;
                for step in steps {
                    total = total.checked_add(step.retained_bytes())?;
                }
                Some(total)
            }
        }
    }

    pub fn is_mutating(&self) -> bool {
        match self {
            Self::ReadConfig | Self::ReadIdent | Self::ReconcileState => false,
            Self::UploadImage(_) | Self::WriteConfig(_) => true,
            Self::Compound { steps } => steps.iter().any(CompoundStep::is_mutating),
        }
    }

    pub fn is_partial_mutation(&self) -> bool {
        match self {
            Self::ReadConfig | Self::ReadIdent | Self::ReconcileState => false,
            Self::UploadImage(spec) => spec.want_partial,
            Self::WriteConfig(_) => false,
            Self::Compound { steps } => steps.iter().any(CompoundStep::is_partial_mutation),
        }
    }

    pub fn requires_encryption(&self) -> bool {
        match self {
            Self::ReadConfig | Self::ReadIdent | Self::ReconcileState => false,
            Self::UploadImage(spec) => spec.security == DirectSecurity::Encrypted,
            Self::WriteConfig(_) => false,
            Self::Compound { steps } => steps.iter().any(CompoundStep::requires_encryption),
        }
    }

    pub(super) fn into_steps(self) -> DecomposedJob {
        match self {
            Self::ReadConfig => DecomposedJob {
                steps: vec![CompoundStep::ReadConfig],
                is_reconcile: false,
            },
            Self::ReconcileState => DecomposedJob {
                steps: vec![CompoundStep::ReadConfig],
                is_reconcile: true,
            },
            Self::ReadIdent => DecomposedJob {
                steps: vec![CompoundStep::ReadIdent],
                is_reconcile: false,
            },
            Self::UploadImage(spec) => DecomposedJob {
                steps: vec![CompoundStep::UploadImage(spec)],
                is_reconcile: false,
            },
            Self::WriteConfig(config) => DecomposedJob {
                steps: vec![CompoundStep::WriteConfig(config)],
                is_reconcile: false,
            },
            Self::Compound { steps } => DecomposedJob {
                steps,
                is_reconcile: false,
            },
        }
    }
}

pub(super) struct DecomposedJob {
    pub steps: Vec<CompoundStep>,
    pub is_reconcile: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobStage {
    Connecting,
    Authenticating,
    ReadingConfig,
    WritingConfig,
    ReadingIdent,
    Uploading,
    AwaitingRefresh,
    AwaitingStep,
    WaitingReconnect,
    Recovering,
    CleaningUp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgressUnits {
    Bytes,
    Chunks,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobProgress {
    pub job_id: JobId,
    pub stage: JobStage,
    pub sent: u64,
    pub acknowledged: u64,
    pub total: Option<u64>,
    pub units: ProgressUnits,
    pub retries: u32,
    pub chosen_route: Option<RouteId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepResult {
    ConfigRead {
        raw_config: Vec<u8>,
        capabilities: Option<DriveModeCapabilities>,
    },
    IdentRead {
        target: FirmwareTarget,
        panel: Option<(u16, u16)>,
        protocol_minor: u8,
    },
    /// Device ACKed the final `CMD_CONFIG_CHUNK`; it resets itself to apply the config.
    ConfigWritten {
        bytes: usize,
    },
    ImageUploaded {
        route: TransferRoute,
        etag: Option<u32>,
        is_partial: bool,
        retries: u32,
    },
    Reconciled {
        capabilities: Option<DriveModeCapabilities>,
    },
    Reconnected {
        route_id: RouteId,
    },
    Verified {
        label: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectFailureKind {
    Transport,
    Subscription,
    IdentityMismatch,
    PermissionDenied,
    AuthFailed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobResult {
    pub chosen_route: Option<RouteId>,
    pub attempted_routes: Vec<(RouteId, ConnectFailureKind)>,
    pub steps: Vec<StepResult>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RejectReason {
    UnknownDevice,
    DeviceQueueFull,
    GlobalQueueFull,
    DeviceBytesExceeded,
    GlobalBytesExceeded,
    RouteUnavailable,
    PermissionDenied,
    ProvisionalConflict,
    NeedsReconciliation,
    GenerationExhausted,
    InvalidSpec,
    DriverBackpressure,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessError {
    NotFound,
    Unauthorized,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubscribeError {
    NotFound,
    Unauthorized,
    TooManySubscriptions,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelError {
    NotFound,
    Unauthorized,
    AlreadyTerminal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumeStepError {
    NotFound,
    Unauthorized,
    NotAwaitingStep,
    Expired,
    Rejected(RejectReason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeoutPhase {
    Connect,
    Auth,
    Write,
    UploadInactivity,
    Refresh,
    ReservationIdle,
    Reboot,
    Recovery,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FailureReason {
    Transport(String),
    Protocol(String),
    AuthFailed(String),
    PermissionDenied(String),
    IdentityMismatch,
    StaleEtag,
    RouteUnavailable,
    RetryBudgetExceeded,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalOutcome {
    Completed(JobResult),
    CancelledBeforeSubmission,
    Cancelled {
        cleanup_completed: bool,
        outcome_uncertain: bool,
        chosen_route: Option<RouteId>,
        attempted_routes: Vec<(RouteId, ConnectFailureKind)>,
    },
    Rejected(RejectReason),
    TimedOut {
        phase: TimeoutPhase,
        outcome_uncertain: bool,
        chosen_route: Option<RouteId>,
        attempted_routes: Vec<(RouteId, ConnectFailureKind)>,
    },
    Disconnected {
        outcome_uncertain: bool,
        chosen_route: Option<RouteId>,
        attempted_routes: Vec<(RouteId, ConnectFailureKind)>,
    },
    Failed {
        reason: FailureReason,
        outcome_uncertain: bool,
        chosen_route: Option<RouteId>,
        attempted_routes: Vec<(RouteId, ConnectFailureKind)>,
    },
    UnknownDeviceOutcome {
        reason: String,
        chosen_route: Option<RouteId>,
        attempted_routes: Vec<(RouteId, ConnectFailureKind)>,
    },
}

impl TerminalOutcome {
    pub fn is_uncertain(&self) -> bool {
        match self {
            Self::Cancelled {
                outcome_uncertain, ..
            }
            | Self::TimedOut {
                outcome_uncertain, ..
            }
            | Self::Disconnected {
                outcome_uncertain, ..
            }
            | Self::Failed {
                outcome_uncertain, ..
            } => *outcome_uncertain,
            Self::UnknownDeviceOutcome { .. } => true,
            Self::Completed(_) | Self::CancelledBeforeSubmission | Self::Rejected(_) => false,
        }
    }

    pub(crate) fn with_route_diagnostics(
        self,
        route: Option<RouteId>,
        attempts: Vec<(RouteId, ConnectFailureKind)>,
    ) -> Self {
        match self {
            Self::Cancelled {
                cleanup_completed,
                outcome_uncertain,
                ..
            } => Self::Cancelled {
                cleanup_completed,
                outcome_uncertain,
                chosen_route: route,
                attempted_routes: attempts,
            },
            Self::TimedOut {
                phase,
                outcome_uncertain,
                ..
            } => Self::TimedOut {
                phase,
                outcome_uncertain,
                chosen_route: route,
                attempted_routes: attempts,
            },
            Self::Disconnected {
                outcome_uncertain, ..
            } => Self::Disconnected {
                outcome_uncertain,
                chosen_route: route,
                attempted_routes: attempts,
            },
            Self::Failed {
                reason,
                outcome_uncertain,
                ..
            } => Self::Failed {
                reason,
                outcome_uncertain,
                chosen_route: route,
                attempted_routes: attempts,
            },
            Self::UnknownDeviceOutcome { reason, .. } => Self::UnknownDeviceOutcome {
                reason,
                chosen_route: route,
                attempted_routes: attempts,
            },
            other => other,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResultLookup {
    Pending,
    Completed(TerminalOutcome),
    Unauthorized,
    Expired,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionStateSnapshot {
    Disconnected,
    Connecting,
    Connected {
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
        authenticated: bool,
    },
    CleaningUp,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteSnapshot {
    pub route_id: RouteId,
    pub kind: RouteKind,
    pub capabilities: RouteCapabilities,
    pub verified: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveModeSummary {
    pub mode_index: u8,
    pub name: String,
    pub color_scheme: u8,
    pub passes: u8,
    pub requires_old_and_new_planes: bool,
    #[serde(default)]
    pub supports_rectangle: bool,
    #[serde(default)]
    pub rectangle_requires_full_frame: bool,
    #[serde(default)]
    pub rectangle_alignment: u8,
    #[serde(default)]
    pub hold_code_mask: Option<u8>,
    #[serde(default)]
    pub held_k_code: Option<u8>,
    #[serde(default)]
    pub single_pass_hold_code: Option<u8>,
    #[serde(default)]
    pub single_pass_held_k_code: Option<u8>,
}

impl DriveModeSummary {
    /// Returns validated single-pass hold-code substitution parameters when this mode
    /// is a proven single-pass hold-capable mode.
    pub const fn hold_spec(&self) -> Option<HoldCodeSpec> {
        let Some(hold_code) = self.single_pass_hold_code else {
            return None;
        };
        Some(HoldCodeSpec {
            hold_code: PanelCode::from_raw(hold_code),
            held_k_code: match self.single_pass_held_k_code {
                Some(k) => Some(PanelCode::from_raw(k)),
                None => None,
            },
        })
    }

    /// Validates a partial update for `frame_wire_scheme` and `rect` against this mode's
    /// color scheme, rectangle support, declared alignment, wire density, and hold-code spec.
    pub const fn validate_partial(
        &self,
        frame_wire_scheme: u8,
        panel_width: u16,
        panel_height: u16,
        rect: PartialRect,
    ) -> Result<ValidatedConfiguredPartial, DriveModeError> {
        ValidatedConfiguredPartial::validate_mode_contract(
            self.mode_index,
            self.color_scheme,
            frame_wire_scheme,
            panel_width,
            panel_height,
            rect,
            self.supports_rectangle,
            self.rectangle_requires_full_frame,
            self.rectangle_alignment,
            self.requires_old_and_new_planes,
            self.hold_spec(),
        )
    }
}

/// Resolved effective upload capabilities for a device and optional FW 3.x `drive_mode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffectiveUploadCapabilities {
    pub transfer_caps: TransferCapabilities,
    pub partial_requires_full_frame: bool,
    pub drive_mode_supports_rect: bool,
    pub drive_expected_passes: u8,
    pub partial_wire_layout: PartialWireLayout,
    pub partial_rect_alignment: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalibrationEntrySummary {
    pub code: u16,
    pub lab_x100: [i16; 3],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalibrationSummary {
    pub mode_index: u8,
    pub cal_flags: u8,
    pub measured: bool,
    pub entries: Vec<CalibrationEntrySummary>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigDeviceMetadata {
    pub friendly_name: Option<String>,
    pub model_name: Option<String>,
    pub manufacturer_name: Option<String>,
    pub device_location: Option<String>,
    pub active_width_mm: u16,
    pub active_height_mm: u16,
    pub screen_diagonal_tenths_inch: u16,
    pub display_count: u8,
    #[serde(default)]
    pub capacity_estimator_wire: Option<u8>,
    #[serde(default)]
    pub power_mode_wire: Option<u8>,
}

/// Serializable subset of [`DeviceSnapshot`] persisted across process restarts
/// so subsequent BLE sessions can skip `ReadIdent`/`ReadConfig` and dither
/// before connecting (`OD-154`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedTagSnapshot {
    pub display_name: Option<String>,
    pub panel_width: u16,
    pub panel_height: u16,
    pub supports_pipe: bool,
    pub supports_compression: bool,
    pub supports_partial: bool,
    pub is_1bpp: bool,
    pub drive_caps: Option<CachedDriveCaps>,
    #[serde(default)]
    pub drive_modes: Vec<DriveModeSummary>,
    #[serde(default)]
    pub calibrations: Vec<CalibrationSummary>,
    pub gray4_code_map: Option<[u8; 4]>,
    pub config_metadata: Option<ConfigDeviceMetadata>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedDriveCaps {
    pub supports_fast_mono: bool,
    pub supports_colour16: bool,
    pub supports_rectangle: bool,
    pub supports_hold_code: bool,
    pub supports_partial_update: bool,
    pub is_1bpp: bool,
    pub color_scheme: u8,
    pub width: u16,
    pub height: u16,
    pub partial_requires_full_frame: bool,
}

impl CachedTagSnapshot {
    pub fn from_device_snapshot(snap: &DeviceSnapshot) -> Option<Self> {
        let (panel_width, panel_height) = snap.panel?;
        if panel_width == 0 || panel_height == 0 {
            return None;
        }
        Some(Self {
            display_name: snap.display_name.clone(),
            panel_width,
            panel_height,
            supports_pipe: snap.transfer_capabilities.supports_pipe,
            supports_compression: snap.transfer_capabilities.supports_compression,
            supports_partial: snap.transfer_capabilities.supports_partial,
            is_1bpp: snap.transfer_capabilities.is_1bpp,
            drive_caps: snap.drive_capabilities.map(|c| CachedDriveCaps {
                supports_fast_mono: c.supports_fast_mono(),
                supports_colour16: c.supports_colour16(),
                supports_rectangle: c.supports_rectangle(),
                supports_hold_code: c.supports_hold_code(),
                supports_partial_update: c.supports_partial_update(),
                is_1bpp: c.is_1bpp(),
                color_scheme: c.color_scheme(),
                width: c.width(),
                height: c.height(),
                partial_requires_full_frame: c.partial_requires_full_frame(),
            }),
            drive_modes: snap.drive_modes.clone(),
            calibrations: snap.calibrations.clone(),
            gray4_code_map: snap.gray4_code_map,
            config_metadata: snap.config_metadata.clone(),
        })
    }

    pub fn into_device_snapshot(self, device_id: DeviceId) -> DeviceSnapshot {
        DeviceSnapshot {
            device_id,
            display_name: self.display_name,
            target: None,
            panel: Some((self.panel_width, self.panel_height)),
            last_msd: None,
            connection: ConnectionStateSnapshot::Disconnected,
            routes: Vec::new(),
            transfer_capabilities: TransferCapabilities {
                supports_pipe: self.supports_pipe,
                supports_compression: self.supports_compression,
                supports_partial: self.supports_partial,
                is_1bpp: self.is_1bpp,
            },
            drive_capabilities: self.drive_caps.map(|c| {
                DriveModeCapabilities::from_parts(
                    c.supports_fast_mono,
                    c.supports_colour16,
                    c.supports_rectangle,
                    c.supports_hold_code,
                    c.supports_partial_update,
                    c.is_1bpp,
                    c.color_scheme,
                    c.width,
                    c.height,
                    c.partial_requires_full_frame,
                )
            }),
            drive_modes: self.drive_modes,
            calibrations: self.calibrations,
            gray4_code_map: self.gray4_code_map,
            config_metadata: self.config_metadata,
            partial_state: PartialState::default(),
            needs_reconciliation: false,
            needs_display_baseline: false,
            provisional_conflicts: Vec::new(),
            active_job: None,
            queued_jobs: 0,
        }
    }
}

/// Device identity and configuration-hash snapshot bound to a confirmed display
/// baseline (`OD-203` §5.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceBaselineContext {
    pub target: Option<FirmwareTarget>,
    pub panel: Option<(u16, u16)>,
    pub config_hash: Option<[u8; 32]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceSnapshot {
    pub device_id: DeviceId,
    pub display_name: Option<String>,
    pub target: Option<FirmwareTarget>,
    pub panel: Option<(u16, u16)>,
    pub last_msd: Option<ManufacturerData>,
    pub connection: ConnectionStateSnapshot,
    pub routes: Vec<RouteSnapshot>,
    pub transfer_capabilities: TransferCapabilities,
    pub drive_capabilities: Option<DriveModeCapabilities>,
    pub drive_modes: Vec<DriveModeSummary>,
    pub calibrations: Vec<CalibrationSummary>,
    pub gray4_code_map: Option<[u8; 4]>,
    pub config_metadata: Option<ConfigDeviceMetadata>,
    pub partial_state: PartialState,
    pub needs_reconciliation: bool,
    pub needs_display_baseline: bool,
    pub provisional_conflicts: Vec<String>,
    pub active_job: Option<JobId>,
    pub queued_jobs: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoordinatorSnapshot {
    pub revision: SnapshotRevision,
    pub devices: Vec<DeviceSnapshot>,
}

/// Outcome of an authentication attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthOutcome {
    Authenticated {
        expires_at: Option<u64>,
        session_tag: u64,
    },
    Failed(String),
}

/// Distinct newtype IDs prevent mixing `WriteId` and `ConnectionGeneration`
/// at compile time (`OD-164`):
///
/// ```
/// use od_host::coordinator::types::{
///     ConnectionGeneration, ConnectionHandle, CoordinatorEvent, DeviceId, WriteId,
/// };
///
/// let _ok = CoordinatorEvent::WriteCompleted {
///     device_id: DeviceId(1),
///     handle: ConnectionHandle(2),
///     generation: ConnectionGeneration(3),
///     write_id: WriteId(4),
/// };
/// ```
///
/// ```compile_fail
/// use od_host::coordinator::types::{
///     ConnectionHandle, CoordinatorEvent, DeviceId, WriteId,
/// };
///
/// let _bad = CoordinatorEvent::WriteCompleted {
///     device_id: DeviceId(1),
///     handle: ConnectionHandle(2),
///     generation: WriteId(4), // wrong ID type
///     write_id: WriteId(4),
/// };
/// ```
#[derive(Clone, Debug)]
pub enum CoordinatorEvent {
    Connected {
        device_id: DeviceId,
        route_id: RouteId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
    },
    ConnectFailed {
        device_id: DeviceId,
        route_id: RouteId,
        generation: ConnectionGeneration,
        kind: ConnectFailureKind,
        reason: String,
    },
    WriteCompleted {
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
        write_id: WriteId,
    },
    WriteFailed {
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
        write_id: WriteId,
        reason: String,
    },
    Notification {
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
        frame: Vec<u8>,
    },
    Disconnected {
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
    },
    OrderedDrainCompleted {
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
        drain_token: DrainToken,
    },
    ReceivePathRetired {
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
    },
    AuthCompleted {
        device_id: DeviceId,
        generation: ConnectionGeneration,
        request_id: AuthRequestId,
        outcome: AuthOutcome,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoordinatorEffect {
    Connect {
        device_id: DeviceId,
        route_id: RouteId,
        route_kind: RouteKind,
        generation: ConnectionGeneration,
    },
    CancelConnect {
        device_id: DeviceId,
        generation: ConnectionGeneration,
    },
    Disconnect {
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
    },
    Transmit {
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
        write_id: WriteId,
        frame: Vec<u8>,
    },
    RetireReceivePath {
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
    },
    BeginOrderedDrain {
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
        drain_token: DrainToken,
    },
    StartAuth {
        device_id: DeviceId,
        generation: ConnectionGeneration,
        request_id: AuthRequestId,
    },
    JobTerminal {
        job_id: JobId,
        outcome: TerminalOutcome,
    },
}
