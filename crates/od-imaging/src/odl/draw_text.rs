//! Text and multiline rasterizers for ODL scenes.

use crate::odl::color::OdlColor;
use crate::odl::font::{glyph_rows, GLYPH_ADVANCE, GLYPH_H, GLYPH_W};
use crate::odl::render::{put_clipped, OdlPixelSink};
use crate::odl::types::{OdlMultiline, OdlRenderLimits, OdlText};

pub(crate) struct TextRun<'a> {
    pub ox: i32,
    pub oy: i32,
    pub text: &'a str,
    pub scale: i32,
    pub color: OdlColor,
    pub max_width: Option<u16>,
    pub ellipsis: bool,
    pub max_bytes: usize,
}

pub(crate) fn measure_text_line(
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

pub(crate) fn draw_text_at<S: OdlPixelSink>(sink: &mut S, run: TextRun<'_>) {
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
                        put_clipped(
                            sink,
                            ox.saturating_add(col * scale + sx),
                            oy.saturating_add(row * scale + sy),
                            color,
                        );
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

pub(crate) fn draw_text<S: OdlPixelSink>(
    sink: &mut S,
    t: OdlText<'_>,
    canvas_w: u16,
    canvas_h: u16,
    auto_y: i32,
    limits: OdlRenderLimits,
) {
    let scale = t.scale.max(1) as i32;
    let x = t.x.resolve(canvas_w, 0);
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

pub(crate) fn measure_multiline(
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

pub(crate) fn draw_multiline<S: OdlPixelSink>(
    sink: &mut S,
    m: OdlMultiline<'_>,
    canvas_w: u16,
    canvas_h: u16,
    auto_y: i32,
    limits: OdlRenderLimits,
) {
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
                oy: oy.saturating_add((line_idx as i32).saturating_mul(step_y)),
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
