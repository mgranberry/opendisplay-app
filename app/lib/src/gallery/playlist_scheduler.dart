import 'dart:async';
import 'dart:math';

import 'package:flutter/foundation.dart';

import 'gallery_asset_store.dart';
import 'gallery_settings.dart';
import 'playlist_models.dart';
import 'playlist_transport.dart';

/// Base class for observable scheduler events and diagnostics (`OD-52`).
@immutable
sealed class PlaylistEvent {
  const PlaylistEvent({required this.atUtc, required this.laneId});

  final DateTime atUtc;
  final String laneId;
}

final class SlotPersistedEvent extends PlaylistEvent {
  const SlotPersistedEvent({
    required super.atUtc,
    required super.laneId,
    required this.slotId,
    required this.assetId,
    required this.trigger,
  });

  final int slotId;
  final String assetId;
  final SlotTrigger trigger;
}

final class TargetAttemptStartedEvent extends PlaylistEvent {
  const TargetAttemptStartedEvent({
    required super.atUtc,
    required super.laneId,
    required this.slotId,
    required this.attemptId,
    required this.targetId,
    required this.assetId,
  });

  final int slotId;
  final int attemptId;
  final String targetId;
  final String assetId;
}

final class TargetRefreshCompletedEvent extends PlaylistEvent {
  const TargetRefreshCompletedEvent({
    required super.atUtc,
    required super.laneId,
    required this.slotId,
    required this.attemptId,
    required this.targetId,
    required this.assetId,
  });

  final int slotId;
  final int attemptId;
  final String targetId;
  final String assetId;
}

final class TargetAckWithoutRefreshEvent extends PlaylistEvent {
  const TargetAckWithoutRefreshEvent({
    required super.atUtc,
    required super.laneId,
    required this.slotId,
    required this.attemptId,
    required this.targetId,
    required this.assetId,
    required this.reason,
  });

  final int slotId;
  final int attemptId;
  final String targetId;
  final String assetId;
  final String reason;
}

final class TargetRetryableFailureEvent extends PlaylistEvent {
  const TargetRetryableFailureEvent({
    required super.atUtc,
    required super.laneId,
    required this.slotId,
    required this.targetId,
    required this.assetId,
    required this.reason,
  });

  final int slotId;
  final String targetId;
  final String assetId;
  final String reason;
}

final class TargetTerminalFailureEvent extends PlaylistEvent {
  const TargetTerminalFailureEvent({
    required super.atUtc,
    required super.laneId,
    required this.slotId,
    required this.targetId,
    required this.assetId,
    required this.reason,
  });

  final int slotId;
  final String targetId;
  final String assetId;
  final String reason;
}

final class AssetUnavailableEvent extends PlaylistEvent {
  const AssetUnavailableEvent({
    required super.atUtc,
    required super.laneId,
    required this.playlistId,
    required this.assetId,
    required this.availability,
    required this.reason,
  });

  final String playlistId;
  final String assetId;
  final AssetAvailability availability;
  final String reason;
}

final class AdmissionDeniedEvent extends PlaylistEvent {
  const AdmissionDeniedEvent({
    required super.atUtc,
    required super.laneId,
    required this.slotId,
    required this.targetId,
    required this.reason,
  });

  final int slotId;
  final String targetId;
  final String reason;
}

final class StaleCompletionIgnoredEvent extends PlaylistEvent {
  const StaleCompletionIgnoredEvent({
    required super.atUtc,
    required super.laneId,
    required this.slotId,
    required this.attemptId,
    required this.targetId,
    required this.outcome,
  });

  final int slotId;
  final int attemptId;
  final String targetId;
  final TransportSendOutcome outcome;
}

final class MissedSlotsSkippedEvent extends PlaylistEvent {
  const MissedSlotsSkippedEvent({
    required super.atUtc,
    required super.laneId,
    required this.missedCount,
    required this.nextDeadlineUtc,
  });

  final int missedCount;
  final DateTime nextDeadlineUtc;
}

final class ClockAdjustedEvent extends PlaylistEvent {
  const ClockAdjustedEvent({
    required super.atUtc,
    required super.laneId,
    required this.previousNextDeadlineUtc,
    required this.newNextDeadlineUtc,
  });

  final DateTime previousNextDeadlineUtc;
  final DateTime newNextDeadlineUtc;
}

final class SlotCancelledEvent extends PlaylistEvent {
  const SlotCancelledEvent({
    required super.atUtc,
    required super.laneId,
    required this.slotId,
    required this.reason,
  });

  final int slotId;
  final String reason;
}

/// Pure, portable, deterministic gallery playlist playback & scheduling engine
/// (`OD-52`).
///
/// Single authoritative owner of:
/// - ordered cycling & cycle-exhausting shuffle without repeats
/// - persisting slot choice before fan-out so retries/restarts never re-draw
/// - group-synchronized slots vs independent per-tag schedules
/// - play, pause, next, cancel, and Send-now (leaving next slot unchanged by default)
/// - missed-slot skipping (zero catch-up burst, zero double advancement)
/// - forward and backward clock jump handling
/// - per-target `lastAttempted` vs `lastCompleted` separation (transport ACK
///   alone never marks refresh completed)
/// - strict `(laneId, slotId, attemptId)` correlation dropping stale completions
class PlaylistScheduler {
  PlaylistScheduler({
    required PlaylistClock clock,
    required GalleryAssetStore assetStore,
    required PlaylistTransport transport,
    required PlaylistStateStore stateStore,
    required HostAdmissionGate admissionGate,
    required Map<String, TargetDisplayProfile> targetProfiles,
    Random? random,
    bool restoreFromStore = true,
  }) : _clock = clock, // ignore: prefer_initializing_formals
       _assetStore = assetStore, // ignore: prefer_initializing_formals
       _transport = transport, // ignore: prefer_initializing_formals
       _stateStore = stateStore, // ignore: prefer_initializing_formals
       _admissionGate = admissionGate, // ignore: prefer_initializing_formals
       _targetProfiles = Map.of(targetProfiles),
       _random = random ?? Random(0) {
    if (restoreFromStore) {
      restore();
    }
  }

