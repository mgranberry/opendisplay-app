//! Streaming, framebuffer, and RGBA8888 rendering backends for ODL scenes.

use core::convert::Infallible;

use embedded_graphics_core::{
    geometry::{OriginDimensions, Size},
    pixelcolor::PixelColor,
    prelude::{DrawTarget, Point},
    Pixel,
};

use crate::framebuffer::Framebuffer;
use crate::odl::color::OdlColor;
use crate::odl::coords::{clip_rect, rects_intersect};
use crate::odl::draw_media::{draw_icon, draw_image};
use crate::odl::draw_qr::draw_qrcode;
use crate::odl::draw_shapes::{draw_circle, draw_line, draw_plot, draw_progress_bar, draw_rect};
use crate::odl::draw_text::{draw_multiline, draw_text, measure_multiline, measure_text_line};
use crate::odl::types::{OdlElement, OdlError, OdlIconSource, OdlRenderLimits};
use crate::profile::ColorProfile;
use crate::scanline::{ScanlinePlan, ScanlineRequest, ScanlineSource};
use crate::scheme::ColorScheme;
use crate::DisplayRect;

/// Pixel color wrapper implementing `embedded_graphics_core::pixelcolor::PixelColor`
/// for ODL rendering over any `DrawTarget<Color = OdlPixelColor>`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OdlPixelColor(pub OdlColor);

impl PixelColor for OdlPixelColor {
    type Raw = ();
}

/// Resolved element geometry with its clipped canvas bounding box and next auto-flow `y`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ResolvedElement {
    pub bounds: Option<DisplayRect>,
    pub origin_y: i32,
    pub next_cursor_y: i32,
}

/// Internal pixel sink abstraction shared by full-framebuffer, streaming scanline,
/// and RGBA8888 preview renderers.
pub(crate) trait OdlPixelSink {
    fn clip_bounds(&self) -> DisplayRect;
    fn put_pixel(&mut self, x: u16, y: u16, color: OdlColor);
    fn put_indexed(&mut self, x: u16, y: u16, palette_index: u8);
}

#[inline]
pub(crate) fn put_clipped<S: OdlPixelSink>(sink: &mut S, x: i32, y: i32, color: OdlColor) {
    if color == OdlColor::Transparent || x < 0 || y < 0 {
        return;
    }
    let (ux, uy) = (x as u16, y as u16);
    if sink.clip_bounds().contains(ux, uy) {
        sink.put_pixel(ux, uy, color);
    }
}

/// `embedded-graphics-core` `DrawTarget` adapter over any [`OdlPixelSink`].
struct SinkDrawTarget<'a, S: OdlPixelSink> {
    sink: &'a mut S,
    width: u16,
    height: u16,
}

impl<S: OdlPixelSink> OriginDimensions for SinkDrawTarget<'_, S> {
    fn size(&self) -> Size {
        Size::new(u32::from(self.width), u32::from(self.height))
    }
}

impl<S: OdlPixelSink> DrawTarget for SinkDrawTarget<'_, S> {
    type Color = OdlPixelColor;
    type Error = Infallible;

    fn draw_iter<I>(&mut self, pixels: I) -> Result<(), Self::Error>
    where
        I: IntoIterator<Item = Pixel<Self::Color>>,
    {
        let clip = self.sink.clip_bounds();
        for Pixel(Point { x, y }, OdlPixelColor(color)) in pixels {
            if x < 0 || y < 0 {
                continue;
            }
            let (ux, uy) = (x as u16, y as u16);
            if clip.contains(ux, uy) {
                self.sink.put_pixel(ux, uy, color);
            }
        }
        Ok(())
    }
}

