//! Public application-level display update facade over [`crate::coordinator::Coordinator`].
//!
//! Applications express refresh intent ([`UpdateKind`]) and pixel sources
//! ([`IndexedFrame`], [`Diff`], [`Region`], [`Regions`]) without importing
//! protocol opcodes, routes, or ETag internals.
//!
//! ```no_run
//! use od_host::update::{
//!     Diff, Display, IndexedFrame, PartialRect, Region, Regions,
//!     UpdateKind::{Fast, Full, Partial},
//! };
//!
//! async fn example(
//!     display: &Display,
//!     scene: &IndexedFrame,
//!     before: &IndexedFrame,
//!     after: &IndexedFrame,
//!     rect: PartialRect,
//!     clock: PartialRect,
//!     battery: PartialRect,
//! ) -> Result<(), od_host::update::UpdateError> {
//!     display.update(Full, scene).await?;
//!     display.update(Fast, scene).await?;
//!     display.update(Partial, Diff::between(before, after)?).await?;
//!     display.update(Partial, Region::new(rect, scene)?).await?;
//!     display.update(Partial, Regions::new(&[clock, battery], scene)?).await?;
//!     Ok(())
//! }
//! ```

pub mod baseline;
pub mod cost_plan;
pub mod driver;

pub use baseline::{
    ConfirmedBaseline, DisplayBaselineIdentity, EtagSource, OsRandomEtagSource, SequenceEtagSource,
};
pub use cost_plan::{
    dry_run_compress_len, execute_cost_plan, plan_partial_update_cost, CandidateSummary, CostPlan,
    CostPlanExecution, CostPlanExecutionError, CostPlanPolicy, FullFrameFallbackPolicy,
    MultiRefreshPolicy, PacketCostModel, PlannedStep, StepRepresentation, StrategyKind,
    TransferPacketCost, TransportFraming,
};
pub use driver::{AsyncClock, AsyncTransport, Display, DisplayDriver};

use od_imaging::{
    diff_scanline_sources, pack_two_plane_partial as pack_two_plane_partial_into, unpack_pass_code,
    ColorScheme, DisplayRect, FrameLayout, PartialPackError, ScanlinePacker, ScanlinePlan,
    ScanlineRequest, ScanlineShape, ScanlineSource, UpdatePlanError,
};
pub use od_proto::direct::DirectSecurity;
pub use od_proto::drive_modes::PartialRect;
pub use od_proto::upload_policy::{CompressionPolicy, UpdateKind};

use crate::coordinator::types::{DeviceSnapshot, JobId, ProgressUnits};

/// Stable identifier for one application update run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UpdateRunId(pub u64);

/// Handle for an in-flight or immediately resolved update job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpdateJob {
    pub run_id: UpdateRunId,
    pub(crate) session_id: u64,
    pub(crate) job_id: Option<JobId>,
    pub(crate) unchanged_outcome: Option<UpdateOutcome>,
}

/// Units reported by [`UpdateEventKind::Progress`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateProgressUnits {
    Bytes,
    Chunks,
}

impl From<ProgressUnits> for UpdateProgressUnits {
    fn from(value: ProgressUnits) -> Self {
        match value {
            ProgressUnits::Bytes => Self::Bytes,
            ProgressUnits::Chunks => Self::Chunks,
        }
    }
}

/// Confirmed result of a completed [`Display::update`] call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpdateOutcome {
    pub run_id: UpdateRunId,
    pub confirmed_kind: UpdateKind,
    pub affected_bounds: Option<PartialRect>,
    pub committed_etag: Option<u32>,
    pub unchanged: bool,
    pub retransmissions: u32,
}

/// Lifecycle and progress event recorded for an update run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateEventKind {
    Submitted,
    Progress {
        units: UpdateProgressUnits,
        sent: u64,
        completed: u64,
        total: Option<u64>,
    },
    Completed(UpdateOutcome),
    Cancelled,
    Failed(UpdateError),
}

/// Timestamped, fixture-tagged update event shared across host clients.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateEvent {
    pub run_id: UpdateRunId,
    pub offset_us: u64,
    pub fixture_id: Option<String>,
    pub kind: UpdateEventKind,
}

