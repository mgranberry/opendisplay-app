import 'package:flutter/foundation.dart';

import '../rust/odl_preview.dart' as frb_odl;
import 'ha_rest_client.dart';

/// Quick hardware panel presets for offline or multi-tag HA ODL authoring.
@immutable
class HaPanelPreset {
  const HaPanelPreset({
    required this.id,
    required this.label,
    required this.width,
    required this.height,
    required this.colorSchemeWire,
  });

  final String id;
  final String label;
  final int width;
  final int height;
  final int colorSchemeWire;

  static const List<HaPanelPreset> defaults = [
    HaPanelPreset(
      id: '296x128_bwr',
      label: '2.9" 296×128 BWR',
      width: 296,
      height: 128,
      colorSchemeWire: 1,
    ),
    HaPanelPreset(
      id: '400x300_bwry',
      label: '4.2" 400×300 BWRY',
      width: 400,
      height: 300,
      colorSchemeWire: 3,
    ),
    HaPanelPreset(
      id: '800x480_spectra6',
      label: '7.3" 800×480 Spectra 6',
      width: 800,
      height: 480,
      colorSchemeWire: 4,
    ),
    HaPanelPreset(
      id: '800x480_gray4',
      label: '4.26" 800×480 Gray4',
      width: 800,
      height: 480,
      colorSchemeWire: 5,
    ),
    HaPanelPreset(
      id: '480x800_mono',
      label: 'Xteink X4 480×800 Mono',
      width: 480,
      height: 800,
      colorSchemeWire: 0,
    ),
  ];
}

/// Supported ODL elements matching `odl-renderer` v0.5.10 and `od-imaging::odl`.
enum HaOdlElementType {
  text('text', 'Text / Metric'),
  multiline('multiline', 'Multiline'),
  dlimg('dlimg', 'Picture / Camera'),
  icon('icon', 'Weather / MDI Icon'),
  progressBar('progress_bar', 'Gauge / Battery Bar'),
  plot('plot', 'History Plot'),
  rectangle('rectangle', 'Rectangle'),
  circle('circle', 'Circle'),
  line('line', 'Divider Line'),
  qrcode('qrcode', 'QR Code');

  const HaOdlElementType(this.wireType, this.label);

  final String wireType;
  final String label;
}

/// Canonical ODL colors exposed in the Studio composer inspector.
const List<String> kHaOdlColorChoices = [
  'black',
  'white',
  'accent',
  'red',
  'yellow',
  'blue',
  'green',
  '#C82829',
  '#1D5BB5',
  '#247A45',
];

/// Canonical bundled fonts in `odl-renderer`.
const List<String> kHaOdlFontChoices = ['ppb.ttf', 'rbm.ttf'];

/// Common MDI icons supported by both `odl-renderer` and Rust built-in preview.
const List<String> kHaOdlIconChoices = [
  'mdi:weather-sunny',
  'mdi:weather-cloudy',
  'mdi:weather-rainy',
  'mdi:thermometer',
  'mdi:battery',
  'mdi:wifi',
  'mdi:clock-outline',
  'mdi:bell',
  'mdi:check-circle',
  'mdi:alert',
];

/// One visual ODL dashboard element that compiles both to:
/// 1. Live HA `opendisplay.drawcustom` JSON/YAML (with Jinja `{{ states(...) }}`)
/// 2. Pixel-exact Rust `od-imaging::odl::OdlScene` preview DTO (with live values)
@immutable
class HaOdlElement {
  const HaOdlElement({
    required this.id,
    required this.type,
    required this.x,
    required this.y,
    this.xEnd,
    this.yEnd,
    this.text = '',
    this.entityId,
    this.entityAttribute,
    this.prefix = '',
    this.suffix = '',
    this.fallbackPreviewValue = '21.4',
    this.font = 'ppb.ttf',
    this.size = 24,
    this.anchor = 'lt',
    this.color = 'black',
    this.fill = 'accent',
    this.outline = 'black',
    this.background = 'white',
    this.strokeWidth = 2,
    this.radius = 16,
    this.percent = 76,
    this.showPercentage = true,
    this.iconName = 'mdi:weather-sunny',
    this.plotDurationSec = 86400,
    this.plotSmooth = true,
    this.plotRoundValues = true,
    this.plotStyle = 'line',
    this.plotShowGrid = true,
    this.plotPreviewValues = const [],
    this.qrData = 'https://opendisplay.org',
    this.imageUrl = '',
    this.resizeMethod = 'contain',
    this.maxLines = 4,
  });

