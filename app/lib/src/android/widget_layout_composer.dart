import 'dart:convert';
import 'dart:ui' as ui;

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';

import '../mock/studio_mocks.dart';

enum LayoutItemKind { widget, notification }

/// Normalized rectangle on a target e-paper display canvas representing either
/// a bound Android `AppWidget` or a mirrored notification card.
@immutable
class WidgetLayoutItem {
  const WidgetLayoutItem({
    required this.id,
    required this.kind,
    required this.sourceId,
    required this.label,
    required this.x,
    required this.y,
    required this.w,
    required this.h,
    this.privacyFilter = MirrorPrivacyFilter.full,
  });

  static const double minWidth = 0.20;
  static const double minHeight = 0.15;
  static const double gridStep = 0.05;

  final String id;
  final LayoutItemKind kind;
  final String sourceId;
  final String label;
  final double x;
  final double y;
  final double w;
  final double h;
  final MirrorPrivacyFilter privacyFilter;

  static double _snap(double value, bool snap) {
    if (!snap) return value;
    return (value / gridStep).round() * gridStep;
  }

  /// Clamps position and size strictly inside `[0.0, 1.0]`.
  WidgetLayoutItem normalized() {
    final nw = w.clamp(minWidth, 1.0);
    final nh = h.clamp(minHeight, 1.0);
    final nx = x.clamp(0.0, 1.0 - nw);
    final ny = y.clamp(0.0, 1.0 - nh);
    return copyWith(x: nx, y: ny, w: nw, h: nh);
  }

  WidgetLayoutItem moveBy(double dx, double dy, {bool snap = false}) {
    final nx = _snap(x + dx, snap).clamp(0.0, 1.0 - w);
    final ny = _snap(y + dy, snap).clamp(0.0, 1.0 - h);
    return copyWith(x: nx, y: ny);
  }

  WidgetLayoutItem resizeBy(double dw, double dh, {bool snap = false}) {
    final maxW = 1.0 - x;
    final maxH = 1.0 - y;
    final nw = _snap(w + dw, snap).clamp(minWidth, maxW);
    final nh = _snap(h + dh, snap).clamp(minHeight, maxH);
    return copyWith(w: nw, h: nh);
  }

  /// Computes integer pixel bounds on a [canvasWidth] x [canvasHeight] panel.
  ({int left, int top, int width, int height}) pixelRect(
    int canvasWidth,
    int canvasHeight,
  ) {
    final clamped = normalized();
    final left = (clamped.x * canvasWidth).round().clamp(0, canvasWidth - 1);
    final top = (clamped.y * canvasHeight).round().clamp(0, canvasHeight - 1);
    final width = (clamped.w * canvasWidth).round().clamp(
      1,
      canvasWidth - left,
    );
    final height = (clamped.h * canvasHeight).round().clamp(
      1,
      canvasHeight - top,
    );
    return (left: left, top: top, width: width, height: height);
  }

  WidgetLayoutItem copyWith({
    String? label,
    double? x,
    double? y,
    double? w,
    double? h,
    MirrorPrivacyFilter? privacyFilter,
  }) {
    return WidgetLayoutItem(
      id: id,
      kind: kind,
      sourceId: sourceId,
      label: label ?? this.label,
      x: x ?? this.x,
      y: y ?? this.y,
      w: w ?? this.w,
      h: h ?? this.h,
      privacyFilter: privacyFilter ?? this.privacyFilter,
    );
  }

  Map<String, Object?> toJson() => {
    'id': id,
    'kind': kind.name,
    'sourceId': sourceId,
    'label': label,
    'x': x,
    'y': y,
    'w': w,
    'h': h,
    'privacyFilter': privacyFilter.name,
  };

  factory WidgetLayoutItem.fromJson(Map<String, Object?> json) {
    final kindStr = json['kind'] as String? ?? 'widget';
    final privacyStr = json['privacyFilter'] as String? ?? 'full';
    return WidgetLayoutItem(
      id: (json['id'] as String?) ?? '',
      kind: kindStr == 'notification'
          ? LayoutItemKind.notification
          : LayoutItemKind.widget,
      sourceId: (json['sourceId'] as String?) ?? '',
      label: (json['label'] as String?) ?? 'Item',
      x: ((json['x'] as num?)?.toDouble() ?? 0.0),
      y: ((json['y'] as num?)?.toDouble() ?? 0.0),
      w: ((json['w'] as num?)?.toDouble() ?? 0.5),
      h: ((json['h'] as num?)?.toDouble() ?? 0.5),
      privacyFilter: MirrorPrivacyFilter.values.firstWhere(
        (p) => p.name == privacyStr,
        orElse: () => MirrorPrivacyFilter.icon,
      ),
    ).normalized();
  }
}

