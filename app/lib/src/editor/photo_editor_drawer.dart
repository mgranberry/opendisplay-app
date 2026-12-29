// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:flutter/material.dart';

import '../rust/ble.dart' as frb_ble;
import '../theme/studio_theme.dart';
import '../widgets/display_badges.dart';
import 'interactive_smart_crop_route.dart';
import 'photo_editor_controller.dart';

export 'interactive_smart_crop_route.dart' show openInteractiveSmartCropRoute;

part 'photo_editor_drawer_tabs.dart';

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
              labelStyle: TextStyle(
                fontSize: 12.5,
                fontWeight: FontWeight.w600,
              ),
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
              onSelected: (v) => unawaited(
                controller.setTone(autoContrast: v, immediate: true),
              ),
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
