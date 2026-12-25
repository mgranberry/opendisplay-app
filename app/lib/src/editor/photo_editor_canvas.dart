// ignore_for_file: deprecated_member_use
import 'dart:math' as math;
import 'dart:ui' as ui;

import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';
import 'photo_editor_controller.dart';

/// Pinned live e-paper canvas for the unified Photo Editor:
/// - Raw Rust RGBA8888 output
/// - Tap to toggle 1:1 native pixel zoom & pan
/// - Drag split curtain (Original vs. E-Paper)
/// - Compact `ms` + measured palette status pill
class PhotoEditorCanvas extends StatelessWidget {
  const PhotoEditorCanvas({
    super.key,
    required this.controller,
    required this.onPickPhoto,
    this.maxHeight = 250,
  });

  final PhotoEditorController controller;
  final VoidCallback onPickPhoto;
  final double maxHeight;

  @override
  Widget build(BuildContext context) {
    final panel = controller.selectedPanel;
    final aspect = (panel.width / math.max(1, panel.height)).clamp(0.45, 2.6);

    return Container(
      key: const ValueKey('photo_editor_canvas'),
      color: const Color(0xFF1F1D1A),
      padding: const EdgeInsets.fromLTRB(12, 10, 12, 10),
      child: Column(
        mainAxisSize: MainAxisSize.min,
        children: [
          SizedBox(
            height: maxHeight,
            child: Center(
              child: AspectRatio(
                aspectRatio: aspect,
                child: _buildViewport(context, panel),
              ),
            ),
          ),
          const SizedBox(height: 8),
          Row(
            children: [
              Flexible(child: _MetricsPill(controller: controller)),
              const SizedBox(width: 8),
              if (controller.hasPhoto) ...[
                _CanvasModeChip(
                  key: const ValueKey('editor_split_toggle'),
                  icon: Icons.compare_rounded,
                  label: controller.splitEnabled ? 'Split On' : 'Split',
                  active: controller.splitEnabled,
                  onTap: () =>
                      controller.setSplitEnabled(!controller.splitEnabled),
                ),
                const SizedBox(width: 6),
                _CanvasModeChip(
                  key: const ValueKey('editor_zoom_toggle'),
                  icon: controller.zoom1to1
                      ? Icons.zoom_out_map
                      : Icons.zoom_in_rounded,
                  label: controller.zoom1to1 ? '1:1 Pixel' : 'Fit',
                  active: controller.zoom1to1,
                  onTap: controller.toggleZoom1to1,
                ),
              ],
            ],
          ),
        ],
      ),
    );
  }

  Widget _buildViewport(BuildContext context, EditorPanelTarget panel) {
    if (!controller.hasPhoto) {
      return InkWell(
        key: const ValueKey('editor_empty_pick_area'),
        onTap: onPickPhoto,
        borderRadius: BorderRadius.circular(10),
        child: Container(
          decoration: BoxDecoration(
            color: StudioColors.epaperSubstrate,
            borderRadius: BorderRadius.circular(10),
            border: Border.all(color: const Color(0xFF47433D)),
          ),
          child: const Center(
            child: Column(
              mainAxisSize: MainAxisSize.min,
              children: [
                Icon(
                  Icons.add_photo_alternate_outlined,
                  size: 32,
                  color: StudioColors.terracotta,
                ),
                SizedBox(height: 8),
                Text(
                  'Tap to pick a photo',
                  style: TextStyle(
                    fontSize: 13.5,
                    fontWeight: FontWeight.w600,
                    color: StudioColors.charcoal,
                  ),
                ),
              ],
            ),
          ),
        ),
      );
    }

    final preview = controller.previewImage;
    final textureId = controller.previewTextureId;
    final useTexture = textureId != null && controller.hasTextureFrame;
    final source = controller.sourceImage;

    Widget buildPreviewVisual({required bool pixelExact}) {
      if (useTexture) {
        return Texture(
          textureId: textureId,
          filterQuality: FilterQuality.none,
        );
      }
      return RawImage(
        image: preview,
        fit: pixelExact ? BoxFit.none : BoxFit.contain,
        filterQuality: FilterQuality.none,
      );
    }

    Widget buildSplitLayer({required bool pixelExact}) {
      return LayoutBuilder(
        builder: (context, constraints) {
          final w = constraints.maxWidth;
          final splitX = (w * controller.curtainPosition).clamp(0.0, w);
          return GestureDetector(
            key: const ValueKey('editor_split_gesture'),
            behavior: HitTestBehavior.opaque,
            onTap: controller.toggleZoom1to1,
            onHorizontalDragUpdate: (details) {
              if (w <= 0) return;
              controller.setCurtainPosition(details.localPosition.dx / w);
            },
            child: Stack(
              fit: StackFit.expand,
              children: [
                buildPreviewVisual(pixelExact: pixelExact),
                ClipRect(
                  clipper: _LeftSplitClipper(controller.curtainPosition),
                  child: RawImage(
                    image: source,
                    fit: pixelExact ? BoxFit.none : BoxFit.contain,
                    filterQuality: pixelExact
                        ? FilterQuality.none
                        : FilterQuality.low,
                  ),
                ),
                Positioned(
                  left: splitX - 1,
                  top: 0,
                  bottom: 0,
                  child: Container(
                    width: 2,
                    color: Colors.white.withValues(alpha: 0.9),
                  ),
                ),
                Positioned(
                  left: (splitX - 14).clamp(0.0, math.max(0.0, w - 28)),
                  top: (constraints.maxHeight / 2) - 14,
                  child: Container(
                    width: 28,
                    height: 28,
                    decoration: BoxDecoration(
                      color: StudioColors.terracotta,
                      shape: BoxShape.circle,
                      border: Border.all(color: Colors.white, width: 1.5),
                    ),
                    child: const Icon(
                      Icons.compare_arrows_rounded,
                      size: 16,
                      color: Colors.white,
                    ),
                  ),
                ),
                const Positioned(
                  left: 6,
                  top: 6,
                  child: _MiniOverlayTag('Original'),
                ),
                const Positioned(
                  right: 6,
                  top: 6,
                  child: _MiniOverlayTag('E-Paper'),
                ),
              ],
            ),
          );
        },
      );
    }

    Widget content;
    if (!controller.hasPreviewOutput) {
      content = Container(
        color: StudioColors.epaperSubstrate,
        child: Center(
          child: controller.renderError != null
              ? Padding(
                  padding: const EdgeInsets.all(12),
                  child: Text(
                    controller.renderError!,
                    textAlign: TextAlign.center,
                    style: const TextStyle(
                      fontSize: 12,
                      color: StudioColors.crimsonAccent,
                    ),
                  ),
                )
              : const CircularProgressIndicator(
                  strokeWidth: 2.2,
                  color: StudioColors.terracotta,
                ),
        ),
      );
    } else if (controller.zoom1to1) {
      final exactW = (useTexture
              ? controller.previewTextureWidth
              : preview!.width)
          .toDouble();
      final exactH = (useTexture
              ? controller.previewTextureHeight
              : preview!.height)
          .toDouble();
      content = GestureDetector(
        onTap: controller.toggleZoom1to1,
        child: InteractiveViewer(
          key: const ValueKey('editor_zoom_viewer'),
          minScale: 1.0,
          maxScale: 4.0,
          constrained: false,
          child: SizedBox(
            width: exactW,
            height: exactH,
            child: (controller.splitEnabled && source != null)
                ? buildSplitLayer(pixelExact: true)
                : buildPreviewVisual(pixelExact: true),
          ),
        ),
      );
    } else if (controller.splitEnabled && source != null) {
      content = buildSplitLayer(pixelExact: false);
    } else {
      content = GestureDetector(
        onTap: controller.toggleZoom1to1,
        child: buildPreviewVisual(pixelExact: false),
      );
    }

    return Container(
      decoration: BoxDecoration(
        color: StudioColors.epaperSubstrate,
        borderRadius: BorderRadius.circular(8),
        border: Border.all(color: const Color(0xFF47433D), width: 1.5),
      ),
      clipBehavior: Clip.antiAlias,
      child: content,
    );
  }
}

