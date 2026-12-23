// ignore_for_file: deprecated_member_use
part of 'photo_studio_workbench.dart';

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

