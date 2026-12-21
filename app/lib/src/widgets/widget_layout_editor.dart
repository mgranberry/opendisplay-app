// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../android/widget_layout_composer.dart';
import '../theme/studio_theme.dart';

/// Home-screen-style e-paper widget canvas where users arrange, drag, resize
/// from any edge or corner, and tune live native Android widget scale using
/// the target display's real physical size and launcher grid.
class WidgetLayoutEditorCard extends StatefulWidget {
  const WidgetLayoutEditorCard({
    super.key,
    required this.board,
    required this.panelWidth,
    required this.panelHeight,
    required this.itemPreviews,
    required this.onBoardChanged,
    required this.onAddWidget,
    this.onAddNotification,
    required this.onRefreshPreviews,
    required this.onSendLayout,
    required this.autoRuleEnabled,
    required this.onToggleAutoRule,
    this.onCommitBoard,
    this.metrics,
    this.onItemResized,
    this.isRefreshing = false,
  });

  final WidgetLayoutBoard board;
  final int panelWidth;
  final int panelHeight;
  final DisplayMetricsSpec? metrics;
  final Map<String, Uint8List> itemPreviews;
  final ValueChanged<WidgetLayoutBoard> onBoardChanged;
  final Future<WidgetLayoutBoard?> Function(WidgetLayoutBoard board)?
  onCommitBoard;
  final ValueChanged<WidgetLayoutItem>? onItemResized;
  final VoidCallback onAddWidget;
  final VoidCallback? onAddNotification;
  final VoidCallback onRefreshPreviews;
  final VoidCallback onSendLayout;
  final bool autoRuleEnabled;
  final ValueChanged<bool> onToggleAutoRule;
  final bool isRefreshing;

  @override
  State<WidgetLayoutEditorCard> createState() => _WidgetLayoutEditorCardState();
}

enum _ResizeEdge { left, right, top, bottom, bottomRight }

class _WidgetLayoutEditorCardState extends State<WidgetLayoutEditorCard> {
  String? _selectedItemId;
  String? _activeItemId;
  WidgetLayoutItem? _draftItem;
  bool _snapToGrid = true;
  int _gridPresetIndex = 0; // 0 = auto (physical), 1 = 12×8, 2 = 8×5, 3 = 6×4
  String? _lastHapticCellKey;

  static const _gridPresets = <(String label, int? cols, int? rows)>[
    ('Auto', null, null),
    ('12×8', 12, 8),
    ('8×5', 8, 5),
    ('6×4', 6, 4),
  ];

  DisplayMetricsSpec get _metrics {
    final base = widget.metrics ??
        DisplayMetricsSpec(
          panelWidth: widget.panelWidth,
          panelHeight: widget.panelHeight,
        );
    final preset = _gridPresets[_gridPresetIndex];
    if (preset.$2 != null && preset.$3 != null) {
      return base.withGrid(preset.$2!, preset.$3!);
    }
    return base;
  }

  WidgetLayoutItem? _itemById(String id) {
    if (_draftItem != null && _draftItem!.id == id) return _draftItem;
    for (final item in widget.board.items) {
      if (item.id == id) return item;
    }
    return null;
  }

  WidgetLayoutItem? get _selectedItem =>
      _selectedItemId == null ? null : _itemById(_selectedItemId!);

  void _updateItem(WidgetLayoutItem updated) {
    widget.onBoardChanged(widget.board.upsertItem(updated));
  }

  void _maybeTriggerCellHaptic(WidgetLayoutItem item) {
    if (!_snapToGrid) return;
    final cell = item.gridCell(_metrics.gridColumns, _metrics.gridRows);
    final key = '${cell.col},${cell.row},${cell.colSpan},${cell.rowSpan}';
    if (key != _lastHapticCellKey) {
      _lastHapticCellKey = key;
      HapticFeedback.selectionClick();
    }
  }

  void _finishGesture(WidgetLayoutItem item, {required bool resized}) {
    final finalItem = _snapToGrid
        ? item.snapToGrid(_metrics.gridColumns, _metrics.gridRows)
        : item.normalized();
    setState(() {
      _activeItemId = null;
      _draftItem = null;
    });
    _lastHapticCellKey = null;
    _updateItem(finalItem);
    HapticFeedback.lightImpact();
    if (resized) {
      widget.onItemResized?.call(finalItem);
    }
  }

