part of 'transport_runner.dart';

extension _TransportRunnerProbeAndClaim on TransportRunner {
  Future<frb_fleet.FleetClaimActionResult> _claimDeviceSec2Impl({
    required String deviceKey,
    String? displayName,
    String? firmwareVersion,
    required String routeKind,
    int? sessionTtlMs,
    BigInt? jobId,
    required int nowMs,
    TransportRoutePreference routePreference = TransportRoutePreference.auto,
  }) async {
    final binding = resolveBinding(deviceKey);
    final hw = binding.canonicalTargetId;
    if (binding.isBlockedByIdentity) {
      return frb_fleet.FleetClaimActionResult(
        hardwareKey: hw,
        outcome: 'error',
        claimState: 'unclaimed',
        needsRebootAfterWrite: false,
        message:
            binding.conflictReason ??
            'Target $hw is ${binding.resolutionStatus.name}.',
      );
    }
    final routeChoice = _selectRoute(binding, routePreference);
    final selectedRoute = routeChoice.routeKind;
    if (selectedRoute == null) {
      return frb_fleet.FleetClaimActionResult(
        hardwareKey: hw,
        outcome: 'error',
        claimState: 'unclaimed',
        needsRebootAfterWrite: false,
        message:
            routeChoice.error ??
            'Tag $hw is not reachable over BLE or LAN; scan nearby or verify network reachability.',
      );
    }

    if (_probing) {
      await cancelInFlightProbe();
    }
    if (_recoveringTargets.containsKey(hw) ||
        _activeByCanonical.containsKey(hw)) {
      return frb_fleet.FleetClaimActionResult(
        hardwareKey: hw,
        outcome: 'error',
        claimState: 'unclaimed',
        needsRebootAfterWrite: false,
        message: 'Tag $hw is busy with another operation; try again shortly.',
      );
    }

    final attempt = TransportAttempt(
      attemptId: BigInt.from(_nextAttemptSeq++),
      requestedKey: deviceKey,
      canonicalTargetId: hw,
      routeKind: selectedRoute,
      isProbe: false,
      bleAddress: binding.bleAddress,
      lanEndpoint: binding.lanEndpoint,
    );
    _activeByCanonical[hw] = attempt;
    _activeByKey[deviceKey] = attempt;
    _onStateChanged();

    try {
      _checkAttemptAlive(attempt);
      await bind();
      _checkAttemptAlive(attempt);
      if (selectedRoute == 'ble') {
        await _stopScanBeforeBle();
      }
      _checkAttemptAlive(attempt);

      final effectiveJobId = jobId ?? frb.allocateJobId();
      attempt.jobId = effectiveJobId;
      if (attempt.cancelled ||
          _closing ||
          frb.isJobCancelled(jobId: effectiveJobId)) {
        frb.cancelUpload(jobId: effectiveJobId);
        return frb_fleet.FleetClaimActionResult(
          hardwareKey: hw,
          outcome: 'cancelled',
          claimState: 'unclaimed',
          needsRebootAfterWrite: false,
          message:
              'Claim cancelled before key provisioning; device identity preserved.',
        );
      }

      _acquireLeaseOrThrow(attempt, effectiveJobId);

      if (selectedRoute == 'lan' && attempt.lanEndpoint != null) {
        attempt.state = TransportAttemptState.transferring;
        return await _lanAdapter.claimDeviceSec2(
          jobId: effectiveJobId,
          host: attempt.lanEndpoint!.host,
          port: attempt.lanEndpoint!.port,
          deviceKey: deviceKey,
          displayName: displayName,
          firmwareVersion: firmwareVersion,
          routeKind: routeKind,
          sessionTtlMs:
              sessionTtlMs != null ? BigInt.from(sessionTtlMs) : null,
          nowMs: BigInt.from(nowMs),
        );
      }

      if (attempt.bleAddress == null) {
        return frb_fleet.FleetClaimActionResult(
          hardwareKey: hw,
          outcome: 'error',
          claimState: 'unclaimed',
          needsRebootAfterWrite: false,
          message: 'No BLE address available for $hw.',
        );
      }

      return await _runWithBleLink(
        attempt,
        effectiveJobId,
        binding,
        (link) => link.claimSec2(
          displayName: displayName,
          firmwareVersion: firmwareVersion,
          sessionTtlMs:
              sessionTtlMs != null ? BigInt.from(sessionTtlMs) : null,
          jobId: effectiveJobId,
          nowMs: BigInt.from(nowMs),
        ),
      );
    } on _CancelledTransportException {
      return frb_fleet.FleetClaimActionResult(
        hardwareKey: hw,
        outcome: 'cancelled',
        claimState: 'unclaimed',
        needsRebootAfterWrite: false,
        message:
            'Claim cancelled before key provisioning; device identity preserved.',
      );
    } catch (e) {
      return frb_fleet.FleetClaimActionResult(
        hardwareKey: hw,
        outcome: 'error',
        claimState: 'unclaimed',
        needsRebootAfterWrite: false,
        message:
            'Live SEC2 claim failed: ${formatStudioError(e, context: 'transport.claim')}',
      );
    } finally {
      await retireAttempt(attempt, 'claim_complete');
      if (identical(_activeByCanonical[hw], attempt)) {
        _activeByCanonical.remove(hw);
      }
      if (identical(_activeByKey[deviceKey], attempt)) {
        _activeByKey.remove(deviceKey);
      }
      _onStateChanged();
    }
  }

