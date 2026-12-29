// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../android/widget_layout_composer.dart';
import '../theme/studio_theme.dart';
import 'widget_layout_editor_controller.dart';

class _NudgeLayoutTileIntent extends Intent {
  const _NudgeLayoutTileIntent(this.dCol, this.dRow);

  final int dCol;
  final int dRow;
}

class _ResizeLayoutTileIntent extends Intent {
  const _ResizeLayoutTileIntent(this.dColSpan, this.dRowSpan);

  final int dColSpan;
  final int dRowSpan;
}

class _CancelLayoutTileIntent extends Intent {
  const _CancelLayoutTileIntent();
}

class _DeleteLayoutTileIntent extends Intent {
  const _DeleteLayoutTileIntent();
}

/// Visual magnetic snap preview rendered beneath an actively dragged/resized
/// layout item.
class WidgetLayoutSnapGhost extends StatelessWidget {
  const WidgetLayoutSnapGhost({super.key});

  @override
  Widget build(BuildContext context) {
    return IgnorePointer(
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
    );
  }
}

/// Interactive widget/notification tile inside the layout canvas stack.
class WidgetLayoutItemTile extends StatelessWidget {
  const WidgetLayoutItemTile({
    super.key,
    required this.item,
    required this.isSelected,
    required this.isActive,
    required this.preview,
    required this.metrics,
    required this.canvasWidth,
    required this.canvasHeight,
    required this.onTap,
    required this.onDragStart,
    required this.onDragUpdate,
    required this.onDragEnd,
    required this.onDragCancel,
    required this.onResizeStart,
    required this.onResizeUpdate,
    required this.onResizeEnd,
    required this.onResizeCancel,
    this.onKeyboardNudge,
    this.onKeyboardResize,
    this.onDelete,
    this.focusNode,
  });

  final WidgetLayoutItem item;
  final bool isSelected;
  final bool isActive;
  final Uint8List? preview;
  final DisplayMetricsSpec metrics;
  final double canvasWidth;
  final double canvasHeight;
  final VoidCallback onTap;
  final VoidCallback onDragStart;
  final void Function(double dx, double dy) onDragUpdate;
  final VoidCallback onDragEnd;
  final VoidCallback onDragCancel;
  final VoidCallback onResizeStart;
  final void Function(WidgetLayoutResizeEdge edge, double dx, double dy)
  onResizeUpdate;
  final VoidCallback onResizeEnd;
  final VoidCallback onResizeCancel;
  final void Function(int dCol, int dRow)? onKeyboardNudge;
  final void Function(int dColSpan, int dRowSpan)? onKeyboardResize;
  final VoidCallback? onDelete;
  final FocusNode? focusNode;

  static const Map<ShortcutActivator, Intent> _shortcuts = {
    SingleActivator(LogicalKeyboardKey.arrowLeft): _NudgeLayoutTileIntent(
      -1,
      0,
    ),
    SingleActivator(LogicalKeyboardKey.arrowRight): _NudgeLayoutTileIntent(
      1,
      0,
    ),
    SingleActivator(LogicalKeyboardKey.arrowUp): _NudgeLayoutTileIntent(0, -1),
    SingleActivator(LogicalKeyboardKey.arrowDown): _NudgeLayoutTileIntent(0, 1),
    SingleActivator(LogicalKeyboardKey.arrowLeft, shift: true):
        _ResizeLayoutTileIntent(-1, 0),
    SingleActivator(LogicalKeyboardKey.arrowRight, shift: true):
        _ResizeLayoutTileIntent(1, 0),
    SingleActivator(LogicalKeyboardKey.arrowUp, shift: true):
        _ResizeLayoutTileIntent(0, -1),
    SingleActivator(LogicalKeyboardKey.arrowDown, shift: true):
        _ResizeLayoutTileIntent(0, 1),
    SingleActivator(LogicalKeyboardKey.escape): _CancelLayoutTileIntent(),
    SingleActivator(LogicalKeyboardKey.delete): _DeleteLayoutTileIntent(),
    SingleActivator(LogicalKeyboardKey.backspace): _DeleteLayoutTileIntent(),
  };

  void _handleKeyboardNudge(int dCol, int dRow) {
    final custom = onKeyboardNudge;
    if (custom != null) {
      custom(dCol, dRow);
      return;
    }
    final stepX = dCol / metrics.gridColumns;
    final stepY = dRow / metrics.gridRows;
    onDragStart();
    onDragUpdate(stepX, stepY);
    onDragEnd();
  }

