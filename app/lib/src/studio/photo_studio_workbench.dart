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
// Mobile 2-step flow (< 768 px)
// ---------------------------------------------------------------------------

class _MobileTwoStepFlow extends StatelessWidget {
  const _MobileTwoStepFlow({
    super.key,
    required this.controller,
    required this.onBack,
    required this.preferFallbackPreview,
  });

  final PhotoStudioController controller;
  final VoidCallback? onBack;
  final bool preferFallbackPreview;

  @override
  Widget build(BuildContext context) {
    return switch (controller.mobileStep) {
      PhotoStudioMobileStep.selectAndRotate => _MobileSelectAndRotateStep(
        key: const ValueKey('photo_studio_mobile_step_select'),
        controller: controller,
        onBack: onBack,
      ),
      PhotoStudioMobileStep.epaperFilter => _MobileEpaperFilterStep(
        key: const ValueKey('photo_studio_mobile_step_filter'),
        controller: controller,
        preferFallbackPreview: preferFallbackPreview,
      ),
    };
  }
}

class _MobileStepHeader extends StatelessWidget {
  const _MobileStepHeader({
    required this.title,
    required this.tagPillLabel,
    required this.connected,
    this.onBack,
    this.backButtonKey,
  });

  final String title;
  final String tagPillLabel;
  final bool connected;
  final VoidCallback? onBack;
  final Key? backButtonKey;

  @override
  Widget build(BuildContext context) {
    return Padding(
      padding: const EdgeInsets.fromLTRB(8, 8, 14, 10),
      child: Row(
        children: [
          IconButton(
            key: backButtonKey,
            onPressed: onBack,
            icon: const Icon(Icons.arrow_back_rounded, size: 22),
            color: StudioColors.charcoal,
            tooltip: 'Back',
          ),
          Expanded(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.center,
              children: [
                Text(
                  title,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: const TextStyle(
                    fontSize: 16,
                    fontWeight: FontWeight.w600,
                    color: StudioColors.charcoal,
                  ),
                ),
                const SizedBox(height: 4),
                ActiveTagContextPill(
                  label: tagPillLabel,
                  connected: connected,
                ),
              ],
            ),
          ),
          const SizedBox(width: 40),
        ],
      ),
    );
  }
}

class _MobileSelectAndRotateStep extends StatelessWidget {
  const _MobileSelectAndRotateStep({
    super.key,
    required this.controller,
    required this.onBack,
  });

  final PhotoStudioController controller;
  final VoidCallback? onBack;

  @override
  Widget build(BuildContext context) {
    final panel = controller.selectedPanel;
    final transform = controller.smartCrop.transform;

    return ColoredBox(
      color: StudioColors.canvas,
      child: Column(
        children: [
          _MobileStepHeader(
            title: 'OpenDisplay Studio',
            tagPillLabel: panel.contextPillLabel,
            connected: panel.connected,
            onBack: onBack,
          ),
          Expanded(
            child: ListView(
              padding: const EdgeInsets.fromLTRB(14, 2, 14, 14),
              children: [
                SmartCropViewport(
                  controller: controller.smartCrop,
                  height: 240,
                ),
                const SizedBox(height: 14),
                // 3-column rotation & framing grid matching Mobile Screen 1.
                Row(
                  crossAxisAlignment: CrossAxisAlignment.center,
                  children: [
                    Expanded(
                      child: Column(
                        children: [
                          _MobileActionTile(
                            key: const ValueKey('mobile_rotate_90_btn'),
                            icon: Icons.rotate_right_rounded,
                            label: 'Rotate 90°',
                            onTap: () => unawaited(
                              controller.rotateBy90(clockwise: true),
                            ),
                          ),
                          const SizedBox(height: 8),
                          _MobileActionTile(
                            key: const ValueKey('mobile_rotate_180_btn'),
                            icon: Icons.sync_rounded,
                            label: 'Rotate 180°',
                            onTap: () => unawaited(controller.rotate180()),
                          ),
                        ],
                      ),
                    ),
                    const SizedBox(width: 10),
                    RadialRotationDial(
                      angleDeg: controller.displayedRotationDeg,
                      onChanged: controller.setRadialRotationDebounced,
                      size: 132,
                    ),
                    const SizedBox(width: 10),
                    Expanded(
                      child: Column(
                        children: [
                          _MobileActionTile(
                            key: const ValueKey('mobile_fit_screen_btn'),
                            icon: Icons.fit_screen_rounded,
                            label: 'Fit to Screen',
                            selected:
                                transform.fitMode == SmartCropFitMode.contain,
                            onTap: () => unawaited(
                              controller.smartCrop.setFitMode(
                                SmartCropFitMode.contain,
                              ),
                            ),
                          ),
                          const SizedBox(height: 8),
                          _MobileActionTile(
                            key: const ValueKey('mobile_crop_4x3_btn'),
                            icon: Icons.crop_rounded,
                            label: 'Crop 4:3',
                            selected:
                                transform.aspectPreset ==
                                    SmartCropAspectPreset.ratio4x3 &&
                                transform.fitMode == SmartCropFitMode.cover,
                            onTap: () => unawaited(
                              controller.smartCrop.setAspectPreset(
                                SmartCropAspectPreset.ratio4x3,
                              ),
                            ),
                          ),
                        ],
                      ),
                    ),
                  ],
                ),
                const SizedBox(height: 16),
                // Horizontal Gallery quick-picker strip.
                Row(
                  children: [
                    const Expanded(
                      child: Text(
                        'Gallery quick-picker',
                        style: TextStyle(
                          fontSize: 13.5,
                          fontWeight: FontWeight.w600,
                          color: StudioColors.charcoal,
                        ),
                      ),
                    ),
                    TextButton(
                      key: const ValueKey('mobile_gallery_show_all_btn'),
                      onPressed: controller.onShowAllGallery ?? () {},
                      style: TextButton.styleFrom(
                        foregroundColor: StudioColors.terracotta,
                        visualDensity: VisualDensity.compact,
                      ),
                      child: const Text(
                        'Show All',
                        style: TextStyle(
                          fontSize: 12.5,
                          fontWeight: FontWeight.w600,
                        ),
                      ),
                    ),
                  ],
                ),
                const SizedBox(height: 6),
                SizedBox(
                  height: 76,
                  child: ListView.separated(
                    key: const ValueKey('mobile_gallery_quick_picker'),
                    scrollDirection: Axis.horizontal,
                    itemCount: controller.sampleAssets.length,
                    separatorBuilder: (_, _) => const SizedBox(width: 10),
                    itemBuilder: (context, index) {
                      final sample = controller.sampleAssets[index];
                      final selected = sample.id == controller.selectedSampleId;
                      return _GalleryQuickPickerTile(
                        key: ValueKey('gallery_sample_${sample.id}'),
                        sample: sample,
                        selected: selected,
                        onTap: () => unawaited(
                          controller.selectSampleAsset(sample.id),
                        ),
                      );
                    },
                  ),
                ),
              ],
            ),
          ),
          // Sticky bottom terracotta CTA.
          SafeArea(
            top: false,
            child: Padding(
              padding: const EdgeInsets.fromLTRB(14, 8, 14, 14),
              child: StudioPrimaryButton(
                key: const ValueKey('mobile_customize_epaper_cta'),
                label: 'Customize E-Paper →',
                icon: Icons.auto_awesome_outlined,
                onPressed: controller.goToEpaperFilterStep,
              ),
            ),
          ),
        ],
      ),
    );
  }
}

