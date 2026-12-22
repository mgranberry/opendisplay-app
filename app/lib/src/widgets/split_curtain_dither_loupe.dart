// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';
import 'dither_loupe_controller.dart';
import 'studio_primitives.dart';

/// Split-curtain pinch-to-zoom dither loupe matching OpenDisplay Studio's
/// warm-paper design system (`OD-48`).
///
/// Features:
/// - `E-Paper Render Preview` toolbar with `100% (Fit)` zoom dropdown and
///   `Split Comparison View` toggle switch.
/// - Synchronized source vs. dithered viewports driven by one shared `Matrix4`
///   transform (`DitherLoupeController.viewportTransform`) with pinch-to-zoom
///   (`100%`–`800%`), pan, and double-tap zoom reset.
/// - Draggable vertical split curtain (`0%`–`100%`) with tactile circular grab
///   handle that stays anchored in viewport space while both images pan/zoom
///   in lockstep underneath.
/// - Numeric-readout sliders for Exposure, Contrast, Saturation, and Tone-Map
///   Knee plus a Dither Algorithm explorer bound to Rust.
class SplitCurtainDitherLoupe extends StatelessWidget {
  const SplitCurtainDitherLoupe({
    super.key,
    required this.controller,
    this.showControls = true,
    this.viewportMaxHeight = 360,
    this.footerAction,
  });

  final DitherLoupeController controller;
  final bool showControls;
  final double viewportMaxHeight;
  final Widget? footerAction;

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: controller,
      builder: (context, _) {
        return LayoutBuilder(
          builder: (context, constraints) {
            final isThreeColumn =
                constraints.maxWidth >= 1040 && showControls;
            if (isThreeColumn) {
              return Row(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  SizedBox(
                    width: 268,
                    child: _ToneSlidersCard(controller: controller),
                  ),
                  const SizedBox(width: 14),
                  Expanded(
                    child: _PreviewCard(
                      controller: controller,
                      viewportMaxHeight: viewportMaxHeight,
                    ),
                  ),
                  const SizedBox(width: 14),
                  SizedBox(
                    width: 268,
                    child: Column(
                      crossAxisAlignment: CrossAxisAlignment.stretch,
                      children: [
                        _AlgorithmExplorerCard(controller: controller),
                        if (footerAction != null) ...[
                          const SizedBox(height: 12),
                          footerAction!,
                        ],
                      ],
                    ),
                  ),
                ],
              );
            }

            final isTwoColumnControls =
                constraints.maxWidth >= StudioBreakpoints.desktop &&
                showControls;

            return Column(
              mainAxisSize: MainAxisSize.min,
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                _PreviewCard(
                  controller: controller,
                  viewportMaxHeight: viewportMaxHeight,
                ),
                if (isTwoColumnControls) ...[
                  const SizedBox(height: 12),
                  Row(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      Expanded(child: _ToneSlidersCard(controller: controller)),
                      const SizedBox(width: 12),
                      Expanded(
                        child: _AlgorithmExplorerCard(
                          controller: controller,
                          compact: true,
                        ),
                      ),
                    ],
                  ),
                ] else if (showControls) ...[
                  const SizedBox(height: 12),
                  _ToneSlidersCard(controller: controller),
                  const SizedBox(height: 12),
                  _AlgorithmExplorerCard(
                    controller: controller,
                    compact: true,
                  ),
                ],
                if (footerAction != null) ...[
                  const SizedBox(height: 12),
                  footerAction!,
                ],
              ],
            );
          },
        );
      },
    );
  }
}

class _PreviewCard extends StatefulWidget {
  const _PreviewCard({
    required this.controller,
    required this.viewportMaxHeight,
  });

  final DitherLoupeController controller;
  final double viewportMaxHeight;

  @override
  State<_PreviewCard> createState() => _PreviewCardState();
}

class _PreviewCardState extends State<_PreviewCard> {
  Size _lastViewportSize = Size.zero;

  String _schemeLabel(int wire) {
    return switch (wire) {
      0 => 'Mono',
      1 => 'BWR',
      2 => 'BWY',
      3 => 'BWRY',
      4 => 'Spectra 6',
      5 => 'Gray4',
      6 => 'Gray16',
      7 => '7-Color',
      _ => 'E-Paper',
    };
  }

