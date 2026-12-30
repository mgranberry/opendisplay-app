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
import 'widget_layout_composer.dart';

/// Android Notification Mirror settings card plus live captured notification
/// preview list.
class AndroidNotificationMirrorSection extends StatelessWidget {
  const AndroidNotificationMirrorSection({
    super.key,
    required this.feature,
    required this.onConfigureRule,
    this.onAddPieceToBoard,
  });

  final AndroidMirrorFeature feature;
  final Future<void> Function(
    BuildContext context,
    MirrorRule rule, {
    Uint8List? previewPng,
  })
  onConfigureRule;
  final Future<void> Function(
    CapturedNotification item,
    NotificationPieceKind pieceKind,
  )?
  onAddPieceToBoard;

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
          subtitle:
              'Show incoming phone notifications on your selected display',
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
                  (value: MirrorPrivacyFilter.full, label: 'Full notification'),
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
          _CapturedNotificationsTieredSection(
            feature: feature,
            captured: captured,
            onConfigureRule: onConfigureRule,
            onAddPieceToBoard: onAddPieceToBoard,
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
                : 'Notification access required to capture live notifications',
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

class _CapturedNotificationsTieredSection extends StatelessWidget {
  const _CapturedNotificationsTieredSection({
    required this.feature,
    required this.captured,
    required this.onConfigureRule,
    this.onAddPieceToBoard,
  });

  final AndroidMirrorFeature feature;
  final List<CapturedNotification> captured;
  final Future<void> Function(
    BuildContext context,
    MirrorRule rule, {
    Uint8List? previewPng,
  })
  onConfigureRule;
  final Future<void> Function(
    CapturedNotification item,
    NotificationPieceKind pieceKind,
  )?
  onAddPieceToBoard;

  @override
  Widget build(BuildContext context) {
    final actionable = <CapturedNotification>[];
    final background = <CapturedNotification>[];
    for (final item in captured) {
      if (isBackgroundOrOngoingNotification(item)) {
        background.add(item);
      } else {
        actionable.add(item);
      }
    }
    actionable.sort((a, b) => b.postTimeMs.compareTo(a.postTimeMs));
    background.sort((a, b) => b.postTimeMs.compareTo(a.postTimeMs));

    return StudioCardSection(
      title: 'Recent Notifications',
      subtitle:
          'Recent notifications prioritized · background services tucked below',
      child: captured.isEmpty
          ? const Padding(
              padding: EdgeInsets.symmetric(vertical: 8),
              child: Text(
                'No notifications captured yet. Post a notification and tap refresh.',
                style: TextStyle(
                  fontSize: 12,
                  color: StudioColors.secondaryInk,
                ),
              ),
            )
          : Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                if (actionable.isEmpty)
                  const Padding(
                    padding: EdgeInsets.only(bottom: 8),
                    child: Text(
                      'No recent notifications right now.',
                      style: TextStyle(
                        fontSize: 12,
                        color: StudioColors.secondaryInk,
                      ),
                    ),
                  )
                else ...[
                  for (final item in actionable) ...[
                    CapturedNotificationCard(
                      feature: feature,
                      item: item,
                      onConfigureRule: onConfigureRule,
                      onAddPieceToBoard: onAddPieceToBoard,
                    ),
                    if (item != actionable.last) const SizedBox(height: 10),
                  ],
                ],
                if (background.isNotEmpty) ...[
                  const SizedBox(height: 12),
                  Material(
                    color: StudioColors.subduedSurface,
                    shape: RoundedRectangleBorder(
                      borderRadius: BorderRadius.circular(12),
                      side: const BorderSide(color: StudioColors.subduedBorder),
                    ),
                    clipBehavior: Clip.antiAlias,
                    child: Theme(
                      data: Theme.of(context)
                          .copyWith(dividerColor: Colors.transparent),
                      child: ExpansionTile(
                        key: const ValueKey(
                          'ongoing_background_notifications_tile',
                        ),
                        initiallyExpanded: actionable.isEmpty,
                        tilePadding: const EdgeInsets.symmetric(
                          horizontal: 12,
                          vertical: 2,
                        ),
                        childrenPadding: const EdgeInsets.fromLTRB(
                          10,
                          0,
                          10,
                          10,
                        ),
                        title: Text(
                          'Ongoing & Background Services (${background.length})',
                          style: const TextStyle(
                            fontSize: 13,
                            fontWeight: FontWeight.w600,
                            color: StudioColors.secondaryInk,
                          ),
                        ),
                        subtitle: const Text(
                          'Persistent service banners · expand to pin CGM/weather/media',
                          style: TextStyle(
                            fontSize: 11,
                            color: StudioColors.mutedInk,
                          ),
                        ),
                        children: [
                          for (final item in background) ...[
                            CapturedNotificationCard(
                              feature: feature,
                              item: item,
                              subdued: true,
                              onConfigureRule: onConfigureRule,
                              onAddPieceToBoard: onAddPieceToBoard,
                            ),
                            if (item != background.last)
                              const SizedBox(height: 8),
                          ],
                        ],
                      ),
                    ),
                  ),
                ],
              ],
            ),
    );
  }
}