  void _applyResizeEdge(
    WidgetLayoutItem current,
    _ResizeEdge edge,
    double dx,
    double dy,
  ) {
    var x = current.x;
    var y = current.y;
    var w = current.w;
    var h = current.h;
    const minW = WidgetLayoutItem.minWidth;
    const minH = WidgetLayoutItem.minHeight;

    switch (edge) {
      case _ResizeEdge.right:
        w = (w + dx).clamp(minW, (1.0 - x).clamp(minW, 1.0));
      case _ResizeEdge.bottom:
        h = (h + dy).clamp(minH, (1.0 - y).clamp(minH, 1.0));
      case _ResizeEdge.bottomRight:
        w = (w + dx).clamp(minW, (1.0 - x).clamp(minW, 1.0));
        h = (h + dy).clamp(minH, (1.0 - y).clamp(minH, 1.0));
      case _ResizeEdge.left:
        final right = x + w;
        x = (x + dx).clamp(0.0, (right - minW).clamp(0.0, 1.0));
        w = (right - x).clamp(minW, 1.0);
      case _ResizeEdge.top:
        final bottom = y + h;
        y = (y + dy).clamp(0.0, (bottom - minH).clamp(0.0, 1.0));
        h = (bottom - y).clamp(minH, 1.0);
    }

    final next = current.copyWith(x: x, y: y, w: w, h: h).normalized();
    setState(() => _draftItem = next);
    _maybeTriggerCellHaptic(next);
  }

  void _applyPreset(
    WidgetLayoutItem item,
    double x,
    double y,
    double w,
    double h,
  ) {
    final next = item.copyWith(x: x, y: y, w: w, h: h).normalized();
    _updateItem(next);
    HapticFeedback.lightImpact();
    widget.onItemResized?.call(next);
  }

  void _adjustScale(WidgetLayoutItem item, double delta) {
    final nextScale = (item.scaleFactor + delta).clamp(0.6, 2.0);
    final rounded = (nextScale * 10).round() / 10.0;
    final next = item.copyWith(scaleFactor: rounded);
    _updateItem(next);
    HapticFeedback.selectionClick();
    widget.onItemResized?.call(next);
  }

  void _openFullScreenStage() {
    Navigator.of(context).push(
      MaterialPageRoute<void>(
        fullscreenDialog: true,
        builder: (ctx) => _FullScreenLayoutStage(
          parentWidget: widget,
        ),
      ),
    );
  }

  Widget _buildCanvas({bool expanded = false}) {
    final m = _metrics;
    final aspect = (m.panelWidth / m.panelHeight.clamp(1, 10000)).clamp(
      0.4,
      3.0,
    );
    final activeItem = _activeItemId == null ? null : _itemById(_activeItemId!);

    return Container(
      padding: EdgeInsets.all(expanded ? 14 : 10),
      decoration: BoxDecoration(
        color: const Color(0xFF1E1C1A),
        borderRadius: BorderRadius.circular(expanded ? 18 : 14),
        border: Border.all(color: StudioColors.hairline),
        boxShadow: const [
          BoxShadow(
            color: Color(0x24000000),
            blurRadius: 14,
            offset: Offset(0, 6),
          ),
        ],
      ),
      child: AspectRatio(
        aspectRatio: aspect,
        child: LayoutBuilder(
          builder: (context, constraints) {
            final cw = constraints.maxWidth;
            final ch = constraints.maxHeight;
            return GestureDetector(
              onTap: () => setState(() => _selectedItemId = null),
              child: ClipRRect(
                borderRadius: BorderRadius.circular(6),
                child: Container(
                  color: const Color(0xFFFAF9F5),
                  child: Stack(
                    clipBehavior: Clip.none,
                    children: [
                      if (_snapToGrid)
                        Positioned.fill(
                          child: CustomPaint(
                            painter: _LauncherGridPainter(
                              columns: m.gridColumns,
                              rows: m.gridRows,
                            ),
                          ),
                        ),
                      // Live magnetic snap ghost showing where the dragged widget will land.
                      if (activeItem != null && _snapToGrid)
                        _buildSnapGhost(activeItem, cw, ch),
                      if (widget.board.items.isEmpty)
                        const Center(
                          child: Padding(
                            padding: EdgeInsets.all(16),
                            child: Text(
                              'Add widgets or alerts below\nthen drag & stretch them like your home screen',
                              textAlign: TextAlign.center,
                              style: TextStyle(
                                fontSize: 12,
                                color: StudioColors.mutedInk,
                              ),
                            ),
                          ),
                        ),
                      for (final item in widget.board.items)
                        _buildInteractiveItem(
                          activeItem?.id == item.id ? activeItem! : item,
                          cw,
                          ch,
                        ),
                    ],
                  ),
                ),
              ),
            );
          },
        ),
      ),
    );
  }