  Future<frb_ble.ProbedDisplayConfig?> _probeTagImpl({
    required String deviceKey,
    required bool force,
    required bool isIgnored,
    required bool isSelected,
    bool Function()? isStillSelected,
    TransportRoutePreference routePreference = TransportRoutePreference.auto,
  }) async {
    if (_closing || _uploadingDeviceKeys.contains(deviceKey) || isIgnored) {
      return null;
    }
    if (!force && _cachedConfigFor(deviceKey) != null) {
      return _cachedConfigFor(deviceKey);
    }

    final binding = resolveBinding(deviceKey);
    if (binding.isBlockedByIdentity) {
      if (isSelected) {
        _lastError =
            binding.conflictReason ??
            'Target ${binding.canonicalTargetId} is ${binding.resolutionStatus.name}';
        _onStateChanged();
      }
      return null;
    }
    final routeChoice = _selectRoute(binding, routePreference);
    if (routeChoice.routeKind == null) {
      if (isSelected) {
        _lastError = routeChoice.error;
        _onStateChanged();
      }
      return null;
    }
    final routeKind = routeChoice.routeKind!;

    if (_probeSlot case _ProbeActive(
      deviceKey: final activeKey,
      future: final activeFuture,
    )) {
      if (activeKey == deviceKey) {
        await activeFuture;
        return _cachedConfigFor(deviceKey);
      }
      await cancelInFlightProbe();
      if (_closing || _uploadingDeviceKeys.contains(deviceKey) || isIgnored) {
        return null;
      }
    }

    if (_recoveringTargets.containsKey(binding.canonicalTargetId) ||
        _activeByCanonical.containsKey(binding.canonicalTargetId)) {
      return null;
    }

    final attempt = TransportAttempt(
      attemptId: BigInt.from(_nextAttemptSeq++),
      requestedKey: deviceKey,
      canonicalTargetId: binding.canonicalTargetId,
      routeKind: routeKind,
      isProbe: true,
      bleAddress: binding.bleAddress,
      lanEndpoint: binding.lanEndpoint,
    );

    final completer = Completer<void>();
    _probeSlot = _ProbeActive(
      deviceKey: deviceKey,
      attempt: attempt,
      future: completer.future,
    );
    _activeByCanonical[binding.canonicalTargetId] = attempt;
    _activeByKey[deviceKey] = attempt;
    if (isSelected) {
      _lastError = null;
    }
    _onStateChanged();

    try {
      _checkAttemptAlive(attempt);
      await bind();
      _checkAttemptAlive(attempt);
      if (routeKind == 'ble') {
        await _stopScanBeforeBle();
      }
      _checkAttemptAlive(attempt);

      final jobId = frb.allocateJobId();
      attempt.jobId = jobId;
      if (attempt.cancelled || _closing) {
        frb.cancelUpload(jobId: jobId);
        throw const _CancelledTransportException();
      }

      _acquireLeaseOrThrow(attempt, jobId);

      final frb_ble.ProbedDisplayConfig cfg;
      if (routeKind == 'lan') {
        frb_ble.ProbedDisplayConfig? lanCfg;
        Object? lanErr;
        try {
          lanCfg = await _runLanProbe(attempt, jobId);
        } catch (err) {
          lanErr = err;
        }
        if (lanCfg != null) {
          cfg = lanCfg;
        } else if (_canAutoFallbackFromLan(
          attempt,
          binding,
          routePreference,
          lanTransferStarted: false,
          errorMessage: lanErr?.toString(),
        )) {
          if (binding.lanEndpoint != null) {
            markLanEndpointFailed(binding.lanEndpoint!);
          }
          _notifyRustRouteFallback(binding, 'ble');
          _checkAttemptAlive(attempt);
          attempt.routeKind = 'ble';
          await _stopScanBeforeBle();
          _checkAttemptAlive(attempt);
          cfg = await _runWithBleLink(
            attempt,
            jobId,
            binding,
            (link) => link.probe(jobId: jobId),
          );
        } else {
          throw lanErr ?? StateError('LAN probe failed');
        }
      } else {
        cfg = await _runWithBleLink(
          attempt,
          jobId,
          binding,
          (link) => link.probe(jobId: jobId),
        );
      }

      if (_closing || attempt.cancelled) return null;
      if (cfg.panelWidth > 0 && cfg.panelHeight > 0) {
        _onProbeMetadata(
          TransportProbeMetadataDelta(
            deviceKey: deviceKey,
            expectedMembershipGeneration: binding.membershipGeneration,
            expectedProfileRevision: binding.profileRevision > 0
                ? binding.profileRevision
                : null,
            config: cfg,
          ),
        );
      }
      return cfg;
    } on _BusyTransportException {
      return null;
    } on _CancelledTransportException {
      return null;
    } catch (err) {
      if (!_closing &&
          (isStillSelected?.call() ?? isSelected) &&
          err.toString() != 'probe cancelled' &&
          !attempt.cancelled) {
        _lastError = formatStudioError(err, context: 'transport.probe');
      }
      return null;
    } finally {
      await retireAttempt(attempt, attempt.retirementReason ?? 'probe_finished');
      if (identical(_probingAttempt, attempt)) {
        _probeSlot = const _ProbeIdle();
      }
      if (!completer.isCompleted) {
        completer.complete();
      }
      _onStateChanged();
    }
  }

