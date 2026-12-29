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
use crate::odl::font::{glyph_rows, GLYPH_ADVANCE, GLYPH_H, GLYPH_W};
use crate::odl::types::{
    OdlCircle, OdlElement, OdlError, OdlIcon, OdlIconSource, OdlImage, OdlImageFormat, OdlLine,
    OdlMultiline, OdlPlot, OdlPlotStyle, OdlProgressBar, OdlProgressDirection, OdlRect,
    OdlRenderLimits, OdlText,
};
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
            let x = t.x.resolve(canvas_w, auto_y);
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
            let x = m.x.resolve(canvas_w, auto_y);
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
            let x0 = r.x_start.resolve(canvas_w, auto_y);
            let y0 = r.y_start.resolve(canvas_h, auto_y);
            let x1 = r.x_end.resolve(canvas_w, auto_y);
            let y1 = r.y_end.resolve(canvas_h, auto_y);
            let bounds = clip_rect(x0, y0, x1, y1, canvas_w, canvas_h);
            ResolvedElement {
                bounds,
                origin_y: y0,
                next_cursor_y: y1.max(y0).saturating_add(r.y_padding),
            }
        }
        OdlElement::Line(l) => {
            let x0 = l.x_start.resolve(canvas_w, auto_y);
            let y0 = l.y_start.resolve(canvas_h, auto_y);
            let x1 = l.x_end.resolve(canvas_w, auto_y);
            let y1 = l.y_end.resolve(canvas_h, auto_y);
            let pad = (l.width.clamp(1, limits.max_stroke_width) as i32) / 2 + 1;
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
            let cx = c.x.resolve(canvas_w, auto_y);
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
            let x0 = p.x_start.resolve(canvas_w, auto_y);
            let y0 = p.y_start.resolve(canvas_h, auto_y);
            let x1 = p.x_end.resolve(canvas_w, auto_y);
            let y1 = p.y_end.resolve(canvas_h, auto_y);
            let bounds = clip_rect(x0, y0, x1, y1, canvas_w, canvas_h);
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
            let x = ic.x.resolve(canvas_w, auto_y);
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
            let x = img.x.resolve(canvas_w, auto_y);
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
            let x0 = pl.x_start.resolve(canvas_w, auto_y);
            let y0 = pl.y_start.resolve(canvas_h, auto_y);
            let x1 = pl.x_end.resolve(canvas_w, auto_y);
            let y1 = pl.y_end.resolve(canvas_h, auto_y);
            let bounds = clip_rect(x0, y0, x1, y1, canvas_w, canvas_h);
            ResolvedElement {
                bounds,
                origin_y: y0,
                next_cursor_y: y1.max(y0).saturating_add(pl.y_padding),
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
    }
}

#[inline]
fn put_clipped<S: OdlPixelSink>(sink: &mut S, x: i32, y: i32, color: OdlColor) {
    if color == OdlColor::Transparent || x < 0 || y < 0 {
        return;
    }
    let (ux, uy) = (x as u16, y as u16);
    if sink.clip_bounds().contains(ux, uy) {
        sink.put_pixel(ux, uy, color);
    }
}

fn measure_text_line(
    text: &str,
    scale: i32,
    max_width: Option<u16>,
    max_bytes: usize,
) -> (i32, i32) {
    let adv = GLYPH_ADVANCE * scale;
    let h = GLYPH_H * scale;
    let mut count = 0i32;
    let mut bytes = 0usize;
    for ch in text.chars() {
        if bytes >= max_bytes {
            break;
        }
        bytes += ch.len_utf8();
        let next_w = (count + 1) * adv - scale;
        if let Some(mw) = max_width {
            if next_w > mw as i32 {
                break;
            }
        }
        count += 1;
    }
    let w = if count == 0 { 0 } else { count * adv - scale };
    (w, h)
}

struct TextRun<'a> {
    ox: i32,
    oy: i32,
    text: &'a str,
    scale: i32,
    color: OdlColor,
    max_width: Option<u16>,
    ellipsis: bool,
    max_bytes: usize,
}

