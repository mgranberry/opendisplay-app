// ignore_for_file: deprecated_member_use
import 'dart:math' as math;

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../theme/studio_theme.dart';
import '../widgets/physical_epaper_preview.dart';
import 'ha_dashboard_controller.dart';
import 'ha_odl_composer_models.dart';
import 'ha_odl_geometry.dart';

class _HaNudgeIntent extends Intent {
  const _HaNudgeIntent(this.dx, this.dy);
  final int dx;
  final int dy;
}

class _HaResizeIntent extends Intent {
  const _HaResizeIntent(this.dx, this.dy);
  final int dx;
  final int dy;
}

class _HaRemoveIntent extends Intent {
  const _HaRemoveIntent();
}

class _HaDeselectIntent extends Intent {
  const _HaDeselectIntent();
}

/// Interactive drag-drop & resize WYSIWYG canvas layered pixel-exact over the
/// Rust-rendered [PhysicalEpaperPreview], with `>= 44×44` finger-friendly
/// resize handles, 1-tap snap/align pills, and keyboard/a11y arrow nudging.
class HaWysiwygCanvas extends StatefulWidget {
  const HaWysiwygCanvas({
    super.key,
    required this.controller,
    this.maxHeight = 280,
  });

  final HaDashboardController controller;
  final double maxHeight;

  @override
  State<HaWysiwygCanvas> createState() => _HaWysiwygCanvasState();
}

class _HaWysiwygCanvasState extends State<HaWysiwygCanvas> {
  final FocusNode _canvasFocus = FocusNode(debugLabel: 'ha_wysiwyg_canvas');

  // Sub-pixel remainders accumulated during continuous drag/resize so scaled
  // canvases track pointer motion 1:1 without losing fractional deltas.
  double _dragRemX = 0;
  double _dragRemY = 0;
  double _resizeRemX = 0;
  double _resizeRemY = 0;
  bool _isInteracting = false;

  static const double _outerBezelInset = 11.0; // 10 padding + 1 border
  static const double _innerBorderInset = 1.2;
  static const double _totalBezelInset = _outerBezelInset + _innerBorderInset;

  static const Map<ShortcutActivator, Intent> _shortcuts = {
    SingleActivator(LogicalKeyboardKey.arrowLeft): _HaNudgeIntent(-1, 0),
    SingleActivator(LogicalKeyboardKey.arrowRight): _HaNudgeIntent(1, 0),
    SingleActivator(LogicalKeyboardKey.arrowUp): _HaNudgeIntent(0, -1),
    SingleActivator(LogicalKeyboardKey.arrowDown): _HaNudgeIntent(0, 1),
    SingleActivator(LogicalKeyboardKey.arrowLeft, shift: true): _HaResizeIntent(
      -1,
      0,
    ),
    SingleActivator(LogicalKeyboardKey.arrowRight, shift: true):
        _HaResizeIntent(1, 0),
    SingleActivator(LogicalKeyboardKey.arrowUp, shift: true): _HaResizeIntent(
      0,
      -1,
    ),
    SingleActivator(LogicalKeyboardKey.arrowDown, shift: true): _HaResizeIntent(
      0,
      1,
    ),
    SingleActivator(LogicalKeyboardKey.delete): _HaRemoveIntent(),
    SingleActivator(LogicalKeyboardKey.backspace): _HaRemoveIntent(),
    SingleActivator(LogicalKeyboardKey.escape): _HaDeselectIntent(),
  };

  @override
  void dispose() {
    _canvasFocus.dispose();
    super.dispose();
  }

  int get _keyboardStep => widget.controller.snapToGrid ? 8 : 4;

  void _onDragStart(int index) {
    _dragRemX = 0;
    _dragRemY = 0;
    widget.controller.selectElement(index);
    _canvasFocus.requestFocus();
    setState(() => _isInteracting = true);
  }