  final PlaylistClock _clock;
  final GalleryAssetStore _assetStore;
  final PlaylistTransport _transport;
  final PlaylistStateStore _stateStore;
  final HostAdmissionGate _admissionGate;
  final Map<String, TargetDisplayProfile> _targetProfiles;
  final Random _random;

  final Map<String, PlaylistDefinition> _playlists = {};
  final Map<String, ScheduleLaneState> _lanes = {};
  final Map<int, _InFlightAttempt> _inFlightAttempts = {};
  final List<PlaylistEvent> _events = [];

  int _nextSlotId = 1;
  int _nextAttemptId = 1;

  /// Canonical lane ID for a group-scoped playlist.
  static String groupLaneId(String playlistId) => playlistId;

  /// Canonical lane ID for an independent per-tag schedule lane.
  static String targetLaneId(String playlistId, String targetId) =>
      '$playlistId::$targetId';

  List<PlaylistEvent> get events => List.unmodifiable(_events);

  void clearEvents() => _events.clear();

  PlaylistDefinition? playlistOf(String playlistId) => _playlists[playlistId];

  ScheduleLaneState? laneOf(String laneId) => _lanes[laneId];

  Map<String, ScheduleLaneState> get lanes => Map.unmodifiable(_lanes);

  TargetDisplayProfile? targetProfileOf(String targetId) =>
      _targetProfiles[targetId];

  void registerTargetProfile(TargetDisplayProfile profile) {
    _targetProfiles[profile.targetId] = profile;
  }

  /// Resolves effective render settings for `(playlistId, assetId, targetId)`
  /// through the single `OD-150` resolver used by both preview and upload.
  ResolvedImageSettings resolveSettingsForTarget({
    required String playlistId,
    required String assetId,
    required String targetId,
  }) {
    final playlist = _playlists[playlistId];
    if (playlist == null) {
      throw StateError('Unknown playlist "$playlistId"');
    }
    final profile = _targetProfiles[targetId];
    if (profile == null) {
      throw StateError('Unknown target profile "$targetId"');
    }
    return resolveImageSettings(
      targetProfile: profile,
      groupSettings: playlist.groupSettings,
      imageOverride:
          playlist.imageOverrides[assetId] ?? ImageRenderOverrides.empty,
    );
  }

  /// Registers or updates a playlist definition, preserving any persisted lane
  /// state while reconciling target lists and shuffle bags.
  void registerPlaylist(PlaylistDefinition playlist) {
    _playlists[playlist.id] = playlist;
    final desiredLaneIds = <String>{};

    if (playlist.scheduleScope == PlaylistScheduleScope.group) {
      final laneId = groupLaneId(playlist.id);
      desiredLaneIds.add(laneId);
      _upsertLane(
        laneId: laneId,
        playlist: playlist,
        targetIds: List.unmodifiable(playlist.targetIds),
      );
    } else {
      for (final targetId in playlist.targetIds) {
        final laneId = targetLaneId(playlist.id, targetId);
        desiredLaneIds.add(laneId);
        _upsertLane(
          laneId: laneId,
          playlist: playlist,
          targetIds: List.unmodifiable([targetId]),
        );
      }
    }

    // Remove obsolete lanes for this playlist if targets or scope changed.
    final toRemove = _lanes.values
        .where(
          (l) => l.playlistId == playlist.id && !desiredLaneIds.contains(l.laneId),
        )
        .map((l) => l.laneId)
        .toList(growable: false);
    for (final laneId in toRemove) {
      _cancelInFlightForLane(laneId, reason: 'lane_removed');
      _lanes.remove(laneId);
    }

    _persist();
  }

  /// Updates an existing playlist's editable fields (group defaults, per-image
  /// overrides, asset list, targets, interval, mode).
  void updatePlaylist(PlaylistDefinition updated) => registerPlaylist(updated);

  /// Removes a playlist and cancels any in-flight sends for its lanes.
  void removePlaylist(String playlistId) {
    _playlists.remove(playlistId);
    final laneIds = _lanes.values
        .where((l) => l.playlistId == playlistId)
        .map((l) => l.laneId)
        .toList(growable: false);
    for (final laneId in laneIds) {
      _cancelInFlightForLane(laneId, reason: 'playlist_removed');
      _lanes.remove(laneId);
    }
    _persist();
  }

  /// Manually selects an asset without sending immediately.
  void selectAsset(
    String playlistId,
    String assetId, {
    String? targetId,
  }) {
    final playlist = _requirePlaylist(playlistId);
    if (!playlist.assetIds.contains(assetId)) {
      throw ArgumentError.value(
        assetId,
        'assetId',
        'Asset is not in playlist "$playlistId"',
      );
    }
    for (final laneId in _matchingLaneIds(playlistId, targetId: targetId)) {
      final lane = _lanes[laneId]!;
      _lanes[laneId] = lane.copyWith(selectedAssetId: assetId);
    }
    _persist();
  }

