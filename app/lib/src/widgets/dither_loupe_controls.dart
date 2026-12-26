// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';
import 'dither_loupe_controller.dart';
import 'studio_primitives.dart';

/// Tone and color adjustment sliders card bound to [DitherLoupeController].
class DitherToneSlidersCard extends StatelessWidget {
  const DitherToneSlidersCard({super.key, required this.controller});

  final DitherLoupeController controller;

  @override
  Widget build(BuildContext context) {
    final p = controller.params;
    return StudioCardSection(
      title: 'Tone & Color Adjustments',
      trailing: TextButton(
        key: const ValueKey('loupe_reset_tone_button'),
        onPressed: p.isNeutralTone
            ? null
            : () => unawaited(controller.resetToneAdjustments()),
        style: TextButton.styleFrom(
          visualDensity: VisualDensity.compact,
          foregroundColor: StudioColors.terracotta,
        ),
        child: const Text('Reset'),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Align(
            alignment: Alignment.centerLeft,
            child: FilterChip(
              key: const ValueKey('loupe_auto_contrast_toggle'),
              avatar: Icon(
                Icons.auto_fix_high_rounded,
                size: 16,
                color: p.autoContrast
                    ? StudioColors.terracotta
                    : StudioColors.mutedInk,
              ),
              label: const Text('Auto Contrast'),
              selected: p.autoContrast,
              selectedColor: StudioColors.terracottaSoft,
              checkmarkColor: StudioColors.terracotta,
              side: BorderSide(
                color: p.autoContrast
                    ? StudioColors.terracotta
                    : StudioColors.hairline,
              ),
              onSelected: (enabled) =>
                  unawaited(controller.setAutoContrast(enabled)),
            ),
          ),
          const SizedBox(height: 8),
          StudioLabeledSlider(
            key: const ValueKey('loupe_slider_exposure'),
            label: 'Exposure',
            valueLabel: p.exposure.toStringAsFixed(2),
            value: p.exposure,
            min: DitherLoupeParams.minExposure,
            max: DitherLoupeParams.maxExposure,
            divisions: 100,
            onChanged: (v) => unawaited(controller.setExposure(v)),
          ),
          const SizedBox(height: 6),
          StudioLabeledSlider(
            key: const ValueKey('loupe_slider_contrast'),
            label: 'Contrast',
            valueLabel: '${(p.contrast * 100).round()}%',
            value: p.contrast,
            min: DitherLoupeParams.minContrast,
            max: DitherLoupeParams.maxContrast,
            divisions: 150,
            onChanged: (v) => unawaited(controller.setContrast(v)),
          ),
          const SizedBox(height: 6),
          StudioLabeledSlider(
            key: const ValueKey('loupe_slider_saturation'),
            label: 'Saturation',
            valueLabel: '${(p.saturation * 100).round()}%',
            value: p.saturation,
            min: DitherLoupeParams.minSaturation,
            max: DitherLoupeParams.maxSaturation,
            divisions: 200,
            activeTrackColor: StudioColors.crimsonAccent,
            onChanged: (v) => unawaited(controller.setSaturation(v)),
          ),
          const SizedBox(height: 6),
          StudioLabeledSlider(
            key: const ValueKey('loupe_slider_tone_knee'),
            label: 'Tone-Map Knee',
            valueLabel: '${(p.toneMapKnee * 100).round()}%',
            value: p.toneMapKnee,
            min: DitherLoupeParams.minToneMapKnee,
            max: DitherLoupeParams.maxToneMapKnee,
            divisions: 100,
            activeTrackColor: StudioColors.charcoal,
            onChanged: (v) => unawaited(controller.setToneMapKnee(v)),
          ),
        ],
      ),
    );
  }
}

/// Dither algorithm explorer card bound to [DitherLoupeController].
class DitherAlgorithmExplorerCard extends StatelessWidget {
  const DitherAlgorithmExplorerCard({
    super.key,
    required this.controller,
    this.compact = false,
  });

  final DitherLoupeController controller;
  final bool compact;

  @override
  Widget build(BuildContext context) {
    final activeId = controller.params.algorithm;
    return StudioCardSection(
      title: 'Dithering Engines & Kernels',
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          for (final opt in kDitherAlgorithmCatalog) ...[
            _AlgorithmOptionTile(
              option: opt,
              selected: opt.id == activeId,
              compact: compact,
              onTap: () => unawaited(controller.setAlgorithm(opt.id)),
            ),
            if (opt != kDitherAlgorithmCatalog.last) const SizedBox(height: 8),
          ],
        ],
      ),
    );
  }
}

class _AlgorithmOptionTile extends StatelessWidget {
  const _AlgorithmOptionTile({
    required this.option,
    required this.selected,
    required this.compact,
    required this.onTap,
  });

  final DitherAlgorithmOption option;
  final bool selected;
  final bool compact;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    return Material(
      color: selected ? StudioColors.terracottaSoft : StudioColors.surfaceCard,
      borderRadius: BorderRadius.circular(10),
      child: InkWell(
        key: ValueKey('loupe_algorithm_${option.id}'),
        borderRadius: BorderRadius.circular(10),
        onTap: onTap,
        child: Container(
          padding: EdgeInsets.symmetric(
            horizontal: 12,
            vertical: compact ? 8 : 10,
          ),
          decoration: BoxDecoration(
            borderRadius: BorderRadius.circular(10),
            border: Border.all(
              color: selected ? StudioColors.terracotta : StudioColors.hairline,
              width: selected ? 1.5 : 1.0,
            ),
          ),
          child: Row(
            children: [
              Expanded(
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Text(
                      option.title,
                      style: TextStyle(
                        fontSize: 13,
                        fontWeight: FontWeight.w600,
                        color: selected
                            ? StudioColors.terracotta
                            : StudioColors.charcoal,
                      ),
                    ),
                    const SizedBox(height: 2),
                    Text(
                      option.description,
                      style: const TextStyle(
                        fontSize: 11.5,
                        color: StudioColors.mutedInk,
                      ),
                    ),
                  ],
                ),
              ),
              if (selected) ...[
                const SizedBox(width: 8),
                const Icon(
                  Icons.check_circle_rounded,
                  size: 18,
                  color: StudioColors.terracotta,
                ),
              ],
            ],
          ),
        ),
      ),
    );
  }
}
