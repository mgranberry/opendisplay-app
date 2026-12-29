// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';

import '../theme/studio_theme.dart';
import 'gallery_settings.dart';
import 'playlist_models.dart';
import 'playlist_runtime.dart';
import 'playlist_schedule_cards.dart';
import 'playlist_scheduler.dart';

/// Warm e-paper Automagic Frame / Playlist editing, playback, target display
/// selection, and delivery activity screen connected to [PlaylistRuntime]
/// (`OD-151`).
class PlaylistScheduleScreen extends StatelessWidget {
  const PlaylistScheduleScreen({
    super.key,
    required this.runtime,
    required this.playlistId,
    this.onAddPhoto,
    this.availableIntervals = const [
      Duration(minutes: 1),
      Duration(minutes: 5),
      Duration(minutes: 15),
      Duration(hours: 1),
      Duration(hours: 24),
    ],
  });

  final PlaylistRuntime runtime;
  final String playlistId;
  final Future<void> Function()? onAddPhoto;
  final List<Duration> availableIntervals;

  @override
  Widget build(BuildContext context) {
    return ColoredBox(
      color: StudioColors.canvas,
      child: ListenableBuilder(
        listenable: runtime,
        builder: (context, _) {
          final playlist = runtime.scheduler.playlistOf(playlistId);
          if (playlist == null) {
            return Center(
              child: Text(
                'Playlist "$playlistId" not found.',
                key: const Key('playlist-missing-notice'),
                style: const TextStyle(color: StudioColors.mutedInk),
              ),
            );
          }

          final lanes = _lanesForPlaylist(runtime.scheduler, playlist);
          final primaryLane = lanes.isNotEmpty ? lanes.first : null;
          final isPlaying = lanes.any(
            (l) => l.status == PlaylistRunState.playing,
          );
          final hasInFlight = lanes.any(
            (l) => l.activeSlot?.hasInFlightTargets ?? false,
          );

          return SingleChildScrollView(
            padding: const EdgeInsets.fromLTRB(16, 16, 16, 28),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                _PlaylistHeroControlsCard(
                  runtime: runtime,
                  playlist: playlist,
                  isPlaying: isPlaying,
                  hasInFlight: hasInFlight,
                  availableIntervals: availableIntervals,
                ),
                const SizedBox(height: 12),
                PlaylistPhotosCard(
                  runtime: runtime,
                  playlist: playlist,
                  selectedAssetId: primaryLane?.selectedAssetId,
                  activeSlotAssetId: primaryLane?.activeSlot?.assetId,
                  onAddPhoto: onAddPhoto,
                ),
                const SizedBox(height: 12),
                PlaylistDeliveryHistoryCard(
                  playlist: playlist,
                  lanes: lanes,
                  targetProfiles: runtime.scheduler.targetProfiles,
                ),
                const SizedBox(height: 16),
                PlaylistPlatformFooterCard(
                  capabilities: runtime.capabilities,
                  lifecycleState: runtime.lifecycleState,
                  armedDeadlineUtc: runtime.armedDeadlineUtc,
                ),
                if (runtime.verificationRecords.isNotEmpty) ...[
                  const SizedBox(height: 12),
                  PlaylistVerificationFooterCard(
                    records: runtime.verificationRecords,
                  ),
                ],
              ],
            ),
          );
        },
      ),
    );
  }

  List<ScheduleLaneState> _lanesForPlaylist(
    PlaylistScheduler scheduler,
    PlaylistDefinition playlist,
  ) {
    if (playlist.scheduleScope == PlaylistScheduleScope.group) {
      final lane = scheduler.laneOf(PlaylistScheduler.groupLaneId(playlist.id));
      return lane == null ? const [] : [lane];
    }
    return [
      for (final targetId in playlist.targetIds)
        if (scheduler.laneOf(
              PlaylistScheduler.targetLaneId(playlist.id, targetId),
            ) !=
            null)
          scheduler.laneOf(
            PlaylistScheduler.targetLaneId(playlist.id, targetId),
          )!,
    ];
  }
}

class _PlaylistHeroControlsCard extends StatelessWidget {
  const _PlaylistHeroControlsCard({
    required this.runtime,
    required this.playlist,
    required this.isPlaying,
    required this.hasInFlight,
    required this.availableIntervals,
  });

  final PlaylistRuntime runtime;
  final PlaylistDefinition playlist;
  final bool isPlaying;
  final bool hasInFlight;
  final List<Duration> availableIntervals;