  /// Starts or resumes periodic playback for [playlistId] (or one [targetId]
  /// lane in `independentPerTag` mode).
  ///
  /// When resuming after missed slots, missed intervals are skipped rather than
  /// replayed in a catch-up burst. Set [triggerImmediately] to start an initial
  /// slot right away when starting from a fresh unanchored state.
  Future<void> play(
    String playlistId, {
    String? targetId,
    bool triggerImmediately = false,
  }) async {
    final playlist = _requirePlaylist(playlistId);
    final now = _clock.nowUtc();
    final immediateLanes = <String>[];

    for (final laneId in _matchingLaneIds(playlistId, targetId: targetId)) {
      final lane = _lanes[laneId]!;
      final interval = _intervalForLane(playlist, lane);

      if (lane.anchorUtc == null || lane.nextDeadlineUtc == null) {
        final nextDeadline = interval > Duration.zero
            ? now.add(interval)
            : null;
        _lanes[laneId] = lane.copyWith(
          status: PlaylistRunState.playing,
          anchorUtc: now,
          nextDeadlineUtc: nextDeadline,
        );
        if (triggerImmediately) {
          immediateLanes.add(laneId);
        }
      } else {
        // Resuming an existing anchored lane.
        _lanes[laneId] = lane.copyWith(status: PlaylistRunState.playing);
      }
    }

    _persist();

    if (immediateLanes.isNotEmpty) {
      final futures = <Future<void>>[];
      for (final laneId in immediateLanes) {
        final lane = _lanes[laneId]!;
        final nextDeadline = lane.nextDeadlineUtc;
        futures.add(
          _startScheduledSlot(
            playlist: playlist,
            laneId: laneId,
            slotExpiresAtUtc: nextDeadline,
          ),
        );
      }
      await Future.wait(futures);
    }
  }

  /// Pauses playback and cancels any active in-flight sends for [playlistId]
  /// (or one [targetId] lane). Any late completions for cancelled attempts are
  /// dropped as stale.
  void pause(String playlistId, {String? targetId}) {
    _requirePlaylist(playlistId);
    for (final laneId in _matchingLaneIds(playlistId, targetId: targetId)) {
      _cancelInFlightForLane(laneId, reason: 'paused');
      final lane = _lanes[laneId]!;
      final slot = lane.activeSlot;
      ActiveSlotState? updatedSlot;
      if (slot != null) {
        final updatedTargets = <String, SlotTargetState>{
          for (final entry in slot.targetStates.entries)
            entry.key: entry.value.isTerminal
                ? entry.value
                : entry.value.copyWith(
                    phase: SlotTargetPhase.terminalFailure,
                    clearAttemptId: true,
                    lastError: 'paused',
                  ),
        };
        updatedSlot = slot.copyWith(
          targetStates: Map.unmodifiable(updatedTargets),
        );
      }
      _lanes[laneId] = lane.copyWith(
        status: PlaylistRunState.paused,
        activeSlot: updatedSlot,
      );
    }
    _persist();
  }

  /// Cancels any active/in-flight send for [playlistId] without pausing future
  /// scheduled slots. Late completions for cancelled attempts are dropped as
  /// stale.
  void cancelActiveSend(String playlistId, {String? targetId}) {
    _requirePlaylist(playlistId);
    for (final laneId in _matchingLaneIds(playlistId, targetId: targetId)) {
      final lane = _lanes[laneId]!;
      final slot = lane.activeSlot;
      _cancelInFlightForLane(laneId, reason: 'cancelled');
      if (slot != null) {
        final updatedTargets = <String, SlotTargetState>{
          for (final entry in slot.targetStates.entries)
            entry.key: entry.value.isTerminal
                ? entry.value
                : entry.value.copyWith(
                    phase: SlotTargetPhase.terminalFailure,
                    clearAttemptId: true,
                    lastError: 'cancelled',
                  ),
        };
        _lanes[laneId] = lane.copyWith(
          activeSlot: slot.copyWith(
            targetStates: Map.unmodifiable(updatedTargets),
          ),
        );
        _emit(
          SlotCancelledEvent(
            atUtc: _clock.nowUtc(),
            laneId: laneId,
            slotId: slot.slotId,
            reason: 'cancelled',
          ),
        );
      }
    }
    _persist();
  }

  /// Advances to the next image immediately and fans out to targets.
  ///
  /// Leaves `nextDeadlineUtc` unchanged unless [resetSchedule] is `true`.
  Future<void> next(
    String playlistId, {
    String? targetId,
    bool? resetSchedule,
  }) async {
    final playlist = _requirePlaylist(playlistId);
    final shouldReset = resetSchedule ?? playlist.sendNowResetsSchedule;
    final futures = <Future<void>>[];

    for (final laneId in _matchingLaneIds(playlistId, targetId: targetId)) {
      _cancelInFlightForLane(laneId, reason: 'superseded_by_next');
      final lane = _lanes[laneId]!;
      if (shouldReset) {
        final interval = _intervalForLane(playlist, lane);
        final now = _clock.nowUtc();
        _lanes[laneId] = lane.copyWith(
          anchorUtc: now,
          nextDeadlineUtc: interval > Duration.zero ? now.add(interval) : null,
        );
      }
      final currentLane = _lanes[laneId]!;
      final assetId = _drawNextAvailableAsset(
        playlist: playlist,
        laneId: laneId,
        forceAdvanceIfManual: true,
      );
      if (assetId == null) {
        _persist();
        continue;
      }
      futures.add(
        _createAndFanOutSlot(
          playlist: playlist,
          laneId: laneId,
          assetId: assetId,
          trigger: SlotTrigger.manualNext,
          slotExpiresAtUtc: currentLane.nextDeadlineUtc,
        ),
      );
    }

    await Future.wait(futures);
  }

