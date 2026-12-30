// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../android/widget_layout_composer.dart';
import '../theme/studio_theme.dart';
import 'widget_layout_controls.dart';
import 'widget_layout_editor_controller.dart';
import 'widget_layout_item_tile.dart';
import 'widget_layout_stage.dart';

export 'widget_layout_editor_controller.dart';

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
    this.liveListenable,
    this.liveBoardProvider,
    this.liveItemPreviewsProvider,
    this.liveRefreshingProvider,
    this.liveAutoRuleEnabledProvider,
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
  final Listenable? liveListenable;
  final WidgetLayoutBoard Function()? liveBoardProvider;
  final Map<String, Uint8List> Function()? liveItemPreviewsProvider;
  final bool Function()? liveRefreshingProvider;
  final bool Function()? liveAutoRuleEnabledProvider;

  @override
  State<WidgetLayoutEditorCard> createState() => _WidgetLayoutEditorCardState();
}

class _WidgetLayoutEditorCardState extends State<WidgetLayoutEditorCard> {
  late final WidgetLayoutEditorController _controller;

  @override
  void initState() {
    super.initState();
    _controller = WidgetLayoutEditorController();
  }

  @override
  void didUpdateWidget(covariant WidgetLayoutEditorCard oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.board != widget.board) {
      _controller.syncWithBoard(widget.board);
    }
  }

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }

  DisplayMetricsSpec get _metrics => _controller.resolveMetrics(
    metrics: widget.metrics?.rotated(widget.board.rotationDeg),
    panelWidth: widget.board.isQuarterTurn
        ? widget.panelHeight
        : widget.panelWidth,
    panelHeight: widget.board.isQuarterTurn
        ? widget.panelWidth
        : widget.panelHeight,
  );

  void _updateItem(WidgetLayoutItem updated) {
    widget.onBoardChanged(widget.board.upsertItem(updated));
  }

  void _finishGesture(WidgetLayoutItem item, {required bool resized}) {
    final finalItem = _controller.finishGesture(widget.board, item, _metrics);
    if (finalItem == null) return;
    _updateItem(finalItem);
    if (resized) {
      widget.onItemResized?.call(finalItem);
    }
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

  void _applyBoardAutoLayout(String preset) {
    final items = widget.board.items;
    if (items.isEmpty) return;
    final updated = <WidgetLayoutItem>[];
    for (var i = 0; i < items.length; i++) {
      final item = items[i];
      final (double x, double y, double w, double h) = switch (preset) {
        'full' => (0.0, 0.0, 1.0, 1.0),
        'left_right' => i == 0 ? (0.0, 0.0, 0.5, 1.0) : (0.5, 0.0, 0.5, 1.0),
        'top_bottom' => i == 0 ? (0.0, 0.0, 1.0, 0.5) : (0.0, 0.5, 1.0, 0.5),
        'hero_2' =>
          i == 0
              ? (0.0, 0.0, 0.6, 1.0)
              : i == 1
              ? (0.6, 0.0, 0.4, 0.5)
              : (0.6, 0.5, 0.4, 0.5),
        _ => ((i % 2) * 0.5, ((i ~/ 2) % 2) * 0.5, 0.5, 0.5),
      };
      updated.add(item.copyWith(x: x, y: y, w: w, h: h).normalized());
    }
    widget.onBoardChanged(widget.board.copyWith(items: updated));
    HapticFeedback.lightImpact();
    for (final item in updated) {
      widget.onItemResized?.call(item);
    }
  }

  void _openFullScreenStage() {
    Navigator.of(context).push(
      MaterialPageRoute<void>(
        fullscreenDialog: true,
        builder: (ctx) => FullScreenLayoutStage(parentWidget: widget),
      ),
    );
  }

  Widget _buildCanvas(DisplayMetricsSpec m) {
    final aspect = (m.panelWidth / m.panelHeight.clamp(1, 10000)).clamp(
      0.4,
      3.0,
    );
    return Container(
      padding: const EdgeInsets.all(10),
      decoration: BoxDecoration(
        color: StudioColors.paperMat,
        borderRadius: BorderRadius.circular(StudioRadii.card),
        border: Border.all(color: StudioColors.paperMatBorder),
        boxShadow: [
          BoxShadow(
            color: StudioColors.charcoal.withValues(alpha: 0.10),
            blurRadius: 14,
            offset: const Offset(0, 6),
          ),
        ],
      ),
      child: AspectRatio(
        aspectRatio: aspect,
        child: LayoutBuilder(
          builder: (context, constraints) => _buildCanvasSurface(
            m,
            constraints.maxWidth,
            constraints.maxHeight,
          ),
        ),
      ),
    );
  }

  Widget _buildCanvasSurface(DisplayMetricsSpec m, double cw, double ch) {
    final activeItem = _controller.activeItem(widget.board);
    final snappedGhost = (activeItem != null && _controller.snapToGrid)
        ? activeItem.snapToGrid(m.gridColumns, m.gridRows)
        : null;

    return GestureDetector(
      onTap: _controller.clearSelection,
      child: ClipRRect(
        borderRadius: BorderRadius.circular(6),
        child: Container(
          color: const Color(0xFFFAF9F5),
          child: Stack(
            clipBehavior: Clip.none,
            children: [
              if (_controller.snapToGrid)
                Positioned.fill(
                  child: CustomPaint(
                    painter: LauncherGridPainter(
                      columns: m.gridColumns,
                      rows: m.gridRows,
                    ),
                  ),
                ),
              if (snappedGhost != null)
                AnimatedPositioned(
                  key: const ValueKey('snap-ghost'),
                  duration: const Duration(milliseconds: 90),
                  curve: Curves.easeOut,
                  left: snappedGhost.x * cw + 2,
                  top: snappedGhost.y * ch + 2,
                  width: (snappedGhost.w * cw - 4).clamp(4.0, cw),
                  height: (snappedGhost.h * ch - 4).clamp(4.0, ch),
                  child: const WidgetLayoutSnapGhost(),
                ),
              if (widget.board.items.isEmpty)
                _StarterDashboardBlueprint(onBindSlot: widget.onAddWidget),
              for (final item in widget.board.items)
                _buildPositionedTile(
                  activeItem?.id == item.id ? activeItem! : item,
                  m,
                  cw,
                  ch,
                ),
            ],
          ),
        ),
      ),
    );
  }

  Widget _buildPositionedTile(
    WidgetLayoutItem item,
    DisplayMetricsSpec m,
    double cw,
    double ch,
  ) {
    final isActive = item.id == _controller.activeItemId;
    return AnimatedPositioned(
      key: ValueKey('layout-item-${item.id}'),
      duration: isActive ? Duration.zero : const Duration(milliseconds: 170),
      curve: Curves.easeOutCubic,
      left: item.x * cw,
      top: item.y * ch,
      width: item.w * cw,
      height: item.h * ch,
      child: WidgetLayoutItemTile(
        item: item,
        isSelected: item.id == _controller.selectedItemId,
        isActive: isActive,
        preview: widget.itemPreviews[item.id],
        metrics: m,
        canvasWidth: cw,
        canvasHeight: ch,
        onTap: () => _controller.selectItem(item.id, haptic: true),
        onDragStart: () => _controller.beginDrag(item),
        onDragUpdate: (dx, dy) =>
            _controller.updateDrag(widget.board, item, dx, dy, m),
        onDragEnd: () => _finishGesture(item, resized: false),
        onDragCancel: () {
          if (_controller.activeItemId == item.id) {
            _finishGesture(item, resized: false);
          }
        },
        onResizeStart: () => _controller.beginResize(widget.board, item),
        onResizeUpdate: (edge, dx, dy) =>
            _controller.updateResize(widget.board, item, edge, dx, dy, m),
        onResizeEnd: () {
          if (_controller.activeItemId == item.id) {
            _finishGesture(item, resized: true);
          }
        },
        onResizeCancel: () {
          if (_controller.activeItemId == item.id) {
            _finishGesture(item, resized: false);
          }
        },
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    return ListenableBuilder(
      listenable: _controller,
      builder: (context, _) {
        final m = _metrics;
        final selected = _controller.selectedItem(widget.board);

        return Card(
          child: Padding(
            padding: const EdgeInsets.all(14),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                WidgetLayoutHeaderBar(
                  metrics: m,
                  snapToGrid: _controller.snapToGrid,
                  rotationDeg: widget.board.rotationDeg,
                  onRotateBoard: () {
                    final next = widget.board.rotatedQuarterTurn();
                    widget.onBoardChanged(next);
                    HapticFeedback.selectionClick();
                    widget.onRefreshPreviews();
                  },
                  onCycleGridPreset: _controller.cycleGridPreset,
                  onToggleSnap: _controller.setSnapToGrid,
                  onExpandFullScreen: _openFullScreenStage,
                ),
                const SizedBox(height: 10),
                _buildCanvas(m),
                if (widget.board.items.isNotEmpty) ...[
                  const SizedBox(height: 10),
                  SingleChildScrollView(
                    scrollDirection: Axis.horizontal,
                    child: Row(
                      key: const ValueKey('widget_quick_board_layouts'),
                      children: [
                        const Text(
                          'Quick layout:',
                          style: TextStyle(
                            fontSize: 11.5,
                            fontWeight: FontWeight.w600,
                            color: StudioColors.mutedInk,
                          ),
                        ),
                        const SizedBox(width: 6),
                        ActionChip(
                          label: const Text('1-Up'),
                          visualDensity: VisualDensity.compact,
                          onPressed: () => _applyBoardAutoLayout('full'),
                        ),
                        const SizedBox(width: 6),
                        ActionChip(
                          label: const Text('Left / Right'),
                          visualDensity: VisualDensity.compact,
                          onPressed: () => _applyBoardAutoLayout('left_right'),
                        ),
                        const SizedBox(width: 6),
                        ActionChip(
                          label: const Text('Top / Bottom'),
                          visualDensity: VisualDensity.compact,
                          onPressed: () => _applyBoardAutoLayout('top_bottom'),
                        ),
                        const SizedBox(width: 6),
                        ActionChip(
                          label: const Text('2×2 Grid'),
                          visualDensity: VisualDensity.compact,
                          onPressed: () => _applyBoardAutoLayout('grid_2x2'),
                        ),
                        const SizedBox(width: 6),
                        ActionChip(
                          label: const Text('Hero + 2'),
                          visualDensity: VisualDensity.compact,
                          onPressed: () => _applyBoardAutoLayout('hero_2'),
                        ),
                      ],
                    ),
                  ),
                ],
                const SizedBox(height: 6),
                WidgetLayoutFooterSection(
                  itemCount: widget.board.items.length,
                  metrics: m,
                  isRefreshing: widget.isRefreshing,
                  autoRuleEnabled: widget.autoRuleEnabled,
                  onRefreshPreviews: widget.onRefreshPreviews,
                  onAddWidget: widget.onAddWidget,
                  onAddNotification: widget.onAddNotification,
                  onSendLayout: widget.onSendLayout,
                  onToggleAutoRule: widget.onToggleAutoRule,
                  selectedControls: selected == null
                      ? null
                      : SelectedLayoutItemControls(
                          item: selected,
                          metrics: m,
                          onAdjustScale: (d) => _adjustScale(selected, d),
                          onBringToFront: () => widget.onBoardChanged(
                            widget.board.bringToFront(selected.id),
                          ),
                          onSendToBack: () => widget.onBoardChanged(
                            widget.board.sendToBack(selected.id),
                          ),
                          onRemove: () {
                            _controller.clearSelection();
                            widget.onBoardChanged(
                              widget.board.removeItem(selected.id),
                            );
                          },
                          onApplyPreset: (x, y, w, h) =>
                              _applyPreset(selected, x, y, w, h),
                          onChangePieceKind: (piece) {
                            final updated = selected.copyWith(pieceKind: piece);
                            widget.onBoardChanged(
                              widget.board.upsertItem(updated),
                            );
                            widget.onItemResized?.call(updated);
                          },
                          onChangeTextSlice: (slice) {
                            final updated = selected.copyWith(textSlice: slice);
                            widget.onBoardChanged(
                              widget.board.upsertItem(updated),
                            );
                            widget.onItemResized?.call(updated);
                          },
                          onChangeWidgetTheme: (mode) {
                            final updated = selected.copyWith(themeMode: mode);
                            widget.onBoardChanged(
                              widget.board.upsertItem(updated),
                            );
                            widget.onItemResized?.call(updated);
                          },
                        ),
                ),
              ],
            ),
          ),
        );
      },
    );
  }
}

