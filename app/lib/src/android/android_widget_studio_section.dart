// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:flutter/material.dart';

import '../mock/studio_mocks.dart';
import '../theme/studio_theme.dart';
import '../widgets/mirror_rule_sheet.dart';
import '../widgets/studio_primitives.dart';
import 'android_mirror_feature.dart';
import 'mirror_rules.dart';
import 'widget_mirror_bridge.dart';

/// Android Widget Mirroring and E-Paper Rendering Controls cards.
class AndroidWidgetStudioSection extends StatelessWidget {
  const AndroidWidgetStudioSection({
    super.key,
    required this.feature,
    required this.onAddWidget,
    required this.onConfigureRule,
  });

  final AndroidMirrorFeature feature;
  final VoidCallback onAddWidget;
  final void Function(BuildContext context, MirrorRule rule) onConfigureRule;

  @override
  Widget build(BuildContext context) {
    final wm = feature.widgetMirror;
    if (wm == null) return const SizedBox.shrink();
    final mocks = feature.mocks;
    final widgetFixture = kMockMirrorFixtures.firstWhere(
      (f) => f.id == 'calendar-widget',
    );
    final boundWidgets = wm.boundWidgets;
    final dims = feature.resolveDimensions();

    return Column(
      children: [
        StudioCardSection(
          title: 'Android Widget Mirroring',
          subtitle: 'Cast home-screen widgets to your e-paper tags',
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              SwitchListTile(
                contentPadding: EdgeInsets.zero,
                title: const Text(
                  'Enable Widget Mirroring',
                  style: TextStyle(fontSize: 14, fontWeight: FontWeight.w600),
                ),
                value: mocks.widgetMirrorEnabled,
                onChanged: feature.setWidgetsEnabled,
              ),
              const SizedBox(height: 4),
              Wrap(
                spacing: 8,
                runSpacing: 8,
                crossAxisAlignment: WrapCrossAlignment.center,
                children: [
                  FilledButton.icon(
                    onPressed: onAddWidget,
                    icon: const Icon(Icons.add_box_outlined, size: 18),
                    label: const Text('Add Widget...'),
                  ),
                  Text(
                    'Target snapshot: ${dims.width}×${dims.height} px',
                    style: const TextStyle(
                      fontSize: 12,
                      color: StudioColors.mutedInk,
                    ),
                  ),
                ],
              ),
              if (boundWidgets.isNotEmpty) ...[
                const Divider(height: 16),
                for (final bound in boundWidgets) ...[
                  _BoundAndroidWidgetTile(
                    bound: bound,
                    rule: feature.ruleStore.ruleForWidget(bound.appWidgetId),
                    canSnapshot: mocks.widgetMirrorEnabled && !wm.isCapturing,
                    onSnapshot: () =>
                        unawaited(feature.snapshotAndroidWidget(bound)),
                    onRemove: () =>
                        unawaited(feature.removeBoundWidget(bound.appWidgetId)),
                    onToggleAuto: (v) =>
                        unawaited(feature.toggleWidgetAutoRule(bound, v)),
                    onConfigureRule: (rule) => onConfigureRule(context, rule),
                  ),
                  if (bound != boundWidgets.last) const Divider(height: 8),
                ],
              ],
              const Divider(height: 12),
              SwitchListTile(
                contentPadding: EdgeInsets.zero,
                title: Text(
                  widgetFixture.title,
                  style: const TextStyle(
                    fontSize: 14,
                    fontWeight: FontWeight.w600,
                  ),
                ),
                subtitle: Text(
                  '${widgetFixture.headline} · ${widgetFixture.detail}',
                  style: const TextStyle(fontSize: 12),
                ),
                value: mocks.isFixtureActive(widgetFixture.id),
                onChanged: (v) => mocks.toggleFixture(widgetFixture.id, v),
              ),
            ],
          ),
        ),
        const SizedBox(height: 12),
        _MirrorRenderingControlsCard(mocks: mocks),
      ],
    );
  }
}

class _BoundAndroidWidgetTile extends StatelessWidget {
  const _BoundAndroidWidgetTile({
    required this.bound,
    required this.rule,
    required this.canSnapshot,
    required this.onSnapshot,
    required this.onRemove,
    required this.onToggleAuto,
    required this.onConfigureRule,
  });

  final BoundAndroidWidget bound;
  final MirrorRule? rule;
  final bool canSnapshot;
  final VoidCallback onSnapshot;
  final VoidCallback onRemove;
  final ValueChanged<bool> onToggleAuto;
  final ValueChanged<MirrorRule> onConfigureRule;

  @override
  Widget build(BuildContext context) {
    final autoOn = rule?.enabled ?? false;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        ListTile(
          contentPadding: EdgeInsets.zero,
          leading: const Icon(
            Icons.widgets_outlined,
            color: StudioColors.terracotta,
          ),
          title: Text(
            bound.label,
            style: const TextStyle(fontSize: 14, fontWeight: FontWeight.w600),
          ),
          subtitle: Text(
            bound.packageName,
            style: const TextStyle(fontSize: 12),
            maxLines: 1,
            overflow: TextOverflow.ellipsis,
          ),
          trailing: Wrap(
            spacing: 4,
            children: [
              FilledButton.tonal(
                onPressed: canSnapshot ? onSnapshot : null,
                child: const Text('Snapshot'),
              ),
              IconButton(
                tooltip: 'Remove widget',
                icon: const Icon(Icons.delete_outline, size: 18),
                onPressed: onRemove,
              ),
            ],
          ),
        ),
        Row(
          children: [
            const Text(
              'Auto-update',
              style: TextStyle(fontSize: 12, color: StudioColors.mutedInk),
            ),
            Switch(value: autoOn, onChanged: onToggleAuto),
            if (rule != null && autoOn)
              ActionChip(
                avatar: const Icon(Icons.tune, size: 14),
                label: Text(
                  'Every ${formatMirrorInterval(rule!.minIntervalSeconds)}',
                  style: const TextStyle(fontSize: 11),
                ),
                onPressed: () => onConfigureRule(rule!),
              ),
          ],
        ),
      ],
    );
  }
}

class _MirrorRenderingControlsCard extends StatelessWidget {
  const _MirrorRenderingControlsCard({required this.mocks});

  final StudioMockStore mocks;

  @override
  Widget build(BuildContext context) {
    return StudioCardSection(
      title: 'Rendering Controls',
      subtitle: 'E-paper contrast & highlight tuning',
      child: Column(
        children: [
          StudioLabeledSlider(
            label: 'Contrast',
            valueLabel: '${(mocks.contrast * 100).round()}%',
            value: mocks.contrast,
            min: 0.4,
            max: 1.0,
            divisions: 12,
            onChanged: mocks.setContrast,
          ),
          StudioLabeledSlider(
            label: 'Gamma / Midtones',
            valueLabel: mocks.gamma.toStringAsFixed(2),
            value: mocks.gamma,
            min: 0.8,
            max: 1.5,
            divisions: 14,
            onChanged: mocks.setGamma,
          ),
          StudioLabeledSlider(
            label: 'Red / Color Accent Threshold',
            valueLabel: '${(mocks.redAccentThreshold * 100).round()}%',
            value: mocks.redAccentThreshold,
            min: 0.2,
            max: 1.0,
            divisions: 16,
            activeTrackColor: StudioColors.crimsonAccent,
            onChanged: mocks.setRedAccentThreshold,
          ),
        ],
      ),
    );
  }
}
