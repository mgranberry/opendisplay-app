//! Single authoritative step-planning and fallback-preparation boundary (`OD-168`).
//!
//! Responsibilities owned here:
//! - Explicit plan variants for normal config reads, verification/recovery config reads,
//!   reconcile config reads, and image uploads.
//! - Compile-time baseline enforcement ([`ValidatedBaseline`]) so partial upload plans
//!   cannot be constructed without a verified displayed baseline ETag.
//! - Move-only single-use fallback authorization ([`FallbackPermit`] -> [`FallbackReceipt`])
//!   preserving source identity, absolute operation deadline, and refresh intent.
//! - Shared driver preparation for both initial starts and single fallback restarts,
//!   keeping direct/pipe driver constructors private to the preparation path.
//! - Distinct typed read outcomes ([`NormalConfigReadResult`], [`VerifyConfigReadResult`],
//!   [`ReconcileConfigReadResult`]) so verification reads cannot be mistaken for ordinary reads.
//!
//! # Compile-time boundary examples
//!
//! Valid partial plan using a [`ValidatedBaseline`] obtained from [`PartialState`]:
//!
//! ```
//! use od_host::coordinator::step_plan::{
//!     FallbackPermit, FallbackTrigger, NormalConfigReadResult, UploadRefreshIntent,
//!     ValidatedBaseline, VerifyConfigReadResult,
//! };
//! use od_proto::drive_modes::PartialState;
//!
//! let mut state = PartialState::default();
//! state.record_full_refresh(Some(0x1234_5678));
//! let baseline = ValidatedBaseline::from_partial_state(&state).expect("verified baseline");
//! let intent = UploadRefreshIntent::Partial { baseline };
//! assert_eq!(intent.baseline_etag(), Some(0x1234_5678));
//!
//! let receipt = FallbackPermit::mint_for_doctest()
//!     .consume(FallbackTrigger::DrivePipeUnsupported, false)
//!     .expect("single-use fallback permit accepted");
//! assert_eq!(receipt.drive_mode(), 0);
//!
//! let verify = VerifyConfigReadResult::new_for_doctest("post-write");
//! assert_eq!(verify.label(), "post-write");
//! ```
//!
//! Constructing a partial plan without a [`ValidatedBaseline`] (forging the private token)
//! fails to compile:
//!
//! ```compile_fail
//! use od_host::coordinator::step_plan::{UploadRefreshIntent, ValidatedBaseline};
//!
//! let forged = ValidatedBaseline { etag: 42 };
//! let _intent = UploadRefreshIntent::Partial { baseline: forged };
//! ```
//!
//! Reusing a consumed [`FallbackPermit`] fails to compile:
//!
//! ```compile_fail
//! use od_host::coordinator::step_plan::{FallbackPermit, FallbackTrigger};
//!
//! let permit = FallbackPermit::mint_for_doctest();
//! let _first = permit.consume(FallbackTrigger::DrivePipeUnsupported, false);
//! let _second = permit.consume(FallbackTrigger::DrivePipeUnsupported, false);
//! ```
//!
//! Passing a [`VerifyConfigReadResult`] where a [`NormalConfigReadResult`] is expected
//! fails to compile:
//!
//! ```compile_fail
//! use od_host::coordinator::step_plan::{NormalConfigReadResult, VerifyConfigReadResult};
//!
//! fn accept_normal(_res: NormalConfigReadResult) {}
//!
//! let verify = VerifyConfigReadResult::new_for_doctest("post-write");
//! accept_normal(verify);
//! ```

#[cfg(kani)]
use od_proto::direct::PARTIAL_PIXEL_ALIGNMENT;
use od_proto::direct::{DirectSecurity, TransferCapabilities};
use od_proto::drive_modes::{DriveModeCapabilities, PartialRect, PartialState, PartialWireLayout};
use od_proto::upload_policy::{
    plan_upload, CompressionPolicy, UpdateKind, UploadBaseline, UploadPath, UploadPolicyError,
    UploadPolicyRequest,
};

use super::driver::{
    ConfigReadDriver, DriverDeadlineKind, DriverStep, ImageUploadDriver, UploadDeadlines,
    UploadPreparedPayload,
};
use super::routing::{route_permitted, AdmissionRequirements};
use super::state::RunningStepKind;
use super::types::{
    CallerPermissions, CoordinatorConfig, DeviceId, FailureReason, RouteCapabilities, RouteId,
    RouteKind, RouteSnapshot, StepResult, UploadImageSpec, UploadRefreshMode,
};

/// Proof token witnessing that [`PartialState`] holds a verified displayed baseline ETag.
///
/// The inner field is private so callers can only obtain this token via
/// [`ValidatedBaseline::from_partial_state`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ValidatedBaseline {
    etag: u32,
}

impl ValidatedBaseline {
    /// Extracts a validated baseline token if `state` currently has a verified non-zero displayed ETag.
    pub fn from_partial_state(state: &PartialState) -> Option<Self> {
        state
            .displayed_etag()
            .filter(|&etag| etag != 0)
            .map(|etag| Self { etag })
    }

    /// Returns the verified baseline ETag.
    pub const fn etag(self) -> u32 {
        self.etag
    }
}

/// Explicit upload refresh intent. Partial updates structurally require a [`ValidatedBaseline`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadRefreshIntent {
    Full,
    Fast,
    Partial { baseline: ValidatedBaseline },
}

impl UploadRefreshIntent {
    /// Maps the intent to the wire [`UpdateKind`].
    pub const fn update_kind(self) -> UpdateKind {
        match self {
            Self::Full => UpdateKind::Full,
            Self::Fast => UpdateKind::Fast,
            Self::Partial { .. } => UpdateKind::Partial,
        }
    }

    /// Returns the verified baseline ETag when partial, or `None` for full/fast updates.
    pub const fn baseline_etag(self) -> Option<u32> {
        match self {
            Self::Full | Self::Fast => None,
            Self::Partial { baseline } => Some(baseline.etag()),
        }
    }
}

