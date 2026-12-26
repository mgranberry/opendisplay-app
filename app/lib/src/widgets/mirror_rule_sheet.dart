// ignore_for_file: deprecated_member_use
import 'dart:typed_data';

import 'package:flutter/material.dart';

import '../android/mirror_rules.dart';
import '../theme/studio_theme.dart';
import 'mirror_rule_config_controller.dart';
import 'watch_region_picker.dart';

export 'mirror_rule_config_controller.dart';

@immutable
class MirrorRuleTargetOption {
  const MirrorRuleTargetOption({
    required this.deviceKey,
    required this.friendlyName,
  });

  final String deviceKey;
  final String friendlyName;
}

String formatMirrorInterval(int seconds) {
  if (seconds >= 3600 && seconds % 3600 == 0) {
    return '${seconds ~/ 3600}h';
  }
  final mins = seconds ~/ 60;
  return mins >= 1 ? '${mins}m' : '${seconds}s';
}

String formatMirrorLastSent(int? lastSentAtMs, {int? nowMs}) {
  if (lastSentAtMs == null) return 'Not sent yet';
  final now = nowMs ?? DateTime.now().millisecondsSinceEpoch;
  final deltaSec = ((now - lastSentAtMs) / 1000).floor().clamp(0, 86400 * 30);
  if (deltaSec < 60) return 'Sent ${deltaSec}s ago';
  final mins = deltaSec ~/ 60;
  if (mins < 60) return 'Sent ${mins}m ago';
  return 'Sent ${mins ~/ 60}h ago';
}

String formatRuleStatusLine(MirrorRule rule, {int? nowMs}) {
  final parts = <String>[
    rule.watchRegion != null
        ? 'Watch region'
        : (rule.onlyOnUpdate ? 'On change' : 'Always'),
    'Min ${formatMirrorInterval(rule.minIntervalSeconds)}',
    if (rule.maxIntervalSeconds != null)
      'Heartbeat ${formatMirrorInterval(rule.maxIntervalSeconds!)}',
    rule.refreshMode != 'full' && rule.fullRefreshEvery > 0
        ? '${rule.refreshMode} (full/${rule.fullRefreshEvery})'
        : rule.refreshMode,
    formatMirrorLastSent(rule.lastSentAtMs, nowMs: nowMs),
  ];
  return parts.join(' · ');
}

/// Shows the modal configuration sheet for a [MirrorRule] and returns the
/// updated rule if the user tapped Save, or `null` if cancelled.
Future<MirrorRule?> showMirrorRuleConfigSheet({
  required BuildContext context,
  required MirrorRule rule,
  required List<MirrorRuleTargetOption> targets,
  Uint8List? previewPng,
  Future<Uint8List?> Function()? loadPreview,
  double previewAspectRatio = 800 / 480,
}) {
  return showModalBottomSheet<MirrorRule>(
    context: context,
    isScrollControlled: true,
    useSafeArea: true,
    backgroundColor: StudioColors.surfaceCard,
    shape: const RoundedRectangleBorder(
      borderRadius: BorderRadius.vertical(top: Radius.circular(20)),
    ),
    builder: (ctx) => MirrorRuleConfigSheet(
      rule: rule,
      targets: targets,
      previewPng: previewPng,
      loadPreview: loadPreview,
      previewAspectRatio: previewAspectRatio,
    ),
  );
}

class MirrorRuleConfigSheet extends StatefulWidget {
  const MirrorRuleConfigSheet({
    super.key,
    required this.rule,
    required this.targets,
    this.previewPng,
    this.loadPreview,
    this.previewAspectRatio = 800 / 480,
  });

  final MirrorRule rule;
  final List<MirrorRuleTargetOption> targets;
  final Uint8List? previewPng;
  final Future<Uint8List?> Function()? loadPreview;
  final double previewAspectRatio;

  @override
  State<MirrorRuleConfigSheet> createState() => _MirrorRuleConfigSheetState();
}

class _MirrorRuleConfigSheetState extends State<MirrorRuleConfigSheet> {
  late final MirrorRuleConfigController _controller;

  static const _minOptions = [30, 60, 120, 300, 900, 1800];
  static const _heartbeatOptions = <int?>[null, 300, 900, 1800, 3600];
  static const _refreshModes = ['full', 'fast', 'partial'];
  static const _fullEveryOptions = [0, 5, 10, 20];

