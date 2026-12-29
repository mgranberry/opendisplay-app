//! Lean, `no_std`, zero-alloc OpenDisplay Language (ODL) renderer built on
//! `embedded-graphics-core` and `od-imaging`'s streaming scanline pipeline.
//!
//! Renders one canonical [`OdlScene`] through:
//! 1. [`OdlScanlineSource`] — zero-framebuffer streaming [`ScanlineSource`](crate::ScanlineSource)
//!    with per-stripe bounding-box spatial culling across all [`FrameLayout`](crate::FrameLayout)
//!    quirks (`FRAME_SPLIT_HALVES`, `COLUMN_MAJOR`, `MIRROR_X/Y`, `ROW_ORDER_FOLD`,
//!    `ROW_ORDER_INTERLEAVE`, `plane_invert`, and `ColorProfile` raw codes);
//! 2. [`OdlScene::render_to_framebuffer`] / [`OdlScene::render_to_profile_framebuffer`] —
//!    full-framebuffer rendering;
//! 3. [`OdlScene::render_to_rgba8888`] — crisp `RGBA8888` WYSIWYG preview output;
//! 4. [`OdlScene::dirty_regions`] — `alignment`-aligned partial-update diffing between two
//!    scene revisions.

pub mod color;
pub mod composite;
pub mod coords;
mod draw_media;
mod draw_qr;
mod draw_shapes;
mod draw_text;
pub mod font;
pub mod render;
pub mod types;

pub use color::OdlColor;
pub use composite::{
    OdlBackdrop, OdlOverlayOptions, OdlPostDitherOverlay, OdlPostDitherScanlineSource,
};
pub use coords::{clip_rect, rects_intersect, OdlAnchor, OdlCoord};
pub use render::{draw_scene_to_target, OdlPixelColor, OdlScanlineSource};
pub use types::{
    OdlBuiltinIcon, OdlCircle, OdlElement, OdlError, OdlIcon, OdlIconSource, OdlImage,
    OdlImageFormat, OdlLine, OdlMultiline, OdlPlot, OdlPlotStyle, OdlProgressBar,
    OdlProgressDirection, OdlQrCode, OdlQrEcc, OdlRect, OdlRenderLimits, OdlText,
};

use crate::framebuffer::Framebuffer;
use crate::odl::render::{
    render_scene_to_framebuffer, render_scene_to_profile_framebuffer, render_scene_to_rgba8888,
    resolve_element,
};
use crate::profile::ColorProfile;
use crate::scheme::ColorScheme;
use crate::update::UpdatePlanError;
use crate::DisplayRect;

/// Validated, zero-alloc ODL scene referencing caller-owned [`OdlElement`]s.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OdlScene<'a> {
    width: u16,
    height: u16,
    background: OdlColor,
    elements: &'a [OdlElement<'a>],
    limits: OdlRenderLimits,
}

impl<'a> OdlScene<'a> {
    /// Constructs a validated ODL scene with default hardening limits.
    pub fn new(
        width: u16,
        height: u16,
        background: OdlColor,
        elements: &'a [OdlElement<'a>],
    ) -> Result<Self, OdlError> {
        Self::with_limits(
            width,
            height,
            background,
            elements,
            OdlRenderLimits::default(),
        )
    }

    /// Constructs a validated ODL scene with explicit hardening limits.
    pub fn with_limits(
        width: u16,
        height: u16,
        background: OdlColor,
        elements: &'a [OdlElement<'a>],
        limits: OdlRenderLimits,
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
            background,
            elements,
            limits,
        })
    }

    pub const fn width(&self) -> u16 {
        self.width
    }

    pub const fn height(&self) -> u16 {
        self.height
    }

    pub const fn background(&self) -> OdlColor {
        self.background
    }

    pub const fn elements(&self) -> &'a [OdlElement<'a>] {
        self.elements
    }

    pub const fn limits(&self) -> OdlRenderLimits {
        self.limits
    }

    /// Returns a zero-framebuffer streaming [`OdlScanlineSource`] for this scene.
    pub const fn scanline_source(&self) -> OdlScanlineSource<'a> {
        OdlScanlineSource::new(
            self.width,
            self.height,
            self.background,
            self.elements,
            self.limits,
        )
    }

    /// Renders this scene into a canonical-palette [`Framebuffer`].
    pub fn render_to_framebuffer(&self, fb: &mut Framebuffer<'_>) -> Result<(), OdlError> {
        render_scene_to_framebuffer(
            self.width,
            self.height,
            self.background,
            self.elements,
            self.limits,
            fb,
        )
    }

    /// Renders this scene into a [`ColorProfile`]-backed [`Framebuffer`].
    pub fn render_to_profile_framebuffer(
        &self,
        fb: &mut Framebuffer<'_>,
        profile: &ColorProfile<'_>,
    ) -> Result<(), OdlError> {
        render_scene_to_profile_framebuffer(
            self.width,
            self.height,
            self.background,
            self.elements,
            self.limits,
            fb,
            profile,
        )
    }

    /// Renders this scene into an `RGBA8888` WYSIWYG preview buffer (`width * height * 4` bytes).
    pub fn render_to_rgba8888(&self, scheme: ColorScheme, out: &mut [u8]) -> Result<(), OdlError> {
        render_scene_to_rgba8888(
            self.width,
            self.height,
            scheme,
            self.background,
            self.elements,
            self.limits,
            out,
        )
    }

    /// Computes one `alignment`-aligned dirty [`DisplayRect`] covering every element that
    /// changed between `self` (previous revision) and `next` (new revision).
    ///
    /// Returns `Ok(None)` when both scenes are identical, or the full canvas rect when the
    /// background color changed.
    pub fn dirty_regions(
        &self,
        next: &OdlScene<'_>,
        alignment: u16,
    ) -> Result<Option<DisplayRect>, UpdatePlanError> {
        if alignment == 0 {
            return Err(UpdatePlanError::InvalidAlignment);
        }
        if self.width != next.width
            || self.height != next.height
            || self.background != next.background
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
}

pub(crate) const fn union_rect(acc: Option<DisplayRect>, r: DisplayRect) -> DisplayRect {
    let Some(a) = acc else {
        return r;
    };
    let min_x = if a.x < r.x { a.x } else { r.x };
    let min_y = if a.y < r.y { a.y } else { r.y };
    let max_x = if a.x_end() > r.x_end() {
        a.x_end()
    } else {
        r.x_end()
    };
    let max_y = if a.y_end() > r.y_end() {
        a.y_end()
    } else {
        r.y_end()
    };
    DisplayRect {
        x: min_x,
        y: min_y,
        w: (max_x - min_x as u32) as u16,
        h: (max_y - min_y as u32) as u16,
    }
}
