// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:math' as math;
import 'dart:ui' as ui;

import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';
import 'radial_rotation_dial.dart';
import 'smart_crop_controller.dart';
import 'smart_crop_models.dart';

/// Complete adaptive Smart Crop & Flick-to-Send Studio workspace (`OD-56`).
///
/// Matches the warm paper-inspired Material 3 visual reference:
/// - Interactive dark-backed crop viewport with crisp white L-bracket corner
///   handles and floating `Crop | Panel/4:3/16:9/1:1 | Flip H/V` pill bar.
/// - Radial `-180°..+180°` dial with `Rotate 90°`, `Rotate 180°`,
///   `Straighten`, and `Fit to Screen` controls.
/// - Upward flick-to-send gesture routing the exact same cropped+dithered
///   pixels through the normal upload queue with Pipe downgrade, progress,
///   and error surfacing.
class SmartCropStudioPanel extends StatelessWidget {
  const SmartCropStudioPanel({
    super.key,
    required this.controller,
    this.viewportHeight = 250,
  });

  final SmartCropController controller;
  final double viewportHeight;

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: controller,
      builder: (context, _) {
        final device = controller.targetDevice;
        final frame = controller.renderedFrame;
        return LayoutBuilder(
          builder: (context, constraints) {
            final isDesktop = constraints.maxWidth >= StudioBreakpoints.desktop;
            return Card(
              child: Padding(
                padding: const EdgeInsets.all(14),
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.stretch,
                  mainAxisSize: MainAxisSize.min,
                  children: [
                    _HeaderBar(
                      device: device,
                      frame: frame,
                      onAutoFrame: () =>
                          unawaited(controller.applySmartSaliencyCrop()),
                    ),
                    const SizedBox(height: 12),
                    SmartCropViewport(
                      controller: controller,
                      height: viewportHeight,
                    ),
                    const SizedBox(height: 12),
                    if (isDesktop)
                      _DesktopRotationControls(controller: controller)
                    else
                      _MobileSelectAndRotateControls(controller: controller),
                    const SizedBox(height: 12),
                    _FlickToSendBar(controller: controller),
                  ],
                ),
              ),
            );
          },
        );
      },
    );
  }
}

class _HeaderBar extends StatelessWidget {
  const _HeaderBar({
    required this.device,
    required this.frame,
    required this.onAutoFrame,
  });

  final SmartCropTargetDevice device;
  final SmartCropRenderedFrame? frame;
  final VoidCallback onAutoFrame;

  @override
  Widget build(BuildContext context) {
    final dimText = frame != null
        ? '${frame!.width}×${frame!.height} px'
        : '${device.panelWidth}×${device.panelHeight} px';

    return Row(
      children: [
        Expanded(
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              const Text(
                'Smart Crop & Rotate',
                style: TextStyle(
                  fontSize: 15,
                  fontWeight: FontWeight.w600,
                  color: StudioColors.charcoal,
                ),
              ),
              const SizedBox(height: 2),
              Text(
                '${device.displayName} · $dimText',
                key: const ValueKey('smart_crop_panel_dimensions'),
                style: const TextStyle(
                  fontSize: 12,
                  color: StudioColors.mutedInk,
                ),
              ),
            ],
          ),
        ),
        OutlinedButton.icon(
          key: const ValueKey('smart_crop_auto_saliency_btn'),
          onPressed: onAutoFrame,
          icon: const Icon(Icons.auto_fix_high_rounded, size: 15),
          label: const Text('Smart Frame'),
          style: OutlinedButton.styleFrom(
            visualDensity: VisualDensity.compact,
            padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 6),
          ),
        ),
      ],
    );
  }
}

/// Interactive dark-backed crop viewport with crisp white L-bracket corner
/// handles, interior drag pan, floating `Crop | Aspect | Flip H/V` pill bar,
/// and upward flick-to-send gesture (`OD-56`).
class SmartCropViewport extends StatefulWidget {
  const SmartCropViewport({
    super.key,
    required this.controller,
    this.height = 250,
    this.onPointerDragStateChanged,
  });

