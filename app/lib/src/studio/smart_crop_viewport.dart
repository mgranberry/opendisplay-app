// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:math' as math;
import 'dart:ui' as ui;

import 'package:flutter/material.dart';

import 'smart_crop_controller.dart';
import 'smart_crop_models.dart';
import 'smart_crop_scroll_lock.dart';

export 'smart_crop_scroll_lock.dart';
export 'smart_crop_studio_panel.dart';

/// Interactive dark-backed crop viewport with crisp white L-bracket corner
/// handles, interior drag pan, floating `Crop | Aspect | Flip H/V` pill bar,
/// and zero-FFI 60–120 fps draft overlay & GPU rotation transforms (`OD-56`).
class SmartCropViewport extends StatefulWidget {
  const SmartCropViewport({
    super.key,
    required this.controller,
    this.height = 250,
    this.scrollLockTracker,
    this.onPointerDragStateChanged,
  });

  final SmartCropController controller;
  final double height;
  final SmartCropScrollLockTracker? scrollLockTracker;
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
    final corner = switch (handle) {
      _DragHandle.topLeft => SmartCropCornerHandle.topLeft,
      _DragHandle.topRight => SmartCropCornerHandle.topRight,
      _DragHandle.bottomLeft => SmartCropCornerHandle.bottomLeft,
      _DragHandle.bottomRight => SmartCropCornerHandle.bottomRight,
      _DragHandle.interior || _DragHandle.none => null,
    };
    if (corner == null) return start;
    final ctrl = widget.controller;
    return constrainAspectLockedCornerRect(
      handle: corner,
      start: start,
      dx: dx,
      dy: dy,
      srcWidth: ctrl.orientedWidth,
      srcHeight: ctrl.orientedHeight,
      targetAspectRatio: ctrl.effectiveAspectRatio,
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
    setState(() {
      _activeHandle = _DragHandle.none;
      _draftCropRect = null;
    });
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

    return SizedBox(
      height: widget.height,
      child: Column(
        children: [
          Expanded(
            child: PointerScrollLock(
              tracker: widget.scrollLockTracker,
              onDragStateChanged: widget.onPointerDragStateChanged,
              child: Container(
                key: const ValueKey('smart_crop_viewport'),
                decoration: BoxDecoration(
                  color: const Color(0xFF23201E),
                  borderRadius: BorderRadius.circular(12),
                ),
                clipBehavior: Clip.antiAlias,
                child: LayoutBuilder(
                  builder: (context, constraints) {
                    final size = Size(
                      constraints.maxWidth,
                      constraints.maxHeight,
                    );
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
                          child: Listener(
                            onPointerCancel: (_) => _onPanCancel(),
                            child: CustomPaint(
                              painter: _CropViewportPainter(
                                image: ctrl.orientedSourceImage,
                                imageRect: imgRect,
                                cropRect: displayedCrop,
                                saliency: ctrl.latestSaliency,
                                showCropGuides:
                                    transform.fitMode == SmartCropFitMode.cover,
                                pendingRotationDeltaDeg:
                                    ctrl.pendingRotationDeltaDeg,
                              ),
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
          ),
          const SizedBox(height: 6),
          Center(child: FloatingCropPillBar(controller: ctrl)),
        ],
      ),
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
    required this.pendingRotationDeltaDeg,
  });

  final ui.Image? image;
  final Rect imageRect;
  final SmartCropRect cropRect;
  final SaliencyResult? saliency;
  final bool showCropGuides;
  final double pendingRotationDeltaDeg;

  @override
  void paint(Canvas canvas, Size size) {
    if (image != null) {
      final hasLiveRot = pendingRotationDeltaDeg.abs() > 0.05;
      if (hasLiveRot) {
        canvas.save();
        canvas.clipRect(Offset.zero & size);
        final center = imageRect.center;
        canvas.translate(center.dx, center.dy);
        canvas.rotate(pendingRotationDeltaDeg * math.pi / 180.0);
        canvas.translate(-center.dx, -center.dy);
      }
      paintImage(
        canvas: canvas,
        rect: imageRect,
        image: image!,
        fit: BoxFit.fill,
        filterQuality: FilterQuality.medium,
      );
      if (hasLiveRot) {
        canvas.restore();
      }
    } else {
      canvas.drawRect(imageRect, Paint()..color = const Color(0xFF332F2C));
    }

    if (!showCropGuides) return;

    final cropPx = Rect.fromLTWH(
      imageRect.left + cropRect.x * imageRect.width,
      imageRect.top + cropRect.y * imageRect.height,
      cropRect.width * imageRect.width,
      cropRect.height * imageRect.height,
    );

    final dimPaint = Paint()..color = Colors.black.withValues(alpha: 0.45);
    final outer = Path()..addRect(Offset.zero & size);
    final inner = Path()..addRect(cropPx);
    canvas.drawPath(
      Path.combine(PathOperation.difference, outer, inner),
      dimPaint,
    );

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

    final handleLen = math.min(
      18.0,
      math.min(cropPx.width, cropPx.height) * 0.25,
    );
    final cornerPaint = Paint()
      ..color = Colors.white
      ..style = PaintingStyle.stroke
      ..strokeWidth = 3.0
      ..strokeCap = StrokeCap.square;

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
      oldDelegate.showCropGuides != showCropGuides ||
      (oldDelegate.pendingRotationDeltaDeg - pendingRotationDeltaDeg).abs() >
          0.05;
}