  void _handleKeyboardResize(int dColSpan, int dRowSpan) {
    final custom = onKeyboardResize;
    if (custom != null) {
      custom(dColSpan, dRowSpan);
      return;
    }
    final edge = dColSpan != 0
        ? WidgetLayoutResizeEdge.right
        : WidgetLayoutResizeEdge.bottom;
    final stepX = dColSpan / metrics.gridColumns;
    final stepY = dRowSpan / metrics.gridRows;
    onResizeStart();
    onResizeUpdate(edge, stepX, stepY);
    onResizeEnd();
  }

  void _handleKeyboardCancel() {
    if (!isActive) return;
    onDragCancel();
    onResizeCancel();
  }

  @override
  Widget build(BuildContext context) {
    final px = item.pixelRect(metrics.panelWidth, metrics.panelHeight);
    final cell = item.gridCell(metrics.gridColumns, metrics.gridRows);
    final reducedMotion = MediaQuery.disableAnimationsOf(context);

    return Semantics(
      container: true,
      selected: isSelected,
      focusable: true,
      label:
          '${item.label}, ${cell.colSpan} by ${cell.rowSpan} grid cells, ${px.width} by ${px.height} pixels',
      hint: 'Arrow keys to move 1 cell, Shift with Arrow keys to resize, Escape to cancel, Delete to remove',
      child: FocusableActionDetector(
        focusNode: focusNode,
        shortcuts: _shortcuts,
        actions: <Type, Action<Intent>>{
          _NudgeLayoutTileIntent: CallbackAction<_NudgeLayoutTileIntent>(
            onInvoke: (intent) {
              _handleKeyboardNudge(intent.dCol, intent.dRow);
              return null;
            },
          ),
          _ResizeLayoutTileIntent: CallbackAction<_ResizeLayoutTileIntent>(
            onInvoke: (intent) {
              _handleKeyboardResize(intent.dColSpan, intent.dRowSpan);
              return null;
            },
          ),
          _CancelLayoutTileIntent: CallbackAction<_CancelLayoutTileIntent>(
            onInvoke: (_) {
              _handleKeyboardCancel();
              return null;
            },
          ),
          _DeleteLayoutTileIntent: CallbackAction<_DeleteLayoutTileIntent>(
            onInvoke: (_) {
              onDelete?.call();
              return null;
            },
          ),
        },
        onFocusChange: (focused) {
          if (focused && !isSelected) {
            onTap();
          }
        },
        child: AnimatedScale(
          scale: isActive ? 1.03 : 1.0,
          duration: reducedMotion
              ? Duration.zero
              : const Duration(milliseconds: 110),
          curve: Curves.easeOut,
          child: Stack(
            clipBehavior: Clip.none,
            children: [
              Positioned.fill(
                child: GestureDetector(
                  behavior: HitTestBehavior.opaque,
                  onTap: onTap,
                  onPanStart: (_) => onDragStart(),
                  onPanUpdate: (d) => onDragUpdate(
                    d.delta.dx / canvasWidth,
                    d.delta.dy / canvasHeight,
                  ),
                  onPanEnd: (_) => onDragEnd(),
                  onPanCancel: onDragCancel,
                  child: _LayoutItemSurface(
                    item: item,
                    isSelected: isSelected,
                    isActive: isActive,
                    preview: preview,
                    reducedMotion: reducedMotion,
                    cellLabel:
                        '${cell.colSpan}×${cell.rowSpan} · ${px.width}×${px.height}',
                  ),
                ),
              ),
              if (isActive)
                Positioned(
                  key: ValueKey('badge-${item.id}'),
                  top: 4,
                  left: 4,
                  child: _LayoutDimensionBadge(
                    label:
                        '${cell.colSpan}×${cell.rowSpan} · ${px.width}×${px.height}px',
                  ),
                ),
              if (isSelected) ...[
                _positionedEdgeHandle(WidgetLayoutResizeEdge.right),
                _positionedEdgeHandle(WidgetLayoutResizeEdge.left),
                _positionedEdgeHandle(WidgetLayoutResizeEdge.bottom),
                _positionedEdgeHandle(WidgetLayoutResizeEdge.top),
              ],
              Positioned(
                key: ValueKey('resize-pos-${item.id}'),
                right: 0,
                bottom: 0,
                child: _CornerResizeHandle(
                  itemId: item.id,
                  isSelected: isSelected,
                  onStart: onResizeStart,
                  onMove: (delta) => onResizeUpdate(
                    WidgetLayoutResizeEdge.bottomRight,
                    delta.dx / canvasWidth,
                    delta.dy / canvasHeight,
                  ),
                  onEnd: onResizeEnd,
                  onCancel: onResizeCancel,
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }

  Widget _positionedEdgeHandle(WidgetLayoutResizeEdge edge) {
    final isHorizontal =
        edge == WidgetLayoutResizeEdge.top ||
        edge == WidgetLayoutResizeEdge.bottom;
    final handle = Listener(
      key: ValueKey('resize-edge-${item.id}-${edge.name}'),
      behavior: HitTestBehavior.opaque,
      onPointerDown: (_) => onResizeStart(),
      onPointerMove: (event) => onResizeUpdate(
        edge,
        event.delta.dx / canvasWidth,
        event.delta.dy / canvasHeight,
      ),
      onPointerUp: (_) => onResizeEnd(),
      onPointerCancel: (_) => onResizeCancel(),
      child: SizedBox(
        width: isHorizontal ? 48 : 44,
        height: isHorizontal ? 44 : 48,
        child: Center(
          child: Container(
            width: isHorizontal ? 36 : 8,
            height: isHorizontal ? 8 : 36,
            decoration: BoxDecoration(
              color: StudioColors.terracotta,
              borderRadius: BorderRadius.circular(4),
              border: Border.all(color: Colors.white, width: 1.4),
            ),
          ),
        ),
      ),
    );

    return switch (edge) {
      WidgetLayoutResizeEdge.right => Positioned(
        right: 0,
        top: 0,
        bottom: 0,
        child: Center(child: handle),
      ),
      WidgetLayoutResizeEdge.left => Positioned(
        left: 0,
        top: 0,
        bottom: 0,
        child: Center(child: handle),
      ),
      WidgetLayoutResizeEdge.bottom => Positioned(
        bottom: 0,
        left: 0,
        right: 0,
        child: Center(child: handle),
      ),
      WidgetLayoutResizeEdge.top => Positioned(
        top: 0,
        left: 0,
        right: 0,
        child: Center(child: handle),
      ),
      WidgetLayoutResizeEdge.bottomRight => const SizedBox.shrink(),
    };
  }
}

class _LayoutItemSurface extends StatelessWidget {
  const _LayoutItemSurface({
    required this.item,
    required this.isSelected,
    required this.isActive,
    required this.preview,
    required this.reducedMotion,
    required this.cellLabel,
  });

  final WidgetLayoutItem item;
  final bool isSelected;
  final bool isActive;
  final Uint8List? preview;
  final bool reducedMotion;
  final String cellLabel;

  @override
  Widget build(BuildContext context) {
    final png = preview;
    return AnimatedContainer(
      duration: reducedMotion
          ? Duration.zero
          : const Duration(milliseconds: 130),
      decoration: BoxDecoration(
        color: png != null ? Colors.transparent : Colors.white,
        borderRadius: BorderRadius.circular(isSelected ? 8 : 4),
        border: Border.all(
          color: isSelected
              ? StudioColors.terracotta
              : (png != null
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
        child: png != null
            ? Image.memory(png, fit: BoxFit.contain, gaplessPlayback: true)
            : _LayoutItemPlaceholder(item: item, cellLabel: cellLabel),
      ),
    );
  }
}

class _LayoutItemPlaceholder extends StatelessWidget {
  const _LayoutItemPlaceholder({required this.item, required this.cellLabel});

  final WidgetLayoutItem item;
  final String cellLabel;

  @override
  Widget build(BuildContext context) {
    return Center(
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
              cellLabel,
              style: const TextStyle(fontSize: 9, color: StudioColors.mutedInk),
            ),
          ],
        ),
      ),
    );
  }
}

class _LayoutDimensionBadge extends StatelessWidget {
  const _LayoutDimensionBadge({required this.label});

  final String label;

  @override
  Widget build(BuildContext context) {
    return IgnorePointer(
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 2),
        decoration: BoxDecoration(
          color: const Color(0xDD1E1C1A),
          borderRadius: BorderRadius.circular(6),
        ),
        child: Text(
          label,
          style: const TextStyle(
            color: Colors.white,
            fontSize: 9,
            fontWeight: FontWeight.w600,
          ),
        ),
      ),
    );
  }
}

class _CornerResizeHandle extends StatelessWidget {
  const _CornerResizeHandle({
    required this.itemId,
    required this.isSelected,
    required this.onStart,
    required this.onMove,
    required this.onEnd,
    required this.onCancel,
  });

  final String itemId;
  final bool isSelected;
  final VoidCallback onStart;
  final ValueChanged<Offset> onMove;
  final VoidCallback onEnd;
  final VoidCallback onCancel;

  @override
  Widget build(BuildContext context) {
    return Listener(
      key: ValueKey('resize-$itemId'),
      behavior: HitTestBehavior.opaque,
      onPointerDown: (_) => onStart(),
      onPointerMove: (event) => onMove(event.delta),
      onPointerUp: (_) => onEnd(),
      onPointerCancel: (_) => onCancel(),
      child: Container(
        width: 44,
        height: 44,
        alignment: Alignment.bottomRight,
        padding: const EdgeInsets.all(4),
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
          child: const Icon(Icons.open_in_full, size: 13, color: Colors.white),
        ),
      ),
    );
  }
}
