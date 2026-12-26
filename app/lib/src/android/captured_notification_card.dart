// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';

import '../mock/studio_mocks.dart';
import '../theme/studio_theme.dart';
import '../widgets/mirror_rule_sheet.dart';
import '../widgets/studio_primitives.dart';
import 'android_mirror_feature.dart';
import 'mirror_rules.dart';
import 'notification_mirror_bridge.dart';

/// Android Notification Mirror settings card plus live captured notification
/// preview list.
class AndroidNotificationMirrorSection extends StatelessWidget {
  const AndroidNotificationMirrorSection({
    super.key,
    required this.feature,
    required this.onConfigureRule,
  });

  final AndroidMirrorFeature feature;
  final Future<void> Function(
    BuildContext context,
    MirrorRule rule, {
    Uint8List? previewPng,
  })
  onConfigureRule;

  @override
  Widget build(BuildContext context) {
    final notif = feature.notificationMirror;
    if (notif == null) return const SizedBox.shrink();
    final captured = feature.dedupedCapturedNotifications();
    final mocks = feature.mocks;

    return Column(
      children: [
        StudioCardSection(
          title: 'Mirror Notifications',
          subtitle: 'Show incoming phone alerts on your selected tag',
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              SwitchListTile(
                contentPadding: EdgeInsets.zero,
                title: const Text(
                  'Enable Notification Mirror',
                  style: TextStyle(fontSize: 14, fontWeight: FontWeight.w500),
                ),
                value: mocks.mirrorNotificationsEnabled,
                onChanged: feature.setNotificationsEnabled,
              ),
              const SizedBox(height: 4),
              _NotificationAccessRow(
                notif: notif,
                enabled: mocks.mirrorNotificationsEnabled,
                capturedCount: captured.length,
                onClear: () {
                  feature.clearMirrorPreview(onlyNotification: true);
                  unawaited(notif.clear());
                },
              ),
              const SizedBox(height: 8),
              const Text(
                'Privacy Filter',
                style: TextStyle(
                  fontSize: 12,
                  fontWeight: FontWeight.w600,
                  color: StudioColors.mutedInk,
                ),
              ),
              const SizedBox(height: 6),
              StudioSegmentedPill<MirrorPrivacyFilter>(
                options: const [
                  (value: MirrorPrivacyFilter.full, label: 'Show full alert'),
                  (value: MirrorPrivacyFilter.sender, label: 'Sender only'),
                  (value: MirrorPrivacyFilter.icon, label: 'App icon only'),
                ],
                selected: mocks.privacyFilter,
                onChanged: feature.setPrivacyFilter,
              ),
            ],
          ),
        ),
        if (notif.accessEnabled && mocks.mirrorNotificationsEnabled) ...[
          const SizedBox(height: 12),
          StudioCardSection(
            title: 'Live Captured Notifications',
            subtitle: 'Live e-paper previews · toggle to auto-send updates',
            child: captured.isEmpty
                ? const Padding(
                    padding: EdgeInsets.symmetric(vertical: 8),
                    child: Text(
                      'No notifications captured yet. Post a notification and tap refresh.',
                      style: TextStyle(
                        fontSize: 12,
                        color: StudioColors.mutedInk,
                      ),
                    ),
                  )
                : Column(
                    children: [
                      for (final item in captured) ...[
                        CapturedNotificationCard(
                          feature: feature,
                          item: item,
                          onConfigureRule: onConfigureRule,
                        ),
                        if (item != captured.last) const SizedBox(height: 10),
                      ],
                    ],
                  ),
          ),
        ],
      ],
    );
  }
}

class _NotificationAccessRow extends StatelessWidget {
  const _NotificationAccessRow({
    required this.notif,
    required this.enabled,
    required this.capturedCount,
    required this.onClear,
  });

  final NotificationMirrorController notif;
  final bool enabled;
  final int capturedCount;
  final VoidCallback onClear;

  @override
  Widget build(BuildContext context) {
    return Row(
      children: [
        Icon(
          notif.accessEnabled
              ? Icons.verified_user_outlined
              : Icons.lock_open_outlined,
          size: 18,
          color: notif.accessEnabled
              ? StudioColors.terracotta
              : StudioColors.mutedInk,
        ),
        const SizedBox(width: 8),
        Expanded(
          child: Text(
            notif.accessEnabled
                ? 'Notification access granted ($capturedCount captured)'
                : 'Notification access required to capture live alerts',
            style: const TextStyle(fontSize: 12),
          ),
        ),
        if (notif.accessEnabled && enabled) ...[
          IconButton(
            tooltip: 'Refresh notifications',
            icon: const Icon(Icons.refresh, size: 18),
            onPressed: () => unawaited(notif.refresh()),
          ),
          if (capturedCount > 0)
            IconButton(
              tooltip: 'Clear captured notifications',
              icon: const Icon(Icons.clear_all, size: 18),
              onPressed: onClear,
            ),
        ] else
          OutlinedButton(
            onPressed: () => unawaited(notif.openAccessSettings()),
            child: const Text('Grant Access'),
          ),
      ],
    );
  }
}