  @override
  Widget build(BuildContext context) {
    final intervals = <Duration>[
      ...availableIntervals,
      if (!availableIntervals.contains(playlist.interval)) playlist.interval,
    ];
    final knownProfiles = runtime.scheduler.targetProfiles;
    final allTargetIds = <String>{
      ...knownProfiles.keys,
      ...playlist.targetIds,
    }.toList(growable: false);

    final photoCount = playlist.assetIds.length;
    final targetCount = playlist.targetIds.length;
    final summaryText = photoCount == 0
        ? 'Add photos & pick a display for an automagic e-paper frame.'
        : '$photoCount ${photoCount == 1 ? 'photo' : 'photos'} · '
              '$targetCount ${targetCount == 1 ? 'display' : 'displays'} · '
              '${_modeLabel(playlist.playbackMode)}'
              '${playlist.playbackMode == PlaylistPlaybackMode.manual ? '' : ' every ${_formatDuration(playlist.interval)}'}';

    return Card(
      key: const Key('playlist-controls-card'),
      child: Padding(
        padding: const EdgeInsets.all(16),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              children: [
                Container(
                  width: 36,
                  height: 36,
                  decoration: BoxDecoration(
                    color: StudioColors.terracottaSoft,
                    borderRadius: BorderRadius.circular(10),
                  ),
                  child: const Icon(
                    Icons.auto_awesome_outlined,
                    size: 19,
                    color: StudioColors.terracotta,
                  ),
                ),
                const SizedBox(width: 12),
                Expanded(
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      Text(
                        playlist.name.isEmpty
                            ? 'Automagic Frame'
                            : playlist.name,
                        style: const TextStyle(
                          fontSize: 16,
                          fontWeight: FontWeight.w700,
                          color: StudioColors.charcoal,
                        ),
                      ),
                      const SizedBox(height: 2),
                      Text(
                        summaryText,
                        style: const TextStyle(
                          fontSize: 12.5,
                          color: StudioColors.mutedInk,
                        ),
                      ),
                    ],
                  ),
                ),
                const SizedBox(width: 8),
                _StatusBadge(isPlaying: isPlaying, hasInFlight: hasInFlight),
              ],
            ),
            const SizedBox(height: 14),
            Wrap(
              spacing: 8,
              runSpacing: 8,
              children: [
                if (!isPlaying)
                  FilledButton.icon(
                    key: const Key('playlist-play-button'),
                    onPressed: (photoCount > 0 && targetCount > 0)
                        ? _onPlayPressed
                        : null,
                    icon: const Icon(Icons.play_arrow_rounded, size: 18),
                    label: const Text('Play'),
                  )
                else
                  FilledButton.tonalIcon(
                    key: const Key('playlist-pause-button'),
                    onPressed: () => runtime.pause(playlist.id),
                    icon: const Icon(Icons.pause_rounded, size: 18),
                    label: const Text('Pause'),
                  ),
                OutlinedButton.icon(
                  key: const Key('playlist-send-now-button'),
                  onPressed: (photoCount > 0 && targetCount > 0)
                      ? () => runtime.sendNow(playlist.id)
                      : null,
                  icon: const Icon(Icons.send_rounded, size: 16),
                  label: const Text('Send now'),
                ),
                OutlinedButton.icon(
                  key: const Key('playlist-next-button'),
                  onPressed: (photoCount > 0 && targetCount > 0)
                      ? () => runtime.next(playlist.id)
                      : null,
                  icon: const Icon(Icons.skip_next_rounded, size: 18),
                  label: const Text('Next'),
                ),
                if (hasInFlight)
                  TextButton.icon(
                    key: const Key('playlist-cancel-send-button'),
                    onPressed: () => runtime.cancelActiveSend(playlist.id),
                    icon: const Icon(Icons.cancel_outlined, size: 16),
                    label: const Text('Cancel send'),
                  ),
              ],
            ),
            if (photoCount == 0 || targetCount == 0) ...[
              const SizedBox(height: 12),
              Container(
                key: const Key('playlist-guidance-banner'),
                width: double.infinity,
                padding: const EdgeInsets.symmetric(
                  horizontal: 12,
                  vertical: 9,
                ),
                decoration: BoxDecoration(
                  color: StudioColors.terracottaSoft,
                  borderRadius: BorderRadius.circular(8),
                ),
                child: Row(
                  children: [
                    const Icon(
                      Icons.tips_and_updates_outlined,
                      size: 16,
                      color: StudioColors.terracotta,
                    ),
                    const SizedBox(width: 8),
                    Expanded(
                      child: Text(
                        photoCount == 0
                            ? 'Add photos below to start rotating your frame.'
                            : 'Select at least one target display below to send photos.',
                        style: const TextStyle(
                          fontSize: 12,
                          color: StudioColors.charcoal,
                        ),
                      ),
                    ),
                  ],
                ),
              ),
            ],
            const SizedBox(height: 14),
            const Divider(height: 1),
            const SizedBox(height: 12),
            const Text(
              'Target displays',
              style: TextStyle(
                fontSize: 12,
                fontWeight: FontWeight.w600,
                color: StudioColors.secondaryInk,
              ),
            ),
            const SizedBox(height: 8),
            if (allTargetIds.isEmpty)
              const Text(
                'No displays discovered yet — connect a display on the Displays tab.',
                key: Key('playlist-no-displays-notice'),
                style: TextStyle(fontSize: 12, color: StudioColors.mutedInk),
              )
            else
              Wrap(
                key: const Key('playlist-targets-section'),
                spacing: 8,
                runSpacing: 8,
                children: [
                  for (final targetId in allTargetIds)
                    FilterChip(
                      key: Key('playlist-target-chip-$targetId'),
                      selected: playlist.targetIds.contains(targetId),
                      selectedColor: StudioColors.terracottaSoft,
                      checkmarkColor: StudioColors.terracotta,
                      label: Text(
                        _targetChipLabel(targetId, knownProfiles[targetId]),
                      ),
                      onSelected: (selected) =>
                          _toggleTarget(targetId, selected),
                    ),
                ],
              ),
            const SizedBox(height: 14),
            const Text(
              'Playback mode',
              style: TextStyle(
                fontSize: 12,
                fontWeight: FontWeight.w600,
                color: StudioColors.secondaryInk,
              ),
            ),
            const SizedBox(height: 8),
            Wrap(
              spacing: 8,
              runSpacing: 8,
              children: [
                for (final mode in PlaylistPlaybackMode.values)
                  ChoiceChip(
                    key: Key('playlist-mode-${mode.name}'),
                    label: Text(_modeLabel(mode)),
                    selected: playlist.playbackMode == mode,
                    onSelected: (_) {
                      runtime.updatePlaylist(
                        playlist.copyWith(playbackMode: mode),
                      );
                    },
                  ),
              ],
            ),
            const SizedBox(height: 14),
            const Text(
              'Cadence',
              style: TextStyle(
                fontSize: 12,
                fontWeight: FontWeight.w600,
                color: StudioColors.secondaryInk,
              ),
            ),
            const SizedBox(height: 8),
            Wrap(
              spacing: 8,
              runSpacing: 8,
              children: [
                for (final duration in intervals)
                  ChoiceChip(
                    key: Key('playlist-interval-${duration.inSeconds}s'),
                    label: Text(_formatDuration(duration)),
                    selected: playlist.interval == duration,
                    onSelected: (_) {
                      runtime.updatePlaylist(
                        playlist.copyWith(interval: duration),
                      );
                    },
                  ),
              ],
            ),
          ],
        ),
      ),
    );
  }

  void _onPlayPressed() {
    if (playlist.playbackMode == PlaylistPlaybackMode.manual) {
      runtime.updatePlaylist(
        playlist.copyWith(playbackMode: PlaylistPlaybackMode.ordered),
      );
    }
    runtime.play(playlist.id);
  }

  void _toggleTarget(String targetId, bool selected) {
    final next = List<String>.of(playlist.targetIds);
    if (selected) {
      if (!next.contains(targetId)) next.add(targetId);
    } else {
      next.remove(targetId);
    }
    runtime.updatePlaylist(playlist.copyWith(targetIds: next));
  }

  String _targetChipLabel(String targetId, TargetDisplayProfile? profile) {
    if (profile == null) return targetId;
    return '${profile.label} (${profile.width}×${profile.height})';
  }

  String _modeLabel(PlaylistPlaybackMode mode) => switch (mode) {
    PlaylistPlaybackMode.manual => 'Manual',
    PlaylistPlaybackMode.ordered => 'Ordered',
    PlaylistPlaybackMode.shuffle => 'Shuffle',
  };

  String _formatDuration(Duration duration) {
    if (duration.inHours == 24 && duration.inMinutes % 60 == 0) {
      return 'Daily';
    }
    if (duration.inHours >= 1 && duration.inMinutes % 60 == 0) {
      return '${duration.inHours}h';
    }
    if (duration.inMinutes >= 1 && duration.inSeconds % 60 == 0) {
      return '${duration.inMinutes}m';
    }
    return '${duration.inSeconds}s';
  }
}