/// Card rendering a captured Android notification with live preview, auto-mirror
/// toggle, composable piece chips, and configure/send actions.
class CapturedNotificationCard extends StatelessWidget {
  const CapturedNotificationCard({
    super.key,
    required this.feature,
    required this.item,
    required this.onConfigureRule,
    this.onAddPieceToBoard,
    this.subdued = false,
  });

  final AndroidMirrorFeature feature;
  final CapturedNotification item;
  final Future<void> Function(
    BuildContext context,
    MirrorRule rule, {
    Uint8List? previewPng,
  })
  onConfigureRule;
  final Future<void> Function(
    CapturedNotification item,
    NotificationPieceKind pieceKind,
  )?
  onAddPieceToBoard;
  final bool subdued;

  String _formatRelativeTime(int postTimeMs) {
    if (postTimeMs <= 0) return 'now';
    final diff = DateTime.now().millisecondsSinceEpoch - postTimeMs;
    if (diff < 60000) return 'just now';
    if (diff < 3600000) return '${diff ~/ 60000}m ago';
    if (diff < 86400000) return '${diff ~/ 3600000}h ago';
    return '${diff ~/ 86400000}d ago';
  }

  @override
  Widget build(BuildContext context) {
    feature.ensureNotifCardPreview(item);
    final previewPng = feature.cachedNotifPreview(item);
    final dims = feature.resolveDimensions();
    final aspect = (dims.width / dims.height.clamp(1, 10000)).clamp(0.6, 2.6);
    final rule = feature.ruleStore.ruleForNotification(item.packageName);
    final autoOn = rule?.enabled ?? false;
    final hasText = item.title.trim().isNotEmpty || item.text.trim().isNotEmpty;

    return Container(
      padding: const EdgeInsets.all(12),
      decoration: BoxDecoration(
        color: subdued ? StudioColors.subduedSurface : StudioColors.surfaceCard,
        borderRadius: BorderRadius.circular(12),
        border: Border.all(
          color: autoOn
              ? StudioColors.terracotta
              : (subdued ? StudioColors.subduedBorder : StudioColors.hairline),
          width: autoOn ? 1.5 : 1,
        ),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Row(
            children: [
              CircleAvatar(
                radius: 13,
                backgroundColor: subdued
                    ? StudioColors.secondaryInk
                    : StudioColors.bezelSurface,
                child: Text(
                  item.appLabel.trim().isNotEmpty
                      ? item.appLabel.trim().substring(0, 1).toUpperCase()
                      : '!',
                  style: const TextStyle(
                    fontSize: 11,
                    fontWeight: FontWeight.w700,
                    color: StudioColors.onBezelInk,
                  ),
                ),
              ),
              const SizedBox(width: 8),
              Expanded(
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Text(
                      item.appLabel,
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: const TextStyle(
                        fontSize: 13,
                        fontWeight: FontWeight.w700,
                        color: StudioColors.primaryInk,
                      ),
                    ),
                    Text(
                      [
                        _formatRelativeTime(item.postTimeMs),
                        if ((item.category ?? '').isNotEmpty) item.category!,
                        if (item.isOngoing) 'ongoing',
                      ].join(' · '),
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: const TextStyle(
                        fontSize: 11,
                        color: StudioColors.secondaryInk,
                      ),
                    ),
                  ],
                ),
              ),
              const Text(
                'Auto',
                style: TextStyle(
                  fontSize: 11,
                  fontWeight: FontWeight.w600,
                  color: StudioColors.secondaryInk,
                ),
              ),
              Switch(
                value: autoOn,
                onChanged: (v) =>
                    unawaited(feature.toggleNotificationAutoRule(item, v)),
              ),
            ],
          ),
          if (hasText) ...[
            const SizedBox(height: 6),
            if (item.title.trim().isNotEmpty)
              Text(
                item.title.trim(),
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: const TextStyle(
                  fontSize: 14,
                  fontWeight: FontWeight.w700,
                  color: StudioColors.primaryInk,
                ),
              ),
            if (item.text.trim().isNotEmpty) ...[
              const SizedBox(height: 2),
              Text(
                item.text.trim(),
                maxLines: 2,
                overflow: TextOverflow.ellipsis,
                style: const TextStyle(
                  fontSize: 12,
                  color: StudioColors.secondaryInk,
                  height: 1.3,
                ),
              ),
            ],
          ],
          const SizedBox(height: 8),
          Wrap(
            spacing: 6,
            runSpacing: 4,
            children: [
              const _AssetPieceBadge(label: 'Icon', icon: Icons.apps_outlined),
              if (hasText)
                const _AssetPieceBadge(
                  label: 'Text',
                  icon: Icons.notes_outlined,
                ),
              if (item.hasVisuals)
                const _AssetPieceBadge(
                  label: 'Image / Chart',
                  icon: Icons.image_outlined,
                ),
            ],
          ),
          const SizedBox(height: 8),
          GestureDetector(
            onTap: () => unawaited(feature.previewCapturedNotification(item)),
            child: _NotificationPreviewFrame(
              aspectRatio: aspect,
              previewPng: previewPng,
            ),
          ),
          const SizedBox(height: 8),
          _NotificationCardFooter(
            rule: rule,
            autoOn: autoOn,
            hasVisuals: item.hasVisuals,
            onConfigure: rule == null
                ? null
                : () => unawaited(
                    onConfigureRule(context, rule, previewPng: previewPng),
                  ),
            onSend: () => unawaited(feature.sendCapturedNotification(item)),
            onAddPiece: onAddPieceToBoard == null
                ? null
                : (piece) => unawaited(onAddPieceToBoard!(item, piece)),
          ),
        ],
      ),
    );
  }
}