/// Purpose of a `CMD_CONFIG_READ` step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigReadPurpose {
    Normal,
    Reconcile,
    VerifyOrRecover { label: String },
}

/// Resolved plan for a single `CMD_CONFIG_READ` step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigReadPlan {
    pub purpose: ConfigReadPurpose,
    pub timeout_ms: u64,
    pub deadline_ms: u64,
    pub(crate) deadline_kind: DriverDeadlineKind,
    pub max_payload: usize,
    pub abort_uncertain: bool,
}

impl ConfigReadPlan {
    pub const fn is_recovery_deadline(&self) -> bool {
        matches!(self.deadline_kind, DriverDeadlineKind::Recovery)
    }

    pub(crate) fn running_step_kind(&self) -> RunningStepKind {
        match &self.purpose {
            ConfigReadPurpose::Normal => RunningStepKind::Normal,
            ConfigReadPurpose::Reconcile => RunningStepKind::Reconcile,
            ConfigReadPurpose::VerifyOrRecover { label } => RunningStepKind::VerifyOrRecover {
                label: label.clone(),
            },
        }
    }
}

/// Plans a `CMD_CONFIG_READ` step (normal, reconcile, or verification/recovery)
/// through one authoritative decision function.
pub fn plan_config_read(
    purpose: ConfigReadPurpose,
    now_ms: u64,
    normal_timeout_ms: u64,
    recovery_timeout_ms: u64,
    max_payload: usize,
) -> ConfigReadPlan {
    let (timeout_ms, deadline_kind, abort_uncertain) = match purpose {
        ConfigReadPurpose::Normal | ConfigReadPurpose::Reconcile => (
            normal_timeout_ms,
            DriverDeadlineKind::UploadInactivity,
            false,
        ),
        ConfigReadPurpose::VerifyOrRecover { .. } => {
            (recovery_timeout_ms, DriverDeadlineKind::Recovery, true)
        }
    };
    ConfigReadPlan {
        purpose,
        timeout_ms,
        deadline_ms: now_ms.saturating_add(timeout_ms),
        deadline_kind,
        max_payload,
        abort_uncertain,
    }
}

/// Distinct result type for an ordinary `CMD_CONFIG_READ`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NormalConfigReadResult {
    raw_config: Vec<u8>,
    capabilities: Option<DriveModeCapabilities>,
}

impl NormalConfigReadResult {
    pub fn raw_config(&self) -> &[u8] {
        &self.raw_config
    }

    pub fn capabilities(&self) -> Option<DriveModeCapabilities> {
        self.capabilities
    }

    pub fn into_step_result(self) -> StepResult {
        StepResult::ConfigRead {
            raw_config: self.raw_config,
            capabilities: self.capabilities,
        }
    }
}

/// Distinct result type for a `VerifyOrRecover` config read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifyConfigReadResult {
    label: String,
}

impl VerifyConfigReadResult {
    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn into_step_result(self) -> StepResult {
        StepResult::Verified { label: self.label }
    }

    #[doc(hidden)]
    pub fn new_for_doctest(label: &str) -> Self {
        Self {
            label: label.to_string(),
        }
    }
}

/// Distinct result type for a `ReconcileState` config read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReconcileConfigReadResult {
    capabilities: Option<DriveModeCapabilities>,
}

impl ReconcileConfigReadResult {
    pub fn capabilities(&self) -> Option<DriveModeCapabilities> {
        self.capabilities
    }

    pub fn into_step_result(self) -> StepResult {
        StepResult::Reconciled {
            capabilities: self.capabilities,
        }
    }
}

/// Typed outcome produced when a planned config read completes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompletedConfigRead {
    Normal(NormalConfigReadResult),
    Verify(VerifyConfigReadResult),
    Reconcile(ReconcileConfigReadResult),
}

impl CompletedConfigRead {
    pub fn into_step_result(self) -> StepResult {
        match self {
            Self::Normal(r) => r.into_step_result(),
            Self::Verify(r) => r.into_step_result(),
            Self::Reconcile(r) => r.into_step_result(),
        }
    }
}

/// Classifies a raw config-read completion into its purpose-specific result type.
pub fn classify_completed_config_read(
    purpose: &ConfigReadPurpose,
    raw_config: Vec<u8>,
    capabilities: Option<DriveModeCapabilities>,
) -> CompletedConfigRead {
    match purpose {
        ConfigReadPurpose::Normal => CompletedConfigRead::Normal(NormalConfigReadResult {
            raw_config,
            capabilities,
        }),
        ConfigReadPurpose::VerifyOrRecover { label } => {
            CompletedConfigRead::Verify(VerifyConfigReadResult {
                label: label.clone(),
            })
        }
        ConfigReadPurpose::Reconcile => {
            CompletedConfigRead::Reconcile(ReconcileConfigReadResult { capabilities })
        }
    }
}

/// Eligible or ineligible trigger passed when consuming a [`FallbackPermit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackTrigger {
    /// Device rejected pipelined `0x0085` negotiation with `OD_ERR_DRIVE_UNSUPPORTED`
    /// before any commit could occur.
    DrivePipeUnsupported,
    /// Any other failure class (stale ETag, post-END error, auth failure, timeout, disconnect).
    Ineligible,
}

/// Reason a [`FallbackPermit`] consumption was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackRejected {
    /// A commit may already have taken effect (`outcome_uncertain == true`).
    OutcomeUncertain,
    /// The failure trigger is not eligible for fallback.
    IneligibleTrigger,
}

/// Move-only, non-`Clone`, `#[must_use]` permit authorizing at most one Pipe-to-Direct
/// fallback for an active upload attempt while preserving source identity, absolute
/// operation deadline, and refresh intent.
#[must_use = "FallbackPermit must be consumed on eligible fallback or retired with the step"]
#[derive(Debug, PartialEq, Eq)]
pub struct FallbackPermit {
    source_id: u64,
    drive_mode: u8,
    absolute_inactivity_deadline_ms: u64,
    inactivity_timeout_ms: u64,
    refresh_timeout_ms: u64,
    refresh_intent: UploadRefreshIntent,
    prior_displayed_etag: Option<core::num::NonZeroU32>,
    max_payload: usize,
}