  Widget _buildSnapGhost(WidgetLayoutItem item, double cw, double ch) {
    final snapped = item.snapToGrid(_metrics.gridColumns, _metrics.gridRows);
    return AnimatedPositioned(
      key: const ValueKey('snap-ghost'),
      duration: const Duration(milliseconds: 90),
      curve: Curves.easeOut,
      left: snapped.x * cw + 2,
      top: snapped.y * ch + 2,
      width: (snapped.w * cw - 4).clamp(4.0, cw),
      height: (snapped.h * ch - 4).clamp(4.0, ch),
      child: IgnorePointer(
        child: Container(
          decoration: BoxDecoration(
            color: StudioColors.terracotta.withValues(alpha: 0.14),
            borderRadius: BorderRadius.circular(8),
            border: Border.all(
              color: StudioColors.terracotta.withValues(alpha: 0.75),
              width: 2,
            ),
          ),
        ),
      ),
    );
  }

  Widget _buildInteractiveItem(WidgetLayoutItem item, double cw, double ch) {
    final isSelected = item.id == _selectedItemId;
    final isActive = item.id == _activeItemId;
    final preview = widget.itemPreviews[item.id];
    final m = _metrics;
    final px = item.pixelRect(m.panelWidth, m.panelHeight);
    final cell = item.gridCell(m.gridColumns, m.gridRows);

    return AnimatedPositioned(
      key: ValueKey('layout-item-${item.id}'),
      duration: isActive
          ? Duration.zero
          : const Duration(milliseconds: 170),
      curve: Curves.easeOutCubic,
      left: item.x * cw,
      top: item.y * ch,
      width: item.w * cw,
      height: item.h * ch,
      child: AnimatedScale(
        scale: isActive ? 1.03 : 1.0,
        duration: const Duration(milliseconds: 110),
        curve: Curves.easeOut,
        child: Stack(
          clipBehavior: Clip.none,
          children: [
            Positioned.fill(
              child: GestureDetector(
                behavior: HitTestBehavior.opaque,
                onTap: () {
                  setState(() => _selectedItemId = item.id);
                  HapticFeedback.selectionClick();
                },
                onPanStart: (_) {
                  setState(() {
                    _selectedItemId = item.id;
                    _activeItemId = item.id;
                    _draftItem = item;
                  });
                  HapticFeedback.lightImpact();
                },
                onPanUpdate: (details) {
                  final current = _itemById(item.id) ?? item;
                  final dx = details.delta.dx / cw;
                  final dy = details.delta.dy / ch;
                  final next = current.moveBy(dx, dy, snap: false);
                  setState(() => _draftItem = next);
                  _maybeTriggerCellHaptic(next);
                },
                onPanEnd: (_) {
                  final current = _itemById(item.id) ?? item;
                  _finishGesture(current, resized: false);
                },
                onPanCancel: () {
                  if (_activeItemId == item.id) {
                    final current = _itemById(item.id) ?? item;
                    _finishGesture(current, resized: false);
                  }
                },
                child: AnimatedContainer(
                  duration: const Duration(milliseconds: 130),
                  decoration: BoxDecoration(
                    color: preview != null ? Colors.transparent : Colors.white,
                    borderRadius: BorderRadius.circular(isSelected ? 8 : 4),
                    border: Border.all(
                      color: isSelected
                          ? StudioColors.terracotta
                          : (preview != null
                                ? const Color(0x22000000)
                                : const Color(0x44000000)),
                      width: isSelected ? 2.5 : 1,
                    ),
                    boxShadow: isActive
                        ? const [
                            BoxShadow(
                              color: Color(0x40000000),
                              blurRadius: 14,
                              offset: Offset(0, 6),
                            ),
                          ]
                        : isSelected
                        ? const [
                            BoxShadow(
                              color: Color(0x22C46240),
                              blurRadius: 8,
                              offset: Offset(0, 2),
                            ),
                          ]
                        : null,
                  ),
                  child: ClipRRect(
                    borderRadius: BorderRadius.circular(isSelected ? 6 : 3),
                    child: preview != null
                        ? Image.memory(
                            preview,
                            fit: BoxFit.contain,
                            gaplessPlayback: true,
                          )
                        : Center(
                            child: Padding(
                              padding: const EdgeInsets.all(6),
                              child: Column(
                                mainAxisSize: MainAxisSize.min,
                                children: [
                                  Icon(
                                    item.kind == LayoutItemKind.notification
                                        ? Icons.notifications_active_outlined
                                        : Icons.widgets_outlined,
                                    size: 18,
                                    color: StudioColors.mutedInk,
                                  ),
                                  const SizedBox(height: 3),
                                  Text(
                                    item.label,
                                    maxLines: 1,
                                    overflow: TextOverflow.ellipsis,
                                    textAlign: TextAlign.center,
                                    style: const TextStyle(
                                      fontSize: 11,
                                      fontWeight: FontWeight.w600,
                                      color: Colors.black87,
                                    ),
                                  ),
                                  Text(
                                    '${cell.colSpan}×${cell.rowSpan} · ${px.width}×${px.height}',
                                    style: const TextStyle(
                                      fontSize: 9,
                                      color: StudioColors.mutedInk,
                                    ),
                                  ),
                                ],
                              ),
                            ),
                          ),
                  ),
                ),
              ),
            ),

            // Live dimension badge while dragging or resizing.
            if (isActive)
              Positioned(
                key: ValueKey('badge-${item.id}'),
                top: 4,
                left: 4,
                child: IgnorePointer(
                  child: Container(
                    padding: const EdgeInsets.symmetric(
                      horizontal: 6,
                      vertical: 2,
                    ),
                    decoration: BoxDecoration(
                      color: const Color(0xDD1E1C1A),
                      borderRadius: BorderRadius.circular(6),
                    ),
                    child: Text(
                      '${cell.colSpan}×${cell.rowSpan} · ${px.width}×${px.height}px',
                      style: const TextStyle(
                        color: Colors.white,
                        fontSize: 9,
                        fontWeight: FontWeight.w600,
                      ),
                    ),
                  ),
                ),
              ),

            // Launcher-style 4-edge handles when selected.
            if (isSelected) ...[
              _buildEdgeHandle(item, cw, ch, _ResizeEdge.right),
              _buildEdgeHandle(item, cw, ch, _ResizeEdge.left),
              _buildEdgeHandle(item, cw, ch, _ResizeEdge.bottom),
              _buildEdgeHandle(item, cw, ch, _ResizeEdge.top),
            ],

            // Always-accessible corner resize handle using direct Listener so
            // scrolling never steals a resize drag and response is instant.
            Positioned(
              key: ValueKey('resize-pos-${item.id}'),
              right: 0,
              bottom: 0,
              child: Listener(
                key: ValueKey('resize-${item.id}'),
                behavior: HitTestBehavior.opaque,
                onPointerDown: (_) {
                  setState(() {
                    _selectedItemId = item.id;
                    _activeItemId = item.id;
                    _draftItem = _itemById(item.id) ?? item;
                  });
                  HapticFeedback.lightImpact();
                },
                onPointerMove: (event) {
                  if (_activeItemId != item.id) return;
                  final current = _itemById(item.id) ?? item;
                  _applyResizeEdge(
                    current,
                    _ResizeEdge.bottomRight,
                    event.delta.dx / cw,
                    event.delta.dy / ch,
                  );
                },
                onPointerUp: (_) {
                  if (_activeItemId != item.id) return;
                  final current = _itemById(item.id) ?? item;
                  _finishGesture(current, resized: true);
                },
                onPointerCancel: (_) {
                  if (_activeItemId != item.id) return;
                  final current = _itemById(item.id) ?? item;
                  _finishGesture(current, resized: false);
                },
                child: Container(
                  width: isSelected ? 28 : 24,
                  height: isSelected ? 28 : 24,
                  alignment: Alignment.center,
                  decoration: BoxDecoration(
                    color: isSelected
                        ? StudioColors.terracotta
                        : const Color(0xCC2B2825),
                    borderRadius: BorderRadius.circular(14),
                    border: Border.all(color: Colors.white, width: 1.5),
                    boxShadow: const [
                      BoxShadow(color: Color(0x33000000), blurRadius: 4),
                    ],
                  ),
                  child: const Icon(
                    Icons.open_in_full,
                    size: 13,
                    color: Colors.white,
                  ),
                ),
              ),
            ),
          ],
        ),
      ),
    );
  }

