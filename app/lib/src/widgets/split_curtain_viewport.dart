// ignore_for_file: deprecated_member_use
import 'dart:ui' as ui;

import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';
import 'dither_loupe_controller.dart';

/// Interactive synchronized viewport hosting the Source and Dithered layers
/// under one shared [TransformationController] and a draggable split curtain.
class SplitCurtainViewport extends StatefulWidget {
  const SplitCurtainViewport({
    super.key,
    required this.controller,
    required this.viewportSize,
  });

  final DitherLoupeController controller;
  final Size viewportSize;

  @override
  State<SplitCurtainViewport> createState() => _SplitCurtainViewportState();
}

class _SplitCurtainViewportState extends State<SplitCurtainViewport> {
  Matrix4 _gestureStartMatrix = Matrix4.identity();
  Offset _gestureStartFocal = Offset.zero;

  void _onScaleStart(ScaleStartDetails details) {
    _gestureStartMatrix = Matrix4.copy(
      widget.controller.viewportTransform.value,
    );
    _gestureStartFocal = details.localFocalPoint;
  }

  void _onScaleUpdate(ScaleUpdateDetails details) {
    widget.controller.applyScalePan(
      startMatrix: _gestureStartMatrix,
      scaleFactor: details.scale,
      startFocalPoint: _gestureStartFocal,
      currentFocalPoint: details.localFocalPoint,
      viewportSize: widget.viewportSize,
    );
  }

  void _onDoubleTap() {
    if (widget.controller.isFitZoom) {
      widget.controller.setZoomPreset(2.0, viewportSize: widget.viewportSize);
    } else {
      widget.controller.resetZoom();
    }
  }

  void _onCurtainDragUpdate(DragUpdateDetails details) {
    if (widget.viewportSize.width <= 0) return;
    final next =
        widget.controller.curtainPosition +
        details.delta.dx / widget.viewportSize.width;
    widget.controller.setCurtainPosition(next);
  }

  @override
  Widget build(BuildContext context) {
    final ctrl = widget.controller;
    final sourceImg = ctrl.sourceImage;
    final ditheredImg = ctrl.ditheredImage;

    return Container(
      key: const ValueKey('split_curtain_viewport'),
      decoration: BoxDecoration(
        color: StudioColors.epaperSubstrate,
        borderRadius: BorderRadius.circular(4),
        border: Border.all(color: const Color(0xFFCFC8B9), width: 1.2),
      ),
      clipBehavior: Clip.antiAlias,
      child: (ditheredImg == null && sourceImg == null)
          ? _EmptyViewportPlaceholder(
              error: ctrl.previewError,
              busy: ctrl.previewBusy,
            )
          : Stack(
              fit: StackFit.expand,
              children: [
                GestureDetector(
                  key: const ValueKey('loupe_pan_zoom_surface'),
                  behavior: HitTestBehavior.opaque,
                  onScaleStart: _onScaleStart,
                  onScaleUpdate: _onScaleUpdate,
                  onDoubleTap: _onDoubleTap,
                  child: ValueListenableBuilder<Matrix4>(
                    valueListenable: ctrl.viewportTransform,
                    builder: (context, matrix, _) => _SyncedImageLayers(
                      matrix: matrix,
                      sourceImg: sourceImg,
                      ditheredImg: ditheredImg,
                      splitEnabled: ctrl.splitComparisonEnabled,
                      curtainPosition: ctrl.curtainPosition,
                      zoomScale: ctrl.zoomScale,
                    ),
                  ),
                ),
                if (ctrl.splitComparisonEnabled && sourceImg != null)
                  _CurtainOverlay(
                    curtainPosition: ctrl.curtainPosition,
                    viewportWidth: widget.viewportSize.width,
                    onHorizontalDragUpdate: _onCurtainDragUpdate,
                  ),
              ],
            ),
    );
  }
}

class _EmptyViewportPlaceholder extends StatelessWidget {
  const _EmptyViewportPlaceholder({required this.error, required this.busy});

  final String? error;
  final bool busy;

  @override
  Widget build(BuildContext context) {
    return Center(
      child: Padding(
        padding: const EdgeInsets.all(12),
        child: Text(
          error ??
              (busy
                  ? 'Rendering e-paper preview…'
                  : 'Select a photo to inspect'),
          textAlign: TextAlign.center,
          style: TextStyle(
            fontSize: 13,
            color: error != null
                ? StudioColors.crimsonAccent
                : StudioColors.mutedInk,
          ),
        ),
      ),
    );
  }
}

class _SyncedImageLayers extends StatelessWidget {
  const _SyncedImageLayers({
    required this.matrix,
    required this.sourceImg,
    required this.ditheredImg,
    required this.splitEnabled,
    required this.curtainPosition,
    required this.zoomScale,
  });

  final Matrix4 matrix;
  final ui.Image? sourceImg;
  final ui.Image? ditheredImg;
  final bool splitEnabled;
  final double curtainPosition;
  final double zoomScale;