class _MobileActionTile extends StatelessWidget {
  const _MobileActionTile({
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
    return Material(
      color: selected ? StudioColors.terracottaSoft : StudioColors.surfaceCard,
      shape: RoundedRectangleBorder(
        borderRadius: BorderRadius.circular(StudioRadii.control),
        side: BorderSide(
          color: selected ? StudioColors.terracotta : StudioColors.hairline,
          width: selected ? 1.4 : 1.0,
        ),
      ),
      child: InkWell(
        borderRadius: BorderRadius.circular(StudioRadii.control),
        onTap: onTap,
        child: Container(
          width: double.infinity,
          padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 11),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              Icon(
                icon,
                size: 19,
                color: selected
                    ? StudioColors.terracotta
                    : StudioColors.charcoal,
              ),
              const SizedBox(height: 5),
              Text(
                label,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                textAlign: TextAlign.center,
                style: TextStyle(
                  fontSize: 11.5,
                  fontWeight: selected ? FontWeight.w600 : FontWeight.w500,
                  color: StudioColors.charcoal,
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }
}

class _GalleryQuickPickerTile extends StatelessWidget {
  const _GalleryQuickPickerTile({
    super.key,
    required this.sample,
    required this.selected,
    required this.onTap,
  });

  final PhotoStudioSampleAsset sample;
  final bool selected;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    final accent = Color(sample.accentColorValue);
    return InkWell(
      borderRadius: BorderRadius.circular(10),
      onTap: onTap,
      child: Container(
        width: 84,
        decoration: BoxDecoration(
          borderRadius: BorderRadius.circular(10),
          border: Border.all(
            color: selected ? StudioColors.terracotta : StudioColors.hairline,
            width: selected ? 2.2 : 1.0,
          ),
          gradient: LinearGradient(
            begin: Alignment.topLeft,
            end: Alignment.bottomRight,
            colors: [
              accent.withValues(alpha: 0.28),
              accent.withValues(alpha: 0.78),
            ],
          ),
        ),
        padding: const EdgeInsets.all(6),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          mainAxisAlignment: MainAxisAlignment.end,
          children: [
            Container(
              padding: const EdgeInsets.symmetric(horizontal: 5, vertical: 2),
              decoration: BoxDecoration(
                color: StudioColors.charcoal.withValues(alpha: 0.72),
                borderRadius: BorderRadius.circular(5),
              ),
              child: Text(
                sample.title,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: const TextStyle(
                  fontSize: 9.5,
                  fontWeight: FontWeight.w600,
                  color: Colors.white,
                ),
              ),
            ),
          ],
        ),
      ),
    );
  }
}

class _MobileEpaperFilterStep extends StatelessWidget {
  const _MobileEpaperFilterStep({
    super.key,
    required this.controller,
    required this.preferFallbackPreview,
  });

  final PhotoStudioController controller;
  final bool preferFallbackPreview;

  @override
  Widget build(BuildContext context) {
    final panel = controller.selectedPanel;
    final adj = controller.adjustments;

    return ColoredBox(
      color: StudioColors.canvas,
      child: Column(
        children: [
          _MobileStepHeader(
            title: 'E-Paper Preview',
            tagPillLabel: panel.contextPillLabel,
            connected: panel.connected,
            backButtonKey: const ValueKey('mobile_filter_back_btn'),
            onBack: controller.goToSelectAndRotateStep,
          ),
          Expanded(
            child: ListView(
              padding: const EdgeInsets.fromLTRB(14, 2, 14, 14),
              children: [
                // Elevated physical e-paper preview card (OD-47).
                PhysicalEpaperPreview(
                  key: const ValueKey('mobile_physical_epaper_preview'),
                  image: controller.loupe.ditheredImage,
                  panelWidth: panel.width,
                  panelHeight: panel.height,
                  colorSchemeWire: controller.palette.colorSchemeWire,
                  algorithmLabel: controller.selectedAlgorithmSpec.shortName,
                  paletteLabel: controller.palette.shortLabel,
                  waveform: EpaperRefreshWaveform.forScheme(
                    controller.palette.colorSchemeWire,
                    'full',
                  ),
                  preferFallback: preferFallbackPreview,
                  maxHeight: 220,
                ),
                const SizedBox(height: 14),
                StudioCardSection(
                  title: 'Display Options',
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      const Text(
                        'Panel Type',
                        style: TextStyle(
                          fontSize: 12.5,
                          fontWeight: FontWeight.w500,
                          color: StudioColors.mutedInk,
                        ),
                      ),
                      const SizedBox(height: 6),
                      DropdownButtonFormField<String>(
                        key: const ValueKey('mobile_panel_type_dropdown'),
                        value: panel.id,
                        isExpanded: true,
                        items: [
                          for (final opt in controller.panels)
                            DropdownMenuItem<String>(
                              value: opt.id,
                              child: Text(
                                opt.dropdownLabel,
                                maxLines: 1,
                                overflow: TextOverflow.ellipsis,
                              ),
                            ),
                        ],
                        onChanged: (id) {
                          if (id != null) {
                            unawaited(controller.selectPanel(id));
                          }
                        },
                      ),
                      const SizedBox(height: 14),
                      const Text(
                        'Color Palette',
                        style: TextStyle(
                          fontSize: 12.5,
                          fontWeight: FontWeight.w500,
                          color: StudioColors.mutedInk,
                        ),
                      ),
                      const SizedBox(height: 6),
                      StudioSegmentedPill<PhotoStudioColorPalette>(
                        key: const ValueKey('mobile_color_palette_selector'),
                        selected: controller.palette,
                        options: const [
                          (
                            value: PhotoStudioColorPalette.redAndBlack,
                            label: 'Red & Black',
                          ),
                          (
                            value: PhotoStudioColorPalette.classicBw,
                            label: 'Classic Black & White',
                          ),
                          (
                            value: PhotoStudioColorPalette.fullColor,
                            label: 'Full Color E-Ink',
                          ),
                        ],
                        onChanged: (p) => unawaited(controller.setPalette(p)),
                      ),
                      const SizedBox(height: 14),
                      StudioLabeledSlider(
                        key: const ValueKey('mobile_contrast_slider'),
                        label: 'Contrast',
                        valueLabel: '${adj.contrastPct}%',
                        value: adj.contrastPct.toDouble(),
                        min: 0,
                        max: 100,
                        divisions: 100,
                        onChanged: (v) =>
                            unawaited(controller.setContrastPct(v.round())),
                      ),
                      StudioLabeledSlider(
                        key: const ValueKey('mobile_lightness_slider'),
                        label: 'Lightness',
                        valueLabel: '${adj.lightnessPct}%',
                        value: adj.lightnessPct.toDouble(),
                        min: 0,
                        max: 100,
                        divisions: 100,
                        onChanged: (v) =>
                            unawaited(controller.setLightnessPct(v.round())),
                      ),
                      StudioLabeledSlider(
                        key: const ValueKey('mobile_sharpening_slider'),
                        label: 'Detail Sharpening',
                        valueLabel: '${adj.detailSharpeningPct}%',
                        value: adj.detailSharpeningPct.toDouble(),
                        min: 0,
                        max: 100,
                        divisions: 100,
                        onChanged: (v) => unawaited(
                          controller.setDetailSharpeningPct(v.round()),
                        ),
                      ),
                      const SizedBox(height: 6),
                      const Text(
                        'Dither Pattern',
                        style: TextStyle(
                          fontSize: 12.5,
                          fontWeight: FontWeight.w500,
                          color: StudioColors.mutedInk,
                        ),
                      ),
                      const SizedBox(height: 6),
                      StudioSegmentedPill<PhotoStudioMobileDitherPreset>(
                        key: const ValueKey('mobile_dither_pattern_selector'),
                        selected: controller.mobileDitherPreset,
                        options: const [
                          (
                            value: PhotoStudioMobileDitherPreset.smooth,
                            label: 'Smooth',
                          ),
                          (
                            value: PhotoStudioMobileDitherPreset.crisp,
                            label: 'Crisp (Floyd-Steinberg)',
                          ),
                          (
                            value: PhotoStudioMobileDitherPreset.retro,
                            label: 'Retro',
                          ),
                        ],
                        onChanged: (preset) => unawaited(
                          controller.setMobileDitherPreset(preset),
                        ),
                      ),
                    ],
                  ),
                ),
                if (controller.lastSendSummary != null) ...[
                  const SizedBox(height: 10),
                  _StatusBanner(
                    key: const ValueKey('mobile_send_status_banner'),
                    message: controller.lastSendSummary!,
                    isError: false,
                  ),
                ] else if (controller.sendError != null) ...[
                  const SizedBox(height: 10),
                  _StatusBanner(
                    key: const ValueKey('mobile_send_error_banner'),
                    message: controller.sendError!,
                    isError: true,
                  ),
                ],
              ],
            ),
          ),
          SafeArea(
            top: false,
            child: Padding(
              padding: const EdgeInsets.fromLTRB(14, 8, 14, 14),
              child: StudioPrimaryButton(
                key: const ValueKey('mobile_send_to_tag_cta'),
                label: 'Send to Tag',
                icon: Icons.send_to_mobile_rounded,
                busy: controller.isSending,
                onPressed: () => unawaited(controller.sendToTag()),
              ),
            ),
          ),
        ],
      ),
    );
  }
}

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

class _DesktopLeftSourceColumn extends StatelessWidget {
  const _DesktopLeftSourceColumn({required this.controller});