/// Application-facing error from [`Display::update`] (no protocol enums exposed).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateError {
    InvalidSource(String),
    InvalidRect(String),
    Unsupported(String),
    MissingBaseline,
    StaleBaseline,
    AuthRequired(String),
    Cancelled,
    Timeout,
    UncertainOutcome(String),
    Transport(String),
}

impl core::fmt::Display for UpdateError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for UpdateError {}

/// Optional per-request overrides for [`Display::update_with_options`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateOptions {
    pub fixture_id: Option<String>,
    pub compression: CompressionPolicy,
    pub require_auth: bool,
    pub establish_baseline: bool,
    pub security: DirectSecurity,
    pub drive_mode: Option<u8>,
}

impl Default for UpdateOptions {
    fn default() -> Self {
        Self {
            fixture_id: None,
            compression: CompressionPolicy::Auto,
            require_auth: false,
            establish_baseline: false,
            security: DirectSecurity::Plaintext,
            drive_mode: None,
        }
    }
}

/// Multi-pass `0xB0` calibration packing parameters for [`MultipassFrame`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MultipassEncoding {
    pub passes: u8,
    pub code_bits: u8,
    pub white_code: u8,
    pub entry_codes: Vec<u16>,
}

impl MultipassEncoding {
    /// Single source of truth for resolving a validated multi-pass
    /// `(frame_scheme, MultipassEncoding)` from a probed [`DeviceSnapshot`]
    /// and `mode_index` (`passes > 1` with matching `0xB0` calibration).
    pub fn from_snapshot(snap: &DeviceSnapshot, mode_idx: u8) -> Option<(ColorScheme, Self)> {
        let mode = snap
            .drive_modes
            .iter()
            .find(|m| m.mode_index == mode_idx && m.passes > 1)?;
        let is_bwry16 =
            mode.color_scheme == od_proto::generated::wire_constants::ColorScheme::Bwry16 as u8;
        let frame_scheme = if is_bwry16 {
            ColorScheme::Bwry2Bpp
        } else {
            ColorScheme::from_display_config(mode.color_scheme)?
        };
        let cal = snap
            .calibrations
            .iter()
            .find(|c| c.mode_index == mode_idx)?;
        let code_bits = od_imaging::multipass_code_bits(
            mode.color_scheme,
            frame_scheme,
            mode.passes,
            cal.cal_flags,
        )
        .ok()?;
        if cal.entries.len() < 2 || cal.entries.len() > 256 {
            return None;
        }
        let mut entry_codes = Vec::with_capacity(cal.entries.len());
        for entry in &cal.entries {
            for pass in 0..mode.passes {
                unpack_pass_code(entry.code, code_bits, mode.passes, pass)?;
            }
            entry_codes.push(entry.code);
        }
        Some((
            frame_scheme,
            Self {
                passes: mode.passes,
                code_bits,
                white_code: 1,
                entry_codes,
            },
        ))
    }
}

/// Multi-pass full-frame image source whose logical pixel indices (`0..entry_codes.len()`)
/// unpack into `passes` concatenated raw-panel-code framebuffers via `od_imaging`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MultipassFrame {
    pub frame: IndexedFrame,
    pub encoding: MultipassEncoding,
}

pub(crate) fn pack_multipass_full(
    frame: &IndexedFrame,
    encoding: &MultipassEncoding,
) -> Result<Vec<u8>, UpdateError> {
    frame.validate()?;
    if encoding.passes <= 1 {
        return Err(UpdateError::InvalidSource(format!(
            "multipass encoding requires passes > 1, got {}",
            encoding.passes
        )));
    }
    if encoding.entry_codes.is_empty() {
        return Err(UpdateError::InvalidSource(
            "multipass encoding has no calibration entries".into(),
        ));
    }
    let mut pass_pixels = vec![0u8; frame.pixels.len()];
    let mut all_bytes = Vec::new();
    for pass in 0..encoding.passes {
        for (dst, &idx) in pass_pixels.iter_mut().zip(frame.pixels.iter()) {
            let codes = *encoding.entry_codes.get(usize::from(idx)).ok_or_else(|| {
                UpdateError::InvalidSource(format!(
                    "multipass pixel index {idx} out of bounds for {} entries",
                    encoding.entry_codes.len()
                ))
            })?;
            *dst = unpack_pass_code(codes, encoding.code_bits, encoding.passes, pass).ok_or_else(
                || {
                    UpdateError::InvalidSource(format!(
                        "invalid multipass code 0x{codes:04x} (bits={}, pass={pass})",
                        encoding.code_bits
                    ))
                },
            )?;
        }
        let mut source = CroppedRaster {
            full_width: usize::from(frame.width),
            x0: 0,
            y0: 0,
            pixels: &pass_pixels,
        };
        let mut packer = ScanlinePacker::new_raw(
            frame.width,
            frame.height,
            frame.scheme,
            frame.layout,
            encoding.white_code,
        )
        .map_err(|e| {
            UpdateError::InvalidSource(format!("multipass scanline packer init: {e:?}"))
        })?;
        let mut scratch = [0u8; 8];
        let mut output = [0u8; 1];
        while !packer.is_complete() {
            let count = packer
                .write_next(
                    &mut source,
                    ScanlineShape {
                        byte_columns: 1,
                        rows: 1,
                    },
                    &mut scratch,
                    &mut output,
                )
                .map_err(|e| {
                    UpdateError::InvalidSource(format!("multipass scanline pack: {:?}", e.error))
                })?;
            if count == 0 {
                return Err(UpdateError::InvalidSource(
                    "multipass scanline packer did not advance".into(),
                ));
            }
            all_bytes.extend_from_slice(&output[..count]);
        }
    }
    Ok(all_bytes)
}