fn draw_text_at<S: OdlPixelSink>(sink: &mut S, run: TextRun<'_>) {
    let TextRun {
        ox,
        oy,
        text,
        scale,
        color,
        max_width,
        ellipsis,
        max_bytes,
    } = run;
    if color == OdlColor::Transparent {
        return;
    }
    let adv = GLYPH_ADVANCE * scale;
    let max_chars = match max_width {
        Some(mw) if mw > 0 => ((mw as i32 + scale) / adv).max(0) as usize,
        Some(_) => 0,
        None => usize::MAX,
    };
    let mut total_chars = 0usize;
    let mut bytes = 0usize;
    for ch in text.chars() {
        if bytes >= max_bytes {
            break;
        }
        bytes += ch.len_utf8();
        total_chars += 1;
    }
    let truncated = total_chars > max_chars;
    let emit_chars = if truncated && ellipsis && max_chars >= 3 {
        max_chars - 3
    } else {
        total_chars.min(max_chars)
    };

    let mut cx = ox;
    for (idx, ch) in text.chars().enumerate() {
        if idx >= emit_chars {
            break;
        }
        draw_glyph(sink, cx, oy, ch, scale, color);
        cx = cx.saturating_add(adv);
    }
    if truncated && ellipsis && max_chars >= 3 {
        let mut dots = 0;
        while dots < 3 {
            draw_glyph(sink, cx, oy, '.', scale, color);
            cx = cx.saturating_add(adv);
            dots += 1;
        }
    }
}

fn draw_glyph<S: OdlPixelSink>(
    sink: &mut S,
    ox: i32,
    oy: i32,
    ch: char,
    scale: i32,
    color: OdlColor,
) {
    let rows = glyph_rows(ch);
    let mut row = 0i32;
    while row < GLYPH_H {
        let bits = rows[row as usize];
        let mut col = 0i32;
        while col < GLYPH_W {
            if (bits & (1 << (4 - col))) != 0 {
                let mut sy = 0i32;
                while sy < scale {
                    let mut sx = 0i32;
                    while sx < scale {
                        put_clipped(sink, ox + col * scale + sx, oy + row * scale + sy, color);
                        sx += 1;
                    }
                    sy += 1;
                }
            }
            col += 1;
        }
        row += 1;
    }
}

fn draw_text<S: OdlPixelSink>(
    sink: &mut S,
    t: OdlText<'_>,
    canvas_w: u16,
    canvas_h: u16,
    auto_y: i32,
    limits: OdlRenderLimits,
) {
    let scale = t.scale.max(1) as i32;
    let x = t.x.resolve(canvas_w, auto_y);
    let y = t.y.resolve(canvas_h, auto_y);
    let (w, h) = measure_text_line(t.text, scale, t.max_width, limits.max_text_bytes);
    let (ox, oy) = t.anchor.resolve_origin(x, y, w, h);
    draw_text_at(
        sink,
        TextRun {
            ox,
            oy,
            text: t.text,
            scale,
            color: t.color,
            max_width: t.max_width,
            ellipsis: t.ellipsis,
            max_bytes: limits.max_text_bytes,
        },
    );
}

fn measure_multiline(
    text: &str,
    scale: i32,
    max_width: Option<u16>,
    line_spacing: i32,
    max_lines: usize,
    max_bytes: usize,
) -> (i32, i32) {
    let line_h = GLYPH_H * scale;
    let mut lines = 0usize;
    let mut max_w = 0i32;
    let mut used_bytes = 0usize;
    for raw_line in text.split('\n') {
        if lines >= max_lines || used_bytes >= max_bytes {
            break;
        }
        used_bytes = used_bytes.saturating_add(raw_line.len() + 1);
        let (lw, _) = measure_text_line(raw_line, scale, max_width, max_bytes);
        if lw > max_w {
            max_w = lw;
        }
        lines += 1;
    }
    if lines == 0 {
        return (0, line_h);
    }
    let total_h = (lines as i32) * line_h + ((lines - 1) as i32) * line_spacing;
    (max_w, total_h)
}

