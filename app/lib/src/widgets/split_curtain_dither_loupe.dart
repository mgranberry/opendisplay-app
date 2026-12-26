// ignore_for_file: deprecated_member_use
import 'dart:ui' as ui;

import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';
import 'dither_loupe_controller.dart';
import 'dither_loupe_controls.dart';
import 'split_curtain_viewport.dart';
import 'studio_primitives.dart';

export 'split_curtain_viewport.dart';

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
            if (constraints.maxWidth >= 1040 && showControls) {
              return Row(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  SizedBox(
                    width: 268,
                    child: DitherToneSlidersCard(controller: controller),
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
                        DitherAlgorithmExplorerCard(controller: controller),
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
                      Expanded(
                        child: DitherToneSlidersCard(controller: controller),
                      ),
                      const SizedBox(width: 12),
                      Expanded(
                        child: DitherAlgorithmExplorerCard(
                          controller: controller,
                          compact: true,
                        ),
                      ),
                    ],
                  ),
                ] else if (showControls) ...[
                  const SizedBox(height: 12),
                  DitherToneSlidersCard(controller: controller),
                  const SizedBox(height: 12),
                  DitherAlgorithmExplorerCard(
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

  @override
  Widget build(BuildContext context) {
    final ctrl = widget.controller;
    final panelW = ctrl.panelWidth > 0 ? ctrl.panelWidth : 800;
    final panelH = ctrl.panelHeight > 0 ? ctrl.panelHeight : 480;

    return Card(
      child: Padding(
        padding: const EdgeInsets.all(14),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          mainAxisSize: MainAxisSize.min,
          children: [
            _PreviewToolbar(
              controller: ctrl,
              onSelectZoomPreset: (preset) {
                ctrl.setZoomPreset(preset, viewportSize: _lastViewportSize);
              },
            ),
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
            _PreviewStatusBar(
              controller: ctrl,
              panelWidth: panelW,
              panelHeight: panelH,
            ),
          ],
        ),
      ),
    );
  }
}

class _PreviewToolbar extends StatelessWidget {
  const _PreviewToolbar({
    required this.controller,
    required this.onSelectZoomPreset,
  });

  final DitherLoupeController controller;
  final ValueChanged<double> onSelectZoomPreset;

  @override
  Widget build(BuildContext context) {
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
              onSelected: onSelectZoomPreset,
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
                        controller.zoomLabel,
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
                    value: controller.splitComparisonEnabled,
                    activeColor: StudioColors.terracotta,
                    onChanged: controller.setSplitComparisonEnabled,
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

class _PreviewStatusBar extends StatelessWidget {
  const _PreviewStatusBar({
    required this.controller,
    required this.panelWidth,
    required this.panelHeight,
  });

  final DitherLoupeController controller;
  final int panelWidth;
  final int panelHeight;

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
    final paletteId = controller.activePaletteId;
    return Container(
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
              'Size: $panelWidth×$panelHeight px · '
              'Dither: ${_algorithmShortLabel(controller.params.algorithm)} · '
              'Panel: ${colorSchemeLabel(controller.colorSchemeWire)} · '
              'Zoom: ${controller.zoomLabel}',
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
              style: const TextStyle(
                fontSize: 11.5,
                color: StudioColors.mutedInk,
                fontFeatures: [ui.FontFeature.tabularFigures()],
              ),
            ),
          ),
          if (controller.isRefining) ...[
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
          ] else if (controller.previewBusy) ...[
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
    );
  }
}
