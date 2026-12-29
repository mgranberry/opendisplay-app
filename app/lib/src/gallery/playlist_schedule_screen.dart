// ignore_for_file: deprecated_member_use
import 'package:flutter/material.dart';

import '../widgets/display_badges.dart';
import 'playlist_models.dart';
import 'playlist_runtime.dart';
import 'playlist_scheduler.dart';

/// Gallery playlist editing, playback, delivery history, and platform
/// capability screen connected to [PlaylistRuntime] (`OD-151`).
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
    ],
  });

  final PlaylistRuntime runtime;
  final String playlistId;
  final Future<void> Function()? onAddPhoto;
  final List<Duration> availableIntervals;

  @override
  Widget build(BuildContext context) {
    return ListenableBuilder(
      listenable: runtime,
      builder: (context, _) {
        final playlist = runtime.scheduler.playlistOf(playlistId);
        if (playlist == null) {
          return Center(
            child: Text(
              'Playlist "$playlistId" not found.',
              key: const Key('playlist-missing-notice'),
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

        return ListView(
          padding: const EdgeInsets.all(16),
          children: [
            _PlatformCapabilityCard(
              capabilities: runtime.capabilities,
              lifecycleState: runtime.lifecycleState,
              armedDeadlineUtc: runtime.armedDeadlineUtc,
            ),
            const SizedBox(height: 12),
            _PlaylistControlsCard(
              runtime: runtime,
              playlist: playlist,
              isPlaying: isPlaying,
              hasInFlight: hasInFlight,
              availableIntervals: availableIntervals,
            ),
            const SizedBox(height: 12),
            _ManualSelectionCard(
              runtime: runtime,
              playlist: playlist,
              selectedAssetId: primaryLane?.selectedAssetId,
              activeSlotAssetId: primaryLane?.activeSlot?.assetId,
              onAddPhoto: onAddPhoto,
            ),
            const SizedBox(height: 12),
            _DeliveryHistoryCard(
              playlist: playlist,
              lanes: lanes,
            ),
            if (runtime.verificationRecords.isNotEmpty) ...[
              const SizedBox(height: 12),
              _AdapterVerificationCard(
                records: runtime.verificationRecords,
              ),
            ],
          ],
        );
      },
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

class _PlatformCapabilityCard extends StatelessWidget {
  const _PlatformCapabilityCard({
    required this.capabilities,
    required this.lifecycleState,
    required this.armedDeadlineUtc,
  });

  final StudioPlatformConfig capabilities;
  final AppLifecycleState lifecycleState;
  final DateTime? armedDeadlineUtc;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final unsupported = capabilities.unsupportedTransports;

    return Card(
      key: const Key('playlist-platform-card'),
      child: Padding(
        padding: const EdgeInsets.all(16),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              children: [
                Text(
                  'Platform: ${capabilities.platformLabel}',
                  style: theme.textTheme.titleMedium,
                ),
                const Spacer(),
                Chip(
                  key: const Key('playlist-mirror-status-chip'),
                  label: Text(
                    capabilities.androidMirrorAvailable
                        ? 'Mirroring independent'
                        : 'Android mirroring absent',
                  ),
                ),
              ],
            ),
            const SizedBox(height: 8),
            Container(
              key: const Key('playlist-background-banner'),
              width: double.infinity,
              padding: const EdgeInsets.all(12),
              decoration: BoxDecoration(
                color: capabilities.hasBackgroundLimitation
                    ? theme.colorScheme.secondaryContainer
                    : theme.colorScheme.surfaceContainerHighest,
                borderRadius: BorderRadius.circular(8),
              ),
              child: Text(
                capabilities.backgroundLimitationSummary,
                style: theme.textTheme.bodyMedium,
              ),
            ),
            const SizedBox(height: 12),
            ValueListenableBuilder<String>(
              valueListenable: studioClockFormat,
              builder: (context, clockPref, _) => Text(
                'Lifecycle: ${lifecycleState.name} · '
                'Next wake: ${armedDeadlineUtc != null ? formatClockDateTime(armedDeadlineUtc!.toLocal(), clockFormatOverride: clockPref) : 'none'}',
                key: const Key('playlist-wake-status'),
                style: theme.textTheme.bodySmall,
              ),
            ),
            const SizedBox(height: 12),
            Wrap(
              spacing: 8,
              runSpacing: 8,
              children: [
                for (final t in capabilities.supportedTransports)
                  Chip(
                    key: Key('transport-supported-${t.kind.name}'),
                    label: Text(
                      t.support == TransportSupportState.foregroundOnly
                          ? '${t.label} (foreground)'
                          : t.label,
                    ),
                  ),
              ],
            ),
            if (unsupported.isNotEmpty) ...[
              const SizedBox(height: 12),
              Container(
                key: const Key('playlist-unsupported-transports'),
                width: double.infinity,
                padding: const EdgeInsets.all(10),
                decoration: BoxDecoration(
                  color: theme.colorScheme.surfaceContainerHighest,
                  borderRadius: BorderRadius.circular(8),
                ),
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Text(
                      'Not used on ${capabilities.platformLabel}:',
                      style: theme.textTheme.labelMedium,
                    ),
                    const SizedBox(height: 4),
                    for (final t in unsupported)
                      Text(
                        '• ${t.label}: '
                        '${t.limitationReason ?? 'Unavailable on this platform'}',
                        key: Key('transport-unsupported-${t.kind.name}'),
                        style: theme.textTheme.bodySmall,
                      ),
                  ],
                ),
              ),
            ],
          ],
        ),
      ),
    );
  }
}

