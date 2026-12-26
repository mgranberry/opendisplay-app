part of 'universal_ble_adapter.dart';

extension _BleControllerTransportOps on BleBridgeController {
  String? _exportLastReportJsonImpl() {
    final report = _runner.lastReport;
    if (report == null) return null;
    return const JsonEncoder.withIndent('  ').convert({
      'trigger': _runner.lastUploadTrigger,
      'transport': _runner.lastUploadTransport,
      'jobId': report.jobId.toString(),
      'deviceKey': report.deviceKey,
      'outcome': report.outcome,
      'panelWidth': report.panelWidth,
      'panelHeight': report.panelHeight,
      'colorSchemeWire': report.colorSchemeWire,
      'compressedUpload': report.compressedUpload,
      'rawBytes': report.rawBytes.toString(),
      'encodedBytes': report.encodedBytes.toString(),
      'writes': report.writes.toString(),
      'retransmissions': report.retransmissions.toString(),
      'transferUs': report.transferUs.toString(),
      'refreshUs': report.refreshUs.toString(),
      'e2eUs': report.e2EUs.toString(),
      'error': report.error,
    });
  }

  frb_ble.ProbedDisplayConfig? _cachedConfigForImpl(String deviceKey) {
    final local =
        _registry.cachedConfigFor(deviceKey) ?? _transientConfigs[deviceKey];
    if (!RustLib.instance.initialized) return local;
    final rust = frb.bleGetCachedTagConfig(deviceKey: deviceKey);
    if (rust == null || rust.panelWidth <= 0) return local;
    if (local == null) return rust;
    // Prefer Rust's freshly-evaluated driveModes (e.g. newly-enabled multi-pass
    // modes) over stale serialized `supported` flags from older Dart cache JSON.
    if (rust.driveModes.isNotEmpty) {
      return frb_ble.ProbedDisplayConfig(
        deviceKey: local.deviceKey,
        configReadOk: local.configReadOk || rust.configReadOk,
        panelWidth: local.panelWidth > 0 ? local.panelWidth : rust.panelWidth,
        panelHeight: local.panelHeight > 0
            ? local.panelHeight
            : rust.panelHeight,
        colorSchemeWire: local.colorSchemeWire,
        hasCalibration: local.hasCalibration || rust.hasCalibration,
        driveModes: rust.driveModes,
        friendlyName: local.friendlyName ?? rust.friendlyName,
        modelName: local.modelName ?? rust.modelName,
        manufacturerName: local.manufacturerName ?? rust.manufacturerName,
        deviceLocation: local.deviceLocation ?? rust.deviceLocation,
        activeWidthMm: local.activeWidthMm > 0
            ? local.activeWidthMm
            : rust.activeWidthMm,
        activeHeightMm: local.activeHeightMm > 0
            ? local.activeHeightMm
            : rust.activeHeightMm,
        screenDiagonalTenthsInch: local.screenDiagonalTenthsInch > 0
            ? local.screenDiagonalTenthsInch
            : rust.screenDiagonalTenthsInch,
        displayCount: local.displayCount > 0
            ? local.displayCount
            : rust.displayCount,
        capacityEstimatorWire:
            local.capacityEstimatorWire ?? rust.capacityEstimatorWire,
        powerModeWire: local.powerModeWire ?? rust.powerModeWire,
      );
    }
    return local;
  }

  Future<frb_ble.ProbedDisplayConfig?> _probeTagByKeyImpl(
    String deviceKey, {
    bool force = false,
    TransportRoutePreference routePreference = TransportRoutePreference.auto,
  }) async {
    if (_disposed) return null;
    bool currentlySelected() =>
        _selectedTargetId == deviceKey ||
        _selectedTargetId == _overlayKey(deviceKey);
    return _runner.probeTag(
      deviceKey: deviceKey,
      force: force,
      isIgnored: _isEffectivelyIgnored(deviceKey),
      isSelected: currentlySelected(),
      isStillSelected: currentlySelected,
      routePreference: routePreference,
    );
  }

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
    if (_disposed) {
      return frb_fleet.FleetClaimActionResult(
        hardwareKey: deviceKey.toLowerCase(),
        outcome: 'error',
        claimState: 'unclaimed',
        needsRebootAfterWrite: false,
        message: 'BLE controller has been disposed.',
      );
    }
    return _runner.claimDeviceSec2(
      deviceKey: deviceKey,
      displayName: displayName,
      firmwareVersion: firmwareVersion,
      routeKind: routeKind,
      sessionTtlMs: sessionTtlMs,
      jobId: jobId,
      nowMs: nowMs,
      routePreference: routePreference,
    );
  }

  Future<frb_ble.TransferSessionReport?> _sendAfterRendezvousImpl({
    String? deviceKeyOverride,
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
    final targetKey = deviceKeyOverride ?? selectedTag?.deviceKey;
    if (_disposed || targetKey == null) {
      return null;
    }
    return _runner.sendAfterRendezvous(
      deviceKey: targetKey,
      waitForPeer: waitForPeer,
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

  Future<frb_ble.TransferSessionReport?> _sendUploadWithRouteImpl({
    String? deviceKeyOverride,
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
    if (_disposed) return null;
    final String? effectiveKey;
    if (deviceKeyOverride != null) {
      final projected = _registry.findProjectedTag(deviceKeyOverride);
      if (projected != null) {
        effectiveKey = projected.deviceKey;
      } else {
        final res = _registry.resolveTarget(deviceKeyOverride);
        if (res.status == TargetResolutionStatus.ambiguous ||
            res.status == TargetResolutionStatus.conflicted) {
          effectiveKey = deviceKeyOverride;
        } else {
          return null;
        }
      }
    } else {
      effectiveKey = selectedTag?.deviceKey;
    }
    if (effectiveKey == null) {
      return null;
    }
    _lastError = null;
    return _runner.sendUpload(
      deviceKey: effectiveKey,
      refreshMode: refreshMode,
      algorithm: algorithm,
      colorSchemeWire: colorSchemeWire,
      driveMode: driveMode,
      rgba: rgba,
      rgbaWidth: rgbaWidth,
      rgbaHeight: rgbaHeight,
      encodedImage: encodedImage,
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
      trigger: trigger,
      routePreference: routePreference,
    );
  }

  Future<void> _cancelUploadImpl({String? deviceKey}) async {
    if (deviceKey != null) {
      await _runner.cancelUpload(deviceKey: deviceKey);
      return;
    }
    await stopScan();
    await _runner.cancelUpload();
    if (!_disposed) {
      _status = BleAdapterStatus.ready;
      _safeNotify();
    }
  }

  Future<void> _retireAllImpl(
    String reason, {
    BleAdapterStatus? newStatus = BleAdapterStatus.ready,
  }) async {
    await stopScan();
    await _runner.retireAll(reason);
    if (!_disposed) {
      if (newStatus != null) {
        _status = newStatus;
      }
      _safeNotify();
    }
  }
}