  /// Immediately sends [assetId] (or the lane's currently selected asset, or
  /// draws one if none is selected).
  ///
  /// By default (`playlist.sendNowResetsSchedule == false`), leaves the next
  /// scheduled slot deadline and anchor completely unchanged (`OD-52`).
  Future<void> sendNow(
    String playlistId, {
    String? assetId,
    String? targetId,
    bool? resetSchedule,
  }) async {
    final playlist = _requirePlaylist(playlistId);
    final shouldReset = resetSchedule ?? playlist.sendNowResetsSchedule;
    final futures = <Future<void>>[];

    for (final laneId in _matchingLaneIds(playlistId, targetId: targetId)) {
      _cancelInFlightForLane(laneId, reason: 'superseded_by_send_now');
      var lane = _lanes[laneId]!;
      if (shouldReset) {
        final interval = _intervalForLane(playlist, lane);
        final now = _clock.nowUtc();
        lane = lane.copyWith(
          anchorUtc: now,
          nextDeadlineUtc: interval > Duration.zero ? now.add(interval) : null,
        );
        _lanes[laneId] = lane;
      }

      String? chosen = assetId ?? lane.selectedAssetId;
      chosen ??= _drawNextAvailableAsset(
        playlist: playlist,
        laneId: laneId,
        forceAdvanceIfManual: true,
      );
      if (chosen == null) {
        _persist();
        continue;
      }

      futures.add(
        _createAndFanOutSlot(
          playlist: playlist,
          laneId: laneId,
          assetId: chosen,
          trigger: SlotTrigger.manualSendNow,
          slotExpiresAtUtc: _lanes[laneId]!.nextDeadlineUtc,
        ),
      );
    }

    await Future.wait(futures);
  }

  /// Evaluates all registered lanes at the current injected clock time:
  /// - handles backward clock jumps without double advancement or starvation
  /// - skips missed intervals on forward jump or resume (zero catch-up burst)
  /// - starts at most one due scheduled slot per lane
  /// - retries incomplete/offline/pending targets within an active slot using
  ///   the persisted slot choice (never re-drawing)
  Future<void> tick() async {
    final now = _clock.nowUtc();
    final futures = <Future<void>>[];
    final laneIds = List<String>.of(_lanes.keys);

    for (final laneId in laneIds) {
      final lane = _lanes[laneId];
      if (lane == null) continue;
      final playlist = _playlists[lane.playlistId];
      if (playlist == null) continue;

      final interval = _intervalForLane(playlist, lane);
      final isPeriodic =
          lane.status == PlaylistRunState.playing &&
          playlist.playbackMode != PlaylistPlaybackMode.manual &&
          interval > Duration.zero;

      if (isPeriodic && lane.nextDeadlineUtc != null) {
        final deadline = lane.nextDeadlineUtc!;

        // 1. Backward clock jump beyond one interval: re-anchor cleanly without
        //    double advancement or immediate trigger.
        if (deadline.difference(now) > interval) {
          final newDeadline = now.add(interval);
          final updatedSlot = lane.activeSlot?.copyWith(
            slotExpiresAtUtc: newDeadline,
          );
          _lanes[laneId] = lane.copyWith(
            anchorUtc: now,
            nextDeadlineUtc: newDeadline,
            activeSlot: updatedSlot,
          );
          _emit(
            ClockAdjustedEvent(
              atUtc: now,
              laneId: laneId,
              previousNextDeadlineUtc: deadline,
              newNextDeadlineUtc: newDeadline,
            ),
          );
          _persist();
          // Still allow retrying incomplete targets in the current slot below.
        } else if (!now.isBefore(deadline)) {
          // 2. Due slot (or forward jump / resume after missed slots).
          final elapsedMs = now.difference(deadline).inMilliseconds;
          final intervalMs = interval.inMilliseconds;
          final missedCount = elapsedMs ~/ intervalMs;
          final nextDeadline = deadline.add(
            Duration(milliseconds: (missedCount + 1) * intervalMs),
          );

          if (missedCount > 0) {
            _emit(
              MissedSlotsSkippedEvent(
                atUtc: now,
                laneId: laneId,
                missedCount: missedCount,
                nextDeadlineUtc: nextDeadline,
              ),
            );
          }

          _cancelInFlightForLane(laneId, reason: 'slot_expired');
          _lanes[laneId] = lane.copyWith(nextDeadlineUtc: nextDeadline);

          futures.add(
            _startScheduledSlot(
              playlist: playlist,
              laneId: laneId,
              slotExpiresAtUtc: nextDeadline,
            ),
          );
          continue;
        }
      }

      // 3. Retry incomplete targets within the still-active slot (e.g. after
      //    restart mid-fan-out, offline target, or prior admission denial).
      final currentLane = _lanes[laneId]!;
      final activeSlot = currentLane.activeSlot;
      if (activeSlot != null &&
          currentLane.status == PlaylistRunState.playing) {
        final withinSlot =
            activeSlot.slotExpiresAtUtc == null ||
            now.isBefore(activeSlot.slotExpiresAtUtc!);
        final hasRetryable = activeSlot.targetStates.values.any(
          (t) => t.needsDelivery,
        );
        if (withinSlot && hasRetryable) {
          futures.add(_fanOutPendingTargets(playlist: playlist, laneId: laneId));
        }
      }
    }

    await Future.wait(futures);
  }

  /// Explicitly retries any pending or retryable-failure targets in still-open
  /// active slots without advancing the schedule.
  Future<void> retryPending({String? playlistId, String? targetId}) async {
    final now = _clock.nowUtc();
    final futures = <Future<void>>[];
    final laneIds = playlistId == null
        ? List<String>.of(_lanes.keys)
        : _matchingLaneIds(playlistId, targetId: targetId);

    for (final laneId in laneIds) {
      final lane = _lanes[laneId];
      if (lane == null) continue;
      final playlist = _playlists[lane.playlistId];
      if (playlist == null) continue;
      final activeSlot = lane.activeSlot;
      if (activeSlot == null) continue;
      final withinSlot =
          activeSlot.slotExpiresAtUtc == null ||
          now.isBefore(activeSlot.slotExpiresAtUtc!);
      if (!withinSlot) continue;
      if (activeSlot.targetStates.values.any((t) => t.needsDelivery)) {
        futures.add(_fanOutPendingTargets(playlist: playlist, laneId: laneId));
      }
    }

    await Future.wait(futures);
  }