  void _onDragDelta(int index, Offset delta, double scaleX, double scaleY) {
    if (scaleX <= 0 || scaleY <= 0) return;
    _dragRemX += delta.dx / scaleX;
    _dragRemY += delta.dy / scaleY;
    final step = widget.controller.snapToGrid
        ? HaOdlElementGeometry.gridStep
        : 1;
    final dx = (_dragRemX / step).truncate() * step;
    final dy = (_dragRemY / step).truncate() * step;
    if (dx != 0 || dy != 0) {
      _dragRemX -= dx;
      _dragRemY -= dy;
      widget.controller.moveElement(index, dx: dx, dy: dy);
    }
  }

  void _onDragEnd() {
    _dragRemX = 0;
    _dragRemY = 0;
    if (_isInteracting) {
      setState(() => _isInteracting = false);
    }
  }

  void _onResizeStart(int index) {
    _resizeRemX = 0;
    _resizeRemY = 0;
    widget.controller.selectElement(index);
    _canvasFocus.requestFocus();
    setState(() => _isInteracting = true);
  }

  void _onResizeDelta(int index, Offset delta, double scaleX, double scaleY) {
    if (scaleX <= 0 || scaleY <= 0) return;
    _resizeRemX += delta.dx / scaleX;
    _resizeRemY += delta.dy / scaleY;
    final step = widget.controller.snapToGrid
        ? HaOdlElementGeometry.gridStep
        : 1;
    final dx = (_resizeRemX / step).truncate() * step;
    final dy = (_resizeRemY / step).truncate() * step;
    if (dx != 0 || dy != 0) {
      _resizeRemX -= dx;
      _resizeRemY -= dy;
      widget.controller.resizeElement(index, dx: dx, dy: dy);
    }
  }

  void _onResizeEnd() {
    _resizeRemX = 0;
    _resizeRemY = 0;
    if (_isInteracting) {
      setState(() => _isInteracting = false);
    }
  }