  final SmartCropController controller;
  final double height;
  final ValueChanged<bool>? onPointerDragStateChanged;

  @override
  State<SmartCropViewport> createState() => _SmartCropViewportState();
}

enum _DragHandle { none, topLeft, topRight, bottomLeft, bottomRight, interior }

class _SmartCropViewportState extends State<SmartCropViewport> {
  _DragHandle _activeHandle = _DragHandle.none;
  SmartCropRect _dragStartRect = SmartCropRect.full;
  SmartCropRect? _draftCropRect;
  Offset _dragStartPos = Offset.zero;

  static const double _handleHitRadius = 38.0;

  Rect _imageDisplayRect(Size viewportSize) {
    final ctrl = widget.controller;
    final imgW = ctrl.orientedWidth > 0 ? ctrl.orientedWidth.toDouble() : 4.0;
    final imgH = ctrl.orientedHeight > 0 ? ctrl.orientedHeight.toDouble() : 3.0;
    final fitted = applyBoxFit(
      BoxFit.contain,
      Size(imgW, imgH),
      viewportSize,
    );
    final dst = fitted.destination;
    return Rect.fromCenter(
      center: Offset(viewportSize.width * 0.5, viewportSize.height * 0.5),
      width: dst.width,
      height: dst.height,
    );
  }

  _DragHandle _hitTestHandle(Offset local, Rect cropPx) {
    if ((local - cropPx.topLeft).distance <= _handleHitRadius) {
      return _DragHandle.topLeft;
    }
    if ((local - cropPx.topRight).distance <= _handleHitRadius) {
      return _DragHandle.topRight;
    }
    if ((local - cropPx.bottomLeft).distance <= _handleHitRadius) {
      return _DragHandle.bottomLeft;
    }
    if ((local - cropPx.bottomRight).distance <= _handleHitRadius) {
      return _DragHandle.bottomRight;
    }
    if (cropPx.contains(local)) {
      return _DragHandle.interior;
    }
    return _DragHandle.none;
  }

  void _onPanStart(DragStartDetails details, Size viewportSize) {
    final imgRect = _imageDisplayRect(viewportSize);
    final crop = widget.controller.transform.cropRect;
    final cropPx = Rect.fromLTWH(
      imgRect.left + crop.x * imgRect.width,
      imgRect.top + crop.y * imgRect.height,
      crop.width * imgRect.width,
      crop.height * imgRect.height,
    );
    _activeHandle = _hitTestHandle(details.localPosition, cropPx);
    _dragStartRect = crop;
    _dragStartPos = details.localPosition;
  }

