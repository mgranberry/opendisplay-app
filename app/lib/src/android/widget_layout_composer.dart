import 'dart:async';
import 'dart:convert';
import 'dart:ui' as ui;

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';

import '../mock/studio_mocks.dart';
import 'mirror_rules.dart';

enum LayoutItemKind { widget, notification }

/// Composable notification element type for Widget Dashboards (`OD-189`).
enum NotificationPieceKind { fullCard, image, text, icon }

/// Text slice selection when [NotificationPieceKind.text] is active.
enum NotificationTextSlice { titleAndBody, titleOnly, bodyOnly }

/// Physical and pixel geometry for a target e-paper display, used to drive
/// launcher-style cell grids and realistic Android `AppWidget` dp scaling.
@immutable
class DisplayMetricsSpec {
  const DisplayMetricsSpec({
    required this.panelWidth,
    required this.panelHeight,
    this.activeWidthMm = 0,
    this.activeHeightMm = 0,
    this.screenDiagonalTenthsInch = 0,
  });

  final int panelWidth;
  final int panelHeight;
  final int activeWidthMm;
  final int activeHeightMm;
  final int screenDiagonalTenthsInch;

  bool get hasPhysicalSize => activeWidthMm > 0 && activeHeightMm > 0;

  double get ppi {
    if (activeWidthMm <= 0 || panelWidth <= 0) return 150.0;
    return panelWidth / (activeWidthMm / 25.4);
  }

  /// Balanced Android dp density tuned for readable e-paper widgets.
  ///
  /// - Large 7.5" panels (125 PPI) get a roomier density (~1.15×) so rich
  ///   multi-column calendar/BG widgets fit naturally.
  /// - Smaller 4.3" panels (218 PPI) get a slightly larger density (~1.45×)
  ///   so text stays legible without turning into microscopic print.
  double get effectiveDensity {
    if (!hasPhysicalSize) return 1.35;
    return (ppi / 120.0).clamp(1.05, 1.85);
  }

  /// Launcher grid column count derived from physical width (~13 mm/cell,
  /// refined by pixel resolution so crisp 800×480 panels never collapse to 3×2).
  int get gridColumns {
    if (activeWidthMm > 0) {
      final byMm = (activeWidthMm / 13.5).round();
      final byPx = (panelWidth / 64.0).round();
      return (byMm < byPx ? byMm : byPx).clamp(4, 12);
    }
    return (panelWidth / 68.0).round().clamp(4, 12);
  }

  /// Launcher grid row count derived from physical height (~12 mm/cell,
  /// refined by pixel resolution).
  int get gridRows {
    if (activeHeightMm > 0) {
      final byMm = (activeHeightMm / 12.2).round();
      final byPx = (panelHeight / 60.0).round();
      return (byMm < byPx ? byMm : byPx).clamp(3, 8);
    }
    return (panelHeight / 64.0).round().clamp(3, 8);
  }

  /// Returns a metrics spec oriented for [rotationDeg] (0, 90, 180, or 270).
  /// Quarter turns (90° / 270°) swap width and height so the layout editor
  /// and launcher grid match portrait orientation natively.
  DisplayMetricsSpec rotated(int rotationDeg) {
    final norm = ((rotationDeg % 360) + 360) % 360;
    if (norm == 90 || norm == 270) {
      return DisplayMetricsSpec(
        panelWidth: panelHeight,
        panelHeight: panelWidth,
        activeWidthMm: activeHeightMm,
        activeHeightMm: activeWidthMm,
        screenDiagonalTenthsInch: screenDiagonalTenthsInch,
      );
    }
    return this;
  }

  /// Returns true when the physical display dimensions are populated.
  DisplayMetricsSpec withGrid(int cols, int rows) => _FixedGridMetricsSpec(
    panelWidth: panelWidth,
    panelHeight: panelHeight,
    activeWidthMm: activeWidthMm,
    activeHeightMm: activeHeightMm,
    screenDiagonalTenthsInch: screenDiagonalTenthsInch,
    fixedCols: cols,
    fixedRows: rows,
  );

