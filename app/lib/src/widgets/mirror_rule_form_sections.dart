// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';

import '../android/mirror_rules.dart';
import '../theme/studio_theme.dart';
import 'mirror_rule_config_controller.dart';
import 'watch_region_picker.dart';

/// Header bar for `MirrorRuleConfigSheet`.
class MirrorRuleSheetHeader extends StatelessWidget {
  const MirrorRuleSheetHeader({
    super.key,
    required this.title,
    required this.onClose,
  });

  final String title;
  final VoidCallback onClose;

  @override
  Widget build(BuildContext context) {
    return Padding(
      padding: const EdgeInsets.fromLTRB(20, 14, 12, 8),
      child: Row(
        children: [
          Expanded(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Text(
                  title,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: const TextStyle(
                    fontSize: 16,
                    fontWeight: FontWeight.w700,
                  ),
                ),
                const Text(
                  'Choose which displays update and how often',
                  style: TextStyle(fontSize: 12, color: StudioColors.mutedInk),
                ),
              ],
            ),
          ),
          IconButton(
            tooltip: 'Close',
            icon: const Icon(Icons.close),
            onPressed: onClose,
          ),
        ],
      ),
    );
  }
}

/// Target display multi-select chips section.
class MirrorRuleTargetsSection extends StatelessWidget {
  const MirrorRuleTargetsSection({
    super.key,
    required this.targets,
    required this.selectedTargets,
    required this.onToggle,
  });

  final List<MirrorRuleTargetOption> targets;
  final Set<String> selectedTargets;
  final void Function(String deviceKey, bool checked) onToggle;

  @override
  Widget build(BuildContext context) {
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        const _SectionLabel('Show on Displays'),
        const SizedBox(height: 6),
        if (targets.isEmpty)
          const Text(
            'No e-paper tags discovered yet.',
            style: TextStyle(fontSize: 12, color: StudioColors.mutedInk),
          )
        else
          Wrap(
            spacing: 8,
            runSpacing: 6,
            children: [
              for (final t in targets)
                FilterChip(
                  label: Text(
                    t.friendlyName,
                    style: const TextStyle(fontSize: 12),
                  ),
                  selected: selectedTargets.contains(t.deviceKey),
                  onSelected: (checked) => onToggle(t.deviceKey, checked),
                ),
            ],
          ),
      ],
    );
  }
}

/// Update trigger mode + interactive watch region picker section.
class MirrorRuleTriggerSection extends StatelessWidget {
  const MirrorRuleTriggerSection({
    super.key,
    required this.controller,
    required this.previewAspectRatio,
  });

  final MirrorRuleConfigController controller;
  final double previewAspectRatio;

  @override
  Widget build(BuildContext context) {
    final region = controller.watchRegion;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        const _SectionLabel('Update Trigger'),
        const SizedBox(height: 6),
        Wrap(
          spacing: 8,
          runSpacing: 6,
          children: [
            ChoiceChip(
              label: const Text('Any change', style: TextStyle(fontSize: 12)),
              selected: region == null,
              onSelected: (_) => controller.clearWatchRegion(),
            ),
            ChoiceChip(
              label: const Text(
                'Watch region (Header / Box)',
                style: TextStyle(fontSize: 12),
              ),
              selected: region != null,
              onSelected: (_) => controller.enableWatchRegion(),
            ),
          ],
        ),
        if (region != null) ...[
          const SizedBox(height: 10),
          _WatchRegionPresetBar(onSelect: controller.setWatchRegion),
          const SizedBox(height: 8),
          WatchRegionPicker(
            region: region,
            previewState: controller.previewState,
            aspectRatio: previewAspectRatio,
            onChanged: controller.setWatchRegion,
          ),
          const SizedBox(height: 4),
          const Text(
            'Use the sliders or drag the box to select any rectangle. Updates fire immediately when pixels inside this box change, ignoring scrolling outside.',
            style: TextStyle(fontSize: 11, color: StudioColors.mutedInk),
          ),
        ],
      ],
    );
  }
}

class _WatchRegionPresetBar extends StatelessWidget {
  const _WatchRegionPresetBar({required this.onSelect});

  final ValueChanged<WatchRegion> onSelect;

  @override
  Widget build(BuildContext context) {
    return Wrap(
      spacing: 6,
      runSpacing: 4,
      children: [
        ActionChip(
          label: const Text(
            'Top half (Header)',
            style: TextStyle(fontSize: 11),
          ),
          visualDensity: VisualDensity.compact,
          onPressed: () => onSelect(WatchRegion.topHalf),
        ),
        ActionChip(
          label: const Text('Top third', style: TextStyle(fontSize: 11)),
          visualDensity: VisualDensity.compact,
          onPressed: () => onSelect(WatchRegion.topThird),
        ),
        ActionChip(
          label: const Text('Bottom half', style: TextStyle(fontSize: 11)),
          visualDensity: VisualDensity.compact,
          onPressed: () => onSelect(
            const WatchRegion(left: 0.0, top: 0.5, right: 1.0, bottom: 1.0),
          ),
        ),
        ActionChip(
          label: const Text('Full', style: TextStyle(fontSize: 11)),
          visualDensity: VisualDensity.compact,
          onPressed: () => onSelect(
            const WatchRegion(left: 0.0, top: 0.0, right: 1.0, bottom: 1.0),
          ),
        ),
      ],
    );
  }
}

