part of 'transport_runner.dart';

extension _TransportRunnerLinkIo on TransportRunner {
  void _recordProgress(
    TransportAttempt attempt,
    TransportTargetBinding binding,
    frb_ble.TransferProgressEvent ev,
  ) {
    final prev = _progressByDevice[attempt.requestedKey];
    final safeFraction = ev.fraction.isFinite
        ? ev.fraction.clamp(0.0, 1.0)
        : (prev?.fraction ?? 0.0);
    final monotonicFraction =
        (prev != null && prev.jobId == ev.jobId && safeFraction < prev.fraction)
        ? prev.fraction
        : safeFraction;
    final clampedEvent = (monotonicFraction != ev.fraction)
        ? frb_ble.TransferProgressEvent(
            jobId: ev.jobId,
            stage: ev.stage,
            fraction: monotonicFraction,
            bytesSent: prev != null && ev.bytesSent < prev.bytesSent
                ? prev.bytesSent
                : ev.bytesSent,
            bytesAcked: prev != null && ev.bytesAcked < prev.bytesAcked
                ? prev.bytesAcked
                : ev.bytesAcked,
            totalBytes: prev != null && ev.totalBytes < prev.totalBytes
                ? prev.totalBytes
                : ev.totalBytes,
            writes: ev.writes,
            elapsedMs: ev.elapsedMs,
            panelWidth: ev.panelWidth,
            panelHeight: ev.panelHeight,
            colorSchemeWire: ev.colorSchemeWire,
          )
        : ev;
    _progressByDevice[attempt.requestedKey] = clampedEvent;
    _latestProgress = clampedEvent;
    final shouldSyncConfig =
        clampedEvent.stage != 'uploading' ||
        _cachedConfigFor(attempt.requestedKey) == null;
    if (shouldSyncConfig &&
        clampedEvent.panelWidth > 0 &&
        clampedEvent.panelHeight > 0) {
      final rustCached = frb.bleGetCachedTagConfig(
        deviceKey: attempt.requestedKey,
      );
      if (rustCached != null && rustCached.panelWidth > 0) {
        _onProbeMetadata(
          TransportProbeMetadataDelta(
            deviceKey: attempt.requestedKey,
            expectedMembershipGeneration: binding.membershipGeneration,
            config: rustCached,
          ),
        );
      }
    }
    _onStateChanged();
  }

  void _emitSyntheticProgress(
    TransportAttempt attempt,
    TransportTargetBinding binding, {
    required BigInt jobId,
    required String stage,
    required double fraction,
    int panelWidth = 0,
    int panelHeight = 0,
    int colorSchemeWire = 0xFF,
    BigInt? bytesTotal,
    BigInt? bytesSent,
    BigInt? bytesAcked,
    BigInt? writes,
    BigInt? elapsedMs,
  }) {
    final total = bytesTotal ?? BigInt.zero;
    final sent = bytesSent ?? (stage == 'completed' ? total : BigInt.zero);
    final acked = bytesAcked ?? (stage == 'completed' ? total : BigInt.zero);
    _recordProgress(
      attempt,
      binding,
      frb_ble.TransferProgressEvent(
        jobId: jobId,
        stage: stage,
        fraction: fraction.clamp(0.0, 1.0),
        bytesSent: sent,
        bytesAcked: acked,
        totalBytes: total,
        writes: writes ?? BigInt.zero,
        elapsedMs: elapsedMs ?? BigInt.zero,
        panelWidth: panelWidth,
        panelHeight: panelHeight,
        colorSchemeWire: colorSchemeWire,
      ),
    );
  }