  Future<frb_ble.ProbedDisplayConfig> _runLanProbe(
    TransportAttempt attempt,
    BigInt jobId,
  ) async {
    attempt.state = TransportAttemptState.transferring;
    return _lanAdapter.probeTag(
      jobId: jobId,
      host: attempt.lanEndpoint!.host,
      port: attempt.lanEndpoint!.port,
      deviceKey: attempt.canonicalTargetId,
    );
  }

  Future<frb_ble.TransferSessionReport?> _sendAfterRendezvousImpl({
    required String deviceKey,
    required Future<bool> Function() waitForPeer,
    String refreshMode = 'full',
    String algorithm = 'burkes',
    int colorSchemeWire = 0xFF,
    int? driveMode,
    Uint8List? encodedImage,
    int rotationDeg = 0,
    String fitMode = 'cover',
    double contrast = 1.0,
    bool autoContrast = false,
    String trigger = 'remote_rendezvous',
    TransportRoutePreference routePreference = TransportRoutePreference.auto,
  }) async {
    if (_closing) return null;
    final before = resolveBinding(deviceKey);
    if (before.isBlockedByIdentity) {
      return syntheticReport(
        jobId: BigInt.zero,
        deviceKey: deviceKey,
        outcome: 'error',
        error: before.conflictReason ?? before.resolutionStatus.name,
      );
    }

    final connected = await waitForPeer();
    if (_closing) return null;
    if (!connected) {
      return syntheticReport(
        jobId: BigInt.zero,
        deviceKey: deviceKey,
        outcome: 'cancelled',
        error: 'rendezvous_cancelled',
      );
    }

    // Re-validate binding after rendezvous before admitting physical I/O.
    final after = resolveBinding(deviceKey);
    if (after.isBlockedByIdentity ||
        after.resolutionStatus == TargetResolutionStatus.missing) {
      return syntheticReport(
        jobId: BigInt.zero,
        deviceKey: deviceKey,
        outcome: 'error',
        error: 'binding_invalid_after_rendezvous',
      );
    }
    if (before.membershipGeneration != after.membershipGeneration ||
        before.bindingRevision != after.bindingRevision ||
        before.profileRevision != after.profileRevision) {
      return syntheticReport(
        jobId: BigInt.zero,
        deviceKey: deviceKey,
        outcome: 'binding_changed',
        error: 'target binding or profile changed during rendezvous',
      );
    }

    return sendUpload(
      deviceKey: deviceKey,
      refreshMode: refreshMode,
      algorithm: algorithm,
      colorSchemeWire: colorSchemeWire,
      driveMode: driveMode,
      encodedImage: encodedImage,
      rotationDeg: rotationDeg,
      fitMode: fitMode,
      contrast: contrast,
      autoContrast: autoContrast,
      trigger: trigger,
      routePreference: routePreference,
    );
  }
}