fn draw_multiline<S: OdlPixelSink>(
    sink: &mut S,
    m: OdlMultiline<'_>,
    canvas_w: u16,
    canvas_h: u16,
    auto_y: i32,
    limits: OdlRenderLimits,
) {
    let scale = m.scale.max(1) as i32;
    let x = m.x.resolve(canvas_w, auto_y);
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
    let step_y = GLYPH_H * scale + m.line_spacing as i32;
    let mut used_bytes = 0usize;
    for (line_idx, raw_line) in m.text.split('\n').enumerate() {
        if line_idx >= max_lines || used_bytes >= limits.max_text_bytes {
            break;
        }
        used_bytes = used_bytes.saturating_add(raw_line.len() + 1);
        draw_text_at(
            sink,
            TextRun {
                ox,
                oy: oy + (line_idx as i32) * step_y,
                text: raw_line,
                scale,
                color: m.color,
                max_width: m.max_width,
                ellipsis: true,
                max_bytes: limits.max_text_bytes,
            },
        );
    }
}

fn inside_rounded_rect(x: i32, y: i32, x0: i32, y0: i32, x1: i32, y1: i32, r: i32) -> bool {
    if r <= 0 {
        return true;
    }
    let rx = if x < x0 + r {
        (x0 + r - 1) - x
    } else if x >= x1 - r {
        x - (x1 - r)
    } else {
        return true;
    };
    let ry = if y < y0 + r {
        (y0 + r - 1) - y
    } else if y >= y1 - r {
        y - (y1 - r)
    } else {
        return true;
    };
    rx * rx + ry * ry <= r * r
}

fn draw_rect<S: OdlPixelSink>(
    sink: &mut S,
    r: OdlRect,
    canvas_w: u16,
    canvas_h: u16,
    auto_y: i32,
    limits: OdlRenderLimits,
) {
    let x0 = r.x_start.resolve(canvas_w, auto_y);
    let y0 = r.y_start.resolve(canvas_h, auto_y);
    let x1 = r.x_end.resolve(canvas_w, auto_y);
    let y1 = r.y_end.resolve(canvas_h, auto_y);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let clip = sink.clip_bounds();
    let ix0 = x0.max(clip.x as i32);
    let iy0 = y0.max(clip.y as i32);
    let ix1 = x1.min(clip.x_end() as i32);
    let iy1 = y1.min(clip.y_end() as i32);
    if ix1 <= ix0 || iy1 <= iy0 {
        return;
    }
    let stroke = r.width.min(limits.max_stroke_width) as i32;
    let rad = (r.radius as i32).min((x1 - x0) / 2).min((y1 - y0) / 2);

    let mut y = iy0;
    while y < iy1 {
        let mut x = ix0;
        while x < ix1 {
            if inside_rounded_rect(x, y, x0, y0, x1, y1, rad) {
                let is_border = stroke > 0
                    && (x < x0 + stroke || x >= x1 - stroke || y < y0 + stroke || y >= y1 - stroke);
                if is_border && r.outline != OdlColor::Transparent {
                    sink.put_pixel(x as u16, y as u16, r.outline);
                } else if r.fill != OdlColor::Transparent {
                    sink.put_pixel(x as u16, y as u16, r.fill);
                }
            }
            x += 1;
        }
        y += 1;
    }
}

fn draw_thick_point<S: OdlPixelSink>(sink: &mut S, x: i32, y: i32, width: i32, color: OdlColor) {
    let half = width / 2;
    let mut dy = -half;
    while dy < width - half {
        let mut dx = -half;
        while dx < width - half {
            put_clipped(sink, x + dx, y + dy, color);
            dx += 1;
        }
        dy += 1;
    }
}

