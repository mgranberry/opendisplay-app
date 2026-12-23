part of 'photo_studio_workbench.dart';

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