/// Read-only receipt produced by consuming a [`FallbackPermit`] once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FallbackReceipt {
    source_id: u64,
    drive_mode: u8,
    absolute_inactivity_deadline_ms: u64,
    inactivity_timeout_ms: u64,
    refresh_timeout_ms: u64,
    refresh_intent: UploadRefreshIntent,
    prior_displayed_etag: Option<core::num::NonZeroU32>,
    max_payload: usize,
}

impl FallbackPermit {
    /// Consumes this permit by value, returning a [`FallbackReceipt`] iff the trigger is
    /// eligible and no commit uncertainty exists.
    pub fn consume(
        self,
        trigger: FallbackTrigger,
        outcome_uncertain: bool,
    ) -> Result<FallbackReceipt, FallbackRejected> {
        if outcome_uncertain {
            return Err(FallbackRejected::OutcomeUncertain);
        }
        if trigger != FallbackTrigger::DrivePipeUnsupported {
            return Err(FallbackRejected::IneligibleTrigger);
        }
        Ok(FallbackReceipt {
            source_id: self.source_id,
            drive_mode: self.drive_mode,
            absolute_inactivity_deadline_ms: self.absolute_inactivity_deadline_ms,
            inactivity_timeout_ms: self.inactivity_timeout_ms,
            refresh_timeout_ms: self.refresh_timeout_ms,
            refresh_intent: self.refresh_intent,
            prior_displayed_etag: self.prior_displayed_etag,
            max_payload: self.max_payload,
        })
    }

    pub const fn source_id(&self) -> u64 {
        self.source_id
    }

    pub const fn drive_mode(&self) -> u8 {
        self.drive_mode
    }

    pub const fn absolute_inactivity_deadline_ms(&self) -> u64 {
        self.absolute_inactivity_deadline_ms
    }

    pub const fn refresh_intent(&self) -> UploadRefreshIntent {
        self.refresh_intent
    }

    #[doc(hidden)]
    pub fn mint_for_doctest() -> Self {
        Self {
            source_id: 1,
            drive_mode: 0,
            absolute_inactivity_deadline_ms: 5_000,
            inactivity_timeout_ms: 5_000,
            refresh_timeout_ms: 10_000,
            refresh_intent: UploadRefreshIntent::Full,
            prior_displayed_etag: None,
            max_payload: 244,
        }
    }
}

impl FallbackReceipt {
    pub const fn source_id(self) -> u64 {
        self.source_id
    }

    pub const fn drive_mode(self) -> u8 {
        self.drive_mode
    }

    pub const fn absolute_inactivity_deadline_ms(self) -> u64 {
        self.absolute_inactivity_deadline_ms
    }

    pub const fn inactivity_timeout_ms(self) -> u64 {
        self.inactivity_timeout_ms
    }

    pub const fn refresh_timeout_ms(self) -> u64 {
        self.refresh_timeout_ms
    }

    pub const fn refresh_intent(self) -> UploadRefreshIntent {
        self.refresh_intent
    }

    pub const fn max_payload(self) -> usize {
        self.max_payload
    }
}

/// Resolved transport path for an upload step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlannedUploadPath {
    Pipe,
    Direct,
    DrivePipe(u8),
    DriveDirect(u8),
}

/// Pure rejection reasons from step planning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepPlanError {
    /// Partial update requested without a verified baseline ETag in [`PartialState`].
    StaleBaseline,
    /// Underlying upload policy rejected the capability/request combination.
    Policy(UploadPolicyError),
}

impl StepPlanError {
    pub(crate) fn into_failure_reason(self) -> FailureReason {
        match self {
            Self::StaleBaseline | Self::Policy(UploadPolicyError::MissingBaseline) => {
                FailureReason::StaleEtag
            }
            Self::Policy(other) => {
                FailureReason::Protocol(format!("upload policy rejected request: {other:?}"))
            }
        }
    }
}

/// Complete, pure input to [`plan_upload_attempt`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UploadPlanInput {
    pub source_id: u64,
    pub now_ms: u64,
    pub inactivity_timeout_ms: u64,
    pub refresh_timeout_ms: u64,
    pub max_payload: usize,
    pub capabilities: TransferCapabilities,
    pub supports_fast_refresh: bool,
    pub partial_requires_full_frame: bool,
    pub drive_mode_supports_rect: bool,
    pub drive_expected_passes: u8,
    pub partial_wire_layout: PartialWireLayout,
    pub partial_rect_alignment: u16,
    pub drive_pipe_unsupported: bool,
    pub security: DirectSecurity,
    pub require_auth: bool,
    pub prefer_compression: bool,
    pub want_partial: bool,
    pub refresh_mode: UploadRefreshMode,
    pub drive_mode: Option<u8>,
    pub partial_rect: Option<PartialRect>,
    pub width: u16,
    pub height: u16,
    pub uncompressed_size: u32,
    pub proposed_etag: Option<u32>,
    pub partial_state: PartialState,
}

/// Single resolved upload request consumed by both initial start and fallback preparation.
#[derive(Debug, PartialEq, Eq)]
pub struct ResolvedUploadPlan {
    pub source_id: u64,
    pub path: PlannedUploadPath,
    pub refresh_intent: UploadRefreshIntent,
    pub drive_mode: Option<u8>,
    pub drive_pipe_unsupported: bool,
    pub absolute_inactivity_deadline_ms: u64,
    pub inactivity_timeout_ms: u64,
    pub refresh_timeout_ms: u64,
    pub max_payload: usize,
    pub capabilities: TransferCapabilities,
    pub supports_fast_refresh: bool,
    pub partial_requires_full_frame: bool,
    pub drive_mode_supports_rect: bool,
    pub drive_expected_passes: u8,
    pub partial_wire_layout: PartialWireLayout,
    pub partial_rect_alignment: u16,
    pub security: DirectSecurity,
    pub require_auth: bool,
    pub prefer_compression: bool,
    pub partial_rect: Option<PartialRect>,
    pub width: u16,
    pub height: u16,
    pub uncompressed_size: u32,
    pub proposed_etag: Option<u32>,
    pub fallback_permit: Option<FallbackPermit>,
}

