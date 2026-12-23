part of 'playlist_scheduler.dart';

extension _PlaylistSchedulerDispatch on PlaylistScheduler {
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