/// Computes the conservative clipped bounding box and auto-flow advance for `element`.
pub(crate) fn resolve_element(
    element: &OdlElement<'_>,
    canvas_w: u16,
    canvas_h: u16,
    auto_y: i32,
    limits: OdlRenderLimits,
) -> ResolvedElement {
    match *element {
        OdlElement::Text(t) => {
            let scale = t.scale.max(1) as i32;
            let x = t.x.resolve(canvas_w, 0);
            let y = t.y.resolve(canvas_h, auto_y);
            let (w, h) = measure_text_line(t.text, scale, t.max_width, limits.max_text_bytes);
            let (ox, oy) = t.anchor.resolve_origin(x, y, w, h);
            let bounds = clip_rect(
                ox,
                oy,
                ox.saturating_add(w),
                oy.saturating_add(h),
                canvas_w,
                canvas_h,
            );
            ResolvedElement {
                bounds,
                origin_y: oy,
                next_cursor_y: oy.saturating_add(h).saturating_add(t.y_padding),
            }
        }
        OdlElement::Multiline(m) => {
            let scale = m.scale.max(1) as i32;
            let x = m.x.resolve(canvas_w, 0);
            let y = m.y.resolve(canvas_h, auto_y);
            let max_lines = m
                .max_lines
                .map(|v| (v as usize).min(limits.max_multiline_lines))
                .unwrap_or(limits.max_multiline_lines)
                .max(1);
            let (w, h) = measure_multiline(
                m.text,
                scale,
                m.max_width,
                m.line_spacing as i32,
                max_lines,
                limits.max_text_bytes,
            );
            let (ox, oy) = m.anchor.resolve_origin(x, y, w, h);
            let bounds = clip_rect(
                ox,
                oy,
                ox.saturating_add(w),
                oy.saturating_add(h),
                canvas_w,
                canvas_h,
            );
            ResolvedElement {
                bounds,
                origin_y: oy,
                next_cursor_y: oy.saturating_add(h).saturating_add(m.y_padding),
            }
        }
        OdlElement::Rectangle(r) => {
            let x0 = r.x_start.resolve(canvas_w, 0);
            let y0 = r.y_start.resolve(canvas_h, auto_y);
            let x1 = r.x_end.resolve(canvas_w, 0);
            let y1 = r.y_end.resolve(canvas_h, auto_y);
            let bounds = clip_rect(x0, y0, x1, y1, canvas_w, canvas_h);
            ResolvedElement {
                bounds,
                origin_y: y0,
                next_cursor_y: y1.max(y0).saturating_add(r.y_padding),
            }
        }
        OdlElement::Line(l) => {
            let x0 = l.x_start.resolve(canvas_w, 0);
            let y0 = l.y_start.resolve(canvas_h, auto_y);
            let x1 = l.x_end.resolve(canvas_w, 0);
            let y1 = l.y_end.resolve(canvas_h, auto_y);
            let pad = (l.width.max(1).min(limits.max_stroke_width) as i32) / 2 + 1;
            let min_x = x0.min(x1).saturating_sub(pad);
            let min_y = y0.min(y1).saturating_sub(pad);
            let max_x = x0.max(x1).saturating_add(pad).saturating_add(1);
            let max_y = y0.max(y1).saturating_add(pad).saturating_add(1);
            let bounds = clip_rect(min_x, min_y, max_x, max_y, canvas_w, canvas_h);
            ResolvedElement {
                bounds,
                origin_y: min_y,
                next_cursor_y: max_y.saturating_add(l.y_padding),
            }
        }
        OdlElement::Circle(c) => {
            let cx = c.x.resolve(canvas_w, 0);
            let cy = c.y.resolve(canvas_h, auto_y);
            let r = c.radius as i32;
            let bounds = clip_rect(
                cx.saturating_sub(r),
                cy.saturating_sub(r),
                cx.saturating_add(r).saturating_add(1),
                cy.saturating_add(r).saturating_add(1),
                canvas_w,
                canvas_h,
            );
            ResolvedElement {
                bounds,
                origin_y: cy.saturating_sub(r),
                next_cursor_y: cy
                    .saturating_add(r)
                    .saturating_add(1)
                    .saturating_add(c.y_padding),
            }
        }
        OdlElement::ProgressBar(p) => {
            let x0 = p.x_start.resolve(canvas_w, 0);
            let y0 = p.y_start.resolve(canvas_h, auto_y);
            let x1 = p.x_end.resolve(canvas_w, 0);
            let y1 = p.y_end.resolve(canvas_h, auto_y);
            if x1 <= x0 || y1 <= y0 {
                return ResolvedElement {
                    bounds: None,
                    origin_y: y0,
                    next_cursor_y: y1.max(y0).saturating_add(p.y_padding),
                };
            }
            // A centered percentage can extend past a narrow or short bar.
            let (pad_x, pad_y) = if p.show_percentage {
                let (w, h) = measure_text_line("100%", 1, None, 4);
                (
                    (w - x1.saturating_sub(x0) + 1).max(0) / 2,
                    (h - y1.saturating_sub(y0) + 1).max(0) / 2,
                )
            } else {
                (0, 0)
            };
            let bounds = clip_rect(
                x0.saturating_sub(pad_x),
                y0.saturating_sub(pad_y),
                x1.saturating_add(pad_x),
                y1.saturating_add(pad_y),
                canvas_w,
                canvas_h,
            );
            ResolvedElement {
                bounds,
                origin_y: y0,
                next_cursor_y: y1.max(y0).saturating_add(p.y_padding),
            }
        }
        OdlElement::Icon(ic) => {
            let scale = ic.scale.max(1) as i32;
            let (raw_w, raw_h) = match ic.source {
                OdlIconSource::Builtin(_) => (8i32, 8i32),
                OdlIconSource::Mask1Bpp { width, height, .. } => (width as i32, height as i32),
            };
            let w = raw_w.saturating_mul(scale);
            let h = raw_h.saturating_mul(scale);
            let x = ic.x.resolve(canvas_w, 0);
            let y = ic.y.resolve(canvas_h, auto_y);
            let (ox, oy) = ic.anchor.resolve_origin(x, y, w, h);
            let bounds = clip_rect(
                ox,
                oy,
                ox.saturating_add(w),
                oy.saturating_add(h),
                canvas_w,
                canvas_h,
            );
            ResolvedElement {
                bounds,
                origin_y: oy,
                next_cursor_y: oy.saturating_add(h).saturating_add(ic.y_padding),
            }
        }
        OdlElement::Image(img) => {
            let w = img.width as i32;
            let h = img.height as i32;
            let x = img.x.resolve(canvas_w, 0);
            let y = img.y.resolve(canvas_h, auto_y);
            let (ox, oy) = img.anchor.resolve_origin(x, y, w, h);
            let bounds = clip_rect(
                ox,
                oy,
                ox.saturating_add(w),
                oy.saturating_add(h),
                canvas_w,
                canvas_h,
            );
            ResolvedElement {
                bounds,
                origin_y: oy,
                next_cursor_y: oy.saturating_add(h).saturating_add(img.y_padding),
            }
        }
        OdlElement::Plot(pl) => {
            let x0 = pl.x_start.resolve(canvas_w, 0);
            let y0 = pl.y_start.resolve(canvas_h, auto_y);
            let x1 = pl.x_end.resolve(canvas_w, 0);
            let y1 = pl.y_end.resolve(canvas_h, auto_y);
            if x1 <= x0 || y1 <= y0 {
                return ResolvedElement {
                    bounds: None,
                    origin_y: y0,
                    next_cursor_y: y1.max(y0).saturating_add(pl.y_padding),
                };
            }
            let pad = match pl.style {
                crate::odl::OdlPlotStyle::Line => {
                    i32::from(pl.line_width.max(1).min(limits.max_stroke_width)) / 2
                }
                crate::odl::OdlPlotStyle::Bar => 0,
            };
            let bounds = clip_rect(
                x0.saturating_sub(pad),
                y0.saturating_sub(pad),
                x1.saturating_add(pad),
                y1.saturating_add(pad),
                canvas_w,
                canvas_h,
            );
            ResolvedElement {
                bounds,
                origin_y: y0,
                next_cursor_y: y1.max(y0).saturating_add(pl.y_padding),
            }
        }
        OdlElement::QrCode(qr) => {
            let side = i32::from(qr.box_size);
            let x = qr.x.resolve(canvas_w, 0);
            let y = qr.y.resolve(canvas_h, auto_y);
            let (ox, oy) = qr.anchor.resolve_origin(x, y, side, side);
            let bounds = if side > 0 {
                clip_rect(
                    ox,
                    oy,
                    ox.saturating_add(side),
                    oy.saturating_add(side),
                    canvas_w,
                    canvas_h,
                )
            } else {
                None
            };
            ResolvedElement {
                bounds,
                origin_y: oy,
                next_cursor_y: oy.saturating_add(side).saturating_add(qr.y_padding),
            }
        }
    }
}