class _PlaylistControlsCard extends StatelessWidget {
  const _PlaylistControlsCard({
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
    final theme = Theme.of(context);
    final intervals = <Duration>[
      ...availableIntervals,
      if (!availableIntervals.contains(playlist.interval)) playlist.interval,
    ];

    return Card(
      key: const Key('playlist-controls-card'),
      child: Padding(
        padding: const EdgeInsets.all(16),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Text(
              playlist.name.isEmpty ? playlist.id : playlist.name,
              style: theme.textTheme.titleMedium,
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
            const SizedBox(height: 12),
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
            const SizedBox(height: 16),
            Wrap(
              spacing: 8,
              runSpacing: 8,
              children: [
                if (!isPlaying)
                  FilledButton.icon(
                    key: const Key('playlist-play-button'),
                    onPressed: () => runtime.play(playlist.id),
                    icon: const Icon(Icons.play_arrow),
                    label: const Text('Play'),
                  )
                else
                  FilledButton.tonalIcon(
                    key: const Key('playlist-pause-button'),
                    onPressed: () => runtime.pause(playlist.id),
                    icon: const Icon(Icons.pause),
                    label: const Text('Pause'),
                  ),
                OutlinedButton.icon(
                  key: const Key('playlist-next-button'),
                  onPressed: () => runtime.next(playlist.id),
                  icon: const Icon(Icons.skip_next),
                  label: const Text('Next'),
                ),
                OutlinedButton.icon(
                  key: const Key('playlist-send-now-button'),
                  onPressed: () => runtime.sendNow(playlist.id),
                  icon: const Icon(Icons.send),
                  label: const Text('Send now'),
                ),
                if (hasInFlight)
                  TextButton.icon(
                    key: const Key('playlist-cancel-send-button'),
                    onPressed: () => runtime.cancelActiveSend(playlist.id),
                    icon: const Icon(Icons.cancel_outlined),
                    label: const Text('Cancel send'),
                  ),
              ],
            ),
          ],
        ),
      ),
    );
  }

  String _modeLabel(PlaylistPlaybackMode mode) => switch (mode) {
    PlaylistPlaybackMode.manual => 'Manual',
    PlaylistPlaybackMode.ordered => 'Ordered',
    PlaylistPlaybackMode.shuffle => 'Shuffle',
  };

  String _formatDuration(Duration duration) {
    if (duration.inHours >= 1 && duration.inMinutes % 60 == 0) {
      return '${duration.inHours}h';
    }
    if (duration.inMinutes >= 1 && duration.inSeconds % 60 == 0) {
      return '${duration.inMinutes}m';
    }
    return '${duration.inSeconds}s';
  }
}

class _ManualSelectionCard extends StatelessWidget {
  const _ManualSelectionCard({
    required this.runtime,
    required this.playlist,
    required this.selectedAssetId,
    required this.activeSlotAssetId,
    this.onAddPhoto,
  });

  final PlaylistRuntime runtime;
  final PlaylistDefinition playlist;
  final String? selectedAssetId;
  final String? activeSlotAssetId;
  final Future<void> Function()? onAddPhoto;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Card(
      key: const Key('playlist-assets-card'),
      child: Padding(
        padding: const EdgeInsets.all(16),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              children: [
                Expanded(
                  child: Text(
                    'Gallery assets',
                    style: theme.textTheme.titleMedium,
                  ),
                ),
                if (onAddPhoto != null)
                  OutlinedButton.icon(
                    key: const Key('playlist-add-photo-button'),
                    onPressed: () => onAddPhoto!.call(),
                    icon: const Icon(Icons.add_photo_alternate_outlined, size: 16),
                    label: const Text('Add Photo'),
                  ),
              ],
            ),
            const SizedBox(height: 8),
            if (playlist.assetIds.isEmpty)
              Text(
                'No photos in this playlist yet.',
                style: theme.textTheme.bodySmall,
              )
            else
              Wrap(
                spacing: 8,
                runSpacing: 8,
                children: [
                  for (final assetId in playlist.assetIds)
                    ChoiceChip(
                      key: Key('playlist-asset-$assetId'),
                      label: Text(
                        assetId == activeSlotAssetId
                            ? '$assetId (active)'
                            : assetId,
                      ),
                      selected: assetId == selectedAssetId,
                      onSelected: (_) =>
                          runtime.selectAsset(playlist.id, assetId),
                    ),
                ],
              ),
          ],
        ),
      ),
    );
  }
}