  SmartCropRect _constrainCornerRect({
    required _DragHandle handle,
    required SmartCropRect start,
    required double dx,
    required double dy,
    required double minSize,
  }) {
    final ctrl = widget.controller;
    final targetAspect = ctrl.effectiveAspectRatio;
    final double? normAspect;
    if (targetAspect != null &&
        ctrl.orientedWidth > 0 &&
        ctrl.orientedHeight > 0) {
      final srcAspect = ctrl.orientedWidth / ctrl.orientedHeight;
      normAspect = targetAspect / srcAspect;
    } else {
      normAspect = null;
    }

    double w;
    double h;
    double x;
    double y;

    switch (handle) {
      case _DragHandle.topLeft:
        x = (start.x + dx).clamp(0.0, start.right - minSize);
        y = (start.y + dy).clamp(0.0, start.bottom - minSize);
        w = start.right - x;
        h = start.bottom - y;
        if (normAspect != null) {
          if (w / h > normAspect) {
            w = h * normAspect;
          } else {
            h = w / normAspect;
          }
          x = (start.right - w).clamp(0.0, start.right - minSize);
          y = (start.bottom - h).clamp(0.0, start.bottom - minSize);
          w = start.right - x;
          h = start.bottom - y;
        }
      case _DragHandle.topRight:
        final newRight = (start.right + dx).clamp(start.x + minSize, 1.0);
        y = (start.y + dy).clamp(0.0, start.bottom - minSize);
        w = newRight - start.x;
        h = start.bottom - y;
        x = start.x;
        if (normAspect != null) {
          if (w / h > normAspect) {
            w = h * normAspect;
          } else {
            h = w / normAspect;
          }
          y = (start.bottom - h).clamp(0.0, start.bottom - minSize);
          w = w.clamp(minSize, 1.0 - start.x);
          h = start.bottom - y;
        }
      case _DragHandle.bottomLeft:
        x = (start.x + dx).clamp(0.0, start.right - minSize);
        final newBottom = (start.bottom + dy).clamp(start.y + minSize, 1.0);
        w = start.right - x;
        h = newBottom - start.y;
        y = start.y;
        if (normAspect != null) {
          if (w / h > normAspect) {
            w = h * normAspect;
          } else {
            h = w / normAspect;
          }
          x = (start.right - w).clamp(0.0, start.right - minSize);
          h = h.clamp(minSize, 1.0 - start.y);
          w = start.right - x;
        }
      case _DragHandle.bottomRight:
        final newRight = (start.right + dx).clamp(start.x + minSize, 1.0);
        final newBottom = (start.bottom + dy).clamp(start.y + minSize, 1.0);
        w = newRight - start.x;
        h = newBottom - start.y;
        x = start.x;
        y = start.y;
        if (normAspect != null) {
          if (w / h > normAspect) {
            w = h * normAspect;
          } else {
            h = w / normAspect;
          }
          w = w.clamp(minSize, 1.0 - start.x);
          h = h.clamp(minSize, 1.0 - start.y);
        }
      case _DragHandle.interior:
      case _DragHandle.none:
        return start;
    }

    return SmartCropRect(x: x, y: y, width: w, height: h).clamped(
      minExtent: minSize,
    );
  }

  void _onPanUpdate(DragUpdateDetails details, Size viewportSize) {
    if (_activeHandle == _DragHandle.none) return;
    final imgRect = _imageDisplayRect(viewportSize);
    if (imgRect.width <= 1 || imgRect.height <= 1) return;

    final dx = (details.localPosition.dx - _dragStartPos.dx) / imgRect.width;
    final dy = (details.localPosition.dy - _dragStartPos.dy) / imgRect.height;
    final start = _dragStartRect;

    const minSize = 0.12;
    final SmartCropRect next;
    if (_activeHandle == _DragHandle.interior) {
      next = SmartCropRect(
        x: (start.x + dx).clamp(0.0, 1.0 - start.width),
        y: (start.y + dy).clamp(0.0, 1.0 - start.height),
        width: start.width,
        height: start.height,
      );
    } else {
      next = _constrainCornerRect(
        handle: _activeHandle,
        start: start,
        dx: dx,
        dy: dy,
        minSize: minSize,
      );
    }

    // Zero FFI inside onPanUpdate: repaint local draft overlay at 60–120 fps.
    setState(() {
      _draftCropRect = next;
    });
  }

  void _onPanEnd(DragEndDetails details) {
    final committed = _draftCropRect;
    _activeHandle = _DragHandle.none;
    _draftCropRect = null;
    if (committed != null) {
      unawaited(widget.controller.setManualCropRect(committed));
    }
  }

  void _onPanCancel() {
    if (_activeHandle == _DragHandle.none && _draftCropRect == null) return;
    setState(() {
      _activeHandle = _DragHandle.none;
      _draftCropRect = null;
    });
  }

