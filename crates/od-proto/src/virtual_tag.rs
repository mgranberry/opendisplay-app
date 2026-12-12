//! Bounded virtual OpenDisplay tag profiles, safety budgets, and staged/committed state.

use crate::generated::wire_constants as wire;

const MAX_PROTOCOL_CONFIG_BYTES: usize =
    (wire::MAX_CONFIG_CHUNKS as usize) * (wire::CONFIG_CHUNK_SIZE as usize);
const MAX_BLE_ENVELOPE: usize = wire::OD_BLE_MAX_FRAME as usize;
const MAX_LAN_ENVELOPE: usize = wire::OD_LAN_MAX_FRAME as usize;
const BITS_PER_BYTE: usize = 8;

/// Receiver capability profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileKind {
    Mode0ReadOnly,
    CompressedPipe,
    PartialSupport,
}

/// Controller pixel layout used to compute exact frame size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControllerLayout {
    pub width: u16,
    pub height: u16,
    pub bits_per_pixel: u8,
    pub planes: u8,
}

impl ControllerLayout {
    /// Computes exact packed frame bytes using checked arithmetic.
    pub fn exact_frame_bytes(&self) -> Result<usize, VirtualTagError> {
        if self.width == 0
            || self.height == 0
            || !matches!(self.bits_per_pixel, 1 | 2 | 4 | 8)
            || !matches!(self.planes, 1 | 2)
        {
            return Err(VirtualTagError::InvalidGeometry);
        }
        let pixels = usize::from(self.width)
            .checked_mul(usize::from(self.height))
            .ok_or(VirtualTagError::InvalidGeometry)?;
        let bits_per_plane = pixels
            .checked_mul(usize::from(self.bits_per_pixel))
            .ok_or(VirtualTagError::InvalidGeometry)?;
        let bytes_per_plane = bits_per_plane.div_ceil(BITS_PER_BYTE);
        bytes_per_plane
            .checked_mul(usize::from(self.planes))
            .ok_or(VirtualTagError::InvalidGeometry)
    }
}

/// Concrete resource and timing bounds for a virtual tag instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SafetyBudget {
    pub max_command_bytes: usize,
    pub max_config_bytes: usize,
    pub max_width: u16,
    pub max_height: u16,
    pub max_packed_bytes: usize,
    pub max_inflated_bytes: usize,
    pub max_encoded_input: usize,
    pub max_queued_events: usize,
    pub max_peers: usize,
    pub max_work_per_poll: usize,
    pub max_gatt_envelope: usize,
    pub max_lan_envelope: usize,
    pub timeout_ms: u32,
    pub max_retries: u8,
}

/// Validated virtual tag profile manifest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirtualTagProfile {
    pub kind: ProfileKind,
    pub layout: ControllerLayout,
    pub budget: SafetyBudget,
    pub supports_pipe: bool,
    pub supports_partial: bool,
}

/// Errors from profile validation or staged/committed state transitions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VirtualTagError {
    InvalidGeometry,
    ExceedsBudget,
    InvalidProfile,
    UploadInProgress,
    NoActiveUpload,
    Timeout,
}

impl VirtualTagProfile {
    /// Preset read-only mode 0 profile.
    pub const fn mode0_readonly(layout: ControllerLayout, budget: SafetyBudget) -> Self {
        Self {
            kind: ProfileKind::Mode0ReadOnly,
            layout,
            budget,
            supports_pipe: false,
            supports_partial: false,
        }
    }

    /// Preset compressed Pipe profile.
    pub const fn compressed_pipe(layout: ControllerLayout, budget: SafetyBudget) -> Self {
        Self {
            kind: ProfileKind::CompressedPipe,
            layout,
            budget,
            supports_pipe: true,
            supports_partial: false,
        }
    }

    /// Preset partial-support profile.
    pub const fn partial_support(layout: ControllerLayout, budget: SafetyBudget) -> Self {
        Self {
            kind: ProfileKind::PartialSupport,
            layout,
            budget,
            supports_pipe: true,
            supports_partial: true,
        }
    }

