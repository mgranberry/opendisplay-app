//! Bounded, allocation-free partial-update scopes, patched scanline sources,
//! and canonical pixel diff planning (OD-117).
//!
//! Keeps region normalization, prior-pixel fallback, and diff comparison
//! separate from transport encoding and photo dithering dependencies.

use core::marker::PhantomData;

use embedded_graphics_core::{
    geometry::{OriginDimensions, Size},
    pixelcolor::PixelColor,
    prelude::{DrawTarget, Point, PointsIter},
    primitives::Rectangle,
    Pixel,
};

use crate::layout::{FrameLayout, FrameLayoutError};
use crate::scanline::{
    ScanlineError, ScanlinePacker, ScanlinePlan, ScanlineRequest, ScanlineShape, ScanlineSource,
};
use crate::scheme::ColorScheme;
use od_proto::drive_modes::PartialRect;

/// An axis-aligned rectangle in logical display coordinates.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DisplayRect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl DisplayRect {
    /// Constructs a validated non-empty rectangle contained in `width × height`.
    pub fn checked_new(
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        display_width: u16,
        display_height: u16,
    ) -> Result<Self, UpdatePlanError> {
        if w == 0 || h == 0 {
            return Err(UpdatePlanError::EmptyRect);
        }
        let x_end = u32::from(x) + u32::from(w);
        let y_end = u32::from(y) + u32::from(h);
        if x_end > u32::from(display_width) || y_end > u32::from(display_height) {
            return Err(UpdatePlanError::OutOfBounds);
        }
        Ok(Self { x, y, w, h })
    }

    pub const fn x_end(self) -> u32 {
        self.x as u32 + self.w as u32
    }

    pub const fn y_end(self) -> u32 {
        self.y as u32 + self.h as u32
    }

    pub fn contains(self, px: u16, py: u16) -> bool {
        let px = u32::from(px);
        let py = u32::from(py);
        px >= u32::from(self.x) && px < self.x_end() && py >= u32::from(self.y) && py < self.y_end()
    }

    /// Returns `true` when every pixel of `other` lies inside `self`.
    pub const fn contains_rect(self, other: Self) -> bool {
        other.x >= self.x
            && other.y >= self.y
            && other.x_end() <= self.x_end()
            && other.y_end() <= self.y_end()
    }

    /// Returns `true` when `alignment != 0` and both `x` and `w` are multiples of `alignment`.
    #[allow(clippy::manual_is_multiple_of)]
    pub const fn is_horizontally_aligned(self, alignment: u16) -> bool {
        alignment != 0 && (self.x % alignment) == 0 && (self.w % alignment) == 0
    }

    /// Validates that `(x, y, w, h)` is non-empty, within `display_width × display_height`,
    /// and horizontally aligned to `alignment` pixels.
    pub fn checked_aligned(
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        alignment: u16,
        display_width: u16,
        display_height: u16,
    ) -> Result<Self, UpdatePlanError> {
        if alignment == 0 {
            return Err(UpdatePlanError::InvalidAlignment);
        }
        let rect = Self::checked_new(x, y, w, h, display_width, display_height)?;
        if !rect.is_horizontally_aligned(alignment) {
            return Err(UpdatePlanError::UnalignedRect);
        }
        Ok(rect)
    }

    /// Computes one `alignment`-aligned enclosing rectangle covering every validated rect
    /// in `rects`, or `Ok(None)` when `rects` is empty.
    pub fn enclosing_aligned(
        rects: &[Self],
        alignment: u16,
        display_width: u16,
        display_height: u16,
    ) -> Result<Option<Self>, UpdatePlanError> {
        if alignment == 0 {
            return Err(UpdatePlanError::InvalidAlignment);
        }
        if rects.is_empty() {
            return Ok(None);
        }
        let mut union: Option<Self> = None;
        for &r in rects {
            let valid = Self::checked_new(r.x, r.y, r.w, r.h, display_width, display_height)?;
            union = Some(match union {
                Some(acc) => acc.bounding_union(valid),
                None => valid,
            });
        }
        match union {
            Some(bounds) => bounds.align_horizontal(alignment, display_width).map(Some),
            None => Ok(None),
        }
    }

    /// Number of packed bytes for one plane of this rectangle under `scheme`,
    /// or `None` on arithmetic overflow.
    pub const fn plane_bytes(self, scheme: ColorScheme) -> Option<usize> {
        let Some(row) = scheme.row_bytes(self.w as usize) else {
            return None;
        };
        row.checked_mul(self.h as usize)
    }

    pub fn intersects(self, other: Self) -> bool {
        u32::from(self.x) < other.x_end()
            && u32::from(other.x) < self.x_end()
            && u32::from(self.y) < other.y_end()
            && u32::from(other.y) < self.y_end()
    }

    /// Returns the smallest rectangle enclosing both `self` and `other`.
    pub fn bounding_union(self, other: Self) -> Self {
        let x0 = self.x.min(other.x);
        let y0 = self.y.min(other.y);
        let x1 = self.x_end().max(other.x_end());
        let y1 = self.y_end().max(other.y_end());
        Self {
            x: x0,
            y: y0,
            w: (x1 - u32::from(x0)) as u16,
            h: (y1 - u32::from(y0)) as u16,
        }
    }

    /// Expands `x` down and `x + w` up to multiples of `alignment` pixels.
    ///
    /// Callers must treat any newly included edge pixels as outside the edited
    /// region (reconstructed from prior pixels or known background).
    pub fn align_horizontal(
        self,
        alignment: u16,
        display_width: u16,
    ) -> Result<Self, UpdatePlanError> {
        if alignment == 0 {
            return Err(UpdatePlanError::InvalidAlignment);
        }
        if self.w == 0 || self.h == 0 {
            return Err(UpdatePlanError::EmptyRect);
        }
        let x0 = (self.x / alignment) * alignment;
        let rem = self.x_end() % u32::from(alignment);
        let x1 = if rem == 0 {
            self.x_end()
        } else {
            self.x_end() + (u32::from(alignment) - rem)
        };
        if x1 > u32::from(display_width) {
            return Err(UpdatePlanError::OutOfBounds);
        }
        Ok(Self {
            x: x0,
            y: self.y,
            w: (x1 - u32::from(x0)) as u16,
            h: self.h,
        })
    }
}

