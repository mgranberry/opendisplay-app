// ignore_for_file: deprecated_member_use
import 'dart:ui' as ui;

import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';
import 'dither_lab_controller.dart';

/// Pixel-accurate (`FilterQuality.none`) preview card with an interactive
/// Source vs. Dithered split curtain and compact timing/palette metadata.
class DitherLabPreviewCard extends StatelessWidget {
  const DitherLabPreviewCard({super.key, required this.controller});

  final DitherLabController controller;

  @override
  Widget build(BuildContext context) {
    final panel = controller.selectedPanel;
    final aspect = panel.width > 0 && panel.height > 0
        ? panel.width / panel.height
        : 800 / 480;

    return Card(
      child: Padding(
        padding: const EdgeInsets.all(14),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            Row(
              children: [
                const Expanded(
                  child: Text(
                    'Pixel-Accurate Preview',
                    style: TextStyle(
                      fontSize: 14.5,
                      fontWeight: FontWeight.w600,
                      color: StudioColors.charcoal,
                    ),
                  ),
                ),
                const Text(
                  'Split',
                  style: TextStyle(fontSize: 12, color: StudioColors.mutedInk),
                ),
                const SizedBox(width: 4),
                SizedBox(
                  height: 28,
                  child: Switch(
                    key: const ValueKey('dither_lab_split_toggle'),
                    value: controller.splitEnabled,
                    activeColor: StudioColors.terracotta,
                    onChanged: controller.setSplitEnabled,
                  ),
                ),
              ],
            ),
            const SizedBox(height: 10),
            Center(
              child: ConstrainedBox(
                constraints: const BoxConstraints(maxHeight: 340),
                child: AspectRatio(
                  aspectRatio: aspect,
                  child: _buildCanvasBox(controller),
                ),
              ),
            ),
            if (controller.splitEnabled && controller.sourceImage != null) ...[
              const SizedBox(height: 8),
              Row(
                children: [
                  const Text(
                    'Source',
                    style: TextStyle(fontSize: 11, color: StudioColors.mutedInk),
                  ),
                  Expanded(
                    child: Slider(
                      key: const ValueKey('dither_lab_curtain_slider'),
                      value: controller.curtainPosition,
                      activeColor: StudioColors.terracotta,
                      onChanged: controller.setCurtainPosition,
                    ),
                  ),
                  const Text(
                    'Dithered',
                    style: TextStyle(fontSize: 11, color: StudioColors.mutedInk),
                  ),
                ],
              ),
            ],
            const SizedBox(height: 8),
            _buildMetadataBar(controller),
          ],
        ),
      ),
    );
  }

  Widget _buildCanvasBox(DitherLabController ctrl) {
    final preview = ctrl.previewImage;
    final source = ctrl.sourceImage;

    return Container(
      key: const ValueKey('dither_lab_preview_canvas'),
      decoration: BoxDecoration(
        color: StudioColors.epaperSubstrate,
        borderRadius: BorderRadius.circular(6),
        border: Border.all(color: StudioColors.hairline, width: 1.2),
      ),
      clipBehavior: Clip.antiAlias,
      child: (preview == null && source == null)
          ? Center(
              child: Text(
                ctrl.isRendering
                    ? 'Rendering…'
                    : 'Pick a photo to A/B test halftoning methods',
                textAlign: TextAlign.center,
                style: const TextStyle(
                  fontSize: 13,
                  color: StudioColors.mutedInk,
                ),
              ),
            )
          : LayoutBuilder(
              builder: (context, constraints) {
                return GestureDetector(
                  behavior: HitTestBehavior.opaque,
                  onHorizontalDragUpdate: ctrl.splitEnabled
                      ? (details) {
                          if (constraints.maxWidth <= 0) return;
                          ctrl.setCurtainPosition(
                            ctrl.curtainPosition +
                                details.delta.dx / constraints.maxWidth,
                          );
                        }
                      : null,
                  child: CustomPaint(
                    painter: _DitherLabSplitPainter(
                      dithered: preview ?? source!,
                      source: source,
                      splitEnabled: ctrl.splitEnabled,
                      curtainFraction: ctrl.curtainPosition,
                    ),
                    size: constraints.biggest,
                  ),
                );
              },
            ),
    );
  }

  Widget _buildMetadataBar(DitherLabController ctrl) {
    return Wrap(
      spacing: 8,
      runSpacing: 6,
      crossAxisAlignment: WrapCrossAlignment.center,
      children: [
        if (ctrl.isRendering)
          const Row(
            mainAxisSize: MainAxisSize.min,
            children: [
              SizedBox(
                width: 12,
                height: 12,
                child: CircularProgressIndicator(
                  strokeWidth: 1.8,
                  color: StudioColors.terracotta,
                ),
              ),
              SizedBox(width: 6),
              Text(
                'Rendering…',
                style: TextStyle(fontSize: 11.5, color: StudioColors.mutedInk),
              ),
            ],
          ),
        if (ctrl.elapsedMs != null)
          _MetaBadge(
            key: const ValueKey('dither_lab_elapsed_badge'),
            label: '${ctrl.elapsedMs} ms',
          ),
        if (ctrl.paletteId != null && ctrl.paletteId!.isNotEmpty)
          _MetaBadge(
            key: const ValueKey('dither_lab_palette_badge'),
            label: ctrl.paletteId!,
          ),
        if (ctrl.paletteMeasured)
          const _MetaBadge(
            key: ValueKey('dither_lab_measured_badge'),
            label: 'Measured',
            highlighted: true,
          ),
      ],
    );
  }
}