  /// Produces a complete serializable snapshot of scheduler state.
  PlaylistSchedulerSnapshot snapshot() => PlaylistSchedulerSnapshot(
    nextSlotId: _nextSlotId,
    nextAttemptId: _nextAttemptId,
    lanes: Map.unmodifiable(_lanes),
  );

  /// Restores persisted state from [PlaylistStateStore], normalizing any
  /// pre-restart `inFlight` targets back to `pending` so they resume cleanly
  /// with the same persisted slot choice.
  void restore() {
    final loaded = _stateStore.load();
    if (loaded == null) return;
    _nextSlotId = loaded.nextSlotId;
    _nextAttemptId = loaded.nextAttemptId;
    _lanes.clear();
    for (final entry in loaded.lanes.entries) {
      final lane = entry.value;
      final slot = lane.activeSlot;
      if (slot != null && slot.hasInFlightTargets) {
        final normalizedTargets = <String, SlotTargetState>{
          for (final t in slot.targetStates.entries)
            t.key: t.value.phase == SlotTargetPhase.inFlight
                ? t.value.copyWith(
                    phase: SlotTargetPhase.pending,
                    clearAttemptId: true,
                  )
                : t.value,
        };
        _lanes[entry.key] = lane.copyWith(
          activeSlot: slot.copyWith(
            targetStates: Map.unmodifiable(normalizedTargets),
          ),
        );
      } else {
        _lanes[entry.key] = lane;
      }
    }
  }

  // ---------------------------------------------------------------------------
  // Internal helpers
  // ---------------------------------------------------------------------------

  PlaylistDefinition _requirePlaylist(String playlistId) {
    final playlist = _playlists[playlistId];
    if (playlist == null) {
      throw StateError('Unknown playlist "$playlistId"');
    }
    return playlist;
  }

  List<String> _matchingLaneIds(String playlistId, {String? targetId}) {
    final playlist = _requirePlaylist(playlistId);
    if (playlist.scheduleScope == PlaylistScheduleScope.group) {
      final laneId = groupLaneId(playlistId);
      return _lanes.containsKey(laneId) ? [laneId] : const [];
    }
    if (targetId != null) {
      final laneId = targetLaneId(playlistId, targetId);
      return _lanes.containsKey(laneId) ? [laneId] : const [];
    }
    return [
      for (final tid in playlist.targetIds)
        if (_lanes.containsKey(targetLaneId(playlistId, tid)))
          targetLaneId(playlistId, tid),
    ];
  }

  Duration _intervalForLane(
    PlaylistDefinition playlist,
    ScheduleLaneState lane,
  ) {
    if (playlist.scheduleScope == PlaylistScheduleScope.independentPerTag &&
        lane.targetIds.length == 1) {
      return playlist.intervalForTarget(lane.targetIds.first);
    }
    return playlist.interval;
  }

  void _upsertLane({
    required String laneId,
    required PlaylistDefinition playlist,
    required List<String> targetIds,
  }) {
    final existing = _lanes[laneId];
    if (existing == null) {
      _lanes[laneId] = ScheduleLaneState(
        laneId: laneId,
        playlistId: playlist.id,
        targetIds: targetIds,
      );
      return;
    }

    // Reconcile shuffle bag & ordered cursor against updated asset list.
    final validAssets = playlist.assetIds.toSet();
    final filteredBag = existing.shuffleBag
        .where(validAssets.contains)
        .toList(growable: false);
    final reconciledCursor = playlist.assetIds.isEmpty
        ? 0
        : existing.orderedCursor % playlist.assetIds.length;

    _lanes[laneId] = existing.copyWith(
      targetIds: targetIds,
      orderedCursor: reconciledCursor,
      shuffleBag: List.unmodifiable(filteredBag),
    );
  }

  Future<void> _startScheduledSlot({
    required PlaylistDefinition playlist,
    required String laneId,
    required DateTime? slotExpiresAtUtc,
  }) async {
    final assetId = _drawNextAvailableAsset(
      playlist: playlist,
      laneId: laneId,
      forceAdvanceIfManual: false,
    );
    if (assetId == null) {
      _persist();
      return;
    }
    await _createAndFanOutSlot(
      playlist: playlist,
      laneId: laneId,
      assetId: assetId,
      trigger: SlotTrigger.scheduled,
      slotExpiresAtUtc: slotExpiresAtUtc,
    );
  }

  /// Draws the next available asset according to `playlist.playbackMode`,
  /// reporting any missing/expired assets without blocking healthy queues.
  String? _drawNextAvailableAsset({
    required PlaylistDefinition playlist,
    required String laneId,
    required bool forceAdvanceIfManual,
  }) {
    final assets = playlist.assetIds;
    if (assets.isEmpty) return null;

    final mode =
        (playlist.playbackMode == PlaylistPlaybackMode.manual &&
            forceAdvanceIfManual)
        ? PlaylistPlaybackMode.ordered
        : playlist.playbackMode;

    if (mode == PlaylistPlaybackMode.manual) {
      final selected = _lanes[laneId]!.selectedAssetId ?? assets.first;
      final availability = _assetStore.availabilityOf(selected);
      if (availability != AssetAvailability.available) {
        _emit(
          AssetUnavailableEvent(
            atUtc: _clock.nowUtc(),
            laneId: laneId,
            playlistId: playlist.id,
            assetId: selected,
            availability: availability,
            reason: 'Selected asset "$selected" is ${availability.name}',
          ),
        );
        return null;
      }
      return selected;
    }

    // Try at most assets.length candidates so we never loop forever if all
    // assets in a playlist are missing/expired.
    for (var tried = 0; tried < assets.length; tried++) {
      final candidate = mode == PlaylistPlaybackMode.ordered
          ? _drawOrdered(playlist, laneId)
          : _drawShuffle(playlist, laneId);
      final availability = _assetStore.availabilityOf(candidate);
      if (availability == AssetAvailability.available) {
        return candidate;
      }
      _emit(
        AssetUnavailableEvent(
          atUtc: _clock.nowUtc(),
          laneId: laneId,
          playlistId: playlist.id,
          assetId: candidate,
          availability: availability,
          reason: 'Asset "$candidate" is ${availability.name}',
        ),
      );
    }

    return null;
  }

