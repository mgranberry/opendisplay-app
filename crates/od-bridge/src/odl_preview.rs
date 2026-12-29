//! Stateless pixel-exact ODL preview renderer over `od-imaging::odl` (`FE-3`).
//!
//! Translates `flutter_rust_bridge` DTOs into `od-imaging::odl::OdlScene` and
//! renders directly to `RGBA8888` via `OdlScene::render_to_rgba8888` so Flutter
//! Studio's `PhysicalEpaperPreview` displays the exact panel-quantized pixels.

use od_imaging::odl::{
    OdlAnchor, OdlBuiltinIcon, OdlCircle, OdlColor, OdlCoord, OdlElement, OdlIcon, OdlIconSource,
    OdlLine, OdlMultiline, OdlPlot, OdlPlotStyle, OdlProgressBar, OdlProgressDirection, OdlQrCode,
    OdlQrEcc, OdlRect, OdlScene, OdlText,
};
use od_imaging::ColorScheme;

/// One ODL element passed across FRB for WYSIWYG RGBA8888 rendering.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OdlPreviewElement {
    /// Element kind: `"text"`, `"multiline"`, `"rectangle"`, `"line"`, `"circle"`,
    /// `"progress_bar"`, `"icon"`, `"plot"`, or `"qrcode"`.
    pub kind: String,
    pub x: i32,
    pub y: i32,
    pub x_end: Option<i32>,
    pub y_end: Option<i32>,
    pub text: Option<String>,
    /// Approximate font or icon pixel size (mapped to integer bitmap scale).
    pub size: Option<u16>,
    pub color: Option<String>,
    pub fill: Option<String>,
    pub outline: Option<String>,
    pub background: Option<String>,
    pub anchor: Option<String>,
    pub stroke_width: Option<u16>,
    pub radius: Option<u16>,
    pub max_width: Option<u16>,
    pub line_spacing: Option<u8>,
    pub max_lines: Option<u16>,
    pub percent: Option<u8>,
    pub direction: Option<String>,
    pub show_percentage: Option<bool>,
    pub icon_name: Option<String>,
    pub plot_values: Option<Vec<i32>>,
    pub plot_style: Option<String>,
    pub show_grid: Option<bool>,
}

/// Request payload for [`render_odl_preview_rgba`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OdlPreviewRequest {
    pub width: u16,
    pub height: u16,
    /// OpenDisplay wire `ColorScheme` value (`0=Mono`, `1=BWR`, `2=BWY`, `3=BWRY`,
    /// `4=Spectra6`, `5=Gray4`, `6=Gray16`, `7=SevenColor`).
    pub color_scheme_wire: u8,
    pub background: String,
    pub elements: Vec<OdlPreviewElement>,
}

/// Rendered `RGBA8888` ODL preview response.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OdlPreviewResponse {
    pub width: u16,
    pub height: u16,
    pub rgba: Vec<u8>,
    pub rendered_elements: u32,
}

fn parse_color_or(raw: Option<&str>, default: OdlColor) -> OdlColor {
    raw.and_then(OdlColor::parse).unwrap_or(default)
}

fn parse_anchor(raw: Option<&str>) -> OdlAnchor {
    raw.and_then(OdlAnchor::parse).unwrap_or(OdlAnchor::Lt)
}

fn parse_direction(raw: Option<&str>) -> OdlProgressDirection {
    match raw
        .map(str::trim)
        .unwrap_or("right")
        .to_ascii_lowercase()
        .as_str()
    {
        "left" => OdlProgressDirection::Left,
        "up" => OdlProgressDirection::Up,
        "down" => OdlProgressDirection::Down,
        _ => OdlProgressDirection::Right,
    }
}

fn size_to_text_scale(size: Option<u16>) -> u8 {
    let px = size.unwrap_or(16).max(8);
    ((px + 5) / 10).clamp(1, 8) as u8
}

fn size_to_icon_scale(size: Option<u16>) -> u8 {
    let px = size.unwrap_or(24).max(8);
    ((px + 4) / 8).clamp(1, 10) as u8
}

