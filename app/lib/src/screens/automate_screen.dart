// ignore_for_file: deprecated_member_use
import 'dart:typed_data';

import 'package:flutter/material.dart';

import '../android/android_mirror_feature.dart';
import '../android/android_mirror_screens.dart';
import '../gallery/playlist_runtime.dart';
import '../gallery/playlist_schedule_screen.dart';
import '../theme/studio_theme.dart';

/// Tab 3: `Automate` — combines real Android Notification Mirroring rules
/// (e.g., Dexcom G7 -> X4, pause/resume, test send) with durable file-backed
/// Playlists & Schedules.
class AutomateScreen extends StatelessWidget {
  const AutomateScreen({
    super.key,
    required this.playlistRuntime,
    required this.playlistId,
    this.androidMirror,
    this.onOpenPreviewInStudio,
    this.onAddPlaylistPhoto,
  });

  final PlaylistRuntime playlistRuntime;
  final String playlistId;
  final AndroidMirrorFeature? androidMirror;
  final Future<void> Function(Uint8List png, String id)? onOpenPreviewInStudio;
  final Future<void> Function()? onAddPlaylistPhoto;

  @override
  Widget build(BuildContext context) {
    final mirror = androidMirror;
    if (mirror == null) {
      return Column(
        key: const ValueKey('automate_view'),
        children: [
          Expanded(
            child: PlaylistScheduleScreen(
              runtime: playlistRuntime,
              playlistId: playlistId,
              onAddPhoto: onAddPlaylistPhoto,
            ),
          ),
        ],
      );
    }

    final hasBoth = mirror.capabilities.hasBothMirrorSources;
    final tabs = <Tab>[
      if (hasBoth || mirror.capabilities.notificationMirror)
        const Tab(
          key: ValueKey('automate_tab_notifications'),
          text: 'Notifications',
        ),
      if (hasBoth || mirror.capabilities.widgetMirror)
        const Tab(
          key: ValueKey('automate_tab_widgets'),
          text: 'Widgets',
        ),
      const Tab(
        key: ValueKey('automate_tab_playlists'),
        text: 'Playlists',
      ),
    ];
    final views = <Widget>[
      if (hasBoth || mirror.capabilities.notificationMirror)
        AndroidMirrorScreenHost(
          feature: mirror,
          mode: AndroidMirrorScreenMode.notificationsOnly,
          onOpenPreviewInStudio: onOpenPreviewInStudio ?? (_, _) async {},
        ),
      if (hasBoth || mirror.capabilities.widgetMirror)
        AndroidMirrorScreenHost(
          feature: mirror,
          mode: AndroidMirrorScreenMode.widgetsOnly,
          onOpenPreviewInStudio: onOpenPreviewInStudio ?? (_, _) async {},
        ),
      PlaylistScheduleScreen(
        runtime: playlistRuntime,
        playlistId: playlistId,
        onAddPhoto: onAddPlaylistPhoto,
      ),
    ];

    return DefaultTabController(
      length: tabs.length,
      child: Column(
        key: const ValueKey('automate_view'),
        children: [
          Material(
            color: StudioColors.surfaceCard,
            child: TabBar(
              labelColor: StudioColors.terracotta,
              unselectedLabelColor: StudioColors.mutedInk,
              indicatorColor: StudioColors.terracotta,
              labelStyle: const TextStyle(
                fontSize: 13,
                fontWeight: FontWeight.w600,
              ),
              tabs: tabs,
            ),
          ),
          const Divider(height: 1),
          Expanded(child: TabBarView(children: views)),
        ],
      ),
    );
  }
}
