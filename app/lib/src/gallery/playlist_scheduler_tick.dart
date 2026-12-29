part of 'playlist_scheduler.dart';

extension PlaylistSchedulerTick on PlaylistScheduler {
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
          futures.add(
            _fanOutPendingTargets(playlist: playlist, laneId: laneId),
          );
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

    _lanes[laneId] = lane.copyWith(selectedAssetId: assetId, activeSlot: slot);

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
      final reason = loadResult.reason ?? 'Asset "${slot.assetId}" unavailable';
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
            .recordAttempt(
              assetId: slot.assetId,
              atUtc: now,
              slotId: slot.slotId,
            )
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
}
