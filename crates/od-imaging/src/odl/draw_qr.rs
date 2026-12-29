//! Allocation-free ISO/IEC 18004 QR code rasterizer for ODL scenes.
//!
//! Reuses `qrcodegen-no-heap` (the same `#![no_std]` QR encoder used by
//! `od-device::boot_screen`) as the single source of truth for ODL preview and
//! display upload rendering.

use qrcodegen_no_heap::{QrCode, QrCodeEcc, Version};

use crate::odl::color::OdlColor;
use crate::odl::render::OdlPixelSink;
use crate::odl::types::{OdlQrCode, OdlQrEcc, OdlRenderLimits};

/// Maximum QR version supported by ODL scenes (Version 10 = 57×57 modules,
/// up to 271 bytes at ECC Low / 213 bytes at ECC Medium; 407 B buffer).
pub(crate) const MAX_ODL_QR_VERSION: Version = Version::new(10);
const QR_BUF_LEN: usize = MAX_ODL_QR_VERSION.buffer_len();

const fn to_qrcodegen_ecc(ecc: OdlQrEcc) -> QrCodeEcc {
    match ecc {
        OdlQrEcc::Low => QrCodeEcc::Low,
        OdlQrEcc::Medium => QrCodeEcc::Medium,
        OdlQrEcc::Quartile => QrCodeEcc::Quartile,
        OdlQrEcc::High => QrCodeEcc::High,
    }
}

/// Computes the integer pixel scale (`module_px >= 1`) and top-left matrix
/// origin `(matrix_ox, matrix_oy)` for a QR code of `modules × modules` placed
/// inside a `box_size × box_size` square at `(ox, oy)`.
///
/// Returns `None` when `box_size < modules` (cannot fit 1 px/module without
/// corrupting the symbol).
pub(crate) fn compute_qr_layout(
    ox: i32,
    oy: i32,
    box_size: i32,
    modules: i32,
    quiet_zone: u8,
) -> Option<(i32, i32, i32)> {
    if modules <= 0 || box_size < modules {
        return None;
    }
    let total_modules = modules.saturating_add(i32::from(quiet_zone).saturating_mul(2));
    let module_px = if total_modules > 0 && box_size >= total_modules {
        box_size / total_modules
    } else {
        1
    };
    let matrix_px = modules.saturating_mul(module_px);
    let pad = (box_size - matrix_px) / 2;
    Some((module_px, ox.saturating_add(pad), oy.saturating_add(pad)))
}

pub(crate) fn draw_qrcode<S: OdlPixelSink>(
    sink: &mut S,
    qr: OdlQrCode<'_>,
    canvas_w: u16,
    canvas_h: u16,
    auto_y: i32,
    limits: OdlRenderLimits,
) {
    if qr.data.is_empty() || qr.data.len() > limits.max_text_bytes || qr.box_size == 0 {
        return;
    }

    let mut temp = [0u8; QR_BUF_LEN];
    let mut out = [0u8; QR_BUF_LEN];
    let Ok(code) = QrCode::encode_text(
        qr.data,
        &mut temp,
        &mut out,
        to_qrcodegen_ecc(qr.ecc),
        Version::MIN,
        MAX_ODL_QR_VERSION,
        None,
        true,
    ) else {
        return;
    };

    let modules = code.size();
    let side = i32::from(qr.box_size);
    let x = qr.x.resolve(canvas_w, 0);
    let y = qr.y.resolve(canvas_h, auto_y);
    let (ox, oy) = qr.anchor.resolve_origin(x, y, side, side);

    let Some((module_px, matrix_ox, matrix_oy)) =
        compute_qr_layout(ox, oy, side, modules, qr.quiet_zone)
    else {
        return;
    };

    let clip = sink.clip_bounds();
    let clip_x0 = i32::from(clip.x);
    let clip_y0 = i32::from(clip.y);
    let clip_x1 = clip.x_end() as i32;
    let clip_y1 = clip.y_end() as i32;

    if qr.background != OdlColor::Transparent {
        let bx0 = ox.max(clip_x0);
        let by0 = oy.max(clip_y0);
        let bx1 = ox.saturating_add(side).min(clip_x1);
        let by1 = oy.saturating_add(side).min(clip_y1);
        let mut py = by0;
        while py < by1 {
            let mut px = bx0;
            while px < bx1 {
                sink.put_pixel(px as u16, py as u16, qr.background);
                px += 1;
            }
            py += 1;
        }
    }

    if qr.color == OdlColor::Transparent {
        return;
    }

    let mut my = 0i32;
    while my < modules {
        let py0 = matrix_oy.saturating_add(my.saturating_mul(module_px));
        let py1 = py0.saturating_add(module_px);
        let draw_y0 = py0.max(clip_y0);
        let draw_y1 = py1.min(clip_y1);
        if draw_y0 < draw_y1 {
            let mut mx = 0i32;
            while mx < modules {
                if code.get_module(mx, my) {
                    let px0 = matrix_ox.saturating_add(mx.saturating_mul(module_px));
                    let px1 = px0.saturating_add(module_px);
                    let draw_x0 = px0.max(clip_x0);
                    let draw_x1 = px1.min(clip_x1);
                    if draw_x0 < draw_x1 {
                        let mut py = draw_y0;
                        while py < draw_y1 {
                            let mut px = draw_x0;
                            while px < draw_x1 {
                                sink.put_pixel(px as u16, py as u16, qr.color);
                                px += 1;
                            }
                            py += 1;
                        }
                    }
                }
                mx += 1;
            }
        }
        my += 1;
    }
}