impl MultipassFrame {
    pub fn pack_full(&self) -> Result<Vec<u8>, UpdateError> {
        pack_multipass_full(&self.frame, &self.encoding)
    }
}

/// Indexed raster image passed to [`Display::update`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexedFrame {
    pub width: u16,
    pub height: u16,
    pub scheme: ColorScheme,
    pub layout: FrameLayout,
    pub pixels: Vec<u8>,
}

struct CroppedRaster<'a> {
    full_width: usize,
    x0: usize,
    y0: usize,
    pixels: &'a [u8],
}

impl ScanlineSource for CroppedRaster<'_> {
    type Error = core::convert::Infallible;

    fn render_block(
        &mut self,
        plan: &ScanlinePlan,
        request: ScanlineRequest,
        pixels: &mut [u8],
    ) -> Result<(), Self::Error> {
        for (slot, out) in pixels.iter_mut().take(request.pixel_count()).enumerate() {
            *out = if let Some((sx, sy)) = request.source_pixel(plan, slot) {
                let row = self.y0 + sy;
                let col = self.x0 + sx;
                self.pixels[row * self.full_width + col]
            } else {
                0
            };
        }
        Ok(())
    }
}

impl IndexedFrame {
    pub fn validate(&self) -> Result<(), UpdateError> {
        if self.width == 0 || self.height == 0 {
            return Err(UpdateError::InvalidSource(
                "frame width and height must be nonzero".into(),
            ));
        }
        let expected = usize::from(self.width) * usize::from(self.height);
        if self.pixels.len() != expected {
            return Err(UpdateError::InvalidSource(format!(
                "expected {expected} indexed pixels, got {}",
                self.pixels.len()
            )));
        }
        Ok(())
    }

    /// Packs the full frame using `od_imaging::ScanlinePacker`.
    pub fn pack_full(&self) -> Result<Vec<u8>, UpdateError> {
        self.validate()?;
        self.pack_region_bytes(0, 0, self.width, self.height)
    }

    /// Packs a byte-aligned sub-rectangle for 1bpp partial updates.
    pub fn pack_partial_1bpp(&self, rect: PartialRect) -> Result<Vec<u8>, UpdateError> {
        self.validate()?;
        DisplayRect::checked_aligned(rect.x, rect.y, rect.w, rect.h, 8, self.width, self.height)
            .map_err(map_plan_error)?;
        self.pack_region_bytes(rect.x, rect.y, rect.w, rect.h)
    }

    fn pack_region_bytes(&self, x: u16, y: u16, w: u16, h: u16) -> Result<Vec<u8>, UpdateError> {
        let mut source = CroppedRaster {
            full_width: usize::from(self.width),
            x0: usize::from(x),
            y0: usize::from(y),
            pixels: &self.pixels,
        };
        let mut packer = ScanlinePacker::new(w, h, self.scheme, self.layout)
            .map_err(|e| UpdateError::InvalidSource(format!("scanline packer init: {e:?}")))?;
        let mut scratch = [0u8; 8];
        let mut output = [0u8; 1];
        let mut bytes = Vec::new();
        while !packer.is_complete() {
            let count = packer
                .write_next(
                    &mut source,
                    ScanlineShape {
                        byte_columns: 1,
                        rows: 1,
                    },
                    &mut scratch,
                    &mut output,
                )
                .map_err(|e| UpdateError::InvalidSource(format!("scanline pack: {:?}", e.error)))?;
            if count == 0 {
                return Err(UpdateError::InvalidSource(
                    "scanline packer did not advance".into(),
                ));
            }
            bytes.extend_from_slice(&output[..count]);
        }
        Ok(bytes)
    }
}