/// Maps `mdi:*` or short icon identifiers to the closest built-in `OdlBuiltinIcon`.
fn map_builtin_icon(raw: Option<&str>) -> OdlBuiltinIcon {
    let name = raw
        .unwrap_or("mdi:weather-sunny")
        .trim()
        .to_ascii_lowercase();
    let stripped = name.strip_prefix("mdi:").unwrap_or(&name);
    if stripped.contains("rain")
        || stripped.contains("pouring")
        || stripped.contains("snow")
        || stripped.contains("water")
    {
        OdlBuiltinIcon::Rain
    } else if stripped.contains("cloud") || stripped.contains("fog") || stripped.contains("wind") {
        OdlBuiltinIcon::Cloud
    } else if stripped.contains("sun") || stripped.contains("clear") || stripped.contains("day") {
        OdlBuiltinIcon::Sun
    } else if stripped.contains("therm") || stripped.contains("temp") {
        OdlBuiltinIcon::Thermometer
    } else if stripped.contains("batt") || stripped.contains("power") || stripped.contains("flash")
    {
        OdlBuiltinIcon::Battery
    } else if stripped.contains("wifi") || stripped.contains("signal") || stripped.contains("net") {
        OdlBuiltinIcon::Wifi
    } else if stripped.contains("bell") || stripped.contains("notif") || stripped.contains("alarm")
    {
        OdlBuiltinIcon::Bell
    } else if stripped.contains("alert") || stripped.contains("warn") || stripped.contains("error")
    {
        OdlBuiltinIcon::Alert
    } else if stripped.contains("check") || stripped.contains("ok") || stripped.contains("home") {
        OdlBuiltinIcon::Check
    } else if stripped.contains("clock") || stripped.contains("time") || stripped.contains("cal") {
        OdlBuiltinIcon::Clock
    } else {
        OdlBuiltinIcon::Sun
    }
}