  Widget _buildEdgeHandle(
    WidgetLayoutItem item,
    double cw,
    double ch,
    _ResizeEdge edge,
  ) {
    final isHorizontal =
        edge == _ResizeEdge.top || edge == _ResizeEdge.bottom;
    final pill = Container(
      width: isHorizontal ? 34 : 7,
      height: isHorizontal ? 7 : 34,
      decoration: BoxDecoration(
        color: StudioColors.terracotta,
        borderRadius: BorderRadius.circular(4),
        border: Border.all(color: Colors.white, width: 1.2),
      ),
    );

    final detector = Listener(
      behavior: HitTestBehavior.opaque,
      onPointerDown: (_) {
        setState(() {
          _selectedItemId = item.id;
          _activeItemId = item.id;
        });
        HapticFeedback.lightImpact();
      },
      onPointerMove: (event) {
        if (_activeItemId != item.id) return;
        final current = _itemById(item.id) ?? item;
        _applyResizeEdge(
          current,
          edge,
          event.delta.dx / cw,
          event.delta.dy / ch,
        );
      },
      onPointerUp: (_) {
        if (_activeItemId != item.id) return;
        final current = _itemById(item.id) ?? item;
        _finishGesture(current, resized: true);
      },
      onPointerCancel: (_) {
        if (_activeItemId != item.id) return;
        final current = _itemById(item.id) ?? item;
        _finishGesture(current, resized: false);
      },
      child: Container(
        width: isHorizontal ? 44 : 22,
        height: isHorizontal ? 22 : 44,
        alignment: Alignment.center,
        child: pill,
      ),
    );

    return switch (edge) {
      _ResizeEdge.right => Positioned(
        right: 0,
        top: 0,
        bottom: 0,
        child: Center(child: detector),
      ),
      _ResizeEdge.left => Positioned(
        left: 0,
        top: 0,
        bottom: 0,
        child: Center(child: detector),
      ),
      _ResizeEdge.bottom => Positioned(
        bottom: 0,
        left: 0,
        right: 0,
        child: Center(child: detector),
      ),
      _ResizeEdge.top => Positioned(
        top: 0,
        left: 0,
        right: 0,
        child: Center(child: detector),
      ),
      _ResizeEdge.bottomRight => const SizedBox.shrink(),
    };
  }