/// Resolves an initial upload step into a single [`ResolvedUploadPlan`].
///
/// Enforces baseline validation for partial updates and mints at most one
/// [`FallbackPermit`] when the resolved path is [`PlannedUploadPath::DrivePipe`].
pub fn plan_upload_attempt(input: &UploadPlanInput) -> Result<ResolvedUploadPlan, StepPlanError> {
    let requested_kind = if input.want_partial {
        UpdateKind::Partial
    } else {
        match input.refresh_mode {
            UploadRefreshMode::Full => UpdateKind::Full,
            UploadRefreshMode::Fast => UpdateKind::Fast,
            UploadRefreshMode::Partial => UpdateKind::Partial,
        }
    };
    let refresh_intent = match requested_kind {
        UpdateKind::Full => UploadRefreshIntent::Full,
        UpdateKind::Fast => UploadRefreshIntent::Fast,
        UpdateKind::Partial => {
            if !input.capabilities.supports_partial || !input.capabilities.is_1bpp {
                return Err(StepPlanError::Policy(
                    UploadPolicyError::UnsupportedRefreshMode,
                ));
            }
            let baseline = ValidatedBaseline::from_partial_state(&input.partial_state)
                .ok_or(StepPlanError::StaleBaseline)?;
            UploadRefreshIntent::Partial { baseline }
        }
    };
    let baseline = match refresh_intent {
        UploadRefreshIntent::Partial { baseline } => UploadBaseline::Verified {
            etag: baseline.etag(),
        },
        UploadRefreshIntent::Full | UploadRefreshIntent::Fast => input
            .partial_state
            .displayed_etag()
            .map_or(UploadBaseline::None, |etag| UploadBaseline::Verified {
                etag,
            }),
    };
    let need_committed_etag =
        input.proposed_etag.is_some() || requested_kind == UpdateKind::Partial;
    let policy_req = UploadPolicyRequest {
        kind: requested_kind,
        width: input.width,
        height: input.height,
        partial_rect: input.partial_rect,
        baseline,
        need_committed_etag,
        supports_fast_refresh: input.supports_fast_refresh,
        partial_requires_full_frame: input.partial_requires_full_frame,
        compression: if input.prefer_compression {
            CompressionPolicy::Auto
        } else {
            CompressionPolicy::ForceUncompressed
        },
        max_payload: input.max_payload,
        security: input.security,
        require_auth: input.require_auth,
    };
    let policy_plan =
        plan_upload(&input.capabilities, &policy_req).map_err(StepPlanError::Policy)?;
    let absolute_inactivity_deadline_ms = input.now_ms.saturating_add(input.inactivity_timeout_ms);

    let (path, fallback_permit) = match input.drive_mode {
        Some(mode) => {
            if input.capabilities.supports_pipe
                && input.security == DirectSecurity::Plaintext
                && !input.drive_pipe_unsupported
            {
                let permit = FallbackPermit {
                    source_id: input.source_id,
                    drive_mode: mode,
                    absolute_inactivity_deadline_ms,
                    inactivity_timeout_ms: input.inactivity_timeout_ms,
                    refresh_timeout_ms: input.refresh_timeout_ms,
                    refresh_intent,
                    prior_displayed_etag: input
                        .partial_state
                        .displayed_etag()
                        .and_then(core::num::NonZeroU32::new),
                    max_payload: input.max_payload,
                };
                (PlannedUploadPath::DrivePipe(mode), Some(permit))
            } else {
                (PlannedUploadPath::DriveDirect(mode), None)
            }
        }
        None => match policy_plan.path {
            UploadPath::Pipe => (PlannedUploadPath::Pipe, None),
            UploadPath::Direct => (PlannedUploadPath::Direct, None),
        },
    };

    Ok(ResolvedUploadPlan {
        source_id: input.source_id,
        path,
        refresh_intent,
        drive_mode: input.drive_mode,
        drive_pipe_unsupported: input.drive_pipe_unsupported,
        absolute_inactivity_deadline_ms,
        inactivity_timeout_ms: input.inactivity_timeout_ms,
        refresh_timeout_ms: input.refresh_timeout_ms,
        max_payload: input.max_payload,
        capabilities: input.capabilities,
        supports_fast_refresh: input.supports_fast_refresh,
        partial_requires_full_frame: input.partial_requires_full_frame,
        drive_mode_supports_rect: input.drive_mode_supports_rect,
        drive_expected_passes: input.drive_expected_passes.max(1),
        partial_wire_layout: input.partial_wire_layout,
        partial_rect_alignment: input.partial_rect_alignment,
        security: input.security,
        require_auth: input.require_auth,
        prefer_compression: input.prefer_compression,
        partial_rect: input.partial_rect,
        width: input.width,
        height: input.height,
        uncompressed_size: input.uncompressed_size,
        proposed_etag: input.proposed_etag,
        fallback_permit,
    })
}