  final String id;
  final HaOdlElementType type;
  final int x;
  final int y;
  final int? xEnd;
  final int? yEnd;
  final String text;
  final String? entityId;
  final String? entityAttribute;
  final String prefix;
  final String suffix;
  final String fallbackPreviewValue;
  final String font;
  final int size;
  final String anchor;
  final String color;
  final String fill;
  final String outline;
  final String background;
  final int strokeWidth;
  final int radius;
  final int percent;
  final bool showPercentage;
  final String iconName;
  final int plotDurationSec;
  final bool plotSmooth;
  final bool plotRoundValues;
  final String plotStyle;
  final bool plotShowGrid;
  final List<int> plotPreviewValues;
  final String qrData;
  final String imageUrl;
  final String resizeMethod;
  final int maxLines;

  bool get hasEntityBinding => entityId != null && entityId!.trim().isNotEmpty;

  /// Resolves the image URL for a `dlimg` element from either a bound HA
  /// `camera.*`/`image.*` entity's `entity_picture` attribute or [imageUrl].
  String resolveImageUrl(Map<String, HaEntityState> liveStates) {
    if (hasEntityBinding) {
      final entity = liveStates[entityId!.trim()];
      final pic = entity?.attributeValue('entity_picture')?.toString().trim();
      if (pic != null && pic.isNotEmpty) return pic;
    }
    return imageUrl.trim();
  }

  /// Human-readable title for element chips/lists.
  String get summaryTitle {
    if (hasEntityBinding) {
      return '${type.label}: ${entityId!}';
    }
    return switch (type) {
      HaOdlElementType.text || HaOdlElementType.multiline =>
        text.trim().isEmpty ? type.label : text.trim(),
      HaOdlElementType.dlimg =>
        imageUrl.trim().isEmpty ? 'Picture' : 'Picture: ${imageUrl.trim()}',
      HaOdlElementType.icon => iconName,
      HaOdlElementType.qrcode => 'QR: $qrData',
      _ => type.label,
    };
  }

  /// Builds the Jinja template string for HA YAML / `drawcustom` when bound to
  /// an entity, or returns the static text.
  String resolveHaTemplateText() {
    if (!hasEntityBinding) return text;
    final eid = entityId!.trim();
    final attr = entityAttribute?.trim();
    final expr = (attr != null && attr.isNotEmpty)
        ? "{{ state_attr('$eid', '$attr') }}"
        : "{{ states('$eid') }}";
    return '$prefix$expr$suffix';
  }

  /// Resolves the live text value for local Rust ODL canvas preview.
  String resolvePreviewText(Map<String, HaEntityState> liveStates) {
    if (!hasEntityBinding) return text;
    final eid = entityId!.trim();
    final entity = liveStates[eid];
    String rawValue;
    if (entity != null) {
      final attr = entityAttribute?.trim();
      if (attr != null && attr.isNotEmpty) {
        final attrVal = entity.attributeValue(attr);
        rawValue = attrVal?.toString() ?? fallbackPreviewValue;
      } else {
        rawValue = entity.state;
      }
    } else {
      rawValue = fallbackPreviewValue;
    }
    return '$prefix$rawValue$suffix';
  }

  /// Resolves numeric `0..=100` progress for local Rust ODL canvas preview.
  int resolvePreviewPercent(Map<String, HaEntityState> liveStates) {
    if (!hasEntityBinding) return percent.clamp(0, 100);
    final entity = liveStates[entityId!.trim()];
    if (entity == null) return percent.clamp(0, 100);
    final parsed = double.tryParse(entity.state);
    if (parsed == null) return percent.clamp(0, 100);
    return parsed.round().clamp(0, 100);
  }

  /// Maps a live `weather.*` state into an `mdi:weather-*` icon name.
  String resolvePreviewIcon(Map<String, HaEntityState> liveStates) {
    if (!hasEntityBinding) return iconName;
    final entity = liveStates[entityId!.trim()];
    if (entity == null) return iconName;
    final st = entity.state.toLowerCase();
    if (st.contains('rain') || st.contains('pouring')) {
      return 'mdi:weather-rainy';
    }
    if (st.contains('cloud') || st.contains('fog')) {
      return 'mdi:weather-cloudy';
    }
    if (st.contains('sun') || st.contains('clear')) {
      return 'mdi:weather-sunny';
    }
    return iconName;
  }

