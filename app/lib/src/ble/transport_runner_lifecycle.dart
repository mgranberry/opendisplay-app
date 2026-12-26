part of 'transport_runner.dart';

extension _TransportRunnerLifecycle on TransportRunner {
  void _checkAttemptAlive(TransportAttempt attempt) {
    if (_closing ||
        attempt.cancelled ||
        attempt.isRetiringOrRetired ||
        (attempt.jobId != null &&
            _bound &&
            frb.isJobCancelled(jobId: attempt.jobId!))) {
      throw const _CancelledTransportException();
    }
  }

  void _acquireLeaseOrThrow(TransportAttempt attempt, BigInt jobId) {
    if (_recoveringTargets.containsKey(attempt.canonicalTargetId)) {
      throw const _BusyTransportException(recovering: true);
    }
    final grant = frb.transportTryAcquireTargetLease(
      canonicalTargetId: attempt.canonicalTargetId,
      ownerId: _ownerId,
      attemptId: attempt.attemptId,
      jobId: jobId,
      routeKind: attempt.routeKind,
    );
    if (!grant.acquired) {
      throw _BusyTransportException(recovering: grant.holderRetiring);
    }
    attempt.markLeaseAcquired();
    attempt.connectionGeneration = grant.connectionGeneration;
    attempt.state = TransportAttemptState.admitted;
  }

  Future<void> _retireAttemptImpl(TransportAttempt attempt, String reason) {
    final existing = attempt._retirementFuture;
    if (existing != null) {
      return existing;
    }

    attempt.cancelled = true;
    attempt.retirementReason ??= reason;
    attempt.state = TransportAttemptState.retiring;

    // 1) Mark lease retiring in Rust WITHOUT releasing it yet.
    if (attempt.leaseState is TransportLeaseHeld && _bound) {
      try {
        frb.transportMarkLeaseRetiring(
          canonicalTargetId: attempt.canonicalTargetId,
          ownerId: _ownerId,
          attemptId: attempt.attemptId,
          connectionGeneration: attempt.connectionGeneration,
        );
      } catch (_) {}
    }

    // 2) Signal cancellation to Rust and disconnect live link outside any lock.
    if (attempt.jobId != null && _bound) {
      try {
        frb.cancelUpload(jobId: attempt.jobId!);
      } catch (_) {}
    }
    attempt.bleLink?.signalDisconnected(reason);

    final future = _executeRetirement(attempt);
    attempt._retirementFuture = future;
    return future;
  }

  Future<void> _executeRetirement(TransportAttempt attempt) async {
    // 3) Close the per-attempt BLE link (if any). The link reports physical
    // closure via a sealed outcome and never releases Rust leases itself.
    final bleLink = attempt.bleLink;
    attempt.bleLink = null;
    if (bleLink == null) {
      _finalizeLeaseAndJobRelease(attempt);
      return;
    }

    final closeOutcome = await bleLink.close(
      attempt.retirementReason ?? 'retired',
    );
    switch (closeOutcome) {
      case BleLinkClosed():
        _finalizeLeaseAndJobRelease(attempt);
      case BleLinkRecoveryPending(:final recoveryFuture):
        _recoveringTargets[attempt.canonicalTargetId] = recoveryFuture;
        unawaited(
          recoveryFuture.whenComplete(() {
            if (identical(
              _recoveringTargets[attempt.canonicalTargetId],
              recoveryFuture,
            )) {
              _recoveringTargets.remove(attempt.canonicalTargetId);
            }
            _finalizeLeaseAndJobRelease(attempt);
            if (_closing && _recoveringTargets.isEmpty) {
              unawaited(_unregisterOwnerOnce());
            }
            _onStateChanged();
          }),
        );
    }
  }

  void _finalizeLeaseAndJobRelease(TransportAttempt attempt) {
    if (identical(_activeByCanonical[attempt.canonicalTargetId], attempt)) {
      _activeByCanonical.remove(attempt.canonicalTargetId);
    }
    if (identical(_activeByKey[attempt.requestedKey], attempt)) {
      _activeByKey.remove(attempt.requestedKey);
    }
    if (attempt.leaseState is TransportLeaseHeld && _bound) {
      attempt.markLeaseReleased();
      try {
        final released = frb.transportReleaseTargetLease(
          canonicalTargetId: attempt.canonicalTargetId,
          ownerId: _ownerId,
          attemptId: attempt.attemptId,
          connectionGeneration: attempt.connectionGeneration,
        );
        if (released) {
          _leaseReleaseCalls += 1;
        }
      } catch (_) {}
    }
    if (attempt.jobId != null && !attempt.jobIdReleased && _bound) {
      attempt.jobIdReleased = true;
      try {
        frb.releaseJobId(jobId: attempt.jobId!);
      } catch (_) {}
    }
    attempt.state = TransportAttemptState.retired;
  }

  Future<void> _cancelInFlightProbeImpl() async {
    final attempt = _probingAttempt;
    if (attempt != null) {
      await retireAttempt(attempt, 'probe_superseded');
    }
    final pending = _probeFuture;
    if (pending != null) {
      try {
        await pending;
      } catch (_) {}
    }
  }

  Future<void> _cancelUploadImpl({String? deviceKey}) async {
    if (deviceKey != null) {
      final canonical = resolveBinding(deviceKey).canonicalTargetId;
      final attempt = _activeByKey[deviceKey] ?? _activeByCanonical[canonical];
      if (attempt == null) {
        // This runner owns no active attempt for deviceKey; never issue an
        // unrelated platform disconnect.
        return;
      }
      await retireAttempt(attempt, 'user_cancelled');
      return;
    }

    await retireAll('user_cancelled');
  }

  Future<void> _retireAllImpl(String reason) async {
    final uniqueAttempts = <TransportAttempt>{
      ..._activeByCanonical.values,
      ..._activeByKey.values,
      ?_probingAttempt,
    };
    if (uniqueAttempts.isEmpty) return;
    await Future.wait(uniqueAttempts.map((a) => retireAttempt(a, reason)));
  }
}