  final PhotoStudioController controller;

  @override
  Widget build(BuildContext context) {
    final adj = controller.adjustments;

    return Column(
      key: const ValueKey('desktop_left_column'),
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        const _ColumnHeading('Source Photo & Adjustments'),
        Expanded(
          child: SingleChildScrollView(
            child: Card(
              child: Padding(
                padding: const EdgeInsets.all(12),
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.stretch,
                  children: [
                    // Source Media header + Import Photo / Browse Gallery buttons.
                    Wrap(
                      spacing: 8,
                      runSpacing: 6,
                      alignment: WrapAlignment.spaceBetween,
                      crossAxisAlignment: WrapCrossAlignment.center,
                      children: [
                        const Text(
                          'Source Media',
                          style: TextStyle(
                            fontSize: 13.5,
                            fontWeight: FontWeight.w600,
                            color: StudioColors.charcoal,
                          ),
                        ),
                        Wrap(
                          spacing: 6,
                          runSpacing: 6,
                          children: [
                            OutlinedButton.icon(
                              key: const ValueKey('desktop_import_photo_btn'),
                              onPressed: controller.onImportPhoto ?? () {},
                              icon: const Icon(
                                Icons.add_photo_alternate_outlined,
                                size: 14,
                              ),
                              label: const Text(
                                'Import Photo',
                                style: TextStyle(fontSize: 11.5),
                              ),
                              style: OutlinedButton.styleFrom(
                                visualDensity: VisualDensity.compact,
                                padding: const EdgeInsets.symmetric(
                                  horizontal: 8,
                                  vertical: 6,
                                ),
                              ),
                            ),
                            OutlinedButton.icon(
                              key: const ValueKey('desktop_browse_gallery_btn'),
                              onPressed: controller.onBrowseGallery ?? () {},
                              icon: const Icon(
                                Icons.photo_library_outlined,
                                size: 14,
                              ),
                              label: const Text(
                                'Browse Gallery',
                                style: TextStyle(fontSize: 11.5),
                              ),
                              style: OutlinedButton.styleFrom(
                                visualDensity: VisualDensity.compact,
                                padding: const EdgeInsets.symmetric(
                                  horizontal: 8,
                                  vertical: 6,
                                ),
                              ),
                            ),
                          ],
                        ),
                      ],
                    ),
                    const SizedBox(height: 10),
                    // Smart crop preview with white corner guides + floating pill bar (OD-56).
                    SmartCropViewport(
                      controller: controller.smartCrop,
                      height: 185,
                    ),
                    const SizedBox(height: 14),
                    const Text(
                      'Rotation Controls',
                      style: TextStyle(
                        fontSize: 13,
                        fontWeight: FontWeight.w600,
                        color: StudioColors.charcoal,
                      ),
                    ),
                    const SizedBox(height: 8),
                    LayoutBuilder(
                      builder: (context, rotConstraints) {
                        final dial = RadialRotationDial(
                          angleDeg: controller.displayedRotationDeg,
                          onChanged: controller.setRadialRotationDebounced,
                          size: 112,
                        );
                        final buttons = [
                          _CompactRotationButton(
                            key: const ValueKey('desktop_rot_ccw_btn'),
                            icon: Icons.rotate_left_rounded,
                            label: '90° CCW',
                            onPressed: () => unawaited(
                              controller.rotateBy90(clockwise: false),
                            ),
                          ),
                          _CompactRotationButton(
                            key: const ValueKey('desktop_rot_cw_btn'),
                            icon: Icons.rotate_right_rounded,
                            label: '90° CW',
                            onPressed: () => unawaited(
                              controller.rotateBy90(clockwise: true),
                            ),
                          ),
                          _CompactRotationButton(
                            key: const ValueKey('desktop_rot_180_btn'),
                            icon: Icons.sync_rounded,
                            label: '180°',
                            onPressed: () =>
                                unawaited(controller.rotate180()),
                          ),
                          _CompactRotationButton(
                            key: const ValueKey('desktop_straighten_btn'),
                            icon: Icons.straighten_rounded,
                            label: 'Straighten',
                            onPressed: () =>
                                unawaited(controller.straighten()),
                          ),
                        ];

                        if (rotConstraints.maxWidth < 236) {
                          return Column(
                            children: [
                              Center(child: dial),
                              const SizedBox(height: 8),
                              Row(
                                children: [
                                  Expanded(child: buttons[0]),
                                  const SizedBox(width: 6),
                                  Expanded(child: buttons[1]),
                                ],
                              ),
                              const SizedBox(height: 6),
                              Row(
                                children: [
                                  Expanded(child: buttons[2]),
                                  const SizedBox(width: 6),
                                  Expanded(child: buttons[3]),
                                ],
                              ),
                            ],
                          );
                        }

                        return Row(
                          crossAxisAlignment: CrossAxisAlignment.center,
                          children: [
                            dial,
                            const SizedBox(width: 10),
                            Expanded(
                              child: Column(
                                crossAxisAlignment: CrossAxisAlignment.stretch,
                                children: [
                                  buttons[0],
                                  const SizedBox(height: 5),
                                  buttons[1],
                                  const SizedBox(height: 5),
                                  buttons[2],
                                  const SizedBox(height: 5),
                                  buttons[3],
                                ],
                              ),
                            ),
                          ],
                        );
                      },
                    ),
                    const SizedBox(height: 14),
                    const Divider(),
                    const SizedBox(height: 12),
                    // 5 tone/adjustment sliders matching the desktop mockup.
                    StudioLabeledSlider(
                      key: const ValueKey('desktop_contrast_slider'),
                      label: 'Contrast',
                      valueLabel: '${adj.contrastPct}%',
                      value: adj.contrastPct.toDouble(),
                      min: 0,
                      max: 100,
                      divisions: 100,
                      onChanged: (v) =>
                          unawaited(controller.setContrastPct(v.round())),
                    ),
                    StudioLabeledSlider(
                      key: const ValueKey('desktop_gamma_slider'),
                      label: 'Gamma / Midtones',
                      valueLabel: adj.gammaMidtones.toStringAsFixed(2),
                      value: adj.gammaMidtones,
                      min: 0.50,
                      max: 2.00,
                      divisions: 30,
                      onChanged: (v) =>
                          unawaited(controller.setGammaMidtones(v)),
                    ),
                    StudioLabeledSlider(
                      key: const ValueKey('desktop_shadow_boost_slider'),
                      label: 'Shadow Boost',
                      valueLabel: '${adj.shadowBoostPct}%',
                      value: adj.shadowBoostPct.toDouble(),
                      min: 0,
                      max: 100,
                      divisions: 100,
                      onChanged: (v) =>
                          unawaited(controller.setShadowBoostPct(v.round())),
                    ),
                    StudioLabeledSlider(
                      key: const ValueKey('desktop_black_clip_slider'),
                      label: 'Black Level Clip',
                      valueLabel: '${adj.blackLevelClipPct}%',
                      value: adj.blackLevelClipPct.toDouble(),
                      min: 0,
                      max: 50,
                      divisions: 50,
                      activeTrackColor: StudioColors.charcoal,
                      onChanged: (v) =>
                          unawaited(controller.setBlackLevelClipPct(v.round())),
                    ),
                    StudioLabeledSlider(
                      key: const ValueKey('desktop_red_accent_slider'),
                      label: 'Red / Color Accent Threshold',
                      valueLabel: '${adj.redAccentPct}%',
                      value: adj.redAccentPct.toDouble(),
                      min: 0,
                      max: 100,
                      divisions: 100,
                      activeTrackColor: StudioColors.crimsonAccent,
                      onChanged: (v) =>
                          unawaited(controller.setRedAccentPct(v.round())),
                    ),
                  ],
                ),
              ),
            ),
          ),
        ),
      ],
    );
  }
}