impl From<PartialRect> for DisplayRect {
    fn from(rect: PartialRect) -> Self {
        Self {
            x: rect.x,
            y: rect.y,
            w: rect.w,
            h: rect.h,
        }
    }
}

impl From<DisplayRect> for PartialRect {
    fn from(rect: DisplayRect) -> Self {
        Self {
            x: rect.x,
            y: rect.y,
            w: rect.w,
            h: rect.h,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpdatePlanError {
    EmptyRect,
    OutOfBounds,
    InvalidAlignment,
    UnalignedRect,
    ScratchFull,
    MismatchedDimensions,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PartialPackError<OldErr, NewErr = OldErr> {
    Plan(UpdatePlanError),
    Layout(FrameLayoutError),
    BufferTooSmall { required: usize, available: usize },
    Old(ScanlineError<OldErr>),
    New(ScanlineError<NewErr>),
}

/// Validates an 8-pixel-aligned partial `rect` against `(panel_width, panel_height)` and packs
/// the two sequential partial planes (`old` followed by `new`) into `out` via [`ScanlinePacker`].
///
/// Both `old` and `new` are sampled in `rect`-local coordinates (`0..rect.w`, `0..rect.h`).
/// Preflight validation checks rect alignment, bounds, layout, and `out.len()` before writing.
#[allow(clippy::too_many_arguments)]
pub fn pack_two_plane_partial<O, N>(
    rect: DisplayRect,
    panel_width: u16,
    panel_height: u16,
    scheme: ColorScheme,
    layout: FrameLayout,
    old: &mut O,
    new: &mut N,
    pixel_scratch: &mut [u8],
    out: &mut [u8],
) -> Result<usize, PartialPackError<O::Error, N::Error>>
where
    O: ScanlineSource,
    N: ScanlineSource,
{
    let rect =
        DisplayRect::checked_aligned(rect.x, rect.y, rect.w, rect.h, 8, panel_width, panel_height)
            .map_err(PartialPackError::Plan)?;
    let mut old_packer =
        ScanlinePacker::new(rect.w, rect.h, scheme, layout).map_err(PartialPackError::Layout)?;
    let mut new_packer =
        ScanlinePacker::new(rect.w, rect.h, scheme, layout).map_err(PartialPackError::Layout)?;
    let plane_len = old_packer.total_bytes();
    let total_len = plane_len
        .checked_mul(2)
        .ok_or(PartialPackError::Layout(FrameLayoutError::SizeOverflow))?;
    if out.len() < total_len {
        return Err(PartialPackError::BufferTooSmall {
            required: total_len,
            available: out.len(),
        });
    }
    let shape = ScanlineShape {
        byte_columns: 1,
        rows: 1,
    };
    let mut written = 0usize;
    while !old_packer.is_complete() {
        let count = old_packer
            .write_next(old, shape, pixel_scratch, &mut out[written..plane_len])
            .map_err(|e| PartialPackError::Old(e.error))?;
        if count == 0 {
            return Err(PartialPackError::Layout(FrameLayoutError::InvalidGeometry));
        }
        written += count;
    }
    while !new_packer.is_complete() {
        let count = new_packer
            .write_next(new, shape, pixel_scratch, &mut out[written..total_len])
            .map_err(|e| PartialPackError::New(e.error))?;
        if count == 0 {
            return Err(PartialPackError::Layout(FrameLayoutError::InvalidGeometry));
        }
        written += count;
    }
    Ok(written)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpdateSourceError<NewErr, PriorErr = NewErr> {
    InvalidShape,
    MissingPriorPixels { x: u16, y: u16 },
    OutOfPatch { x: u16, y: u16 },
    ScratchTooSmall { required: usize, available: usize },
    New(NewErr),
    Prior(PriorErr),
}

fn require_exact_pixels<NewErr, PriorErr>(
    request: ScanlineRequest,
    pixels: &[u8],
) -> Result<usize, UpdateSourceError<NewErr, PriorErr>> {
    let required = request.pixel_count();
    if pixels.len() < required {
        return Err(UpdateSourceError::ScratchTooSmall {
            required,
            available: pixels.len(),
        });
    }
    Ok(required)
}

/// Adapts a patch-local pixel provider (`0..origin.w`, `0..origin.h`) to
/// full-scene display coordinates without ever reading outside `origin`.
pub struct PatchOriginSource<F> {
    origin: DisplayRect,
    sample_local: F,
}

impl<F> PatchOriginSource<F> {
    pub const fn new(origin: DisplayRect, sample_local: F) -> Self {
        Self {
            origin,
            sample_local,
        }
    }

    pub const fn origin(&self) -> DisplayRect {
        self.origin
    }

    /// Composes this patch-local source with an optional `prior` source so
    /// `sample_local` is never called outside `origin`.
    pub fn with_prior<P>(self, prior: Option<P>) -> ComposedPatchSource<F, P> {
        ComposedPatchSource {
            origin: self.origin,
            sample_local: self.sample_local,
            prior,
        }
    }
}

/// Composes a patch-local pixel sampler (`0..origin.w`, `0..origin.h`) with an
/// optional full-scene `prior` [`ScanlineSource`], calling `sample_local`
/// strictly for pixels inside `origin`.
pub struct ComposedPatchSource<F, P> {
    origin: DisplayRect,
    sample_local: F,
    prior: Option<P>,
}

impl<F, P, E> ScanlineSource for ComposedPatchSource<F, P>
where
    F: FnMut(u16, u16) -> Result<u8, E>,
    P: ScanlineSource,
{
    type Error = UpdateSourceError<E, P::Error>;

    fn render_block(
        &mut self,
        plan: &ScanlinePlan,
        request: ScanlineRequest,
        pixels: &mut [u8],
    ) -> Result<(), Self::Error> {
        let count = require_exact_pixels(request, pixels)?;
        let mut need_prior = false;
        let mut first_missing: Option<(u16, u16)> = None;
        for offset in 0..count {
            let Some((x, y)) = request.source_pixel(plan, offset) else {
                continue;
            };
            if !self.origin.contains(x as u16, y as u16) {
                need_prior = true;
                if first_missing.is_none() {
                    first_missing = Some((x as u16, y as u16));
                }
            }
        }
        if need_prior {
            let Some(prior) = self.prior.as_mut() else {
                let (x, y) = first_missing.unwrap_or((0, 0));
                return Err(UpdateSourceError::MissingPriorPixels { x, y });
            };
            prior
                .render_block(plan, request, &mut pixels[..count])
                .map_err(UpdateSourceError::Prior)?;
        }
        for (offset, dst) in pixels[..count].iter_mut().enumerate() {
            let Some((x, y)) = request.source_pixel(plan, offset) else {
                continue;
            };
            let x16 = x as u16;
            let y16 = y as u16;
            if self.origin.contains(x16, y16) {
                *dst = (self.sample_local)(x16 - self.origin.x, y16 - self.origin.y)
                    .map_err(UpdateSourceError::New)?;
            }
        }
        Ok(())
    }
}

impl<F, E> ScanlineSource for PatchOriginSource<F>
where
    F: FnMut(u16, u16) -> Result<u8, E>,
{
    type Error = UpdateSourceError<E, E>;

    fn render_block(
        &mut self,
        plan: &ScanlinePlan,
        request: ScanlineRequest,
        pixels: &mut [u8],
    ) -> Result<(), Self::Error> {
        let count = require_exact_pixels(request, pixels)?;
        for (offset, dst) in pixels[..count].iter_mut().enumerate() {
            let Some((x, y)) = request.source_pixel(plan, offset) else {
                continue;
            };
            let x16 = x as u16;
            let y16 = y as u16;
            if !self.origin.contains(x16, y16) {
                return Err(UpdateSourceError::OutOfPatch { x: x16, y: y16 });
            }
            let local_x = x16 - self.origin.x;
            let local_y = y16 - self.origin.y;
            *dst = (self.sample_local)(local_x, local_y).map_err(UpdateSourceError::New)?;
        }
        Ok(())
    }
}

/// Tracks confirmed scene revision identity separately from prior-pixel
/// availability so partial refreshes never advance a whole-scene baseline
/// unless outside-region pixels remain valid.
///
/// Each [`Self::begin_update`] issues a monotonic attempt identifier so a
/// delayed completion from an aborted attempt cannot consume a newer attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SceneBaseline {
    etag: u32,
    revision: u32,
    active_attempt: u32,
    next_attempt: u32,
    flags: u8,
}

const BASELINE_HAS_REVISION: u8 = 1 << 0;
const BASELINE_HAS_PRIOR_PIXELS: u8 = 1 << 1;

impl SceneBaseline {
    pub const fn empty() -> Self {
        Self {
            etag: 0,
            revision: 0,
            active_attempt: 0,
            next_attempt: 1,
            flags: 0,
        }
    }

    pub const fn confirmed(etag: u32, revision: u32, has_prior_pixels: bool) -> Self {
        let mut flags = BASELINE_HAS_REVISION;
        if has_prior_pixels {
            flags |= BASELINE_HAS_PRIOR_PIXELS;
        }
        Self {
            etag,
            revision,
            active_attempt: 0,
            next_attempt: 1,
            flags,
        }
    }

    pub const fn etag(&self) -> Option<u32> {
        if self.etag == 0 {
            None
        } else {
            Some(self.etag)
        }
    }

    pub const fn revision(&self) -> Option<u32> {
        if self.flags & BASELINE_HAS_REVISION != 0 {
            Some(self.revision)
        } else {
            None
        }
    }

    pub const fn has_prior_pixels(&self) -> bool {
        self.flags & BASELINE_HAS_PRIOR_PIXELS != 0
    }

    pub const fn is_in_flight(&self) -> bool {
        self.active_attempt != 0
    }

    /// Starts an update attempt and returns its unique attempt ID without
    /// mutating the confirmed baseline.
    pub fn begin_update(&mut self) -> u32 {
        let id = if self.next_attempt == 0 {
            1
        } else {
            self.next_attempt
        };
        self.next_attempt = id.wrapping_add(1);
        if self.next_attempt == 0 {
            self.next_attempt = 1;
        }
        self.active_attempt = id;
        id
    }

    /// Aborts the matching in-flight update (e.g., timeout/disconnect), leaving
    /// the last confirmed revision and ETag intact. Stale attempt IDs are ignored.
    pub fn abort_refresh(&mut self, attempt_id: u32) -> bool {
        if attempt_id == 0 || self.active_attempt != attempt_id {
            return false;
        }
        self.active_attempt = 0;
        true
    }

    /// Invalidates baseline knowledge after an external modification or reconnect,
    /// while preserving `next_attempt` so older completions stay unmatchable.
    pub fn invalidate(&mut self) {
        self.etag = 0;
        self.revision = 0;
        self.active_attempt = 0;
        self.flags = 0;
    }

    /// Commits a successful refresh only if `attempt_id` matches the active
    /// in-flight update.
    ///
    /// Returns `false` (leaving state unchanged) for stale completions after
    /// abort, invalidation, or when a newer attempt has already started.
    ///
    /// A whole-scene baseline (`revision`) advances only when `outside_matches`
    /// is true; `has_prior_pixels` is set only when both `outside_matches` and
    /// `prior_available` are true.
    pub fn commit_refresh(
        &mut self,
        attempt_id: u32,
        new_etag: Option<u32>,
        new_revision: u32,
        outside_matches: bool,
        prior_available: bool,
    ) -> bool {
        if attempt_id == 0 || self.active_attempt != attempt_id {
            return false;
        }
        self.active_attempt = 0;
        self.etag = new_etag.unwrap_or(0);
        if outside_matches {
            self.revision = new_revision;
            self.flags = BASELINE_HAS_REVISION
                | if prior_available {
                    BASELINE_HAS_PRIOR_PIXELS
                } else {
                    0
                };
        } else {
            self.revision = 0;
            self.flags = 0;
        }
        true
    }
}

/// Exact union of validated display-space rectangles stored in caller memory.
///
/// Unlike a single bounding box, `RegionScope` preserves gaps between
/// disjoint rectangles so unrequested pixels are never overwritten from a
/// newer scene.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RegionScope<'a> {
    rects: &'a [DisplayRect],
    bounds: Option<DisplayRect>,
}

fn try_merge_exact(a: DisplayRect, b: DisplayRect) -> Option<DisplayRect> {
    if b.x >= a.x && b.y >= a.y && b.x_end() <= a.x_end() && b.y_end() <= a.y_end() {
        return Some(a);
    }
    if a.x >= b.x && a.y >= b.y && a.x_end() <= b.x_end() && a.y_end() <= b.y_end() {
        return Some(b);
    }
    let same_rows = a.y == b.y && a.h == b.h;
    let touch_x = a.x_end() >= u32::from(b.x) && b.x_end() >= u32::from(a.x);
    let same_cols = a.x == b.x && a.w == b.w;
    let touch_y = a.y_end() >= u32::from(b.y) && b.y_end() >= u32::from(a.y);
    if (same_rows && touch_x) || (same_cols && touch_y) {
        return Some(a.bounding_union(b));
    }
    None
}

impl<'a> RegionScope<'a> {
    /// Validates `input`, copies it into `out`, and merges overlapping or
    /// adjacent rectangles that share identical vertical or horizontal span
    /// (repeating to a fixed point so bridge rectangles collapse merge chains).
    ///
    /// Returns [`UpdatePlanError::ScratchFull`] instead of widening disjoint
    /// regions into a bounding box when `out` cannot hold the exact scope.
    pub fn normalize(
        input: &[DisplayRect],
        display_width: u16,
        display_height: u16,
        out: &'a mut [DisplayRect],
    ) -> Result<Self, UpdatePlanError> {
        let mut count = 0usize;
        let mut bounds: Option<DisplayRect> = None;
        for &raw in input {
            let rect = DisplayRect::checked_new(
                raw.x,
                raw.y,
                raw.w,
                raw.h,
                display_width,
                display_height,
            )?;
            bounds = Some(match bounds {
                Some(b) => b.bounding_union(rect),
                None => rect,
            });
            let mut candidate = rect;
            let mut target: Option<usize> = None;
            let mut i = 0usize;
            while i < count {
                if Some(i) == target {
                    i += 1;
                    continue;
                }
                if let Some(merged) = try_merge_exact(out[i], candidate) {
                    candidate = merged;
                    if let Some(t) = target {
                        out[t] = candidate;
                        // Remove redundant entry `i` via swap-remove and restart
                        // scan so chained merges continue to a fixed point.
                        count -= 1;
                        if i < count {
                            out[i] = out[count];
                            if target == Some(count) {
                                target = Some(i);
                            }
                        }
                        i = 0;
                        continue;
                    } else {
                        out[i] = candidate;
                        target = Some(i);
                        // Restart scan so this expanded entry can absorb earlier entries.
                        i = 0;
                        continue;
                    }
                }
                i += 1;
            }
            if target.is_none() {
                if count >= out.len() {
                    return Err(UpdatePlanError::ScratchFull);
                }
                out[count] = candidate;
                count += 1;
            }
        }
        Ok(Self {
            rects: &out[..count],
            bounds,
        })
    }

    pub const fn rects(&self) -> &'a [DisplayRect] {
        self.rects
    }

    pub const fn bounds(&self) -> Option<DisplayRect> {
        self.bounds
    }

    pub const fn is_empty(&self) -> bool {
        self.rects.is_empty()
    }

    /// Returns `true` if `(x, y)` lies inside at least one exact scope rect.
    pub fn contains(&self, x: u16, y: u16) -> bool {
        self.rects.iter().any(|r| r.contains(x, y))
    }
}

/// Composes a `new` scene source with an optional `prior` baseline source
/// under an exact [`RegionScope`], using caller-owned scratch for mixed blocks.
///
/// Pixels inside `scope` come from `new`. Pixels outside `scope` (including
/// gaps between separated regions and alignment padding) come from `prior`,
/// or fail with [`UpdateSourceError::MissingPriorPixels`] when `prior` is `None`.
pub struct PatchedScanlineSource<'a, N, P> {
    scope: RegionScope<'a>,
    new_source: N,
    prior_source: Option<P>,
    scratch: &'a mut [u8],
}

impl<'a, N, P> PatchedScanlineSource<'a, N, P> {
    pub fn new(
        scope: RegionScope<'a>,
        new_source: N,
        prior_source: Option<P>,
        scratch: &'a mut [u8],
    ) -> Self {
        Self {
            scope,
            new_source,
            prior_source,
            scratch,
        }
    }