  String _algorithmShortLabel(String id) {
    for (final opt in kDitherAlgorithmCatalog) {
      if (opt.id == id) {
        final paren = opt.title.indexOf(' (');
        return paren > 0 ? opt.title.substring(0, paren) : opt.title;
      }
    }
    return id;
  }

  bool _isMeasuredPaletteId(String id) =>
      id.startsWith('spectra_') ||
      id == 'carta_4gray' ||
      id.contains('measured') ||
      id.contains('calibration');

  @override
  Widget build(BuildContext context) {
    final ctrl = widget.controller;
    final panelW = ctrl.panelWidth > 0 ? ctrl.panelWidth : 800;
    final panelH = ctrl.panelHeight > 0 ? ctrl.panelHeight : 480;
    final paletteId = ctrl.activePaletteId;

    return Card(
      child: Padding(
        padding: const EdgeInsets.all(14),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          mainAxisSize: MainAxisSize.min,
          children: [
            _buildToolbar(context, ctrl),
            const SizedBox(height: 12),
            Center(
              child: Container(
                padding: const EdgeInsets.all(10),
                decoration: BoxDecoration(
                  color: const Color(0xFFF4F1EA),
                  borderRadius: BorderRadius.circular(14),
                  border: Border.all(color: const Color(0xFFDDD6C9)),
                  boxShadow: [
                    BoxShadow(
                      color: StudioColors.charcoal.withValues(alpha: 0.14),
                      blurRadius: 18,
                      offset: const Offset(0, 8),
                    ),
                    BoxShadow(
                      color: StudioColors.charcoal.withValues(alpha: 0.06),
                      blurRadius: 4,
                      offset: const Offset(0, 2),
                    ),
                  ],
                ),
                child: ConstrainedBox(
                  constraints: BoxConstraints(
                    maxHeight: widget.viewportMaxHeight,
                  ),
                  child: AspectRatio(
                    aspectRatio: panelW / panelH,
                    child: LayoutBuilder(
                      builder: (context, constraints) {
                        _lastViewportSize = constraints.biggest;
                        return SplitCurtainViewport(
                          controller: ctrl,
                          viewportSize: constraints.biggest,
                        );
                      },
                    ),
                  ),
                ),
              ),
            ),
            const SizedBox(height: 10),
            Container(
              padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 6),
              decoration: BoxDecoration(
                color: StudioColors.canvas,
                borderRadius: BorderRadius.circular(8),
                border: Border.all(color: StudioColors.hairline),
              ),
              child: Row(
                children: [
                  Expanded(
                    child: Text(
                      'Size: $panelW×$panelH px · '
                      'Dither: ${_algorithmShortLabel(ctrl.params.algorithm)} · '
                      'Panel: ${_schemeLabel(ctrl.colorSchemeWire)} · '
                      'Zoom: ${ctrl.zoomLabel}',
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: const TextStyle(
                        fontSize: 11.5,
                        color: StudioColors.mutedInk,
                        fontFeatures: [ui.FontFeature.tabularFigures()],
                      ),
                    ),
                  ),
                  if (ctrl.isRefining) ...[
                    const SizedBox(width: 8),
                    const SizedBox(
                      width: 11,
                      height: 11,
                      child: CircularProgressIndicator(
                        strokeWidth: 1.6,
                        color: StudioColors.terracotta,
                      ),
                    ),
                    const SizedBox(width: 5),
                    const Text(
                      'Refining…',
                      key: ValueKey('loupe_refining_indicator'),
                      style: TextStyle(
                        fontSize: 11,
                        fontWeight: FontWeight.w600,
                        color: StudioColors.terracotta,
                      ),
                    ),
                  ] else if (ctrl.previewBusy) ...[
                    const SizedBox(width: 8),
                    const SizedBox(
                      width: 12,
                      height: 12,
                      child: CircularProgressIndicator(
                        strokeWidth: 1.8,
                        color: StudioColors.terracotta,
                      ),
                    ),
                  ] else if (paletteId != null && paletteId.isNotEmpty) ...[
                    const SizedBox(width: 8),
                    Text(
                      _isMeasuredPaletteId(paletteId)
                          ? 'Measured: $paletteId'
                          : 'Palette: $paletteId',
                      key: const ValueKey('loupe_palette_indicator'),
                      style: const TextStyle(
                        fontSize: 11,
                        fontWeight: FontWeight.w600,
                        color: StudioColors.mutedInk,
                      ),
                    ),
                  ],
                ],
              ),
            ),
          ],
        ),
      ),
    );
  }

  Widget _buildToolbar(BuildContext context, DitherLoupeController ctrl) {
    return Wrap(
      spacing: 10,
      runSpacing: 8,
      crossAxisAlignment: WrapCrossAlignment.center,
      alignment: WrapAlignment.spaceBetween,
      children: [
        const Text(
          'E-Paper Render Preview',
          style: TextStyle(
            fontSize: 14.5,
            fontWeight: FontWeight.w600,
            color: StudioColors.charcoal,
          ),
        ),
        Wrap(
          spacing: 10,
          runSpacing: 6,
          crossAxisAlignment: WrapCrossAlignment.center,
          children: [
            PopupMenuButton<double>(
              key: const ValueKey('loupe_zoom_menu'),
              tooltip: 'Zoom level',
              onSelected: (preset) {
                ctrl.setZoomPreset(preset, viewportSize: _lastViewportSize);
              },
              itemBuilder: (_) => [
                for (final z in kLoupeZoomPresets)
                  PopupMenuItem<double>(
                    value: z,
                    child: Text(
                      z == 1.0 ? '100% (Fit)' : '${(z * 100).round()}%',
                    ),
                  ),
              ],
              child: Container(
                padding: const EdgeInsets.symmetric(
                  horizontal: 10,
                  vertical: 5,
                ),
                decoration: BoxDecoration(
                  color: StudioColors.canvas,
                  borderRadius: BorderRadius.circular(8),
                  border: Border.all(color: StudioColors.hairline),
                ),
                child: Row(
                  mainAxisSize: MainAxisSize.min,
                  children: [
                    Flexible(
                      child: Text(
                        ctrl.zoomLabel,
                        key: const ValueKey('loupe_zoom_readout'),
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: const TextStyle(
                          fontSize: 12,
                          fontWeight: FontWeight.w600,
                          color: StudioColors.charcoal,
                          fontFeatures: [ui.FontFeature.tabularFigures()],
                        ),
                      ),
                    ),
                    const SizedBox(width: 4),
                    const Icon(
                      Icons.keyboard_arrow_down_rounded,
                      size: 16,
                      color: StudioColors.mutedInk,
                    ),
                  ],
                ),
              ),
            ),
            Row(
              mainAxisSize: MainAxisSize.min,
              children: [
                SizedBox(
                  height: 28,
                  child: Switch(
                    key: const ValueKey('split_comparison_toggle'),
                    value: ctrl.splitComparisonEnabled,
                    activeColor: StudioColors.terracotta,
                    onChanged: ctrl.setSplitComparisonEnabled,
                  ),
                ),
                const SizedBox(width: 4),
                const Flexible(
                  child: Text(
                    'Split Comparison View',
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis,
                    style: TextStyle(
                      fontSize: 12.5,
                      fontWeight: FontWeight.w500,
                      color: StudioColors.charcoal,
                    ),
                  ),
                ),
              ],
            ),
          ],
        ),
      ],
    );
  }
}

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
          ? Center(
              child: Padding(
                padding: const EdgeInsets.all(12),
                child: Text(
                  ctrl.previewError ??
                      (ctrl.previewBusy
                          ? 'Rendering e-paper preview…'
                          : 'Select a photo to inspect'),
                  textAlign: TextAlign.center,
                  style: TextStyle(
                    fontSize: 13,
                    color: ctrl.previewError != null
                        ? StudioColors.crimsonAccent
                        : StudioColors.mutedInk,
                  ),
                ),
              ),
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
                    builder: (context, matrix, _) {
                      return Stack(
                        fit: StackFit.expand,
                        children: [
                          // Right / full layer: Dithered e-paper surface.
                          RepaintBoundary(
                            child: Transform(
                              key: const ValueKey('loupe_dithered_transform'),
                              transform: matrix,
                              child: _EpaperLayer(
                                image: ditheredImg ?? sourceImg!,
                              ),
                            ),
                          ),
                          // Left clipped layer: Original source frame.
                          if (ctrl.splitComparisonEnabled && sourceImg != null)
                            ClipRect(
                              key: const ValueKey('loupe_source_clip'),
                              clipper: _HorizontalSplitClipper(
                                ctrl.curtainPosition,
                              ),
                              child: RepaintBoundary(
                                child: Transform(
                                  key: const ValueKey('loupe_source_transform'),
                                  transform: matrix,
                                  child: RawImage(
                                    image: sourceImg,
                                    fit: BoxFit.fill,
                                    filterQuality: ctrl.zoomScale > 1.5
                                        ? FilterQuality.none
                                        : FilterQuality.medium,
                                  ),
                                ),
                              ),
                            ),
                        ],
                      );
                    },
                  ),
                ),
                if (ctrl.splitComparisonEnabled && sourceImg != null)
                  _buildCurtainOverlay(ctrl),
              ],
            ),
    );
  }

  Widget _buildCurtainOverlay(DitherLoupeController ctrl) {
    final width = widget.viewportSize.width;
    final dividerX = (ctrl.curtainPosition * width).clamp(0.0, width);
    const handleWidth = 44.0;
    final handleLeft = (dividerX - handleWidth / 2.0).clamp(
      -handleWidth / 2.0,
      width - handleWidth / 2.0,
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
        if (width - dividerX > 64)
          const Positioned(
            right: 8,
            top: 8,
            child: IgnorePointer(child: _ViewportBadge(label: 'E-Paper')),
          ),
        Positioned(
          left: (dividerX - 1.0).clamp(0.0, width - 2.0),
          top: 0,
          bottom: 0,
          width: 2,
          child: const IgnorePointer(
            child: ColoredBox(color: Colors.white),
          ),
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
              onHorizontalDragUpdate: _onCurtainDragUpdate,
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

class _ToneSlidersCard extends StatelessWidget {
  const _ToneSlidersCard({required this.controller});

  final DitherLoupeController controller;

  @override
  Widget build(BuildContext context) {
    final p = controller.params;
    return StudioCardSection(
      title: 'Tone & Color Adjustments',
      trailing: TextButton(
        key: const ValueKey('loupe_reset_tone_button'),
        onPressed: p.isNeutralTone
            ? null
            : () => unawaited(controller.resetToneAdjustments()),
        style: TextButton.styleFrom(
          visualDensity: VisualDensity.compact,
          foregroundColor: StudioColors.terracotta,
        ),
        child: const Text('Reset'),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Align(
            alignment: Alignment.centerLeft,
            child: FilterChip(
              key: const ValueKey('loupe_auto_contrast_toggle'),
              avatar: Icon(
                Icons.auto_fix_high_rounded,
                size: 16,
                color: p.autoContrast
                    ? StudioColors.terracotta
                    : StudioColors.mutedInk,
              ),
              label: const Text('Auto Contrast'),
              selected: p.autoContrast,
              selectedColor: StudioColors.terracottaSoft,
              checkmarkColor: StudioColors.terracotta,
              side: BorderSide(
                color: p.autoContrast
                    ? StudioColors.terracotta
                    : StudioColors.hairline,
              ),
              onSelected: (enabled) =>
                  unawaited(controller.setAutoContrast(enabled)),
            ),
          ),
          const SizedBox(height: 8),
          StudioLabeledSlider(
            key: const ValueKey('loupe_slider_exposure'),
            label: 'Exposure',
            valueLabel: p.exposure.toStringAsFixed(2),
            value: p.exposure,
            min: DitherLoupeParams.minExposure,
            max: DitherLoupeParams.maxExposure,
            divisions: 100,
            onChanged: (v) => unawaited(controller.setExposure(v)),
          ),
          const SizedBox(height: 6),
          StudioLabeledSlider(
            key: const ValueKey('loupe_slider_contrast'),
            label: 'Contrast',
            valueLabel: '${(p.contrast * 100).round()}%',
            value: p.contrast,
            min: DitherLoupeParams.minContrast,
            max: DitherLoupeParams.maxContrast,
            divisions: 150,
            onChanged: (v) => unawaited(controller.setContrast(v)),
          ),
          const SizedBox(height: 6),
          StudioLabeledSlider(
            key: const ValueKey('loupe_slider_saturation'),
            label: 'Saturation',
            valueLabel: '${(p.saturation * 100).round()}%',
            value: p.saturation,
            min: DitherLoupeParams.minSaturation,
            max: DitherLoupeParams.maxSaturation,
            divisions: 200,
            activeTrackColor: StudioColors.crimsonAccent,
            onChanged: (v) => unawaited(controller.setSaturation(v)),
          ),
          const SizedBox(height: 6),
          StudioLabeledSlider(
            key: const ValueKey('loupe_slider_tone_knee'),
            label: 'Tone-Map Knee',
            valueLabel: '${(p.toneMapKnee * 100).round()}%',
            value: p.toneMapKnee,
            min: DitherLoupeParams.minToneMapKnee,
            max: DitherLoupeParams.maxToneMapKnee,
            divisions: 100,
            activeTrackColor: StudioColors.charcoal,
            onChanged: (v) => unawaited(controller.setToneMapKnee(v)),
          ),
        ],
      ),
    );
  }
}

class _AlgorithmExplorerCard extends StatelessWidget {
  const _AlgorithmExplorerCard({
    required this.controller,
    this.compact = false,
  });

  final DitherLoupeController controller;
  final bool compact;

  @override
  Widget build(BuildContext context) {
    final activeId = controller.params.algorithm;
    return StudioCardSection(
      title: 'Dithering Engines & Kernels',
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          for (final opt in kDitherAlgorithmCatalog) ...[
            _AlgorithmOptionTile(
              option: opt,
              selected: opt.id == activeId,
              compact: compact,
              onTap: () => unawaited(controller.setAlgorithm(opt.id)),
            ),
            if (opt != kDitherAlgorithmCatalog.last) const SizedBox(height: 8),
          ],
        ],
      ),
    );
  }
}

