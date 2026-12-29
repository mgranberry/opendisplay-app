//! Canonical ODL element primitives and render limits.

use crate::odl::color::OdlColor;
use crate::odl::coords::{OdlAnchor, OdlCoord};

/// Hardening limits enforced on ODL scenes (mitigating upstream `odl-renderer`
/// audit findings M1/M7/H1 without heap allocation).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OdlRenderLimits {
    pub max_canvas_dim: u16,
    pub max_elements: usize,
    pub max_text_bytes: usize,
    pub max_multiline_lines: usize,
    pub max_stroke_width: u16,
    pub max_plot_points: usize,
}

impl Default for OdlRenderLimits {
    fn default() -> Self {
        Self {
            max_canvas_dim: 2048,
            max_elements: 256,
            max_text_bytes: 512,
            max_multiline_lines: 32,
            max_stroke_width: 32,
            max_plot_points: 512,
        }
    }
}

/// Errors returned when validating or rendering an ODL scene.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OdlError {
    ZeroDimension,
    CanvasTooLarge {
        width: u16,
        height: u16,
        max: u16,
    },
    TooManyElements {
        count: usize,
        max: usize,
    },
    BufferTooSmall {
        required: usize,
        available: usize,
    },
    DimensionsMismatch {
        expected_w: u16,
        expected_h: u16,
        actual_w: u16,
        actual_h: u16,
    },
    InvalidImageBuffer,
    InvalidBackdropLength {
        expected: usize,
        actual: usize,
    },
    InvalidBackdropIndex {
        index: u8,
        palette_len: u8,
    },
}

/// Direction for [`OdlProgressBar`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OdlProgressDirection {
    #[default]
    Right,
    Left,
    Up,
    Down,
}

/// Built-in compact 8×8 status & weather icons for zero-asset embedded dashboards.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OdlBuiltinIcon {
    Bell,
    Battery,
    Wifi,
    Alert,
    Check,
    Clock,
    Sun,
    Cloud,
    Rain,
    Thermometer,
}

impl OdlBuiltinIcon {
    pub const fn bitmap_8x8(self) -> [u8; 8] {
        match self {
            Self::Bell => [0x18, 0x3C, 0x3C, 0x3C, 0x7E, 0x7E, 0x00, 0x18],
            Self::Battery => [0x3C, 0x7E, 0x42, 0x5A, 0x5A, 0x5A, 0x7E, 0x00],
            Self::Wifi => [0x00, 0x3C, 0x42, 0x18, 0x24, 0x00, 0x18, 0x00],
            Self::Alert => [0x18, 0x18, 0x3C, 0x3C, 0x7E, 0x66, 0x7E, 0x00],
            Self::Check => [0x00, 0x01, 0x03, 0x86, 0xCC, 0x78, 0x30, 0x00],
            Self::Clock => [0x3C, 0x42, 0x99, 0x91, 0x9F, 0x81, 0x42, 0x3C],
            Self::Sun => [0x18, 0x99, 0x3C, 0x7E, 0x7E, 0x3C, 0x99, 0x18],
            Self::Cloud => [0x00, 0x1C, 0x3E, 0x7F, 0xFF, 0xFF, 0x7E, 0x00],
            Self::Rain => [0x1C, 0x3E, 0x7F, 0x7E, 0x00, 0x48, 0x90, 0x24],
            Self::Thermometer => [0x18, 0x24, 0x24, 0x2C, 0x2C, 0x7E, 0x7E, 0x3C],
        }
    }
}

/// Source pixel format for pre-decoded [`OdlImage`] payloads.
///
/// By construction the renderer performs zero network or filesystem I/O.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OdlImageFormat {
    /// 1 byte per pixel canonical palette index.
    Indexed,
    /// 3 bytes per pixel (`R, G, B`).
    Rgb888,
    /// 1 bit per pixel MSB-first row-padded (`1` = foreground, `0` = transparent/bg).
    Mono1Bpp { fg: OdlColor, bg: OdlColor },
}