  String _drawOrdered(PlaylistDefinition playlist, String laneId) {
    final lane = _lanes[laneId]!;
    final assets = playlist.assetIds;
    final idx = lane.orderedCursor % assets.length;
    final chosen = assets[idx];
    final nextCursor = (idx + 1) % assets.length;
    _lanes[laneId] = lane.copyWith(orderedCursor: nextCursor);
    return chosen;
  }

  String _drawShuffle(PlaylistDefinition playlist, String laneId) {
    final lane = _lanes[laneId]!;
    final assets = playlist.assetIds;
    var bag = List<String>.of(lane.shuffleBag);
    var cycleCount = lane.shuffleCycleCount;

    if (bag.isEmpty) {
      bag = List<String>.of(assets);
      // Fisher-Yates shuffle with injected deterministic RNG.
      for (var i = bag.length - 1; i > 0; i--) {
        final j = _random.nextInt(i + 1);
        final tmp = bag[i];
        bag[i] = bag[j];
        bag[j] = tmp;
      }
      cycleCount++;
    }

    final chosen = bag.removeAt(0);
    _lanes[laneId] = lane.copyWith(
      shuffleBag: List.unmodifiable(bag),
      shuffleCycleCount: cycleCount,
    );
    return chosen;
  }

  /// Creates and PERSISTS the slot BEFORE starting any fan-out so retries and
  /// restarts never re-draw a different image.
  Future<void> _createAndFanOutSlot({
    required PlaylistDefinition playlist,
    required String laneId,
    required String assetId,
    required SlotTrigger trigger,
    required DateTime? slotExpiresAtUtc,
  }) async {
    final lane = _lanes[laneId]!;
    final now = _clock.nowUtc();
    final slotId = _nextSlotId++;

    final initialTargets = Map<String, SlotTargetState>.unmodifiable({
      for (final targetId in lane.targetIds)
        targetId: const SlotTargetState(phase: SlotTargetPhase.pending),
    });

    final slot = ActiveSlotState(
      slotId: slotId,
      assetId: assetId,
      slotStartedAtUtc: now,
      slotExpiresAtUtc: slotExpiresAtUtc,
      trigger: trigger,
      targetStates: initialTargets,
    );

    _lanes[laneId] = lane.copyWith(
      selectedAssetId: assetId,
      activeSlot: slot,
    );

    // Persist BEFORE fan-out so crashes/retries keep the exact same choice.
    _persist();
    _emit(
      SlotPersistedEvent(
        atUtc: now,
        laneId: laneId,
        slotId: slotId,
        assetId: assetId,
        trigger: trigger,
      ),
    );

    await _fanOutPendingTargets(playlist: playlist, laneId: laneId);
  }

  Future<void> _fanOutPendingTargets({
    required PlaylistDefinition playlist,
    required String laneId,
  }) async {
    final lane = _lanes[laneId];
    final slot = lane?.activeSlot;
    if (lane == null || slot == null) return;

    final pendingTargets = slot.targetStates.entries
        .where((e) => e.value.needsDelivery)
        .map((e) => e.key)
        .toList(growable: false);
    if (pendingTargets.isEmpty) return;

    final loadResult = await _assetStore.loadAsset(slot.assetId);

    // Re-check that the slot was not superseded/cancelled while loading bytes.
    final postLoadLane = _lanes[laneId];
    final postLoadSlot = postLoadLane?.activeSlot;
    if (postLoadLane == null ||
        postLoadSlot == null ||
        postLoadSlot.slotId != slot.slotId) {
      return;
    }

    if (!loadResult.isAvailable) {
      final now = _clock.nowUtc();
      final reason =
          loadResult.reason ?? 'Asset "${slot.assetId}" unavailable';
      _emit(
        AssetUnavailableEvent(
          atUtc: now,
          laneId: laneId,
          playlistId: playlist.id,
          assetId: slot.assetId,
          availability: loadResult.availability,
          reason: reason,
        ),
      );
      final updatedTargets = Map<String, SlotTargetState>.of(
        postLoadSlot.targetStates,
      );
      final updatedHistory = Map<String, TargetDeliveryRecord>.of(
        postLoadLane.perTargetHistory,
      );
      for (final targetId in pendingTargets) {
        final current = updatedTargets[targetId];
        if (current == null || !current.needsDelivery) continue;
        updatedTargets[targetId] = current.copyWith(
          phase: SlotTargetPhase.terminalFailure,
          clearAttemptId: true,
          attemptCount: current.attemptCount + 1,
          lastError: reason,
        );
        final prevHistory =
            updatedHistory[targetId] ?? TargetDeliveryRecord.empty;
        updatedHistory[targetId] = prevHistory
            .recordAttempt(assetId: slot.assetId, atUtc: now, slotId: slot.slotId)
            .recordFailure(reason);
        _emit(
          TargetTerminalFailureEvent(
            atUtc: now,
            laneId: laneId,
            slotId: slot.slotId,
            targetId: targetId,
            assetId: slot.assetId,
            reason: reason,
          ),
        );
      }
      _lanes[laneId] = postLoadLane.copyWith(
        activeSlot: postLoadSlot.copyWith(
          targetStates: Map.unmodifiable(updatedTargets),
        ),
        perTargetHistory: Map.unmodifiable(updatedHistory),
      );
      _persist();
      return;
    }

    final assetBytes = loadResult.bytes!;
    final deliveryFutures = <Future<void>>[];

    for (final targetId in pendingTargets) {
      final future = _deliverToTarget(
        playlist: playlist,
        laneId: laneId,
        slotId: slot.slotId,
        assetId: slot.assetId,
        assetBytes: assetBytes,
        trigger: slot.trigger,
        targetId: targetId,
      );
      if (future != null) {
        deliveryFutures.add(future);
      }
    }

    await Future.wait(deliveryFutures);
  }