    pub const fn scope(&self) -> RegionScope<'a> {
        self.scope
    }

    pub const fn new_source(&self) -> &N {
        &self.new_source
    }

    pub fn new_source_mut(&mut self) -> &mut N {
        &mut self.new_source
    }

    pub const fn prior_source(&self) -> Option<&P> {
        self.prior_source.as_ref()
    }
}

impl<'a, N, P> ScanlineSource for PatchedScanlineSource<'a, N, P>
where
    N: ScanlineSource,
    P: ScanlineSource,
{
    type Error = UpdateSourceError<N::Error, P::Error>;

    fn render_block(
        &mut self,
        plan: &ScanlinePlan,
        request: ScanlineRequest,
        pixels: &mut [u8],
    ) -> Result<(), Self::Error> {
        let count = require_exact_pixels(request, pixels)?;
        let mut need_new = false;
        let mut need_prior = false;
        let mut first_missing: Option<(u16, u16)> = None;

        for offset in 0..count {
            let Some((x, y)) = request.source_pixel(plan, offset) else {
                continue;
            };
            let x16 = x as u16;
            let y16 = y as u16;
            if self.scope.contains(x16, y16) {
                need_new = true;
            } else {
                need_prior = true;
                if first_missing.is_none() {
                    first_missing = Some((x16, y16));
                }
            }
        }

        if need_prior && self.prior_source.is_none() {
            let (x, y) = first_missing.unwrap_or((0, 0));
            return Err(UpdateSourceError::MissingPriorPixels { x, y });
        }

        if !need_prior {
            if need_new {
                self.new_source
                    .render_block(plan, request, &mut pixels[..count])
                    .map_err(UpdateSourceError::New)?;
            }
            return Ok(());
        }

        let prior = self
            .prior_source
            .as_mut()
            .ok_or(UpdateSourceError::MissingPriorPixels { x: 0, y: 0 })?;
        if !need_new {
            return prior
                .render_block(plan, request, &mut pixels[..count])
                .map_err(UpdateSourceError::Prior);
        }

        if self.scratch.len() < count {
            return Err(UpdateSourceError::ScratchTooSmall {
                required: count,
                available: self.scratch.len(),
            });
        }

        // Mixed block: pull prior into `pixels`, pull new into caller scratch,
        // then overlay only the pixels strictly inside `scope`.
        prior
            .render_block(plan, request, &mut pixels[..count])
            .map_err(UpdateSourceError::Prior)?;
        self.new_source
            .render_block(plan, request, &mut self.scratch[..count])
            .map_err(UpdateSourceError::New)?;

        for offset in 0..count {
            let Some((x, y)) = request.source_pixel(plan, offset) else {
                continue;
            };
            if self.scope.contains(x as u16, y as u16) {
                pixels[offset] = self.scratch[offset];
            }
        }
        Ok(())
    }
}

