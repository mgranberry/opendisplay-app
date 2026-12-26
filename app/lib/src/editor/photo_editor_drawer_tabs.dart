part of 'photo_editor_drawer.dart';

class _DitherTab extends StatelessWidget {
  const _DitherTab({required this.controller});

  final PhotoEditorController controller;

  @override
  Widget build(BuildContext context) {
    final panel = controller.selectedPanel;
    final driveModes = panel.driveModes;
    return ListView(
      key: const ValueKey('editor_dither_list'),
      padding: const EdgeInsets.fromLTRB(14, 10, 14, 16),
      children: [
        if (driveModes.isNotEmpty) ...[
          const Text(
            'Write Mode',
            style: TextStyle(
              fontSize: 11.5,
              fontWeight: FontWeight.w600,
              color: StudioColors.mutedInk,
            ),
          ),
          const SizedBox(height: 6),
          Wrap(
            spacing: 6,
            runSpacing: 6,
            children: [
              ChoiceChip(
                key: const ValueKey('editor_drive_mode_default'),
                label: Text('Default (${panel.schemeLabel})'),
                selected: controller.selectedDriveMode == null,
                onSelected: (_) => unawaited(controller.selectDriveMode(null)),
              ),
              for (final mode in driveModes)
                ChoiceChip(
                  key: ValueKey('editor_drive_mode_${mode.modeIndex}'),
                  label: Text(
                    _formatDriveModeLabel(mode, panel.colorSchemeWire),
                  ),
                  selected: controller.selectedDriveMode == mode.modeIndex,
                  onSelected: mode.supported
                      ? (_) => unawaited(
                          controller.selectDriveMode(mode.modeIndex),
                        )
                      : null,
                ),
            ],
          ),
          const SizedBox(height: 12),
        ],
        const Text(
          'Algorithm',
          style: TextStyle(
            fontSize: 11.5,
            fontWeight: FontWeight.w600,
            color: StudioColors.mutedInk,
          ),
        ),
        const SizedBox(height: 6),
        Wrap(
          spacing: 6,
          runSpacing: 6,
          children: [
            for (final alg in kStandardDitherMethods)
              ChoiceChip(
                key: ValueKey('dither_std_${alg.id}'),
                label: Text(alg.name),
                selected: controller.ditherMethodId == alg.id,
                onSelected: (_) =>
                    unawaited(controller.selectDitherMethod(alg.id)),
              ),
          ],
        ),
        const SizedBox(height: 10),
        SwitchListTile(
          key: const ValueKey('dither_dbs_toggle'),
          contentPadding: EdgeInsets.zero,
          dense: true,
          title: const Text(
            'DBS Refine',
            style: TextStyle(fontSize: 13, fontWeight: FontWeight.w600),
          ),
          subtitle: Text(
            controller.refineDithering
                ? '${controller.dbsPasses} refinement passes'
                : 'Off (fastest interactive preview)',
            style: const TextStyle(fontSize: 11.5),
          ),
          value: controller.refineDithering,
          onChanged: (v) =>
              unawaited(controller.setDbs(enabled: v, immediate: true)),
        ),
        if (controller.refineDithering)
          _CompactSlider(
            sliderKey: const ValueKey('dither_dbs_passes_slider'),
            label: 'DBS Passes',
            value: controller.dbsPasses.toDouble(),
            min: 1,
            max: 10,
            divisions: 9,
            valueLabel: '${controller.dbsPasses}',
            onChanged: (v) => unawaited(controller.setDbs(passes: v.round())),
          ),
        _CompactSlider(
          sliderKey: const ValueKey('dither_matte_slider'),
          label: 'Gallery Matte',
          value: controller.mattePx.toDouble(),
          min: 0,
          max: 48,
          divisions: 24,
          valueLabel: '${controller.mattePx} px',
          onChanged: (v) => unawaited(controller.setMattePx(v.round())),
        ),
      ],
    );
  }
}

class _CropTab extends StatelessWidget {
  const _CropTab({required this.controller});

  final PhotoEditorController controller;