pub(crate) fn validate_matching_frame(
    a: &IndexedFrame,
    b: &IndexedFrame,
) -> Result<(), UpdateError> {
    a.validate()?;
    b.validate()?;
    if a.width != b.width || a.height != b.height {
        return Err(UpdateError::InvalidSource(
            "frames must have identical dimensions".into(),
        ));
    }
    if a.scheme != b.scheme || a.layout != b.layout {
        return Err(UpdateError::InvalidSource(
            "frames must have identical scheme and layout".into(),
        ));
    }
    Ok(())
}

pub(crate) fn patch_frame_rect(
    dst: &mut IndexedFrame,
    src: &IndexedFrame,
    rect: PartialRect,
) -> Result<(), UpdateError> {
    validate_matching_frame(dst, src)?;
    let end_x = u32::from(rect.x) + u32::from(rect.w);
    let end_y = u32::from(rect.y) + u32::from(rect.h);
    if end_x > u32::from(dst.width) || end_y > u32::from(dst.height) {
        return Err(UpdateError::InvalidRect(
            "patch rectangle exceeds panel bounds".into(),
        ));
    }
    let dst_w = usize::from(dst.width);
    let src_w = usize::from(src.width);
    let x0 = usize::from(rect.x);
    let w = usize::from(rect.w);
    for dy in 0..usize::from(rect.h) {
        let y = usize::from(rect.y) + dy;
        let d_start = y * dst_w + x0;
        let s_start = y * src_w + x0;
        let (Some(d_slice), Some(s_slice)) = (
            dst.pixels.get_mut(d_start..d_start + w),
            src.pixels.get(s_start..s_start + w),
        ) else {
            return Err(UpdateError::InvalidRect(
                "patch rectangle exceeds frame pixel buffer".into(),
            ));
        };
        d_slice.copy_from_slice(s_slice);
    }
    Ok(())
}

fn map_plan_error(err: UpdatePlanError) -> UpdateError {
    match err {
        UpdatePlanError::EmptyRect => {
            UpdateError::InvalidRect("partial rectangle width and height must be nonzero".into())
        }
        UpdatePlanError::UnalignedRect => {
            UpdateError::InvalidRect("partial rectangle x and width must be aligned".into())
        }
        UpdatePlanError::OutOfBounds => {
            UpdateError::InvalidRect("partial rectangle exceeds panel bounds".into())
        }
        UpdatePlanError::InvalidAlignment => {
            UpdateError::InvalidRect("partial rectangle alignment must be nonzero".into())
        }
        UpdatePlanError::ScratchFull => {
            UpdateError::InvalidRect("partial rectangle scratch full".into())
        }
        UpdatePlanError::MismatchedDimensions => {
            UpdateError::InvalidSource("frames must have identical dimensions".into())
        }
    }
}

pub(crate) fn map_drive_mode_error(err: od_proto::drive_modes::DriveModeError) -> UpdateError {
    match err {
        od_proto::drive_modes::DriveModeError::UnsupportedMode => {
            UpdateError::Unsupported("drive mode does not support requested partial update".into())
        }
        od_proto::drive_modes::DriveModeError::EmptyRect => {
            UpdateError::InvalidRect("partial rectangle width and height must be nonzero".into())
        }
        od_proto::drive_modes::DriveModeError::RectOutOfBounds => {
            UpdateError::InvalidRect("partial rectangle exceeds panel bounds".into())
        }
        od_proto::drive_modes::DriveModeError::RectUnaligned => UpdateError::InvalidRect(
            "partial rectangle x and width do not match drive mode alignment".into(),
        ),
        od_proto::drive_modes::DriveModeError::ColorSchemeMismatch => UpdateError::InvalidSource(
            "frame color scheme does not match selected drive mode".into(),
        ),
    }
}

