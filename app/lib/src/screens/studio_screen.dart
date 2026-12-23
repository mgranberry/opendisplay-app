// ignore_for_file: deprecated_member_use
import 'dart:async';

import 'package:flutter/material.dart';

import '../ble/universal_ble_adapter.dart';
import '../theme/studio_theme.dart';
import 'display_screen_widgets.dart';

/// Primary Photo Studio screen — platform-agnostic, zero Android imports.
class StudioScreen extends StatelessWidget {
  const StudioScreen({
    super.key,
    required this.ble,
    required this.cardCallbacks,
    this.onOpenPhotoWorkbench,
    this.onOpenPlaylistSchedule,
    this.onOpenDitherLab,
  });

  final BleBridgeController ble;
  final DisplayCardViewCallbacks cardCallbacks;
  final VoidCallback? onOpenPhotoWorkbench;
  final VoidCallback? onOpenPlaylistSchedule;
  final VoidCallback? onOpenDitherLab;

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
          if (onOpenPhotoWorkbench != null ||
              onOpenPlaylistSchedule != null ||
              onOpenDitherLab != null) ...[
            Padding(
              padding: const EdgeInsets.only(bottom: 12),
              child: Wrap(
                spacing: 8,
                runSpacing: 8,
                children: [
                  if (onOpenPhotoWorkbench != null)
                    OutlinedButton.icon(
                      key: const ValueKey('open_photo_studio_workbench_button'),
                      onPressed: onOpenPhotoWorkbench,
                      icon: const Icon(Icons.crop_rotate_outlined, size: 17),
                      label: const Text('Photo Workbench'),
                    ),
                  if (onOpenPlaylistSchedule != null)
                    OutlinedButton.icon(
                      key: const ValueKey('open_playlist_schedule_button'),
                      onPressed: onOpenPlaylistSchedule,
                      icon: const Icon(Icons.schedule_outlined, size: 17),
                      label: const Text('Playlists & Schedules'),
                    ),
                  if (onOpenDitherLab != null)
                    OutlinedButton.icon(
                      key: const ValueKey('open_dither_lab_button'),
                      onPressed: onOpenDitherLab,
                      icon: const Icon(Icons.science_outlined, size: 17),
                      label: const Text('Dither Lab'),
                    ),
                ],
              ),
            ),
          ],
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
            )
          else ...[
            for (final tag in visible) ...[
              cardCallbacks.buildCard(tag),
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