/// Result of comparing canonical rendered pixels between two [`ScanlineSource`]s.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DiffResult {
    /// Bounding box enclosing every differing displayed pixel, or `None` when identical.
    pub bounds: Option<DisplayRect>,
    /// Number of detailed changed-pixel run rectangles written into caller scratch.
    pub detail_len: usize,
    /// `true` when more changed runs existed than caller scratch could store.
    /// `bounds` remains exact even when `overflowed` is `true`.
    pub overflowed: bool,
}

impl DiffResult {
    pub const fn is_unchanged(self) -> bool {
        self.bounds.is_none()
    }
}

/// Compares final canonical palette indices from `before` and `after` across
/// `plan` using caller-owned pixel scratch buffers (no heap allocation).
///
/// Callers must verify that both sources share matching dimensions, palette /
/// color profile, and intended revision before trusting `is_unchanged()`.
///
/// Returns [`UpdateSourceError::InvalidShape`] for zero-dimension shapes and
/// [`UpdateSourceError::ScratchTooSmall`] when either buffer cannot hold at
/// least one packed byte (`cells_per_byte` pixels). Layout padding slots
/// (`source_pixel == None`) are excluded. Changed runs are recorded into
/// `hints`; if `hints` fills, `bounds` still stays exact and `overflowed` is
/// set to `true`.
#[allow(clippy::too_many_arguments)]
pub fn diff_scanline_sources<B, A>(
    plan: &ScanlinePlan,
    shape: ScanlineShape,
    before: &mut B,
    after: &mut A,
    before_pixels: &mut [u8],
    after_pixels: &mut [u8],
    hints: &mut [DisplayRect],
) -> Result<DiffResult, UpdateSourceError<A::Error, B::Error>>
where
    B: ScanlineSource,
    A: ScanlineSource,
{
    let cells_per_byte = 8 / plan.geometry().cell_bits;
    if shape.rows == 0 || shape.byte_columns == 0 {
        return Err(UpdateSourceError::InvalidShape);
    }
    let max_pixels = before_pixels.len().min(after_pixels.len());
    if max_pixels < cells_per_byte {
        return Err(UpdateSourceError::ScratchTooSmall {
            required: cells_per_byte,
            available: max_pixels,
        });
    }
    let max_bytes = max_pixels / cells_per_byte;

    let col_major = (plan.layout().frame_scan & crate::layout::COLUMN_MAJOR) != 0;
    let max_rows = plan.geometry().stream_rows;
    let max_cols = plan.geometry().row_bytes;

    let mut bounds: Option<DisplayRect> = None;
    let mut detail_len = 0usize;
    let mut overflowed = false;

    let mut part = 0usize;
    while part < plan.geometry().parts {
        let mut stream_row = 0usize;
        while stream_row < max_rows {
            // Fit rows to `max_bytes` BEFORE computing columns so every
            // iteration guarantees `cols_this >= 1` and never skips rows.
            let rows_this = shape.rows.min(max_rows - stream_row).min(max_bytes);
            let mut packed_col = 0usize;
            while packed_col < max_cols {
                let cols_this = shape
                    .byte_columns
                    .min(max_cols - packed_col)
                    .min(max_bytes / rows_this);
                debug_assert!(cols_this > 0);
                let req = ScanlineRequest {
                    plane: 0,
                    part,
                    first_stream_row: stream_row,
                    first_packed_column: packed_col,
                    rows: rows_this,
                    byte_columns: cols_this,
                    cells_per_byte,
                    column_major: col_major,
                };
                let pixel_count = req.pixel_count();
                before
                    .render_block(plan, req, &mut before_pixels[..pixel_count])
                    .map_err(UpdateSourceError::Prior)?;
                after
                    .render_block(plan, req, &mut after_pixels[..pixel_count])
                    .map_err(UpdateSourceError::New)?;

                for offset in 0..pixel_count {
                    let Some((x, y)) = req.source_pixel(plan, offset) else {
                        continue;
                    };
                    if before_pixels[offset] != after_pixels[offset] {
                        let px = DisplayRect {
                            x: x as u16,
                            y: y as u16,
                            w: 1,
                            h: 1,
                        };
                        bounds = Some(match bounds {
                            Some(b) => b.bounding_union(px),
                            None => px,
                        });
                        if detail_len > 0
                            && hints[detail_len - 1].y == px.y
                            && hints[detail_len - 1].x_end() == u32::from(px.x)
                        {
                            hints[detail_len - 1].w += 1;
                        } else if detail_len < hints.len() {
                            hints[detail_len] = px;
                            detail_len += 1;
                        } else {
                            overflowed = true;
                        }
                    }
                }
                packed_col += cols_this;
            }
            stream_row += rows_this;
        }
        part += 1;
    }

    Ok(DiffResult {
        bounds,
        detail_len,
        overflowed,
    })
}

