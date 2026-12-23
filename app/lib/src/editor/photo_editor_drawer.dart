// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:flutter/material.dart';

import '../rust/ble.dart' as frb_ble;
import '../theme/studio_theme.dart';
import '../widgets/display_badges.dart';
import 'photo_editor_controller.dart';

/// Compact 4-tab drawer below the Photo Editor canvas & action strip:
/// 1. Presets (dynamic from Rust `listTonePresets()`)
/// 2. Tone (Auto Contrast, Shadows, Highlights, Gamma, Contrast, Exposure,
///    Sharpen, and Vibrance auto-hidden on B&W Mono panels)
/// 3. Dither (standard dithering algorithms, DBS Refine,
///    Gallery Matte border)
/// 4. Crop (real Rust `od-photo::crop`: Fit/Fill, Rotate 90°/180°, Flip,
///    Straighten, Smart Frame)
class PhotoEditorDrawer extends StatelessWidget {
  const PhotoEditorDrawer({super.key, required this.controller});

  final PhotoEditorController controller;

  @override
  Widget build(BuildContext context) {
    return DefaultTabController(
      length: 4,
      child: Column(
        children: [
          const Material(
            color: StudioColors.surfaceCard,
            child: TabBar(
              labelColor: StudioColors.terracotta,
              unselectedLabelColor: StudioColors.mutedInk,
              indicatorColor: StudioColors.terracotta,
              labelStyle: TextStyle(fontSize: 12.5, fontWeight: FontWeight.w600),
              tabs: [
                Tab(key: ValueKey('editor_tab_presets'), text: 'Presets'),
                Tab(key: ValueKey('editor_tab_tone'), text: 'Tone'),
                Tab(key: ValueKey('editor_tab_dither'), text: 'Dither'),
                Tab(key: ValueKey('editor_tab_crop'), text: 'Crop'),
              ],
            ),
          ),
          const Divider(height: 1),
          Expanded(
            child: TabBarView(
              children: [
                _PresetsTab(controller: controller),
                _ToneTab(controller: controller),
                _DitherTab(controller: controller),
                _CropTab(controller: controller),
              ],
            ),
          ),
        ],
      ),
    );
  }
}

class _PresetsTab extends StatelessWidget {
  const _PresetsTab({required this.controller});

  final PhotoEditorController controller;

  @override
  Widget build(BuildContext context) {
    final presets = controller.presets;
    if (presets.isEmpty) {
      return const Center(
        child: Text(
          'Loading presets from Rust…',
          style: TextStyle(fontSize: 12.5, color: StudioColors.mutedInk),
        ),
      );
    }
    return ListView(
      key: const ValueKey('editor_presets_list'),
      padding: const EdgeInsets.all(14),
      children: [
        Wrap(
          spacing: 8,
          runSpacing: 8,
          children: [
            for (final preset in presets)
              ChoiceChip(
                key: ValueKey('tone_preset_${preset.id}'),
                label: Text(preset.name),
                selected: controller.activePresetId == preset.id,
                onSelected: (_) => unawaited(controller.applyPreset(preset)),
              ),
          ],
        ),
        const SizedBox(height: 12),
        if (controller.activePresetId != null)
          for (final p in presets)
            if (p.id == controller.activePresetId)
              Text(
                p.summary,
                style: const TextStyle(
                  fontSize: 12.5,
                  color: StudioColors.mutedInk,
                ),
              ),
      ],
    );
  }
}

class _ToneTab extends StatelessWidget {
  const _ToneTab({required this.controller});

  final PhotoEditorController controller;