class _CompactRotationButton extends StatelessWidget {
  const _CompactRotationButton({
    super.key,
    required this.icon,
    required this.label,
    required this.onPressed,
  });

  final IconData icon;
  final String label;
  final VoidCallback onPressed;

  @override
  Widget build(BuildContext context) {
    return OutlinedButton(
      onPressed: onPressed,
      style: OutlinedButton.styleFrom(
        alignment: Alignment.centerLeft,
        visualDensity: VisualDensity.compact,
        padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 7),
      ),
      child: Row(
        mainAxisSize: MainAxisSize.min,
        children: [
          Icon(icon, size: 14),
          const SizedBox(width: 5),
          Flexible(
            child: Text(
              label,
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
              style: const TextStyle(fontSize: 11.5),
            ),
          ),
        ],
      ),
    );
  }
}

class _DesktopCenterPreviewColumn extends StatefulWidget {
  const _DesktopCenterPreviewColumn({
    required this.controller,
    required this.preferFallbackPreview,
  });

  final PhotoStudioController controller;
  final bool preferFallbackPreview;

  @override
  State<_DesktopCenterPreviewColumn> createState() =>
      _DesktopCenterPreviewColumnState();
}

class _DesktopCenterPreviewColumnState
    extends State<_DesktopCenterPreviewColumn> {
  Size _lastViewportSize = Size.zero;

  @override
  Widget build(BuildContext context) {
    final ctrl = widget.controller;
    final loupe = ctrl.loupe;
    final panel = ctrl.selectedPanel;
    final splitOn = loupe.splitComparisonEnabled;

    return Column(
      key: const ValueKey('desktop_center_column'),
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        const _ColumnHeading('Live E-Paper Simulated Preview'),
        Expanded(
          child: Card(
            child: Padding(
              padding: const EdgeInsets.all(14),
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.stretch,
                children: [
                  // Center toolbar: zoom, split comparison switch, render profile.
                  Wrap(
                    spacing: 10,
                    runSpacing: 8,
                    crossAxisAlignment: WrapCrossAlignment.center,
                    alignment: WrapAlignment.spaceBetween,
                    children: [
                      const Text(
                        'E-Paper Render Preview',
                        style: TextStyle(
                          fontSize: 13.5,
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
                            key: const ValueKey('desktop_zoom_dropdown'),
                            tooltip: 'Preview zoom',
                            onSelected: (z) => loupe.setZoomPreset(
                              z,
                              viewportSize: _lastViewportSize,
                            ),
                            itemBuilder: (_) => [
                              for (final z in kLoupeZoomPresets)
                                PopupMenuItem<double>(
                                  value: z,
                                  child: Text(
                                    z == 1.0
                                        ? '100% (Fit)'
                                        : '${(z * 100).round()}%',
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
                                border: Border.all(
                                  color: StudioColors.hairline,
                                ),
                              ),
                              child: Row(
                                mainAxisSize: MainAxisSize.min,
                                children: [
                                  Text(
                                    loupe.zoomLabel,
                                    key: const ValueKey('desktop_zoom_readout'),
                                    style: const TextStyle(
                                      fontSize: 12,
                                      fontWeight: FontWeight.w500,
                                      color: StudioColors.charcoal,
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
                              Transform.scale(
                                scale: 0.82,
                                child: Switch(
                                  key: const ValueKey(
                                    'desktop_split_comparison_switch',
                                  ),
                                  value: splitOn,
                                  onChanged: ctrl.setSplitComparisonEnabled,
                                ),
                              ),
                              const Flexible(
                                child: Text(
                                  'Split Comparison View',
                                  maxLines: 1,
                                  overflow: TextOverflow.ellipsis,
                                  style: TextStyle(
                                    fontSize: 12,
                                    fontWeight: FontWeight.w500,
                                    color: StudioColors.charcoal,
                                  ),
                                ),
                              ),
                            ],
                          ),
                          DropdownButtonHideUnderline(
                            child: ConstrainedBox(
                              constraints: const BoxConstraints(maxWidth: 196),
                              child: Container(
                                padding: const EdgeInsets.symmetric(
                                  horizontal: 8,
                                  vertical: 2,
                                ),
                                decoration: BoxDecoration(
                                  color: StudioColors.canvas,
                                  borderRadius: BorderRadius.circular(8),
                                  border: Border.all(
                                    color: StudioColors.hairline,
                                  ),
                                ),
                                child: DropdownButton<String>(
                                  key: const ValueKey(
                                    'desktop_render_profile_dropdown',
                                  ),
                                  value: kPhotoStudioRenderProfiles.contains(
                                        ctrl.renderProfile,
                                      )
                                      ? ctrl.renderProfile
                                      : kPhotoStudioRenderProfiles.first,
                                  isDense: true,
                                  isExpanded: true,
                                  style: const TextStyle(
                                    fontSize: 11.5,
                                    color: StudioColors.charcoal,
                                  ),
                                  items: [
                                    for (final p in kPhotoStudioRenderProfiles)
                                      DropdownMenuItem<String>(
                                        value: p,
                                        child: Text(
                                          p,
                                          maxLines: 1,
                                          overflow: TextOverflow.ellipsis,
                                        ),
                                      ),
                                  ],
                                  onChanged: (p) {
                                    if (p != null) {
                                      ctrl.setRenderProfile(p);
                                    }
                                  },
                                ),
                              ),
                            ),
                          ),
                        ],
                      ),
                    ],
                  ),
                  const SizedBox(height: 12),
                  // Large physical-bezel e-paper canvas: OD-48 split curtain when
                  // split comparison is ON, OD-47 physical e-paper preview when OFF.
                  Expanded(
                    child: Center(
                      child: splitOn
                          ? Container(
                              key: const ValueKey(
                                'desktop_split_curtain_canvas',
                              ),
                              padding: const EdgeInsets.all(10),
                              decoration: BoxDecoration(
                                color: const Color(0xFFF4F1EA),
                                borderRadius: BorderRadius.circular(14),
                                border: Border.all(
                                  color: const Color(0xFFDDD6C9),
                                ),
                                boxShadow: [
                                  BoxShadow(
                                    color: StudioColors.charcoal.withValues(
                                      alpha: 0.14,
                                    ),
                                    blurRadius: 18,
                                    offset: const Offset(0, 8),
                                  ),
                                ],
                              ),
                              child: AspectRatio(
                                aspectRatio: panel.width / panel.height,
                                child: LayoutBuilder(
                                  builder: (context, constraints) {
                                    _lastViewportSize = constraints.biggest;
                                    return SplitCurtainViewport(
                                      controller: loupe,
                                      viewportSize: constraints.biggest,
                                    );
                                  },
                                ),
                              ),
                            )
                          : PhysicalEpaperPreview(
                              key: const ValueKey(
                                'desktop_physical_epaper_canvas',
                              ),
                              image: loupe.ditheredImage,
                              panelWidth: panel.width,
                              panelHeight: panel.height,
                              colorSchemeWire: ctrl.palette.colorSchemeWire,
                              algorithmLabel:
                                  ctrl.selectedAlgorithmSpec.shortName,
                              paletteLabel: ctrl.palette.shortLabel,
                              waveform: EpaperRefreshWaveform.forScheme(
                                ctrl.palette.colorSchemeWire,
                                'full',
                              ),
                              preferFallback: widget.preferFallbackPreview,
                              maxHeight: 460,
                              showCaption: false,
                            ),
                    ),
                  ),
                  const SizedBox(height: 12),
                  // Bottom metadata strip.
                  Container(
                    key: const ValueKey('desktop_preview_metadata_strip'),
                    padding: const EdgeInsets.symmetric(
                      horizontal: 12,
                      vertical: 8,
                    ),
                    decoration: BoxDecoration(
                      color: StudioColors.canvas,
                      borderRadius: BorderRadius.circular(8),
                      border: Border.all(color: StudioColors.hairline),
                    ),
                    child: Row(
                      children: [
                        Expanded(
                          child: Text(
                            'Size: ${panel.width}×${panel.height} px · '
                            'Dither: ${ctrl.selectedAlgorithmSpec.shortName} · '
                            'Panel Color: ${ctrl.palette.shortLabel} · '
                            'Estimated Refresh: ${ctrl.palette.estimatedRefresh}',
                            maxLines: 1,
                            overflow: TextOverflow.ellipsis,
                            textAlign: TextAlign.center,
                            style: const TextStyle(
                              fontSize: 11.5,
                              color: StudioColors.mutedInk,
                              fontFeatures: [ui.FontFeature.tabularFigures()],
                            ),
                          ),
                        ),
                        if (loupe.previewBusy) ...[
                          const SizedBox(width: 8),
                          const SizedBox(
                            width: 12,
                            height: 12,
                            child: CircularProgressIndicator(
                              strokeWidth: 1.8,
                              color: StudioColors.terracotta,
                            ),
                          ),
                        ],
                      ],
                    ),
                  ),
                ],
              ),
            ),
          ),
        ),
      ],
    );
  }
}

class _DesktopRightExplorerColumn extends StatelessWidget {
  const _DesktopRightExplorerColumn({required this.controller});

  final PhotoStudioController controller;

  @override
  Widget build(BuildContext context) {
    final panel = controller.selectedPanel;
    final dexcom = kMockMirrorFixtures.first;

    return Column(
      key: const ValueKey('desktop_right_column'),
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        const _ColumnHeading('Dithering Algorithm & Preset Explorer'),
        Expanded(
          child: SingleChildScrollView(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                StudioCardSection(
                  title: 'Dithering Engines & Kernels',
                  padding: const EdgeInsets.all(12),
                  child: Column(
                    children: [
                      for (final spec in kPhotoStudioAlgorithmCards) ...[
                        _AlgorithmExplorerCardItem(
                          key: ValueKey('algo_card_${spec.id}'),
                          spec: spec,
                          selected: controller.selectedAlgorithm == spec.id,
                          thumbnail: controller.algorithmThumbnail(spec.id),
                          onTap: () =>
                              unawaited(controller.setAlgorithm(spec.id)),
                        ),
                        if (spec != kPhotoStudioAlgorithmCards.last)
                          const SizedBox(height: 8),
                      ],
                    ],
                  ),
                ),
                const SizedBox(height: 12),
                // Collapsible Deep Notification & Widget Overlay section.
                Card(
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.stretch,
                    children: [
                      InkWell(
                        key: const ValueKey('desktop_overlay_collapse_toggle'),
                        borderRadius: BorderRadius.circular(StudioRadii.card),
                        onTap: () => controller.setOverlaySectionExpanded(
                          !controller.overlaySectionExpanded,
                        ),
                        child: Padding(
                          padding: const EdgeInsets.symmetric(
                            horizontal: 12,
                            vertical: 10,
                          ),
                          child: Row(
                            children: [
                              const Expanded(
                                child: Text(
                                  'Deep Notification & Widget Overlay',
                                  maxLines: 1,
                                  overflow: TextOverflow.ellipsis,
                                  style: TextStyle(
                                    fontSize: 13,
                                    fontWeight: FontWeight.w600,
                                    color: StudioColors.charcoal,
                                  ),
                                ),
                              ),
                              Icon(
                                controller.overlaySectionExpanded
                                    ? Icons.keyboard_arrow_up_rounded
                                    : Icons.keyboard_arrow_down_rounded,
                                size: 18,
                                color: StudioColors.mutedInk,
                              ),
                            ],
                          ),
                        ),
                      ),
                      if (controller.overlaySectionExpanded)
                        Padding(
                          padding: const EdgeInsets.fromLTRB(12, 0, 12, 12),
                          child: Column(
                            crossAxisAlignment: CrossAxisAlignment.stretch,
                            children: [
                              Row(
                                children: [
                                  const Expanded(
                                    child: Text(
                                      'Overlay Notification Header',
                                      style: TextStyle(
                                        fontSize: 12.5,
                                        color: StudioColors.charcoal,
                                      ),
                                    ),
                                  ),
                                  Transform.scale(
                                    scale: 0.82,
                                    child: Switch(
                                      key: const ValueKey(
                                        'desktop_overlay_header_switch',
                                      ),
                                      value: controller.overlayHeaderEnabled,
                                      onChanged:
                                          controller.setOverlayHeaderEnabled,
                                    ),
                                  ),
                                ],
                              ),
                              const SizedBox(height: 6),
                              Container(
                                padding: const EdgeInsets.all(10),
                                decoration: BoxDecoration(
                                  color: StudioColors.canvas,
                                  borderRadius: BorderRadius.circular(10),
                                  border: Border.all(
                                    color: controller.overlayHeaderEnabled
                                        ? StudioColors.terracotta
                                        : StudioColors.hairline,
                                  ),
                                ),
                                child: Row(
                                  children: [
                                    Expanded(
                                      child: Column(
                                        crossAxisAlignment:
                                            CrossAxisAlignment.start,
                                        children: [
                                          Text(
                                            '${dexcom.title} (${dexcom.headline} + Chart)',
                                            maxLines: 1,
                                            overflow: TextOverflow.ellipsis,
                                            style: const TextStyle(
                                              fontSize: 12,
                                              fontWeight: FontWeight.w600,
                                              color: StudioColors.charcoal,
                                            ),
                                          ),
                                          const SizedBox(height: 2),
                                          const Text(
                                            'Ready to composite into top corner',
                                            style: TextStyle(
                                              fontSize: 11,
                                              color: StudioColors.mutedInk,
                                            ),
                                          ),
                                        ],
                                      ),
                                    ),
                                    const SizedBox(width: 8),
                                    const Icon(
                                      Icons.show_chart_rounded,
                                      size: 20,
                                      color: StudioColors.terracotta,
                                    ),
                                  ],
                                ),
                              ),
                            ],
                          ),
                        ),
                    ],
                  ),
                ),
              ],
            ),
          ),
        ),
        const SizedBox(height: 10),
        // Sticky bottom footer matching desktop mockup.
        Card(
          key: const ValueKey('desktop_sticky_footer'),
          child: Padding(
            padding: const EdgeInsets.all(12),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                Text(
                  controller.sendError ??
                      controller.lastSendSummary ??
                      'Ready to update ${panel.name} · ${panel.batteryPct}% Battery',
                  key: const ValueKey('desktop_footer_status'),
                  textAlign: TextAlign.center,
                  maxLines: 2,
                  overflow: TextOverflow.ellipsis,
                  style: TextStyle(
                    fontSize: 11.5,
                    fontWeight: FontWeight.w500,
                    color: controller.sendError != null
                        ? StudioColors.crimsonAccent
                        : controller.lastSendSummary != null
                        ? StudioColors.sageSuccess
                        : StudioColors.mutedInk,
                  ),
                ),
                const SizedBox(height: 8),
                SizedBox(
                  width: double.infinity,
                  child: FilledButton(
                    key: const ValueKey('desktop_send_ble_cta'),
                    onPressed: controller.isSending
                        ? null
                        : () => unawaited(controller.sendToTag()),
                    style: FilledButton.styleFrom(
                      padding: const EdgeInsets.symmetric(
                        horizontal: 12,
                        vertical: 13,
                      ),
                    ),
                    child: Row(
                      mainAxisAlignment: MainAxisAlignment.center,
                      children: [
                        if (controller.isSending)
                          const SizedBox(
                            width: 16,
                            height: 16,
                            child: CircularProgressIndicator(
                              strokeWidth: 2,
                              color: Colors.white,
                            ),
                          )
                        else
                          const Icon(
                            Icons.bluetooth_connected_rounded,
                            size: 18,
                          ),
                        const SizedBox(width: 8),
                        const Flexible(
                          child: Text(
                            'Send to Connected Tag (BLE)',
                            maxLines: 1,
                            overflow: TextOverflow.ellipsis,
                          ),
                        ),
                      ],
                    ),
                  ),
                ),
                const SizedBox(height: 8),
                SizedBox(
                  width: double.infinity,
                  child: OutlinedButton(
                    key: const ValueKey('desktop_save_preset_cta'),
                    onPressed: () => unawaited(controller.savePreset()),
                    child: Text(
                      controller.lastPresetSaved != null
                          ? "Saved '${controller.lastPresetSaved}'"
                          : "Save Preset as '${controller.defaultPresetName}'",
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                    ),
                  ),
                ),
              ],
            ),
          ),
        ),
      ],
    );
  }
}

