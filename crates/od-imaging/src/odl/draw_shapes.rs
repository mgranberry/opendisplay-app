//! Geometric shape, progress-bar, and plot rasterizers for ODL scenes.

use crate::odl::color::OdlColor;
use crate::odl::draw_text::{draw_text_at, measure_text_line, TextRun};
use crate::odl::render::{put_clipped, OdlPixelSink};
use crate::odl::types::{
    OdlCircle, OdlLine, OdlPlot, OdlPlotStyle, OdlProgressBar, OdlProgressDirection, OdlRect,
    OdlRenderLimits,
};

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
    i64::from(rx).pow(2) + i64::from(ry).pow(2) <= i64::from(r).pow(2)
}

pub(crate) fn draw_rect<S: OdlPixelSink>(
    sink: &mut S,
    r: OdlRect,
    canvas_w: u16,
    canvas_h: u16,
    auto_y: i32,
    limits: OdlRenderLimits,
) {
    let x0 = r.x_start.resolve(canvas_w, 0);
    let y0 = r.y_start.resolve(canvas_h, auto_y);
    let x1 = r.x_end.resolve(canvas_w, 0);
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
    let rad = (r.radius as i32)
        .min((x1.saturating_sub(x0)) / 2)
        .min((y1.saturating_sub(y0)) / 2);

    let mut y = iy0;
    while y < iy1 {
        let mut x = ix0;
        while x < ix1 {
            if inside_rounded_rect(x, y, x0, y0, x1, y1, rad) {
                let is_border = stroke > 0
                    && (x < x0.saturating_add(stroke)
                        || x >= x1.saturating_sub(stroke)
                        || y < y0.saturating_add(stroke)
                        || y >= y1.saturating_sub(stroke));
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

fn draw_thick_point<S: OdlPixelSink>(sink: &mut S, x: i64, y: i64, width: i32, color: OdlColor) {
    if x < i32::MIN as i64 || x > i32::MAX as i64 || y < i32::MIN as i64 || y > i32::MAX as i64 {
        return;
    }
    let xi = x as i32;
    let yi = y as i32;
    let half = width / 2;
    let mut dy = -half;
    while dy < width - half {
        let mut dx = -half;
        while dx < width - half {
            put_clipped(sink, xi.saturating_add(dx), yi.saturating_add(dy), color);
            dx += 1;
        }
        dy += 1;
    }
}

/// Overflow-safe Bresenham line rasterizer using `i64` deltas and bounded steps.
fn draw_line_coords<S: OdlPixelSink>(
    sink: &mut S,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    width: i32,
    color: OdlColor,
) {
    if color == OdlColor::Transparent {
        return;
    }
    let mut cx = x0 as i64;
    let mut cy = y0 as i64;
    let tx = x1 as i64;
    let ty = y1 as i64;
    let dx = (tx - cx).abs();
    let sx = if cx < tx { 1i64 } else { -1i64 };
    let dy = -(ty - cy).abs();
    let sy = if cy < ty { 1i64 } else { -1i64 };
    let mut err = dx + dy;
    let max_steps = dx.saturating_add(-dy).saturating_add(2).min(8192);
    let mut steps = 0i64;
    while steps < max_steps {
        draw_thick_point(sink, cx, cy, width, color);
        if cx == tx && cy == ty {
            break;
        }
        let e2 = err.saturating_mul(2);
        if e2 >= dy {
            err = err.saturating_add(dy);
            cx = cx.saturating_add(sx);
        }
        if e2 <= dx {
            err = err.saturating_add(dx);
            cy = cy.saturating_add(sy);
        }
        steps += 1;
    }
}

pub(crate) fn draw_line<S: OdlPixelSink>(
    sink: &mut S,
    l: OdlLine,
    canvas_w: u16,
    canvas_h: u16,
    auto_y: i32,
    limits: OdlRenderLimits,
) {
    let x0 = l.x_start.resolve(canvas_w, 0);
    let y0 = l.y_start.resolve(canvas_h, auto_y);
    let x1 = l.x_end.resolve(canvas_w, 0);
    let y1 = l.y_end.resolve(canvas_h, auto_y);
    let width = l.width.max(1).min(limits.max_stroke_width) as i32;
    draw_line_coords(sink, x0, y0, x1, y1, width, l.fill);
}

pub(crate) fn draw_circle<S: OdlPixelSink>(
    sink: &mut S,
    c: OdlCircle,
    canvas_w: u16,
    canvas_h: u16,
    auto_y: i32,
    limits: OdlRenderLimits,
) {
    let cx = c.x.resolve(canvas_w, 0);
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
        let dy = (y as i64) - (cy as i64);
        let mut x = ix0;
        while x < ix1 {
            let dx = (x as i64) - (cx as i64);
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

pub(crate) fn draw_progress_bar<S: OdlPixelSink>(
    sink: &mut S,
    p: OdlProgressBar,
    canvas_w: u16,
    canvas_h: u16,
    auto_y: i32,
    limits: OdlRenderLimits,
) {
    let x0 = p.x_start.resolve(canvas_w, 0);
    let y0 = p.y_start.resolve(canvas_h, auto_y);
    let x1 = p.x_end.resolve(canvas_w, 0);
    let y1 = p.y_end.resolve(canvas_h, auto_y);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let filled = |span: i32| ((i64::from(span) * i64::from(p.percent.min(100))) / 100) as i32;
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

    let w = x1.saturating_sub(x0);
    let h = y1.saturating_sub(y0);
    let (fx0, fy0, fx1, fy1) = match p.direction {
        OdlProgressDirection::Right => (x0, y0, x0.saturating_add(filled(w)), y1),
        OdlProgressDirection::Left => (x1.saturating_sub(filled(w)), y0, x1, y1),
        OdlProgressDirection::Down => (x0, y0, x1, y0.saturating_add(filled(h))),
        OdlProgressDirection::Up => (x0, y1.saturating_sub(filled(h)), x1, y1),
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
        let tx = x0.saturating_add((w - tw) / 2);
        let ty = y0.saturating_add((h - th) / 2);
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

pub(crate) fn draw_plot<S: OdlPixelSink>(
    sink: &mut S,
    pl: OdlPlot<'_>,
    canvas_w: u16,
    canvas_h: u16,
    auto_y: i32,
    limits: OdlRenderLimits,
) {
    let x0 = pl.x_start.resolve(canvas_w, 0);
    let y0 = pl.y_start.resolve(canvas_h, auto_y);
    let x1 = pl.x_end.resolve(canvas_w, 0);
    let y1 = pl.y_end.resolve(canvas_h, auto_y);
    let count = pl.values.len().min(limits.max_plot_points);
    if x1 <= x0 || y1 <= y0 || count == 0 {
        return;
    }
    let w = x1.saturating_sub(x0);
    let h = y1.saturating_sub(y0);

    if pl.show_grid && pl.grid_color != OdlColor::Transparent {
        let mid_y = y0.saturating_add(h / 2);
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
    let line_w = pl.line_width.max(1).min(limits.max_stroke_width) as i32;

    match pl.style {
        OdlPlotStyle::Line => {
            let mut prev: Option<(i32, i32)> = None;
            let mut idx = 0usize;
            while idx < count {
                let val = pl.values[idx];
                let px = if count == 1 {
                    x0.saturating_add(w / 2)
                } else {
                    x0.saturating_add(
                        (((idx as i64) * ((w - 1) as i64)) / ((count - 1) as i64)) as i32,
                    )
                };
                let norm = ((val as i64 - lo as i64).clamp(0, span) * ((h - 1) as i64)) / span;
                let py = (y1 - 1).saturating_sub(norm as i32);
                let color = match pl.accent_threshold {
                    Some(th) if val >= th && pl.accent_color != OdlColor::Transparent => {
                        pl.accent_color
                    }
                    _ => pl.color,
                };
                if let Some((px0, py0)) = prev {
                    draw_line_coords(sink, px0, py0, px, py, line_w, color);
                } else {
                    draw_thick_point(sink, px as i64, py as i64, line_w, color);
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
                let bx0 = x0.saturating_add((idx as i32).saturating_mul(bar_w));
                let bx1 = bx0.saturating_add((bar_w - 1).max(1)).min(x1);
                let norm = ((val as i64 - lo as i64).clamp(0, span) * (h as i64)) / span;
                let by0 = y1.saturating_sub((norm as i32).max(1)).max(y0);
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