  @override
  Widget build(BuildContext context) {
    return Stack(
      fit: StackFit.expand,
      children: [
        // Right / full layer: Dithered e-paper surface.
        RepaintBoundary(
          child: Transform(
            key: const ValueKey('loupe_dithered_transform'),
            transform: matrix,
            child: _EpaperLayer(image: ditheredImg ?? sourceImg!),
          ),
        ),
        // Left clipped layer: Original source frame.
        if (splitEnabled && sourceImg != null)
          ClipRect(
            key: const ValueKey('loupe_source_clip'),
            clipper: _HorizontalSplitClipper(curtainPosition),
            child: RepaintBoundary(
              child: Transform(
                key: const ValueKey('loupe_source_transform'),
                transform: matrix,
                child: RawImage(
                  image: sourceImg,
                  fit: BoxFit.fill,
                  filterQuality: zoomScale > 1.5
                      ? FilterQuality.none
                      : FilterQuality.medium,
                ),
              ),
            ),
          ),
      ],
    );
  }
}

class _CurtainOverlay extends StatelessWidget {
  const _CurtainOverlay({
    required this.curtainPosition,
    required this.viewportWidth,
    required this.onHorizontalDragUpdate,
  });

  final double curtainPosition;
  final double viewportWidth;
  final GestureDragUpdateCallback onHorizontalDragUpdate;

  @override
  Widget build(BuildContext context) {
    final dividerX = (curtainPosition * viewportWidth).clamp(
      0.0,
      viewportWidth,
    );
    const handleWidth = 44.0;
    final handleLeft = (dividerX - handleWidth / 2.0).clamp(
      -handleWidth / 2.0,
      viewportWidth - handleWidth / 2.0,
    );

    return Stack(
      fit: StackFit.expand,
      children: [
        if (dividerX > 56)
          const Positioned(
            left: 8,
            top: 8,
            child: IgnorePointer(child: _ViewportBadge(label: 'Source')),
          ),
        if (viewportWidth - dividerX > 64)
          const Positioned(
            right: 8,
            top: 8,
            child: IgnorePointer(child: _ViewportBadge(label: 'E-Paper')),
          ),
        Positioned(
          left: (dividerX - 1.0).clamp(
            0.0,
            (viewportWidth - 2.0).clamp(0.0, double.infinity),
          ),
          top: 0,
          bottom: 0,
          width: 2,
          child: const IgnorePointer(child: ColoredBox(color: Colors.white)),
        ),
        Positioned(
          left: handleLeft,
          top: 0,
          bottom: 0,
          width: handleWidth,
          child: MouseRegion(
            cursor: SystemMouseCursors.resizeLeftRight,
            child: GestureDetector(
              key: const ValueKey('split_curtain_handle'),
              behavior: HitTestBehavior.translucent,
              onHorizontalDragUpdate: onHorizontalDragUpdate,
              child: Center(
                child: Container(
                  width: 34,
                  height: 34,
                  decoration: BoxDecoration(
                    color: StudioColors.surfaceCard,
                    shape: BoxShape.circle,
                    border: Border.all(
                      color: StudioColors.terracotta,
                      width: 2,
                    ),
                    boxShadow: [
                      BoxShadow(
                        color: StudioColors.charcoal.withValues(alpha: 0.28),
                        blurRadius: 8,
                        offset: const Offset(0, 2),
                      ),
                    ],
                  ),
                  child: const Icon(
                    Icons.compare_arrows_rounded,
                    size: 18,
                    color: StudioColors.terracotta,
                  ),
                ),
              ),
            ),
          ),
        ),
      ],
    );
  }
}

class _EpaperLayer extends StatelessWidget {
  const _EpaperLayer({required this.image});

  final ui.Image image;

  @override
  Widget build(BuildContext context) {
    return ColorFiltered(
      colorFilter: const ColorFilter.mode(
        StudioColors.epaperSubstrate,
        BlendMode.multiply,
      ),
      child: RawImage(
        image: image,
        fit: BoxFit.fill,
        filterQuality: FilterQuality.none,
      ),
    );
  }
}

class _ViewportBadge extends StatelessWidget {
  const _ViewportBadge({required this.label});

  final String label;

  @override
  Widget build(BuildContext context) {
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 3),
      decoration: BoxDecoration(
        color: StudioColors.charcoal.withValues(alpha: 0.72),
        borderRadius: BorderRadius.circular(StudioRadii.pill),
      ),
      child: Text(
        label,
        style: const TextStyle(
          fontSize: 10.5,
          fontWeight: FontWeight.w600,
          color: Colors.white,
        ),
      ),
    );
  }
}

class _HorizontalSplitClipper extends CustomClipper<Rect> {
  const _HorizontalSplitClipper(this.fraction);

  final double fraction;

  @override
  Rect getClip(Size size) {
    final w = (size.width * fraction.clamp(0.0, 1.0)).clamp(0.0, size.width);
    return Rect.fromLTWH(0, 0, w, size.height);
  }

  @override
  bool shouldReclip(covariant _HorizontalSplitClipper oldClipper) =>
      oldClipper.fraction != fraction;
}