/// Clipped `embedded-graphics` [`DrawTarget`] backed by a single pull-request
/// pixel buffer while reporting full-display dimensions.
///
/// Replaying a deterministic draw function against `ClippedStripeTarget`
/// preserves full-display coordinates, draw order, clipping, and
/// `fill_contiguous` iterator consumption without allocating a framebuffer.
pub struct ClippedStripeTarget<'a, 'b, C, M, E> {
    plan: &'a ScanlinePlan,
    request: ScanlineRequest,
    pixels: &'b mut [u8],
    count: usize,
    color_to_index: &'a M,
    _marker: PhantomData<(C, E)>,
}

impl<'a, 'b, C, M, E> ClippedStripeTarget<'a, 'b, C, M, E>
where
    C: PixelColor,
    M: Fn(C) -> Result<u8, E>,
{
    fn new(
        plan: &'a ScanlinePlan,
        request: ScanlineRequest,
        pixels: &'b mut [u8],
        color_to_index: &'a M,
    ) -> Self {
        let count = request.pixel_count().min(pixels.len());
        Self {
            plan,
            request,
            pixels,
            count,
            color_to_index,
            _marker: PhantomData,
        }
    }

    fn write_matching_pixel(&mut self, point: Point, color: C) -> Result<(), E> {
        let (Ok(px), Ok(py)) = (u16::try_from(point.x), u16::try_from(point.y)) else {
            return Ok(());
        };
        if px >= self.plan.width() || py >= self.plan.height() {
            return Ok(());
        }
        let target_x = usize::from(px);
        let target_y = usize::from(py);
        let layout = self.plan.layout();

        // O(1) inverse lookup for single-part linear layouts (covers identity,
        // mirror X/Y, and column-major byte order without scanning the request).
        let geom = self.plan.geometry();
        if layout.frame_split == 0
            && layout.row_order == 0
            && geom.parts == 1
            && target_x < geom.part_width
        {
            let h = usize::from(self.plan.height());
            let mirror_x = (layout.frame_scan & crate::layout::MIRROR_X) != 0;
            let mirror_y = (layout.frame_scan & crate::layout::MIRROR_Y) != 0;
            let stream_col = if mirror_x {
                geom.part_width - 1 - target_x
            } else {
                target_x
            };
            let stream_row = if mirror_y { h - 1 - target_y } else { target_y };
            let packed_col = stream_col / self.request.cells_per_byte;
            let slot = stream_col % self.request.cells_per_byte;
            if stream_row < self.request.first_stream_row
                || stream_row >= self.request.first_stream_row + self.request.rows
                || packed_col < self.request.first_packed_column
                || packed_col >= self.request.first_packed_column + self.request.byte_columns
            {
                return Ok(());
            }
            let dr = stream_row - self.request.first_stream_row;
            let dc = packed_col - self.request.first_packed_column;
            let byte_offset = if self.request.column_major {
                dc * self.request.rows + dr
            } else {
                dr * self.request.byte_columns + dc
            };
            let offset = byte_offset * self.request.cells_per_byte + slot;
            if offset < self.count {
                self.pixels[offset] = (self.color_to_index)(color)?;
            }
            return Ok(());
        }

        let mut mapped: Option<u8> = None;
        for offset in 0..self.count {
            let Some((x, y)) = self.request.source_pixel(self.plan, offset) else {
                continue;
            };
            if x == target_x && y == target_y {
                let index = match mapped {
                    Some(v) => v,
                    None => {
                        let v = (self.color_to_index)(color)?;
                        mapped = Some(v);
                        v
                    }
                };
                self.pixels[offset] = index;
            }
        }
        Ok(())
    }
}