/// Validates that `frame.scheme` matches the selected [`DriveModeSummary`]'s wire color scheme.
///
/// Multi-pass `Bwry16` (`10`) modes accept `ColorScheme::Bwry2Bpp` frames; all other modes
/// require an exact match against `ColorScheme::from_display_config(mode.color_scheme)`.
pub(crate) fn validate_frame_scheme_for_mode(
    frame: &IndexedFrame,
    mode: &crate::coordinator::types::DriveModeSummary,
    is_multipass: bool,
) -> Result<(), UpdateError> {
    let expected = if is_multipass
        && mode.color_scheme == od_proto::generated::wire_constants::ColorScheme::Bwry16 as u8
    {
        ColorScheme::Bwry2Bpp
    } else {
        ColorScheme::from_display_config(mode.color_scheme).ok_or_else(|| {
            UpdateError::Unsupported(format!(
                "drive mode {} declares unsupported color scheme {}",
                mode.mode_index, mode.color_scheme
            ))
        })?
    };
    if frame.scheme != expected {
        return Err(UpdateError::InvalidSource(format!(
            "frame color scheme {:?} does not match drive mode {} color scheme {:?}",
            frame.scheme, mode.mode_index, expected
        )));
    }
    Ok(())
}

pub(crate) fn pack_two_plane_partial(
    old: &IndexedFrame,
    new: &IndexedFrame,
    rect: PartialRect,
) -> Result<Vec<u8>, UpdateError> {
    pack_two_plane_partial_aligned(old, new, rect, 8)
}

pub(crate) fn pack_two_plane_partial_aligned(
    old: &IndexedFrame,
    new: &IndexedFrame,
    rect: PartialRect,
    alignment: u16,
) -> Result<Vec<u8>, UpdateError> {
    validate_matching_frame(old, new)?;
    let drect = DisplayRect::checked_aligned(
        rect.x, rect.y, rect.w, rect.h, alignment, old.width, old.height,
    )
    .map_err(map_plan_error)?;
    let plane_len = ScanlinePacker::new(drect.w, drect.h, old.scheme, old.layout)
        .map_err(|e| UpdateError::InvalidSource(format!("scanline packer init: {e:?}")))?
        .total_bytes();
    let total_len = plane_len
        .checked_mul(2)
        .ok_or_else(|| UpdateError::InvalidSource("partial plane size overflow".into()))?;
    let mut old_src = CroppedRaster {
        full_width: usize::from(old.width),
        x0: usize::from(drect.x),
        y0: usize::from(drect.y),
        pixels: &old.pixels,
    };
    let mut new_src = CroppedRaster {
        full_width: usize::from(new.width),
        x0: usize::from(drect.x),
        y0: usize::from(drect.y),
        pixels: &new.pixels,
    };
    let mut scratch = [0u8; 8];
    let mut out = vec![0u8; total_len];
    pack_two_plane_partial_into(
        drect,
        old.width,
        old.height,
        old.scheme,
        old.layout,
        &mut old_src,
        &mut new_src,
        &mut scratch,
        &mut out,
    )
    .map_err(|err| match err {
        PartialPackError::Plan(e) => map_plan_error(e),
        PartialPackError::Layout(e) => {
            UpdateError::InvalidSource(format!("scanline packer init: {e:?}"))
        }
        PartialPackError::BufferTooSmall { .. } => {
            UpdateError::InvalidSource("partial output buffer too small".into())
        }
        PartialPackError::Old(e) | PartialPackError::New(e) => {
            UpdateError::InvalidSource(format!("scanline pack: {e:?}"))
        }
    })?;
    Ok(out)
}

/// Unified mode-aware packing helper for all configured-drive partial updates
/// (single-pass hold-code, single-plane RECT, and two-plane differential).
///
/// Consumes a [`od_proto::drive_modes::ValidatedConfiguredPartial`] witness so scheme,
/// alignment, bounds, and exact wire byte length are guaranteed consistent.
pub(crate) fn pack_configured_drive_partial(
    old: &IndexedFrame,
    new: &IndexedFrame,
    validated: od_proto::drive_modes::ValidatedConfiguredPartial,
) -> Result<Vec<u8>, UpdateError> {
    validate_matching_frame(old, new)?;
    let rect = validated.rect();
    let alignment = validated.alignment();
    let out = if let Some(spec) = validated.hold_spec() {
        pack_hold_code_partial(old, new, rect, alignment, spec)?
    } else if !validated.requires_old_and_new_planes() && validated.supports_rectangle() {
        pack_single_plane_rect(new, rect, alignment)?
    } else {
        pack_two_plane_partial_aligned(old, new, rect, alignment)?
    };
    let expected = validated.expected_wire_bytes() as usize;
    if out.len() != expected {
        return Err(UpdateError::InvalidSource(format!(
            "packed configured partial size {} does not match validated mode size {}",
            out.len(),
            expected
        )));
    }
    Ok(out)
}

