part of 'transport_runner.dart';

extension _TransportRunnerUpload on TransportRunner {
  Future<frb_ble.TransferSessionReport?> _sendUploadImpl({
    required String deviceKey,
    String refreshMode = 'full',
    String algorithm = 'burkes',
    int colorSchemeWire = 0xFF,
    int? driveMode,
    Uint8List? rgba,
    int? rgbaWidth,
    int? rgbaHeight,
    Uint8List? encodedImage,
    int rotationDeg = 0,
    String fitMode = 'cover',
    double contrast = 1.0,
    double exposure = 1.0,
    double saturation = 1.0,
    double toneMapKnee = 0.0,
    bool autoContrast = false,
    double? gamma,
    double? shadowBoost,
    double? highlightCompress,
    double? vibrance,
    double? sharpen,
    int? mattePx,
    String trigger = 'foreground',
    TransportRoutePreference routePreference = TransportRoutePreference.auto,
  }) async {
    if (_closing) return null;

    final binding = resolveBinding(deviceKey);
    if (binding.isBlockedByIdentity) {
      final err =
          binding.conflictReason ??
          'Target ${binding.canonicalTargetId} is ${binding.resolutionStatus.name}';
      final report = syntheticReport(
        jobId: BigInt.zero,
        deviceKey: deviceKey,
        outcome: 'error',
        error: err,
      );
      _lastReport = report;
      _reportByDevice[deviceKey] = report;
      _lastError = err;
      _onStateChanged();
      return report;
    }

    final routeChoice = _selectRoute(binding, routePreference);
    if (routeChoice.routeKind == null) {
      final report = syntheticReport(
        jobId: BigInt.zero,
        deviceKey: deviceKey,
        outcome: 'route_unavailable',
        error: routeChoice.error,
      );
      _lastReport = report;
      _reportByDevice[deviceKey] = report;
      _lastError = routeChoice.error;
      _onStateChanged();
      return report;
    }
    final routeKind = routeChoice.routeKind!;

    if (_recoveringTargets.containsKey(binding.canonicalTargetId)) {
      return syntheticReport(
        jobId: BigInt.zero,
        deviceKey: deviceKey,
        outcome: 'busy',
        error: 'target_recovering',
      );
    }

    final existingForCanonical = _activeByCanonical[binding.canonicalTargetId];
    if (existingForCanonical != null && !existingForCanonical.isProbe) {
      return syntheticReport(
        jobId: BigInt.zero,
        deviceKey: deviceKey,
        outcome: 'busy',
      );
    }
    if (_uploadingDeviceKeys.contains(deviceKey)) {
      return syntheticReport(
        jobId: BigInt.zero,
        deviceKey: deviceKey,
        outcome: 'busy',
      );
    }

    // Synchronously install the attempt BEFORE notifying listeners or awaiting
    // bind/stopScan so same-turn cancelUpload(deviceKey:) is never lost.
    final attempt = TransportAttempt(
      attemptId: BigInt.from(_nextAttemptSeq++),
      requestedKey: deviceKey,
      canonicalTargetId: binding.canonicalTargetId,
      routeKind: routeKind,
      isProbe: false,
      bleAddress: binding.bleAddress,
      lanEndpoint: binding.lanEndpoint,
    );
    _activeByCanonical[binding.canonicalTargetId] = attempt;
    _activeByKey[deviceKey] = attempt;
    _uploadingDeviceKeys.add(deviceKey);
    _activeUploadDeviceKey = deviceKey;
    _lastUploadTrigger = trigger;
    _lastUploadTransport = routeKind;
    _lastTransportByDevice[deviceKey] = routeKind;
    _latestProgress = null;
    _lastError = null;
    _onStateChanged();

    try {
      _checkAttemptAlive(attempt);
      if (_probing &&
          (_probingDeviceKey == deviceKey ||
              _probingAttempt?.canonicalTargetId ==
                  binding.canonicalTargetId)) {
        await cancelInFlightProbe();
        // Re-register our upload attempt as the canonical owner after probe retired.
        _activeByCanonical[binding.canonicalTargetId] = attempt;
        _activeByKey[deviceKey] = attempt;
        if (_closing) return null;
        _checkAttemptAlive(attempt);
      }

      await bind();
      _checkAttemptAlive(attempt);
      if (routeKind == 'ble') {
        await _stopScanBeforeBle();
      }
      if (_closing) return null;
      _checkAttemptAlive(attempt);

      final jobId = frb.allocateJobId();
      attempt.jobId = jobId;
      _activeJobId = jobId;
      _progressByDevice.remove(deviceKey);
      if (attempt.cancelled || _closing) {
        frb.cancelUpload(jobId: jobId);
        throw const _CancelledTransportException();
      }

      _acquireLeaseOrThrow(attempt, jobId);

      final cached =
          _cachedConfigFor(deviceKey) ??
          (binding.canonicalTargetId != deviceKey
              ? _cachedConfigFor(binding.canonicalTargetId)
              : null);
      final fallbackReport =
          (_lastReport != null &&
              _lastReport!.deviceKey == deviceKey &&
              _lastReport!.panelWidth > 0)
          ? _lastReport
          : null;
      final knownWidth = cached?.panelWidth ?? fallbackReport?.panelWidth ?? 0;
      final knownHeight =
          cached?.panelHeight ?? fallbackReport?.panelHeight ?? 0;
      final knownScheme =
          cached?.colorSchemeWire ?? fallbackReport?.colorSchemeWire ?? 0xFF;
      final effectiveWire = colorSchemeWire != 0xFF
          ? colorSchemeWire
          : knownScheme;
      final srcW = (rgbaWidth != null && rgbaWidth > 0)
          ? rgbaWidth
          : knownWidth;
      final srcH = (rgbaHeight != null && rgbaHeight > 0)
          ? rgbaHeight
          : knownHeight;

      Future<frb_ble.TransferSessionReport>
      runBleUploadFallbackOrPrimary() async {
        var bleRgba = rgba ?? Uint8List(0);
        var bleEncoded = encodedImage ?? Uint8List(0);
        if (bleEncoded.isEmpty &&
            bleRgba.isNotEmpty &&
            knownWidth > 0 &&
            knownHeight > 0 &&
            srcW > 0 &&
            srcH > 0 &&
            (srcW != knownWidth || srcH != knownHeight) &&
            bleRgba.length == srcW * srcH * 4) {
          bleEncoded = await frb.encodeRgbaToPng(
            width: srcW,
            height: srcH,
            rgba: bleRgba,
          );
          bleRgba = Uint8List(0);
        }
        final bleReq = frb_ble.BleUploadSessionRequest(
          jobId: jobId,
          deviceKey: binding.bleAddress ?? deviceKey,
          simulated: _simulated,
          fixtureName: null,
          width: knownWidth,
          height: knownHeight,
          colorSchemeWire: effectiveWire,
          driveMode: driveMode,
          rgba: bleRgba,
          encodedImage: bleEncoded,
          rotationDeg: rotationDeg,
          fitMode: fitMode,
          contrast: contrast,
          exposure: exposure,
          saturation: saturation,
          toneMapKnee: toneMapKnee,
          autoContrast: autoContrast,
          gamma: gamma,
          shadowBoost: shadowBoost,
          highlightCompress: highlightCompress,
          vibrance: vibrance,
          sharpen: sharpen,
          mattePx: mattePx,
          algorithm: algorithm,
          refreshMode: refreshMode,
        );
        // Race-to-sleep (`OD-154`): dither locally *before* opening BLE
        // whenever the tag snapshot is already cached.
        if (!_simulated) {
          try {
            await frb.blePrepareUploadFrame(req: bleReq);
          } catch (_) {
            // Non-fatal: `runUpload` will dither after probe/connect if needed.
          }
          _checkAttemptAlive(attempt);
        }
        return _runWithBleLink(
          attempt,
          jobId,
          binding,
          (link) => link.runUpload(req: bleReq),
          panelWidth: knownWidth,
          panelHeight: knownHeight,
          colorSchemeWire: effectiveWire,
        );
      }

      final frb_ble.TransferSessionReport rawReport;
      if (routeKind == 'lan') {
        final allowFallback = _canAutoFallbackFromLan(
          attempt,
          binding,
          routePreference,
          lanTransferStarted: false,
        );
        var lanEncoded = encodedImage ?? Uint8List(0);
        if (lanEncoded.isEmpty && rgba != null && rgba.isNotEmpty) {
          if (srcW > 0 && srcH > 0 && rgba.length == srcW * srcH * 4) {
            lanEncoded = await frb.encodeRgbaToPng(
              width: srcW,
              height: srcH,
              rgba: rgba,
            );
          } else {
            throw StateError(
              'Invalid RGBA buffer length ${rgba.length} for ${srcW}x$srcH LAN upload',
            );
          }
        }
        final lanOutcome = await _runLanUpload(
          attempt,
          binding,
          frb_lan.LanUploadRequest(
            jobId: jobId,
            host: binding.lanEndpoint!.host,
            port: binding.lanEndpoint!.port,
            deviceKey: binding.canonicalTargetId,
            encodedImage: lanEncoded,
            width: knownWidth,
            height: knownHeight,
            colorSchemeWire: effectiveWire,
            driveMode: driveMode,
            rotationDeg: rotationDeg,
            fitMode: fitMode,
            contrast: contrast,
            exposure: exposure,
            saturation: saturation,
            toneMapKnee: toneMapKnee,
            autoContrast: autoContrast,
            gamma: gamma,
            shadowBoost: shadowBoost,
            highlightCompress: highlightCompress,
            vibrance: vibrance,
            sharpen: sharpen,
            mattePx: mattePx,
            algorithm: algorithm,
            refreshMode: refreshMode,
          ),
          suppressPreTransferErrorProgress: allowFallback,
        );
        final lanFailedPreTransfer =
            !lanOutcome.transferStarted &&
            (lanOutcome.error != null ||
                (lanOutcome.report != null &&
                    lanOutcome.report!.outcome == 'error'));
        if (lanFailedPreTransfer &&
            _canAutoFallbackFromLan(
              attempt,
              binding,
              routePreference,
              lanTransferStarted: lanOutcome.transferStarted,
              errorMessage:
                  lanOutcome.error?.toString() ?? lanOutcome.report?.error,
            )) {
          markLanEndpointFailed(binding.lanEndpoint!);
          _notifyRustRouteFallback(binding, 'ble');
          _checkAttemptAlive(attempt);
          attempt.routeKind = 'ble';
          _lastUploadTransport = 'ble';
          _lastTransportByDevice[deviceKey] = 'ble';
          _emitSyntheticProgress(
            attempt,
            binding,
            jobId: jobId,
            stage: 'connecting',
            fraction: 0.05,
            panelWidth: knownWidth,
            panelHeight: knownHeight,
            colorSchemeWire: effectiveWire,
          );
          await _stopScanBeforeBle();
          _checkAttemptAlive(attempt);
          rawReport = await runBleUploadFallbackOrPrimary();
        } else if (lanOutcome.error != null) {
          throw lanOutcome.error!;
        } else {
          rawReport = lanOutcome.report!;
        }
      } else {
        rawReport = await runBleUploadFallbackOrPrimary();
      }

      if (_closing) return null;
      final report =
          ((attempt.cancelled &&
                  rawReport.outcome != 'completed' &&
                  rawReport.outcome != 'uncertain') ||
              (rawReport.outcome == 'cancelled' && rawReport.error != null))
          ? syntheticReport(
              jobId: attempt.jobId ?? rawReport.jobId,
              deviceKey: deviceKey,
              outcome: 'cancelled',
              panelWidth: rawReport.panelWidth > 0
                  ? rawReport.panelWidth
                  : knownWidth,
              panelHeight: rawReport.panelHeight > 0
                  ? rawReport.panelHeight
                  : knownHeight,
              colorSchemeWire: rawReport.colorSchemeWire != 0xFF
                  ? rawReport.colorSchemeWire
                  : effectiveWire,
              error: null,
            )
          : rawReport;
      _recordUploadTerminalReport(attempt, binding, deviceKey, report);
      return report;
    } on _BusyTransportException catch (busy) {
      return syntheticReport(
        jobId: attempt.jobId ?? BigInt.zero,
        deviceKey: deviceKey,
        outcome: 'busy',
        error: busy.recovering ? 'target_recovering' : null,
      );
    } on _CancelledTransportException {
      final report = syntheticReport(
        jobId: attempt.jobId ?? BigInt.zero,
        deviceKey: deviceKey,
        outcome: 'cancelled',
      );
      if (!_closing) {
        _lastReport = report;
        _reportByDevice[deviceKey] = report;
        _lastError = null;
      }
      return report;
    } catch (err) {
      final rawErr = err.toString();
      final msg = formatStudioError(err, context: 'transport.upload');
      if (rawErr.contains('UncertainOutcome')) {
        final report = syntheticReport(
          jobId: attempt.jobId ?? BigInt.zero,
          deviceKey: deviceKey,
          outcome: 'uncertain',
          error: msg,
        );
        if (!_closing) {
          _lastReport = report;
          _reportByDevice[deviceKey] = report;
          _uncertainDeviceKeys.add(deviceKey);
          _lastError = msg;
        }
        return report;
      }
      if (attempt.cancelled) {
        final report = syntheticReport(
          jobId: attempt.jobId ?? BigInt.zero,
          deviceKey: deviceKey,
          outcome: 'cancelled',
        );
        if (!_closing) {
          _lastReport = report;
          _reportByDevice[deviceKey] = report;
          _lastError = null;
        }
        return report;
      }
      debugPrint('BLE sendTestPattern error ($deviceKey): $msg');
      final report = syntheticReport(
        jobId: attempt.jobId ?? BigInt.zero,
        deviceKey: deviceKey,
        outcome: 'error',
        error: msg,
      );
      if (!_closing) {
        _lastReport = report;
        _reportByDevice[deviceKey] = report;
        _lastError = msg;
      }
      return report;
    } finally {
      await retireAttempt(
        attempt,
        attempt.retirementReason ?? 'upload_finished',
      );
      _uploadingDeviceKeys.remove(deviceKey);
      _progressByDevice.remove(deviceKey);
      if (_uploadingDeviceKeys.isEmpty) {
        _latestProgress = null;
      } else if (_latestProgress?.jobId == attempt.jobId) {
        _latestProgress = _progressByDevice.values.lastOrNull;
      }
      if (_activeUploadDeviceKey == deviceKey) {
        _activeUploadDeviceKey = _uploadingDeviceKeys.isEmpty
            ? null
            : _uploadingDeviceKeys.first;
      }
      if (_uploadingDeviceKeys.isEmpty) {
        _activeJobId = null;
      } else if (_activeJobId == attempt.jobId) {
        _activeJobId = _activeByKey.values
            .where((a) => !a.isProbe && a.jobId != null)
            .map((a) => a.jobId!)
            .firstOrNull;
      }
      _onStateChanged();
    }
  }