impl<C, M, E> OriginDimensions for ClippedStripeTarget<'_, '_, C, M, E>
where
    C: PixelColor,
    M: Fn(C) -> Result<u8, E>,
{
    fn size(&self) -> Size {
        Size::new(u32::from(self.plan.width()), u32::from(self.plan.height()))
    }
}

impl<C, M, E> DrawTarget for ClippedStripeTarget<'_, '_, C, M, E>
where
    C: PixelColor,
    M: Fn(C) -> Result<u8, E>,
{
    type Color = C;
    type Error = E;

    fn draw_iter<I>(&mut self, pixels: I) -> Result<(), Self::Error>
    where
        I: IntoIterator<Item = Pixel<Self::Color>>,
    {
        for Pixel(point, color) in pixels {
            self.write_matching_pixel(point, color)?;
        }
        Ok(())
    }

    fn fill_contiguous<I>(&mut self, area: &Rectangle, colors: I) -> Result<(), Self::Error>
    where
        I: IntoIterator<Item = Self::Color>,
    {
        // Consume points and colors in exact `Rectangle::points` order so
        // stateful iterators behave identically to a full framebuffer target.
        for (point, color) in area.points().zip(colors) {
            self.write_matching_pixel(point, color)?;
        }
        Ok(())
    }

    fn clear(&mut self, color: Self::Color) -> Result<(), Self::Error> {
        let index = (self.color_to_index)(color)?;
        for offset in 0..self.count {
            if self.request.source_pixel(self.plan, offset).is_some() {
                self.pixels[offset] = index;
            }
        }
        Ok(())
    }
}