  /// Emits the exact `opendisplay.drawcustom` payload object for this element.
  Map<String, Object?> toHaDrawcustomMap() {
    return switch (type) {
      HaOdlElementType.text => {
        'type': 'text',
        'value': resolveHaTemplateText(),
        'x': x,
        'y': y,
        'font': font,
        'size': size,
        'color': color,
        if (anchor != 'lt') 'anchor': anchor,
      },
      HaOdlElementType.multiline => {
        'type': 'multiline',
        'value': resolveHaTemplateText(),
        'x': x,
        'y': y,
        'font': font,
        'size': size,
        'color': color,
        'offset_y': size + 6,
      },
      HaOdlElementType.icon => {
        'type': 'icon',
        'value': hasEntityBinding
            ? "mdi:weather-{{ states('${entityId!.trim()}') }}"
            : iconName,
        'x': x,
        'y': y,
        'size': size,
        'color': color,
      },
      HaOdlElementType.progressBar => {
        'type': 'progress_bar',
        'x_start': x,
        'y_start': y,
        'x_end': xEnd ?? (x + 180),
        'y_end': yEnd ?? (y + 20),
        'progress': hasEntityBinding
            ? "{{ states('${entityId!.trim()}') | int(0) }}"
            : percent.clamp(0, 100),
        'fill': fill,
        'outline': outline,
        'background': background,
        'show_percentage': showPercentage,
      },
      HaOdlElementType.plot => {
        'type': 'plot',
        'x_start': x,
        'y_start': y,
        'x_end': xEnd ?? (x + 260),
        'y_end': yEnd ?? (y + 110),
        'duration': plotDurationSec,
        'round_values': plotRoundValues,
        'data': [
          {
            'entity': hasEntityBinding
                ? entityId!.trim()
                : 'sensor.indoor_temperature',
            'color': color,
            'width': strokeWidth,
            'smooth': plotSmooth,
          },
        ],
      },
      HaOdlElementType.rectangle => {
        'type': 'rectangle',
        'x_start': x,
        'y_start': y,
        'x_end': xEnd ?? (x + 100),
        'y_end': yEnd ?? (y + 44),
        'fill': fill,
        'outline': outline,
        'width': strokeWidth,
        if (radius > 0) 'radius': radius,
      },
      HaOdlElementType.circle => {
        'type': 'circle',
        'x': x,
        'y': y,
        'radius': radius,
        'fill': fill,
        'outline': outline,
        'width': strokeWidth,
      },
      HaOdlElementType.line => {
        'type': 'line',
        'x_start': x,
        'y_start': y,
        'x_end': xEnd ?? (x + 200),
        'y_end': yEnd ?? y,
        'fill': color,
        'width': strokeWidth,
      },
      HaOdlElementType.dlimg => {
        'type': 'dlimg',
        'x': x,
        'y': y,
        'xsize': ((xEnd ?? (x + 180)) - x).abs().clamp(16, 2048),
        'ysize': ((yEnd ?? (y + 120)) - y).abs().clamp(16, 2048),
        'url': hasEntityBinding
            ? "{{ state_attr('${entityId!.trim()}', 'entity_picture') }}"
            : imageUrl.trim(),
        'resize_method': resizeMethod,
      },
      HaOdlElementType.qrcode => {
        'type': 'qrcode',
        'data': hasEntityBinding ? resolveHaTemplateText() : qrData,
        'x': x,
        'y': y,
        'boxsize': (size / 20).round().clamp(2, 8),
        'color': color,
        'bgcolor': background,
      },
    };
  }