class _StatusBadge extends StatelessWidget {
  const _StatusBadge({required this.isPlaying, required this.hasInFlight});

  final bool isPlaying;
  final bool hasInFlight;

  @override
  Widget build(BuildContext context) {
    if (hasInFlight) {
      return Container(
        padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 5),
        decoration: BoxDecoration(
          color: StudioColors.terracottaSoft,
          borderRadius: BorderRadius.circular(StudioRadii.pill),
        ),
        child: const Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            SizedBox(
              width: 11,
              height: 11,
              child: CircularProgressIndicator(
                strokeWidth: 1.8,
                color: StudioColors.terracotta,
              ),
            ),
            SizedBox(width: 6),
            Text(
              'Sending…',
              style: TextStyle(
                fontSize: 11.5,
                fontWeight: FontWeight.w600,
                color: StudioColors.terracotta,
              ),
            ),
          ],
        ),
      );
    }
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 5),
      decoration: BoxDecoration(
        color: isPlaying
            ? StudioColors.statusActiveBg
            : StudioColors.pillSurface,
        borderRadius: BorderRadius.circular(StudioRadii.pill),
      ),
      child: Text(
        isPlaying ? 'Playing' : 'Paused',
        style: TextStyle(
          fontSize: 11.5,
          fontWeight: FontWeight.w600,
          color: isPlaying
              ? StudioColors.statusActiveInk
              : StudioColors.mutedInk,
        ),
      ),
    );
  }
}
