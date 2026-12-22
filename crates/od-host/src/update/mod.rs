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

pub mod driver;

pub use driver::{AsyncClock, AsyncTransport, Display, DisplayDriver};

use od_imaging::{
    ColorScheme, FrameLayout, ScanlinePacker, ScanlinePlan, ScanlineRequest, ScanlineShape,
    ScanlineSource,
};
pub use od_proto::direct::DirectSecurity;
pub use od_proto::drive_modes::PartialRect;
pub use od_proto::upload_policy::{CompressionPolicy, UpdateKind};

use crate::coordinator::types::{JobId, ProgressUnits};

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
        validate_rect_against_panel(rect, self.width, self.height)?;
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

pub(crate) fn pack_two_plane_partial(
    old: &IndexedFrame,
    new: &IndexedFrame,
    rect: PartialRect,
) -> Result<Vec<u8>, UpdateError> {
    let mut bytes = old.pack_partial_1bpp(rect)?;
    bytes.extend_from_slice(&new.pack_partial_1bpp(rect)?);
    Ok(bytes)
}

fn validate_rect_against_panel(
    rect: PartialRect,
    width: u16,
    height: u16,
) -> Result<(), UpdateError> {
    if rect.w == 0 || rect.h == 0 {
        return Err(UpdateError::InvalidRect(
            "partial rectangle width and height must be nonzero".into(),
        ));
    }
    if (rect.x & 7) != 0 || (rect.w & 7) != 0 {
        return Err(UpdateError::InvalidRect(
            "partial rectangle x and width must be 8-pixel aligned".into(),
        ));
    }
    if u32::from(rect.x) + u32::from(rect.w) > u32::from(width)
        || u32::from(rect.y) + u32::from(rect.h) > u32::from(height)
    {
        return Err(UpdateError::InvalidRect(
            "partial rectangle exceeds panel bounds".into(),
        ));
    }
    Ok(())
}

fn build_aligned_rect(
    min_x: u32,
    max_x: u32,
    min_y: u32,
    max_y: u32,
    width: u16,
    height: u16,
) -> Result<PartialRect, UpdateError> {
    let aligned_x = min_x & !7;
    let aligned_end_x = max_x
        .checked_add(7)
        .map(|v| v & !7)
        .ok_or_else(|| UpdateError::InvalidRect("aligned rectangle width overflow".into()))?;
    if aligned_end_x > u32::from(width) || max_y > u32::from(height) {
        return Err(UpdateError::InvalidRect(
            "aligned rectangle exceeds panel bounds".into(),
        ));
    }
    let rect = PartialRect {
        x: u16::try_from(aligned_x)
            .map_err(|_| UpdateError::InvalidRect("rectangle x overflow".into()))?,
        y: u16::try_from(min_y)
            .map_err(|_| UpdateError::InvalidRect("rectangle y overflow".into()))?,
        w: u16::try_from(aligned_end_x - aligned_x)
            .map_err(|_| UpdateError::InvalidRect("rectangle width overflow".into()))?,
        h: u16::try_from(max_y - min_y)
            .map_err(|_| UpdateError::InvalidRect("rectangle height overflow".into()))?,
    };
    validate_rect_against_panel(rect, width, height)?;
    Ok(rect)
}

/// Computes one 8-pixel-aligned enclosing rectangle covering every differing pixel
/// between `before` and `after`, or `Ok(None)` when both frames are identical.
pub fn diff_aligned_rect(
    before: &IndexedFrame,
    after: &IndexedFrame,
) -> Result<Option<PartialRect>, UpdateError> {
    validate_matching_frame(before, after)?;
    let width = usize::from(after.width);
    let height = usize::from(after.height);
    let mut min_x = usize::MAX;
    let mut max_x = 0usize;
    let mut min_y = usize::MAX;
    let mut max_y = 0usize;
    for y in 0..height {
        for x in 0..width {
            let idx = y * width + x;
            if before.pixels[idx] != after.pixels[idx] {
                min_x = min_x.min(x);
                max_x = max_x.max(x + 1);
                min_y = min_y.min(y);
                max_y = max_y.max(y + 1);
            }
        }
    }
    if min_x == usize::MAX {
        return Ok(None);
    }
    let rect = build_aligned_rect(
        min_x as u32,
        max_x as u32,
        min_y as u32,
        max_y as u32,
        after.width,
        after.height,
    )?;
    Ok(Some(rect))
}

/// Computes one 8-pixel-aligned enclosing rectangle for `rects` within `(width, height)`.
pub fn enclosing_aligned_rect(
    width: u16,
    height: u16,
    rects: &[PartialRect],
) -> Result<Option<PartialRect>, UpdateError> {
    if rects.is_empty() {
        return Ok(None);
    }
    let mut min_x = u32::MAX;
    let mut max_x = 0u32;
    let mut min_y = u32::MAX;
    let mut max_y = 0u32;
    for &r in rects {
        if r.w == 0 || r.h == 0 {
            return Err(UpdateError::InvalidRect(
                "region width and height must be nonzero".into(),
            ));
        }
        let x0 = u32::from(r.x);
        let y0 = u32::from(r.y);
        let end_x = x0 + u32::from(r.w);
        let end_y = y0 + u32::from(r.h);
        if end_x > u32::from(width) || end_y > u32::from(height) {
            return Err(UpdateError::InvalidRect(
                "region exceeds panel bounds".into(),
            ));
        }
        min_x = min_x.min(x0);
        max_x = max_x.max(end_x);
        min_y = min_y.min(y0);
        max_y = max_y.max(end_y);
    }
    let rect = build_aligned_rect(min_x, max_x, min_y, max_y, width, height)?;
    Ok(Some(rect))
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
        validate_rect_against_panel(rect, scene.width, scene.height)?;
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
    fn after_frame(&self) -> &IndexedFrame {
        (*self).after_frame()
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