  /// Converts this element into the Rust `od-bridge` FRB DTO with live HA
  /// entity values substituted for WYSIWYG `OdlScene::render_to_rgba8888`.
  frb_odl.OdlPreviewElement toRustPreviewElement(
    Map<String, HaEntityState> liveStates,
  ) {
    return switch (type) {
      HaOdlElementType.text => frb_odl.OdlPreviewElement(
        kind: 'text',
        x: x,
        y: y,
        text: resolvePreviewText(liveStates),
        size: size,
        color: color,
        anchor: anchor,
      ),
      HaOdlElementType.multiline => frb_odl.OdlPreviewElement(
        kind: 'multiline',
        x: x,
        y: y,
        text: resolvePreviewText(liveStates),
        size: size,
        color: color,
        anchor: anchor,
        lineSpacing: 4,
      ),
      HaOdlElementType.icon => frb_odl.OdlPreviewElement(
        kind: 'icon',
        x: x,
        y: y,
        iconName: resolvePreviewIcon(liveStates),
        size: size,
        color: color,
        anchor: anchor,
      ),
      HaOdlElementType.progressBar => frb_odl.OdlPreviewElement(
        kind: 'progress_bar',
        x: x,
        y: y,
        xEnd: xEnd ?? (x + 180),
        yEnd: yEnd ?? (y + 20),
        percent: resolvePreviewPercent(liveStates),
        fill: fill,
        outline: outline,
        background: background,
        strokeWidth: 1,
        showPercentage: showPercentage,
      ),
      HaOdlElementType.dlimg => frb_odl.OdlPreviewElement(
        kind: 'rectangle',
        x: x,
        y: y,
        xEnd: xEnd ?? (x + 180),
        yEnd: yEnd ?? (y + 120),
        fill: 'white',
        outline: 'black',
        strokeWidth: 1,
      ),
      HaOdlElementType.plot => frb_odl.OdlPreviewElement(
        kind: 'plot',
        x: x,
        y: y,
        xEnd: xEnd ?? (x + 260),
        yEnd: yEnd ?? (y + 110),
        color: color,
        strokeWidth: strokeWidth,
        plotValues: Int32List.fromList(plotPreviewValues),
        plotStyle: plotStyle,
        showGrid: plotShowGrid,
      ),
      HaOdlElementType.rectangle => frb_odl.OdlPreviewElement(
        kind: 'rectangle',
        x: x,
        y: y,
        xEnd: xEnd ?? (x + 100),
        yEnd: yEnd ?? (y + 44),
        fill: fill,
        outline: outline,
        strokeWidth: strokeWidth,
        radius: radius,
      ),
      HaOdlElementType.circle => frb_odl.OdlPreviewElement(
        kind: 'circle',
        x: x,
        y: y,
        radius: radius,
        fill: fill,
        outline: outline,
        strokeWidth: strokeWidth,
      ),
      HaOdlElementType.line => frb_odl.OdlPreviewElement(
        kind: 'line',
        x: x,
        y: y,
        xEnd: xEnd ?? (x + 200),
        yEnd: yEnd ?? y,
        color: color,
        strokeWidth: strokeWidth,
      ),
      HaOdlElementType.qrcode => frb_odl.OdlPreviewElement(
        kind: 'qrcode',
        x: x,
        y: y,
        text: hasEntityBinding ? resolvePreviewText(liveStates) : qrData,
        size: size.clamp(32, 160),
        color: color,
        background: background,
      ),
    };
  }

  HaOdlElement copyWith({
    String? id,
    HaOdlElementType? type,
    int? x,
    int? y,
    int? xEnd,
    int? yEnd,
    String? text,
    String? entityId,
    bool clearEntityId = false,
    String? entityAttribute,
    bool clearEntityAttribute = false,
    String? prefix,
    String? suffix,
    String? fallbackPreviewValue,
    String? font,
    int? size,
    String? anchor,
    String? color,
    String? fill,
    String? outline,
    String? background,
    int? strokeWidth,
    int? radius,
    int? percent,
    bool? showPercentage,
    String? iconName,
    int? plotDurationSec,
    bool? plotSmooth,
    bool? plotRoundValues,
    String? plotStyle,
    bool? plotShowGrid,
    List<int>? plotPreviewValues,
    String? qrData,
    String? imageUrl,
    String? resizeMethod,
    int? maxLines,
  }) {
    return HaOdlElement(
      id: id ?? this.id,
      type: type ?? this.type,
      x: x ?? this.x,
      y: y ?? this.y,
      xEnd: xEnd ?? this.xEnd,
      yEnd: yEnd ?? this.yEnd,
      text: text ?? this.text,
      entityId: clearEntityId ? null : (entityId ?? this.entityId),
      entityAttribute: clearEntityAttribute
          ? null
          : (entityAttribute ?? this.entityAttribute),
      prefix: prefix ?? this.prefix,
      suffix: suffix ?? this.suffix,
      fallbackPreviewValue: fallbackPreviewValue ?? this.fallbackPreviewValue,
      font: font ?? this.font,
      size: size ?? this.size,
      anchor: anchor ?? this.anchor,
      color: color ?? this.color,
      fill: fill ?? this.fill,
      outline: outline ?? this.outline,
      background: background ?? this.background,
      strokeWidth: strokeWidth ?? this.strokeWidth,
      radius: radius ?? this.radius,
      percent: percent ?? this.percent,
      showPercentage: showPercentage ?? this.showPercentage,
      iconName: iconName ?? this.iconName,
      plotDurationSec: plotDurationSec ?? this.plotDurationSec,
      plotSmooth: plotSmooth ?? this.plotSmooth,
      plotRoundValues: plotRoundValues ?? this.plotRoundValues,
      plotStyle: plotStyle ?? this.plotStyle,
      plotShowGrid: plotShowGrid ?? this.plotShowGrid,
      plotPreviewValues: plotPreviewValues ?? this.plotPreviewValues,
      qrData: qrData ?? this.qrData,
      imageUrl: imageUrl ?? this.imageUrl,
      resizeMethod: resizeMethod ?? this.resizeMethod,
      maxLines: maxLines ?? this.maxLines,
    );
  }
}