fn draw_line_coords<S: OdlPixelSink>(
    sink: &mut S,
    mut x0: i32,
    mut y0: i32,
    x1: i32,
    y1: i32,
    width: i32,
    color: OdlColor,
) {
    if color == OdlColor::Transparent {
        return;
    }
    let dx = (x1 - x0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let dy = -(y1 - y0).abs();
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut err = dx + dy;
    // Bounded step count prevents any pathological loop on extreme coordinates.
    let mut steps = 0i32;
    let max_steps = dx.saturating_add(-dy).saturating_add(2).min(8192);
    while steps < max_steps {
        draw_thick_point(sink, x0, y0, width, color);
        if x0 == x1 && y0 == y1 {
            break;
        }
        let e2 = err * 2;
        if e2 >= dy {
            err += dy;
            x0 += sx;
        }
        if e2 <= dx {
            err += dx;
            y0 += sy;
        }
        steps += 1;
    }
}

fn draw_line<S: OdlPixelSink>(
    sink: &mut S,
    l: OdlLine,
    canvas_w: u16,
    canvas_h: u16,
    auto_y: i32,
    limits: OdlRenderLimits,
) {
    let x0 = l.x_start.resolve(canvas_w, auto_y);
    let y0 = l.y_start.resolve(canvas_h, auto_y);
    let x1 = l.x_end.resolve(canvas_w, auto_y);
    let y1 = l.y_end.resolve(canvas_h, auto_y);
    let width = l.width.clamp(1, limits.max_stroke_width) as i32;
    draw_line_coords(sink, x0, y0, x1, y1, width, l.fill);
}

fn draw_circle<S: OdlPixelSink>(
    sink: &mut S,
    c: OdlCircle,
    canvas_w: u16,
    canvas_h: u16,
    auto_y: i32,
    limits: OdlRenderLimits,
) {
    let cx = c.x.resolve(canvas_w, auto_y);
    let cy = c.y.resolve(canvas_h, auto_y);
    let r = c.radius as i32;
    if r <= 0 {
        return;
    }
    let clip = sink.clip_bounds();
    let ix0 = cx.saturating_sub(r).max(clip.x as i32);
    let iy0 = cy.saturating_sub(r).max(clip.y as i32);
    let ix1 = cx
        .saturating_add(r)
        .saturating_add(1)
        .min(clip.x_end() as i32);
    let iy1 = cy
        .saturating_add(r)
        .saturating_add(1)
        .min(clip.y_end() as i32);
    let stroke = c.width.min(limits.max_stroke_width) as i32;
    let r2 = (r as i64) * (r as i64);
    let inner_r = (r - stroke).max(0) as i64;
    let inner_r2 = inner_r * inner_r;

    let mut y = iy0;
    while y < iy1 {
        let dy = (y - cy) as i64;
        let mut x = ix0;
        while x < ix1 {
            let dx = (x - cx) as i64;
            let dist2 = dx * dx + dy * dy;
            if dist2 <= r2 {
                if stroke > 0 && dist2 >= inner_r2 && c.outline != OdlColor::Transparent {
                    sink.put_pixel(x as u16, y as u16, c.outline);
                } else if c.fill != OdlColor::Transparent {
                    sink.put_pixel(x as u16, y as u16, c.fill);
                }
            }
            x += 1;
        }
        y += 1;
    }
}

fn draw_progress_bar<S: OdlPixelSink>(
    sink: &mut S,
    p: OdlProgressBar,
    canvas_w: u16,
    canvas_h: u16,
    auto_y: i32,
    limits: OdlRenderLimits,
) {
    let x0 = p.x_start.resolve(canvas_w, auto_y);
    let y0 = p.y_start.resolve(canvas_h, auto_y);
    let x1 = p.x_end.resolve(canvas_w, auto_y);
    let y1 = p.y_end.resolve(canvas_h, auto_y);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let pct = p.percent.min(100) as i32;
    let bg_rect = OdlRect {
        x_start: p.x_start,
        y_start: p.y_start,
        x_end: p.x_end,
        y_end: p.y_end,
        fill: p.background,
        outline: OdlColor::Transparent,
        width: 0,
        radius: 0,
        y_padding: 0,
    };
    draw_rect(sink, bg_rect, canvas_w, canvas_h, auto_y, limits);

    let w = x1 - x0;
    let h = y1 - y0;
    let (fx0, fy0, fx1, fy1) = match p.direction {
        OdlProgressDirection::Right => (x0, y0, x0 + (w * pct) / 100, y1),
        OdlProgressDirection::Left => (x1 - (w * pct) / 100, y0, x1, y1),
        OdlProgressDirection::Down => (x0, y0, x1, y0 + (h * pct) / 100),
        OdlProgressDirection::Up => (x0, y1 - (h * pct) / 100, x1, y1),
    };
    if fx1 > fx0 && fy1 > fy0 && p.fill != OdlColor::Transparent {
        let clip = sink.clip_bounds();
        let ix0 = fx0.max(clip.x as i32);
        let iy0 = fy0.max(clip.y as i32);
        let ix1 = fx1.min(clip.x_end() as i32);
        let iy1 = fy1.min(clip.y_end() as i32);
        let mut y = iy0;
        while y < iy1 {
            let mut x = ix0;
            while x < ix1 {
                sink.put_pixel(x as u16, y as u16, p.fill);
                x += 1;
            }
            y += 1;
        }
    }

    if p.width > 0 && p.outline != OdlColor::Transparent {
        let border = OdlRect {
            x_start: p.x_start,
            y_start: p.y_start,
            x_end: p.x_end,
            y_end: p.y_end,
            fill: OdlColor::Transparent,
            outline: p.outline,
            width: p.width,
            radius: 0,
            y_padding: 0,
        };
        draw_rect(sink, border, canvas_w, canvas_h, auto_y, limits);
    }

    if p.show_percentage {
        let mut buf = [b' '; 4];
        let label = format_percent_u8(p.percent.min(100), &mut buf);
        let (tw, th) = measure_text_line(label, 1, None, 4);
        let tx = x0 + (w - tw) / 2;
        let ty = y0 + (h - th) / 2;
        let label_color = if p.fill == OdlColor::Black {
            OdlColor::White
        } else {
            OdlColor::Black
        };
        draw_text_at(
            sink,
            TextRun {
                ox: tx,
                oy: ty,
                text: label,
                scale: 1,
                color: label_color,
                max_width: None,
                ellipsis: false,
                max_bytes: 4,
            },
        );
    }
}

fn format_percent_u8(pct: u8, buf: &mut [u8; 4]) -> &str {
    let len = if pct >= 100 {
        buf[0] = b'1';
        buf[1] = b'0';
        buf[2] = b'0';
        buf[3] = b'%';
        4
    } else if pct >= 10 {
        buf[0] = b'0' + (pct / 10);
        buf[1] = b'0' + (pct % 10);
        buf[2] = b'%';
        3
    } else {
        buf[0] = b'0' + pct;
        buf[1] = b'%';
        2
    };
    core::str::from_utf8(&buf[..len]).unwrap_or("%")
}

fn draw_icon<S: OdlPixelSink>(
    sink: &mut S,
    ic: OdlIcon<'_>,
    canvas_w: u16,
    canvas_h: u16,
    auto_y: i32,
) {
    if ic.color == OdlColor::Transparent {
        return;
    }
    let scale = ic.scale.max(1) as i32;
    let x = ic.x.resolve(canvas_w, auto_y);
    let y = ic.y.resolve(canvas_h, auto_y);
    match ic.source {
        OdlIconSource::Builtin(builtin) => {
            let rows = builtin.bitmap_8x8();
            let (ox, oy) = ic.anchor.resolve_origin(x, y, 8 * scale, 8 * scale);
            let mut row = 0i32;
            while row < 8 {
                let bits = rows[row as usize];
                let mut col = 0i32;
                while col < 8 {
                    if (bits & (1 << (7 - col))) != 0 {
                        draw_scaled_block(
                            sink,
                            ox + col * scale,
                            oy + row * scale,
                            scale,
                            ic.color,
                        );
                    }
                    col += 1;
                }
                row += 1;
            }
        }
        OdlIconSource::Mask1Bpp {
            width,
            height,
            bytes,
        } => {
            let row_bytes = (width as usize).div_ceil(8);
            if bytes.len() < row_bytes.saturating_mul(height as usize) {
                return;
            }
            let (ox, oy) =
                ic.anchor
                    .resolve_origin(x, y, (width as i32) * scale, (height as i32) * scale);
            let mut row = 0usize;
            while row < height as usize {
                let mut col = 0usize;
                while col < width as usize {
                    let byte = bytes[row * row_bytes + (col / 8)];
                    if (byte & (1 << (7 - (col % 8)))) != 0 {
                        draw_scaled_block(
                            sink,
                            ox + (col as i32) * scale,
                            oy + (row as i32) * scale,
                            scale,
                            ic.color,
                        );
                    }
                    col += 1;
                }
                row += 1;
            }
        }
    }
}

fn draw_scaled_block<S: OdlPixelSink>(sink: &mut S, ox: i32, oy: i32, scale: i32, color: OdlColor) {
    let mut sy = 0i32;
    while sy < scale {
        let mut sx = 0i32;
        while sx < scale {
            put_clipped(sink, ox + sx, oy + sy, color);
            sx += 1;
        }
        sy += 1;
    }
}

fn draw_image<S: OdlPixelSink>(
    sink: &mut S,
    img: OdlImage<'_>,
    canvas_w: u16,
    canvas_h: u16,
    auto_y: i32,
) {
    if img.width == 0 || img.height == 0 {
        return;
    }
    let w = img.width as usize;
    let h = img.height as usize;
    let x = img.x.resolve(canvas_w, auto_y);
    let y = img.y.resolve(canvas_h, auto_y);
    let (ox, oy) = img.anchor.resolve_origin(x, y, w as i32, h as i32);
    let clip = sink.clip_bounds();

    match img.format {
        OdlImageFormat::Indexed => {
            if img.data.len() < w.saturating_mul(h) {
                return;
            }
            let mut row = 0usize;
            while row < h {
                let py = oy + row as i32;
                if py >= clip.y as i32 && py < clip.y_end() as i32 {
                    let mut col = 0usize;
                    while col < w {
                        let px = ox + col as i32;
                        if px >= clip.x as i32 && px < clip.x_end() as i32 {
                            sink.put_indexed(px as u16, py as u16, img.data[row * w + col]);
                        }
                        col += 1;
                    }
                }
                row += 1;
            }
        }
        OdlImageFormat::Rgb888 => {
            if img.data.len() < w.saturating_mul(h).saturating_mul(3) {
                return;
            }
            let mut row = 0usize;
            while row < h {
                let py = oy + row as i32;
                if py >= clip.y as i32 && py < clip.y_end() as i32 {
                    let mut col = 0usize;
                    while col < w {
                        let px = ox + col as i32;
                        if px >= clip.x as i32 && px < clip.x_end() as i32 {
                            let base = (row * w + col) * 3;
                            sink.put_pixel(
                                px as u16,
                                py as u16,
                                OdlColor::Rgb(
                                    img.data[base],
                                    img.data[base + 1],
                                    img.data[base + 2],
                                ),
                            );
                        }
                        col += 1;
                    }
                }
                row += 1;
            }
        }
        OdlImageFormat::Mono1Bpp { fg, bg } => {
            let row_bytes = w.div_ceil(8);
            if img.data.len() < row_bytes.saturating_mul(h) {
                return;
            }
            let mut row = 0usize;
            while row < h {
                let py = oy + row as i32;
                if py >= clip.y as i32 && py < clip.y_end() as i32 {
                    let mut col = 0usize;
                    while col < w {
                        let px = ox + col as i32;
                        if px >= clip.x as i32 && px < clip.x_end() as i32 {
                            let bit = (img.data[row * row_bytes + (col / 8)]
                                & (1 << (7 - (col % 8))))
                                != 0;
                            let color = if bit { fg } else { bg };
                            if color != OdlColor::Transparent {
                                sink.put_pixel(px as u16, py as u16, color);
                            }
                        }
                        col += 1;
                    }
                }
                row += 1;
            }
        }
    }
}

fn draw_plot<S: OdlPixelSink>(
    sink: &mut S,
    pl: OdlPlot<'_>,
    canvas_w: u16,
    canvas_h: u16,
    auto_y: i32,
    limits: OdlRenderLimits,
) {
    let x0 = pl.x_start.resolve(canvas_w, auto_y);
    let y0 = pl.y_start.resolve(canvas_h, auto_y);
    let x1 = pl.x_end.resolve(canvas_w, auto_y);
    let y1 = pl.y_end.resolve(canvas_h, auto_y);
    let count = pl.values.len().min(limits.max_plot_points);
    if x1 <= x0 || y1 <= y0 || count == 0 {
        return;
    }
    let w = x1 - x0;
    let h = y1 - y0;

    if pl.show_grid && pl.grid_color != OdlColor::Transparent {
        let mid_y = y0 + h / 2;
        draw_line_coords(sink, x0, mid_y, x1 - 1, mid_y, 1, pl.grid_color);
        draw_line_coords(sink, x0, y1 - 1, x1 - 1, y1 - 1, 1, pl.grid_color);
    }

    let mut min_v = pl.values[0];
    let mut max_v = pl.values[0];
    let mut i = 1usize;
    while i < count {
        if pl.values[i] < min_v {
            min_v = pl.values[i];
        }
        if pl.values[i] > max_v {
            max_v = pl.values[i];
        }
        i += 1;
    }
    let lo = pl.min_val.unwrap_or(min_v);
    let hi = pl.max_val.unwrap_or(max_v);
    let span = (hi as i64 - lo as i64).max(1);
    let line_w = pl.line_width.clamp(1, limits.max_stroke_width) as i32;

    match pl.style {
        OdlPlotStyle::Line => {
            let mut prev: Option<(i32, i32)> = None;
            let mut idx = 0usize;
            while idx < count {
                let val = pl.values[idx];
                let px = if count == 1 {
                    x0 + w / 2
                } else {
                    x0 + (((idx as i64) * ((w - 1) as i64)) / ((count - 1) as i64)) as i32
                };
                let norm = ((val as i64 - lo as i64).clamp(0, span) * ((h - 1) as i64)) / span;
                let py = (y1 - 1) - (norm as i32);
                let color = match pl.accent_threshold {
                    Some(th) if val >= th && pl.accent_color != OdlColor::Transparent => {
                        pl.accent_color
                    }
                    _ => pl.color,
                };
                if let Some((px0, py0)) = prev {
                    draw_line_coords(sink, px0, py0, px, py, line_w, color);
                } else {
                    draw_thick_point(sink, px, py, line_w, color);
                }
                prev = Some((px, py));
                idx += 1;
            }
        }
        OdlPlotStyle::Bar => {
            let bar_w = (w / (count as i32)).max(1);
            let mut idx = 0usize;
            while idx < count {
                let val = pl.values[idx];
                let bx0 = x0 + (idx as i32) * bar_w;
                let bx1 = (bx0 + (bar_w - 1).max(1)).min(x1);
                let norm = ((val as i64 - lo as i64).clamp(0, span) * (h as i64)) / span;
                let by0 = (y1 - (norm as i32).max(1)).max(y0);
                let color = match pl.accent_threshold {
                    Some(th) if val >= th && pl.accent_color != OdlColor::Transparent => {
                        pl.accent_color
                    }
                    _ => pl.color,
                };
                let clip = sink.clip_bounds();
                let ix0 = bx0.max(clip.x as i32);
                let iy0 = by0.max(clip.y as i32);
                let ix1 = bx1.min(clip.x_end() as i32);
                let iy1 = y1.min(clip.y_end() as i32);
                let mut y = iy0;
                while y < iy1 {
                    let mut x = ix0;
                    while x < ix1 {
                        sink.put_pixel(x as u16, y as u16, color);
                        x += 1;
                    }
                    y += 1;
                }
                idx += 1;
            }
        }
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
            let rgba = OdlColor::palette_index_to_rgba(self.scheme, palette_index);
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
///
/// Computes the exact source-space bounding box of each `ScanlineRequest` (respecting
/// all `FrameLayout` transforms: `FRAME_SPLIT_HALVES`, `COLUMN_MAJOR`, `MIRROR_X`,
/// `MIRROR_Y`, `ROW_ORDER_FOLD`, `ROW_ORDER_INTERLEAVE`, etc.) and culls every
/// `OdlElement` whose bounding box does not intersect the requested stripe/block.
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

    /// Number of element-block evaluations skipped via bounding-box culling.
    pub const fn culled_elements(&self) -> usize {
        self.culled_elements
    }

    /// Number of element-block evaluations drawn into requested blocks.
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
            w: max_x - min_x + 1,
            h: max_y - min_y + 1,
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

/// Draws `elements` through an `embedded_graphics_core::DrawTarget<Color = OdlPixelColor>`
/// (proving direct `embedded-graphics-core` interoperability).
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