  @override
  Widget build(BuildContext context) {
    final ctrl = widget.controller;
    final panelW = ctrl.panelWidth > 0 ? ctrl.panelWidth : 400;
    final panelH = ctrl.panelHeight > 0 ? ctrl.panelHeight : 300;
    final selected = ctrl.selectedElement;

    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      mainAxisSize: MainAxisSize.min,
      children: [
        Semantics(
          container: true,
          label:
              'Interactive OpenDisplay WYSIWYG canvas, $panelW by $panelH pixels, ${ctrl.elements.length} elements',
          hint: 'Tap an element to select, drag to move, drag the corner handle to resize, or use arrow keys to nudge',
          child: FocusableActionDetector(
            key: const ValueKey('ha_wysiwyg_focus_detector'),
            focusNode: _canvasFocus,
            shortcuts: _shortcuts,
            actions: <Type, Action<Intent>>{
              _HaNudgeIntent: CallbackAction<_HaNudgeIntent>(
                onInvoke: (intent) {
                  final idx = ctrl.selectedIndex;
                  if (idx != null) {
                    ctrl.moveElement(
                      idx,
                      dx: intent.dx * _keyboardStep,
                      dy: intent.dy * _keyboardStep,
                    );
                  }
                  return null;
                },
              ),
              _HaResizeIntent: CallbackAction<_HaResizeIntent>(
                onInvoke: (intent) {
                  final idx = ctrl.selectedIndex;
                  if (idx != null) {
                    ctrl.resizeElement(
                      idx,
                      dx: intent.dx * _keyboardStep,
                      dy: intent.dy * _keyboardStep,
                    );
                  }
                  return null;
                },
              ),
              _HaRemoveIntent: CallbackAction<_HaRemoveIntent>(
                onInvoke: (_) {
                  ctrl.removeSelectedElement();
                  return null;
                },
              ),
              _HaDeselectIntent: CallbackAction<_HaDeselectIntent>(
                onInvoke: (_) {
                  ctrl.selectElement(null);
                  return null;
                },
              ),
            },
            child: LayoutBuilder(
              builder: (context, constraints) {
                final availW = math.max(
                  80.0,
                  constraints.maxWidth - (_outerBezelInset * 2),
                );
                final aspect = panelW / panelH;
                double boxH = math.min(widget.maxHeight, availW / aspect);
                double boxW = boxH * aspect;
                if (boxW > availW) {
                  boxW = availW;
                  boxH = boxW / aspect;
                }
                final surfaceW = math.max(1.0, boxW - (_innerBorderInset * 2));
                final surfaceH = math.max(1.0, boxH - (_innerBorderInset * 2));
                final scaleX = surfaceW / panelW;
                final scaleY = surfaceH / panelH;

                return Stack(
                  alignment: Alignment.center,
                  clipBehavior: Clip.none,
                  children: [
                    PhysicalEpaperPreview(
                      image: ctrl.previewImage,
                      panelWidth: panelW,
                      panelHeight: panelH,
                      colorSchemeWire: ctrl.colorSchemeWire,
                      algorithmLabel: 'Rust ODL Engine',
                      paletteLabel: ctrl.preset.label,
                      isRefreshing:
                          ctrl.isRenderingPreview && ctrl.previewImage == null,
                      errorText: ctrl.previewError,
                      maxHeight: widget.maxHeight,
                      showCaption: false,
                    ),
                    Padding(
                      padding: const EdgeInsets.all(_totalBezelInset),
                      child: SizedBox(
                        key: const ValueKey('ha_wysiwyg_overlay_surface'),
                        width: surfaceW,
                        height: surfaceH,
                        child: Stack(
                          clipBehavior: Clip.none,
                          children: [
                            for (var i = 0; i < ctrl.elements.length; i++)
                              if (ctrl.selectedIndex != i)
                                _buildElementOverlay(
                                  ctrl: ctrl,
                                  index: i,
                                  el: ctrl.elements[i],
                                  panelW: panelW,
                                  panelH: panelH,
                                  scaleX: scaleX,
                                  scaleY: scaleY,
                                  isSelected: false,
                                ),
                            if (ctrl.selectedIndex != null &&
                                ctrl.selectedIndex! < ctrl.elements.length) ...[
                              _buildElementOverlay(
                                ctrl: ctrl,
                                index: ctrl.selectedIndex!,
                                el: ctrl.elements[ctrl.selectedIndex!],
                                panelW: panelW,
                                panelH: panelH,
                                scaleX: scaleX,
                                scaleY: scaleY,
                                isSelected: true,
                              ),
                              _buildSelectedResizeHandle(
                                ctrl: ctrl,
                                index: ctrl.selectedIndex!,
                                el: ctrl.elements[ctrl.selectedIndex!],
                                panelW: panelW,
                                panelH: panelH,
                                surfaceW: surfaceW,
                                surfaceH: surfaceH,
                                scaleX: scaleX,
                                scaleY: scaleY,
                              ),
                            ],
                          ],
                        ),
                      ),
                    ),
                  ],
                );
              },
            ),
          ),
        ),
        const SizedBox(height: 8),
        Row(
          children: [
            Expanded(
              child: Text(
                selected == null
                    ? '$panelW×$panelH px · ${ctrl.preset.label} · Rust ODL Engine'
                    : '${selected.type.label} · x:${selected.x} y:${selected.y}'
                          '${selected.xEnd != null ? " → ${selected.xEnd},${selected.yEnd}" : " · sz:${selected.type == HaOdlElementType.circle ? selected.radius : selected.size}"}',
                key: const ValueKey('ha_canvas_coords_readout'),
                style: const TextStyle(
                  fontSize: 11.5,
                  color: StudioColors.mutedInk,
                  fontWeight: FontWeight.w500,
                ),
                overflow: TextOverflow.ellipsis,
              ),
            ),
          ],
        ),
        const SizedBox(height: 8),
        _SnapAndAlignBar(controller: ctrl),
      ],
    );
  }

  Widget _buildElementOverlay({
    required HaDashboardController ctrl,
    required int index,
    required HaOdlElement el,
    required int panelW,
    required int panelH,
    required double scaleX,
    required double scaleY,
    required bool isSelected,
  }) {
    final rect = HaOdlElementGeometry.boundsOf(
      el,
      ctrl.entityById,
      panelWidth: panelW,
      panelHeight: panelH,
    );
    final left = rect.left * scaleX;
    final top = rect.top * scaleY;
    final width = math.max(24.0, rect.width * scaleX);
    final height = math.max(24.0, rect.height * scaleY);

    return Positioned(
      left: left,
      top: top,
      width: width,
      height: height,
      child: Stack(
        clipBehavior: Clip.none,
        children: [
          Positioned.fill(
            child: Semantics(
              button: true,
              selected: isSelected,
              label: '${el.summaryTitle} at x ${el.x}, y ${el.y}',
              child: GestureDetector(
                key: ValueKey('ha_canvas_el_$index'),
                behavior: HitTestBehavior.opaque,
                onTap: () {
                  ctrl.selectElement(index);
                  _canvasFocus.requestFocus();
                },
                onPanStart: (_) => _onDragStart(index),
                onPanUpdate: (d) =>
                    _onDragDelta(index, d.delta, scaleX, scaleY),
                onPanEnd: (_) => _onDragEnd(),
                onPanCancel: _onDragEnd,
                child: MouseRegion(
                  cursor: isSelected
                      ? SystemMouseCursors.grab
                      : SystemMouseCursors.click,
                  child: DecoratedBox(
                    decoration: BoxDecoration(
                      color: isSelected
                          ? StudioColors.terracotta.withValues(alpha: 0.08)
                          : Colors.transparent,
                      borderRadius: BorderRadius.circular(3),
                      border: Border.all(
                        color: isSelected
                            ? StudioColors.terracotta
                            : StudioColors.charcoal.withValues(alpha: 0.18),
                        width: isSelected ? 2.0 : 1.0,
                      ),
                      boxShadow: isSelected
                          ? const [
                              BoxShadow(
                                color: Color(0xCCFFFFFF),
                                spreadRadius: 1,
                                blurRadius: 0,
                              ),
                            ]
                          : null,
                    ),
                    child: el.type == HaOdlElementType.dlimg
                        ? _buildDlimgPreview(ctrl, el)
                        : null,
                  ),
                ),
              ),
            ),
          ),
          if (isSelected && _isInteracting)
            Positioned(
              left: 0,
              top: -20,
              child: IgnorePointer(
                child: Container(
                  padding: const EdgeInsets.symmetric(
                    horizontal: 6,
                    vertical: 2,
                  ),
                  decoration: BoxDecoration(
                    color: StudioColors.charcoal.withValues(alpha: 0.88),
                    borderRadius: BorderRadius.circular(4),
                  ),
                  child: Text(
                    '${el.x},${el.y}',
                    style: const TextStyle(
                      color: Colors.white,
                      fontSize: 10,
                      fontWeight: FontWeight.w600,
                    ),
                  ),
                ),
              ),
            ),
        ],
      ),
    );
  }

  /// Renders the `>= 44×44` finger-friendly resize handle as a top-level child
  /// of the canvas overlay [Stack] so it is never occluded by sibling elements
  /// and always stays inside the Stack's hit-test bounds.
  Widget _buildDlimgPreview(HaDashboardController ctrl, HaOdlElement el) {
    final bytes = ctrl.imagePreviewFor(el);
    if (bytes != null && bytes.isNotEmpty) {
      final fit = switch (el.resizeMethod) {
        'cover' => BoxFit.cover,
        'stretch' => BoxFit.fill,
        _ => BoxFit.contain,
      };
      return ClipRRect(
        borderRadius: BorderRadius.circular(2),
        child: Image.memory(bytes, fit: fit, gaplessPlayback: true),
      );
    }
    return Center(
      child: Column(
        mainAxisSize: MainAxisSize.min,
        children: [
          const Icon(
            Icons.image_outlined,
            size: 20,
            color: StudioColors.mutedInk,
          ),
          if (el.hasEntityBinding || el.imageUrl.trim().isNotEmpty)
            Text(
              el.hasEntityBinding ? el.entityId! : 'Image',
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
              style: const TextStyle(fontSize: 9, color: StudioColors.mutedInk),
            ),
        ],
      ),
    );
  }

  Widget _buildSelectedResizeHandle({
    required HaDashboardController ctrl,
    required int index,
    required HaOdlElement el,
    required int panelW,
    required int panelH,
    required double surfaceW,
    required double surfaceH,
    required double scaleX,
    required double scaleY,
  }) {
    final rect = HaOdlElementGeometry.boundsOf(
      el,
      ctrl.entityById,
      panelWidth: panelW,
      panelHeight: panelH,
    );
    final boxLeft = rect.left * scaleX;
    final boxTop = rect.top * scaleY;
    final boxW = math.max(24.0, rect.width * scaleX);
    final boxH = math.max(24.0, rect.height * scaleY);
    final maxLeft = math.max(0.0, surfaceW - 44.0);
    final maxTop = math.max(0.0, surfaceH - 44.0);
    final handleLeft = (boxLeft + boxW - 22.0).clamp(0.0, maxLeft);
    final handleTop = (boxTop + boxH - 22.0).clamp(0.0, maxTop);

    return Positioned(
      left: handleLeft,
      top: handleTop,
      child: _FingerFriendlyResizeHandle(
        onStart: () => _onResizeStart(index),
        onDelta: (delta) => _onResizeDelta(index, delta, scaleX, scaleY),
        onEnd: _onResizeEnd,
      ),
    );
  }
}