/// Draws a single ODL element into `sink` (which clips to `sink.clip_bounds()`).
pub(crate) fn draw_element<S: OdlPixelSink>(
    sink: &mut S,
    element: &OdlElement<'_>,
    canvas_w: u16,
    canvas_h: u16,
    auto_y: i32,
    limits: OdlRenderLimits,
) {
    match *element {
        OdlElement::Text(t) => draw_text(sink, t, canvas_w, canvas_h, auto_y, limits),
        OdlElement::Multiline(m) => draw_multiline(sink, m, canvas_w, canvas_h, auto_y, limits),
        OdlElement::Rectangle(r) => draw_rect(sink, r, canvas_w, canvas_h, auto_y, limits),
        OdlElement::Line(l) => draw_line(sink, l, canvas_w, canvas_h, auto_y, limits),
        OdlElement::Circle(c) => draw_circle(sink, c, canvas_w, canvas_h, auto_y, limits),
        OdlElement::ProgressBar(p) => {
            draw_progress_bar(sink, p, canvas_w, canvas_h, auto_y, limits)
        }
        OdlElement::Icon(ic) => draw_icon(sink, ic, canvas_w, canvas_h, auto_y),
        OdlElement::Image(img) => draw_image(sink, img, canvas_w, canvas_h, auto_y),
        OdlElement::Plot(pl) => draw_plot(sink, pl, canvas_w, canvas_h, auto_y, limits),
        OdlElement::QrCode(qr) => draw_qrcode(sink, qr, canvas_w, canvas_h, auto_y, limits),
    }
}

