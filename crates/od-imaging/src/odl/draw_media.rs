//! Icon and pre-decoded image rasterizers for ODL scenes.

use crate::odl::color::OdlColor;
use crate::odl::render::{put_clipped, OdlPixelSink};
use crate::odl::types::{OdlIcon, OdlIconSource, OdlImage, OdlImageFormat};

pub(crate) fn draw_icon<S: OdlPixelSink>(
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
    let x = ic.x.resolve(canvas_w, 0);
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
                            ox.saturating_add(col * scale),
                            oy.saturating_add(row * scale),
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
                            ox.saturating_add((col as i32) * scale),
                            oy.saturating_add((row as i32) * scale),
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
            put_clipped(sink, ox.saturating_add(sx), oy.saturating_add(sy), color);
            sx += 1;
        }
        sy += 1;
    }
}

pub(crate) fn draw_image<S: OdlPixelSink>(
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
    let x = img.x.resolve(canvas_w, 0);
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
                let py = oy.saturating_add(row as i32);
                if py >= clip.y as i32 && py < clip.y_end() as i32 {
                    let mut col = 0usize;
                    while col < w {
                        let px = ox.saturating_add(col as i32);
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
                let py = oy.saturating_add(row as i32);
                if py >= clip.y as i32 && py < clip.y_end() as i32 {
                    let mut col = 0usize;
                    while col < w {
                        let px = ox.saturating_add(col as i32);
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
                let py = oy.saturating_add(row as i32);
                if py >= clip.y as i32 && py < clip.y_end() as i32 {
                    let mut col = 0usize;
                    while col < w {
                        let px = ox.saturating_add(col as i32);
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