/// Builds the single-use Direct fallback [`ResolvedUploadPlan`] from a consumed
/// [`FallbackReceipt`], preserving source identity, absolute operation deadline,
/// refresh intent, and issuing **no** further [`FallbackPermit`].
pub fn plan_fallback_upload(
    receipt: FallbackReceipt,
    input: &UploadPlanInput,
) -> Result<ResolvedUploadPlan, StepPlanError> {
    let mut fallback_input = *input;
    fallback_input.source_id = receipt.source_id;
    fallback_input.drive_mode = Some(receipt.drive_mode);
    fallback_input.drive_pipe_unsupported = true;
    fallback_input.max_payload = receipt.max_payload;
    fallback_input.inactivity_timeout_ms = receipt.inactivity_timeout_ms;
    fallback_input.refresh_timeout_ms = receipt.refresh_timeout_ms;
    match receipt.refresh_intent {
        UploadRefreshIntent::Full => {
            fallback_input.want_partial = false;
            fallback_input.refresh_mode = UploadRefreshMode::Full;
            if let Some(etag) = receipt.prior_displayed_etag {
                fallback_input
                    .partial_state
                    .record_full_refresh(Some(etag.get()));
            }
        }
        UploadRefreshIntent::Fast => {
            fallback_input.want_partial = false;
            fallback_input.refresh_mode = UploadRefreshMode::Fast;
            if let Some(etag) = receipt.prior_displayed_etag {
                fallback_input
                    .partial_state
                    .record_full_refresh(Some(etag.get()));
            }
        }
        UploadRefreshIntent::Partial { baseline } => {
            fallback_input.want_partial = true;
            fallback_input.refresh_mode = UploadRefreshMode::Partial;
            fallback_input
                .partial_state
                .record_full_refresh(Some(baseline.etag()));
        }
    }

    let mut plan = plan_upload_attempt(&fallback_input)?;
    // Preserve the exact original absolute deadline and guarantee no second permit.
    plan.absolute_inactivity_deadline_ms = receipt.absolute_inactivity_deadline_ms;
    plan.refresh_intent = receipt.refresh_intent;
    plan.fallback_permit = None;
    Ok(plan)
}

/// Route staging decision produced by [`plan_reconnect_step`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReconnectRouteDecision {
    /// Reconnect on the current chosen route without staging a new endpoint.
    KeepCurrent,
    /// Switch to an already-known route owned by this device.
    UseExisting(RouteId),
    /// Stage a brand-new, unverified candidate route (`verified == false`) pending
    /// post-reboot `READ_IDENT` and independent hardware-key confirmation.
    StageNew(RouteSnapshot),
}

/// Resolved plan for a `PlannedReconnect` step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedReconnectPlan {
    pub route_decision: ReconnectRouteDecision,
    pub reboot_deadline_ms: u64,
    pub verify_identity: bool,
}

/// Pure prerequisite rejection for [`plan_reconnect_step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReconnectPlanError {
    /// Requested `new_route` is already owned by a different device.
    OwnedByAnotherDevice,
    /// Caller permissions do not allow connecting over the requested route.
    PermissionDenied,
}

impl ReconnectPlanError {
    pub(crate) fn into_failure_reason(self) -> FailureReason {
        match self {
            Self::OwnedByAnotherDevice => FailureReason::Protocol(
                "planned reconnect new_route belongs to another device".into(),
            ),
            Self::PermissionDenied => FailureReason::PermissionDenied(
                "planned reconnect route is not permitted for caller".into(),
            ),
        }
    }
}

/// Plans a `PlannedReconnect` step: validates route ownership and caller transport
/// permissions, ensures any newly staged route starts unverified (`verified == false`),
/// and computes the absolute `reboot_deadline_ms`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_reconnect_step(
    device_id: DeviceId,
    new_route: Option<RouteKind>,
    route_owner: Option<DeviceId>,
    existing_route: Option<RouteSnapshot>,
    permissions: CallerPermissions,
    requires_encryption: bool,
    verify_identity: bool,
    now_ms: u64,
    reboot_timeout_ms: u64,
) -> Result<PlannedReconnectPlan, ReconnectPlanError> {
    let route_decision = match new_route {
        None => ReconnectRouteDecision::KeepCurrent,
        Some(kind) => {
            if let Some(owner) = route_owner {
                if owner != device_id {
                    return Err(ReconnectPlanError::OwnedByAnotherDevice);
                }
            }
            let preview = existing_route.clone().unwrap_or_else(|| RouteSnapshot {
                route_id: RouteId(0),
                kind,
                capabilities: RouteCapabilities::default(),
                // Never pre-verify a newly staged route before post-reboot
                // READ_IDENT + independent hardware-key confirmation.
                verified: false,
            });
            // During reconnect we connect to run READ_IDENT first; check transport
            // permissions (BLE/LAN/encryption) without requiring pre-verification.
            let connect_req = AdmissionRequirements {
                is_mutating: false,
                is_partial_mutation: false,
                requires_encryption,
            };
            if !route_permitted(&preview, permissions, connect_req) {
                return Err(ReconnectPlanError::PermissionDenied);
            }
            match existing_route {
                Some(existing) => ReconnectRouteDecision::UseExisting(existing.route_id),
                None => ReconnectRouteDecision::StageNew(preview),
            }
        }
    };
    Ok(PlannedReconnectPlan {
        route_decision,
        reboot_deadline_ms: now_ms.saturating_add(reboot_timeout_ms),
        verify_identity,
    })
}

/// Shared preparation path for `CMD_CONFIG_READ` (normal, reconcile, and verification).
pub(super) fn prepare_config_read(
    plan: &ConfigReadPlan,
    now_ms: u64,
    max_pending_early_notifications: usize,
) -> Result<(RunningStepKind, DriverStep), FailureReason> {
    let drv = ConfigReadDriver::start(
        now_ms,
        plan.timeout_ms,
        plan.max_payload,
        max_pending_early_notifications,
        plan.deadline_kind,
    )?;
    Ok((
        plan.running_step_kind(),
        DriverStep::ConfigRead(Box::new(drv)),
    ))
}