  Widget _buildSelectedControls(WidgetLayoutItem item) {
    final m = _metrics;
    final px = item.pixelRect(m.panelWidth, m.panelHeight);
    final cell = item.gridCell(m.gridColumns, m.gridRows);
    return Container(
      padding: const EdgeInsets.all(10),
      decoration: BoxDecoration(
        color: StudioColors.canvas,
        borderRadius: BorderRadius.circular(10),
        border: Border.all(color: StudioColors.hairline),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            children: [
              Expanded(
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Text(
                      item.label,
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: const TextStyle(
                        fontSize: 13,
                        fontWeight: FontWeight.w600,
                      ),
                    ),
                    Text(
                      '${cell.colSpan}×${cell.rowSpan} cells · ${px.width}×${px.height} px · ${(item.scaleFactor * 100).round()}% scale',
                      style: const TextStyle(
                        fontSize: 11,
                        color: StudioColors.mutedInk,
                      ),
                    ),
                  ],
                ),
              ),
              IconButton(
                tooltip: 'Smaller text/widget scale',
                icon: const Icon(Icons.remove_circle_outline, size: 18),
                visualDensity: VisualDensity.compact,
                onPressed: () => _adjustScale(item, -0.1),
              ),
              IconButton(
                tooltip: 'Larger text/widget scale',
                icon: const Icon(Icons.add_circle_outline, size: 18),
                visualDensity: VisualDensity.compact,
                onPressed: () => _adjustScale(item, 0.1),
              ),
              IconButton(
                tooltip: 'Bring to front',
                icon: const Icon(Icons.flip_to_front, size: 18),
                visualDensity: VisualDensity.compact,
                onPressed: () =>
                    widget.onBoardChanged(widget.board.bringToFront(item.id)),
              ),
              IconButton(
                tooltip: 'Send to back',
                icon: const Icon(Icons.flip_to_back, size: 18),
                visualDensity: VisualDensity.compact,
                onPressed: () =>
                    widget.onBoardChanged(widget.board.sendToBack(item.id)),
              ),
              IconButton(
                tooltip: 'Remove from layout',
                icon: const Icon(Icons.delete_outline, size: 18),
                visualDensity: VisualDensity.compact,
                onPressed: () {
                  setState(() => _selectedItemId = null);
                  widget.onBoardChanged(widget.board.removeItem(item.id));
                },
              ),
            ],
          ),
          const SizedBox(height: 6),
          Wrap(
            spacing: 6,
            runSpacing: 4,
            children: [
              ActionChip(
                label: const Text('Full', style: TextStyle(fontSize: 11)),
                visualDensity: VisualDensity.compact,
                onPressed: () => _applyPreset(item, 0, 0, 1, 1),
              ),
              ActionChip(
                label: const Text('Left ½', style: TextStyle(fontSize: 11)),
                visualDensity: VisualDensity.compact,
                onPressed: () => _applyPreset(item, 0, 0, 0.5, 1),
              ),
              ActionChip(
                label: const Text('Right ½', style: TextStyle(fontSize: 11)),
                visualDensity: VisualDensity.compact,
                onPressed: () => _applyPreset(item, 0.5, 0, 0.5, 1),
              ),
              ActionChip(
                label: const Text('Top ½', style: TextStyle(fontSize: 11)),
                visualDensity: VisualDensity.compact,
                onPressed: () => _applyPreset(item, 0, 0, 1, 0.5),
              ),
              ActionChip(
                label: const Text('Bottom ½', style: TextStyle(fontSize: 11)),
                visualDensity: VisualDensity.compact,
                onPressed: () => _applyPreset(item, 0, 0.5, 1, 0.5),
              ),
              ActionChip(
                label: const Text('Quarter', style: TextStyle(fontSize: 11)),
                visualDensity: VisualDensity.compact,
                onPressed: () => _applyPreset(item, item.x, item.y, 0.5, 0.5),
              ),
            ],
          ),
        ],
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    final selected = _selectedItem;
    final m = _metrics;

    return Card(
      child: Padding(
        padding: const EdgeInsets.all(14),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              children: [
                Expanded(
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      const Text(
                        'Editable Device Layout',
                        style: TextStyle(
                          fontSize: 15,
                          fontWeight: FontWeight.w600,
                        ),
                      ),
                      const SizedBox(height: 2),
                      Text(
                        m.summaryLabel,
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: const TextStyle(
                          fontSize: 12,
                          color: StudioColors.mutedInk,
                        ),
                      ),
                    ],
                  ),
                ),
                ActionChip(
                  label: Text(
                    '${m.gridColumns}×${m.gridRows}',
                    style: const TextStyle(fontSize: 11),
                  ),
                  visualDensity: VisualDensity.compact,
                  onPressed: () {
                    setState(() {
                      _gridPresetIndex =
                          (_gridPresetIndex + 1) % _gridPresets.length;
                    });
                    HapticFeedback.selectionClick();
                  },
                ),
                const SizedBox(width: 4),
                FilterChip(
                  label: const Text('Snap', style: TextStyle(fontSize: 11)),
                  selected: _snapToGrid,
                  visualDensity: VisualDensity.compact,
                  onSelected: (v) => setState(() => _snapToGrid = v),
                ),
                IconButton(
                  tooltip: 'Expand full-screen editor',
                  icon: const Icon(Icons.fullscreen, size: 20),
                  visualDensity: VisualDensity.compact,
                  onPressed: _openFullScreenStage,
                ),
              ],
            ),
            const SizedBox(height: 10),
            _buildCanvas(),
            const SizedBox(height: 6),
            Row(
              children: [
                Expanded(
                  child: Text(
                    '${widget.board.items.length} item(s) · ${m.effectiveDensity.toStringAsFixed(2)}× native scale',
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis,
                    style: const TextStyle(
                      fontSize: 11,
                      color: StudioColors.mutedInk,
                    ),
                  ),
                ),
                TextButton.icon(
                  onPressed: widget.isRefreshing
                      ? null
                      : widget.onRefreshPreviews,
                  icon: widget.isRefreshing
                      ? const SizedBox(
                          width: 14,
                          height: 14,
                          child: CircularProgressIndicator(strokeWidth: 2),
                        )
                      : const Icon(Icons.refresh, size: 16),
                  label: const Text(
                    'Refresh Previews',
                    style: TextStyle(fontSize: 12),
                  ),
                ),
              ],
            ),
            if (selected != null) ...[
              const SizedBox(height: 6),
              _buildSelectedControls(selected),
            ],
            const SizedBox(height: 10),
            Wrap(
              spacing: 8,
              runSpacing: 8,
              children: [
                OutlinedButton.icon(
                  onPressed: widget.onAddWidget,
                  icon: const Icon(Icons.widgets_outlined, size: 16),
                  label: const Text('Add Widget'),
                ),
                if (widget.onAddNotification != null)
                  OutlinedButton.icon(
                    onPressed: widget.onAddNotification,
                    icon: const Icon(Icons.notifications_outlined, size: 16),
                    label: const Text('Add Alert'),
                  ),
                FilledButton.icon(
                  onPressed: widget.board.items.isEmpty
                      ? null
                      : widget.onSendLayout,
                  icon: const Icon(Icons.send_outlined, size: 16),
                  label: const Text('Preview & Send'),
                ),
              ],
            ),
            if (widget.board.items.isNotEmpty) ...[
              const SizedBox(height: 6),
              SwitchListTile(
                contentPadding: EdgeInsets.zero,
                dense: true,
                title: const Text(
                  'Auto-update composed layout',
                  style: TextStyle(fontSize: 13, fontWeight: FontWeight.w500),
                ),
                subtitle: const Text(
                  'Runs on schedule & when the app is closed',
                  style: TextStyle(fontSize: 11),
                ),
                value: widget.autoRuleEnabled,
                onChanged: widget.onToggleAutoRule,
              ),
            ],
          ],
        ),
      ),
    );
  }
}