/// Rendering style for [`OdlPlot`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OdlPlotStyle {
    #[default]
    Line,
    Bar,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OdlText<'a> {
    pub x: OdlCoord,
    pub y: OdlCoord,
    pub text: &'a str,
    pub scale: u8,
    pub color: OdlColor,
    pub anchor: OdlAnchor,
    pub max_width: Option<u16>,
    pub ellipsis: bool,
    pub y_padding: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OdlMultiline<'a> {
    pub x: OdlCoord,
    pub y: OdlCoord,
    pub text: &'a str,
    pub scale: u8,
    pub color: OdlColor,
    pub anchor: OdlAnchor,
    pub max_width: Option<u16>,
    pub line_spacing: u8,
    pub max_lines: Option<u16>,
    pub y_padding: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OdlRect {
    pub x_start: OdlCoord,
    pub y_start: OdlCoord,
    pub x_end: OdlCoord,
    pub y_end: OdlCoord,
    pub fill: OdlColor,
    pub outline: OdlColor,
    pub width: u16,
    pub radius: u16,
    pub y_padding: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OdlLine {
    pub x_start: OdlCoord,
    pub y_start: OdlCoord,
    pub x_end: OdlCoord,
    pub y_end: OdlCoord,
    pub fill: OdlColor,
    pub width: u16,
    pub y_padding: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OdlCircle {
    pub x: OdlCoord,
    pub y: OdlCoord,
    pub radius: u16,
    pub fill: OdlColor,
    pub outline: OdlColor,
    pub width: u16,
    pub y_padding: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OdlProgressBar {
    pub x_start: OdlCoord,
    pub y_start: OdlCoord,
    pub x_end: OdlCoord,
    pub y_end: OdlCoord,
    pub percent: u8,
    pub direction: OdlProgressDirection,
    pub background: OdlColor,
    pub fill: OdlColor,
    pub outline: OdlColor,
    pub width: u16,
    pub show_percentage: bool,
    pub y_padding: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OdlIconSource<'a> {
    Builtin(OdlBuiltinIcon),
    /// 1-bit MSB-first row-padded alpha mask (`ceil(width / 8) * height` bytes).
    Mask1Bpp {
        width: u16,
        height: u16,
        bytes: &'a [u8],
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OdlIcon<'a> {
    pub x: OdlCoord,
    pub y: OdlCoord,
    pub source: OdlIconSource<'a>,
    pub scale: u8,
    pub color: OdlColor,
    pub anchor: OdlAnchor,
    pub y_padding: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OdlImage<'a> {
    pub x: OdlCoord,
    pub y: OdlCoord,
    pub width: u16,
    pub height: u16,
    pub format: OdlImageFormat,
    pub data: &'a [u8],
    pub anchor: OdlAnchor,
    pub y_padding: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OdlPlot<'a> {
    pub x_start: OdlCoord,
    pub y_start: OdlCoord,
    pub x_end: OdlCoord,
    pub y_end: OdlCoord,
    pub values: &'a [i32],
    pub min_val: Option<i32>,
    pub max_val: Option<i32>,
    pub style: OdlPlotStyle,
    pub color: OdlColor,
    pub accent_color: OdlColor,
    pub accent_threshold: Option<i32>,
    pub grid_color: OdlColor,
    pub show_grid: bool,
    pub line_width: u16,
    pub y_padding: i32,
}

/// Error-correction level for [`OdlQrCode`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OdlQrEcc {
    Low,
    #[default]
    Medium,
    Quartile,
    High,
}

/// ISO/IEC 18004 QR code element rendered via `qrcodegen-no-heap`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OdlQrCode<'a> {
    pub x: OdlCoord,
    pub y: OdlCoord,
    /// UTF-8 payload to encode. Empty or oversized payloads fail closed (render nothing).
    pub data: &'a str,
    /// Target bounding square side length in pixels.
    pub box_size: u16,
    /// Quiet-zone border in QR modules on each side (ISO/IEC 18004 standard is `4`).
    pub quiet_zone: u8,
    /// Foreground (dark module) color.
    pub color: OdlColor,
    /// Background (light module & quiet zone) color.
    pub background: OdlColor,
    /// Error-correction level (defaults to [`OdlQrEcc::Medium`]).
    pub ecc: OdlQrEcc,
    pub anchor: OdlAnchor,
    pub y_padding: i32,
}

/// Core ODL scene element.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OdlElement<'a> {
    Text(OdlText<'a>),
    Multiline(OdlMultiline<'a>),
    Rectangle(OdlRect),
    Line(OdlLine),
    Circle(OdlCircle),
    ProgressBar(OdlProgressBar),
    Icon(OdlIcon<'a>),
    Image(OdlImage<'a>),
    Plot(OdlPlot<'a>),
    QrCode(OdlQrCode<'a>),
}