class _DitherLabSplitPainter extends CustomPainter {
  const _DitherLabSplitPainter({
    required this.dithered,
    required this.source,
    required this.splitEnabled,
    required this.curtainFraction,
  });

  final ui.Image dithered;
  final ui.Image? source;
  final bool splitEnabled;
  final double curtainFraction;

  @override
  void paint(Canvas canvas, Size size) {
    final dst = Offset.zero & size;
    final paint = Paint()..filterQuality = FilterQuality.none;
    canvas.drawImageRect(
      dithered,
      Rect.fromLTWH(0, 0, dithered.width.toDouble(), dithered.height.toDouble()),
      dst,
      paint,
    );

    if (splitEnabled && source != null) {
      final splitX = (size.width * curtainFraction.clamp(0.0, 1.0)).clamp(
        0.0,
        size.width,
      );
      canvas.save();
      canvas.clipRect(Rect.fromLTWH(0, 0, splitX, size.height));
      canvas.drawImageRect(
        source!,
        Rect.fromLTWH(0, 0, source!.width.toDouble(), source!.height.toDouble()),
        dst,
        paint,
      );
      canvas.restore();

      canvas.drawLine(
        Offset(splitX, 0),
        Offset(splitX, size.height),
        Paint()
          ..color = Colors.white
          ..strokeWidth = 2.0,
      );
    }
  }

  @override
  bool shouldRepaint(covariant _DitherLabSplitPainter oldDelegate) =>
      oldDelegate.dithered != dithered ||
      oldDelegate.source != source ||
      oldDelegate.splitEnabled != splitEnabled ||
      oldDelegate.curtainFraction != curtainFraction;
}

class _MetaBadge extends StatelessWidget {
  const _MetaBadge({super.key, required this.label, this.highlighted = false});

  final String label;
  final bool highlighted;

  @override
  Widget build(BuildContext context) {
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 3),
      decoration: BoxDecoration(
        color: highlighted ? const Color(0xFFEAF3EC) : StudioColors.pillSurface,
        borderRadius: BorderRadius.circular(StudioRadii.pill),
        border: Border.all(
          color: highlighted
              ? StudioColors.sageSuccess.withValues(alpha: 0.4)
              : StudioColors.hairline,
        ),
      ),
      child: Text(
        label,
        style: TextStyle(
          fontSize: 11,
          fontWeight: FontWeight.w600,
          color: highlighted ? StudioColors.sageSuccess : StudioColors.charcoal,
          fontFeatures: const [ui.FontFeature.tabularFigures()],
        ),
      ),
    );
  }
}