class _AssetPieceBadge extends StatelessWidget {
  const _AssetPieceBadge({required this.label, required this.icon});

  final String label;
  final IconData icon;

  @override
  Widget build(BuildContext context) {
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 7, vertical: 3),
      decoration: BoxDecoration(
        color: StudioColors.pillSurface,
        borderRadius: BorderRadius.circular(6),
        border: Border.all(color: StudioColors.hairline),
      ),
      child: Row(
        mainAxisSize: MainAxisSize.min,
        children: [
          Icon(icon, size: 12, color: StudioColors.primaryInk),
          const SizedBox(width: 4),
          Text(
            label,
            style: const TextStyle(
              fontSize: 11,
              fontWeight: FontWeight.w600,
              color: StudioColors.primaryInk,
            ),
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
        color: StudioColors.bezelSurface,
        borderRadius: BorderRadius.circular(10),
      ),
      child: AspectRatio(
        aspectRatio: aspectRatio,
        child: ClipRRect(
          borderRadius: BorderRadius.circular(4),
          child: Container(
            color: Colors.white,
            child: png != null
                ? Image.memory(png, fit: BoxFit.contain, gaplessPlayback: true)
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
    required this.hasVisuals,
    required this.onConfigure,
    required this.onSend,
    required this.onAddPiece,
  });

  final MirrorRule? rule;
  final bool autoOn;
  final bool hasVisuals;
  final VoidCallback? onConfigure;
  final VoidCallback onSend;
  final ValueChanged<NotificationPieceKind>? onAddPiece;

  @override
  Widget build(BuildContext context) {
    final addPieceMenu = onAddPiece == null
        ? null
        : PopupMenuButton<NotificationPieceKind>(
            tooltip: 'Add piece to Widget Board',
            onSelected: onAddPiece,
            itemBuilder: (context) => [
              const PopupMenuItem(
                value: NotificationPieceKind.fullCard,
                child: Text('Full Card'),
              ),
              PopupMenuItem(
                value: NotificationPieceKind.image,
                child: Text(
                  hasVisuals
                      ? 'Image / Chart Only'
                      : 'Image / Chart (fallback)',
                ),
              ),
              const PopupMenuItem(
                value: NotificationPieceKind.text,
                child: Text('Text (Headline / Body)'),
              ),
              const PopupMenuItem(
                value: NotificationPieceKind.icon,
                child: Text('Icon Badge'),
              ),
            ],
            child: const Padding(
              padding: EdgeInsets.symmetric(horizontal: 8, vertical: 6),
              child: Row(
                mainAxisSize: MainAxisSize.min,
                children: [
                  Icon(
                    Icons.dashboard_customize_outlined,
                    size: 15,
                    color: StudioColors.terracotta,
                  ),
                  SizedBox(width: 4),
                  Text(
                    'Add Piece',
                    style: TextStyle(
                      fontSize: 12,
                      fontWeight: FontWeight.w600,
                      color: StudioColors.terracotta,
                    ),
                  ),
                ],
              ),
            ),
          );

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
                color: StudioColors.secondaryInk,
              ),
            ),
          ),
          ?addPieceMenu,
          IconButton(
            tooltip: 'Send to Tag now',
            icon: const Icon(Icons.send_outlined, size: 18),
            visualDensity: VisualDensity.compact,
            onPressed: onSend,
          ),
          const SizedBox(width: 4),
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
        const Spacer(),
        ?addPieceMenu,
      ],
    );
  }
}