  @override
  void initState() {
    super.initState();
    _controller = MirrorRuleConfigController(
      initialRule: widget.rule,
      initialPreviewPng: widget.previewPng,
      loadPreview: widget.loadPreview,
    );
  }

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }

  void _save() {
    Navigator.of(context).pop(_controller.buildUpdatedRule());
  }

  @override
  Widget build(BuildContext context) {
    final maxH = MediaQuery.sizeOf(context).height * 0.88;
    return ListenableBuilder(
      listenable: _controller,
      builder: (context, _) {
        final selected = _controller.selectedTargets;
        final knownTargets = <MirrorRuleTargetOption>[
          ...widget.targets,
          for (final key in selected)
            if (!widget.targets.any((t) => t.deviceKey == key))
              MirrorRuleTargetOption(deviceKey: key, friendlyName: key),
        ];

        return ConstrainedBox(
          constraints: BoxConstraints(maxHeight: maxH),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              _SheetHeader(
                title: widget.rule.label,
                onClose: () => Navigator.of(context).pop(),
              ),
              const Divider(height: 1),
              Flexible(
                child: SingleChildScrollView(
                  padding: const EdgeInsets.fromLTRB(20, 14, 20, 16),
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      _TargetsSection(
                        targets: knownTargets,
                        selectedTargets: selected,
                        onToggle: _controller.toggleTarget,
                      ),
                      const SizedBox(height: 16),
                      _TriggerSection(
                        controller: _controller,
                        previewAspectRatio: widget.previewAspectRatio,
                      ),
                      const SizedBox(height: 16),
                      _IntervalChoiceSection(
                        title: 'Minimum Refresh Interval',
                        subtitle:
                            'Coalesces rapid updates and sends the latest frame once this cooldown elapses.',
                        options: _minOptions,
                        selected: _controller.minIntervalSeconds,
                        onSelect: _controller.setMinIntervalSeconds,
                      ),
                      const SizedBox(height: 16),
                      _HeartbeatChoiceSection(
                        options: _heartbeatOptions,
                        selected: _controller.maxIntervalSeconds,
                        onSelect: _controller.setMaxIntervalSeconds,
                      ),
                      const SizedBox(height: 16),
                      _RefreshStyleSection(
                        refreshModes: _refreshModes,
                        fullEveryOptions: _fullEveryOptions,
                        refreshMode: _controller.refreshMode,
                        fullRefreshEvery: _controller.fullRefreshEvery,
                        onSelectMode: _controller.setRefreshMode,
                        onSelectFullEvery: _controller.setFullRefreshEvery,
                      ),
                    ],
                  ),
                ),
              ),
              const Divider(height: 1),
              Padding(
                padding: const EdgeInsets.fromLTRB(20, 10, 20, 14),
                child: Row(
                  children: [
                    Expanded(
                      child: FilledButton(
                        onPressed: _save,
                        child: const Text('Save Rule'),
                      ),
                    ),
                  ],
                ),
              ),
            ],
          ),
        );
      },
    );
  }
}

class _SheetHeader extends StatelessWidget {
  const _SheetHeader({required this.title, required this.onClose});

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
                  'Auto-mirror schedule & change detection',
                  style: TextStyle(
                    fontSize: 12,
                    color: StudioColors.mutedInk,
                  ),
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

class _TargetsSection extends StatelessWidget {
  const _TargetsSection({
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
        const _SectionLabel('Target Displays'),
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

class _TriggerSection extends StatelessWidget {
  const _TriggerSection({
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
          Wrap(
            spacing: 6,
            runSpacing: 4,
            children: [
              ActionChip(
                label: const Text(
                  'Top half (Header)',
                  style: TextStyle(fontSize: 11),
                ),
                visualDensity: VisualDensity.compact,
                onPressed: () =>
                    controller.setWatchRegion(WatchRegion.topHalf),
              ),
              ActionChip(
                label: const Text('Top third', style: TextStyle(fontSize: 11)),
                visualDensity: VisualDensity.compact,
                onPressed: () =>
                    controller.setWatchRegion(WatchRegion.topThird),
              ),
              ActionChip(
                label: const Text(
                  'Bottom half',
                  style: TextStyle(fontSize: 11),
                ),
                visualDensity: VisualDensity.compact,
                onPressed: () => controller.setWatchRegion(
                  const WatchRegion(
                    left: 0.0,
                    top: 0.5,
                    right: 1.0,
                    bottom: 1.0,
                  ),
                ),
              ),
              ActionChip(
                label: const Text('Full', style: TextStyle(fontSize: 11)),
                visualDensity: VisualDensity.compact,
                onPressed: () => controller.setWatchRegion(
                  const WatchRegion(
                    left: 0.0,
                    top: 0.0,
                    right: 1.0,
                    bottom: 1.0,
                  ),
                ),
              ),
            ],
          ),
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

class _IntervalChoiceSection extends StatelessWidget {
  const _IntervalChoiceSection({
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

class _HeartbeatChoiceSection extends StatelessWidget {
  const _HeartbeatChoiceSection({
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

class _RefreshStyleSection extends StatelessWidget {
  const _RefreshStyleSection({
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
