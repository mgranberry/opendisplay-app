// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';

import '../mock/studio_mocks.dart';
import '../theme/studio_theme.dart';
import '../widgets/dither_loupe_controller.dart';
import '../widgets/physical_epaper_preview.dart';
import '../widgets/split_curtain_dither_loupe.dart';
import '../widgets/studio_primitives.dart';
import 'photo_studio_controller.dart';
import 'radial_rotation_dial.dart';
import 'smart_crop_models.dart';
import 'smart_crop_viewport.dart';

part 'photo_studio_mobile_select.dart';
part 'photo_studio_mobile_filter.dart';
part 'photo_studio_desktop_source.dart';
part 'photo_studio_desktop_preview.dart';
part 'photo_studio_desktop_explorer.dart';

/// Adaptive Photo & E-Paper Studio workbench (`OD-130`).
///
/// - `< 768 px`: Mobile 2-step flow (**1. Select & Rotate** → **2. E-Paper Filter**)
/// - `>= 768 px`: Desktop/Web 3-column workbench (**Source Photo & Adjustments** |
///   **Live E-Paper Simulated Preview** | **Dithering Algorithm & Preset Explorer**)
///
/// Pure presentation layer backed by [PhotoStudioController] — contains no
/// background timers or BLE sessions.
class PhotoStudioWorkbench extends StatelessWidget {
  const PhotoStudioWorkbench({
    super.key,
    required this.controller,
    this.onBack,
    this.preferFallbackPreview = false,
  });

  final PhotoStudioController controller;
  final VoidCallback? onBack;
  final bool preferFallbackPreview;

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: controller,
      builder: (context, _) {
        return LayoutBuilder(
          builder: (context, constraints) {
            final isDesktop =
                constraints.maxWidth >= StudioBreakpoints.desktop;
            if (isDesktop) {
              return _DesktopThreeColumnWorkbench(
                key: const ValueKey('photo_studio_desktop_workbench'),
                controller: controller,
                availableWidth: constraints.maxWidth,
                availableHeight: constraints.maxHeight,
                preferFallbackPreview: preferFallbackPreview,
              );
            }
            return _MobileTwoStepFlow(
              key: const ValueKey('photo_studio_mobile_flow'),
              controller: controller,
              onBack: onBack,
              preferFallbackPreview: preferFallbackPreview,
            );
          },
        );
      },
    );
  }
}

// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Desktop / Web 3-column workbench (>= 768 px)
// ---------------------------------------------------------------------------

class _DesktopThreeColumnWorkbench extends StatelessWidget {
  const _DesktopThreeColumnWorkbench({
    super.key,
    required this.controller,
    required this.availableWidth,
    required this.availableHeight,
    required this.preferFallbackPreview,
  });

  final PhotoStudioController controller;
  final double availableWidth;
  final double availableHeight;
  final bool preferFallbackPreview;

  @override
  Widget build(BuildContext context) {
    final compact = availableWidth < 1100;
    final sideWidth = compact ? (availableWidth * 0.28).clamp(220.0, 290.0) : 304.0;
    final rightWidth = compact ? (availableWidth * 0.29).clamp(228.0, 300.0) : 316.0;

    return ColoredBox(
      color: StudioColors.canvas,
      child: Padding(
        padding: const EdgeInsets.all(14),
        child: Row(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            SizedBox(
              width: sideWidth,
              child: _DesktopLeftSourceColumn(controller: controller),
            ),
            const SizedBox(width: 14),
            Expanded(
              child: _DesktopCenterPreviewColumn(
                controller: controller,
                preferFallbackPreview: preferFallbackPreview,
              ),
            ),
            const SizedBox(width: 14),
            SizedBox(
              width: rightWidth,
              child: _DesktopRightExplorerColumn(controller: controller),
            ),
          ],
        ),
      ),
    );
  }
}

class _ColumnHeading extends StatelessWidget {
  const _ColumnHeading(this.title);

  final String title;

  @override
  Widget build(BuildContext context) {
    return Padding(
      padding: const EdgeInsets.only(bottom: 10),
      child: Text(
        title,
        maxLines: 1,
        overflow: TextOverflow.ellipsis,
        style: const TextStyle(
          fontSize: 15,
          fontWeight: FontWeight.w600,
          color: StudioColors.charcoal,
        ),
      ),
    );
  }
}


class _StatusBanner extends StatelessWidget {
  const _StatusBanner({
    super.key,
    required this.message,
    required this.isError,
  });

  final String message;
  final bool isError;

  @override
  Widget build(BuildContext context) {
    final fg = isError ? StudioColors.crimsonAccent : StudioColors.sageSuccess;
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 8),
      decoration: BoxDecoration(
        color: fg.withValues(alpha: 0.10),
        borderRadius: BorderRadius.circular(8),
        border: Border.all(color: fg.withValues(alpha: 0.35)),
      ),
      child: Text(
        message,
        style: TextStyle(
          fontSize: 12,
          fontWeight: FontWeight.w500,
          color: fg,
        ),
      ),
    );
  }
}