/// Renders `elements` into a `Framebuffer` (canonical palette index mode).
pub(crate) fn render_scene_to_framebuffer(
    width: u16,
    height: u16,
    background: OdlColor,
    elements: &[OdlElement<'_>],
    limits: OdlRenderLimits,
    fb: &mut Framebuffer<'_>,
) -> Result<(), OdlError> {
    if fb.width() != width || fb.height() != height {
        return Err(OdlError::DimensionsMismatch {
            expected_w: width,
            expected_h: height,
            actual_w: fb.width(),
            actual_h: fb.height(),
        });
    }
    let scheme = fb.scheme();
    let clip = DisplayRect {
        x: 0,
        y: 0,
        w: width,
        h: height,
    };
    let mut y = 0u16;
    while y < height {
        let mut x = 0u16;
        while x < width {
            if let Some(idx) = background.to_palette_index(scheme, x, y) {
                let _ = fb.set_pixel(x, y, idx);
            }
            x += 1;
        }
        y += 1;
    }

    struct FbSink<'a, 'b> {
        fb: &'a mut Framebuffer<'b>,
        clip: DisplayRect,
    }
    impl OdlPixelSink for FbSink<'_, '_> {
        fn clip_bounds(&self) -> DisplayRect {
            self.clip
        }
        fn put_pixel(&mut self, x: u16, y: u16, color: OdlColor) {
            if let Some(idx) = color.to_palette_index(self.fb.scheme(), x, y) {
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

    let mut sink = FbSink { fb, clip };
    let mut auto_y = 0i32;
    let mut i = 0usize;
    while i < elements.len() {
        let res = resolve_element(&elements[i], width, height, auto_y, limits);
        if res.bounds.is_some() {
            draw_element(&mut sink, &elements[i], width, height, auto_y, limits);
        }
        auto_y = res.next_cursor_y;
        i += 1;
    }
    Ok(())
}

/// Renders `elements` into a `ColorProfile`-backed `Framebuffer` (`raw_panel_codes` mode).
pub(crate) fn render_scene_to_profile_framebuffer(
    width: u16,
    height: u16,
    background: OdlColor,
    elements: &[OdlElement<'_>],
    limits: OdlRenderLimits,
    fb: &mut Framebuffer<'_>,
    profile: &ColorProfile<'_>,
) -> Result<(), OdlError> {
    if fb.width() != width || fb.height() != height {
        return Err(OdlError::DimensionsMismatch {
            expected_w: width,
            expected_h: height,
            actual_w: fb.width(),
            actual_h: fb.height(),
        });
    }
    let scheme = fb.scheme();
    let clip = DisplayRect {
        x: 0,
        y: 0,
        w: width,
        h: height,
    };

    struct ProfileFbSink<'a, 'b, 'p> {
        fb: &'a mut Framebuffer<'b>,
        profile: &'p ColorProfile<'p>,
        scheme: ColorScheme,
        clip: DisplayRect,
    }
    impl OdlPixelSink for ProfileFbSink<'_, '_, '_> {
        fn clip_bounds(&self) -> DisplayRect {
            self.clip
        }
        fn put_pixel(&mut self, x: u16, y: u16, color: OdlColor) {
            if let Some(idx) = color.to_palette_index(self.scheme, x, y) {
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
            if let Ok(mut target) = self.fb.draw_profile_target(
                *self.profile,
                0,
                |idx: embedded_graphics_core::pixelcolor::Gray8| {
                    embedded_graphics_core::pixelcolor::IntoStorage::into_storage(idx)
                },
            ) {
                let _ = target.draw_iter([Pixel(
                    Point::new(i32::from(x), i32::from(y)),
                    embedded_graphics_core::pixelcolor::Gray8::new(clamped),
                )]);
            }
        }
    }

    let mut sink = ProfileFbSink {
        fb,
        profile,
        scheme,
        clip,
    };
    let mut y = 0u16;
    while y < height {
        let mut x = 0u16;
        while x < width {
            sink.put_pixel(x, y, background);
            x += 1;
        }
        y += 1;
    }
    let mut auto_y = 0i32;
    let mut i = 0usize;
    while i < elements.len() {
        let res = resolve_element(&elements[i], width, height, auto_y, limits);
        if res.bounds.is_some() {
            draw_element(&mut sink, &elements[i], width, height, auto_y, limits);
        }
        auto_y = res.next_cursor_y;
        i += 1;
    }
    Ok(())
}

/// Renders `elements` into an `RGBA8888` WYSIWYG preview buffer (`width * height * 4` bytes).
pub(crate) fn render_scene_to_rgba8888(
    width: u16,
    height: u16,
    scheme: ColorScheme,
    background: OdlColor,
    elements: &[OdlElement<'_>],
    limits: OdlRenderLimits,
    out: &mut [u8],
) -> Result<(), OdlError> {
    let required = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    if out.len() < required {
        return Err(OdlError::BufferTooSmall {
            required,
            available: out.len(),
        });
    }
    let clip = DisplayRect {
        x: 0,
        y: 0,
        w: width,
        h: height,
    };
    let mut y = 0u16;
    while y < height {
        let mut x = 0u16;
        while x < width {
            let idx = background
                .to_palette_index(scheme, x, y)
                .unwrap_or_else(|| scheme.white_index());
            let rgba = OdlColor::palette_index_to_rgba(scheme, idx);
            let off = ((y as usize) * (width as usize) + (x as usize)) * 4;
            out[off..off + 4].copy_from_slice(&rgba);
            x += 1;
        }
        y += 1;
    }

    struct RgbaSink<'a> {
        out: &'a mut [u8],
        width: usize,
        scheme: ColorScheme,
        clip: DisplayRect,
    }
    impl OdlPixelSink for RgbaSink<'_> {
        fn clip_bounds(&self) -> DisplayRect {
            self.clip
        }
        fn put_pixel(&mut self, x: u16, y: u16, color: OdlColor) {
            if let Some(idx) = color.to_palette_index(self.scheme, x, y) {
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
            let rgba = OdlColor::palette_index_to_rgba(self.scheme, clamped);
            let off = ((y as usize) * self.width + (x as usize)) * 4;
            if off + 4 <= self.out.len() {
                self.out[off..off + 4].copy_from_slice(&rgba);
            }
        }
    }

    let mut sink = RgbaSink {
        out,
        width: width as usize,
        scheme,
        clip,
    };
    let mut auto_y = 0i32;
    let mut i = 0usize;
    while i < elements.len() {
        let res = resolve_element(&elements[i], width, height, auto_y, limits);
        if res.bounds.is_some() {
            draw_element(&mut sink, &elements[i], width, height, auto_y, limits);
        }
        auto_y = res.next_cursor_y;
        i += 1;
    }
    Ok(())
}

/// Zero-framebuffer streaming `ScanlineSource` for an [`OdlScene`](crate::odl::OdlScene).
pub struct OdlScanlineSource<'a> {
    width: u16,
    height: u16,
    background: OdlColor,
    elements: &'a [OdlElement<'a>],
    limits: OdlRenderLimits,
    culled_elements: usize,
    drawn_elements: usize,
}

impl<'a> OdlScanlineSource<'a> {
    pub(crate) const fn new(
        width: u16,
        height: u16,
        background: OdlColor,
        elements: &'a [OdlElement<'a>],
        limits: OdlRenderLimits,
    ) -> Self {
        Self {
            width,
            height,
            background,
            elements,
            limits,
            culled_elements: 0,
            drawn_elements: 0,
        }
    }

    pub const fn culled_elements(&self) -> usize {
        self.culled_elements
    }

    pub const fn drawn_elements(&self) -> usize {
        self.drawn_elements
    }
}

impl ScanlineSource for OdlScanlineSource<'_> {
    type Error = Infallible;

    fn render_block(
        &mut self,
        plan: &ScanlinePlan,
        request: ScanlineRequest,
        pixels: &mut [u8],
    ) -> Result<(), Self::Error> {
        let scheme = plan.scheme();
        let white = scheme.white_index();
        let mut min_x = u16::MAX;
        let mut min_y = u16::MAX;
        let mut max_x = 0u16;
        let mut max_y = 0u16;
        let mut has_panel_pixel = false;

        let mut idx = 0usize;
        while idx < pixels.len() {
            if let Some(cell) = request.source_cell(plan, idx) {
                if cell.inside_panel {
                    let cx = cell.x as u16;
                    let cy = cell.y as u16;
                    pixels[idx] = self
                        .background
                        .to_palette_index(scheme, cx, cy)
                        .unwrap_or(white);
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

        struct BlockSink<'p, 'pl> {
            plan: &'pl ScanlinePlan,
            request: ScanlineRequest,
            pixels: &'p mut [u8],
            clip: DisplayRect,
        }

        impl OdlPixelSink for BlockSink<'_, '_> {
            fn clip_bounds(&self) -> DisplayRect {
                self.clip
            }
            fn put_pixel(&mut self, x: u16, y: u16, color: OdlColor) {
                if let Some(idx) = color.to_palette_index(self.plan.scheme(), x, y) {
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

        let mut sink = BlockSink {
            plan,
            request,
            pixels,
            clip: block_bounds,
        };

        let mut auto_y = 0i32;
        let mut elem_idx = 0usize;
        while elem_idx < self.elements.len() {
            let res = resolve_element(
                &self.elements[elem_idx],
                self.width,
                self.height,
                auto_y,
                self.limits,
            );
            if let Some(eb) = res.bounds {
                if rects_intersect(eb, block_bounds) {
                    draw_element(
                        &mut sink,
                        &self.elements[elem_idx],
                        self.width,
                        self.height,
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

/// Draws `elements` through an `embedded_graphics_core::DrawTarget<Color = OdlPixelColor>`.
pub fn draw_scene_to_target<D>(
    width: u16,
    height: u16,
    elements: &[OdlElement<'_>],
    limits: OdlRenderLimits,
    target: &mut D,
) -> Result<(), D::Error>
where
    D: DrawTarget<Color = OdlPixelColor>,
{
    struct TargetBridge<'a, D: DrawTarget<Color = OdlPixelColor>> {
        target: &'a mut D,
        clip: DisplayRect,
        err: Option<D::Error>,
    }
    impl<D: DrawTarget<Color = OdlPixelColor>> OdlPixelSink for TargetBridge<'_, D> {
        fn clip_bounds(&self) -> DisplayRect {
            self.clip
        }
        fn put_pixel(&mut self, x: u16, y: u16, color: OdlColor) {
            if self.err.is_some() {
                return;
            }
            if let Err(e) = self.target.draw_iter([Pixel(
                Point::new(i32::from(x), i32::from(y)),
                OdlPixelColor(color),
            )]) {
                self.err = Some(e);
            }
        }
        fn put_indexed(&mut self, x: u16, y: u16, palette_index: u8) {
            let color = match palette_index {
                0 => OdlColor::Black,
                1 => OdlColor::White,
                2 => OdlColor::Yellow,
                3 => OdlColor::Red,
                4 => OdlColor::Blue,
                5 => OdlColor::Green,
                6 => OdlColor::Rgb(224, 108, 31),
                _ => OdlColor::Black,
            };
            self.put_pixel(x, y, color);
        }
    }

    let mut bridge = TargetBridge {
        target,
        clip: DisplayRect {
            x: 0,
            y: 0,
            w: width,
            h: height,
        },
        err: None,
    };
    let mut auto_y = 0i32;
    let mut i = 0usize;
    while i < elements.len() {
        let res = resolve_element(&elements[i], width, height, auto_y, limits);
        if res.bounds.is_some() {
            draw_element(&mut bridge, &elements[i], width, height, auto_y, limits);
            if let Some(e) = bridge.err.take() {
                return Err(e);
            }
        }
        auto_y = res.next_cursor_y;
        i += 1;
    }
    let _ = SinkDrawTarget {
        sink: &mut bridge,
        width,
        height,
    };
    Ok(())
}