  @override
  Widget build(BuildContext context) {
    final ctrl = widget.controller;
    final transform = ctrl.transform;
    final displayedCrop = _draftCropRect ?? transform.cropRect;

    return Column(
      mainAxisSize: MainAxisSize.min,
      children: [
        Listener(
          onPointerDown: (_) => widget.onPointerDragStateChanged?.call(true),
          onPointerUp: (_) => widget.onPointerDragStateChanged?.call(false),
          onPointerCancel: (_) => widget.onPointerDragStateChanged?.call(false),
          child: Container(
            key: const ValueKey('smart_crop_viewport'),
            height: widget.height,
            decoration: BoxDecoration(
              color: const Color(0xFF23201E),
              borderRadius: BorderRadius.circular(12),
            ),
            clipBehavior: Clip.antiAlias,
            child: LayoutBuilder(
              builder: (context, constraints) {
                final size = Size(constraints.maxWidth, constraints.maxHeight);
                final imgRect = _imageDisplayRect(size);

                return Stack(
                  fit: StackFit.expand,
                  children: [
                    GestureDetector(
                      behavior: HitTestBehavior.opaque,
                      onPanStart: (d) => _onPanStart(d, size),
                      onPanUpdate: (d) => _onPanUpdate(d, size),
                      onPanEnd: _onPanEnd,
                      onPanCancel: _onPanCancel,
                      child: CustomPaint(
                        painter: _CropViewportPainter(
                          image: ctrl.orientedSourceImage,
                          imageRect: imgRect,
                          cropRect: displayedCrop,
                          saliency: ctrl.latestSaliency,
                          showCropGuides:
                              transform.fitMode == SmartCropFitMode.cover,
                        ),
                      ),
                    ),
                    if (ctrl.previewBusy)
                      const Positioned(
                        top: 10,
                        right: 10,
                        child: SizedBox(
                          width: 18,
                          height: 18,
                          child: CircularProgressIndicator(
                            strokeWidth: 2,
                            color: Colors.white,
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
        Center(child: _FloatingCropPillBar(controller: ctrl)),
      ],
    );
  }
}

class _CropViewportPainter extends CustomPainter {
  _CropViewportPainter({
    required this.image,
    required this.imageRect,
    required this.cropRect,
    required this.saliency,
    required this.showCropGuides,
  });

  final ui.Image? image;
  final Rect imageRect;
  final SmartCropRect cropRect;
  final SaliencyResult? saliency;
  final bool showCropGuides;

  @override
  void paint(Canvas canvas, Size size) {
    if (image != null) {
      paintImage(
        canvas: canvas,
        rect: imageRect,
        image: image!,
        fit: BoxFit.fill,
        filterQuality: FilterQuality.medium,
      );
    } else {
      // Subtle paper placeholder grid when no decoded ui.Image is loaded yet.
      canvas.drawRect(
        imageRect,
        Paint()..color = const Color(0xFF332F2C),
      );
    }

    if (!showCropGuides) return;

    final cropPx = Rect.fromLTWH(
      imageRect.left + cropRect.x * imageRect.width,
      imageRect.top + cropRect.y * imageRect.height,
      cropRect.width * imageRect.width,
      cropRect.height * imageRect.height,
    );

    // Dim area outside the crop frame.
    final dimPaint = Paint()..color = Colors.black.withValues(alpha: 0.45);
    final outer = Path()..addRect(Offset.zero & size);
    final inner = Path()..addRect(cropPx);
    canvas.drawPath(
      Path.combine(PathOperation.difference, outer, inner),
      dimPaint,
    );

    // Thin white border + subtle rule-of-thirds grid.
    canvas.drawRect(
      cropPx,
      Paint()
        ..color = Colors.white.withValues(alpha: 0.72)
        ..style = PaintingStyle.stroke
        ..strokeWidth = 1.2,
    );

    final gridPaint = Paint()
      ..color = Colors.white.withValues(alpha: 0.25)
      ..strokeWidth = 0.8;
    for (var i = 1; i <= 2; i++) {
      final gx = cropPx.left + cropPx.width * (i / 3.0);
      final gy = cropPx.top + cropPx.height * (i / 3.0);
      canvas.drawLine(
        Offset(gx, cropPx.top),
        Offset(gx, cropPx.bottom),
        gridPaint,
      );
      canvas.drawLine(
        Offset(cropPx.left, gy),
        Offset(cropPx.right, gy),
        gridPaint,
      );
    }

    // Crisp white L-bracket corner handles matching both reference mockups.
    final handleLen = math.min(
      18.0,
      math.min(cropPx.width, cropPx.height) * 0.25,
    );
    final cornerPaint = Paint()
      ..color = Colors.white
      ..style = PaintingStyle.stroke
      ..strokeWidth = 3.0
      ..strokeCap = StrokeCap.square;

    // Top-left
    canvas.drawLine(
      cropPx.topLeft,
      cropPx.topLeft + Offset(handleLen, 0),
      cornerPaint,
    );
    canvas.drawLine(
      cropPx.topLeft,
      cropPx.topLeft + Offset(0, handleLen),
      cornerPaint,
    );
    // Top-right
    canvas.drawLine(
      cropPx.topRight,
      cropPx.topRight + Offset(-handleLen, 0),
      cornerPaint,
    );
    canvas.drawLine(
      cropPx.topRight,
      cropPx.topRight + Offset(0, handleLen),
      cornerPaint,
    );
    // Bottom-left
    canvas.drawLine(
      cropPx.bottomLeft,
      cropPx.bottomLeft + Offset(handleLen, 0),
      cornerPaint,
    );
    canvas.drawLine(
      cropPx.bottomLeft,
      cropPx.bottomLeft + Offset(0, -handleLen),
      cornerPaint,
    );
    // Bottom-right
    canvas.drawLine(
      cropPx.bottomRight,
      cropPx.bottomRight + Offset(-handleLen, 0),
      cornerPaint,
    );
    canvas.drawLine(
      cropPx.bottomRight,
      cropPx.bottomRight + Offset(0, -handleLen),
      cornerPaint,
    );
  }

  @override
  bool shouldRepaint(covariant _CropViewportPainter oldDelegate) =>
      oldDelegate.image != image ||
      oldDelegate.imageRect != imageRect ||
      oldDelegate.cropRect != cropRect ||
      oldDelegate.showCropGuides != showCropGuides;
}

/// Floating translucent dark pill bar (`Crop`, `Panel / 4:3 / 16:9 / 1:1`,
/// `Flip H`, `Flip V`) matching Mockup 2.
class _FloatingCropPillBar extends StatelessWidget {
  const _FloatingCropPillBar({required this.controller});

  final SmartCropController controller;

  @override
  Widget build(BuildContext context) {
    final t = controller.transform;
    return Container(
      key: const ValueKey('smart_crop_floating_bar'),
      padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 5),
      decoration: BoxDecoration(
        color: Colors.black.withValues(alpha: 0.68),
        borderRadius: BorderRadius.circular(10),
        border: Border.all(color: Colors.white.withValues(alpha: 0.16)),
      ),
      child: SingleChildScrollView(
        scrollDirection: Axis.horizontal,
        child: Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            _BarAction(
              key: const ValueKey('crop_bar_panel_aspect'),
              icon: Icons.crop_rounded,
              label: t.aspectPreset.label,
              active: t.fitMode == SmartCropFitMode.cover,
              onTap: () {
                const cycle = [
                  SmartCropAspectPreset.panel,
                  SmartCropAspectPreset.ratio4x3,
                  SmartCropAspectPreset.ratio16x9,
                  SmartCropAspectPreset.ratio1x1,
                ];
                final idx = cycle.indexOf(t.aspectPreset);
                final next = cycle[(idx + 1) % cycle.length];
                unawaited(controller.setAspectPreset(next));
              },
            ),
            _BarDivider(),
            _BarAction(
              key: const ValueKey('crop_bar_fit_contain'),
              icon: Icons.fit_screen_rounded,
              label: 'Fit',
              active: t.fitMode == SmartCropFitMode.contain,
              onTap: () => unawaited(
                controller.setFitMode(
                  t.fitMode == SmartCropFitMode.contain
                      ? SmartCropFitMode.cover
                      : SmartCropFitMode.contain,
                ),
              ),
            ),
            _BarDivider(),
            _BarAction(
              key: const ValueKey('crop_bar_flip_h'),
              icon: Icons.flip_rounded,
              label: 'Flip H',
              active: t.flipHorizontal,
              onTap: () => unawaited(controller.toggleFlipHorizontal()),
            ),
            _BarDivider(),
            _BarAction(
              key: const ValueKey('crop_bar_flip_v'),
              icon: Icons.swap_vert_rounded,
              label: 'Flip V',
              active: t.flipVertical,
              onTap: () => unawaited(controller.toggleFlipVertical()),
            ),
          ],
        ),
      ),
    );
  }
}

class _BarDivider extends StatelessWidget {
  @override
  Widget build(BuildContext context) {
    return Container(
      width: 1,
      height: 16,
      margin: const EdgeInsets.symmetric(horizontal: 6),
      color: Colors.white.withValues(alpha: 0.2),
    );
  }
}

class _BarAction extends StatelessWidget {
  const _BarAction({
    super.key,
    required this.icon,
    required this.label,
    required this.active,
    required this.onTap,
  });

  final IconData icon;
  final String label;
  final bool active;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return InkWell(
      onTap: onTap,
      borderRadius: BorderRadius.circular(6),
      child: Padding(
        padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 3),
        child: Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            Icon(
              icon,
              size: 14,
              color: active ? StudioColors.terracottaBright : Colors.white,
            ),
            const SizedBox(width: 4),
            Text(
              label,
              style: TextStyle(
                fontSize: 11.5,
                fontWeight: active ? FontWeight.w600 : FontWeight.w500,
                color: active ? StudioColors.terracottaBright : Colors.white,
              ),
            ),
          ],
        ),
      ),
    );
  }
}

/// Mobile Screen 1 (`Select & Rotate`) 3-column grid:
/// Left (`Rotate 90°`, `Rotate 180°`), Center (Radial `-180°..+180°` dial),
/// Right (`Fit to Screen`, `Crop 4:3`).
class _MobileSelectAndRotateControls extends StatelessWidget {
  const _MobileSelectAndRotateControls({required this.controller});

  final SmartCropController controller;

  @override
  Widget build(BuildContext context) {
    final t = controller.transform;
    return Row(
      crossAxisAlignment: CrossAxisAlignment.center,
      children: [
        Expanded(
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              _SquareActionCard(
                key: const ValueKey('btn_rotate_90_cw'),
                icon: Icons.rotate_right_rounded,
                label: 'Rotate 90°',
                onTap: () => unawaited(controller.rotateBy90(clockwise: true)),
              ),
              const SizedBox(height: 8),
              _SquareActionCard(
                key: const ValueKey('btn_rotate_180'),
                icon: Icons.rotate_90_degrees_cw_rounded,
                label: 'Rotate 180°',
                onTap: () => unawaited(controller.rotate180()),
              ),
            ],
          ),
        ),
        const SizedBox(width: 10),
        RadialRotationDial(
          angleDeg: t.rotationDeg,
          onChanged: (deg) => unawaited(controller.setRotationDeg(deg)),
          size: 118,
        ),
        const SizedBox(width: 10),
        Expanded(
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              _SquareActionCard(
                key: const ValueKey('btn_fit_to_screen'),
                icon: Icons.fit_screen_rounded,
                label: 'Fit to Screen',
                selected: t.fitMode == SmartCropFitMode.contain,
                onTap: () => unawaited(
                  controller.setFitMode(
                    t.fitMode == SmartCropFitMode.contain
                        ? SmartCropFitMode.cover
                        : SmartCropFitMode.contain,
                  ),
                ),
              ),
              const SizedBox(height: 8),
              _SquareActionCard(
                key: const ValueKey('btn_crop_4_3'),
                icon: Icons.crop_rounded,
                label: 'Crop 4:3',
                selected:
                    t.fitMode == SmartCropFitMode.cover &&
                    t.aspectPreset == SmartCropAspectPreset.ratio4x3,
                onTap: () => unawaited(
                  controller.setAspectPreset(SmartCropAspectPreset.ratio4x3),
                ),
              ),
            ],
          ),
        ),
      ],
    );
  }
}