  Future<void>? _deliverToTarget({
    required PlaylistDefinition playlist,
    required String laneId,
    required int slotId,
    required String assetId,
    required Uint8List assetBytes,
    required SlotTrigger trigger,
    required String targetId,
  }) {
    final lane = _lanes[laneId];
    final slot = lane?.activeSlot;
    if (lane == null || slot == null || slot.slotId != slotId) return null;
    final targetState = slot.targetStates[targetId];
    if (targetState == null || !targetState.needsDelivery) return null;

    final profile = _targetProfiles[targetId];
    final now = _clock.nowUtc();
    if (profile == null) {
      const reason = 'Unknown target profile';
      _updateTargetState(
        laneId: laneId,
        slotId: slotId,
        targetId: targetId,
        newState: targetState.copyWith(
          phase: SlotTargetPhase.terminalFailure,
          clearAttemptId: true,
          lastError: reason,
        ),
        historyTransform: (h) => h.recordFailure(reason),
      );
      _emit(
        TargetTerminalFailureEvent(
          atUtc: now,
          laneId: laneId,
          slotId: slotId,
          targetId: targetId,
          assetId: assetId,
          reason: reason,
        ),
      );
      _persist();
      return null;
    }

    final attemptId = _nextAttemptId++;
    final jobKind = trigger == SlotTrigger.scheduled
        ? HostJobKind.scheduledPlaylist
        : HostJobKind.manualPlaylistSend;
    final admission = _admissionGate.tryAcquire(
      targetId: targetId,
      jobId: 'playlist:$laneId:slot:$slotId:attempt:$attemptId',
      kind: jobKind,
    );

    if (!admission.isAdmitted) {
      final reason = admission.deniedReason ?? 'Host admission denied';
      _updateTargetState(
        laneId: laneId,
        slotId: slotId,
        targetId: targetId,
        newState: targetState.copyWith(
          phase: SlotTargetPhase.retryableFailure,
          clearAttemptId: true,
          lastError: reason,
        ),
        historyTransform: (h) => h.recordFailure(reason),
      );
      _emit(
        AdmissionDeniedEvent(
          atUtc: now,
          laneId: laneId,
          slotId: slotId,
          targetId: targetId,
          reason: reason,
        ),
      );
      _persist();
      return null;
    }

    final lease = admission.lease!;
    final resolvedSettings = resolveImageSettings(
      targetProfile: profile,
      groupSettings: playlist.groupSettings,
      imageOverride:
          playlist.imageOverrides[assetId] ?? ImageRenderOverrides.empty,
    );

    _updateTargetState(
      laneId: laneId,
      slotId: slotId,
      targetId: targetId,
      newState: targetState.copyWith(
        phase: SlotTargetPhase.inFlight,
        attemptId: attemptId,
        attemptCount: targetState.attemptCount + 1,
        clearLastError: true,
      ),
      historyTransform: (h) =>
          h.recordAttempt(assetId: assetId, atUtc: now, slotId: slotId),
    );
    _persist();

    _inFlightAttempts[attemptId] = _InFlightAttempt(
      attemptId: attemptId,
      laneId: laneId,
      slotId: slotId,
      targetId: targetId,
      assetId: assetId,
      lease: lease,
    );

    _emit(
      TargetAttemptStartedEvent(
        atUtc: now,
        laneId: laneId,
        slotId: slotId,
        attemptId: attemptId,
        targetId: targetId,
        assetId: assetId,
      ),
    );

    final request = PlaylistSendRequest(
      attemptId: attemptId,
      slotId: slotId,
      laneId: laneId,
      playlistId: playlist.id,
      targetProfile: profile,
      assetId: assetId,
      assetBytes: assetBytes,
      resolvedSettings: resolvedSettings,
      trigger: trigger,
    );

    return _runAttempt(attemptId, request);
  }