/// Renders an ODL scene into an `RGBA8888` buffer using `od-imaging::odl::OdlScene`.
pub fn render_odl_preview_rgba(req: OdlPreviewRequest) -> Result<OdlPreviewResponse, String> {
    if req.width == 0 || req.height == 0 {
        return Err("ODL preview dimensions must be non-zero".to_owned());
    }
    let scheme =
        ColorScheme::from_display_config(req.color_scheme_wire).unwrap_or(ColorScheme::Mono1Bpp);
    let bg = OdlColor::parse(&req.background).unwrap_or(OdlColor::White);

    let mut elements: Vec<OdlElement<'_>> = Vec::with_capacity(req.elements.len() + 8);
    for el in &req.elements {
        match el.kind.trim().to_ascii_lowercase().as_str() {
            "text" => {
                let text = el.text.as_deref().unwrap_or("");
                elements.push(OdlElement::Text(OdlText {
                    x: OdlCoord::Px(el.x),
                    y: OdlCoord::Px(el.y),
                    text,
                    scale: size_to_text_scale(el.size),
                    color: parse_color_or(el.color.as_deref(), OdlColor::Black),
                    anchor: parse_anchor(el.anchor.as_deref()),
                    max_width: el.max_width,
                    ellipsis: true,
                    y_padding: 0,
                }));
            }
            "multiline" => {
                let text = el.text.as_deref().unwrap_or("");
                elements.push(OdlElement::Multiline(OdlMultiline {
                    x: OdlCoord::Px(el.x),
                    y: OdlCoord::Px(el.y),
                    text,
                    scale: size_to_text_scale(el.size),
                    color: parse_color_or(el.color.as_deref(), OdlColor::Black),
                    anchor: parse_anchor(el.anchor.as_deref()),
                    max_width: el.max_width,
                    line_spacing: el.line_spacing.unwrap_or(4),
                    max_lines: el.max_lines,
                    y_padding: 0,
                }));
            }
            "rectangle" | "rect" => {
                let x_end = el.x_end.unwrap_or(el.x.saturating_add(80));
                let y_end = el.y_end.unwrap_or(el.y.saturating_add(40));
                elements.push(OdlElement::Rectangle(OdlRect {
                    x_start: OdlCoord::Px(el.x),
                    y_start: OdlCoord::Px(el.y),
                    x_end: OdlCoord::Px(x_end),
                    y_end: OdlCoord::Px(y_end),
                    fill: parse_color_or(el.fill.as_deref(), OdlColor::Transparent),
                    outline: parse_color_or(
                        el.outline.as_deref().or(el.color.as_deref()),
                        OdlColor::Black,
                    ),
                    width: el.stroke_width.unwrap_or(1),
                    radius: el.radius.unwrap_or(0),
                    y_padding: 0,
                }));
            }
            "line" => {
                let x_end = el.x_end.unwrap_or(el.x.saturating_add(100));
                let y_end = el.y_end.unwrap_or(el.y);
                elements.push(OdlElement::Line(OdlLine {
                    x_start: OdlCoord::Px(el.x),
                    y_start: OdlCoord::Px(el.y),
                    x_end: OdlCoord::Px(x_end),
                    y_end: OdlCoord::Px(y_end),
                    fill: parse_color_or(
                        el.fill.as_deref().or(el.color.as_deref()),
                        OdlColor::Black,
                    ),
                    width: el.stroke_width.unwrap_or(2),
                    y_padding: 0,
                }));
            }
            "circle" => {
                elements.push(OdlElement::Circle(OdlCircle {
                    x: OdlCoord::Px(el.x),
                    y: OdlCoord::Px(el.y),
                    radius: el.radius.unwrap_or(18),
                    fill: parse_color_or(el.fill.as_deref(), OdlColor::Transparent),
                    outline: parse_color_or(
                        el.outline.as_deref().or(el.color.as_deref()),
                        OdlColor::Black,
                    ),
                    width: el.stroke_width.unwrap_or(2),
                    y_padding: 0,
                }));
            }
            "progress_bar" => {
                let x_end = el.x_end.unwrap_or(el.x.saturating_add(140));
                let y_end = el.y_end.unwrap_or(el.y.saturating_add(20));
                elements.push(OdlElement::ProgressBar(OdlProgressBar {
                    x_start: OdlCoord::Px(el.x),
                    y_start: OdlCoord::Px(el.y),
                    x_end: OdlCoord::Px(x_end),
                    y_end: OdlCoord::Px(y_end),
                    percent: el.percent.unwrap_or(50).min(100),
                    direction: parse_direction(el.direction.as_deref()),
                    background: parse_color_or(el.background.as_deref(), OdlColor::White),
                    fill: parse_color_or(
                        el.fill.as_deref().or(el.color.as_deref()),
                        OdlColor::Accent,
                    ),
                    outline: parse_color_or(el.outline.as_deref(), OdlColor::Black),
                    width: el.stroke_width.unwrap_or(1),
                    show_percentage: el.show_percentage.unwrap_or(true),
                    y_padding: 0,
                }));
            }
            "icon" => {
                elements.push(OdlElement::Icon(OdlIcon {
                    x: OdlCoord::Px(el.x),
                    y: OdlCoord::Px(el.y),
                    source: OdlIconSource::Builtin(map_builtin_icon(el.icon_name.as_deref())),
                    scale: size_to_icon_scale(el.size),
                    color: parse_color_or(el.color.as_deref(), OdlColor::Black),
                    anchor: parse_anchor(el.anchor.as_deref()),
                    y_padding: 0,
                }));
            }
            "plot" => {
                let x_end = el.x_end.unwrap_or(el.x.saturating_add(200));
                let y_end = el.y_end.unwrap_or(el.y.saturating_add(80));
                let values = el.plot_values.as_deref().unwrap_or(&[]);
                let style = match el
                    .plot_style
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("line")
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "bar" => OdlPlotStyle::Bar,
                    _ => OdlPlotStyle::Line,
                };
                let color = parse_color_or(el.color.as_deref(), OdlColor::Accent);
                elements.push(OdlElement::Plot(OdlPlot {
                    x_start: OdlCoord::Px(el.x),
                    y_start: OdlCoord::Px(el.y),
                    x_end: OdlCoord::Px(x_end),
                    y_end: OdlCoord::Px(y_end),
                    values,
                    min_val: None,
                    max_val: None,
                    style,
                    color,
                    accent_color: color,
                    accent_threshold: None,
                    grid_color: OdlColor::HalfBlack,
                    show_grid: el.show_grid.unwrap_or(true),
                    line_width: el.stroke_width.unwrap_or(2),
                    y_padding: 0,
                }));
            }
            "qrcode" => {
                let box_size = el.size.unwrap_or(64).clamp(24, 512);
                let data = el.text.as_deref().unwrap_or("");
                elements.push(OdlElement::QrCode(OdlQrCode {
                    x: OdlCoord::Px(el.x),
                    y: OdlCoord::Px(el.y),
                    data,
                    box_size,
                    quiet_zone: 4,
                    color: parse_color_or(el.color.as_deref(), OdlColor::Black),
                    background: parse_color_or(el.background.as_deref(), OdlColor::White),
                    ecc: OdlQrEcc::Medium,
                    anchor: parse_anchor(el.anchor.as_deref()),
                    y_padding: 0,
                }));
            }
            other => {
                return Err(format!("unsupported ODL preview element kind '{other}'"));
            }
        }
    }

    let scene = OdlScene::new(req.width, req.height, bg, &elements)
        .map_err(|err| format!("invalid ODL scene: {err:?}"))?;
    let total_bytes = usize::from(req.width)
        .checked_mul(usize::from(req.height))
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "ODL preview buffer size overflow".to_owned())?;
    let mut rgba = vec![0u8; total_bytes];
    scene
        .render_to_rgba8888(scheme, &mut rgba)
        .map_err(|err| format!("failed to render ODL scene: {err:?}"))?;

    Ok(OdlPreviewResponse {
        width: req.width,
        height: req.height,
        rgba,
        rendered_elements: req.elements.len() as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_element(kind: &str) -> OdlPreviewElement {
        OdlPreviewElement {
            kind: kind.to_owned(),
            x: 0,
            y: 0,
            x_end: None,
            y_end: None,
            text: None,
            size: None,
            color: None,
            fill: None,
            outline: None,
            background: None,
            anchor: None,
            stroke_width: None,
            radius: None,
            max_width: None,
            line_spacing: None,
            max_lines: None,
            percent: None,
            direction: None,
            show_percentage: None,
            icon_name: None,
            plot_values: None,
            plot_style: None,
            show_grid: None,
        }
    }

    #[test]
    fn renders_text_progress_bar_icon_plot_and_hex_color_on_bwr() {
        let mut text = empty_element("text");
        text.x = 8;
        text.y = 8;
        text.text = Some("21.4 C".to_owned());
        text.size = Some(24);
        text.color = Some("accent".to_owned());

        let mut bar = empty_element("progress_bar");
        bar.x = 8;
        bar.y = 44;
        bar.x_end = Some(140);
        bar.y_end = Some(60);
        bar.percent = Some(75);
        bar.fill = Some("#C82829".to_owned());
        bar.outline = Some("black".to_owned());

        let mut icon = empty_element("icon");
        icon.x = 160;
        icon.y = 8;
        icon.icon_name = Some("mdi:weather-sunny".to_owned());
        icon.size = Some(24);
        icon.color = Some("black".to_owned());

        let mut plot = empty_element("plot");
        plot.x = 8;
        plot.y = 70;
        plot.x_end = Some(190);
        plot.y_end = Some(118);
        plot.color = Some("red".to_owned());
        plot.plot_values = Some(vec![19, 20, 21, 22, 21, 20, 23]);

        let resp = render_odl_preview_rgba(OdlPreviewRequest {
            width: 200,
            height: 128,
            color_scheme_wire: 1, // BWR
            background: "white".to_owned(),
            elements: vec![text, bar, icon, plot],
        })
        .expect("valid BWR ODL scene must render");

        assert_eq!(resp.width, 200);
        assert_eq!(resp.height, 128);
        assert_eq!(resp.rendered_elements, 4);
        assert_eq!(resp.rgba.len(), 200 * 128 * 4);

        // White background pixel at (0, 0) matches OdlColor::palette_index_to_rgba(BWR, 1)
        assert_eq!(&resp.rgba[0..4], &[0xF8, 0xF6, 0xF1, 0xFF]);
        // Must contain BWR accent red pixels ([0xC8, 0x28, 0x29, 0xFF]) from text/bar/plot
        let has_red = resp
            .rgba
            .as_chunks::<4>()
            .0
            .contains(&[0xC8, 0x28, 0x29, 0xFF]);
        assert!(has_red, "expected BWR red ink pixels in rendered RGBA");
    }

    #[test]
    fn rejects_zero_dimensions_and_unknown_kind() {
        let err = render_odl_preview_rgba(OdlPreviewRequest {
            width: 0,
            height: 100,
            color_scheme_wire: 0,
            background: "white".to_owned(),
            elements: vec![],
        })
        .expect_err("zero width must fail");
        assert!(err.contains("non-zero"));

        let err = render_odl_preview_rgba(OdlPreviewRequest {
            width: 100,
            height: 100,
            color_scheme_wire: 0,
            background: "white".to_owned(),
            elements: vec![empty_element("unknown_widget")],
        })
        .expect_err("unknown kind must fail");
        assert!(err.contains("unsupported ODL preview element kind"));
    }

    #[test]
    fn qrcode_preview_renders_real_finders_quiet_zone_and_distinct_payloads() {
        const FINDER_7X7: [[bool; 7]; 7] = [
            [true, true, true, true, true, true, true],
            [true, false, false, false, false, false, true],
            [true, false, true, true, true, false, true],
            [true, false, true, true, true, false, true],
            [true, false, true, true, true, false, true],
            [true, false, false, false, false, false, true],
            [true, true, true, true, true, true, true],
        ];

        let make_qr = |payload: Option<&str>, color: Option<&str>| {
            let mut qr = empty_element("qrcode");
            qr.x = 4;
            qr.y = 4;
            qr.size = Some(66); // Version 2 (25×25) + 4-module quiet zone -> 33*2 = 66 px
            qr.text = payload.map(str::to_owned);
            qr.color = color.map(str::to_owned);
            qr.background = Some("white".to_owned());
            qr
        };

        let resp_url = render_odl_preview_rgba(OdlPreviewRequest {
            width: 76,
            height: 76,
            color_scheme_wire: 0,
            background: "white".to_owned(),
            elements: vec![make_qr(Some("https://opendisplay.org"), Some("black"))],
        })
        .expect("QR preview must render");

        let resp_hello = render_odl_preview_rgba(OdlPreviewRequest {
            width: 76,
            height: 76,
            color_scheme_wire: 0,
            background: "white".to_owned(),
            elements: vec![make_qr(Some("HELLO WORLD"), Some("black"))],
        })
        .expect("second QR preview must render");

        assert_ne!(
            resp_url.rgba, resp_hello.rgba,
            "different QR payloads must produce distinct preview pixels (not a static QR box)"
        );

        // Verify 7×7 finder patterns at top-left, top-right, bottom-left for Version 2 (25×25).
        let matrix_ox = 4usize + 4 * 2;
        let matrix_oy = 4usize + 4 * 2;
        for (fx, fy) in [(0usize, 0usize), (18, 0), (0, 18)] {
            for (dy, row) in FINDER_7X7.iter().enumerate() {
                for (dx, &expected_dark) in row.iter().enumerate() {
                    let px = matrix_ox + (fx + dx) * 2;
                    let py = matrix_oy + (fy + dy) * 2;
                    let idx = (py * 76 + px) * 4;
                    let expected_rgba = if expected_dark {
                        [0x17, 0x16, 0x15, 0xFF]
                    } else {
                        [0xF8, 0xF6, 0xF1, 0xFF]
                    };
                    assert_eq!(
                        &resp_url.rgba[idx..idx + 4],
                        &expected_rgba,
                        "finder mismatch at ({fx}+{dx}, {fy}+{dy})"
                    );
                }
            }
        }

        // Verify custom foreground color on BWR (accent red).
        let resp_red = render_odl_preview_rgba(OdlPreviewRequest {
            width: 76,
            height: 76,
            color_scheme_wire: 1, // BWR
            background: "white".to_owned(),
            elements: vec![make_qr(Some("HELLO WORLD"), Some("red"))],
        })
        .expect("colored QR preview must render");
        assert!(
            resp_red
                .rgba
                .as_chunks::<4>()
                .0
                .contains(&[0xC8, 0x28, 0x29, 0xFF]),
            "expected BWR red QR modules"
        );

        // Empty and oversized payloads must fail closed with zero dark pixels and zero panics.
        for bad in [None, Some(""), Some(&"Z".repeat(400)[..])] {
            let resp = render_odl_preview_rgba(OdlPreviewRequest {
                width: 76,
                height: 76,
                color_scheme_wire: 0,
                background: "white".to_owned(),
                elements: vec![make_qr(bad, Some("black"))],
            })
            .expect("empty/oversized QR must fail closed cleanly");
            assert!(
                !resp
                    .rgba
                    .as_chunks::<4>()
                    .0
                    .contains(&[0x17, 0x16, 0x15, 0xFF]),
                "empty/oversized QR must not render dark modules"
            );
        }
    }
}
