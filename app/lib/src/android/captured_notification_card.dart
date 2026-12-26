// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';
import '../widgets/mirror_rule_sheet.dart';
import 'android_mirror_feature.dart';
import 'mirror_rules.dart';
import 'notification_mirror_bridge.dart';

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
            child: Container(
              padding: const EdgeInsets.all(6),
              decoration: BoxDecoration(
                color: const Color(0xFF1F1D1B),
                borderRadius: BorderRadius.circular(10),
              ),
              child: AspectRatio(
                aspectRatio: aspect,
                child: ClipRRect(
                  borderRadius: BorderRadius.circular(4),
                  child: Container(
                    color: Colors.white,
                    child: previewPng != null
                        ? Image.memory(
                            previewPng,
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
            ),
          ),
          const SizedBox(height: 6),
          Row(
            children: [
              if (rule != null && autoOn) ...[
                Expanded(
                  child: Text(
                    '${rule.targetDeviceKeys.length} tag(s) · ${formatRuleStatusLine(rule)}',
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
                  onPressed: () => unawaited(
                    onConfigureRule(context, rule, previewPng: previewPng),
                  ),
                  icon: const Icon(Icons.tune, size: 15),
                  label: const Text(
                    'Configure',
                    style: TextStyle(fontSize: 12),
                  ),
                ),
              ] else
                TextButton.icon(
                  onPressed: () =>
                      unawaited(feature.previewCapturedNotification(item)),
                  icon: const Icon(Icons.send_outlined, size: 15),
                  label: const Text(
                    'Send to Tag',
                    style: TextStyle(fontSize: 12),
                  ),
                ),
            ],
          ),
        ],
      ),
    );
  }
}