class _SquareActionCard extends StatelessWidget {
  const _SquareActionCard({
    super.key,
    required this.icon,
    required this.label,
    required this.onTap,
    this.selected = false,
  });

  final IconData icon;
  final String label;
  final VoidCallback onTap;
  final bool selected;

  @override
  Widget build(BuildContext context) {
    return InkWell(
      onTap: onTap,
      borderRadius: BorderRadius.circular(10),
      child: Container(
        padding: const EdgeInsets.symmetric(vertical: 10, horizontal: 8),
        decoration: BoxDecoration(
          color: selected
              ? StudioColors.terracottaSoft
              : StudioColors.surfaceCard,
          borderRadius: BorderRadius.circular(10),
          border: Border.all(
            color: selected ? StudioColors.terracotta : StudioColors.hairline,
          ),
        ),
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            Icon(
              icon,
              size: 18,
              color: selected ? StudioColors.terracotta : StudioColors.charcoal,
            ),
            const SizedBox(height: 4),
            Text(
              label,
              textAlign: TextAlign.center,
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
              style: TextStyle(
                fontSize: 11.5,
                fontWeight: FontWeight.w500,
                color: selected
                    ? StudioColors.terracotta
                    : StudioColors.charcoal,
              ),
            ),
          ],
        ),
      ),
    );
  }
}