fn pack_hold_code_partial(
    old: &IndexedFrame,
    new: &IndexedFrame,
    rect: PartialRect,
    alignment: u16,
    spec: od_proto::drive_modes::HoldCodeSpec,
) -> Result<Vec<u8>, UpdateError> {
    validate_matching_frame(old, new)?;
    if old.layout != FrameLayout::default() {
        return Err(UpdateError::Unsupported(
            "hold-code partial update requires linear frame layout".into(),
        ));
    }
    let drect = DisplayRect::checked_aligned(
        rect.x, rect.y, rect.w, rect.h, alignment, old.width, old.height,
    )
    .map_err(map_plan_error)?;
    let total_len = ScanlinePacker::new(drect.w, drect.h, old.scheme, old.layout)
        .map_err(|e| UpdateError::InvalidSource(format!("scanline packer init: {e:?}")))?
        .total_bytes();
    let mut old_src = CroppedRaster {
        full_width: usize::from(old.width),
        x0: usize::from(drect.x),
        y0: usize::from(drect.y),
        pixels: &old.pixels,
    };
    let mut new_src = CroppedRaster {
        full_width: usize::from(new.width),
        x0: usize::from(drect.x),
        y0: usize::from(drect.y),
        pixels: &new.pixels,
    };
    let mut prior_row = vec![0u8; usize::from(drect.w)];
    let mut current_row = vec![0u8; usize::from(drect.w)];
    let mut out = vec![0u8; total_len];
    od_imaging::pack_hold_code_rect(
        &mut old_src,
        &mut new_src,
        old.width,
        old.height,
        drect,
        alignment,
        old.scheme,
        spec,
        &mut prior_row,
        &mut current_row,
        &mut out,
    )
    .map_err(|err| UpdateError::InvalidSource(format!("hold-code pack: {err:?}")))?;
    Ok(out)
}

fn pack_single_plane_rect(
    frame: &IndexedFrame,
    rect: PartialRect,
    alignment: u16,
) -> Result<Vec<u8>, UpdateError> {
    let drect = DisplayRect::checked_aligned(
        rect.x,
        rect.y,
        rect.w,
        rect.h,
        alignment,
        frame.width,
        frame.height,
    )
    .map_err(map_plan_error)?;
    let mut packer = ScanlinePacker::new(drect.w, drect.h, frame.scheme, frame.layout)
        .map_err(|e| UpdateError::InvalidSource(format!("scanline packer init: {e:?}")))?;
    let mut src = CroppedRaster {
        full_width: usize::from(frame.width),
        x0: usize::from(drect.x),
        y0: usize::from(drect.y),
        pixels: &frame.pixels,
    };
    let total_len = packer.total_bytes();
    let mut scratch = vec![0u8; usize::from(drect.w).max(8)];
    let mut out = vec![0u8; total_len];
    let shape = od_imaging::ScanlineShape {
        rows: 1,
        byte_columns: usize::from(drect.w).max(1),
    };
    let mut offset = 0usize;
    while offset < total_len {
        let written = packer
            .write_next(&mut src, shape, &mut scratch, &mut out[offset..])
            .map_err(|e| UpdateError::InvalidSource(format!("single-plane rect pack: {e:?}")))?;
        if written == 0 {
            return Err(UpdateError::InvalidSource(
                "single-plane rect pack made no progress".into(),
            ));
        }
        offset += written;
    }
    Ok(out)
}

