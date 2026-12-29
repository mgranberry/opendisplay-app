// ignore_for_file: deprecated_member_use
import 'dart:typed_data';

import 'package:flutter/material.dart';

import '../android/android_mirror_feature.dart';
import '../android/android_mirror_screens.dart';
import '../gallery/playlist_runtime.dart';
import '../gallery/playlist_schedule_screen.dart';
import '../ha/ha_dashboard_controller.dart';
import '../ha/ha_dashboard_studio_screen.dart';
import '../theme/studio_theme.dart';

/// Tab 3: `Automate` — combines real Android Notification/Widget Mirroring
/// rules, durable file-backed Playlists & Schedules, and the cross-platform
/// Home Assistant ODL Dashboard Studio (`FE-3`, available on Web, Desktop &
/// Mobile).
class AutomateScreen extends StatelessWidget {
  const AutomateScreen({
    super.key,
    required this.playlistRuntime,
    required this.playlistId,
    this.androidMirror,
    this.onOpenPreviewInStudio,
    this.onAddPlaylistPhoto,
    this.haController,
  });

  final PlaylistRuntime playlistRuntime;
  final String playlistId;
  final AndroidMirrorFeature? androidMirror;
  final Future<void> Function(Uint8List png, String id)? onOpenPreviewInStudio;
  final Future<void> Function()? onAddPlaylistPhoto;
  final HaDashboardController? haController;

  @override
  Widget build(BuildContext context) {
    final mirror = androidMirror;
    final hasNotif =
        mirror != null &&
        (mirror.capabilities.hasBothMirrorSources ||
            mirror.capabilities.notificationMirror);
    final hasWidgets =
        mirror != null &&
        (mirror.capabilities.hasBothMirrorSources ||
            mirror.capabilities.widgetMirror);

    final tabs = <Tab>[
      if (hasNotif)
        const Tab(
          key: ValueKey('automate_tab_notifications'),
          text: 'Notifications',
        ),
      if (hasWidgets)
        const Tab(key: ValueKey('automate_tab_widgets'), text: 'Widgets'),
      const Tab(key: ValueKey('automate_tab_playlists'), text: 'Playlists'),
      const Tab(
        key: ValueKey('automate_tab_home_assistant'),
        text: 'Home Assistant',
      ),
    ];

    final views = <Widget>[
      if (hasNotif)
        AndroidMirrorScreenHost(
          feature: mirror,
          mode: AndroidMirrorScreenMode.notificationsOnly,
          onOpenPreviewInStudio: onOpenPreviewInStudio ?? (_, _) async {},
        ),
      if (hasWidgets)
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
      HaDashboardStudioScreen(controller: haController),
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