class _AlgorithmExplorerCardItem extends StatelessWidget {
  const _AlgorithmExplorerCardItem({
    super.key,
    required this.spec,
    required this.selected,
    required this.thumbnail,
    required this.onTap,
  });

  final PhotoStudioAlgorithmCardSpec spec;
  final bool selected;
  final ui.Image? thumbnail;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return Material(
      color: selected ? StudioColors.terracottaSoft : StudioColors.surfaceCard,
      shape: RoundedRectangleBorder(
        borderRadius: BorderRadius.circular(StudioRadii.control),
        side: BorderSide(
          color: selected ? StudioColors.terracotta : StudioColors.hairline,
          width: selected ? 1.5 : 1.0,
        ),
      ),
      child: InkWell(
        borderRadius: BorderRadius.circular(StudioRadii.control),
        onTap: onTap,
        child: Padding(
          padding: const EdgeInsets.all(9),
          child: Row(
            children: [
              Expanded(
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Text(
                      spec.title,
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: TextStyle(
                        fontSize: 12.5,
                        fontWeight: selected
                            ? FontWeight.w700
                            : FontWeight.w600,
                        color: StudioColors.charcoal,
                      ),
                    ),
                    const SizedBox(height: 2),
                    Text(
                      spec.description,
                      maxLines: 2,
                      overflow: TextOverflow.ellipsis,
                      style: const TextStyle(
                        fontSize: 11,
                        color: StudioColors.mutedInk,
                      ),
                    ),
                  ],
                ),
              ),
              const SizedBox(width: 8),
              Container(
                key: ValueKey('algo_thumb_${spec.id}'),
                width: 56,
                height: 42,
                decoration: BoxDecoration(
                  color: StudioColors.epaperSubstrate,
                  borderRadius: BorderRadius.circular(6),
                  border: Border.all(
                    color: selected
                        ? StudioColors.terracotta
                        : StudioColors.hairline,
                  ),
                ),
                clipBehavior: Clip.antiAlias,
                child: thumbnail != null
                    ? RawImage(
                        image: thumbnail,
                        fit: BoxFit.cover,
                        filterQuality: FilterQuality.none,
                      )
                    : const Center(
                        child: Icon(
                          Icons.grain_rounded,
                          size: 16,
                          color: StudioColors.mutedInk,
                        ),
                      ),
              ),
            ],
          ),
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
