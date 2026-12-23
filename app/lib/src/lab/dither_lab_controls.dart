// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:flutter/material.dart';

import '../rust/lab.dart' as frb_lab;
import '../theme/studio_theme.dart';
import '../widgets/studio_primitives.dart';
import 'dither_lab_controller.dart';

/// Panel selector card populated from [DeviceRegistry] via [DitherLabController].
class DitherLabPanelSelector extends StatelessWidget {
  const DitherLabPanelSelector({super.key, required this.controller});

  final DitherLabController controller;

  @override
  Widget build(BuildContext context) {
    final panels = controller.panels;
    final selected = controller.selectedPanel;

    return StudioCardSection(
      title: 'Target Panel',
      trailing: Container(
        padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 3),
        decoration: BoxDecoration(
          color: StudioColors.pillSurface,
          borderRadius: BorderRadius.circular(StudioRadii.pill),
          border: Border.all(color: StudioColors.hairline),
        ),
        child: Text(
          '${selected.width}×${selected.height} · ${colorSchemeLabel(selected.colorSchemeWire)}',
          key: const ValueKey('dither_lab_panel_summary'),
          style: const TextStyle(
            fontSize: 11,
            fontWeight: FontWeight.w600,
            color: StudioColors.charcoal,
          ),
        ),
      ),
      child: DropdownButtonFormField<String>(
        key: const ValueKey('dither_lab_panel_dropdown'),
        value: selected.id,
        isExpanded: true,
        decoration: const InputDecoration(
          contentPadding: EdgeInsets.symmetric(horizontal: 12, vertical: 10),
          border: OutlineInputBorder(),
        ),
        items: [
          for (final p in panels)
            DropdownMenuItem<String>(
              value: p.id,
              child: Text(
                '${p.name} (${p.width}×${p.height} · ${colorSchemeLabel(p.colorSchemeWire)})',
                overflow: TextOverflow.ellipsis,
                style: const TextStyle(fontSize: 13),
              ),
            ),
        ],
        onChanged: (id) {
          if (id != null) {
            unawaited(controller.selectPanel(id));
          }
        },
      ),
    );
  }
}

/// Dynamic method selector chips driven by Rust `ditherLabListMethods()` SSOT.
class DitherLabMethodSelector extends StatelessWidget {
  const DitherLabMethodSelector({super.key, required this.controller});

  final DitherLabController controller;

  @override
  Widget build(BuildContext context) {
    final methods = controller.methods;
    final selectedId = controller.methodId;
    final selectedInfo = controller.selectedMethodInfo;

    return StudioCardSection(
      title: 'Experimental Halftoning Method',
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          if (methods.isEmpty)
            const Text(
              'Loading halftoning methods…',
              style: TextStyle(fontSize: 12.5, color: StudioColors.mutedInk),
            )
          else
            Wrap(
              spacing: 8,
              runSpacing: 8,
              children: [
                for (final m in methods)
                  ChoiceChip(
                    key: ValueKey('dither_lab_method_${m.id}'),
                    label: Text(m.name),
                    selected: m.id == selectedId,
                    selectedColor: StudioColors.terracottaSoft,
                    side: BorderSide(
                      color: m.id == selectedId
                          ? StudioColors.terracotta
                          : StudioColors.hairline,
                    ),
                    onSelected: (_) => unawaited(controller.selectMethod(m.id)),
                  ),
              ],
            ),
          if (selectedInfo != null && selectedInfo.summary.isNotEmpty) ...[
            const SizedBox(height: 8),
            Text(
              selectedInfo.summary,
              key: const ValueKey('dither_lab_method_summary'),
              style: const TextStyle(
                fontSize: 12,
                color: StudioColors.mutedInk,
              ),
            ),
          ],
        ],
      ),
    );
  }
}

/// Tuning sliders and Auto Contrast pill bound directly to [frb_lab.DitherLabParams].
class DitherLabTuningCard extends StatelessWidget {
  const DitherLabTuningCard({super.key, required this.controller});

  final DitherLabController controller;

  frb_lab.DitherLabParams _copyParams(
    frb_lab.DitherLabParams p, {
    double? gamma,
    double? vibrance,
    double? sharpen,
    double? contrast,
    bool? autoContrast,
    double? edgeWeight,
    int? dbsPasses,
    int? mattePx,
  }) {
    return frb_lab.DitherLabParams(
      gamma: gamma ?? p.gamma,
      vibrance: vibrance ?? p.vibrance,
      sharpen: sharpen ?? p.sharpen,
      contrast: contrast ?? p.contrast,
      autoContrast: autoContrast ?? p.autoContrast,
      edgeWeight: edgeWeight ?? p.edgeWeight,
      dbsPasses: dbsPasses ?? p.dbsPasses,
      mattePx: mattePx ?? p.mattePx,
    );
  }

