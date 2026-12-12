//! Rectangle validation and per-device partial-update state.

use crate::compress::RawDeflateDecoder;
use crate::config::FlexEnvelope;
use crate::direct::PARTIAL_PIXEL_ALIGNMENT;

use super::{
    ConfiguredDriveMode, DriveModeCapabilities, DriveModeKind, RectangleModeSupport,
    RectanglePlanError,
};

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
    RectangleSupported { old_etag: u32, mode_index: u8 },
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
            && (!self.x.is_multiple_of(PARTIAL_PIXEL_ALIGNMENT)
                || !self.w.is_multiple_of(PARTIAL_PIXEL_ALIGNMENT))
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

    /// Validates with the selected drive mode's declared X/width alignment.
    pub const fn validate_alignment(
        &self,
        width: u16,
        height: u16,
        alignment: u16,
    ) -> Result<(), DriveModeError> {
        if self.w == 0 || self.h == 0 {
            return Err(DriveModeError::EmptyRect);
        }
        if alignment == 0 || !self.x.is_multiple_of(alignment) || !self.w.is_multiple_of(alignment)
        {
            return Err(DriveModeError::RectUnaligned);
        }
        self.validate(width, height, false)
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

    /// Plans a `0x0076` mono partial update when its capability and geometry
    /// rules pass. Use `plan_rectangle` for a selected `0x0085` mode.
    pub fn plan_partial(
        &self,
        caps: &DriveModeCapabilities,
        rect: PartialRect,
        mode: DriveModeKind,
    ) -> Result<PartialOutcome, DriveModeError> {
        match mode {
            DriveModeKind::Rectangle => {
                return Err(DriveModeError::UnsupportedMode);
            }
            DriveModeKind::FastMono => {
                if !caps.supports_mode(mode) || !caps.supports_partial_update || !caps.is_1bpp {
                    return Err(DriveModeError::UnsupportedMode);
                }
                rect.validate(caps.width, caps.height, true)?;
                if caps.partial_requires_full_frame
                    && (rect.x != 0 || rect.y != 0 || rect.w != caps.width || rect.h != caps.height)
                {
                    return Err(DriveModeError::UnsupportedMode);
                }
            }
            DriveModeKind::Colour16 | DriveModeKind::HoldCode | DriveModeKind::Full => {
                return Err(DriveModeError::UnsupportedMode);
            }
        }
        match self.displayed_etag {
            Some(old_etag) => Ok(PartialOutcome::PartialSupported { old_etag, mode }),
            None => Ok(PartialOutcome::FullRefreshRequired(
                self.last_invalidation
                    .unwrap_or(InvalidationReason::StaleEtag),
            )),
        }
    }

    /// Plans a `0x0085 RECT` write for the exact mode selected by wire index.
    pub fn plan_rectangle(
        &self,
        envelope: &FlexEnvelope<'_>,
        instance_number: u8,
        mode_index: u8,
        rect: PartialRect,
    ) -> Result<PartialOutcome, DriveModeError> {
        let mode = ConfiguredDriveMode::from_flex(envelope, instance_number, mode_index)
            .map_err(|_| DriveModeError::UnsupportedMode)?
            .ok_or(DriveModeError::UnsupportedMode)?;
        self.plan_rectangle_for_mode(&mode, rect)
    }

    /// Plans a rectangle and, when scratch is supplied, inspects compressed
    /// drive sequences using the caller's raw-DEFLATE decoder.
    pub fn plan_rectangle_with_decoder<D: RawDeflateDecoder>(
        &self,
        envelope: &FlexEnvelope<'_>,
        instance_number: u8,
        mode_index: u8,
        rect: PartialRect,
        decoder: &mut D,
        sequence_scratch: Option<&mut [u8]>,
    ) -> Result<PartialOutcome, RectanglePlanError<D::Error>> {
        let mode = ConfiguredDriveMode::from_flex_with_decoder(
            envelope,
            instance_number,
            mode_index,
            decoder,
            sequence_scratch,
        )
        .map_err(RectanglePlanError::Resolve)?
        .ok_or(RectanglePlanError::Plan(DriveModeError::UnsupportedMode))?;
        if mode.rectangle_support == RectangleModeSupport::CompressedSequenceUninspected {
            return Err(RectanglePlanError::CompressedSequenceUninspected);
        }
        self.plan_rectangle_for_mode(&mode, rect)
            .map_err(RectanglePlanError::Plan)
    }

    fn plan_rectangle_for_mode(
        &self,
        mode: &ConfiguredDriveMode,
        rect: PartialRect,
    ) -> Result<PartialOutcome, DriveModeError> {
        if !mode.supports_rectangle() {
            return Err(DriveModeError::UnsupportedMode);
        }
        rect.validate_alignment(mode.width, mode.height, u16::from(mode.rectangle_alignment))?;
        if mode.rectangle_support == RectangleModeSupport::FullFrameOnly
            && (rect.x != 0 || rect.y != 0 || rect.w != mode.width || rect.h != mode.height)
        {
            return Err(DriveModeError::UnsupportedMode);
        }
        match self.displayed_etag {
            Some(old_etag) => Ok(PartialOutcome::RectangleSupported {
                old_etag,
                mode_index: mode.mode_index,
            }),
            None => Ok(PartialOutcome::FullRefreshRequired(
                self.last_invalidation
                    .unwrap_or(InvalidationReason::StaleEtag),
            )),
        }
    }
}
