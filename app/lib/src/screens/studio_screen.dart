// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:flutter/material.dart';

import '../ble/universal_ble_adapter.dart';
import '../theme/studio_theme.dart';
import 'display_screen_widgets.dart';

/// Tab 1: Primary Studio Home screen — warm-paper device cards only.
/// Platform-agnostic, zero Android imports.
class StudioScreen extends StatelessWidget {
  const StudioScreen({
    super.key,
    required this.ble,
    required this.cardCallbacks,
  });

  final BleBridgeController ble;
  final DisplayCardViewCallbacks cardCallbacks;

  @override
  Widget build(BuildContext context) {
    final visible = ble.visibleTags;

    return RefreshIndicator(
      color: StudioColors.terracotta,
      onRefresh: () => ble.discoverAndPrefetchConfigs(requestPermissions: true),
      child: ListView(
        key: const ValueKey('studio_view'),
        physics: const AlwaysScrollableScrollPhysics(),
        padding: const EdgeInsets.all(16),
        children: [
          DisplayPermissionBanner(
            status: ble.status,
            onRetry: () => unawaited(
              ble.discoverAndPrefetchConfigs(requestPermissions: true),
            ),
          ),
          if (ble.lastError != null) ...[
            Padding(
              padding: const EdgeInsets.only(bottom: 12),
              child: Text(
                ble.lastError!,
                style: const TextStyle(
                  fontSize: 12.5,
                  color: StudioColors.crimsonAccent,
                ),
              ),
            ),
          ],
          if (visible.isEmpty)
            EmptyDisplaysCard(
              isScanning: ble.isScanning,
              onScan: () => unawaited(
                ble.discoverAndPrefetchConfigs(requestPermissions: true),
              ),
              onOpenOfflineEditor: cardCallbacks.onOpenOfflineEditor,
            )
          else ...[
            for (final tag in visible) ...[
              RepaintBoundary(child: cardCallbacks.buildCard(tag)),
              const SizedBox(height: 14),
            ],
            BottomScanButton(
              isScanning: ble.isScanning,
              onStartScan: () => unawaited(
                ble.discoverAndPrefetchConfigs(requestPermissions: true),
              ),
              onStopScan: () => unawaited(ble.stopScan()),
            ),
          ],
          IgnoredDisplaysSection(
            ignoredTags: ble.ignoredTags,
            onRestore: ble.restoreIgnoredTag,
          ),
        ],
      ),
    );
  }
}
