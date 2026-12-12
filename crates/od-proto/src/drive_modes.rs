//! FW 3.x drive-mode capability mapping and per-device partial/ETag state.

/// Drive-mode capabilities declared for a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DriveModeCapabilities {
    pub supports_fast_mono: bool,
    pub supports_colour16: bool,
    pub supports_rectangle: bool,
    pub supports_hold_code: bool,
    pub is_1bpp: bool,
    pub width: u16,
    pub height: u16,
}

/// Selectable FW 3.x drive mode for an update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriveModeKind {
    Full,
    FastMono,
    Colour16,
    Rectangle,
    HoldCode,
}

impl DriveModeCapabilities {
    /// Returns `true` if `mode` is supported by these capabilities.
    pub const fn supports_mode(&self, mode: DriveModeKind) -> bool {
        match mode {
            DriveModeKind::Full => true,
            DriveModeKind::FastMono => self.supports_fast_mono,
            DriveModeKind::Colour16 => self.supports_colour16,
            DriveModeKind::Rectangle => self.supports_rectangle,
            DriveModeKind::HoldCode => self.supports_hold_code,
        }
    }
}

/// Rectangle for a partial update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PartialRect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

/// Reason a cached ETag was invalidated and a full refresh is required.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidationReason {
    StaleEtag,
    ExternalUpdate,
    Reboot,
    Reconnect,
    DeviceChanged,
}

/// Typed outcome for host/UI when planning an update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartialOutcome {
    PartialSupported { old_etag: u32, mode: DriveModeKind },
    FullRefreshRequired(InvalidationReason),
}

/// Errors from drive-mode or rectangle validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriveModeError {
    UnsupportedMode,
    EmptyRect,
    RectOutOfBounds,
    RectUnaligned,
}

const ALIGNMENT_8PX: u16 = 8;

impl PartialRect {
    /// Validates non-empty bounds within `(width, height)` and optional 8-pixel X/W alignment.
    pub const fn validate(
        &self,
        width: u16,
        height: u16,
        require_8px_align: bool,
    ) -> Result<(), DriveModeError> {
        if self.w == 0 || self.h == 0 {
            return Err(DriveModeError::EmptyRect);
        }
        if require_8px_align
            && (!self.x.is_multiple_of(ALIGNMENT_8PX) || !self.w.is_multiple_of(ALIGNMENT_8PX))
        {
            return Err(DriveModeError::RectUnaligned);
        }
        let Some(right) = self.x.checked_add(self.w) else {
            return Err(DriveModeError::RectOutOfBounds);
        };
        let Some(bottom) = self.y.checked_add(self.h) else {
            return Err(DriveModeError::RectOutOfBounds);
        };
        if right > width || bottom > height {
            return Err(DriveModeError::RectOutOfBounds);
        }
        Ok(())
    }
}

/// Per-device partial-update and ETag state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PartialState {
    displayed_etag: Option<u32>,
    last_invalidation: Option<InvalidationReason>,
}

impl PartialState {
    pub const fn new() -> Self {
        Self {
            displayed_etag: None,
            last_invalidation: None,
        }
    }

    pub const fn displayed_etag(&self) -> Option<u32> {
        self.displayed_etag
    }

    pub const fn last_invalidation(&self) -> Option<InvalidationReason> {
        self.last_invalidation
    }

    /// Records a completed full refresh; ignores zero ETags.
    pub fn record_full_refresh(&mut self, new_etag: Option<u32>) {
        self.displayed_etag = new_etag.filter(|&e| e != 0);
        self.last_invalidation = None;
    }

    /// Records a completed partial update; ignores zero ETags.
    pub fn record_partial_commit(&mut self, new_etag: u32) {
        self.displayed_etag = (new_etag != 0).then_some(new_etag);
        self.last_invalidation = None;
    }

    /// Invalidates the cached ETag so the next update requires a full refresh.
    pub fn invalidate(&mut self, reason: InvalidationReason) {
        self.displayed_etag = None;
        self.last_invalidation = Some(reason);
    }

    /// Plans a partial update if `mode` and `rect` are valid and an ETag is held.
    pub fn plan_partial(
        &self,
        caps: &DriveModeCapabilities,
        rect: PartialRect,
        require_8px_align: bool,
        mode: DriveModeKind,
    ) -> Result<PartialOutcome, DriveModeError> {
        if !caps.supports_mode(mode) {
            return Err(DriveModeError::UnsupportedMode);
        }
        rect.validate(caps.width, caps.height, require_8px_align)?;
        match self.displayed_etag {
            Some(old_etag) => Ok(PartialOutcome::PartialSupported { old_etag, mode }),
            None => Ok(PartialOutcome::FullRefreshRequired(
                self.last_invalidation
                    .unwrap_or(InvalidationReason::StaleEtag),
            )),
        }
    }
}