/// Adapts a deterministic `embedded-graphics` draw closure into a
/// [`ScanlineSource`] by replaying it into each requested stripe.
pub struct ReplayDrawTargetSource<C, M, F, E> {
    background: u8,
    color_to_index: M,
    draw: F,
    replay_count: usize,
    _marker: PhantomData<(C, E)>,
}

impl<C, M, F, E> ReplayDrawTargetSource<C, M, F, E>
where
    C: PixelColor,
    M: Fn(C) -> Result<u8, E>,
    F: FnMut(&mut ClippedStripeTarget<'_, '_, C, M, E>) -> Result<(), E>,
{
    pub const fn new(background: u8, color_to_index: M, draw: F) -> Self {
        Self {
            background,
            color_to_index,
            draw,
            replay_count: 0,
            _marker: PhantomData,
        }
    }

    /// Number of stripe replays performed so far.
    pub const fn replay_count(&self) -> usize {
        self.replay_count
    }
}

impl<C, M, F, E> ScanlineSource for ReplayDrawTargetSource<C, M, F, E>
where
    C: PixelColor,
    M: Fn(C) -> Result<u8, E>,
    F: FnMut(&mut ClippedStripeTarget<'_, '_, C, M, E>) -> Result<(), E>,
{
    type Error = UpdateSourceError<E, E>;

    fn render_block(
        &mut self,
        plan: &ScanlinePlan,
        request: ScanlineRequest,
        pixels: &mut [u8],
    ) -> Result<(), Self::Error> {
        let count = require_exact_pixels(request, pixels)?;
        for (offset, dst) in pixels[..count].iter_mut().enumerate() {
            if request.source_pixel(plan, offset).is_some() {
                *dst = self.background;
            }
        }
        let mut target =
            ClippedStripeTarget::new(plan, request, &mut pixels[..count], &self.color_to_index);
        self.replay_count += 1;
        (self.draw)(&mut target).map_err(UpdateSourceError::New)
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn scheme_from_index(idx: u8) -> ColorScheme {
        match idx {
            0 => ColorScheme::Mono1Bpp,
            1 => ColorScheme::BwrDualPlane,
            2 => ColorScheme::BwyDualPlane,
            3 => ColorScheme::Bwry2Bpp,
            4 => ColorScheme::Spectra6Nibble,
            5 => ColorScheme::Gray4Bpp2,
            6 => ColorScheme::Gray16Bpp4,
            _ => ColorScheme::SevenColor,
        }
    }

    #[kani::proof]
    fn proof_display_rect_align_horizontal_invariants() {
        let panel_width: u16 = kani::any();
        let panel_height: u16 = kani::any();
        kani::assume(panel_width > 0 && panel_height > 0);

        let raw_x: u16 = kani::any();
        let raw_y: u16 = kani::any();
        let raw_w: u16 = kani::any();
        let raw_h: u16 = kani::any();

        // Zero alignment is always rejected.
        let raw_any = DisplayRect {
            x: raw_x,
            y: raw_y,
            w: raw_w,
            h: raw_h,
        };
        assert!(raw_any.align_horizontal(0, panel_width) == Err(UpdatePlanError::InvalidAlignment));

        let Ok(raw) =
            DisplayRect::checked_new(raw_x, raw_y, raw_w, raw_h, panel_width, panel_height)
        else {
            kani::cover!(true, "invalid raw rect rejected by checked_new");
            return;
        };

        let res = raw.align_horizontal(8, panel_width);
        match res {
            Ok(aligned) => {
                // 1. Coverage: aligned contains raw and every pixel in raw.
                assert!(aligned.contains_rect(raw));
                let px: u16 = kani::any();
                let py: u16 = kani::any();
                if raw.contains(px, py) {
                    assert!(aligned.contains(px, py));
                }

                // 2. Panel bounds & non-empty.
                assert!(aligned.w > 0 && aligned.h > 0);
                assert!(aligned.y == raw.y && aligned.h == raw.h);
                assert!(aligned.x_end() <= u32::from(panel_width));
                assert!(aligned.y_end() <= u32::from(panel_height));

                // 3. 8-pixel horizontal alignment & tight rounding (< 8 px expansion per side).
                assert!(aligned.is_horizontally_aligned(8));
                assert!(aligned.x % 8 == 0 && aligned.w % 8 == 0);
                assert!(raw.x - aligned.x < 8);
                assert!(aligned.x_end() - raw.x_end() < 8);

                // 4. checked_aligned agrees with align_horizontal output.
                let Ok(rechecked) = DisplayRect::checked_aligned(
                    aligned.x,
                    aligned.y,
                    aligned.w,
                    aligned.h,
                    8,
                    panel_width,
                    panel_height,
                ) else {
                    panic!("aligned rect must pass checked_aligned");
                };
                assert!(rechecked == aligned);

                // 5. Overflow-free plane_bytes & required_len across all 8 ColorSchemes
                //    (including 32-bit embedded usize headroom).
                let scheme_idx: u8 = kani::any();
                kani::assume(scheme_idx < 8);
                let scheme = scheme_from_index(scheme_idx);
                let Some(plane_bytes) = aligned.plane_bytes(scheme) else {
                    panic!("plane_bytes must never overflow for valid aligned DisplayRect");
                };
                assert!(plane_bytes > 0);
                assert!(plane_bytes <= u32::MAX as usize);
                let Ok(req_len) = scheme.required_len(aligned.w, aligned.h) else {
                    panic!("required_len must never overflow for valid aligned DisplayRect");
                };
                assert!(req_len == plane_bytes * scheme.planes());
                assert!(req_len <= u32::MAX as usize);

                kani::cover!(
                    aligned.x != raw.x || aligned.w != raw.w,
                    "alignment expanded rect"
                );
                kani::cover!(aligned == raw, "already aligned rect preserved");
            }
            Err(UpdatePlanError::OutOfBounds) => {
                // Rejection occurs only when rounding raw.x_end() up to a multiple of 8 exceeds panel_width.
                let rem = raw.x_end() % 8;
                let rounded_end = if rem == 0 {
                    raw.x_end()
                } else {
                    raw.x_end() + (8 - rem)
                };
                assert!(rounded_end > u32::from(panel_width));
                kani::cover!(true, "rounded end exceeding panel_width rejected");
            }
            Err(_) => {
                panic!("unexpected error variant from align_horizontal on valid rect");
            }
        }
    }
}