  void _recordUploadTerminalReport(
    TransportAttempt attempt,
    TransportTargetBinding binding,
    String deviceKey,
    frb_ble.TransferSessionReport report,
  ) {
    _lastReport = report;
    _reportByDevice[deviceKey] = report;
    if (report.outcome == 'uncertain') {
      _uncertainDeviceKeys.add(deviceKey);
    } else {
      _uncertainDeviceKeys.remove(deviceKey);
    }

    if (report.outcome == 'cancelled') {
      _lastError = null;
      debugPrint(
        '${attempt.routeKind.toUpperCase()} upload cancelled ($deviceKey)',
      );
      return;
    }

    if (report.panelWidth > 0 && report.panelHeight > 0) {
      final rustCached =
          frb.bleGetCachedTagConfig(deviceKey: deviceKey) ??
          (binding.canonicalTargetId != deviceKey
              ? frb.bleGetCachedTagConfig(deviceKey: binding.canonicalTargetId)
              : null);
      if (rustCached != null && rustCached.panelWidth > 0) {
        _onProbeMetadata(
          TransportProbeMetadataDelta(
            deviceKey: deviceKey,
            expectedMembershipGeneration: binding.membershipGeneration,
            expectedProfileRevision: binding.profileRevision > 0
                ? binding.profileRevision
                : null,
            config: rustCached,
          ),
        );
      } else {
        final prev = _cachedConfigFor(deviceKey);
        _onProbeMetadata(
          TransportProbeMetadataDelta(
            deviceKey: deviceKey,
            expectedMembershipGeneration: binding.membershipGeneration,
            expectedProfileRevision: binding.profileRevision > 0
                ? binding.profileRevision
                : null,
            config: frb_ble.ProbedDisplayConfig(
              deviceKey: deviceKey,
              configReadOk: report.configReadOk,
              panelWidth: report.panelWidth,
              panelHeight: report.panelHeight,
              colorSchemeWire: (prev != null && prev.panelWidth > 0)
                  ? prev.colorSchemeWire
                  : report.colorSchemeWire,
              hasCalibration: prev?.hasCalibration ?? false,
              driveModes: prev?.driveModes ?? const [],
              friendlyName: prev?.friendlyName,
              modelName: prev?.modelName,
              manufacturerName: prev?.manufacturerName,
              deviceLocation: prev?.deviceLocation,
              activeWidthMm: prev?.activeWidthMm ?? 0,
              activeHeightMm: prev?.activeHeightMm ?? 0,
              screenDiagonalTenthsInch: prev?.screenDiagonalTenthsInch ?? 0,
              displayCount: prev?.displayCount ?? 0,
            ),
          ),
        );
      }
    }
    _lastError = report.error;
    debugPrint(
      '${attempt.routeKind.toUpperCase()} upload ${report.outcome} ($deviceKey): '
      'writes=${report.writes} retx=${report.retransmissions} '
      'transfer=${report.transferUs ~/ BigInt.from(1000)}ms '
      'refresh=${report.refreshUs ~/ BigInt.from(1000)}ms '
      'e2e=${report.e2EUs ~/ BigInt.from(1000)}ms'
      '${report.error != null ? " err=${report.error}" : ""}',
    );
  }
}
