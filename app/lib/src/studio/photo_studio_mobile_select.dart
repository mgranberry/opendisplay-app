part of 'photo_studio_workbench.dart';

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