/// Desktop Column 1 (`Rotation Controls`): circular radial dial + 4-button
/// stack (`Rotate 90° CCW`, `Rotate 90° CW`, `Rotate 180°`, `Straighten`).
class _DesktopRotationControls extends StatelessWidget {
  const _DesktopRotationControls({required this.controller});

  final SmartCropController controller;

  @override
  Widget build(BuildContext context) {
    return Row(
      crossAxisAlignment: CrossAxisAlignment.center,
      children: [
        RadialRotationDial(
          angleDeg: controller.transform.rotationDeg,
          onChanged: (deg) => unawaited(controller.setRotationDeg(deg)),
          size: 126,
        ),
        const SizedBox(width: 14),
        Expanded(
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              OutlinedButton.icon(
                key: const ValueKey('btn_rotate_90_ccw'),
                onPressed: () =>
                    unawaited(controller.rotateBy90(clockwise: false)),
                icon: const Icon(Icons.rotate_left_rounded, size: 16),
                label: const Text('Rotate 90° CCW'),
              ),
              const SizedBox(height: 6),
              OutlinedButton.icon(
                key: const ValueKey('btn_rotate_90_cw'),
                onPressed: () =>
                    unawaited(controller.rotateBy90(clockwise: true)),
                icon: const Icon(Icons.rotate_right_rounded, size: 16),
                label: const Text('Rotate 90° CW'),
              ),
              const SizedBox(height: 6),
              OutlinedButton.icon(
                key: const ValueKey('btn_rotate_180'),
                onPressed: () => unawaited(controller.rotate180()),
                icon: const Icon(Icons.rotate_90_degrees_cw_rounded, size: 16),
                label: const Text('Rotate 180°'),
              ),
              const SizedBox(height: 6),
              OutlinedButton.icon(
                key: const ValueKey('btn_straighten'),
                onPressed: () => unawaited(controller.straighten()),
                icon: const Icon(Icons.straighten_rounded, size: 16),
                label: const Text('Straighten'),
              ),
            ],
          ),
        ),
      ],
    );
  }
}

