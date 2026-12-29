//! Post-dither crisp text, icon, and badge compositing (`OD-35`, `OD-36`).
//!
//! Splits rendering into two independent stages without heap allocation:
//! 1. **Photographic backdrop** ([`OdlBackdrop`]): pre-dithered canonical palette
//!    indices (e.g. from `od-photo::RenderResult::canonical_pixels`).
//! 2. **Crisp overlay** ([`OdlPostDitherOverlay`]): ordered ODL elements (clock,
//!    weather text, icons, badges, borders, plots) composited directly onto
//!    canonical palette indices, `Framebuffer`, `RGBA8888` previews, or streamed
//!    through [`OdlPostDitherScanlineSource`] with per-stripe spatial culling.
//!
//! Because overlays composite *after* dithering (and default to solid crisp inks
//! with zero checkerboard halftone speckling), changing a label or clock minute
//! never forces re-dithering an unchanged photo backdrop.

use core::convert::Infallible;

use embedded_graphics_core::{
    pixelcolor::{Gray8, IntoStorage},
    prelude::{DrawTarget, Point},
    Pixel,
};

use crate::framebuffer::Framebuffer;
use crate::odl::color::OdlColor;
use crate::odl::coords::rects_intersect;
use crate::odl::render::{draw_element, resolve_element, OdlPixelSink};
use crate::odl::types::{OdlElement, OdlError, OdlRenderLimits};
use crate::odl::union_rect;
use crate::profile::ColorProfile;
use crate::scanline::{ScanlinePlan, ScanlineRequest, ScanlineSource};
use crate::scheme::ColorScheme;
use crate::update::UpdatePlanError;
use crate::DisplayRect;

/// Options controlling post-dither overlay ink resolution.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OdlOverlayOptions {
    /// When `true` (default), resolves overlay colors via
    /// [`OdlColor::to_crisp_palette_index`] so text, icons, and badges composite
    /// with solid canonical inks and zero checkerboard halftone speckling.
    pub crisp_ink_only: bool,
}

impl Default for OdlOverlayOptions {
    fn default() -> Self {
        Self {
            crisp_ink_only: true,
        }
    }
}

/// Validated, zero-alloc immutable canonical-index photo backdrop for post-dither
/// compositing (`OD-35` / `OD-36`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OdlBackdrop<'a> {
    width: u16,
    height: u16,
    scheme: ColorScheme,
    canonical_pixels: &'a [u8],
}

impl<'a> OdlBackdrop<'a> {
    /// Validates a row-major canonical palette index slice (`width * height` bytes)
    /// where every pixel index is `< scheme.palette_len()`.
    pub fn new(
        width: u16,
        height: u16,
        scheme: ColorScheme,
        canonical_pixels: &'a [u8],
    ) -> Result<Self, OdlError> {
        if width == 0 || height == 0 {
            return Err(OdlError::ZeroDimension);
        }
        let expected = usize::from(width)
            .checked_mul(usize::from(height))
            .ok_or(OdlError::InvalidImageBuffer)?;
        if canonical_pixels.len() != expected {
            return Err(OdlError::InvalidBackdropLength {
                expected,
                actual: canonical_pixels.len(),
            });
        }
        let palette_len = scheme.palette_len();
        let mut i = 0usize;
        while i < canonical_pixels.len() {
            let idx = canonical_pixels[i];
            if idx >= palette_len {
                return Err(OdlError::InvalidBackdropIndex {
                    index: idx,
                    palette_len,
                });
            }
            i += 1;
        }
        Ok(Self {
            width,
            height,
            scheme,
            canonical_pixels,
        })
    }

    pub const fn width(&self) -> u16 {
        self.width
    }

    pub const fn height(&self) -> u16 {
        self.height
    }

    pub const fn scheme(&self) -> ColorScheme {
        self.scheme
    }

    pub const fn canonical_pixels(&self) -> &'a [u8] {
        self.canonical_pixels
    }

    #[inline]
    fn pixel_at(&self, x: u16, y: u16) -> u8 {
        self.canonical_pixels[usize::from(y) * usize::from(self.width) + usize::from(x)]
    }
}