class _StarterDashboardBlueprint extends StatelessWidget {
  const _StarterDashboardBlueprint({required this.onBindSlot});

  final VoidCallback onBindSlot;

  @override
  Widget build(BuildContext context) {
    return Padding(
      key: const ValueKey('widget_starter_dashboard_blueprint'),
      padding: const EdgeInsets.all(10),
      child: Row(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Expanded(
            child: _StarterWidgetSlot(
              key: const ValueKey('starter_slot_weather'),
              icon: Icons.wb_sunny_outlined,
              title: 'Weather',
              subtitle: 'Tap to add widget',
              onTap: onBindSlot,
            ),
          ),
          const SizedBox(width: 8),
          Expanded(
            child: _StarterWidgetSlot(
              key: const ValueKey('starter_slot_calendar'),
              icon: Icons.calendar_today_outlined,
              title: 'Calendar',
              subtitle: 'Tap to add widget',
              onTap: onBindSlot,
            ),
          ),
        ],
      ),
    );
  }
}

class _StarterWidgetSlot extends StatelessWidget {
  const _StarterWidgetSlot({
    super.key,
    required this.icon,
    required this.title,
    required this.subtitle,
    required this.onTap,
  });

  final IconData icon;
  final String title;
  final String subtitle;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return InkWell(
      onTap: onTap,
      borderRadius: BorderRadius.circular(10),
      child: Container(
        padding: const EdgeInsets.all(10),
        decoration: BoxDecoration(
          color: StudioColors.canvas.withValues(alpha: 0.92),
          borderRadius: BorderRadius.circular(10),
          border: Border.all(
            color: StudioColors.terracotta.withValues(alpha: 0.35),
          ),
        ),
        child: Center(
          child: FittedBox(
            fit: BoxFit.scaleDown,
            child: Column(
              mainAxisSize: MainAxisSize.min,
              children: [
                Icon(icon, size: 22, color: StudioColors.terracotta),
                const SizedBox(height: 6),
                Text(
                  title,
                  style: const TextStyle(
                    fontSize: 13,
                    fontWeight: FontWeight.w700,
                    color: StudioColors.charcoal,
                  ),
                ),
                const SizedBox(height: 2),
                Text(
                  subtitle,
                  style: const TextStyle(
                    fontSize: 10.5,
                    color: StudioColors.mutedInk,
                  ),
                ),
              ],
            ),
          ),
        ),
      ),
    );
  }
}
