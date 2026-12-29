// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';
import '../widgets/mirror_rule_sheet.dart';
import '../widgets/studio_primitives.dart';
import 'mirror_rules.dart';

/// Card showing the active draft mirror preview with Open in Studio / Clear
/// actions.
class InlineMirrorPreviewCard extends StatelessWidget {
  const InlineMirrorPreviewCard({
    super.key,
    required this.png,
    required this.previewId,
    required this.label,
    required this.width,
    required this.height,
    required this.onOpenInStudio,
    required this.onClear,
  });

  final Uint8List png;
  final String previewId;
  final String? label;
  final int width;
  final int height;
  final Future<void> Function(Uint8List png, String id) onOpenInStudio;
  final VoidCallback onClear;

  @override
  Widget build(BuildContext context) {
    return Padding(
      padding: const EdgeInsets.only(bottom: 12),
      child: StudioCardSection(
        title: label ?? 'Live Preview',
        subtitle: width > 0 && height > 0
            ? 'Rendered at $width×$height px'
            : 'Draft preview',
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            ClipRRect(
              borderRadius: BorderRadius.circular(10),
              child: Container(
                decoration: BoxDecoration(
                  color: Colors.white,
                  border: Border.all(color: StudioColors.hairline),
                  borderRadius: BorderRadius.circular(10),
                ),
                child: Image.memory(
                  png,
                  fit: BoxFit.contain,
                  height: 180,
                  cacheWidth: 600,
                  gaplessPlayback: true,
                ),
              ),
            ),
            const SizedBox(height: 10),
            Row(
              children: [
                Expanded(
                  child: FilledButton.icon(
                    onPressed: () => unawaited(onOpenInStudio(png, previewId)),
                    icon: const Icon(Icons.send_outlined, size: 18),
                    label: const Text('Open in Studio'),
                  ),
                ),
                const SizedBox(width: 8),
                OutlinedButton(
                  onPressed: onClear,
                  child: const Text('Clear'),
                ),
              ],
            ),
          ],
        ),
      ),
    );
  }
}

/// Card listing persisted auto-mirror rules and the background sync status bar.
class SavedMirrorRulesCard extends StatelessWidget {
  const SavedMirrorRulesCard({
    super.key,
    required this.rules,
    required this.backgroundStatus,
    required this.onConfigureRule,
    required this.onToggleRule,
    required this.onDeleteRule,
    required this.onRunBackgroundNow,
  });

  final List<MirrorRule> rules;
  final Map<String, Object?> backgroundStatus;
  final ValueChanged<MirrorRule> onConfigureRule;
  final void Function(String ruleId, bool enabled) onToggleRule;
  final ValueChanged<String> onDeleteRule;
  final VoidCallback onRunBackgroundNow;

  @override
  Widget build(BuildContext context) {
    if (rules.isEmpty) return const SizedBox.shrink();
    return Padding(
      padding: const EdgeInsets.only(bottom: 12),
      child: StudioCardSection(
        title: 'Auto-Mirror Rules',
        subtitle: 'Runs automatically in the background',
        child: Column(
          children: [
            for (final rule in rules) ...[
              _SavedMirrorRuleRow(
                rule: rule,
                onConfigure: () => onConfigureRule(rule),
                onToggle: (v) => onToggleRule(rule.id, v),
                onDelete: () => onDeleteRule(rule.id),
              ),
              if (rule != rules.last) const Divider(height: 12),
            ],
            const Divider(height: 16),
            _BackgroundSyncStatusRow(
              backgroundStatus: backgroundStatus,
              onRunNow: onRunBackgroundNow,
            ),
          ],
        ),
      ),
    );
  }
}

class _SavedMirrorRuleRow extends StatelessWidget {
  const _SavedMirrorRuleRow({
    required this.rule,
    required this.onConfigure,
    required this.onToggle,
    required this.onDelete,
  });

  final MirrorRule rule;
  final VoidCallback onConfigure;
  final ValueChanged<bool> onToggle;
  final VoidCallback onDelete;

  String _friendlySummary(MirrorRule rule) {
    final count = rule.targetDeviceKeys.length;
    final targetLabel = count == 0
        ? 'no displays yet'
        : (count == 1 ? '1 display' : '$count displays');
    final interval = formatMirrorInterval(rule.minIntervalSeconds);
    return switch (rule.kind) {
      MirrorRuleKind.notification =>
        'When ${rule.label} notifies → $targetLabel (cooldown $interval)',
      MirrorRuleKind.layout =>
        'Auto-update ${rule.label} on $targetLabel every $interval',
      MirrorRuleKind.widget =>
        'Auto-update ${rule.label} on $targetLabel every $interval',
    };
  }

  @override
  Widget build(BuildContext context) {
    return Row(
      children: [
        Icon(
          switch (rule.kind) {
            MirrorRuleKind.notification => Icons.notifications_active_outlined,
            MirrorRuleKind.layout => Icons.dashboard_outlined,
            MirrorRuleKind.widget => Icons.widgets_outlined,
          },
          size: 18,
          color: rule.enabled ? StudioColors.terracotta : StudioColors.mutedInk,
        ),
        const SizedBox(width: 8),
        Expanded(
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(
                rule.label,
                style: const TextStyle(
                  fontSize: 13,
                  fontWeight: FontWeight.w600,
                  color: StudioColors.charcoal,
                ),
              ),
              Text(
                _friendlySummary(rule),
                style: const TextStyle(
                  fontSize: 11.5,
                  color: StudioColors.mutedInk,
                ),
              ),
            ],
          ),
        ),
        IconButton(
          tooltip: 'Configure rule',
          icon: const Icon(Icons.tune, size: 18),
          onPressed: onConfigure,
        ),
        Switch(value: rule.enabled, onChanged: onToggle),
        IconButton(
          tooltip: 'Delete rule',
          icon: const Icon(Icons.close, size: 16),
          onPressed: onDelete,
        ),
      ],
    );
  }
}

class _BackgroundSyncStatusRow extends StatelessWidget {
  const _BackgroundSyncStatusRow({
    required this.backgroundStatus,
    required this.onRunNow,
  });

  final Map<String, Object?> backgroundStatus;
  final VoidCallback onRunNow;

  @override
  Widget build(BuildContext context) {
    final active = backgroundStatus['periodicScheduled'] == true;
    final statusLabel = active
        ? 'Screen-off background sync active · ${backgroundStatus['lastStatus'] ?? 'idle'}'
        : 'Screen-off background sync idle';

    return Row(
      children: [
        const Icon(Icons.bolt_outlined, size: 16, color: StudioColors.mutedInk),
        const SizedBox(width: 6),
        Expanded(
          child: Text(
            statusLabel,
            style: const TextStyle(fontSize: 11, color: StudioColors.mutedInk),
          ),
        ),
        TextButton(
          onPressed: onRunNow,
          child: const Text('Run Now', style: TextStyle(fontSize: 11)),
        ),
      ],
    );
  }
}