  String get diagonalLabel {
    if (screenDiagonalTenthsInch > 0) {
      return '${(screenDiagonalTenthsInch / 10.0).toStringAsFixed(1)}″';
    }
    return '';
  }

  String get summaryLabel {
    final parts = <String>[];
    if (diagonalLabel.isNotEmpty) parts.add(diagonalLabel);
    parts.add('$panelWidth×$panelHeight');
    parts.add('$gridColumns×$gridRows grid');
    if (hasPhysicalSize) parts.add('${ppi.round()} PPI');
    return parts.join(' · ');
  }
}

class _FixedGridMetricsSpec extends DisplayMetricsSpec {
  const _FixedGridMetricsSpec({
    required super.panelWidth,
    required super.panelHeight,
    super.activeWidthMm,
    super.activeHeightMm,
    super.screenDiagonalTenthsInch,
    required this.fixedCols,
    required this.fixedRows,
  });

  final int fixedCols;
  final int fixedRows;

  @override
  int get gridColumns => fixedCols.clamp(3, 16);

  @override
  int get gridRows => fixedRows.clamp(2, 12);
}

/// Explicit color theme requested when rendering an Android `AppWidget`.
enum WidgetThemeMode { light, dark, system }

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
    this.scaleFactor = 1.0,
    this.pieceKind = NotificationPieceKind.fullCard,
    this.textSlice = NotificationTextSlice.titleAndBody,
    this.themeMode = WidgetThemeMode.light,
  });

  static const double minWidth = 0.08;
  static const double minHeight = 0.08;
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
  final double scaleFactor;
  final NotificationPieceKind pieceKind;
  final NotificationTextSlice textSlice;
  final WidgetThemeMode themeMode;

  static double _snap(double value, bool snap) {
    if (!snap) return value;
    return (value / gridStep).round() * gridStep;
  }

  /// Snaps position and size to a launcher cell grid ([cols] × [rows]).
  WidgetLayoutItem snapToGrid(int cols, int rows) {
    final c = cols.clamp(1, 12);
    final r = rows.clamp(1, 12);
    final spanX = (w * c).round().clamp(1, c);
    final spanY = (h * r).round().clamp(1, r);
    final cellX = (x * c).round().clamp(0, c - spanX);
    final cellY = (y * r).round().clamp(0, r - spanY);
    return copyWith(x: cellX / c, y: cellY / r, w: spanX / c, h: spanY / r);
  }

  /// Returns integer launcher cell coordinates (`col`, `row`, `colSpan`, `rowSpan`).
  ({int col, int row, int colSpan, int rowSpan}) gridCell(int cols, int rows) {
    final c = cols.clamp(1, 12);
    final r = rows.clamp(1, 12);
    final colSpan = (w * c).round().clamp(1, c);
    final rowSpan = (h * r).round().clamp(1, r);
    final col = (x * c).round().clamp(0, c - colSpan);
    final row = (y * r).round().clamp(0, r - rowSpan);
    return (col: col, row: row, colSpan: colSpan, rowSpan: rowSpan);
  }

  /// Clamps position and size strictly inside `[0.0, 1.0]`.
  WidgetLayoutItem normalized() {
    final nw = w.clamp(minWidth, 1.0);
    final nh = h.clamp(minHeight, 1.0);
    final nx = x.clamp(0.0, 1.0 - nw);
    final ny = y.clamp(0.0, 1.0 - nh);
    final ns = scaleFactor.clamp(0.6, 2.0);
    return copyWith(x: nx, y: ny, w: nw, h: nh, scaleFactor: ns);
  }

  WidgetLayoutItem moveBy(double dx, double dy, {bool snap = false}) {
    final maxX = (1.0 - w).clamp(0.0, 1.0);
    final maxY = (1.0 - h).clamp(0.0, 1.0);
    final nx = _snap(x + dx, snap).clamp(0.0, maxX);
    final ny = _snap(y + dy, snap).clamp(0.0, maxY);
    return copyWith(x: nx, y: ny);
  }

  WidgetLayoutItem resizeBy(double dw, double dh, {bool snap = false}) {
    final maxW = (1.0 - x).clamp(minWidth, 1.0);
    final maxH = (1.0 - y).clamp(minHeight, 1.0);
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
    double? scaleFactor,
    NotificationPieceKind? pieceKind,
    NotificationTextSlice? textSlice,
    WidgetThemeMode? themeMode,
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
      scaleFactor: scaleFactor ?? this.scaleFactor,
      pieceKind: pieceKind ?? this.pieceKind,
      textSlice: textSlice ?? this.textSlice,
      themeMode: themeMode ?? this.themeMode,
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
    'scaleFactor': scaleFactor,
    if (kind == LayoutItemKind.widget && themeMode != WidgetThemeMode.light)
      'themeMode': themeMode.name,
    if (kind == LayoutItemKind.notification) 'pieceKind': pieceKind.name,
    if (kind == LayoutItemKind.notification &&
        pieceKind == NotificationPieceKind.text)
      'textSlice': textSlice.name,
  };

  factory WidgetLayoutItem.fromJson(Map<String, Object?> json) {
    final kindStr = json['kind'] as String? ?? 'widget';
    final privacyStr = json['privacyFilter'] as String? ?? 'full';
    final pieceStr = json['pieceKind'] as String? ?? 'fullCard';
    final sliceStr = json['textSlice'] as String? ?? 'titleAndBody';
    final themeStr = json['themeMode'] as String? ?? 'light';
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
      scaleFactor: ((json['scaleFactor'] as num?)?.toDouble() ?? 1.0),
      pieceKind: NotificationPieceKind.values.firstWhere(
        (p) => p.name == pieceStr,
        orElse: () => NotificationPieceKind.fullCard,
      ),
      textSlice: NotificationTextSlice.values.firstWhere(
        (s) => s.name == sliceStr,
        orElse: () => NotificationTextSlice.titleAndBody,
      ),
      themeMode: WidgetThemeMode.values.firstWhere(
        (t) => t.name == themeStr,
        orElse: () => WidgetThemeMode.light,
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
    this.generation = 0,
    this.targetDeviceKey,
    this.targetWidth,
    this.targetHeight,
    this.targetColorScheme,
    int rotationDeg = 0,
  }) : items = List.unmodifiable(items),
       rotationDeg = normalizeRotationDeg(rotationDeg);

  static const String defaultId = 'default';

  /// Normalizes any angle to 0, 90, 180, or 270 degrees.
  static int normalizeRotationDeg(int deg) {
    final m = ((deg % 360) + 360) % 360;
    return ((m + 45) ~/ 90 % 4) * 90;
  }

  /// Canonical per-display board identifier for [deviceKey].
  static String boardIdForDevice(String deviceKey) => 'device:$deviceKey';

  final String id;
  final String name;
  final List<WidgetLayoutItem> items;
  final int generation;
  final String? targetDeviceKey;
  final int? targetWidth;
  final int? targetHeight;
  final int? targetColorScheme;
  final int rotationDeg;

  bool get isQuarterTurn => rotationDeg == 90 || rotationDeg == 270;

  ({int width, int height}) canvasDimensions(int panelWidth, int panelHeight) =>
      isQuarterTurn
      ? (width: panelHeight, height: panelWidth)
      : (width: panelWidth, height: panelHeight);

  WidgetLayoutBoard rotatedQuarterTurn() =>
      copyWith(rotationDeg: (rotationDeg + 90) % 360);

  WidgetLayoutBoard copyWith({
    String? name,
    List<WidgetLayoutItem>? items,
    int? generation,
    String? targetDeviceKey,
    int? targetWidth,
    int? targetHeight,
    int? targetColorScheme,
    int? rotationDeg,
  }) {
    return WidgetLayoutBoard(
      id: id,
      name: name ?? this.name,
      items: items ?? this.items,
      generation: generation ?? this.generation,
      targetDeviceKey: targetDeviceKey ?? this.targetDeviceKey,
      targetWidth: targetWidth ?? this.targetWidth,
      targetHeight: targetHeight ?? this.targetHeight,
      targetColorScheme: targetColorScheme ?? this.targetColorScheme,
      rotationDeg: rotationDeg ?? this.rotationDeg,
    );
  }

  /// Proportionally remaps this board's normalized items onto another display's
  /// board, snapping to the target display's launcher grid.
  WidgetLayoutBoard remapForDisplay({
    required String targetDeviceKey,
    required String targetName,
    required int targetWidth,
    required int targetHeight,
    int? targetColorScheme,
  }) {
    final metrics = DisplayMetricsSpec(
      panelWidth: targetWidth,
      panelHeight: targetHeight,
    );
    final remapped = items
        .map(
          (item) => item
              .snapToGrid(metrics.gridColumns, metrics.gridRows)
              .normalized(),
        )
        .toList(growable: false);
    return WidgetLayoutBoard(
      id: boardIdForDevice(targetDeviceKey),
      name: targetName,
      items: remapped,
      targetDeviceKey: targetDeviceKey,
      targetWidth: targetWidth,
      targetHeight: targetHeight,
      targetColorScheme: targetColorScheme,
    );
  }

  /// Exports this board into canonical OpenDisplay Language (ODL) JSON schema
  /// (`text`, `multiline`, `icon`, `dlimg`, `rectangle`) ready for Studio &
  /// Home Assistant Web/WASM ODL pipelines (`OD-189`).
  Map<String, Object?> toOdlJson({
    required int canvasWidth,
    required int canvasHeight,
    String background = 'white',
  }) {
    final elements = <Map<String, Object?>>[];
    for (final item in items) {
      final rect = item.pixelRect(canvasWidth, canvasHeight);
      elements.add({
        'type': 'rectangle',
        'x_start': rect.left,
        'y_start': rect.top,
        'x_end': rect.left + rect.width,
        'y_end': rect.top + rect.height,
        'fill': 'white',
        'outline': 'black',
        'width': 1,
        'id': '${item.id}:frame',
      });
      if (item.kind == LayoutItemKind.widget) {
        elements.add({
          'type': 'dlimg',
          'x': rect.left,
          'y': rect.top,
          'xsize': rect.width,
          'ysize': rect.height,
          'source': 'widget:${item.sourceId}',
          'label': item.label,
        });
      } else {
        switch (item.pieceKind) {
          case NotificationPieceKind.icon:
            elements.add({
              'type': 'icon',
              'x': rect.left + (rect.width ~/ 2),
              'y': rect.top + (rect.height ~/ 2),
              'anchor': 'mm',
              'color': 'black',
              'source': 'notification:${item.sourceId}:icon',
              'label': item.label,
            });
          case NotificationPieceKind.text:
            elements.add({
              'type': 'multiline',
              'x': rect.left + 6,
              'y': rect.top + 6,
              'max_width': (rect.width - 12).clamp(16, canvasWidth),
              'color': 'black',
              'source': 'notification:${item.sourceId}:${item.textSlice.name}',
              'value': item.label,
              'privacy': item.privacyFilter.name,
            });
          case NotificationPieceKind.image:
            elements.add({
              'type': 'dlimg',
              'x': rect.left,
              'y': rect.top,
              'xsize': rect.width,
              'ysize': rect.height,
              'source': 'notification:${item.sourceId}:image',
              'privacy': item.privacyFilter.name,
            });
          case NotificationPieceKind.fullCard:
            elements.add({
              'type': 'dlimg',
              'x': rect.left,
              'y': rect.top,
              'xsize': rect.width,
              'ysize': rect.height,
              'source': 'notification:${item.sourceId}:fullCard',
              'privacy': item.privacyFilter.name,
            });
        }
      }
    }
    return {
      'schema': 'odl/v1',
      'board_id': id,
      if (targetDeviceKey != null) 'target_device_key': targetDeviceKey,
      'canvas': {
        'width': canvasWidth,
        'height': canvasHeight,
        'background': background,
      },
      'elements': elements,
    };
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
    if (targetDeviceKey != null) 'targetDeviceKey': targetDeviceKey,
    if (targetWidth != null) 'targetWidth': targetWidth,
    if (targetHeight != null) 'targetHeight': targetHeight,
    if (targetColorScheme != null) 'targetColorScheme': targetColorScheme,
    if (rotationDeg != 0) 'rotationDeg': rotationDeg,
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
      targetDeviceKey: json['targetDeviceKey'] as String?,
      targetWidth: (json['targetWidth'] as num?)?.toInt(),
      targetHeight: (json['targetHeight'] as num?)?.toInt(),
      targetColorScheme: (json['targetColorScheme'] as num?)?.toInt(),
      rotationDeg: (json['rotationDeg'] as num?)?.toInt() ?? 0,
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
///
/// When bound to a Rust-backed [MirrorRuleStore] (`OD-145`), reads and commits
/// boards atomically inside `mirror_state_v1.json` (so board geometry, item
/// privacy filters, notification dependencies, and `board_generation` never
/// split across separate writes).
class WidgetLayoutStore extends ChangeNotifier {
  WidgetLayoutStore({
    WidgetLayoutPersistence? persistence,
    MirrorRuleStore? mirrorRuleStore,
  }) : _persistence = persistence ?? MethodChannelWidgetLayoutPersistence(),
       // ignore: prefer_initializing_formals
       _mirrorRuleStore = mirrorRuleStore {
    _mirrorRuleStore?.addListener(_onMirrorRuleStoreChanged);
  }

  final WidgetLayoutPersistence _persistence;
  final MirrorRuleStore? _mirrorRuleStore;
  final Map<String, WidgetLayoutBoard> _boards = {};
  Future<void> _saveQueue = Future<void>.value();
  bool _loaded = false;
  bool _disposed = false;

  Future<T> _serializeOp<T>(Future<T> Function() action) {
    final prev = _saveQueue;
    final completer = Completer<void>();
    _saveQueue = completer.future;
    return prev.catchError((_) {}).then((_) => action()).whenComplete(() {
      if (!completer.isCompleted) completer.complete();
    });
  }

  bool get isLoaded => _loaded;
  List<WidgetLayoutBoard> get boards => _boards.values.toList(growable: false);

  WidgetLayoutBoard get defaultBoard =>
      _boards[WidgetLayoutBoard.defaultId] ??
      WidgetLayoutBoard(
        id: WidgetLayoutBoard.defaultId,
        name: 'Dashboard Layout',
        items: const [],
        generation:
            _mirrorRuleStore?.boardGenerationFor(WidgetLayoutBoard.defaultId) ??
            0,
      );

  WidgetLayoutBoard? boardForId(String id) => _boards[id];

  /// Returns the per-display board for [deviceKey], seamlessly migrating items
  /// from the legacy `'default'` board if this is the first per-display lookup
  /// and no per-display board has been saved yet.
  WidgetLayoutBoard boardForDevice(
    String deviceKey, {
    String? name,
    int? width,
    int? height,
    int? colorScheme,
  }) {
    final id = WidgetLayoutBoard.boardIdForDevice(deviceKey);
    final existing = _boards[id];
    if (existing != null) {
      return existing;
    }
    final legacy = _boards[WidgetLayoutBoard.defaultId];
    final hasAnyDeviceBoard = _boards.keys.any((k) => k.startsWith('device:'));
    final seedItems = (!hasAnyDeviceBoard && legacy != null)
        ? legacy.items
        : const <WidgetLayoutItem>[];
    return WidgetLayoutBoard(
      id: id,
      name: name ?? 'Dashboard Layout',
      items: seedItems,
      generation: _mirrorRuleStore?.boardGenerationFor(id) ?? 0,
      targetDeviceKey: deviceKey,
      targetWidth: width,
      targetHeight: height,
      targetColorScheme: colorScheme,
    );
  }

  void _safeNotify() {
    if (!_disposed) {
      notifyListeners();
    }
  }

  void _syncFromMirrorRuleStore() {
    final store = _mirrorRuleStore;
    if (store == null || !store.usesRustEngine) return;
    _boards.clear();
    for (final entry in store.committedBoardsJson.entries) {
      try {
        final board = WidgetLayoutBoard.fromJson(entry.value)
            .copyWith(generation: store.boardGenerationFor(entry.key));
        if (board.id.isNotEmpty) {
          _boards[board.id] = board;
        }
      } catch (_) {}
    }
  }

  void _onMirrorRuleStoreChanged() {
    if (_disposed) return;
    final store = _mirrorRuleStore;
    if (store == null || !store.usesRustEngine) return;
    _syncFromMirrorRuleStore();
    _loaded = true;
    _safeNotify();
  }

  Future<void> load() async {
    final store = _mirrorRuleStore;
    if (store != null) {
      await store.load();
      if (_disposed) return;
      if (store.usesRustEngine || store.isFailedClosed) {
        _syncFromMirrorRuleStore();
        _loaded = true;
        _safeNotify();
        return;
      }
    }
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

  Future<WidgetLayoutBoard> saveBoard(
    WidgetLayoutBoard board, {
    int? expectedBoardGeneration,
  }) => _serializeOp(() async {
    final store = _mirrorRuleStore;
    if (store != null) {
      if (!store.isLoaded) {
        await store.load();
      }
      if (store.usesRustEngine) {
        final expGen = expectedBoardGeneration ?? board.generation;
        await store.saveBoard(
          board.id,
          board.toJson(),
          expectedBoardGeneration: expGen,
        );
        if (_disposed) return board;
        _syncFromMirrorRuleStore();
        _safeNotify();
        return _boards[board.id] ??
            board.copyWith(generation: store.boardGenerationFor(board.id));
      }
      if (store.isFailedClosed) {
        return board;
      }
    }
    _boards[board.id] = board;
    _safeNotify();
    final encoded = jsonEncode(
      _boards.values.map((b) => b.toJson()).toList(growable: false),
    );
    await _persistence.saveJson(encoded);
    return board;
  });

  Future<void> removeBoard(String id, {int? expectedBoardGeneration}) =>
      _serializeOp(() async {
        final store = _mirrorRuleStore;
        if (store != null) {
          if (!store.isLoaded) {
            await store.load();
          }
          if (store.usesRustEngine) {
            final expGen =
                expectedBoardGeneration ??
                (_boards[id]?.generation ?? store.boardGenerationFor(id));
            await store.removeBoard(id, expectedBoardGeneration: expGen);
            if (_disposed) return;
            _syncFromMirrorRuleStore();
            _safeNotify();
            return;
          }
          if (store.isFailedClosed) {
            return;
          }
        }
        if (_boards.remove(id) == null) return;
        _safeNotify();
        final encoded = jsonEncode(
          _boards.values.map((b) => b.toJson()).toList(growable: false),
        );
        await _persistence.saveJson(encoded);
      });

  @override
  void dispose() {
    _disposed = true;
    _mirrorRuleStore?.removeListener(_onMirrorRuleStoreChanged);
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