/// Computes one 8-pixel-aligned enclosing rectangle covering every differing pixel
/// between `before` and `after`, or `Ok(None)` when both frames are identical.
pub fn diff_aligned_rect(
    before: &IndexedFrame,
    after: &IndexedFrame,
) -> Result<Option<PartialRect>, UpdateError> {
    validate_matching_frame(before, after)?;
    let plan = ScanlinePacker::new(after.width, after.height, after.scheme, after.layout)
        .map_err(|e| UpdateError::InvalidSource(format!("scanline packer init: {e:?}")))?
        .plan();
    let cells_per_byte = 8 / plan.geometry().cell_bits;
    let row_pixels = plan.geometry().row_bytes * cells_per_byte;
    let mut before_src = CroppedRaster {
        full_width: usize::from(before.width),
        x0: 0,
        y0: 0,
        pixels: &before.pixels,
    };
    let mut after_src = CroppedRaster {
        full_width: usize::from(after.width),
        x0: 0,
        y0: 0,
        pixels: &after.pixels,
    };
    let mut before_scratch = vec![0u8; row_pixels];
    let mut after_scratch = vec![0u8; row_pixels];
    let diff = diff_scanline_sources(
        &plan,
        ScanlineShape {
            byte_columns: plan.geometry().row_bytes,
            rows: 1,
        },
        &mut before_src,
        &mut after_src,
        &mut before_scratch,
        &mut after_scratch,
        &mut [],
    )
    .map_err(|e| UpdateError::InvalidSource(format!("scanline diff: {e:?}")))?;
    match diff.bounds {
        None => Ok(None),
        Some(bounds) => bounds
            .align_horizontal(8, after.width)
            .map(|r| Some(PartialRect::from(r)))
            .map_err(map_plan_error),
    }
}

/// Computes one 8-pixel-aligned enclosing rectangle for `rects` within `(width, height)`.
pub fn enclosing_aligned_rect(
    width: u16,
    height: u16,
    rects: &[PartialRect],
) -> Result<Option<PartialRect>, UpdateError> {
    let display_rects: Vec<DisplayRect> = rects.iter().copied().map(DisplayRect::from).collect();
    DisplayRect::enclosing_aligned(&display_rects, 8, width, height)
        .map(|opt| opt.map(PartialRect::from))
        .map_err(map_plan_error)
}

/// Automatic pixel-diff source for [`UpdateKind::Partial`].
#[derive(Clone, Debug)]
pub struct Diff<'a> {
    before: &'a IndexedFrame,
    after: &'a IndexedFrame,
    rect: Option<PartialRect>,
}

impl<'a> Diff<'a> {
    /// Computes an aligned bounding diff between `before` and `after`.
    pub fn between(before: &'a IndexedFrame, after: &'a IndexedFrame) -> Result<Self, UpdateError> {
        let rect = diff_aligned_rect(before, after)?;
        Ok(Self {
            before,
            after,
            rect,
        })
    }
}

/// Explicit single aligned rectangle source for [`UpdateKind::Partial`].
#[derive(Clone, Debug)]
pub struct Region<'a> {
    scene: &'a IndexedFrame,
    rect: PartialRect,
}

impl<'a> Region<'a> {
    /// Validates `rect` alignment and bounds against `scene`.
    pub fn new(rect: PartialRect, scene: &'a IndexedFrame) -> Result<Self, UpdateError> {
        scene.validate()?;
        DisplayRect::checked_aligned(rect.x, rect.y, rect.w, rect.h, 8, scene.width, scene.height)
            .map_err(map_plan_error)?;
        Ok(Self { scene, rect })
    }
}

/// Multiple requested regions collapsed into one aligned enclosing rectangle,
/// preserving the requested rectangles so gaps retain confirmed baseline pixels.
#[derive(Clone, Debug)]
pub struct Regions<'a> {
    scene: &'a IndexedFrame,
    requested: Vec<PartialRect>,
    rect: Option<PartialRect>,
}

impl<'a> Regions<'a> {
    /// Validates `rects` and computes one enclosing 8-pixel-aligned rectangle.
    pub fn new(rects: &[PartialRect], scene: &'a IndexedFrame) -> Result<Self, UpdateError> {
        scene.validate()?;
        let rect = enclosing_aligned_rect(scene.width, scene.height, rects)?;
        Ok(Self {
            scene,
            requested: rects.to_vec(),
            rect,
        })
    }

    /// Returns the original validated rectangles before gap-preserving union.
    pub fn requested_rects(&self) -> &[PartialRect] {
        &self.requested
    }
}

