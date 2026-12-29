//! Coordinate, anchor, and auto-flow cursor types for the ODL renderer.

use crate::DisplayRect;

/// Logical coordinate in ODL space.
///
/// Uses integer pixels or basis-points (`0..=10_000` where `10_000 == 100.00%`)
/// so `no_std` embedded targets stay 100% float-free.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OdlCoord {
    /// Absolute pixel coordinate (may be negative for off-canvas clipping).
    Px(i32),
    /// Percentage of the canvas axis in basis points (`5_000` == `50%`).
    PercentBp(i32),
    /// Automatically flow vertically from the previous element's bottom edge.
    Auto,
}

impl OdlCoord {
    /// Convenience constructor for whole percentages (`0..=100`).
    pub const fn percent(pct: i32) -> Self {
        Self::PercentBp(pct.saturating_mul(100))
    }

    /// Resolves this coordinate against `axis_len` (width or height) and an optional
    /// auto-flow cursor value.
    pub const fn resolve(self, axis_len: u16, auto_cursor: i32) -> i32 {
        match self {
            Self::Px(px) => px,
            Self::PercentBp(bp) => {
                let scaled = (bp as i64).saturating_mul(axis_len as i64);
                (scaled / 10_000) as i32
            }
            Self::Auto => auto_cursor,
        }
    }
}

/// 9-point anchor (plus left-ascender `La` alias matching upstream ODL).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OdlAnchor {
    #[default]
    Lt,
    Mt,
    Rt,
    Lm,
    Mm,
    Rm,
    Lb,
    Mb,
    Rb,
    /// Left-ascender (treated identically to `Lt` for bitmap/fixed-cell glyphs).
    La,
}

impl OdlAnchor {
    /// Parse canonical upstream ODL 2-letter anchor codes.
    pub fn parse(code: &str) -> Option<Self> {
        match code {
            "lt" | "LT" => Some(Self::Lt),
            "mt" | "MT" => Some(Self::Mt),
            "rt" | "RT" => Some(Self::Rt),
            "lm" | "LM" => Some(Self::Lm),
            "mm" | "MM" => Some(Self::Mm),
            "rm" | "RM" => Some(Self::Rm),
            "lb" | "LB" => Some(Self::Lb),
            "mb" | "MB" => Some(Self::Mb),
            "rb" | "RB" => Some(Self::Rb),
            "la" | "LA" => Some(Self::La),
            _ => None,
        }
    }

    /// Computes the top-left `(origin_x, origin_y)` for a box of `(w, h)` anchored at `(x, y)`.
    pub const fn resolve_origin(self, x: i32, y: i32, w: i32, h: i32) -> (i32, i32) {
        let ox = match self {
            Self::Lt | Self::Lm | Self::Lb | Self::La => x,
            Self::Mt | Self::Mm | Self::Mb => x.saturating_sub(w / 2),
            Self::Rt | Self::Rm | Self::Rb => x.saturating_sub(w),
        };
        let oy = match self {
            Self::Lt | Self::Mt | Self::Rt | Self::La => y,
            Self::Lm | Self::Mm | Self::Rm => y.saturating_sub(h / 2),
            Self::Lb | Self::Mb | Self::Rb => y.saturating_sub(h),
        };
        (ox, oy)
    }
}

/// Clips an arbitrary signed rectangle `(x0, y0)..(x1, y1)` against `0..canvas_w` × `0..canvas_h`.
/// Returns `None` if the rectangle is empty, inverted, or completely off-canvas.
pub const fn clip_rect(
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    canvas_w: u16,
    canvas_h: u16,
) -> Option<DisplayRect> {
    if x1 <= x0 || y1 <= y0 || canvas_w == 0 || canvas_h == 0 {
        return None;
    }
    let cw = canvas_w as i32;
    let ch = canvas_h as i32;
    if x1 <= 0 || y1 <= 0 || x0 >= cw || y0 >= ch {
        return None;
    }
    let cx0 = if x0 < 0 { 0 } else { x0 };
    let cy0 = if y0 < 0 { 0 } else { y0 };
    let cx1 = if x1 > cw { cw } else { x1 };
    let cy1 = if y1 > ch { ch } else { y1 };
    if cx1 <= cx0 || cy1 <= cy0 {
        return None;
    }
    Some(DisplayRect {
        x: cx0 as u16,
        y: cy0 as u16,
        w: (cx1 - cx0) as u16,
        h: (cy1 - cy0) as u16,
    })
}

/// Returns `true` when two `DisplayRect`s overlap by at least one pixel.
pub const fn rects_intersect(a: DisplayRect, b: DisplayRect) -> bool {
    (a.x as u32) < b.x_end()
        && (b.x as u32) < a.x_end()
        && (a.y as u32) < b.y_end()
        && (b.y as u32) < a.y_end()
}