/// Shared preparation path for both initial upload starts and single Pipe-to-Direct fallback.
pub(super) fn prepare_upload_driver(
    plan: ResolvedUploadPlan,
    payload: UploadPreparedPayload,
    config: &CoordinatorConfig,
) -> Result<(DriverStep, Option<FallbackPermit>), FailureReason> {
    let max_pipe_writes = u8::try_from(config.max_concurrent_pipe_writes)
        .unwrap_or(u8::MAX)
        .max(1);
    let deadlines = UploadDeadlines::with_absolute_inactivity(
        plan.absolute_inactivity_deadline_ms,
        plan.inactivity_timeout_ms,
        plan.refresh_timeout_ms,
    );
    let retain_raw_for_fallback = plan.fallback_permit.is_some();
    let drv = ImageUploadDriver::start_from_plan(
        &plan,
        payload,
        deadlines,
        config.pipe_ack_retry_timeout_ms,
        config.pipe_tail_flush_timeout_ms,
        config.max_pending_early_notifications,
        config.pipe_req_window,
        config.pipe_req_ack_every,
        max_pipe_writes,
        retain_raw_for_fallback,
    )?;
    Ok((DriverStep::ImageUpload(Box::new(drv)), plan.fallback_permit))
}

/// Builds an [`UploadPlanInput`] from coordinator device/step metadata.
#[allow(clippy::too_many_arguments)]
pub(super) fn upload_plan_input_from_spec(
    source_id: u64,
    now_ms: u64,
    config: &CoordinatorConfig,
    max_payload: usize,
    effective: super::types::EffectiveUploadCapabilities,
    supports_fast_refresh: bool,
    drive_pipe_unsupported: bool,
    partial_state: PartialState,
    spec: &UploadImageSpec,
    uncompressed_size: u32,
) -> UploadPlanInput {
    UploadPlanInput {
        source_id,
        now_ms,
        inactivity_timeout_ms: config.upload_inactivity_timeout_ms,
        refresh_timeout_ms: config.refresh_timeout_ms,
        max_payload,
        capabilities: effective.transfer_caps,
        supports_fast_refresh,
        partial_requires_full_frame: effective.partial_requires_full_frame,
        drive_mode_supports_rect: effective.drive_mode_supports_rect,
        drive_expected_passes: effective.drive_expected_passes.max(1),
        partial_wire_layout: effective.partial_wire_layout,
        partial_rect_alignment: effective.partial_rect_alignment,
        drive_pipe_unsupported,
        security: spec.security,
        require_auth: spec.require_auth,
        prefer_compression: spec.prefer_compression,
        want_partial: spec.want_partial,
        refresh_mode: spec.refresh_mode,
        drive_mode: spec.drive_mode,
        partial_rect: spec.partial_rect,
        width: spec.width,
        height: spec.height,
        uncompressed_size,
        proposed_etag: spec.new_etag,
        partial_state,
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
        RunningStepKind::VerifyOrRecover { label } => Some(
            classify_completed_config_read(
                &ConfigReadPurpose::VerifyOrRecover {
                    label: label.clone(),
                },
                Vec::new(),
                None,
            )
            .into_step_result(),
        ),
        RunningStepKind::Reconcile => match step_res {
            StepResult::ConfigRead {
                raw_config,
                capabilities,
            } => Some(
                classify_completed_config_read(
                    &ConfigReadPurpose::Reconcile,
                    raw_config,
                    capabilities,
                )
                .into_step_result(),
            ),
            other => Some(other),
        },
        RunningStepKind::Normal => match step_res {
            StepResult::ConfigRead {
                raw_config,
                capabilities,
            } => Some(
                classify_completed_config_read(
                    &ConfigReadPurpose::Normal,
                    raw_config,
                    capabilities,
                )
                .into_step_result(),
            ),
            other => Some(other),
        },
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

    #[test]
    fn fallback_permit_rejects_uncertain_and_ineligible_triggers() {
        let permit = FallbackPermit::mint_for_doctest();
        assert_eq!(
            permit.consume(FallbackTrigger::DrivePipeUnsupported, true),
            Err(FallbackRejected::OutcomeUncertain)
        );
        let permit2 = FallbackPermit::mint_for_doctest();
        assert_eq!(
            permit2.consume(FallbackTrigger::Ineligible, false),
            Err(FallbackRejected::IneligibleTrigger)
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn symbolic_input() -> UploadPlanInput {
        let supports_pipe: bool = kani::any();
        let supports_partial: bool = kani::any();
        let supports_compression: bool = kani::any();
        let is_1bpp: bool = kani::any();
        let supports_fast_refresh: bool = kani::any();
        let partial_requires_full_frame: bool = kani::any();
        let drive_mode_supports_rect: bool = kani::any();
        let drive_pipe_unsupported: bool = kani::any();
        let encrypted: bool = kani::any();
        let prefer_compression: bool = kani::any();
        let proposed_etag_some: bool = kani::any();
        let mode_sel: u8 = kani::any();
        kani::assume(mode_sel < 3);
        let (want_partial, refresh_mode) = match mode_sel {
            0 => (false, UploadRefreshMode::Full),
            1 => (false, UploadRefreshMode::Fast),
            _ => (true, UploadRefreshMode::Partial),
        };
        let has_drive_mode: bool = kani::any();
        let drive_mode_idx: u8 = kani::any();
        kani::assume(drive_mode_idx < 4);
        let drive_mode = if has_drive_mode {
            Some(drive_mode_idx)
        } else {
            None
        };
        let baseline_valid: bool = kani::any();
        let baseline_etag: u32 = kani::any();
        kani::assume(baseline_etag != 0);
        let mut partial_state = PartialState::default();
        if baseline_valid {
            partial_state.record_full_refresh(Some(baseline_etag));
        }

        UploadPlanInput {
            source_id: kani::any(),
            now_ms: kani::any(),
            inactivity_timeout_ms: kani::any(),
            refresh_timeout_ms: kani::any(),
            max_payload: 244,
            capabilities: TransferCapabilities {
                supports_compression,
                supports_pipe,
                supports_partial,
                is_1bpp,
            },
            supports_fast_refresh,
            partial_requires_full_frame,
            drive_mode_supports_rect,
            drive_expected_passes: 1,
            partial_wire_layout: PartialWireLayout::LEGACY_TWO_PLANE_1BPP,
            partial_rect_alignment: PARTIAL_PIXEL_ALIGNMENT,
            drive_pipe_unsupported,
            security: if encrypted {
                DirectSecurity::Encrypted
            } else {
                DirectSecurity::Plaintext
            },
            require_auth: false,
            prefer_compression,
            want_partial,
            refresh_mode,
            drive_mode,
            partial_rect: if want_partial {
                Some(PartialRect {
                    x: 0,
                    y: 0,
                    w: 800,
                    h: 480,
                })
            } else {
                None
            },
            width: 800,
            height: 480,
            uncompressed_size: 48_000,
            proposed_etag: if proposed_etag_some {
                Some(0xDEAD_BEEF)
            } else {
                None
            },
            partial_state,
        }
    }

    /// Proves `plan_upload_attempt` against an independent table of capabilities,
    /// refresh mode, security, and baseline validity, covering every resolved path
    /// and rejection class.
    #[kani::proof]
    fn proof_step_plan_selection_matches_independent_table() {
        let input = symbolic_input();
        let res = plan_upload_attempt(&input);

        let is_partial = input.want_partial || input.refresh_mode == UploadRefreshMode::Partial;
        let has_baseline = input.partial_state.displayed_etag().is_some_and(|e| e != 0);

        if is_partial && (!input.capabilities.supports_partial || !input.capabilities.is_1bpp) {
            kani::cover!(true, "unsupported_partial_rejected");
            assert!(
                res == Err(StepPlanError::Policy(
                    UploadPolicyError::UnsupportedRefreshMode
                ))
            );
            return;
        }
        if is_partial && !has_baseline {
            kani::cover!(true, "stale_baseline_rejected");
            assert!(res == Err(StepPlanError::StaleBaseline));
            return;
        }
        if !is_partial
            && input.refresh_mode == UploadRefreshMode::Fast
            && !input.supports_fast_refresh
        {
            kani::cover!(true, "unsupported_fast_rejected");
            assert!(
                res == Err(StepPlanError::Policy(
                    UploadPolicyError::UnsupportedRefreshMode
                ))
            );
            return;
        }

        let Ok(plan) = res else {
            panic!("valid upload input must produce a resolved plan");
        };
        assert!(plan.source_id == input.source_id);
        assert!(
            plan.absolute_inactivity_deadline_ms
                == input.now_ms.saturating_add(input.inactivity_timeout_ms)
        );
        assert!(plan.refresh_timeout_ms == input.refresh_timeout_ms);

        match input.drive_mode {
            Some(mode) => {
                let expect_drive_pipe = input.capabilities.supports_pipe
                    && input.security == DirectSecurity::Plaintext
                    && !input.drive_pipe_unsupported;
                if expect_drive_pipe {
                    kani::cover!(true, "path_drive_pipe");
                    assert!(plan.path == PlannedUploadPath::DrivePipe(mode));
                    assert!(plan.fallback_permit.is_some());
                } else {
                    kani::cover!(true, "path_drive_direct");
                    assert!(plan.path == PlannedUploadPath::DriveDirect(mode));
                    assert!(plan.fallback_permit.is_none());
                }
            }
            None => {
                assert!(plan.fallback_permit.is_none());
                let compressed =
                    input.prefer_compression && input.capabilities.supports_compression;
                let need_committed_etag = input.proposed_etag.is_some() || is_partial;
                let expect_pipe = input.capabilities.supports_pipe
                    && input.security == DirectSecurity::Plaintext
                    && (is_partial
                        || compressed
                        || (input.refresh_mode == UploadRefreshMode::Full && !need_committed_etag));
                if expect_pipe {
                    kani::cover!(true, "path_pipe");
                    assert!(plan.path == PlannedUploadPath::Pipe);
                } else {
                    kani::cover!(true, "path_direct");
                    assert!(plan.path == PlannedUploadPath::Direct);
                }
            }
        }
    }

    /// Proves that a `FallbackPermit` is accepted iff the trigger is eligible and the
    /// outcome is not uncertain, and that the resulting fallback plan preserves source
    /// identity, absolute operation deadline, and refresh intent while minting no second permit.
    #[kani::proof]
    fn proof_fallback_permit_single_use_and_invariant_conservation() {
        let mut input = symbolic_input();
        let mode: u8 = kani::any();
        kani::assume(mode < 4);
        input.drive_mode = Some(mode);
        input.capabilities.supports_pipe = true;
        input.capabilities.supports_partial = true;
        input.capabilities.is_1bpp = true;
        input.supports_fast_refresh = true;
        input.security = DirectSecurity::Plaintext;
        input.drive_pipe_unsupported = false;
        let is_partial = input.want_partial || input.refresh_mode == UploadRefreshMode::Partial;
        if is_partial {
            kani::assume(input.partial_state.displayed_etag().is_some_and(|e| e != 0));
        }

        let Ok(initial_plan) = plan_upload_attempt(&input) else {
            panic!("eligible drive-pipe input must plan");
        };
        assert!(initial_plan.path == PlannedUploadPath::DrivePipe(mode));
        let Some(permit) = initial_plan.fallback_permit else {
            panic!("DrivePipe plan must mint a FallbackPermit");
        };

        let trigger = if kani::any() {
            FallbackTrigger::DrivePipeUnsupported
        } else {
            FallbackTrigger::Ineligible
        };
        let outcome_uncertain: bool = kani::any();
        let fallback_at_ms: u64 = kani::any();
        kani::assume(fallback_at_ms >= input.now_ms);

        match permit.consume(trigger, outcome_uncertain) {
            Err(FallbackRejected::OutcomeUncertain) => {
                kani::cover!(true, "fallback_rejected_uncertain");
                assert!(outcome_uncertain);
            }
            Err(FallbackRejected::IneligibleTrigger) => {
                kani::cover!(true, "fallback_rejected_ineligible");
                assert!(!outcome_uncertain && trigger != FallbackTrigger::DrivePipeUnsupported);
            }
            Ok(receipt) => {
                kani::cover!(true, "fallback_accepted");
                assert!(!outcome_uncertain && trigger == FallbackTrigger::DrivePipeUnsupported);
                let mut later_input = input;
                later_input.now_ms = fallback_at_ms;
                let Ok(fb_plan) = plan_fallback_upload(receipt, &later_input) else {
                    panic!("consumed fallback receipt must produce a DriveDirect plan");
                };
                assert!(fb_plan.path == PlannedUploadPath::DriveDirect(mode));
                assert!(fb_plan.source_id == initial_plan.source_id);
                assert!(
                    fb_plan.absolute_inactivity_deadline_ms
                        == initial_plan.absolute_inactivity_deadline_ms
                );
                assert!(fb_plan.refresh_timeout_ms == initial_plan.refresh_timeout_ms);
                assert!(fb_plan.refresh_intent == initial_plan.refresh_intent);
                assert!(fb_plan.fallback_permit.is_none());
            }
        }
    }

    /// Proves that `plan_config_read` routes normal, reconcile, and verification reads
    /// to their exact deadline kind, timeout, and abort-uncertainty invariants.
    #[kani::proof]
    fn proof_config_read_plan_preserves_purpose_deadline_and_uncertainty() {
        let now_ms: u64 = kani::any();
        let normal_timeout_ms: u64 = kani::any();
        let recovery_timeout_ms: u64 = kani::any();
        let kind_sel: u8 = kani::any();
        kani::assume(kind_sel < 3);

        let purpose = match kind_sel {
            0 => ConfigReadPurpose::Normal,
            1 => ConfigReadPurpose::Reconcile,
            _ => ConfigReadPurpose::VerifyOrRecover {
                label: String::new(),
            },
        };
        let plan = plan_config_read(purpose, now_ms, normal_timeout_ms, recovery_timeout_ms, 244);

        match kind_sel {
            0 => {
                kani::cover!(true, "config_read_normal");
                assert!(plan.timeout_ms == normal_timeout_ms);
                assert!(plan.deadline_ms == now_ms.saturating_add(normal_timeout_ms));
                assert!(plan.deadline_kind == DriverDeadlineKind::UploadInactivity);
                assert!(!plan.abort_uncertain);
            }
            1 => {
                kani::cover!(true, "config_read_reconcile");
                assert!(plan.timeout_ms == normal_timeout_ms);
                assert!(plan.deadline_ms == now_ms.saturating_add(normal_timeout_ms));
                assert!(plan.deadline_kind == DriverDeadlineKind::UploadInactivity);
                assert!(!plan.abort_uncertain);
            }
            _ => {
                kani::cover!(true, "config_read_verify");
                assert!(plan.timeout_ms == recovery_timeout_ms);
                assert!(plan.deadline_ms == now_ms.saturating_add(recovery_timeout_ms));
                assert!(plan.deadline_kind == DriverDeadlineKind::Recovery);
                assert!(plan.abort_uncertain);
            }
        }
    }

    /// Proves that `plan_reconnect_step` enforces device ownership, caller permissions,
    /// `verified == false` on newly staged routes, and exact `reboot_deadline_ms`.
    #[kani::proof]
    fn proof_reconnect_plan_enforces_owner_permission_and_deadline() {
        let dev = DeviceId(1);
        let has_new_route: bool = kani::any();
        let owned_by_other: bool = kani::any();
        let has_existing: bool = kani::any();
        let allow_lan: bool = kani::any();
        let verify_identity: bool = kani::any();
        let now_ms: u64 = kani::any();
        let reboot_timeout_ms: u64 = kani::any();

        let new_route = if has_new_route {
            Some(RouteKind::Lan {
                host: String::new(),
                port: 2446,
            })
        } else {
            None
        };
        let route_owner = if has_new_route && owned_by_other {
            Some(DeviceId(2))
        } else if has_new_route {
            Some(dev)
        } else {
            None
        };
        let existing_route = if has_new_route && has_existing && !owned_by_other {
            Some(RouteSnapshot {
                route_id: RouteId(9),
                kind: RouteKind::Lan {
                    host: String::new(),
                    port: 2446,
                },
                capabilities: RouteCapabilities::default(),
                verified: true,
            })
        } else {
            None
        };
        let perms = CallerPermissions {
            allow_ble: true,
            allow_lan,
            allow_mutate: true,
            require_auth: false,
        };

        let res = plan_reconnect_step(
            dev,
            new_route,
            route_owner,
            existing_route,
            perms,
            false,
            verify_identity,
            now_ms,
            reboot_timeout_ms,
        );

        if !has_new_route {
            kani::cover!(true, "reconnect_keep_current");
            let Ok(plan) = res else {
                panic!("keep-current reconnect must succeed");
            };
            assert!(plan.route_decision == ReconnectRouteDecision::KeepCurrent);
            assert!(plan.reboot_deadline_ms == now_ms.saturating_add(reboot_timeout_ms));
            assert!(plan.verify_identity == verify_identity);
            return;
        }
        if owned_by_other {
            kani::cover!(true, "reconnect_owner_conflict");
            assert!(res == Err(ReconnectPlanError::OwnedByAnotherDevice));
            return;
        }
        if !allow_lan {
            kani::cover!(true, "reconnect_permission_denied");
            assert!(res == Err(ReconnectPlanError::PermissionDenied));
            return;
        }
        let Ok(plan) = res else {
            panic!("permitted reconnect must succeed");
        };
        assert!(plan.reboot_deadline_ms == now_ms.saturating_add(reboot_timeout_ms));
        assert!(plan.verify_identity == verify_identity);
        if has_existing {
            kani::cover!(true, "reconnect_use_existing");
            assert!(plan.route_decision == ReconnectRouteDecision::UseExisting(RouteId(9)));
        } else {
            kani::cover!(true, "reconnect_stage_new_unverified");
            let ReconnectRouteDecision::StageNew(staged) = plan.route_decision else {
                panic!("new route must produce StageNew");
            };
            assert!(!staged.verified);
        }
    }
}