  @override
  Widget build(BuildContext context) {
    final p = controller.params;

    return StudioCardSection(
      title: 'Lab Tuning Parameters',
      trailing: TextButton(
        key: const ValueKey('dither_lab_reset_button'),
        onPressed: controller.isDefaultParams
            ? null
            : () => unawaited(controller.resetParams()),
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
              key: const ValueKey('dither_lab_auto_contrast_pill'),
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
              onSelected: (v) => unawaited(
                controller.updateParams(
                  _copyParams(p, autoContrast: v),
                  immediate: true,
                ),
              ),
            ),
          ),
          const SizedBox(height: 8),
          StudioLabeledSlider(
            key: const ValueKey('dither_lab_slider_gamma'),
            label: 'Gamma',
            valueLabel: p.gamma.toStringAsFixed(2),
            value: p.gamma.clamp(0.5, 2.0),
            min: 0.5,
            max: 2.0,
            divisions: 60,
            onChanged: (v) => unawaited(
              controller.updateParams(_copyParams(p, gamma: v)),
            ),
          ),
          const SizedBox(height: 4),
          StudioLabeledSlider(
            key: const ValueKey('dither_lab_slider_vibrance'),
            label: 'Vibrance',
            valueLabel: '${(p.vibrance * 100).round()}%',
            value: p.vibrance.clamp(0.0, 2.0),
            min: 0.0,
            max: 2.0,
            divisions: 40,
            activeTrackColor: StudioColors.crimsonAccent,
            onChanged: (v) => unawaited(
              controller.updateParams(_copyParams(p, vibrance: v)),
            ),
          ),
          const SizedBox(height: 4),
          StudioLabeledSlider(
            key: const ValueKey('dither_lab_slider_contrast'),
            label: 'Contrast',
            valueLabel: '${(p.contrast * 100).round()}%',
            value: p.contrast.clamp(0.5, 2.0),
            min: 0.5,
            max: 2.0,
            divisions: 60,
            onChanged: (v) => unawaited(
              controller.updateParams(_copyParams(p, contrast: v)),
            ),
          ),
          const SizedBox(height: 4),
          StudioLabeledSlider(
            key: const ValueKey('dither_lab_slider_sharpen'),
            label: 'Sharpen',
            valueLabel: p.sharpen.toStringAsFixed(2),
            value: p.sharpen.clamp(0.0, 2.0),
            min: 0.0,
            max: 2.0,
            divisions: 40,
            onChanged: (v) => unawaited(
              controller.updateParams(_copyParams(p, sharpen: v)),
            ),
          ),
          const SizedBox(height: 4),
          StudioLabeledSlider(
            key: const ValueKey('dither_lab_slider_edge_weight'),
            label: 'Edge Weight',
            valueLabel: p.edgeWeight.toStringAsFixed(2),
            value: p.edgeWeight.clamp(0.0, 2.0),
            min: 0.0,
            max: 2.0,
            divisions: 40,
            activeTrackColor: StudioColors.charcoal,
            onChanged: (v) => unawaited(
              controller.updateParams(_copyParams(p, edgeWeight: v)),
            ),
          ),
          const SizedBox(height: 4),
          StudioLabeledSlider(
            key: const ValueKey('dither_lab_slider_dbs_passes'),
            label: 'DBS Passes',
            valueLabel: '${p.dbsPasses}',
            value: p.dbsPasses.clamp(0, 6).toDouble(),
            min: 0,
            max: 6,
            divisions: 6,
            onChanged: (v) => unawaited(
              controller.updateParams(_copyParams(p, dbsPasses: v.round())),
            ),
          ),
          const SizedBox(height: 4),
          StudioLabeledSlider(
            key: const ValueKey('dither_lab_slider_matte'),
            label: 'Gallery Matte',
            valueLabel: '${p.mattePx} px',
            value: p.mattePx.clamp(0, 64).toDouble(),
            min: 0,
            max: 64,
            divisions: 32,
            onChanged: (v) => unawaited(
              controller.updateParams(_copyParams(p, mattePx: v.round())),
            ),
          ),
        ],
      ),
    );
  }
}