/// Validated, zero-alloc post-dither overlay layer (`OD-35` / `OD-36`).
///
/// Composites crisp text, icons, badges, and shapes directly over a pre-dithered
/// photo without clearing or modifying untouched background pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OdlPostDitherOverlay<'a> {
    width: u16,
    height: u16,
    elements: &'a [OdlElement<'a>],
    limits: OdlRenderLimits,
    options: OdlOverlayOptions,
}

impl<'a> OdlPostDitherOverlay<'a> {
    /// Constructs a validated post-dither overlay with default limits and crisp-ink mode.
    pub fn new(width: u16, height: u16, elements: &'a [OdlElement<'a>]) -> Result<Self, OdlError> {
        Self::with_limits_and_options(
            width,
            height,
            elements,
            OdlRenderLimits::default(),
            OdlOverlayOptions::default(),
        )
    }

    /// Constructs a validated post-dither overlay with explicit hardening limits and ink options.
    pub fn with_limits_and_options(
        width: u16,
        height: u16,
        elements: &'a [OdlElement<'a>],
        limits: OdlRenderLimits,
        options: OdlOverlayOptions,
    ) -> Result<Self, OdlError> {
        if width == 0 || height == 0 {
            return Err(OdlError::ZeroDimension);
        }
        if width > limits.max_canvas_dim || height > limits.max_canvas_dim {
            return Err(OdlError::CanvasTooLarge {
                width,
                height,
                max: limits.max_canvas_dim,
            });
        }
        if elements.len() > limits.max_elements {
            return Err(OdlError::TooManyElements {
                count: elements.len(),
                max: limits.max_elements,
            });
        }
        Ok(Self {
            width,
            height,
            elements,
            limits,
            options,
        })
    }

    pub const fn width(&self) -> u16 {
        self.width
    }

    pub const fn height(&self) -> u16 {
        self.height
    }

    pub const fn elements(&self) -> &'a [OdlElement<'a>] {
        self.elements
    }

    pub const fn limits(&self) -> OdlRenderLimits {
        self.limits
    }

    pub const fn options(&self) -> OdlOverlayOptions {
        self.options
    }

    /// Composites overlay elements in-place onto a row-major canonical palette index
    /// buffer (`width * height` bytes), preserving every untouched photo pixel bit-for-bit.
    pub fn composite_onto_canonical(
        &self,
        scheme: ColorScheme,
        canonical_pixels: &mut [u8],
    ) -> Result<(), OdlError> {
        let expected = usize::from(self.width)
            .checked_mul(usize::from(self.height))
            .ok_or(OdlError::InvalidImageBuffer)?;
        if canonical_pixels.len() != expected {
            return Err(OdlError::InvalidBackdropLength {
                expected,
                actual: canonical_pixels.len(),
            });
        }

        struct CanonicalSink<'p> {
            pixels: &'p mut [u8],
            width: usize,
            scheme: ColorScheme,
            clip: DisplayRect,
            crisp_ink_only: bool,
        }
        impl OdlPixelSink for CanonicalSink<'_> {
            fn clip_bounds(&self) -> DisplayRect {
                self.clip
            }
            fn put_pixel(&mut self, x: u16, y: u16, color: OdlColor) {
                if let Some(idx) =
                    resolve_overlay_index(color, self.scheme, x, y, self.crisp_ink_only)
                {
                    self.put_indexed(x, y, idx);
                }
            }
            fn put_indexed(&mut self, x: u16, y: u16, palette_index: u8) {
                let max = self.scheme.palette_len();
                let clamped = if palette_index < max {
                    palette_index
                } else {
                    0
                };
                self.pixels[usize::from(y) * self.width + usize::from(x)] = clamped;
            }
        }

        let mut sink = CanonicalSink {
            pixels: canonical_pixels,
            width: usize::from(self.width),
            scheme,
            clip: self.full_clip(),
            crisp_ink_only: self.options.crisp_ink_only,
        };
        self.draw_all(&mut sink);
        Ok(())
    }

    /// Composites overlay elements directly onto an existing canonical-palette [`Framebuffer`]
    /// without clearing the underlying dithered photo.
    pub fn composite_onto_framebuffer(&self, fb: &mut Framebuffer<'_>) -> Result<(), OdlError> {
        if fb.width() != self.width || fb.height() != self.height {
            return Err(OdlError::DimensionsMismatch {
                expected_w: self.width,
                expected_h: self.height,
                actual_w: fb.width(),
                actual_h: fb.height(),
            });
        }

        struct FbOverlaySink<'a, 'b> {
            fb: &'a mut Framebuffer<'b>,
            clip: DisplayRect,
            crisp_ink_only: bool,
        }
        impl OdlPixelSink for FbOverlaySink<'_, '_> {
            fn clip_bounds(&self) -> DisplayRect {
                self.clip
            }
            fn put_pixel(&mut self, x: u16, y: u16, color: OdlColor) {
                if let Some(idx) =
                    resolve_overlay_index(color, self.fb.scheme(), x, y, self.crisp_ink_only)
                {
                    let _ = self.fb.set_pixel(x, y, idx);
                }
            }
            fn put_indexed(&mut self, x: u16, y: u16, palette_index: u8) {
                let max = self.fb.scheme().palette_len();
                let clamped = if palette_index < max {
                    palette_index
                } else {
                    0
                };
                let _ = self.fb.set_pixel(x, y, clamped);
            }
        }

        let mut sink = FbOverlaySink {
            fb,
            clip: self.full_clip(),
            crisp_ink_only: self.options.crisp_ink_only,
        };
        self.draw_all(&mut sink);
        Ok(())
    }

    /// Composites overlay elements directly onto an existing [`ColorProfile`]-backed
    /// [`Framebuffer`] (`raw_panel_codes` mode) without clearing the photo background.
    pub fn composite_onto_profile_framebuffer(
        &self,
        fb: &mut Framebuffer<'_>,
        profile: &ColorProfile<'_>,
    ) -> Result<(), OdlError> {
        if fb.width() != self.width || fb.height() != self.height {
            return Err(OdlError::DimensionsMismatch {
                expected_w: self.width,
                expected_h: self.height,
                actual_w: fb.width(),
                actual_h: fb.height(),
            });
        }
        let scheme = fb.scheme();

        struct ProfileOverlaySink<'a, 'b, 'p> {
            fb: &'a mut Framebuffer<'b>,
            profile: &'p ColorProfile<'p>,
            scheme: ColorScheme,
            clip: DisplayRect,
            crisp_ink_only: bool,
        }
        impl OdlPixelSink for ProfileOverlaySink<'_, '_, '_> {
            fn clip_bounds(&self) -> DisplayRect {
                self.clip
            }
            fn put_pixel(&mut self, x: u16, y: u16, color: OdlColor) {
                if let Some(idx) =
                    resolve_overlay_index(color, self.scheme, x, y, self.crisp_ink_only)
                {
                    self.put_indexed(x, y, idx);
                }
            }
            fn put_indexed(&mut self, x: u16, y: u16, palette_index: u8) {
                let max = self.scheme.palette_len();
                let clamped = if palette_index < max {
                    palette_index
                } else {
                    0
                };
                if let Ok(mut target) =
                    self.fb
                        .draw_profile_target(*self.profile, 0, |idx: Gray8| idx.into_storage())
                {
                    let _ = target.draw_iter([Pixel(
                        Point::new(i32::from(x), i32::from(y)),
                        Gray8::new(clamped),
                    )]);
                }
            }
        }

        let mut sink = ProfileOverlaySink {
            fb,
            profile,
            scheme,
            clip: self.full_clip(),
            crisp_ink_only: self.options.crisp_ink_only,
        };
        self.draw_all(&mut sink);
        Ok(())
    }

    /// Composites overlay elements onto an existing `RGBA8888` photo preview buffer
    /// (`width * height * 4` bytes) without altering untouched background pixels.
    ///
    /// When `custom_palette_srgb` is supplied (e.g. `od_photo::DisplayPalette::canonical_preview_srgb()`),
    /// overlay palette indices are rendered through the exact measured palette LUT so preview
    /// pixels match the sent frame identically.
    pub fn composite_onto_rgba8888(
        &self,
        scheme: ColorScheme,
        rgba: &mut [u8],
        custom_palette_srgb: Option<&[[u8; 3]]>,
    ) -> Result<(), OdlError> {
        let required = usize::from(self.width)
            .saturating_mul(usize::from(self.height))
            .saturating_mul(4);
        if rgba.len() < required {
            return Err(OdlError::BufferTooSmall {
                required,
                available: rgba.len(),
            });
        }

        struct RgbaOverlaySink<'a, 'l> {
            out: &'a mut [u8],
            width: usize,
            scheme: ColorScheme,
            clip: DisplayRect,
            crisp_ink_only: bool,
            custom_lut: Option<&'l [[u8; 3]]>,
        }
        impl OdlPixelSink for RgbaOverlaySink<'_, '_> {
            fn clip_bounds(&self) -> DisplayRect {
                self.clip
            }
            fn put_pixel(&mut self, x: u16, y: u16, color: OdlColor) {
                if let Some(idx) =
                    resolve_overlay_index(color, self.scheme, x, y, self.crisp_ink_only)
                {
                    self.put_indexed(x, y, idx);
                }
            }
            fn put_indexed(&mut self, x: u16, y: u16, palette_index: u8) {
                let max = self.scheme.palette_len();
                let clamped = if palette_index < max {
                    palette_index
                } else {
                    0
                };
                let pixel = palette_index_to_rgba_with_lut(self.scheme, clamped, self.custom_lut);
                let off = (usize::from(y) * self.width + usize::from(x)) * 4;
                if off + 4 <= self.out.len() {
                    self.out[off..off + 4].copy_from_slice(&pixel);
                }
            }
        }

        let mut sink = RgbaOverlaySink {
            out: rgba,
            width: usize::from(self.width),
            scheme,
            clip: self.full_clip(),
            crisp_ink_only: self.options.crisp_ink_only,
            custom_lut: custom_palette_srgb,
        };
        self.draw_all(&mut sink);
        Ok(())
    }

    /// Expands `backdrop` into `out` (`RGBA8888`) and composites this overlay on top.
    pub fn render_backdrop_with_overlay_rgba8888(
        &self,
        backdrop: &OdlBackdrop<'_>,
        custom_palette_srgb: Option<&[[u8; 3]]>,
        out: &mut [u8],
    ) -> Result<(), OdlError> {
        if backdrop.width != self.width || backdrop.height != self.height {
            return Err(OdlError::DimensionsMismatch {
                expected_w: self.width,
                expected_h: self.height,
                actual_w: backdrop.width,
                actual_h: backdrop.height,
            });
        }
        let required = usize::from(self.width)
            .saturating_mul(usize::from(self.height))
            .saturating_mul(4);
        if out.len() < required {
            return Err(OdlError::BufferTooSmall {
                required,
                available: out.len(),
            });
        }
        let mut i = 0usize;
        while i < backdrop.canonical_pixels.len() {
            let rgba = palette_index_to_rgba_with_lut(
                backdrop.scheme,
                backdrop.canonical_pixels[i],
                custom_palette_srgb,
            );
            let off = i * 4;
            out[off..off + 4].copy_from_slice(&rgba);
            i += 1;
        }
        self.composite_onto_rgba8888(backdrop.scheme, out, custom_palette_srgb)
    }

    /// Returns a zero-framebuffer streaming [`OdlPostDitherScanlineSource`] that pulls
    /// backdrop photo pixels directly from `backdrop` and composites crisp overlay
    /// elements per stripe with spatial bounding-box culling.
    pub fn stream_over_backdrop<'b>(
        &self,
        backdrop: OdlBackdrop<'b>,
    ) -> Result<OdlPostDitherScanlineSource<'a, 'b>, OdlError> {
        if backdrop.width != self.width || backdrop.height != self.height {
            return Err(OdlError::DimensionsMismatch {
                expected_w: self.width,
                expected_h: self.height,
                actual_w: backdrop.width,
                actual_h: backdrop.height,
            });
        }
        Ok(OdlPostDitherScanlineSource {
            backdrop,
            elements: self.elements,
            limits: self.limits,
            options: self.options,
            culled_elements: 0,
            drawn_elements: 0,
        })
    }

    /// Computes one `alignment`-aligned dirty [`DisplayRect`] covering every overlay
    /// element that changed between `self` and `next` over an unchanged photo backdrop.
    pub fn dirty_regions(
        &self,
        next: &OdlPostDitherOverlay<'_>,
        alignment: u16,
    ) -> Result<Option<DisplayRect>, UpdatePlanError> {
        if alignment == 0 {
            return Err(UpdatePlanError::InvalidAlignment);
        }
        if self.width != next.width
            || self.height != next.height
            || self.options != next.options
            || self.limits != next.limits
        {
            let full = DisplayRect {
                x: 0,
                y: 0,
                w: next.width,
                h: next.height,
            };
            return DisplayRect::enclosing_aligned(&[full], alignment, next.width, next.height);
        }

        let mut dirty_union: Option<DisplayRect> = None;
        let max_len = self.elements.len().max(next.elements.len());
        let mut auto_prev = 0i32;
        let mut auto_next = 0i32;
        let mut i = 0usize;
        while i < max_len {
            let prev_el = self.elements.get(i);
            let next_el = next.elements.get(i);
            let prev_res = prev_el
                .map(|e| resolve_element(e, self.width, self.height, auto_prev, self.limits));
            let next_res = next_el
                .map(|e| resolve_element(e, next.width, next.height, auto_next, next.limits));
            if let Some(r) = prev_res {
                auto_prev = r.next_cursor_y;
            }
            if let Some(r) = next_res {
                auto_next = r.next_cursor_y;
            }
            if prev_el != next_el || prev_res != next_res {
                if let Some(b) = prev_res.and_then(|r| r.bounds) {
                    dirty_union = Some(union_rect(dirty_union, b));
                }
                if let Some(b) = next_res.and_then(|r| r.bounds) {
                    dirty_union = Some(union_rect(dirty_union, b));
                }
            }
            i += 1;
        }

        let Some(raw_rect) = dirty_union else {
            return Ok(None);
        };
        DisplayRect::enclosing_aligned(&[raw_rect], alignment, next.width, next.height)
    }

    const fn full_clip(&self) -> DisplayRect {
        DisplayRect {
            x: 0,
            y: 0,
            w: self.width,
            h: self.height,
        }
    }

    fn draw_all<S: OdlPixelSink>(&self, sink: &mut S) {
        let mut auto_y = 0i32;
        let mut i = 0usize;
        while i < self.elements.len() {
            let res = resolve_element(
                &self.elements[i],
                self.width,
                self.height,
                auto_y,
                self.limits,
            );
            if res.bounds.is_some() {
                draw_element(
                    sink,
                    &self.elements[i],
                    self.width,
                    self.height,
                    auto_y,
                    self.limits,
                );
            }
            auto_y = res.next_cursor_y;
            i += 1;
        }
    }
}