/// Source abstraction accepted by [`Display::update`].
pub trait UpdateSource {
    fn width(&self) -> u16;
    fn height(&self) -> u16;
    fn is_partial_hint(&self) -> bool;
    fn partial_rect(&self) -> Option<PartialRect>;
    fn is_unchanged(&self) -> bool;
    fn before_frame(&self) -> Option<&IndexedFrame> {
        None
    }
    fn requested_rects(&self) -> Option<&[PartialRect]> {
        None
    }
    fn multipass_encoding(&self) -> Option<&MultipassEncoding> {
        None
    }
    fn after_frame(&self) -> &IndexedFrame;
}

impl<T: UpdateSource + ?Sized> UpdateSource for &T {
    fn width(&self) -> u16 {
        (*self).width()
    }
    fn height(&self) -> u16 {
        (*self).height()
    }
    fn is_partial_hint(&self) -> bool {
        (*self).is_partial_hint()
    }
    fn partial_rect(&self) -> Option<PartialRect> {
        (*self).partial_rect()
    }
    fn is_unchanged(&self) -> bool {
        (*self).is_unchanged()
    }
    fn before_frame(&self) -> Option<&IndexedFrame> {
        (*self).before_frame()
    }
    fn requested_rects(&self) -> Option<&[PartialRect]> {
        (*self).requested_rects()
    }
    fn multipass_encoding(&self) -> Option<&MultipassEncoding> {
        (*self).multipass_encoding()
    }
    fn after_frame(&self) -> &IndexedFrame {
        (*self).after_frame()
    }
}

impl UpdateSource for MultipassFrame {
    fn width(&self) -> u16 {
        self.frame.width
    }
    fn height(&self) -> u16 {
        self.frame.height
    }
    fn is_partial_hint(&self) -> bool {
        false
    }
    fn partial_rect(&self) -> Option<PartialRect> {
        None
    }
    fn is_unchanged(&self) -> bool {
        false
    }
    fn multipass_encoding(&self) -> Option<&MultipassEncoding> {
        Some(&self.encoding)
    }
    fn after_frame(&self) -> &IndexedFrame {
        &self.frame
    }
}

impl UpdateSource for IndexedFrame {
    fn width(&self) -> u16 {
        self.width
    }
    fn height(&self) -> u16 {
        self.height
    }
    fn is_partial_hint(&self) -> bool {
        false
    }
    fn partial_rect(&self) -> Option<PartialRect> {
        None
    }
    fn is_unchanged(&self) -> bool {
        false
    }
    fn after_frame(&self) -> &IndexedFrame {
        self
    }
}

impl UpdateSource for Diff<'_> {
    fn width(&self) -> u16 {
        self.after.width
    }
    fn height(&self) -> u16 {
        self.after.height
    }
    fn is_partial_hint(&self) -> bool {
        true
    }
    fn partial_rect(&self) -> Option<PartialRect> {
        self.rect
    }
    fn is_unchanged(&self) -> bool {
        self.rect.is_none()
    }
    fn before_frame(&self) -> Option<&IndexedFrame> {
        Some(self.before)
    }
    fn after_frame(&self) -> &IndexedFrame {
        self.after
    }
}

impl UpdateSource for Region<'_> {
    fn width(&self) -> u16 {
        self.scene.width
    }
    fn height(&self) -> u16 {
        self.scene.height
    }
    fn is_partial_hint(&self) -> bool {
        true
    }
    fn partial_rect(&self) -> Option<PartialRect> {
        Some(self.rect)
    }
    fn is_unchanged(&self) -> bool {
        false
    }
    fn requested_rects(&self) -> Option<&[PartialRect]> {
        Some(core::slice::from_ref(&self.rect))
    }
    fn after_frame(&self) -> &IndexedFrame {
        self.scene
    }
}

impl UpdateSource for Regions<'_> {
    fn width(&self) -> u16 {
        self.scene.width
    }
    fn height(&self) -> u16 {
        self.scene.height
    }
    fn is_partial_hint(&self) -> bool {
        true
    }
    fn partial_rect(&self) -> Option<PartialRect> {
        self.rect
    }
    fn is_unchanged(&self) -> bool {
        self.rect.is_none()
    }
    fn requested_rects(&self) -> Option<&[PartialRect]> {
        Some(&self.requested)
    }
    fn after_frame(&self) -> &IndexedFrame {
        self.scene
    }
}