  @override
  Widget build(BuildContext context) {
    return ListView(
      key: const ValueKey('editor_crop_list'),
      padding: const EdgeInsets.fromLTRB(14, 12, 14, 16),
      children: [
        Wrap(
          spacing: 8,
          runSpacing: 8,
          children: [
            ChoiceChip(
              key: const ValueKey('crop_fit_cover'),
              label: const Text('Fill'),
              selected: controller.fitMode == 'cover',
              onSelected: (_) =>
                  unawaited(controller.setGeometry(fitMode: 'cover')),
            ),
            ChoiceChip(
              key: const ValueKey('crop_fit_contain'),
              label: const Text('Fit'),
              selected: controller.fitMode == 'contain',
              onSelected: (_) =>
                  unawaited(controller.setGeometry(fitMode: 'contain')),
            ),
            ActionChip(
              key: const ValueKey('crop_rotate_90'),
              avatar: const Icon(Icons.rotate_right, size: 16),
              label: Text('90° (${controller.rotationDeg}°)'),
              onPressed: () => unawaited(
                controller.setGeometry(
                  rotationDeg: (controller.rotationDeg + 90) % 360,
                ),
              ),
            ),
            ActionChip(
              key: const ValueKey('crop_rotate_180'),
              avatar: const Icon(Icons.screen_rotation_alt, size: 16),
              label: const Text('180°'),
              onPressed: () => unawaited(
                controller.setGeometry(
                  rotationDeg: (controller.rotationDeg + 180) % 360,
                ),
              ),
            ),
            FilterChip(
              key: const ValueKey('crop_flip_h'),
              label: const Text('Flip H'),
              selected: controller.flipHorizontal,
              onSelected: (v) =>
                  unawaited(controller.setGeometry(flipHorizontal: v)),
            ),
            FilterChip(
              key: const ValueKey('crop_flip_v'),
              label: const Text('Flip V'),
              selected: controller.flipVertical,
              onSelected: (v) =>
                  unawaited(controller.setGeometry(flipVertical: v)),
            ),
            FilterChip(
              key: const ValueKey('crop_smart_frame'),
              avatar: const Icon(Icons.auto_fix_high_rounded, size: 15),
              label: const Text('Smart Frame'),
              selected: controller.saliencyFraming,
              onSelected: (v) =>
                  unawaited(controller.setGeometry(saliencyFraming: v)),
            ),
          ],
        ),
        const SizedBox(height: 10),
        _CompactSlider(
          sliderKey: const ValueKey('crop_straighten_slider'),
          label: 'Straighten',
          value: controller.userRotationDeg.clamp(-45.0, 45.0),
          min: -45.0,
          max: 45.0,
          valueLabel: '${controller.userRotationDeg.toStringAsFixed(1)}°',
          onChanged: (v) => unawaited(
            controller.setGeometry(userRotationDeg: v, immediate: false),
          ),
        ),
        const SizedBox(height: 8),
        Row(
          children: [
            Expanded(
              child: OutlinedButton.icon(
                key: const ValueKey('crop_open_interactive_sheet'),
                onPressed: controller.hasPhoto
                    ? () => unawaited(
                        openInteractiveSmartCropRoute(context, controller),
                      )
                    : null,
                icon: const Icon(Icons.crop_rotate_rounded, size: 16),
                label: const Text('Interactive Crop, Dial & Flick Send'),
              ),
            ),
            const SizedBox(width: 8),
            TextButton(
              key: const ValueKey('crop_reset_button'),
              onPressed: () => unawaited(controller.resetGeometry()),
              child: const Text('Reset Framing'),
            ),
          ],
        ),
      ],
    );
  }
}

String _formatDriveModeLabel(
  frb_ble.DisplayDriveMode mode,
  int panelSchemeWire,
) {
  final raw = mode.name.trim();
  final pretty = raw.isEmpty
      ? 'Mode ${mode.modeIndex}'
      : raw
            .split('_')
            .where((part) => part.isNotEmpty)
            .map((part) => '${part[0].toUpperCase()}${part.substring(1)}')
            .join(' ');
  final suffix = mode.colorSchemeWire != panelSchemeWire
      ? ' (${colorSchemeLabel(mode.colorSchemeWire)})'
      : '';
  return mode.supported ? '$pretty$suffix' : '$pretty$suffix · soon';
}