/// Minimum refresh interval choice chips section.
class MirrorRuleIntervalChoiceSection extends StatelessWidget {
  const MirrorRuleIntervalChoiceSection({
    super.key,
    required this.title,
    required this.subtitle,
    required this.options,
    required this.selected,
    required this.onSelect,
  });

  final String title;
  final String subtitle;
  final List<int> options;
  final int selected;
  final ValueChanged<int> onSelect;

  @override
  Widget build(BuildContext context) {
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        _SectionLabel(title),
        const SizedBox(height: 4),
        Text(
          subtitle,
          style: const TextStyle(fontSize: 11, color: StudioColors.mutedInk),
        ),
        const SizedBox(height: 6),
        Wrap(
          spacing: 6,
          runSpacing: 6,
          children: [
            for (final sec in options)
              ChoiceChip(
                label: Text(
                  formatMirrorInterval(sec),
                  style: const TextStyle(fontSize: 12),
                ),
                selected: selected == sec,
                onSelected: (_) => onSelect(sec),
              ),
          ],
        ),
      ],
    );
  }
}

/// Max-age heartbeat choice chips section.
class MirrorRuleHeartbeatChoiceSection extends StatelessWidget {
  const MirrorRuleHeartbeatChoiceSection({
    super.key,
    required this.options,
    required this.selected,
    required this.onSelect,
  });

  final List<int?> options;
  final int? selected;
  final ValueChanged<int?> onSelect;

  @override
  Widget build(BuildContext context) {
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        const _SectionLabel('Max-Age Heartbeat'),
        const SizedBox(height: 4),
        const Text(
          'Optionally refresh the full card even if the watched region stays steady.',
          style: TextStyle(fontSize: 11, color: StudioColors.mutedInk),
        ),
        const SizedBox(height: 6),
        Wrap(
          spacing: 6,
          runSpacing: 6,
          children: [
            for (final sec in options)
              ChoiceChip(
                label: Text(
                  sec == null ? 'Off' : formatMirrorInterval(sec),
                  style: const TextStyle(fontSize: 12),
                ),
                selected: selected == sec,
                onSelected: (_) => onSelect(sec),
              ),
          ],
        ),
      ],
    );
  }
}

/// E-Paper refresh mode and full-refresh-every-N choice chips section.
class MirrorRuleRefreshStyleSection extends StatelessWidget {
  const MirrorRuleRefreshStyleSection({
    super.key,
    required this.refreshModes,
    required this.fullEveryOptions,
    required this.refreshMode,
    required this.fullRefreshEvery,
    required this.onSelectMode,
    required this.onSelectFullEvery,
  });

  final List<String> refreshModes;
  final List<int> fullEveryOptions;
  final String refreshMode;
  final int fullRefreshEvery;
  final ValueChanged<String> onSelectMode;
  final ValueChanged<int> onSelectFullEvery;

  @override
  Widget build(BuildContext context) {
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        const _SectionLabel('E-Paper Refresh Style'),
        const SizedBox(height: 6),
        Wrap(
          spacing: 6,
          runSpacing: 6,
          children: [
            for (final mode in refreshModes)
              ChoiceChip(
                label: Text(
                  mode[0].toUpperCase() + mode.substring(1),
                  style: const TextStyle(fontSize: 12),
                ),
                selected: refreshMode == mode,
                onSelected: (_) => onSelectMode(mode),
              ),
          ],
        ),
        if (refreshMode != 'full') ...[
          const SizedBox(height: 10),
          const Text(
            'Full refresh every N updates (clears ghosting)',
            style: TextStyle(fontSize: 11, color: StudioColors.mutedInk),
          ),
          const SizedBox(height: 6),
          Wrap(
            spacing: 6,
            runSpacing: 6,
            children: [
              for (final n in fullEveryOptions)
                ChoiceChip(
                  label: Text(
                    n == 0 ? 'Off' : 'Every $n',
                    style: const TextStyle(fontSize: 11),
                  ),
                  selected: fullRefreshEvery == n,
                  onSelected: (_) => onSelectFullEvery(n),
                ),
            ],
          ),
        ],
      ],
    );
  }
}

class _SectionLabel extends StatelessWidget {
  const _SectionLabel(this.text);

  final String text;

  @override
  Widget build(BuildContext context) {
    return Text(
      text,
      style: const TextStyle(
        fontSize: 12,
        fontWeight: FontWeight.w700,
        color: StudioColors.charcoal,
      ),
    );
  }
}