  @override
  Widget build(BuildContext context) {
    final isMono = controller.isEffectiveMonochrome;
    return ListView(
      key: const ValueKey('editor_tone_list'),
      padding: const EdgeInsets.fromLTRB(14, 10, 14, 16),
      children: [
        Row(
          children: [
            FilterChip(
              key: const ValueKey('tone_auto_contrast_chip'),
              label: const Text('Auto Contrast'),
              selected: controller.autoContrast,
              onSelected: (v) =>
                  unawaited(controller.setTone(autoContrast: v, immediate: true)),
            ),
            const Spacer(),
            TextButton(
              onPressed: () => unawaited(
                controller.setTone(
                  autoContrast: true,
                  shadowBoost: 0.0,
                  highlightCompress: 0.0,
                  gamma: 1.0,
                  contrast: 1.0,
                  exposure: 1.0,
                  sharpen: 0.0,
                  vibrance: 0.0,
                  immediate: true,
                ),
              ),
              child: const Text('Reset'),
            ),
          ],
        ),
        _CompactSlider(
          sliderKey: const ValueKey('tone_shadow_boost_slider'),
          label: 'Shadows',
          value: controller.shadowBoost,
          min: -1.0,
          max: 1.0,
          valueLabel: controller.shadowBoost.toStringAsFixed(2),
          onChanged: (v) => unawaited(controller.setTone(shadowBoost: v)),
        ),
        _CompactSlider(
          sliderKey: const ValueKey('tone_highlight_compress_slider'),
          label: 'Highlights',
          value: controller.highlightCompress,
          min: 0.0,
          max: 1.0,
          valueLabel: controller.highlightCompress.toStringAsFixed(2),
          onChanged: (v) => unawaited(controller.setTone(highlightCompress: v)),
        ),
        _CompactSlider(
          sliderKey: const ValueKey('tone_gamma_slider'),
          label: 'Gamma',
          value: controller.gamma,
          min: 0.5,
          max: 2.2,
          valueLabel: controller.gamma.toStringAsFixed(2),
          onChanged: (v) => unawaited(controller.setTone(gamma: v)),
        ),
        _CompactSlider(
          sliderKey: const ValueKey('tone_contrast_slider'),
          label: 'Contrast',
          value: controller.contrast,
          min: 0.5,
          max: 2.0,
          valueLabel: controller.contrast.toStringAsFixed(2),
          onChanged: (v) => unawaited(controller.setTone(contrast: v)),
        ),
        _CompactSlider(
          sliderKey: const ValueKey('tone_exposure_slider'),
          label: 'Exposure',
          value: controller.exposure,
          min: 0.5,
          max: 1.8,
          valueLabel: controller.exposure.toStringAsFixed(2),
          onChanged: (v) => unawaited(controller.setTone(exposure: v)),
        ),
        _CompactSlider(
          sliderKey: const ValueKey('tone_sharpen_slider'),
          label: 'Sharpen',
          value: controller.sharpen,
          min: 0.0,
          max: 2.0,
          valueLabel: controller.sharpen.toStringAsFixed(2),
          onChanged: (v) => unawaited(controller.setTone(sharpen: v)),
        ),
        if (!isMono)
          _CompactSlider(
            sliderKey: const ValueKey('tone_vibrance_slider'),
            label: 'Vibrance',
            value: controller.vibrance,
            min: -1.0,
            max: 1.5,
            valueLabel: controller.vibrance.toStringAsFixed(2),
            onChanged: (v) => unawaited(controller.setTone(vibrance: v)),
          ),
      ],
    );
  }
}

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
                  label: Text(_formatDriveModeLabel(mode, panel.colorSchemeWire)),
                  selected: controller.selectedDriveMode == mode.modeIndex,
                  onSelected: mode.supported
                      ? (_) =>
                            unawaited(controller.selectDriveMode(mode.modeIndex))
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
          value: controller.userRotationDeg,
          min: -45.0,
          max: 45.0,
          valueLabel: '${controller.userRotationDeg.toStringAsFixed(1)}°',
          onChanged: (v) => unawaited(
            controller.setGeometry(userRotationDeg: v, immediate: false),
          ),
        ),
        Align(
          alignment: Alignment.centerRight,
          child: TextButton(
            key: const ValueKey('crop_reset_button'),
            onPressed: () => unawaited(controller.resetGeometry()),
            child: const Text('Reset Framing'),
          ),
        ),
      ],
    );
  }
}

class _CompactSlider extends StatelessWidget {
  const _CompactSlider({
    this.sliderKey,
    required this.label,
    required this.value,
    required this.min,
    required this.max,
    required this.valueLabel,
    required this.onChanged,
    this.divisions,
  });

  final Key? sliderKey;
  final String label;
  final double value;
  final double min;
  final double max;
  final int? divisions;
  final String valueLabel;
  final ValueChanged<double> onChanged;

  @override
  Widget build(BuildContext context) {
    return Row(
      children: [
        SizedBox(
          width: 82,
          child: Text(
            label,
            style: const TextStyle(
              fontSize: 12,
              fontWeight: FontWeight.w600,
              color: StudioColors.charcoal,
            ),
          ),
        ),
        Expanded(
          child: SliderTheme(
            data: SliderTheme.of(context).copyWith(
              trackHeight: 3,
              thumbShape: const RoundSliderThumbShape(enabledThumbRadius: 7),
              overlayShape: const RoundSliderOverlayShape(overlayRadius: 14),
            ),
            child: Slider(
              key: sliderKey,
              value: value.clamp(min, max),
              min: min,
              max: max,
              divisions: divisions,
              activeColor: StudioColors.terracotta,
              onChanged: onChanged,
            ),
          ),
        ),
        SizedBox(
          width: 44,
          child: Text(
            valueLabel,
            textAlign: TextAlign.end,
            style: const TextStyle(
              fontSize: 11.5,
              color: StudioColors.mutedInk,
            ),
          ),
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