/// Card rendering a captured Android notification with live preview, auto-mirror
/// toggle, and configure/send actions.
class CapturedNotificationCard extends StatelessWidget {
  const CapturedNotificationCard({
    super.key,
    required this.feature,
    required this.item,
    required this.onConfigureRule,
  });

  final AndroidMirrorFeature feature;
  final CapturedNotification item;
  final Future<void> Function(
    BuildContext context,
    MirrorRule rule, {
    Uint8List? previewPng,
  })
  onConfigureRule;

  @override
  Widget build(BuildContext context) {
    feature.ensureNotifCardPreview(item);
    final previewPng = feature.cachedNotifPreview(item);
    final dims = feature.resolveDimensions();
    final aspect = (dims.width / dims.height.clamp(1, 10000)).clamp(0.6, 2.6);
    final rule = feature.ruleStore.ruleForNotification(item.packageName);
    final autoOn = rule?.enabled ?? false;

    return Container(
      padding: const EdgeInsets.all(10),
      decoration: BoxDecoration(
        color: StudioColors.canvas,
        borderRadius: BorderRadius.circular(12),
        border: Border.all(
          color: autoOn
              ? StudioColors.terracotta.withValues(alpha: 0.65)
              : StudioColors.hairline,
          width: autoOn ? 1.5 : 1,
        ),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Row(
            children: [
              Expanded(
                child: Text(
                  item.appLabel,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: const TextStyle(
                    fontSize: 13,
                    fontWeight: FontWeight.w600,
                  ),
                ),
              ),
              const Text(
                'Auto',
                style: TextStyle(fontSize: 11, color: StudioColors.mutedInk),
              ),
              Switch(
                value: autoOn,
                onChanged: (v) =>
                    unawaited(feature.toggleNotificationAutoRule(item, v)),
              ),
            ],
          ),
          const SizedBox(height: 4),
          GestureDetector(
            onTap: () => unawaited(feature.previewCapturedNotification(item)),
            child: _NotificationPreviewFrame(
              aspectRatio: aspect,
              previewPng: previewPng,
            ),
          ),
          const SizedBox(height: 6),
          _NotificationCardFooter(
            rule: rule,
            autoOn: autoOn,
            onConfigure: rule == null
                ? null
                : () => unawaited(
                    onConfigureRule(context, rule, previewPng: previewPng),
                  ),
            onSend: () => unawaited(feature.previewCapturedNotification(item)),
          ),
        ],
      ),
    );
  }
}

class _NotificationPreviewFrame extends StatelessWidget {
  const _NotificationPreviewFrame({
    required this.aspectRatio,
    required this.previewPng,
  });

  final double aspectRatio;
  final Uint8List? previewPng;

  @override
  Widget build(BuildContext context) {
    final png = previewPng;
    return Container(
      padding: const EdgeInsets.all(6),
      decoration: BoxDecoration(
        color: const Color(0xFF1F1D1B),
        borderRadius: BorderRadius.circular(10),
      ),
      child: AspectRatio(
        aspectRatio: aspectRatio,
        child: ClipRRect(
          borderRadius: BorderRadius.circular(4),
          child: Container(
            color: Colors.white,
            child: png != null
                ? Image.memory(
                    png,
                    fit: BoxFit.contain,
                    gaplessPlayback: true,
                  )
                : const Center(
                    child: Icon(
                      Icons.notifications_outlined,
                      size: 22,
                      color: StudioColors.mutedInk,
                    ),
                  ),
          ),
        ),
      ),
    );
  }
}

class _NotificationCardFooter extends StatelessWidget {
  const _NotificationCardFooter({
    required this.rule,
    required this.autoOn,
    required this.onConfigure,
    required this.onSend,
  });

  final MirrorRule? rule;
  final bool autoOn;
  final VoidCallback? onConfigure;
  final VoidCallback onSend;

  @override
  Widget build(BuildContext context) {
    if (rule != null && autoOn) {
      return Row(
        children: [
          Expanded(
            child: Text(
              '${rule!.targetDeviceKeys.length} tag(s) · ${formatRuleStatusLine(rule!)}',
              maxLines: 2,
              overflow: TextOverflow.ellipsis,
              style: const TextStyle(
                fontSize: 11,
                color: StudioColors.mutedInk,
              ),
            ),
          ),
          const SizedBox(width: 6),
          FilledButton.tonalIcon(
            onPressed: onConfigure,
            icon: const Icon(Icons.tune, size: 15),
            label: const Text('Configure', style: TextStyle(fontSize: 12)),
          ),
        ],
      );
    }
    return Row(
      children: [
        TextButton.icon(
          onPressed: onSend,
          icon: const Icon(Icons.send_outlined, size: 15),
          label: const Text('Send to Tag', style: TextStyle(fontSize: 12)),
        ),
      ],
    );
  }
}