    /// Validates geometry, envelope caps, and resource budgets before reserving buffers.
    pub fn validate(&self) -> Result<usize, VirtualTagError> {
        if self.kind == ProfileKind::Mode0ReadOnly && (self.supports_pipe || self.supports_partial)
        {
            return Err(VirtualTagError::InvalidProfile);
        }
        if self.layout.width > self.budget.max_width || self.layout.height > self.budget.max_height
        {
            return Err(VirtualTagError::ExceedsBudget);
        }
        if self.budget.max_config_bytes == 0
            || self.budget.max_config_bytes > MAX_PROTOCOL_CONFIG_BYTES
            || self.budget.max_gatt_envelope == 0
            || self.budget.max_gatt_envelope > MAX_BLE_ENVELOPE
            || self.budget.max_lan_envelope == 0
            || self.budget.max_lan_envelope > MAX_LAN_ENVELOPE
            || self.budget.max_command_bytes == 0
            || self.budget.max_queued_events == 0
            || self.budget.max_peers == 0
            || self.budget.max_work_per_poll == 0
        {
            return Err(VirtualTagError::ExceedsBudget);
        }
        let exact_frame = self.layout.exact_frame_bytes()?;
        if exact_frame > self.budget.max_packed_bytes
            || exact_frame > self.budget.max_inflated_bytes
        {
            return Err(VirtualTagError::ExceedsBudget);
        }
        Ok(exact_frame)
    }
}

/// Staged/committed frame and config state preserving the last valid snapshot on abort/timeout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StagedCommittedFrame {
    committed_etag: Option<u32>,
    committed_config_len: usize,
    staged_active: bool,
    staged_bytes: usize,
    elapsed_ms: u32,
    retries: u8,
    partial_valid: bool,
}

impl StagedCommittedFrame {
    pub const fn new() -> Self {
        Self {
            committed_etag: None,
            committed_config_len: 0,
            staged_active: false,
            staged_bytes: 0,
            elapsed_ms: 0,
            retries: 0,
            partial_valid: false,
        }
    }

    pub const fn committed_etag(&self) -> Option<u32> {
        self.committed_etag
    }

    pub const fn committed_config_len(&self) -> usize {
        self.committed_config_len
    }

    pub const fn staged_active(&self) -> bool {
        self.staged_active
    }

    pub const fn partial_valid(&self) -> bool {
        self.partial_valid
    }

    pub fn set_committed_config_len(
        &mut self,
        len: usize,
        budget: &SafetyBudget,
    ) -> Result<(), VirtualTagError> {
        if len > budget.max_config_bytes {
            return Err(VirtualTagError::ExceedsBudget);
        }
        self.committed_config_len = len;
        Ok(())
    }

    /// Starts one active staged upload within `budget.max_encoded_input`.
    pub fn begin_upload(
        &mut self,
        encoded_bytes: usize,
        budget: &SafetyBudget,
    ) -> Result<(), VirtualTagError> {
        if self.staged_active {
            return Err(VirtualTagError::UploadInProgress);
        }
        if encoded_bytes > budget.max_encoded_input {
            return Err(VirtualTagError::ExceedsBudget);
        }
        self.staged_active = true;
        self.staged_bytes = encoded_bytes;
        self.elapsed_ms = 0;
        self.retries = 0;
        Ok(())
    }

    /// Advances virtual time; aborts staged upload on timeout while preserving committed state.
    pub fn advance_time(
        &mut self,
        delta_ms: u32,
        budget: &SafetyBudget,
    ) -> Result<(), VirtualTagError> {
        if !self.staged_active {
            return Ok(());
        }
        self.elapsed_ms = self.elapsed_ms.saturating_add(delta_ms);
        if self.elapsed_ms > budget.timeout_ms {
            self.abort();
            return Err(VirtualTagError::Timeout);
        }
        Ok(())
    }

    /// Atomically commits the staged upload and updates `committed_etag`.
    pub fn commit(&mut self, new_etag: Option<u32>) -> Result<(), VirtualTagError> {
        if !self.staged_active {
            return Err(VirtualTagError::NoActiveUpload);
        }
        self.committed_etag = new_etag.filter(|&e| e != 0);
        self.partial_valid = self.committed_etag.is_some();
        self.staged_active = false;
        self.staged_bytes = 0;
        self.elapsed_ms = 0;
        self.retries = 0;
        Ok(())
    }

    /// Aborts the staged upload without touching the last committed snapshot or config.
    pub fn abort(&mut self) {
        self.staged_active = false;
        self.staged_bytes = 0;
        self.elapsed_ms = 0;
        self.retries = 0;
    }

    /// Resets staged state and invalidates partial-update continuity.
    pub fn reset(&mut self) {
        self.abort();
        self.partial_valid = false;
    }
}