/// Ordered z-stack of [WidgetLayoutItem]s representing one saved e-paper
/// dashboard layout.
@immutable
class WidgetLayoutBoard {
  WidgetLayoutBoard({
    required this.id,
    required this.name,
    required List<WidgetLayoutItem> items,
  }) : items = List.unmodifiable(items);

  static const String defaultId = 'default';

  final String id;
  final String name;
  final List<WidgetLayoutItem> items;

  WidgetLayoutBoard copyWith({
    String? name,
    List<WidgetLayoutItem>? items,
  }) {
    return WidgetLayoutBoard(
      id: id,
      name: name ?? this.name,
      items: items ?? this.items,
    );
  }

  WidgetLayoutBoard upsertItem(WidgetLayoutItem item) {
    final normalized = item.normalized();
    final idx = items.indexWhere((it) => it.id == normalized.id);
    if (idx < 0) {
      return copyWith(items: [...items, normalized]);
    }
    final next = List<WidgetLayoutItem>.of(items)..[idx] = normalized;
    return copyWith(items: next);
  }

  WidgetLayoutBoard removeItem(String itemId) {
    return copyWith(items: items.where((it) => it.id != itemId).toList());
  }

  WidgetLayoutBoard bringToFront(String itemId) {
    final idx = items.indexWhere((it) => it.id == itemId);
    if (idx < 0 || idx == items.length - 1) return this;
    final next = List<WidgetLayoutItem>.of(items);
    final item = next.removeAt(idx);
    next.add(item);
    return copyWith(items: next);
  }

  WidgetLayoutBoard sendToBack(String itemId) {
    final idx = items.indexWhere((it) => it.id == itemId);
    if (idx <= 0) return this;
    final next = List<WidgetLayoutItem>.of(items);
    final item = next.removeAt(idx);
    next.insert(0, item);
    return copyWith(items: next);
  }

  Map<String, Object?> toJson() => {
    'id': id,
    'name': name,
    'items': items.map((it) => it.toJson()).toList(growable: false),
  };

  factory WidgetLayoutBoard.fromJson(Map<String, Object?> json) {
    final rawItems = json['items'];
    final parsed = <WidgetLayoutItem>[];
    if (rawItems is List<Object?>) {
      for (final entry in rawItems) {
        if (entry is Map<String, Object?>) {
          final item = WidgetLayoutItem.fromJson(entry);
          if (item.id.isNotEmpty && item.sourceId.isNotEmpty) {
            parsed.add(item);
          }
        }
      }
    }
    return WidgetLayoutBoard(
      id: (json['id'] as String?) ?? defaultId,
      name: (json['name'] as String?) ?? 'Main Layout',
      items: parsed,
    );
  }
}

/// Persistence adapter for [WidgetLayoutStore].
abstract class WidgetLayoutPersistence {
  Future<String?> loadJson();
  Future<void> saveJson(String json);
}

class MethodChannelWidgetLayoutPersistence implements WidgetLayoutPersistence {
  MethodChannelWidgetLayoutPersistence({MethodChannel? channel})
    : _channel =
          channel ?? const MethodChannel('org.opendisplay.studio/device_store');

  final MethodChannel _channel;

  @override
  Future<String?> loadJson() async {
    try {
      return await _channel.invokeMethod<String>('loadWidgetLayouts');
    } on MissingPluginException {
      return null;
    } on PlatformException {
      return null;
    }
  }

  @override
  Future<void> saveJson(String json) async {
    try {
      await _channel.invokeMethod<bool>('saveWidgetLayouts', {'json': json});
    } on MissingPluginException {
      // Non-Android / unit test host.
    } on PlatformException {
      // Best-effort persistence.
    }
  }
}

/// Persisted store of editable multi-widget dashboard layouts.
class WidgetLayoutStore extends ChangeNotifier {
  WidgetLayoutStore({WidgetLayoutPersistence? persistence})
    : _persistence = persistence ?? MethodChannelWidgetLayoutPersistence();

  final WidgetLayoutPersistence _persistence;
  final Map<String, WidgetLayoutBoard> _boards = {};
  bool _loaded = false;
  bool _disposed = false;

  bool get isLoaded => _loaded;
  List<WidgetLayoutBoard> get boards => _boards.values.toList(growable: false);

  WidgetLayoutBoard get defaultBoard =>
      _boards[WidgetLayoutBoard.defaultId] ??
      WidgetLayoutBoard(
        id: WidgetLayoutBoard.defaultId,
        name: 'Dashboard Layout',
        items: const [],
      );