class _FingerFriendlyResizeHandle extends StatelessWidget {
  const _FingerFriendlyResizeHandle({
    required this.onStart,
    required this.onDelta,
    required this.onEnd,
  });

  final VoidCallback onStart;
  final ValueChanged<Offset> onDelta;
  final VoidCallback onEnd;

  @override
  Widget build(BuildContext context) {
    return Semantics(
      label: 'Resize selected element',
      child: Listener(
        key: const ValueKey('ha_canvas_resize_handle'),
        behavior: HitTestBehavior.opaque,
        onPointerDown: (_) => onStart(),
        onPointerMove: (event) => onDelta(event.delta),
        onPointerUp: (_) => onEnd(),
        onPointerCancel: (_) => onEnd(),
        child: MouseRegion(
          cursor: SystemMouseCursors.resizeDownRight,
          child: SizedBox(
            width: 44,
            height: 44,
            child: Center(
              child: Container(
                width: 22,
                height: 22,
                decoration: BoxDecoration(
                  color: StudioColors.terracotta,
                  shape: BoxShape.circle,
                  border: Border.all(color: Colors.white, width: 1.8),
                  boxShadow: const [
                    BoxShadow(color: Color(0x44000000), blurRadius: 4),
                  ],
                ),
                child: const Icon(
                  Icons.open_in_full,
                  size: 11,
                  color: Colors.white,
                ),
              ),
            ),
          ),
        ),
      ),
    );
  }
}

class _SnapAndAlignBar extends StatelessWidget {
  const _SnapAndAlignBar({required this.controller});

  final HaDashboardController controller;

  @override
  Widget build(BuildContext context) {
    final hasSelection = controller.selectedElement != null;
    return Wrap(
      spacing: 6,
      runSpacing: 6,
      crossAxisAlignment: WrapCrossAlignment.center,
      children: [
        FilterChip(
          key: const ValueKey('ha_snap_grid_chip'),
          label: const Text('Snap 8px'),
          selected: controller.snapToGrid,
          onSelected: controller.setSnapToGrid,
          visualDensity: VisualDensity.compact,
        ),
        for (final align in HaElementAlignment.values)
          ActionChip(
            key: ValueKey('ha_align_${align.name}'),
            label: Text(align.label),
            visualDensity: VisualDensity.compact,
            onPressed: hasSelection
                ? () => controller.alignSelectedElement(align)
                : null,
          ),
      ],
    );
  }
}