  Future<void> _runAttempt(int attemptId, PlaylistSendRequest request) async {
    TransportSendOutcome outcome;
    try {
      outcome = await _transport.send(request);
    } catch (err) {
      outcome = TransportSendOutcome.failed(err.toString());
    }

    final active = _inFlightAttempts.remove(attemptId);
    if (active == null) {
      // Attempt was already cancelled, paused, or superseded -> drop stale completion.
      _emit(
        StaleCompletionIgnoredEvent(
          atUtc: _clock.nowUtc(),
          laneId: request.laneId,
          slotId: request.slotId,
          attemptId: attemptId,
          targetId: request.targetProfile.targetId,
          outcome: outcome,
        ),
      );
      return;
    }

    // Release admission lease now that the transport call has settled.
    active.lease.release();

    final lane = _lanes[active.laneId];
    final slot = lane?.activeSlot;
    final targetState = slot?.targetStates[active.targetId];
    if (lane == null ||
        slot == null ||
        slot.slotId != active.slotId ||
        targetState == null ||
        targetState.phase != SlotTargetPhase.inFlight ||
        targetState.attemptId != attemptId) {
      _emit(
        StaleCompletionIgnoredEvent(
          atUtc: _clock.nowUtc(),
          laneId: active.laneId,
          slotId: active.slotId,
          attemptId: attemptId,
          targetId: active.targetId,
          outcome: outcome,
        ),
      );
      return;
    }

    final now = _clock.nowUtc();
    switch (outcome.kind) {
      case TransportOutcomeKind.refreshCompleted:
        _updateTargetState(
          laneId: active.laneId,
          slotId: active.slotId,
          targetId: active.targetId,
          newState: targetState.copyWith(
            phase: SlotTargetPhase.completed,
            clearAttemptId: true,
            clearLastError: true,
          ),
          historyTransform: (h) => h.recordCompleted(
            assetId: active.assetId,
            atUtc: now,
            slotId: active.slotId,
          ),
        );
        _emit(
          TargetRefreshCompletedEvent(
            atUtc: now,
            laneId: active.laneId,
            slotId: active.slotId,
            attemptId: attemptId,
            targetId: active.targetId,
            assetId: active.assetId,
          ),
        );
      case TransportOutcomeKind.transportAckOnly:
        final reason =
            outcome.message ??
            'Transport acknowledged without confirmed refresh completion';
        _updateTargetState(
          laneId: active.laneId,
          slotId: active.slotId,
          targetId: active.targetId,
          newState: targetState.copyWith(
            phase: SlotTargetPhase.retryableFailure,
            clearAttemptId: true,
            lastError: reason,
          ),
          historyTransform: (h) => h.recordFailure(reason),
        );
        _emit(
          TargetAckWithoutRefreshEvent(
            atUtc: now,
            laneId: active.laneId,
            slotId: active.slotId,
            attemptId: attemptId,
            targetId: active.targetId,
            assetId: active.assetId,
            reason: reason,
          ),
        );
      case TransportOutcomeKind.targetOffline:
      case TransportOutcomeKind.busy:
        final reason = outcome.message ?? outcome.kind.name;
        _updateTargetState(
          laneId: active.laneId,
          slotId: active.slotId,
          targetId: active.targetId,
          newState: targetState.copyWith(
            phase: SlotTargetPhase.retryableFailure,
            clearAttemptId: true,
            lastError: reason,
          ),
          historyTransform: (h) => h.recordFailure(reason),
        );
        _emit(
          TargetRetryableFailureEvent(
            atUtc: now,
            laneId: active.laneId,
            slotId: active.slotId,
            targetId: active.targetId,
            assetId: active.assetId,
            reason: reason,
          ),
        );
      case TransportOutcomeKind.cancelled:
        _updateTargetState(
          laneId: active.laneId,
          slotId: active.slotId,
          targetId: active.targetId,
          newState: targetState.copyWith(
            phase: SlotTargetPhase.terminalFailure,
            clearAttemptId: true,
            lastError: outcome.message ?? 'cancelled',
          ),
        );
        _emit(
          SlotCancelledEvent(
            atUtc: now,
            laneId: active.laneId,
            slotId: active.slotId,
            reason: outcome.message ?? 'cancelled',
          ),
        );
      case TransportOutcomeKind.failed:
        final reason = outcome.message ?? 'failed';
        _updateTargetState(
          laneId: active.laneId,
          slotId: active.slotId,
          targetId: active.targetId,
          newState: targetState.copyWith(
            phase: SlotTargetPhase.terminalFailure,
            clearAttemptId: true,
            lastError: reason,
          ),
          historyTransform: (h) => h.recordFailure(reason),
        );
        _emit(
          TargetTerminalFailureEvent(
            atUtc: now,
            laneId: active.laneId,
            slotId: active.slotId,
            targetId: active.targetId,
            assetId: active.assetId,
            reason: reason,
          ),
        );
    }

    _persist();
  }

  void _cancelInFlightForLane(String laneId, {required String reason}) {
    final matching = _inFlightAttempts.values
        .where((a) => a.laneId == laneId)
        .toList(growable: false);
    for (final attempt in matching) {
      _inFlightAttempts.remove(attempt.attemptId);
      _transport.cancel(attempt.attemptId);
      attempt.lease.release();
    }
  }

  void _updateTargetState({
    required String laneId,
    required int slotId,
    required String targetId,
    required SlotTargetState newState,
    TargetDeliveryRecord Function(TargetDeliveryRecord)? historyTransform,
  }) {
    final lane = _lanes[laneId];
    final slot = lane?.activeSlot;
    if (lane == null || slot == null || slot.slotId != slotId) return;

    final updatedTargets = Map<String, SlotTargetState>.of(slot.targetStates);
    updatedTargets[targetId] = newState;

    var updatedHistory = lane.perTargetHistory;
    if (historyTransform != null) {
      final mutableHistory = Map<String, TargetDeliveryRecord>.of(
        lane.perTargetHistory,
      );
      final currentHistory =
          mutableHistory[targetId] ?? TargetDeliveryRecord.empty;
      mutableHistory[targetId] = historyTransform(currentHistory);
      updatedHistory = Map.unmodifiable(mutableHistory);
    }

    _lanes[laneId] = lane.copyWith(
      activeSlot: slot.copyWith(
        targetStates: Map.unmodifiable(updatedTargets),
      ),
      perTargetHistory: updatedHistory,
    );
  }

  void _persist() {
    _stateStore.save(snapshot());
  }

  void _emit(PlaylistEvent event) {
    _events.add(event);
  }
}

class _InFlightAttempt {
  _InFlightAttempt({
    required this.attemptId,
    required this.laneId,
    required this.slotId,
    required this.targetId,
    required this.assetId,
    required this.lease,
  });

  final int attemptId;
  final String laneId;
  final int slotId;
  final String targetId;
  final String assetId;
  final HostAdmissionLease lease;
}