  WidgetLayoutBoard? boardForId(String id) => _boards[id];

  void _safeNotify() {
    if (!_disposed) {
      notifyListeners();
    }
  }

  Future<void> load() async {
    final raw = await _persistence.loadJson();
    if (_disposed) return;
    _boards.clear();
    if (raw != null && raw.isNotEmpty) {
      try {
        final decoded = jsonDecode(raw);
        if (decoded is List<Object?>) {
          for (final entry in decoded) {
            if (entry is Map<String, Object?>) {
              final board = WidgetLayoutBoard.fromJson(entry);
              if (board.id.isNotEmpty) {
                _boards[board.id] = board;
              }
            }
          }
        }
      } catch (_) {
        // Ignore corrupt stored JSON rather than crashing startup.
      }
    }
    _loaded = true;
    _safeNotify();
  }

  Future<void> saveBoard(WidgetLayoutBoard board) async {
    _boards[board.id] = board;
    _safeNotify();
    final encoded = jsonEncode(
      _boards.values.map((b) => b.toJson()).toList(growable: false),
    );
    await _persistence.saveJson(encoded);
  }

  Future<void> removeBoard(String id) async {
    if (_boards.remove(id) == null) return;
    _safeNotify();
    final encoded = jsonEncode(
      _boards.values.map((b) => b.toJson()).toList(growable: false),
    );
    await _persistence.saveJson(encoded);
  }

  @override
  void dispose() {
    _disposed = true;
    super.dispose();
  }
}

Future<ui.Image?> _decodePng(Uint8List? bytes) async {
  if (bytes == null || bytes.isEmpty) return null;
  ui.Codec? codec;
  try {
    codec = await ui.instantiateImageCodec(bytes);
    final frame = await codec.getNextFrame();
    return frame.image;
  } catch (_) {
    return null;
  } finally {
    codec?.dispose();
  }
}

/// Composites every item in [board] onto a white e-paper PNG at exact pixel
/// dimensions ([width] x [height]) using the rendered PNGs in [itemPngs].
Future<Uint8List> composeLayoutPng(
  WidgetLayoutBoard board, {
  required int width,
  required int height,
  required Map<String, Uint8List> itemPngs,
}) async {
  final w = width.clamp(64, 1600);
  final h = height.clamp(64, 1600);
  final recorder = ui.PictureRecorder();
  final canvas = ui.Canvas(
    recorder,
    ui.Rect.fromLTWH(0, 0, w.toDouble(), h.toDouble()),
  );
  canvas.drawRect(
    ui.Rect.fromLTWH(0, 0, w.toDouble(), h.toDouble()),
    ui.Paint()..color = const ui.Color(0xFFFFFFFF),
  );

  final decodedImages = <ui.Image>[];
  ui.Picture? recorded;
  ui.Image? rendered;
  try {
    for (final item in board.items) {
      final bytes = itemPngs[item.id];
      final img = await _decodePng(bytes);
      if (img == null) continue;
      decodedImages.add(img);
      final rect = item.pixelRect(w, h);
      final dst = Rect.fromLTWH(
        rect.left.toDouble(),
        rect.top.toDouble(),
        rect.width.toDouble(),
        rect.height.toDouble(),
      );
      canvas.drawRect(dst, ui.Paint()..color = const ui.Color(0xFFFFFFFF));

      final srcW = img.width.toDouble();
      final srcH = img.height.toDouble();
      if (srcW > 0 && srcH > 0) {
        final fit = (dst.width / srcW) < (dst.height / srcH)
            ? (dst.width / srcW)
            : (dst.height / srcH);
        final drawW = srcW * fit;
        final drawH = srcH * fit;
        final left = dst.left + (dst.width - drawW) / 2.0;
        final top = dst.top + (dst.height - drawH) / 2.0;
        canvas.drawImageRect(
          img,
          ui.Rect.fromLTWH(0, 0, srcW, srcH),
          ui.Rect.fromLTWH(left, top, drawW, drawH),
          ui.Paint()..filterQuality = ui.FilterQuality.high,
        );
      }
    }

    recorded = recorder.endRecording();
    rendered = await recorded.toImage(w, h);
    final byteData = await rendered.toByteData(format: ui.ImageByteFormat.png);
    if (byteData == null) {
      throw StateError('Failed to encode composed layout PNG');
    }
    return byteData.buffer.asUint8List();
  } finally {
    for (final img in decodedImages) {
      img.dispose();
    }
    rendered?.dispose();
    recorded?.dispose();
  }
}