class _FullScreenLayoutStage extends StatefulWidget {
  const _FullScreenLayoutStage({required this.parentWidget});

  final WidgetLayoutEditorCard parentWidget;

  @override
  State<_FullScreenLayoutStage> createState() => _FullScreenLayoutStageState();
}

class _FullScreenLayoutStageState extends State<_FullScreenLayoutStage> {
  late WidgetLayoutBoard _board = widget.parentWidget.board;
  Future<void> _commitChain = Future<void>.value();
  int _committedGen = 0;
  bool _lastCommitFailed = false;

  @override
  void initState() {
    super.initState();
    _committedGen = _board.generation;
  }

  void _showConflictBanner() {
    if (!mounted) return;
    ScaffoldMessenger.of(context)
      ..hideCurrentSnackBar()
      ..showSnackBar(
        const SnackBar(
          content: Text('Layout changed elsewhere — review latest version before sending'),
        ),
      );
  }

  Future<WidgetLayoutBoard?> _commitDraft(WidgetLayoutBoard draft) {
    setState(() => _board = draft);
    final prev = _commitChain;
    final completer = Completer<WidgetLayoutBoard?>();
    _commitChain = completer.future.then((_) {}, onError: (_) {});

    prev.then((_) async {
      try {
        // Carry forward the latest generation acknowledged by this editor's own
        // prior successful commit (never blindly adopting an external conflict!).
        final toSave = draft.copyWith(generation: _committedGen);
        final commitFn = widget.parentWidget.onCommitBoard;
        if (commitFn != null) {
          final res = await commitFn(toSave);
          if (res != null) {
            _committedGen = res.generation;
            _lastCommitFailed = false;
            if (mounted) {
              setState(() {
                _board = _board.copyWith(generation: res.generation);
              });
            }
          } else {
            _lastCommitFailed = true;
            _showConflictBanner();
          }
          if (!completer.isCompleted) completer.complete(res);
        } else {
          _lastCommitFailed = false;
          widget.parentWidget.onBoardChanged(toSave);
          if (!completer.isCompleted) completer.complete(toSave);
        }
      } catch (_) {
        _lastCommitFailed = true;
        _showConflictBanner();
        if (!completer.isCompleted) completer.complete(null);
      }
    });
    return completer.future;
  }