class _MetricsPill extends StatelessWidget {
  const _MetricsPill({required this.controller});

  final PhotoEditorController controller;

  @override
  Widget build(BuildContext context) {
    final panel = controller.selectedPanel;
    final ms = controller.elapsedMs;
    final palette = controller.paletteId ?? panel.schemeLabel;
    final measured = controller.paletteMeasured ? ' · measured' : '';
    final label = ms != null
        ? '${ms}ms · $palette$measured'
        : '${panel.width}×${panel.height} · ${panel.schemeLabel}';

    return Container(
      key: const ValueKey('editor_metrics_pill'),
      padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 4),
      decoration: BoxDecoration(
        color: Colors.white.withValues(alpha: 0.12),
        borderRadius: BorderRadius.circular(999),
      ),
      child: Text(
        label,
        maxLines: 1,
        overflow: TextOverflow.ellipsis,
        style: const TextStyle(
          fontSize: 11,
          fontWeight: FontWeight.w600,
          color: Color(0xFFF3EFE6),
          fontFeatures: [ui.FontFeature.tabularFigures()],
        ),
      ),
    );
  }
}

class _CanvasModeChip extends StatelessWidget {
  const _CanvasModeChip({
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
      borderRadius: BorderRadius.circular(999),
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 9, vertical: 4),
        decoration: BoxDecoration(
          color: active
              ? StudioColors.terracotta
              : Colors.white.withValues(alpha: 0.14),
          borderRadius: BorderRadius.circular(999),
        ),
        child: Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            Icon(icon, size: 13, color: Colors.white),
            const SizedBox(width: 4),
            Text(
              label,
              style: const TextStyle(
                fontSize: 11,
                fontWeight: FontWeight.w600,
                color: Colors.white,
              ),
            ),
          ],
        ),
      ),
    );
  }
}

class _MiniOverlayTag extends StatelessWidget {
  const _MiniOverlayTag(this.label);

  final String label;

  @override
  Widget build(BuildContext context) {
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 2),
      decoration: BoxDecoration(
        color: Colors.black.withValues(alpha: 0.55),
        borderRadius: BorderRadius.circular(4),
      ),
      child: Text(
        label,
        style: const TextStyle(
          fontSize: 10,
          fontWeight: FontWeight.w600,
          color: Colors.white,
        ),
      ),
    );
  }
}

class _LeftSplitClipper extends CustomClipper<Rect> {
  const _LeftSplitClipper(this.fraction);

  final double fraction;

  @override
  Rect getClip(Size size) =>
      Rect.fromLTWH(0, 0, size.width * fraction.clamp(0.0, 1.0), size.height);

  @override
  bool shouldReclip(covariant _LeftSplitClipper oldClipper) =>
      oldClipper.fraction != fraction;
}