/// Upward flick-to-send surface routing through the normal upload queue with
/// Pipe downgrade notice, live progress bar, and error surfacing (`OD-56`).
class _FlickToSendBar extends StatefulWidget {
  const _FlickToSendBar({required this.controller});

  final SmartCropController controller;

  @override
  State<_FlickToSendBar> createState() => _FlickToSendBarState();
}

class _FlickToSendBarState extends State<_FlickToSendBar> {
  double _dragDy = 0.0;

  @override
  Widget build(BuildContext context) {
    final ctrl = widget.controller;
    final progress = ctrl.transferProgress;
    final device = ctrl.targetDevice;
    final isBusy =
        progress.stage == SmartCropTransferStage.queued ||
        progress.stage == SmartCropTransferStage.sending;

    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      mainAxisSize: MainAxisSize.min,
      children: [
        GestureDetector(
          key: const ValueKey('flick_to_send_gesture_zone'),
          behavior: HitTestBehavior.opaque,
          onVerticalDragStart: (_) => _dragDy = 0.0,
          onVerticalDragUpdate: (d) => _dragDy += d.delta.dy,
          onVerticalDragEnd: (details) {
            final velocityY = details.primaryVelocity ?? 0.0;
            // Upward flick (fast upward velocity or >= 36 px upward drag).
            if (velocityY < -280.0 || _dragDy <= -36.0) {
              unawaited(ctrl.flickSend());
            }
            _dragDy = 0.0;
          },
          onTap: isBusy ? null : () => unawaited(ctrl.flickSend()),
          child: Container(
            padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 12),
            decoration: BoxDecoration(
              color: StudioColors.terracotta,
              borderRadius: BorderRadius.circular(StudioRadii.control),
            ),
            child: Row(
              mainAxisAlignment: MainAxisAlignment.center,
              children: [
                Icon(
                  isBusy
                      ? Icons.sync_rounded
                      : Icons.swipe_up_rounded,
                  color: Colors.white,
                  size: 18,
                ),
                const SizedBox(width: 8),
                Flexible(
                  child: Text(
                    isBusy
                        ? (progress.message ?? 'Sending to ${device.displayName}…')
                        : 'Flick Up to Send · ${device.supportsPipe ? 'Pipe' : 'Standard'}',
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis,
                    style: const TextStyle(
                      fontSize: 13.5,
                      fontWeight: FontWeight.w600,
                      color: Colors.white,
                    ),
                  ),
                ),
              ],
            ),
          ),
        ),
        if (isBusy) ...[
          const SizedBox(height: 8),
          LinearProgressIndicator(
            key: const ValueKey('flick_send_progress_bar'),
            value: progress.fraction > 0 ? progress.fraction : null,
            color: StudioColors.terracotta,
            backgroundColor: StudioColors.hairline,
          ),
        ],
        if (progress.downgradedNotice != null) ...[
          const SizedBox(height: 8),
          Container(
            key: const ValueKey('flick_send_downgrade_banner'),
            padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 7),
            decoration: BoxDecoration(
              color: StudioColors.terracottaSoft,
              borderRadius: BorderRadius.circular(8),
              border: Border.all(color: StudioColors.terracotta),
            ),
            child: Row(
              children: [
                const Icon(
                  Icons.info_outline_rounded,
                  size: 15,
                  color: StudioColors.terracotta,
                ),
                const SizedBox(width: 6),
                Expanded(
                  child: Text(
                    progress.downgradedNotice!,
                    style: const TextStyle(
                      fontSize: 12,
                      color: StudioColors.charcoal,
                    ),
                  ),
                ),
              ],
            ),
          ),
        ],
        if (progress.stage == SmartCropTransferStage.completed &&
            progress.message != null) ...[
          const SizedBox(height: 6),
          Text(
            progress.message!,
            key: const ValueKey('flick_send_completed_status'),
            style: const TextStyle(
              fontSize: 12,
              fontWeight: FontWeight.w500,
              color: StudioColors.sageSuccess,
            ),
          ),
        ],
        if (ctrl.sendError != null) ...[
          const SizedBox(height: 6),
          Text(
            ctrl.sendError!,
            key: const ValueKey('flick_send_error_text'),
            style: const TextStyle(
              fontSize: 12,
              fontWeight: FontWeight.w500,
              color: StudioColors.crimsonAccent,
            ),
          ),
        ],
      ],
    );
  }
}