  bool _sending = false;

  Future<void> _send() async {
    if (_sending) return;
    _sending = true;
    try {
      // An edit can join the queue while the previous commit is in flight.
      while (mounted) {
        final pending = _commitChain;
        await pending;
        if (!mounted) return;
        if (pending != _commitChain) continue;
        if (_lastCommitFailed) {
          _showConflictBanner();
          return;
        }
        if (_board.items.isEmpty || ModalRoute.of(context)?.isCurrent != true) return;
        widget.parentWidget.onSendLayout();
        if (mounted && ModalRoute.of(context)?.isCurrent == true) {
          Navigator.of(context).pop();
        }
        return;
      }
    } finally {
      _sending = false;
    }
  }

  @override
  Widget build(BuildContext context) {
    final p = widget.parentWidget;
    return Scaffold(
      backgroundColor: StudioColors.canvas,
      appBar: AppBar(
        title: const Text('Layout Stage'),
        actions: [
          IconButton(
            tooltip: 'Refresh previews',
            icon: const Icon(Icons.refresh),
            onPressed: p.onRefreshPreviews,
          ),
          TextButton.icon(
            onPressed: _board.items.isEmpty ? null : _send,
            icon: const Icon(Icons.send_outlined, size: 18),
            label: const Text('Send'),
          ),
        ],
      ),
      body: SafeArea(
        child: SingleChildScrollView(
          padding: const EdgeInsets.all(16),
          child: WidgetLayoutEditorCard(
            board: _board,
            panelWidth: p.panelWidth,
            panelHeight: p.panelHeight,
            metrics: p.metrics,
            itemPreviews: p.itemPreviews,
            isRefreshing: p.isRefreshing,
            onBoardChanged: _commitDraft,
            onItemResized: p.onItemResized,
            onAddWidget: p.onAddWidget,
            onAddNotification: p.onAddNotification,
            onRefreshPreviews: p.onRefreshPreviews,
            onSendLayout: _send,
            autoRuleEnabled: p.autoRuleEnabled,
            onToggleAutoRule: p.onToggleAutoRule,
          ),
        ),
      ),
    );
  }
}

class _LauncherGridPainter extends CustomPainter {
  const _LauncherGridPainter({required this.columns, required this.rows});

  final int columns;
  final int rows;

  @override
  void paint(Canvas canvas, Size size) {
    final linePaint = Paint()
      ..color = const Color(0x16000000)
      ..strokeWidth = 0.75;
    final dotPaint = Paint()..color = const Color(0x28000000);

    for (int i = 1; i < columns; i++) {
      final dx = size.width * (i / columns);
      canvas.drawLine(Offset(dx, 0), Offset(dx, size.height), linePaint);
    }
    for (int j = 1; j < rows; j++) {
      final dy = size.height * (j / rows);
      canvas.drawLine(Offset(0, dy), Offset(size.width, dy), linePaint);
    }
    for (int i = 1; i < columns; i++) {
      for (int j = 1; j < rows; j++) {
        canvas.drawCircle(
          Offset(size.width * (i / columns), size.height * (j / rows)),
          1.6,
          dotPaint,
        );
      }
    }
  }

  @override
  bool shouldRepaint(covariant _LauncherGridPainter oldDelegate) =>
      oldDelegate.columns != columns || oldDelegate.rows != rows;
}