class _AlgorithmOptionTile extends StatelessWidget {
  const _AlgorithmOptionTile({
    required this.option,
    required this.selected,
    required this.compact,
    required this.onTap,
  });

  final DitherAlgorithmOption option;
  final bool selected;
  final bool compact;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return Material(
      color: selected ? StudioColors.terracottaSoft : StudioColors.surfaceCard,
      borderRadius: BorderRadius.circular(10),
      child: InkWell(
        key: ValueKey('loupe_algorithm_${option.id}'),
        borderRadius: BorderRadius.circular(10),
        onTap: onTap,
        child: Container(
          padding: EdgeInsets.symmetric(
            horizontal: 12,
            vertical: compact ? 8 : 10,
          ),
          decoration: BoxDecoration(
            borderRadius: BorderRadius.circular(10),
            border: Border.all(
              color: selected ? StudioColors.terracotta : StudioColors.hairline,
              width: selected ? 1.5 : 1.0,
            ),
          ),
          child: Row(
            children: [
              Expanded(
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Text(
                      option.title,
                      style: TextStyle(
                        fontSize: 13,
                        fontWeight: FontWeight.w600,
                        color: selected
                            ? StudioColors.terracotta
                            : StudioColors.charcoal,
                      ),
                    ),
                    const SizedBox(height: 2),
                    Text(
                      option.description,
                      style: const TextStyle(
                        fontSize: 11.5,
                        color: StudioColors.mutedInk,
                      ),
                    ),
                  ],
                ),
              ),
              if (selected) ...[
                const SizedBox(width: 8),
                const Icon(
                  Icons.check_circle_rounded,
                  size: 18,
                  color: StudioColors.terracotta,
                ),
              ],
            ],
          ),
        ),
      ),
    );
  }
}