/// Starter ODL dashboard templates tailored to panel dimensions.
@immutable
class HaDashboardTemplate {
  const HaDashboardTemplate({
    required this.id,
    required this.name,
    required this.description,
    required this.buildElements,
  });

  final String id;
  final String name;
  final String description;
  final List<HaOdlElement> Function(int width, int height) buildElements;

  static final List<HaDashboardTemplate> presets = [
    HaDashboardTemplate(
      id: 'climate_battery',
      name: 'Climate & Battery',
      description:
          'Live temperature, weather icon, battery gauge, and 24h plot',
      buildElements: (w, h) {
        final right = (w - 16).clamp(120, w);
        final plotBottom = (h - 14).clamp(110, h);
        return [
          const HaOdlElement(
            id: 'el_temp',
            type: HaOdlElementType.text,
            x: 16,
            y: 14,
            entityId: 'sensor.indoor_temperature',
            suffix: '°C',
            fallbackPreviewValue: '21.4',
            size: 32,
            color: 'accent',
          ),
          HaOdlElement(
            id: 'el_weather_icon',
            type: HaOdlElementType.icon,
            x: (right - 36).clamp(80, right),
            y: 14,
            iconName: 'mdi:weather-sunny',
            size: 32,
            color: 'black',
          ),
          HaOdlElement(
            id: 'el_divider',
            type: HaOdlElementType.line,
            x: 16,
            y: 54,
            xEnd: right,
            yEnd: 54,
            color: 'black',
            strokeWidth: 2,
          ),
          HaOdlElement(
            id: 'el_battery',
            type: HaOdlElementType.progressBar,
            x: 16,
            y: 66,
            xEnd: (right * 0.65).round().clamp(140, right),
            yEnd: 88,
            entityId: 'sensor.x4_battery',
            fallbackPreviewValue: '82',
            percent: 82,
            fill: 'accent',
            outline: 'black',
            showPercentage: true,
          ),
          if (h >= 160)
            HaOdlElement(
              id: 'el_plot',
              type: HaOdlElementType.plot,
              x: 16,
              y: 102,
              xEnd: right,
              yEnd: plotBottom,
              entityId: 'sensor.indoor_temperature',
              color: '#C82829',
              strokeWidth: 2,
              plotDurationSec: 86400,
              plotPreviewValues: const [19, 20, 21, 22, 23, 22, 21, 22],
            ),
        ];
      },
    ),
    HaDashboardTemplate(
      id: 'desk_status',
      name: 'Desk Status & QR',
      description: 'Status banner, calendar note, and scannable QR code',
      buildElements: (w, h) {
        final right = (w - 16).clamp(120, w);
        return [
          HaOdlElement(
            id: 'el_banner',
            type: HaOdlElementType.rectangle,
            x: 12,
            y: 12,
            xEnd: right,
            yEnd: 46,
            fill: 'accent',
            outline: 'black',
            strokeWidth: 1,
            radius: 4,
          ),
          const HaOdlElement(
            id: 'el_header',
            type: HaOdlElementType.text,
            x: 22,
            y: 20,
            text: 'STUDIO DESK',
            size: 20,
            color: 'white',
          ),
          const HaOdlElement(
            id: 'el_status',
            type: HaOdlElementType.multiline,
            x: 16,
            y: 60,
            entityId: 'calendar.work',
            entityAttribute: 'message',
            prefix: 'Next: ',
            fallbackPreviewValue: 'Design Review 14:00',
            size: 16,
            color: 'black',
          ),
          HaOdlElement(
            id: 'el_qr',
            type: HaOdlElementType.qrcode,
            x: (right - 72).clamp(16, right),
            y: (h - 84).clamp(54, h),
            size: 64,
            color: 'black',
            background: 'white',
            qrData: 'https://opendisplay.org',
          ),
        ];
      },
    ),
  ];
}