  Future<
    ({
      frb_ble.TransferSessionReport? report,
      Object? error,
      bool transferStarted,
    })
  >
  _runLanUpload(
    TransportAttempt attempt,
    TransportTargetBinding binding,
    frb_lan.LanUploadRequest req, {
    bool suppressPreTransferErrorProgress = false,
  }) async {
    final startedAt = DateTime.now();
    attempt.state = TransportAttemptState.connecting;
    var transferStarted = false;
    _emitSyntheticProgress(
      attempt,
      binding,
      jobId: req.jobId,
      stage: 'connecting',
      fraction: 0.05,
      panelWidth: req.width,
      panelHeight: req.height,
      colorSchemeWire: req.colorSchemeWire,
    );
    final progressSub = _lanAdapter.openProgressStream(req.jobId).listen((ev) {
      if (_closing || attempt.isRetiringOrRetired || ev.jobId != req.jobId) {
        return;
      }
      if (ev.stage == 'uploading' ||
          ev.stage == 'refreshing' ||
          ev.stage == 'completed' ||
          ev.bytesSent > BigInt.zero ||
          ev.writes > BigInt.zero) {
        attempt.state = TransportAttemptState.transferring;
        if (ev.bytesSent > BigInt.zero ||
            ev.writes > BigInt.zero ||
            ev.stage == 'refreshing' ||
            ev.stage == 'completed') {
          transferStarted = true;
        }
      }
      if (suppressPreTransferErrorProgress &&
          !transferStarted &&
          ev.stage == 'error') {
        return;
      }
      _recordProgress(attempt, binding, ev);
    });
    frb_ble.TransferSessionReport? report;
    Object? error;
    try {
      report = await _lanAdapter.runUploadSession(req: req);
      if (report.writes > BigInt.zero ||
          report.outcome == 'completed' ||
          report.outcome == 'uncertain') {
        transferStarted = true;
      }
    } catch (err) {
      final errText = err.toString();
      if (errText.contains('UncertainOutcome')) {
        transferStarted = true;
        report = syntheticReport(
          jobId: req.jobId,
          deviceKey: req.deviceKey,
          panelWidth: req.width,
          panelHeight: req.height,
          colorSchemeWire: req.colorSchemeWire,
          outcome: 'uncertain',
          error: errText,
        );
      } else {
        error = err;
      }
    } finally {
      unawaited(progressSub.cancel().catchError((_) {}));
    }
    if (error != null) {
      return (report: null, error: error, transferStarted: transferStarted);
    }
    final resolvedReport = report!;
    final elapsedMs = BigInt.from(
      DateTime.now().difference(startedAt).inMilliseconds,
    );
    final terminalStage =
        (attempt.cancelled &&
            resolvedReport.outcome != 'completed' &&
            resolvedReport.outcome != 'uncertain')
        ? 'cancelled'
        : switch (resolvedReport.outcome) {
            'completed' => 'completed',
            'cancelled' => 'cancelled',
            'uncertain' => 'uncertain',
            _ => 'error',
          };
    final prev =
        _progressByDevice[attempt.requestedKey] ??
        _progressByDevice[binding.canonicalTargetId];
    final prevFraction = prev?.fraction ?? 0.0;
    if (!(suppressPreTransferErrorProgress &&
        !transferStarted &&
        terminalStage == 'error')) {
      final isCompleted = terminalStage == 'completed';
      _emitSyntheticProgress(
        attempt,
        binding,
        jobId: req.jobId,
        stage: terminalStage,
        fraction: isCompleted ? 1.0 : prevFraction,
        panelWidth: resolvedReport.panelWidth > 0
            ? resolvedReport.panelWidth
            : req.width,
        panelHeight: resolvedReport.panelHeight > 0
            ? resolvedReport.panelHeight
            : req.height,
        colorSchemeWire: resolvedReport.colorSchemeWire != 0xFF
            ? resolvedReport.colorSchemeWire
            : req.colorSchemeWire,
        bytesTotal: isCompleted
            ? resolvedReport.rawBytes
            : (resolvedReport.rawBytes > BigInt.zero
                  ? resolvedReport.rawBytes
                  : prev?.totalBytes),
        bytesSent: isCompleted ? resolvedReport.rawBytes : prev?.bytesSent,
        bytesAcked: isCompleted ? resolvedReport.rawBytes : prev?.bytesAcked,
        writes: resolvedReport.writes,
        elapsedMs: elapsedMs,
      );
    }
    return (
      report: resolvedReport,
      error: null,
      transferStarted: transferStarted,
    );
  }

  Future<T> _runWithBleLink<T>(
    TransportAttempt attempt,
    BigInt jobId,
    TransportTargetBinding binding,
    Future<T> Function(frb.BleLink link) run, {
    int panelWidth = 0,
    int panelHeight = 0,
    int colorSchemeWire = 0xFF,
  }) {
    final expectedGen = attempt.connectionGeneration;
    attempt.state = TransportAttemptState.connecting;
    final bleLink = BleAttemptLink(
      driver: _driver,
      bleAddress: attempt.bleAddress!,
      requestedKey: attempt.requestedKey,
      ownerId: _ownerId,
      jobId: jobId,
      timeouts: BleAttemptLinkTimeouts(
        connect: _gattConnectTimeout,
        discover: _gattDiscoverTimeout,
        mtu: _gattMtuTimeout,
        subscribe: _gattSubscribeTimeout,
        write: _gattWriteTimeout,
        disconnect: _gattDisconnectTimeout,
        cmdQueueDrain: _cmdQueueDrainTimeout,
      ),
      isAttemptAlive: () =>
          !_closing &&
          !attempt.cancelled &&
          !attempt.isRetiringOrRetired &&
          attempt.connectionGeneration == expectedGen,
      checkAttemptAlive: () => _checkAttemptAlive(attempt),
      onTransferring: () {
        attempt.state = TransportAttemptState.transferring;
      },
      onProgress: (ev) => _recordProgress(attempt, binding, ev),
      onLinkStage: attempt.isProbe
          ? null
          : (stage, fraction) {
              if (_closing ||
                  attempt.cancelled ||
                  attempt.isRetiringOrRetired) {
                return;
              }
              _emitSyntheticProgress(
                attempt,
                binding,
                jobId: jobId,
                stage: stage,
                fraction: fraction,
                panelWidth: panelWidth,
                panelHeight: panelHeight,
                colorSchemeWire: colorSchemeWire,
              );
            },
    );
    attempt.bleLink = bleLink;
    return bleLink.execute(run);
  }
}
