import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';

import '../android/widget_layout_composer.dart';

/// Edge or corner handle used to resize an item on [WidgetLayoutEditorCard].
enum WidgetLayoutResizeEdge { left, right, top, bottom, bottomRight }

/// Single-owner local UI controller for [WidgetLayoutEditorCard].
///
/// Owns selection, active drag/resize draft state, snap-to-grid mode, and grid
/// preset index so pointer drags stay local without forcing parent rebuilds.
class WidgetLayoutEditorController extends ChangeNotifier {
  static const gridPresets = <(String label, int? cols, int? rows)>[
    ('Auto', null, null),
    ('12×8', 12, 8),
    ('8×5', 8, 5),
    ('6×4', 6, 4),
  ];

  String? _selectedItemId;
  String? _activeItemId;
  WidgetLayoutItem? _draftItem;
  bool _snapToGrid = true;
  int _gridPresetIndex = 0; // 0 = auto (physical), 1 = 12×8, 2 = 8×5, 3 = 6×4
  String? _lastHapticCellKey;
  bool _disposed = false;

  String? get selectedItemId => _selectedItemId;
  String? get activeItemId => _activeItemId;
  bool get snapToGrid => _snapToGrid;
  int get gridPresetIndex => _gridPresetIndex;

  void _notifyIfAlive() {
    if (!_disposed) notifyListeners();
  }

  DisplayMetricsSpec resolveMetrics({
    required DisplayMetricsSpec? metrics,
    required int panelWidth,
    required int panelHeight,
  }) {
    final base =
        metrics ??
        DisplayMetricsSpec(panelWidth: panelWidth, panelHeight: panelHeight);
    final preset = gridPresets[_gridPresetIndex];
    if (preset.$2 != null && preset.$3 != null) {
      return base.withGrid(preset.$2!, preset.$3!);
    }
    return base;
  }

  void syncWithBoard(WidgetLayoutBoard board) {
    if (_disposed) return;
    if (_selectedItemId != null &&
        !board.items.any((i) => i.id == _selectedItemId)) {
      _selectedItemId = null;
    }
    if (_activeItemId != null &&
        !board.items.any((i) => i.id == _activeItemId)) {
      _activeItemId = null;
      _draftItem = null;
      _lastHapticCellKey = null;
    }
  }

  WidgetLayoutItem? itemById(WidgetLayoutBoard board, String id) {
    WidgetLayoutItem? boardItem;
    for (final item in board.items) {
      if (item.id == id) {
        boardItem = item;
        break;
      }
    }
    if (boardItem == null) return null;
    final draft = _draftItem;
    if (draft != null && draft.id == id) return draft;
    return boardItem;
  }

  WidgetLayoutItem? selectedItem(WidgetLayoutBoard board) =>
      _selectedItemId == null ? null : itemById(board, _selectedItemId!);

  WidgetLayoutItem? activeItem(WidgetLayoutBoard board) =>
      _activeItemId == null ? null : itemById(board, _activeItemId!);

  void selectItem(String? id, {bool haptic = false}) {
    if (_disposed) return;
    _selectedItemId = id;
    _notifyIfAlive();
    if (haptic) HapticFeedback.selectionClick();
  }

  void clearSelection() => selectItem(null);

  void setSnapToGrid(bool value) {
    if (_disposed) return;
    _snapToGrid = value;
    _notifyIfAlive();
  }

  void cycleGridPreset() {
    if (_disposed) return;
    _gridPresetIndex = (_gridPresetIndex + 1) % gridPresets.length;
    _notifyIfAlive();
    HapticFeedback.selectionClick();
  }

  void beginDrag(WidgetLayoutItem item) {
    if (_disposed) return;
    _selectedItemId = item.id;
    _activeItemId = item.id;
    _draftItem = item;
    _notifyIfAlive();
    HapticFeedback.lightImpact();
  }

  void updateDrag(
    WidgetLayoutBoard board,
    WidgetLayoutItem fallback,
    double dx,
    double dy,
    DisplayMetricsSpec metrics,
  ) {
    if (_disposed) return;
    final current = itemById(board, fallback.id) ?? fallback;
    final next = current.moveBy(dx, dy, snap: false);
    _draftItem = next;
    _notifyIfAlive();
    _maybeTriggerCellHaptic(next, metrics);
  }

  void beginResize(WidgetLayoutBoard board, WidgetLayoutItem fallback) {
    if (_disposed) return;
    _selectedItemId = fallback.id;
    _activeItemId = fallback.id;
    _draftItem = itemById(board, fallback.id) ?? fallback;
    _notifyIfAlive();
    HapticFeedback.lightImpact();
  }

  void updateResize(
    WidgetLayoutBoard board,
    WidgetLayoutItem fallback,
    WidgetLayoutResizeEdge edge,
    double dx,
    double dy,
    DisplayMetricsSpec metrics,
  ) {
    if (_disposed || _activeItemId != fallback.id) return;
    final current = itemById(board, fallback.id) ?? fallback;
    var x = current.x;
    var y = current.y;
    var w = current.w;
    var h = current.h;
    const minW = WidgetLayoutItem.minWidth;
    const minH = WidgetLayoutItem.minHeight;

    switch (edge) {
      case WidgetLayoutResizeEdge.right:
        w = (w + dx).clamp(minW, (1.0 - x).clamp(minW, 1.0));
      case WidgetLayoutResizeEdge.bottom:
        h = (h + dy).clamp(minH, (1.0 - y).clamp(minH, 1.0));
      case WidgetLayoutResizeEdge.bottomRight:
        w = (w + dx).clamp(minW, (1.0 - x).clamp(minW, 1.0));
        h = (h + dy).clamp(minH, (1.0 - y).clamp(minH, 1.0));
      case WidgetLayoutResizeEdge.left:
        final right = x + w;
        x = (x + dx).clamp(0.0, (right - minW).clamp(0.0, 1.0));
        w = (right - x).clamp(minW, 1.0);
      case WidgetLayoutResizeEdge.top:
        final bottom = y + h;
        y = (y + dy).clamp(0.0, (bottom - minH).clamp(0.0, 1.0));
        h = (bottom - y).clamp(minH, 1.0);
    }

    final next = current.copyWith(x: x, y: y, w: w, h: h).normalized();
    _draftItem = next;
    _notifyIfAlive();
    _maybeTriggerCellHaptic(next, metrics);
  }

  WidgetLayoutItem? finishGesture(
    WidgetLayoutBoard board,
    WidgetLayoutItem fallback,
    DisplayMetricsSpec metrics,
  ) {
    final current = itemById(board, fallback.id);
    _activeItemId = null;
    _draftItem = null;
    _lastHapticCellKey = null;
    _notifyIfAlive();
    if (current == null) return null;
    final finalItem = _snapToGrid
        ? current.snapToGrid(metrics.gridColumns, metrics.gridRows)
        : current.normalized();
    HapticFeedback.lightImpact();
    return finalItem;
  }

  void _maybeTriggerCellHaptic(
    WidgetLayoutItem item,
    DisplayMetricsSpec metrics,
  ) {
    if (!_snapToGrid) return;
    final cell = item.gridCell(metrics.gridColumns, metrics.gridRows);
    final key = '${cell.col},${cell.row},${cell.colSpan},${cell.rowSpan}';
    if (key != _lastHapticCellKey) {
      _lastHapticCellKey = key;
      HapticFeedback.selectionClick();
    }
  }

  @override
  void dispose() {
    _disposed = true;
    super.dispose();
  }
}
