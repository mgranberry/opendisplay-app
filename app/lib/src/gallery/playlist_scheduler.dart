import 'dart:async';
import 'dart:math';

import 'package:flutter/foundation.dart';

import 'gallery_asset_store.dart';
import 'gallery_settings.dart';
import 'playlist_events.dart';
import 'playlist_models.dart';
import 'playlist_transport.dart';

export 'playlist_events.dart';

part 'playlist_scheduler_tick.dart';
part 'playlist_scheduler_dispatch.dart';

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

  /// Backing gallery asset store owned by this scheduler.
  GalleryAssetStore get assetStore => _assetStore;

  void clearEvents() => _events.clear();

  PlaylistDefinition? playlistOf(String playlistId) => _playlists[playlistId];

  Map<String, PlaylistDefinition> get playlists => Map.unmodifiable(_playlists);

  ScheduleLaneState? laneOf(String laneId) => _lanes[laneId];

  Map<String, ScheduleLaneState> get lanes => Map.unmodifiable(_lanes);

  TargetDisplayProfile? targetProfileOf(String targetId) =>
      _targetProfiles[targetId];

  Map<String, TargetDisplayProfile> get targetProfiles =>
      Map.unmodifiable(_targetProfiles);

  /// Registers or updates [profile]. Returns `true` if the profile was newly
  /// added or changed compared to the previous entry.
  bool registerTargetProfile(TargetDisplayProfile profile) {
    final prev = _targetProfiles[profile.targetId];
    if (prev == profile) return false;
    _targetProfiles[profile.targetId] = profile;
    return true;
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

  /// Removes [assetId] from [playlistId], releases its reference in the
  /// backing [GalleryAssetStore], and reconciles lane cursors/selections.
  void removeAsset(String playlistId, String assetId) {
    final playlist = _requirePlaylist(playlistId);
    if (!playlist.assetIds.contains(assetId)) return;
    final nextAssets = playlist.assetIds
        .where((id) => id != assetId)
        .toList(growable: false);
    final nextOverrides = Map<String, ImageRenderOverrides>.of(
      playlist.imageOverrides,
    )..remove(assetId);
    _assetStore.releaseReference(assetId: assetId, playlistId: playlistId);
    updatePlaylist(
      playlist.copyWith(
        assetIds: nextAssets,
        imageOverrides: Map.unmodifiable(nextOverrides),
      ),
    );
    for (final laneId in _matchingLaneIds(playlistId)) {
      final lane = _lanes[laneId];
      if (lane != null && lane.selectedAssetId == assetId) {
        _lanes[laneId] = lane.copyWith(
          selectedAssetId: nextAssets.isEmpty ? null : nextAssets.first,
          clearSelectedAssetId: nextAssets.isEmpty,
        );
      }
    }
    _persist();
  }

  /// Reorders an asset within [playlistId] from [oldIndex] to [newIndex].
  void reorderAsset(String playlistId, int oldIndex, int newIndex) {
    final playlist = _requirePlaylist(playlistId);
    if (oldIndex < 0 ||
        oldIndex >= playlist.assetIds.length ||
        newIndex < 0 ||
        newIndex >= playlist.assetIds.length ||
        oldIndex == newIndex) {
      return;
    }
    final nextAssets = List<String>.of(playlist.assetIds);
    final moved = nextAssets.removeAt(oldIndex);
    nextAssets.insert(newIndex, moved);
    updatePlaylist(playlist.copyWith(assetIds: List.unmodifiable(nextAssets)));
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
  PlaylistSchedulerSnapshot snapshot() => PlaylistSchedulerSnapshot(
    nextSlotId: _nextSlotId,
    nextAttemptId: _nextAttemptId,
    lanes: Map.unmodifiable(_lanes),
    playlists: Map.unmodifiable(_playlists),
  );

  /// Persists the current scheduler snapshot immediately.
  void persistNow() => _persist();

  /// Restores persisted state from [PlaylistStateStore], cancelling any live
  /// in-flight attempts, normalizing pre-restart `inFlight` targets back to
  /// `pending`, and reconciling restored lanes against playlist definitions.
  void restore() {
    final loaded = _stateStore.load();
    if (loaded == null) return;

    // Cancel and release any active in-flight attempts before replacing lanes.
    for (final attempt in List<_InFlightAttempt>.of(_inFlightAttempts.values)) {
      _inFlightAttempts.remove(attempt.attemptId);
      _transport.cancel(attempt.attemptId);
      attempt.lease.release();
    }

    _nextSlotId = loaded.nextSlotId;
    _nextAttemptId = loaded.nextAttemptId;
    if (loaded.playlists.isNotEmpty) {
      _playlists
        ..clear()
        ..addAll(loaded.playlists);
    }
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

    // Reconcile restored lanes against known playlist definitions so cursors,
    // shuffle bags, and target lists never drift from playlist definitions.
    for (final playlist in List<PlaylistDefinition>.of(_playlists.values)) {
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
      final obsolete = _lanes.values
          .where(
            (l) =>
                l.playlistId == playlist.id &&
                !desiredLaneIds.contains(l.laneId),
          )
          .map((l) => l.laneId)
          .toList(growable: false);
      for (final laneId in obsolete) {
        _lanes.remove(laneId);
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

}