/// Zero-framebuffer streaming [`ScanlineSource`] compositing crisp ODL overlays
/// directly over a pre-dithered [`OdlBackdrop`].
pub struct OdlPostDitherScanlineSource<'a, 'b> {
    backdrop: OdlBackdrop<'b>,
    elements: &'a [OdlElement<'a>],
    limits: OdlRenderLimits,
    options: OdlOverlayOptions,
    culled_elements: usize,
    drawn_elements: usize,
}

impl OdlPostDitherScanlineSource<'_, '_> {
    pub const fn culled_elements(&self) -> usize {
        self.culled_elements
    }

    pub const fn drawn_elements(&self) -> usize {
        self.drawn_elements
    }
}

impl ScanlineSource for OdlPostDitherScanlineSource<'_, '_> {
    type Error = Infallible;

    fn render_block(
        &mut self,
        plan: &ScanlinePlan,
        request: ScanlineRequest,
        pixels: &mut [u8],
    ) -> Result<(), Self::Error> {
        let scheme = plan.scheme();
        let white = scheme.white_index();
        let max_palette = scheme.palette_len();
        let mut min_x = u16::MAX;
        let mut min_y = u16::MAX;
        let mut max_x = 0u16;
        let mut max_y = 0u16;
        let mut has_panel_pixel = false;

        let mut idx = 0usize;
        while idx < pixels.len() {
            if let Some(cell) = request.source_cell(plan, idx) {
                if cell.inside_panel
                    && cell.x < usize::from(self.backdrop.width)
                    && cell.y < usize::from(self.backdrop.height)
                {
                    let cx = cell.x as u16;
                    let cy = cell.y as u16;
                    let bg_idx = self.backdrop.pixel_at(cx, cy);
                    pixels[idx] = if bg_idx < max_palette { bg_idx } else { 0 };
                    if cx < min_x {
                        min_x = cx;
                    }
                    if cy < min_y {
                        min_y = cy;
                    }
                    if cx > max_x {
                        max_x = cx;
                    }
                    if cy > max_y {
                        max_y = cy;
                    }
                    has_panel_pixel = true;
                } else {
                    pixels[idx] = white;
                }
            } else {
                pixels[idx] = white;
            }
            idx += 1;
        }

        if !has_panel_pixel {
            return Ok(());
        }

        let block_bounds = DisplayRect {
            x: min_x,
            y: min_y,
            w: (max_x - min_x).saturating_add(1),
            h: (max_y - min_y).saturating_add(1),
        };

        struct BlockOverlaySink<'p, 'pl> {
            plan: &'pl ScanlinePlan,
            request: ScanlineRequest,
            pixels: &'p mut [u8],
            clip: DisplayRect,
            crisp_ink_only: bool,
        }

        impl OdlPixelSink for BlockOverlaySink<'_, '_> {
            fn clip_bounds(&self) -> DisplayRect {
                self.clip
            }
            fn put_pixel(&mut self, x: u16, y: u16, color: OdlColor) {
                if let Some(idx) =
                    resolve_overlay_index(color, self.plan.scheme(), x, y, self.crisp_ink_only)
                {
                    self.put_indexed(x, y, idx);
                }
            }
            fn put_indexed(&mut self, x: u16, y: u16, palette_index: u8) {
                let max = self.plan.scheme().palette_len();
                let clamped = if palette_index < max {
                    palette_index
                } else {
                    0
                };
                let mut i = 0usize;
                while i < self.pixels.len() {
                    if let Some(cell) = self.request.source_cell(self.plan, i) {
                        if cell.inside_panel && cell.x == usize::from(x) && cell.y == usize::from(y)
                        {
                            self.pixels[i] = clamped;
                        }
                    }
                    i += 1;
                }
            }
        }

        let mut sink = BlockOverlaySink {
            plan,
            request,
            pixels,
            clip: block_bounds,
            crisp_ink_only: self.options.crisp_ink_only,
        };

        let mut auto_y = 0i32;
        let mut elem_idx = 0usize;
        while elem_idx < self.elements.len() {
            let res = resolve_element(
                &self.elements[elem_idx],
                self.backdrop.width,
                self.backdrop.height,
                auto_y,
                self.limits,
            );
            if let Some(eb) = res.bounds {
                if rects_intersect(eb, block_bounds) {
                    draw_element(
                        &mut sink,
                        &self.elements[elem_idx],
                        self.backdrop.width,
                        self.backdrop.height,
                        auto_y,
                        self.limits,
                    );
                    self.drawn_elements = self.drawn_elements.saturating_add(1);
                } else {
                    self.culled_elements = self.culled_elements.saturating_add(1);
                }
            } else {
                self.culled_elements = self.culled_elements.saturating_add(1);
            }
            auto_y = res.next_cursor_y;
            elem_idx += 1;
        }

        Ok(())
    }
}

#[inline]
const fn resolve_overlay_index(
    color: OdlColor,
    scheme: ColorScheme,
    x: u16,
    y: u16,
    crisp_ink_only: bool,
) -> Option<u8> {
    if crisp_ink_only {
        color.to_crisp_palette_index(scheme)
    } else {
        color.to_palette_index(scheme, x, y)
    }
}

#[inline]
const fn palette_index_to_rgba_with_lut(
    scheme: ColorScheme,
    index: u8,
    custom_lut: Option<&[[u8; 3]]>,
) -> [u8; 4] {
    if let Some(lut) = custom_lut {
        let i = index as usize;
        if i < lut.len() {
            let [r, g, b] = lut[i];
            return [r, g, b, 0xFF];
        }
    }
    OdlColor::palette_index_to_rgba(scheme, index)
}