class _DeliveryHistoryCard extends StatelessWidget {
  const _DeliveryHistoryCard({
    required this.playlist,
    required this.lanes,
  });

  final PlaylistDefinition playlist;
  final List<ScheduleLaneState> lanes;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final rows = <({String targetId, TargetDeliveryRecord record, SlotTargetState? active})>[];

    for (final lane in lanes) {
      for (final targetId in lane.targetIds) {
        rows.add((
          targetId: targetId,
          record: lane.historyFor(targetId),
          active: lane.activeSlot?.targetStates[targetId],
        ));
      }
    }

    return Card(
      key: const Key('playlist-history-card'),
      child: Padding(
        padding: const EdgeInsets.all(16),
        child: ValueListenableBuilder<String>(
          valueListenable: studioClockFormat,
          builder: (context, clockPref, _) => Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text('Delivery history', style: theme.textTheme.titleMedium),
              const SizedBox(height: 8),
              if (rows.isEmpty)
                const Text('No targets assigned.')
              else
                for (final row in rows)
                  Padding(
                    padding: const EdgeInsets.only(bottom: 10),
                    child: Column(
                      key: Key('playlist-history-target-${row.targetId}'),
                      crossAxisAlignment: CrossAxisAlignment.start,
                      children: [
                        Text(
                          '${row.targetId} (${row.active?.phase.name ?? 'idle'})',
                          style: theme.textTheme.titleSmall,
                        ),
                        Text(
                          'Last attempted: '
                          '${_formatEntry(row.record.lastAttemptedAssetId, row.record.lastAttemptedAtUtc, row.record.lastAttemptedSlotId, clockPref)}',
                          key: Key('history-attempted-${row.targetId}'),
                          style: theme.textTheme.bodySmall,
                        ),
                        Text(
                          'Last completed: '
                          '${_formatEntry(row.record.lastCompletedAssetId, row.record.lastCompletedAtUtc, row.record.lastCompletedSlotId, clockPref)}',
                          key: Key('history-completed-${row.targetId}'),
                          style: theme.textTheme.bodySmall,
                        ),
                        if (row.record.lastError != null)
                          Text(
                            'Last error: ${row.record.lastError}',
                            key: Key('history-error-${row.targetId}'),
                            style: theme.textTheme.bodySmall?.copyWith(
                              color: theme.colorScheme.error,
                            ),
                          ),
                      ],
                    ),
                  ),
            ],
          ),
        ),
      ),
    );
  }

  String _formatEntry(
    String? assetId,
    DateTime? atUtc,
    int? slotId,
    String clockPref,
  ) {
    if (assetId == null) return 'none';
    final slotLabel = slotId == null ? '' : ' (slot #$slotId)';
    final timeLabel = atUtc == null
        ? ''
        : ' @ ${formatClockDateTime(atUtc.toLocal(), clockFormatOverride: clockPref)}';
    return '$assetId$slotLabel$timeLabel';
  }
}

class _AdapterVerificationCard extends StatelessWidget {
  const _AdapterVerificationCard({required this.records});

  final List<PlatformSendVerificationRecord> records;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final physical = records
        .where((r) => r.evidenceKind == VerificationEvidenceKind.physical)
        .length;
    final simulator = records
        .where((r) => r.evidenceKind == VerificationEvidenceKind.simulator)
        .length;
    final scripted = records
        .where((r) => r.evidenceKind == VerificationEvidenceKind.scripted)
        .length;
    return Card(
      key: const Key('playlist-verification-card'),
      child: Padding(
        padding: const EdgeInsets.all(16),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Text(
              'Adapter send verification',
              style: theme.textTheme.titleMedium,
            ),
            const SizedBox(height: 8),
            Text(
              'Physical: $physical · Simulator: $simulator · Scripted: $scripted',
              key: const Key('playlist-verification-counts'),
              style: theme.textTheme.bodyMedium,
            ),
            if (records.isNotEmpty) ...[
              const SizedBox(height: 8),
              for (var i = 0; i < records.length; i++)
                Padding(
                  padding: const EdgeInsets.only(top: 2),
                  child: Text(
                    '${records[i].platform.displayName} · '
                    '${records[i].transportKind.name} · '
                    '${records[i].evidenceKind.name} · '
                    '${records[i].outcomeKind.name}',
                    key: Key('playlist-verification-record-$i'),
                    style: theme.textTheme.bodySmall,
                  ),
                ),
            ],
          ],
        ),
      ),
    );
  }
}
